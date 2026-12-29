//! Known geometry to exercise the render decoder independently of private
//! captures, which contain no vertex, index or constant buffer bytes.
use super::*;
use abi::{Segment, state};
use std::path::Path;

#[derive(Clone, Copy)]
pub struct Shaders<'a> {
    pub vertex: &'a [u8],
    pub fragment: &'a [u8],
}

// A serialized render pipeline with one BGRA8 output, Float2 position
// and UChar4Normalized color in vertex slot 0, stride 12.
pub(crate) fn pipeline() -> Vec<u8> {
    fn fields(values: &[(u8, u32)]) -> Vec<u8> {
        let mut bytes = vec![values.len() as u8];
        for &(key, value) in values {
            bytes.extend([key, 4]);
            bytes.extend(value.to_le_bytes());
        }
        bytes
    }
    fn array(items: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = (items.len() as u32).to_le_bytes().to_vec();
        let mut offset = 4 + 4 * items.len() as u32;
        for item in items {
            bytes.extend(offset.to_le_bytes());
            offset += item.len() as u32;
        }
        bytes.extend(items.concat());
        bytes
    }
    let attrs = array(&[
        fields(&[(0, 0), (1, 29)]),
        fields(&[(0, 1), (1, 9), (2, 8)]),
    ]);
    let layout = array(&[fields(&[(0, 0), (3, 12)])]);
    let vertex = [
        fields(&[(0, 16), (1, 16 + attrs.len() as u32)]),
        vec![0; 3],
        attrs,
        layout,
    ]
    .concat();
    let colors = array(&[fields(&[(0, 0), (1, 80)])]);
    let desc = [
        fields(&[(1, 10), (2, 11), (3, 28), (8, 28 + vertex.len() as u32)]),
        vec![0; 3],
        vertex,
        colors,
    ]
    .concat();
    let len = desc.len() as u32;
    let total = 16 + len.next_multiple_of(4);
    let mut result: Vec<_> = [14, total, 9, len]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    result.extend(desc);
    result.resize(total as usize, 0);
    result
}

// Render into texture 2. Vertex/index data is in buffer 3. The first
// triangle is red, the second green. Scissor in target pixel coordinates.
pub(crate) fn segment(
    width: u32,
    height: u32,
    rect: [u32; 4],
    clear: bool,
    green: bool,
) -> Vec<u8> {
    let mut words = vec![0u32; 150];
    words[2..4].copy_from_slice(&[0x1a, 592]);
    words[23] = 2;
    words[28] = if clear { 0x10002 } else { 0x10001 };
    words[35] = 0x3ff00000; // clear blue
    words[37] = 0x3ff00000; // opaque
    words[146] = width;
    words[148] = height;
    words.extend([0x74, 12, 9, 0x82, 56]);
    for n in [0., 0., width as f64, height as f64, 0., 1.] {
        words.extend([n.to_bits() as u32, (n.to_bits() >> 32) as u32]);
    }
    words.extend([0x75, 40]);
    for n in rect {
        words.extend([n, 0]);
    }
    words.extend([0x7d, 28, 0, 1, 3, 16, 0]);
    if green {
        words.extend([0x7e, 20, 0, 64, 0, 7, 20, 3, 3, 3 | (128 << 16)]);
    } else {
        words.extend([1, 16, 3, 3 << 16]);
    }
    words[0] = words.len() as u32 * 4;
    words.into_iter().flat_map(u32::to_le_bytes).collect()
}

fn setup(gpu: &mut Gpu, shaders: Shaders<'_>) -> Result<()> {
    gpu.render_pipeline(
        9,
        &state::pipeline(9, &pipeline())?,
        shaders.vertex,
        Some(shaders.fragment),
    )?;
    geometry(gpu)
}

fn geometry(gpu: &mut Gpu) -> Result<()> {
    colored_triangles(gpu, [255, 0, 0, 255], [0, 255, 0, 255])
}

fn colored_triangles(gpu: &mut Gpu, first: [u8; 4], second: [u8; 4]) -> Result<()> {
    let file = memory::ram(PAGE)?;
    for (offset, color) in [(16, first), (64, second)] {
        // Oversized triangle covers the viewport, including all four corners.
        for (i, [x, y]) in [[-1.0f32, -1.0], [3.0, -1.0], [-1.0, 3.0]]
            .into_iter()
            .enumerate()
        {
            let mut vertex = Vec::from(x.to_le_bytes());
            vertex.extend(y.to_le_bytes());
            vertex.extend(color);
            file.write_all_at(&vertex, offset + 12 * i as u64)?;
        }
    }
    file.write_all_at(&[0, 0, 1, 0, 2, 0], 128)?;
    gpu.import(
        View::map(&file, &[0])?,
        &[BufferRange {
            id: 3,
            offset: 0,
            size: PAGE as u64,
        }],
    )
}

fn surface(
    gpu: &mut Gpu,
    width: u32,
    height: u32,
    scattered: bool,
    require_linear: bool,
) -> Result<(File, Placement)> {
    let len = (width as usize * height as usize * 4).next_multiple_of(PAGE);
    let file = memory::ram(len)?;
    let mut pages: Vec<_> = (0..len / PAGE).collect();
    if scattered {
        pages.reverse();
    }
    gpu.import(
        View::map(&file, &pages)?,
        &[BufferRange {
            id: 1,
            offset: 0,
            size: len as u64,
        }],
    )?;
    let placement = gpu.texture(
        2,
        abi::Texture2D {
            samples: 1,
            width,
            height,
            format: 80,
            usage: 5,
            storage: 0,
            swizzle: [2, 3, 4, 5],
        },
        Some(ImageLayout {
            buffer: 1,
            offset: 0,
            row_bytes: u64::from(width) * 4,
        }),
        AttachmentUse::LinearAllowed,
    )?;
    ensure!(
        !require_linear || placement == Placement::InPlace,
        "expected in-place render target"
    );
    Ok((file, placement))
}

pub fn verify(shaders: Shaders<'_>, scattered: bool, require_linear: bool) -> Result<()> {
    let mut gpu = Gpu::new()?;
    setup(&mut gpu, shaders)?;
    let (file, placement) = surface(&mut gpu, 256, 256, scattered, require_linear)?;
    let mut validation = state::pipeline(9, &pipeline())?;
    validation.rasterization_disabled = true;
    validation.fragment = None;
    validation.colors.clear();
    gpu.render_pipeline(8, &validation, shaders.vertex, None)?;
    gpu.texture(
        4,
        abi::Texture2D {
            samples: 1,
            width: 16,
            height: 16,
            format: 80,
            usage: 1,
            storage: 2,
            swizzle: [2, 3, 4, 5],
        },
        None,
        AttachmentUse::General,
    )?;
    let mut expected = vec![0; BYTES];
    let mut actual = vec![0; BYTES];
    let mut draws = Vec::new();
    let before = gpu.texture_copies();
    let mut previous_tags = None;
    for (green, rect, pixel) in [
        (false, [11, 10, 130, 102], [0, 0, 255, 255]),
        (true, [80, 48, 110, 152], [0, 255, 0, 255]),
    ] {
        if green {
            // A load must see both the prior draw and this intervening CPU write.
            expected[..4].copy_from_slice(&[9, 8, 7, 6]);
            file.write_all_at(&expected[..4], 0)?;
        } else {
            expected.as_chunks_mut::<4>().0.fill([255, 0, 0, 255]);
        }
        let mut commands = segment(256, 256, rect, !green, green);
        // Declare a buffer and a texture just after the render pass descriptor.
        let at = 8 + u32::from_le_bytes(commands[12..16].try_into()?) as usize;
        let declaration = [0x89, 24, 2, 0x30001, 3, 4];
        commands.splice(at..at, declaration.into_iter().flat_map(u32::to_le_bytes));
        let len = commands.len() as u32;
        commands[..4].copy_from_slice(&len.to_le_bytes());
        let mut draw = abi::decode(&commands)?;
        // A vertex-only draw can share this pass without changing any
        // pixels. Draw over the full target to catch accidental writes.
        use abi::render::Cmd;
        draw.ops.extend([
            abi::Op::Pipeline(8),
            abi::Op::Render(Cmd::Scissor([0, 0, 256, 256])),
            abi::Op::Render(Cmd::Draw {
                primitive: 3,
                start: 0,
                count: 3,
                instances: 1,
                base_instance: 0,
            }),
        ]);
        gpu.run(std::slice::from_ref(&draw))?;
        use metal2vulkan_runtime::BoundState::Render;
        let history = gpu.recent_commands();
        let Some([Render(color), Render(discard)]) = history.last().map(|cb| cb.first.as_slice())
        else {
            anyhow::bail!("missing render or discard pipeline tag");
        };
        ensure!(
            *color as u32 == 9 && *discard as u32 == 8 && color >> 32 != discard >> 32,
            "unexpected render tags {color:#x}, {discard:#x}"
        );
        let tags = (*color, *discard);
        ensure!(
            previous_tags.replace(tags).is_none_or(|last| last == tags),
            "render tags changed across draws"
        );
        draws.push(draw);
        let [x, y, w, h] = rect;
        for row in y..y + h {
            let offset = (row * 1024 + x * 4) as usize;
            let offset = if scattered {
                (PAGES - 1 - offset / PAGE) * PAGE + offset % PAGE
            } else {
                offset
            };
            expected[offset..offset + w as usize * 4]
                .as_chunks_mut::<4>()
                .0
                .fill(pixel);
        }
        file.read_exact_at(&mut actual, 0)?;
        let mismatch = expected.iter().zip(&actual).position(|(a, b)| a != b);
        ensure!(
            mismatch.is_none(),
            "draw green={green} mismatch at file byte {mismatch:?}"
        );
    }
    let copies = gpu.texture_copies() - before;
    ensure!(
        placement != Placement::InPlace || copies == 0,
        "unexpected in-place draw copies"
    );
    // With no intermediate CPU edit, one clear and two draws can share
    // a command buffer. Poison RAM so a skipped batch cannot pass.
    expected[..4].copy_from_slice(&[255, 0, 0, 255]);
    actual.fill(0xa5);
    file.write_all_at(&actual, 0)?;
    let before = gpu.texture_copies();
    gpu.run_batch(&draws)?;
    file.read_exact_at(&mut actual, 0)?;
    ensure!(actual == expected, "batched draw mismatch");
    let batched = gpu.texture_copies() - before;
    ensure!(
        batched <= u64::from(placement == Placement::Copied),
        "unexpected batch copies"
    );
    println!(
        "verified scissored draw, indexed load and CPU edit, scattered={scattered} {placement:?}, {copies} backing copies, {batched} batched"
    );
    Ok(())
}

/// Resolve a scissored draw to shared BGRA8 through a multisample view.
/// Exercise both store actions. The second pass must preserve the first.
pub fn verify_resolve(shaders: Shaders<'_>) -> Result<()> {
    let mut gpu = Gpu::new()?;
    let samples = gpu.max_samples();
    if samples == 1 {
        println!("skipped multisample resolve on a single-sample device");
        return Ok(());
    }
    let mut spec = state::pipeline(9, &pipeline())?;
    spec.samples = samples;
    gpu.render_pipeline(9, &spec, shaders.vertex, Some(shaders.fragment))?;
    geometry(&mut gpu)?;
    let (file, _) = surface(&mut gpu, 64, 64, false, false)?;
    gpu.texture(
        4,
        abi::Texture2D {
            samples,
            width: 64,
            height: 64,
            format: 80,
            usage: 4,
            storage: 0,
            swizzle: [2, 3, 4, 5],
        },
        None,
        AttachmentUse::General,
    )?;
    gpu.texture_view(5, 4, 80, 4, (0..1, 0..1), None)?;
    let mut pixels = [0u8; 64 * 64 * 4];
    for second in [false, true] {
        let x = if second { 32 } else { 0 };
        let mut cmd = segment(64, 64, [x, 0, 32, 64], !second, second);
        cmd[92..96].copy_from_slice(&5u32.to_le_bytes());
        cmd[96..100].copy_from_slice(&2u32.to_le_bytes());
        cmd[114] = if second { 2 } else { 3 };
        gpu.run(&[abi::decode(&cmd)?])?;
        file.read_exact_at(&mut pixels, 0)?;
        for (i, &pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
            let expected = if i % 64 < 32 {
                [0, 0, 255, 255]
            } else if second {
                [0, 255, 0, 255]
            } else {
                [255, 0, 0, 255]
            };
            ensure!(
                pixel == expected,
                "resolve pass second={second} pixel {i}: {pixel:?}"
            );
        }
    }
    println!("verified {samples}x BGRA8 view, store-and-resolve, load and resolve");
    Ok(())
}

/// Render into a shared RGBA16Float image beside either a discarded
/// memoryless target or an ordinary persistent target. Exercise both
/// directions of the transition without giving the CPU a chance to help.
pub fn verify_direct(
    shaders: Shaders<'_>,
    require_linear: bool,
    sample: Option<&[u8]>,
    fixtures: Option<&Path>,
) -> Result<()> {
    verify_pair(Gpu::new()?, shaders, require_linear, sample, false, None)?;
    if !cfg!(pvg_linear) {
        let mut gpu = Gpu::new()?;
        if gpu.enable_ordered_color() {
            verify_pair(gpu, shaders, true, sample, true, fixtures)?;
        }
    }
    Ok(())
}

fn verify_pair(
    mut gpu: Gpu,
    shaders: Shaders<'_>,
    require_direct: bool,
    sample: Option<&[u8]>,
    ordered: bool,
    fixtures: Option<&Path>,
) -> Result<()> {
    use abi::{
        Op,
        render::{Cmd, Load},
    };
    let mut desc = state::pipeline(9, &pipeline())?;
    let color = desc.colors.get_mut(&0).unwrap();
    color.format = 115;
    let mut second = *color;
    second.mask = 0;
    desc.colors.insert(1, second);
    gpu.render_pipeline(9, &desc, shaders.vertex, Some(shaders.fragment))?;
    geometry(&mut gpu)?;
    let spec = abi::Texture2D {
        samples: 1,
        width: 256,
        height: 128,
        format: 115,
        usage: 5,
        storage: 1,
        swizzle: [2, 3, 4, 5],
    };
    let shared = |gpu: &mut Gpu, buffer, texture| -> Result<std::fs::File> {
        let file = memory::ram(BYTES)?;
        let pages: Vec<_> = (0..PAGES).rev().collect();
        gpu.import(
            View::map(&file, &pages)?,
            &[BufferRange {
                id: buffer,
                offset: 0,
                size: BYTES as u64,
            }],
        )?;
        gpu.texture(
            texture,
            spec,
            Some(ImageLayout {
                buffer,
                offset: 0,
                row_bytes: 2048,
            }),
            AttachmentUse::Adaptive,
        )?;
        Ok(file)
    };
    let file = shared(&mut gpu, 1, 2)?;
    let temporary = abi::Texture2D { storage: 3, ..spec };
    gpu.texture(4, temporary, None, AttachmentUse::DiscardedColor)?;
    gpu.texture(
        5,
        abi::Texture2D { storage: 2, ..spec },
        None,
        AttachmentUse::General,
    )?;
    let draw = |x, clear, green, id| -> Result<Segment> {
        let mut s = abi::decode(&segment(256, 128, [x, 0, 48, 128], clear, green))?;
        s.ops.insert(
            1,
            Op::Render(Cmd::Color {
                location: [0, 0, 0],
                slot: 1,
                id,
                load: Load::Discard,
                store: id == 5,
                resolve: None,
            }),
        );
        Ok(s)
    };
    let mut actual = vec![0; BYTES];
    // Half-float 1.0 is 0x3c00. Full-height stripes have identical
    // expected bytes on each of the 16 reverse-mapped pages.
    let blue = [0, 0, 0, 0, 0, 60, 0, 60];
    let red = [0, 60, 0, 0, 0, 0, 0, 60];
    let green = [0, 0, 0, 60, 0, 0, 0, 60];
    let edit = [9, 8, 7, 6, 5, 4, 3, 2];
    let mut expected = vec![blue; BYTES / 8];
    let mut verify = |expected: &[[u8; 8]]| -> Result<()> {
        file.read_exact_at(&mut actual, 0)?;
        let bad = actual
            .as_chunks::<8>()
            .0
            .iter()
            .zip(expected)
            .position(|(a, b)| a != b);
        ensure!(bad.is_none(), "RGBA16Float mismatch at pixel {bad:?}");
        Ok(())
    };
    let first = draw(0, true, false, 4)?;
    gpu.run(&[first])?;
    for row in expected.as_chunks_mut::<256>().0 {
        row[..48].fill(red);
    }
    verify(&expected)?;
    // WindowServer drops and recreates the memoryless color between frames.
    gpu.delete(4);
    gpu.texture(4, temporary, None, AttachmentUse::DiscardedColor)?;
    expected[255] = edit;
    file.write_all_at(&edit, 255 * 8)?;
    if ordered {
        wait_for_variant(&gpu, &draw(48, false, true, 4)?)?;
    }
    let before = gpu.texture_copies();
    gpu.run(&[draw(48, false, true, 4)?])?;
    let copies = gpu.texture_copies() - before;
    ensure!(
        !require_direct || copies == 0,
        "unexpected RGBA16Float copies {copies}"
    );
    for row in expected.as_chunks_mut::<256>().0 {
        row[48..96].fill(green);
    }
    verify(&expected)?;
    if ordered {
        // No attachment remains to set the sample count. Recycle the
        // pipeline ID while the first variant can still be compiling.
        desc.colors.remove(&1);
        gpu.delete_object(1007, 9);
        gpu.render_pipeline(9, &desc, shaders.vertex, Some(shaders.fragment))?;
        let single = abi::decode(&segment(256, 128, [96, 0, 48, 128], false, false))?;
        let before = gpu.texture_copies();
        gpu.run(std::slice::from_ref(&single))?;
        ensure!(
            gpu.texture_copies() - before == 2,
            "cold pipeline did not fall back"
        );
        for row in expected.as_chunks_mut::<256>().0 {
            row[96..144].fill(red);
        }
        verify(&expected)?;
        gpu.delete_object(1007, 9);
        gpu.render_pipeline(9, &desc, shaders.vertex, Some(shaders.fragment))?;
        // Leave this stripe green so restoring the old rows over the
        // first red draw of the mixed batch below is observable.
        let single = abi::decode(&segment(256, 128, [96, 0, 48, 128], false, true))?;
        wait_for_variant(&gpu, &single)?;
        let before = gpu.texture_copies();
        gpu.run(&[single])?;
        ensure!(
            gpu.texture_copies() == before,
            "unexpected single-color copies"
        );
        for row in expected.as_chunks_mut::<256>().0 {
            row[96..144].fill(green);
        }
        verify(&expected)?;
        desc.colors.insert(1, second);
        gpu.delete_object(1007, 9);
        gpu.render_pipeline(9, &desc, shaders.vertex, Some(shaders.fragment))?;
        wait_for_variant(&gpu, &draw(96, false, false, 4)?)?;
    }
    if !cfg!(pvg_linear) && copies == 2 {
        // A bad successor must retire the upload without executing the
        // first draw. A CPU edit after the failure must reach the retry.
        let mut invalid = draw(144, false, true, 5)?;
        invalid.ops.insert(2, Op::Pipeline(u32::MAX));
        let before = gpu.texture_copies();
        let mut partial = draw(144, false, true, 5)?;
        partial.encoder = abi::Encoder::Render {
            width: 192,
            height: 128,
        };
        drop(gpu.record_group(&[draw(96, false, false, 4)?, partial], 0)?);
        ensure!(gpu.texture_copies() == before, "split a same-color pair");
        ensure!(
            gpu.record_group(
                &[
                    draw(96, false, false, 4)?,
                    invalid,
                    draw(192, false, false, 4)?
                ],
                0
            )
            .is_err(),
            "invalid pipeline was accepted"
        );
        ensure!(
            gpu.texture_copies() - before == 1,
            "expected only a read-only restore on failed recording"
        );
        verify(&expected)?;
        expected[254] = edit;
        file.write_all_at(&edit, 254 * 8)?;
    }
    let before = gpu.texture_copies();
    let recording = gpu.record_group(
        &[
            draw(96, false, false, 4)?,
            draw(144, false, true, 5)?,
            draw(192, false, false, 4)?,
        ],
        0,
    )?;
    gpu.retire(gpu.enqueue(recording, 0, || {})?)?;
    let mixed = gpu.texture_copies() - before;
    for row in expected.as_chunks_mut::<256>().0 {
        row[96..144].fill(red);
        row[144..192].fill(green);
        row[192..240].fill(red);
    }
    verify(&expected)?;
    if ordered {
        // Reuse the general image after a direct write to its backing.
        // The last load must see the middle stripe in the shared rows.
        let passes = [
            draw(96, false, true, 5)?,
            draw(144, false, false, 4)?,
            draw(192, false, true, 5)?,
        ];
        let before = gpu.texture_copies();
        let recording = gpu.record(&passes)?;
        gpu.retire(gpu.enqueue(recording, 0, || {})?)?;
        for row in expected.as_chunks_mut::<256>().0 {
            row[96..144].fill(green);
            row[144..192].fill(red);
            row[192..240].fill(green);
        }
        verify(&expected)?;
        ensure!(
            gpu.texture_copies() - before == 4,
            "expected a restore and store for each general pass"
        );
        println!("verified shared color writes between two general passes");

        // WindowServer interleaves passes on different surfaces. Keep
        // both middle stripes on the ordinary image, but the other
        // surface must still use direct writes with no backing copies.
        let other = shared(&mut gpu, 7, 8)?;
        let mut separate = draw(0, false, false, 4)?;
        let Op::Render(Cmd::Color { id, .. }) = &mut separate.ops[0] else {
            unreachable!()
        };
        *id = 8;
        let passes = [
            draw(48, false, false, 5)?,
            draw(96, false, false, 4)?,
            separate,
            draw(144, false, true, 4)?,
            draw(192, false, false, 5)?,
        ];
        let before = gpu.texture_copies();
        let recording = gpu.record_group(&passes, 0)?;
        gpu.retire(gpu.enqueue(recording, 0, || {})?)?;
        for row in expected.as_chunks_mut::<256>().0 {
            row[48..144].fill(red);
            row[144..192].fill(green);
            row[192..240].fill(red);
        }
        verify(&expected)?;
        let mut pixel = [0; 8];
        other.read_exact_at(&mut pixel, 0)?;
        ensure!(pixel == red, "missing draw on the second surface");
        ensure!(
            gpu.texture_copies() - before == 2,
            "unexpected copies between grouped color passes"
        );
        println!("verified interleaved color passes with a single restore and store");
    }
    if let Some(kernel) = sample {
        verify_sampling(
            &mut gpu,
            &file,
            kernel,
            draw(0, false, false, 4)?,
            require_direct,
        )?;
        verify(&expected)?;
    }
    if ordered {
        if let Some(dir) = fixtures {
            // exf_fetch_blend uses the pixel center and the old color.
            // Each overlapping fragment must see the previous store.
            let fetch = std::fs::read(dir.join("exf_fetch_blend.air"))?;
            gpu.check_air_pipeline(17, &desc, shaders.vertex, &fetch)?;
            verify_overlap(&mut gpu, &file, draw, 17)?;
            println!("verified ordered framebuffer fetch with overlapping fragments");
            let discard = std::fs::read(dir.join("smw_unread.air"))?;
            gpu.check_air_pipeline(18, &desc, shaders.vertex, &discard)?;
            verify_discard(&mut gpu, &file, draw(0, false, false, 4)?)?;
        }
        let c = desc.colors.get_mut(&0).unwrap();
        c.blend = true;
        c.src_rgb = 1;
        c.src_alpha = 1;
        c.dst_rgb = 5;
        c.dst_alpha = 5;
        gpu.render_pipeline(16, &desc, shaders.vertex, Some(shaders.fragment))?;
        verify_overlap(&mut gpu, &file, draw, 16)?;
        println!("verified ordered RGBA16Float source-over against fixed-function blending");
        gpu.delete(3);
        geometry(&mut gpu)?;
        file.write_all_at(expected.as_flattened(), 0)?;
    }
    // Creating a view pins the parent to the general image, including
    // later passes that would otherwise select the alternate image.
    gpu.texture_view(6, 2, spec.format, 2, (0..1, 0..1), None)?;
    let before = gpu.texture_copies();
    gpu.run(&[draw(0, false, true, 4)?])?;
    for row in expected.as_chunks_mut::<256>().0 {
        row[..48].fill(green);
    }
    verify(&expected)?;
    if require_direct || copies == 2 {
        ensure!(
            mixed == 2,
            "expected one restore and one store on the persistent pair"
        );
        ensure!(
            gpu.texture_copies() - before == 2,
            "view bypassed its parent"
        );
    }
    println!(
        "verified RGBA16Float memoryless pair, CPU edit, persistent and view fallback, {copies} backing copies on reload, {mixed} in batch"
    );
    if ordered {
        ensure!(
            gpu.quiesce(std::time::Duration::from_secs(5)),
            "ordered compiler did not retire"
        );
    }
    Ok(())
}

// Only the offline check waits for compilation. A cold live pass must
// instead be able to run immediately with the original pipeline.
fn wait_for_variant(gpu: &Gpu, pass: &Segment) -> Result<()> {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    while gpu.ordered_target(&pass.ops, true).is_none() {
        ensure!(
            gpu.ordered_target(&pass.ops, false).is_some(),
            "ordered pass rejected"
        );
        ensure!(
            start.elapsed() < Duration::from_secs(10),
            "ordered pipeline timed out"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

fn verify_overlap(
    gpu: &mut Gpu,
    file: &File,
    draw: impl Fn(u32, bool, bool, u32) -> Result<Segment>,
    pipeline: u32,
) -> Result<()> {
    // A persistent second attachment forces the ordinary render path.
    // Compare overlapping triangles pixel for pixel with the same draw
    // on the shared image, including the untouched columns.
    let pass = |target| -> Result<Segment> {
        let mut pair = draw(0, false, false, target)?;
        pair.ops
            .extend(draw(24, false, true, target)?.ops.into_iter().skip(2));
        for op in &mut pair.ops {
            if let abi::Op::Pipeline(id) = op {
                *id = pipeline;
            }
        }
        Ok(pair)
    };
    let reference = pass(5)?;
    let direct = pass(4)?;
    ensure!(gpu.ordered_target(&reference.ops, false).is_none());
    wait_for_variant(gpu, &direct)?;
    let mut seed = vec![0; BYTES];
    let mut expected = vec![0; BYTES];
    let mut actual = vec![0; BYTES];
    for n in 0..8u8 {
        gpu.delete(3);
        colored_triangles(
            gpu,
            [31, 13, n * 6, n * 23 + 32],
            [n * 11, 30, 16, 217 - n * 8],
        )?;
        for (i, word) in seed.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *word = (0x2400u16 + ((i * 2017 + n as usize) & 8191) as u16).to_le_bytes();
        }
        for (segment, output, copies) in [(&reference, &mut expected, 2), (&direct, &mut actual, 0)]
        {
            file.write_all_at(&seed, 0)?;
            let before = gpu.texture_copies();
            gpu.run(std::slice::from_ref(segment))?;
            ensure!(
                gpu.texture_copies() - before == copies,
                "wrong blend placement"
            );
            file.read_exact_at(output, 0)?;
        }
        ensure!(expected != seed, "reference blend had no effect");
        let bad = expected.iter().zip(&actual).position(|(a, b)| a != b);
        ensure!(
            bad.is_none(),
            "ordered pipeline {pipeline} case {n} differs at byte {bad:?}"
        );
    }
    Ok(())
}

fn verify_discard(gpu: &mut Gpu, file: &File, mut draw: Segment) -> Result<()> {
    use abi::{
        Op,
        render::{Cmd, Stage},
    };
    // smw_unread discards every fourth column. The buffer's first eight
    // bytes are zero, so the remaining pixels get transparent black.
    let pipeline = draw
        .ops
        .iter()
        .position(|op| matches!(op, Op::Pipeline(_)))
        .unwrap();
    draw.ops[pipeline] = Op::Pipeline(18);
    draw.ops.insert(
        pipeline + 1,
        Op::Render(Cmd::Buffer {
            stage: Stage::Fragment,
            slot: 0,
            id: 3,
            offset: 0,
        }),
    );
    wait_for_variant(gpu, &draw)?;
    let white = [0, 60, 0, 60, 0, 60, 0, 60];
    let mut pixels = vec![white; BYTES / 8];
    file.write_all_at(pixels.as_flattened(), 0)?;
    let before = gpu.texture_copies();
    gpu.run(&[draw])?;
    ensure!(
        gpu.texture_copies() == before,
        "discard fell back to a tiled color"
    );
    file.read_exact_at(pixels.as_flattened_mut(), 0)?;
    for (i, &pixel) in pixels.iter().enumerate() {
        let keep = i % 256 >= 48 || i % 4 == 0;
        ensure!(
            pixel == if keep { white } else { [0; 8] },
            "bad discard at pixel {i}"
        );
    }
    println!("verified ordered RGBA16Float fragment discards");
    Ok(())
}

// compute_sample uses negative x coordinates. All four threads therefore
// read column zero with clamp-to-edge, regardless of the backing page order.
fn verify_sampling(
    gpu: &mut Gpu,
    file: &File,
    kernel: &[u8],
    red_draw: Segment,
    require_linear: bool,
) -> Result<()> {
    use abi::Op;
    gpu.pipeline(12, kernel)?;
    gpu.sampler(
        13,
        state::Sampler {
            lod_min: 0.,
            lod_max: 1.,
            lod_average: false,
            normalized: true,
            min: 0,
            mag: 0,
            mip: 0,
            address: [0; 3],
            anisotropy: 1,
            compare: 0,
            border: 0,
        },
    )?;
    let out = memory::ram(PAGE)?;
    gpu.import(
        View::map(&out, &[0])?,
        &[BufferRange {
            id: 14,
            offset: 0,
            size: PAGE as u64,
        }],
    )?;
    let sample = |id| Segment {
        encoder: abi::Encoder::Compute,
        ops: vec![
            Op::Pipeline(12),
            Op::Texture { slot: 0, id },
            Op::Sampler { slot: 0, id: 13 },
            Op::Buffer {
                slot: 0,
                id: 14,
                offset: 0,
            },
            Op::Dispatch {
                groups: [1; 3],
                threads: [4, 1, 1],
            },
        ],
    };
    let verify = |pixel: [u8; 4]| -> Result<()> {
        let mut data = [0; 16];
        out.read_exact_at(&mut data, 0)?;
        ensure!(
            data.as_chunks::<4>().0 == [pixel; 4],
            "wrong texture samples {data:?}"
        );
        Ok(())
    };
    let before = gpu.texture_copies();
    gpu.run(&[sample(2)])?;
    let copies = gpu.texture_copies() - before;
    ensure!(!require_linear || copies == 0, "unexpected sampled restore");
    verify([255, 0, 0, 255])?;
    for y in 0..128 {
        file.write_all_at(&[0, 0, 0, 60, 0, 0, 0, 60], y * 2048)?;
    }
    gpu.run(&[sample(2)])?;
    verify([0, 255, 0, 255])?;
    gpu.run_batch(&[red_draw, sample(2)])?;
    verify([255, 0, 0, 255])?;
    let before = gpu.texture_copies();
    let placement = gpu.texture(
        15,
        abi::Texture2D {
            usage: 1,
            storage: 0,
            ..gpu.texture_info(2)?
        },
        Some(ImageLayout {
            buffer: 1,
            offset: 0,
            row_bytes: 2048,
        }),
        AttachmentUse::BufferTexture,
    )?;
    ensure!(
        placement == Placement::Copied && gpu.texture_copies() == before,
        "unexpected synchronous sample setup"
    );
    for (texel, rgba) in [
        ([0, 0, 0, 60, 0, 0, 0, 60], [0, 255, 0, 255]),
        ([0, 60, 0, 0, 0, 0, 0, 60], [255, 0, 0, 255]),
    ] {
        for y in 0..128 {
            file.write_all_at(&texel, y * 2048)?;
        }
        gpu.run(&[sample(15)])?;
        verify(rgba)?;
    }
    ensure!(
        gpu.texture_copies() == before + 2,
        "sample did not reload shared rows"
    );
    gpu.delete(15);
    println!("verified small buffer texture uploads after two CPU edits");

    // WindowServer repeatedly binds a shader-read BGRA view of a live
    // IOSurface owned by another task. Check both a new guest ID and an
    // edit made after the view has already been sampled.
    // The 4 MiB tile also loses its last guest binding between samples.
    for (width, height) in [(2496, 448), (1024, 1024)] {
        let pitch = u64::from(width) * 4;
        let size = pitch * u64::from(height);
        let pages: Vec<_> = (0..size).step_by(PAGE).collect();
        let surface = crate::gpu::SurfaceBuffer::default();
        let pixels = memory::ram(size as usize)?;
        let mut owner = gpu.task();
        owner.import_surface(&surface, 1, &pages, size, || {
            View::map(&pixels, &(0..pages.len()).collect::<Vec<_>>())
        })?;
        for id in [15, 16] {
            gpu.import_surface(&surface, id, &pages, size, || {
                anyhow::bail!("remapped a live IOSurface")
            })?;
            gpu.texture(
                id,
                abi::Texture2D {
                    samples: 1,
                    width,
                    height,
                    format: 80,
                    usage: 1,
                    storage: 1,
                    swizzle: [2, 3, 4, 5],
                },
                Some(ImageLayout {
                    buffer: id,
                    offset: 0,
                    row_bytes: pitch,
                }),
                AttachmentUse::surface(),
            )?;
            for bgra in [[0, 0, 255, 255], [255, 0, 0, 255]] {
                for row in 0..u64::from(height) {
                    pixels.write_all_at(&bgra, row * pitch)?;
                }
                gpu.run(&[sample(id)])?;
                verify([bgra[2], bgra[1], bgra[0], bgra[3]])?;
            }
            if width == 1024 && id == 15 && gpu.is_gb10() {
                owner.delete(1);
            }
            gpu.delete(id);
        }
    }
    println!("verified BGRA IOSurface samples across CPU edits and guest ID changes");
    println!(
        "verified RGBA16Float samples after CPU edits and same-batch color writes, {copies} backing copies on first read"
    );
    Ok(())
}

/// One reused BGRA8 target. Alternate green and red to detect a skipped draw.
pub fn bench(shaders: Option<Shaders<'_>>, require_linear: bool) -> Result<()> {
    let mut gpu = Gpu::new()?;
    let (width, height) = (2752, 2064);
    let bytes = (width * height * 4) as usize;
    let (file, placement) = surface(&mut gpu, width, height, false, require_linear)?;
    if let Some(shaders) = shaders {
        setup(&mut gpu, shaders)?;
        let commands: Result<Vec<Segment>> = [true, false]
            .into_iter()
            .map(|green| abi::decode(&segment(width, height, [0, 0, width, height], false, green)))
            .collect();
        let commands = commands?;
        println!("{width}x{height} BGRA8 load+draw+store {placement:?}");
        crate::replay::measure(&mut gpu, 200, |gpu, n| {
            gpu.run(std::slice::from_ref(&commands[n % 2]))
        })?;
    } else {
        println!("{width}x{height} BGRA8 clear+store {placement:?}");
        crate::replay::measure(&mut gpu, 200, |gpu, n| {
            let red = (n % 2) as f64;
            gpu.clear(&[2], [red, 1.0 - red, 0.0, 1.0])
        })?;
    }
    let mut ram = vec![0; bytes.next_multiple_of(PAGE)];
    file.read_exact_at(&mut ram, 0)?;
    ensure!(
        ram[..bytes]
            .as_chunks::<4>()
            .0
            .iter()
            .all(|&p| p == [0, 0, 255, 255])
            && ram[bytes..].iter().all(|&v| v == 0),
        "benchmark verification failed"
    );
    Ok(())
}
