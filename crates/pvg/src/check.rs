//! Exercise the same packed Apple commands and memory lifetime as replay,
//! with a known kernel and an independent, byte-exact CPU expectation.
pub mod draw;
pub mod jump;
use crate::{
    abi,
    gpu::{AttachmentUse, Gpu, Placement},
    memory::{self, BufferRange, ImageLayout, PAGE, View},
};
use anyhow::{Result, ensure};
use std::{fs::File, os::unix::fs::FileExt};

const PAGES: usize = 16;
const BYTES: usize = PAGES * PAGE;

// Compute add_one(src) into a temporary buffer. Copy that into another
// buffer and from there to a BGRA texture over the fourth range.
#[rustfmt::skip]
fn commands() -> Result<[abi::Segment; 2]> {
    let words =
        |v: &[u32]| abi::decode(&v.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<_>>());
    Ok([
        words(&[
            116, 1,                        // Compute
            0xd0, 12, 1,                   // Pipeline 1
            0xcb, 40, 0, 2,                // Buffer slots 0 and 1
            2, 0, 0, 1, 0, 0,              // Destination and source at offset 0
            0xc8, 56,                      // Dispatch
            (BYTES / 4 / 64) as u32, 0, 1, 0, 1, 0,
            64, 0, 1, 0, 1, 0,
        ])?,
        words(&[
            144, 2,                        // Blit
            301, 40, 2, 3, 0, 0, 0, 0, BYTES as u32, 0,
            300, 96, 3, 5,                 // Buffer 3 to texture 5
            0, 0, 1024, 0, BYTES as u32, 0,
            256, 0, 256, 0, 1, 0,
            0, 0, 0, 0, 0, 0, 0, 0,
        ])?,
    ])
}

pub fn run(kernel: &[u8], require_linear: bool) -> Result<()> {
    verify_indirect(kernel)?;
    let segments = commands()?;
    for usage in [1, 5] {
        // Shader read, then shader read + render target.
        for scattered in [false, true] {
            let placement = verify(kernel, &segments, usage, scattered)?;
            ensure!(
                !require_linear || placement == Placement::InPlace,
                "expected in-place BGRA, usage={usage} scattered={scattered}"
            );
        }
    }
    Ok(())
}

// The compute encoder writes the base level. The following blit must see
// those writes and leave the smaller mip and row padding unchanged.
pub fn verify_readback(kernel: &[u8]) -> Result<()> {
    use abi::{Encoder, Op, Segment, Texture2D};
    let mut gpu = Gpu::new()?;
    gpu.pipeline(1, kernel)?;
    let file = memory::ram(PAGE)?;
    let mut expected = vec![0x5c; PAGE];
    file.write_all_at(&expected, 0)?;
    gpu.import(
        View::map(&file, &[0])?,
        &[BufferRange {
            id: 2,
            offset: 0,
            size: PAGE as u64,
        }],
    )?;
    let spec = Texture2D {
        width: 16,
        height: 8,
        format: 70,
        samples: 1,
        usage: 3,
        storage: 0,
        swizzle: [2, 3, 4, 5],
    };
    let levels = [0, 2048].map(|offset| ImageLayout {
        buffer: 2,
        offset,
        row_bytes: 256,
    });
    gpu.upload_levels(2, spec, crate::gpu::Shape::Flat, &levels)?;
    let segment = Segment {
        encoder: Encoder::Compute,
        ops: vec![
            Op::Pipeline(1),
            Op::Texture { slot: 0, id: 2 },
            Op::Dispatch {
                groups: [2, 2, 1],
                threads: [8, 4, 1],
            },
        ],
    };
    ensure!(
        gpu.run_with_readbacks(&segment, 0x1234, &[2])?,
        "readback skipped"
    );
    for y in 0..8 {
        for x in 0..16 {
            let start = y * 256 + x * 4;
            expected[start..start + 4].copy_from_slice(&[x as u8, y as u8, 128, 255]);
        }
    }
    let mut actual = vec![0; PAGE];
    file.read_exact_at(&mut actual, 0)?;
    let mismatch = actual.iter().zip(&expected).position(|(a, b)| a != b);
    ensure!(
        mismatch.is_none(),
        "compute readback mismatch at byte {mismatch:?}"
    );
    println!("verified compute writes and shared mip readback in one command buffer");
    Ok(())
}

// The GPU copies the group counts into the last twelve bytes of buffer 3.
// Reading the counts from the CPU before submission would see zero groups.
fn verify_indirect(kernel: &[u8]) -> Result<()> {
    let mut gpu = Gpu::new()?;
    gpu.pipeline(1, kernel)?;
    let file = memory::ram(PAGE)?;
    let ranges = [1, 2, 3].map(|id| BufferRange {
        id,
        offset: u64::from(id - 1) * 512,
        size: 512,
    });
    gpu.import(View::map(&file, &[0])?, &ranges)?;
    let counts = [3u32, 1, 1].map(u32::to_le_bytes).concat();
    file.write_all_at(&counts, 0)?;
    let decode =
        |v: &[u32]| abi::decode(&v.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<_>>());
    let copy = decode(&[48, 2, 301, 40, 1, 3, 0, 0, 500, 0, 12, 0])?;
    #[rustfmt::skip]
    let dispatch = decode(&[
        104, 1, 0xd0, 12, 1,
        0xcb, 40, 0, 2, 2, 0, 0, 1, 0, 0,
        0xc9, 44, 32, 0, 1, 0, 1, 0, 500, 0, 3,
    ])?;
    gpu.run_tagged(&[copy, dispatch], 0x1234)?;
    let recent = gpu.recent_commands();
    ensure!(
        recent.last().is_some_and(
            |cb| cb.tag == 0x1234 && cb.first == [metal2vulkan_runtime::BoundState::Compute(1)]
        ),
        "missing indirect dispatch or compute pipeline tag"
    );
    let mut result = [0; 512];
    file.read_exact_at(&mut result, 512)?;
    for (i, &word) in result.as_chunks::<4>().0.iter().enumerate() {
        let expected = match i {
            0 => 4u32,
            1 | 2 => 2,
            3..96 => 1,
            _ => 0,
        };
        ensure!(word == expected.to_le_bytes(), "indirect dispatch word {i}");
    }
    println!("verified indirect compute with GPU-written group counts");
    Ok(())
}

fn verify(
    kernel: &[u8],
    segments: &[abi::Segment],
    usage: u32,
    scattered: bool,
) -> Result<Placement> {
    let mut gpu = Gpu::new()?;
    gpu.pipeline(1, kernel)?;
    if usage == 1 && !scattered {
        // The device exposes 3,999 sampler slots across all tasks. A
        // long-lived desktop must recycle them on discard and task exit.
        let mut other = gpu.task();
        for _ in 0..2048 {
            other.pipeline(1, kernel)?;
            other.delete_object(1006, 1);
        }
    }
    // An untouched page on each end catches writes outside the import.
    let file = memory::ram(4 * BYTES + 2 * PAGE)?;
    let mut pages: Vec<_> = (1..=4 * PAGES).collect();
    if scattered {
        pages.reverse();
    }
    let size = BYTES as u64;
    let ranges = [1, 2, 3, 4].map(|id| BufferRange {
        id,
        offset: u64::from(id - 1) * size,
        size,
    });
    gpu.import(View::map(&file, &pages)?, &ranges)?;
    let mut expected = vec![0xa5; 4 * BYTES + 2 * PAGE];
    let mut actual = vec![0; expected.len()];
    file.write_all_at(&expected, 0)?;
    let placement = gpu.texture(
        5,
        abi::Texture2D {
            samples: 1,
            width: 256,
            height: 256,
            format: 80, // BGRA8Unorm
            usage,
            storage: 0,
            swizzle: [2, 3, 4, 5],
        },
        Some(ImageLayout {
            buffer: 4,
            offset: 0,
            row_bytes: 1024,
        }),
        AttachmentUse::LinearAllowed,
    )?;
    file.read_exact_at(&mut actual, 0)?;
    ensure!(expected == actual, "placing the texture changed guest RAM");
    let setup_copies = gpu.texture_copies();
    for round in 1..=8 {
        expected.fill(0xa5);
        for i in 0..BYTES / 4 {
            let offset = pages[i * 4 / PAGE] * PAGE + i * 4 % PAGE;
            let n = (i as u32).wrapping_mul(0x10001).wrapping_add(round);
            expected[offset..offset + 4].copy_from_slice(&n.to_le_bytes());
        }
        file.write_all_at(&expected, 0)?;
        gpu.run(segments)?;
        file.read_exact_at(&mut actual, 0)?;
        for i in 0..BYTES / 4 {
            let n = (i as u32)
                .wrapping_mul(0x10001)
                .wrapping_add(round)
                .wrapping_add(1);
            for start in [PAGES, 2 * PAGES, 3 * PAGES] {
                let offset = pages[start + i * 4 / PAGE] * PAGE + i * 4 % PAGE;
                expected[offset..offset + 4].copy_from_slice(&n.to_le_bytes());
            }
        }
        let mismatch = expected.iter().zip(&actual).position(|(a, b)| a != b);
        ensure!(
            mismatch.is_none(),
            "scattered={scattered} round {round} mismatch at file byte {mismatch:?}"
        );
    }
    let copies = gpu.texture_copies() - setup_copies;
    ensure!(copies == 0, "unexpected texture backing copy during replay");
    println!(
        "usage={usage} scattered={scattered} {placement:?} verified 8 rounds of {} words, input, guards and BGRA pixels. Texture backing copies at setup {setup_copies}, during replay {copies}",
        BYTES / 4
    );
    if usage & 4 != 0 {
        verify_render(
            &mut gpu,
            placement,
            &file,
            &pages,
            &mut expected,
            &mut actual,
        )?;
    }
    Ok(placement)
}

fn verify_render(
    gpu: &mut Gpu,
    placement: Placement,
    file: &File,
    pages: &[usize],
    expected: &mut [u8],
    actual: &mut [u8],
) -> Result<()> {
    let desc = abi::Texture2D {
        samples: 1,
        width: 256,
        height: 256,
        format: 80,
        usage: 5,
        storage: 0,
        swizzle: [2, 3, 4, 5],
    };
    gpu.texture(7, desc, None, AttachmentUse::General)?;
    // A mixed pass must preserve the linear attachment even where the
    // host can only render in place with other linear attachments.
    for (targets, color, bgra) in [
        (&[5][..], [1.0, 0.0, 0.0, 1.0], [0, 0, 255, 255]),
        (&[5, 7][..], [0.0, 1.0, 0.0, 1.0], [0, 255, 0, 255]),
    ] {
        let before = gpu.texture_copies();
        gpu.clear(targets, color)?;
        let copies = gpu.texture_copies() - before;
        for &page in &pages[3 * PAGES..] {
            expected[page * PAGE..(page + 1) * PAGE]
                .as_chunks_mut::<4>()
                .0
                .fill(bgra);
        }
        file.read_exact_at(actual, 0)?;
        ensure!(expected == actual, "clear+store changed unexpected bytes");
        let limit = u64::from(placement == Placement::Copied || targets.len() > 1);
        ensure!(copies <= limit, "clear loaded previous contents");
        println!("clear+store {targets:?} verified BGRA, backing copies {copies}");
    }

    verify_regions(gpu, desc, file, pages, expected, actual)
}

fn verify_regions(
    gpu: &mut Gpu,
    desc: abi::Texture2D,
    file: &File,
    pages: &[usize],
    expected: &mut [u8],
    actual: &mut [u8],
) -> Result<()> {
    gpu.texture(
        6,
        abi::Texture2D {
            samples: 1,
            width: 11,
            height: 9,
            ..desc
        },
        Some(ImageLayout {
            buffer: 3,
            offset: 256,
            row_bytes: 64,
        }),
        AttachmentUse::LinearAllowed,
    )?;
    let [direct, via_image] = regions()?;
    let before = gpu.texture_copies();
    gpu.run(&[direct])?;
    ensure!(
        gpu.texture_copies() == before,
        "partial transfer used an image copy"
    );
    // Read the just-written rectangle back through a real image too.
    gpu.run(std::slice::from_ref(&via_image))?;
    for row in 0..3 {
        // Texture 5's third row is on its next logical guest page.
        let src = pages[0] * PAGE + 60 + row * 40;
        for (page, start, pitch) in [
            (3 * PAGES, 14 * 1024 + 13 * 4, 1024),
            (2 * PAGES, 256 + 4 * 64 + 2 * 4, 64),
            (PAGES, 72, 36),
            (PAGES, 4096, 32),
        ] {
            let offset = start + row * pitch;
            let dst = pages[page + offset / PAGE] * PAGE + offset % PAGE;
            expected.copy_within(src..src + 20, dst);
        }
        // The left column of the rectangle also went to column 10 of
        // the same texture. All intervening texels and padding must survive.
        let dst = pages[2 * PAGES] * PAGE + 256 + (4 + row) * 64 + 10 * 4;
        expected.copy_within(src..src + 4, dst);
    }
    file.read_exact_at(actual, 0)?;
    ensure!(
        expected == actual,
        "partial blit, padding or image readback mismatch"
    );

    // A CPU writer can change a shared pixel after completion without
    // changing the IOSurface mapping or telling the renderer about a lock.
    // Read it via the texture again, without another buffer-to-image blit.
    let pixel = [0x31, 0x73, 0x91, 0xee];
    let input = pages[3 * PAGES + 1] * PAGE + 13 * 4;
    let output = pages[PAGES] * PAGE + 4096 + 2 * 32;
    file.write_all_at(&pixel, input as u64)?;
    expected[input..input + 4].copy_from_slice(&pixel);
    expected[output..output + 4].copy_from_slice(&pixel);
    gpu.run(&[via_image])?;
    file.read_exact_at(actual, 0)?;
    ensure!(expected == actual, "stale image after CPU write");
    println!("verified strided regions, padding, image readback and CPU write between submissions");
    Ok(())
}

// A 5 × 3 rectangle and a same-texture column copy. Texture 5 shares
// buffer 4 and texture 6 is offset inside buffer 3. Texture 7 is standalone.
#[rustfmt::skip]
fn regions() -> Result<[abi::Segment; 2]> {
    let decode = |v: &[u32]| abi::decode(&v.iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<_>>());
    Ok([
        decode(&[
            392, 2,
            300, 96, 1, 5, 60,0,40,0,0,0, 5,0,3,0,1,0, 13,0,14,0,0,0, 0,0,
            303, 96, 5, 6, 13,0,14,0,0,0, 5,0,3,0,1,0, 2,0,4,0,0,0, 0,0,
            303, 96, 6, 6, 2,0,4,0,0,0, 1,0,3,0,1,0, 10,0,4,0,0,0, 0,0,
            302, 96, 6, 2, 2,0,4,0,0,0, 5,0,3,0,1,0, 72,0,36,0,0,0, 0,0,
        ])?,
        decode(&[
            200, 2,
            303, 96, 5, 7, 13,0,14,0,0,0, 5,0,3,0,1,0, 0,0,0,0,0,0, 0,0,
            302, 96, 7, 2, 0,0,0,0,0,0, 5,0,3,0,1,0, 4096,0,32,0,0,0, 0,0,
        ])?,
    ])
}

#[cfg(test)]
mod tests {
    #[test]
    fn fixture_is_well_formed() {
        let [compute, blit] = super::commands().unwrap();
        use crate::abi::{Op, Side};
        assert_eq!(
            compute.ops,
            [
                Op::Pipeline(1),
                Op::Buffer {
                    slot: 0,
                    id: 2,
                    offset: 0
                },
                Op::Buffer {
                    slot: 1,
                    id: 1,
                    offset: 0
                },
                Op::Dispatch {
                    groups: [1024, 1, 1],
                    threads: [64, 1, 1]
                },
            ]
        );
        assert_eq!(
            blit.ops,
            [
                Op::Copy {
                    src: 2,
                    dst: 3,
                    from: 0,
                    to: 0,
                    size: 262144
                },
                Op::Transfer {
                    from: Side::Buffer {
                        id: 3,
                        offset: 0,
                        row_bytes: 1024,
                        image_bytes: 262144
                    },
                    to: Side::Texture {
                        slice: 0,
                        level: 0,
                        id: 5,
                        origin: [0; 3]
                    },
                    size: [256, 256, 1]
                }
            ]
        );
    }
}
