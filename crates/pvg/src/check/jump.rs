//! Check a private WindowServer jump-flood pipeline with synthetic data.
//! Each pass samples the previous pass's RG16Float target. Keep the original
//! 294-pixel extent, masked attachments and 4-byte-aligned argument offsets.
use super::*;
use crate::{
    abi::{
        Encoder, Op,
        Op::Render,
        Segment, Side, Texture2D,
        render::{Cmd, Load, Stage},
    },
    fixture,
};
use anyhow::Context;
use std::path::Path;

const SIZE: usize = 294;
const PITCH: usize = (SIZE * 4).next_multiple_of(256);
const IMAGE: usize = SIZE * PITCH;
const STEPS: [f32; 5] = [16., 8., 4., 2., 1.];
const ARGS: u64 = 65536;
const DATA: u64 = ARGS * 2;

// These nonzero quarter-pixel distances and the initial sentinel are
// normal, exactly representable binary16 numbers. Only the bias changes.
fn half(value: f32) -> [u8; 2] {
    let bits = value.to_bits();
    debug_assert!(bits & 0x1fff == 0 && (0.25..=512.).contains(&value.abs()));
    let sign = (bits >> 16) as u16 & 0x8000;
    let magnitude = ((bits & 0x7fff_ffff) - (112 << 23)) >> 13;
    (sign | magnitude as u16).to_le_bytes()
}

// The closest seed in each axis is at 2 + 32k, displaced by +1/4 so that
// the midpoint of two grid cells has an unambiguous answer. Both edge
// cells have their nearest seed inside the image.
fn distance(i: usize) -> f32 {
    ((2 - i as i32 + 16).rem_euclid(32) - 16) as f32 + 0.25
}

fn grid(input: bool) -> Vec<u8> {
    let mut data = vec![0; IMAGE];
    for (y, row) in data.as_chunks_mut::<PITCH>().0.iter_mut().enumerate() {
        for (x, pixel) in row[..SIZE * 4]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            let [dx, dy] = if input && (x % 32 != 2 || y % 32 != 2) {
                [512.; 2]
            } else {
                [distance(x), distance(y)]
            };
            pixel[..2].copy_from_slice(&half(dx));
            pixel[2..].copy_from_slice(&half(dy));
        }
    }
    data
}

fn draw(index: usize, step: f32, id: u32, file: &File) -> Result<Segment> {
    let size = SIZE as u32;
    let (src, dst) = if index.is_multiple_of(2) {
        (47, 50)
    } else {
        (50, 47)
    };
    let offset = 572 + index as u64 * 64;
    // Full-screen transform and depth, source offset, limits, padding and step.
    let end = size as f32;
    let params = [
        2., 0., 0., 2., -1., -1., 0., 0., 0., 0., 0., end, end, 0., 0., step,
    ];
    file.write_all_at(&params.map(f32::to_le_bytes).concat(), offset)?;
    let color = |slot, id| {
        Render(Cmd::Color {
            slot,
            id,
            location: [0; 3],
            load: Load::Discard,
            store: slot == 0,
            resolve: None,
        })
    };
    let buffer = |stage| {
        Render(Cmd::Buffer {
            stage,
            slot: 0,
            id: 10,
            offset,
        })
    };
    Ok(Segment {
        encoder: Encoder::Render {
            width: size,
            height: size,
        },
        ops: vec![
            Render(Cmd::Depth {
                id: 53,
                load: 0,
                store: false,
                clear: 0.,
            }),
            Render(Cmd::Stencil {
                id: 53,
                load: 0,
                store: false,
                clear: 0,
            }),
            color(0, dst),
            color(1, 51),
            color(2, 52),
            Op::Pipeline(id),
            buffer(Stage::Vertex),
            buffer(Stage::Fragment),
            Render(Cmd::Texture {
                stage: Stage::Fragment,
                slot: 0,
                id: src,
            }),
            Render(Cmd::Indexed {
                primitive: 4,
                id: 1,
                offset: 256,
                count: 4,
                wide: false,
                instances: 1,
                base_instance: 0,
                base_vertex: 0,
            }),
        ],
    })
}

fn transfer(id: u32, upload: bool) -> Segment {
    let buffer = Side::Buffer {
        id: 2,
        offset: 0,
        row_bytes: PITCH as u64,
        image_bytes: IMAGE as u64,
    };
    let image = Side::Texture {
        id,
        origin: [0; 3],
        slice: 0,
        level: 0,
    };
    let (from, to) = if upload {
        (buffer, image)
    } else {
        (image, buffer)
    };
    Segment {
        encoder: Encoder::Blit,
        ops: vec![Op::Transfer {
            from,
            to,
            size: [SIZE as u32, SIZE as u32, 1],
        }],
    }
}

fn pipeline(gpu: &mut Gpu, root: &Path, prefix: &str) -> Result<u32> {
    let descriptor = fixture::read(root, &format!("{prefix}pipeline.state"))?;
    let id = u32::from_le_bytes(
        descriptor
            .get(8..12)
            .context("short pipeline record")?
            .try_into()?,
    );
    let spec = abi::state::pipeline(id, &descriptor)?;
    ensure!(
        spec.samples == 1
            && spec.depth == 260
            && spec.stencil == 260
            && spec.colors.iter().map(|(&i, c)| (i, c.format, c.mask)).eq([
                (0, 65, 15),
                (1, 105, 0),
                (2, 115, 0)
            ]),
        "unexpected jump-flood pipeline"
    );
    let vertex = fixture::read(root, "vertex.state")?;
    let fragment = fixture::read(root, &format!("{prefix}fragment.state"))?;
    gpu.render_pipeline(id, &spec, &vertex, Some(&fragment))?;
    ensure!(
        !gpu.may_use_tables(id, true),
        "unexpected indirect argument in jump-flood pipeline {id}"
    );
    Ok(id)
}

fn setup(gpu: &mut Gpu) -> Result<File> {
    for (obj, format, storage, usage) in [
        (47, 65, 2, 5),
        (50, 65, 2, 5),
        (51, 105, 3, 4),
        (52, 115, 3, 4),
        (53, 260, 3, 4),
    ] {
        let spec = Texture2D {
            width: SIZE as u32,
            height: SIZE as u32,
            format,
            samples: 1,
            storage,
            usage,
            swizzle: [2, 3, 4, 5],
        };
        gpu.texture(obj, spec, None, AttachmentUse::General)?;
    }
    let len = (DATA as usize + IMAGE).next_multiple_of(PAGE);
    let file = memory::ram(len)?;
    let pages = (0..len / PAGE).collect::<Vec<_>>();
    gpu.import(
        View::map(&file, &pages)?,
        &[
            BufferRange {
                id: 10,
                offset: 0,
                size: ARGS,
            },
            BufferRange {
                id: 1,
                offset: ARGS,
                size: ARGS,
            },
            BufferRange {
                id: 2,
                offset: DATA,
                size: IMAGE as u64,
            },
        ],
    )?;
    Ok(file)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum After {
    // Keep encoding the same command buffer.
    Continue,
    // Queue the command buffer and move on without waiting.
    Submit,
    // Queue it and wait for all outstanding commands.
    Retire,
}

fn submit(gpu: &Gpu, draws: &[Segment], between: &[After]) -> Result<()> {
    ensure!(between.len() + 1 == draws.len(), "missing draw boundary");
    let mut jobs = Vec::new();
    let mut start = 0;
    for (index, after) in between.iter().copied().chain([After::Retire]).enumerate() {
        if after == After::Continue {
            continue;
        }
        let recording = gpu.record(&draws[start..=index])?;
        jobs.push(gpu.enqueue(recording, (start + 1) as u64, || {})?);
        start = index + 1;
        if after == After::Retire {
            for job in jobs.drain(..) {
                gpu.retire(job)?;
            }
        }
    }
    // Each draw here is a separate render encoder with exactly one pipeline
    // bind. Check the runtime's commit history as well as the output pixels.
    let mut history = gpu.recent_commands();
    let mut end = draws.len();
    for first in (0..draws.len()).rev() {
        if first != 0 && between[first - 1] == After::Continue {
            continue;
        }
        let cb = history.pop().context("missing jump-flood command buffer")?;
        ensure!(
            cb.retired
                && cb.error.is_none()
                && cb.tag == (first + 1) as u64
                && cb.binds == (end - first) as u64,
            "unexpected submission for draws {first}..{end}: {cb}"
        );
        end = first;
    }
    Ok(())
}

pub fn verify(root: &Path) -> Result<()> {
    let mut gpu = Gpu::new()?;
    let id = pipeline(&mut gpu, root, "")?;
    let file = setup(&mut gpu)?;
    file.write_all_at(&[0, 0, 1, 0, 3, 0, 2, 0], ARGS + 256)?;
    let draws = STEPS
        .into_iter()
        .enumerate()
        .map(|(i, step)| draw(i, step, id, &file))
        .collect::<Result<Vec<_>>>()?;
    let input = grid(true);
    let expected = grid(false);
    let mut actual = vec![0; IMAGE];
    for (depth, after) in [(1, After::Retire), (STEPS.len(), After::Submit)] {
        file.write_all_at(&input, DATA)?;
        gpu.run(&[transfer(47, true)])?;
        gpu.clear(&[50], [-1., -2., 0., 1.])?;
        submit(&gpu, &draws, &[after; STEPS.len() - 1])?;
        let history = gpu.recent_commands();
        let Some([metal2vulkan_runtime::BoundState::Render(tag)]) =
            history.last().map(|cb| cb.first.as_slice())
        else {
            anyhow::bail!("missing jump-flood render tag");
        };
        ensure!(
            *tag as u32 == id,
            "unexpected jump-flood render tag {tag:#x}"
        );
        gpu.run(&[transfer(50, false)])?;
        file.read_exact_at(&mut actual, DATA)?;
        compare(&actual, &expected).with_context(|| format!("{depth} in flight"))?;
        println!(
            "verified {} jump-flood pixels with {depth} in flight, render {tag:#018x}",
            SIZE * SIZE
        );
    }
    Ok(())
}

// A separate six-draw capture starts with an alpha edge detector. Use the
// original commands but synthesize the indexed quad, constants and both
// input images. The square blit deliberately exercises the separate XR alpha.
pub fn edges(root: &Path) -> Result<()> {
    let mut gpu = Gpu::new()?;
    let seed = pipeline(&mut gpu, root, "seed-")?;
    let flood = pipeline(&mut gpu, root, "")?;
    let file = setup(&mut gpu)?;
    file.write_all_at(&[1, 0, 0, 0, 2, 0, 3, 0], ARGS + 256)?;
    let mut draws = Vec::new();
    for (i, step) in [1., 32., 16., 8., 4., 2.].into_iter().enumerate() {
        let draw = abi::decode(&fixture::read(root, &format!("pass-{i}.segment"))?)?;
        let id = if i == 0 { seed } else { flood };
        ensure!(
            matches!(draw.encoder, Encoder::Render { .. })
                && draw
                    .ops
                    .iter()
                    .any(|op| matches!(op, Op::Pipeline(p) if *p == id)),
            "incorrect pipeline for pass {i}"
        );
        draws.push(draw);
        let end = SIZE as f32;
        let params = [
            2., -0., 0., -2., -1., 1., 1., 0., 0., 0., 0., end, end, 0., 0., step,
        ];
        file.write_all_at(&params.map(f32::to_le_bytes).concat(), 508 + i as u64 * 64)?;
    }
    let texture = |width, format, storage, usage| Texture2D {
        width,
        height: width,
        format,
        samples: 1,
        storage,
        usage,
        swizzle: [2, 3, 4, 5],
    };
    let image = |id, inset| Side::Texture {
        id,
        origin: [inset, inset, 0],
        slice: 0,
        level: 0,
    };
    gpu.texture(54, texture(16, 25, 0, 1), None, AttachmentUse::General)?;
    file.write_all_at(&half(0.5).repeat(2048), DATA)?;
    gpu.run(&[Segment {
        encoder: Encoder::Blit,
        ops: vec![Op::Transfer {
            from: Side::Buffer {
                id: 2,
                offset: 0,
                row_bytes: 256,
                image_bytes: 4096,
            },
            to: image(54, 0),
            size: [16, 16, 1],
        }],
    }])?;
    let mut actual = vec![0; IMAGE];
    for (alpha, seeds, pixels) in [(1., 1764, 77220), (0.5, 884, 48800)] {
        let mut expected = None;
        for format in [70, 115, 550] {
            for id in [33, 36] {
                gpu.texture(
                    id,
                    texture(SIZE as u32, format, 2, 5),
                    None,
                    AttachmentUse::General,
                )?;
            }
            gpu.clear(&[36], [0.; 4])?;
            gpu.clear(&[33], [alpha; 4])?;
            gpu.run(&[Segment {
                encoder: Encoder::Blit,
                ops: vec![Op::Transfer {
                    from: image(33, 0),
                    to: image(36, 36),
                    size: [222, 222, 1],
                }],
            }])?;
            gpu.clear(&[47], [-1., -2., 0., 1.])?;
            gpu.run(&draws[..1])?;
            gpu.run(&[transfer(47, false)])?;
            file.read_exact_at(&mut actual, DATA)?;
            ensure!(
                reached(&actual) == seeds,
                "incorrect seed count for {format} at alpha {alpha}"
            );
            // The original trace recorded only the first encoder in a
            // command buffer. Sweep all five boundaries for the XR source.
            let schedules = if format == 550 { 3_usize.pow(5) } else { 2 };
            for i in 0..schedules {
                let between = if format == 550 {
                    boundaries(i)
                } else if i == 0 {
                    [After::Retire; 5]
                } else {
                    [After::Submit; 5]
                };
                gpu.clear(&[50, 47], [-1., -2., 0., 1.])?;
                submit(&gpu, &draws, &between).with_context(|| format!("{between:?}"))?;
                gpu.run(&[transfer(50, false)])?;
                file.read_exact_at(&mut actual, DATA)?;
                ensure!(
                    reached(&actual) == pixels,
                    "incorrect coverage for {format} at alpha {alpha}, {between:?}"
                );
                compare(&actual, expected.get_or_insert_with(|| actual.clone()))
                    .with_context(|| format!("format {format}, alpha {alpha}, {between:?}"))?;
            }
            println!(
                "verified {} pixels, format {format}, alpha {alpha}, {seeds} seeds, {schedules} schedules",
                SIZE * SIZE
            );
            gpu.delete(33);
            gpu.delete(36);
        }
    }
    Ok(())
}

fn boundaries(mut index: usize) -> [After; 5] {
    std::array::from_fn(|_| {
        let after = [After::Retire, After::Submit, After::Continue][index % 3];
        index /= 3;
        after
    })
}

// Count only pixels with both distances inside the +/-512 sentinel.
// For binary16, magnitudes below 512 have unsigned bits below 0x6000.
fn reached(data: &[u8]) -> usize {
    data.as_chunks::<PITCH>()
        .0
        .iter()
        .flat_map(|row| row[..SIZE * 4].as_chunks::<4>().0)
        .filter(|p| p[1] & 0x7f < 0x60 && p[3] & 0x7f < 0x60)
        .count()
}

fn compare(actual: &[u8], expected: &[u8]) -> Result<()> {
    ensure!(
        actual.len() == IMAGE && expected.len() == IMAGE,
        "incorrect image length"
    );
    for (y, (row, want)) in actual
        .as_chunks::<PITCH>()
        .0
        .iter()
        .zip(expected.as_chunks::<PITCH>().0)
        .enumerate()
    {
        if let Some(byte) = row[..4 * SIZE].iter().zip(want).position(|(a, b)| a != b) {
            anyhow::bail!("jump-flood mismatch at ({}, {y})", byte / 4);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_draws_cover_every_grouping_and_retirement_boundary() {
        let mut patterns = std::collections::BTreeSet::new();
        for i in 0..3_usize.pow(5) {
            let boundaries = boundaries(i);
            let cuts = boundaries.map(|b| b != After::Continue);
            let waits = boundaries.map(|b| b == After::Retire);
            assert!(patterns.insert((cuts, waits)));
        }
        assert_eq!(patterns.len(), 243);
    }

    #[test]
    fn nearest_seed_includes_edges_and_breaks_ties() {
        for x in 0..SIZE {
            let nearest = (2..SIZE)
                .step_by(32)
                .map(|seed| seed as f32 + 0.25 - x as f32)
                .min_by(|a, b| a.abs().total_cmp(&b.abs()))
                .unwrap();
            assert_eq!(distance(x), nearest);
        }
        assert_eq!(half(distance(0)), 0x4080_u16.to_le_bytes());
        assert_eq!(half(distance(SIZE - 1)), 0xc180_u16.to_le_bytes());
        assert_eq!(half(512.), 0x6000_u16.to_le_bytes());
    }

    #[test]
    fn stale_input_and_last_pixel_corruption_fail_but_padding_is_ignored() {
        let expected = grid(false);
        assert_eq!(reached(&grid(true)), 100);
        assert_eq!(reached(&expected), SIZE * SIZE);
        assert!(compare(&grid(true), &expected).is_err());
        let mut actual = expected.clone();
        actual[SIZE * 4] ^= 1;
        assert!(compare(&actual, &expected).is_ok());
        actual[(SIZE - 1) * PITCH + SIZE * 4 - 1] ^= 1;
        assert!(compare(&actual, &expected).is_err());
    }
}
