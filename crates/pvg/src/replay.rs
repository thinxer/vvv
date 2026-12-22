//! Offline capture replay, benchmarks and GPU checks.
use crate::{
    check,
    fixture::{Frame, Workload},
    gpu::{AttachmentUse, Gpu},
    live,
    memory::{self, BufferRange, ImageLayout, PAGE, View},
};
use anyhow::{Context, Result, bail, ensure};
use std::{env, fs, path::Path, time::Instant};

fn replay(mut frame: Frame, iterations: usize, batch: bool) -> Result<()> {
    ensure!(
        (1..=100_000).contains(&iterations),
        "iterations must be in 1..=100000"
    );
    let mut gpu = Gpu::new()?;
    for (&id, &function) in &frame.kernels {
        gpu.pipeline(id, &frame.functions[&function])?;
    }
    for (&id, &sampler) in &frame.samplers {
        gpu.sampler(id, sampler)?;
    }
    for (&id, spec) in &frame.graphics {
        gpu.render_pipeline(
            id,
            spec,
            &frame.functions[&spec.vertex],
            spec.fragment.map(|f| frame.functions[&f].as_slice()),
        )?;
    }
    for (&id, &size) in &frame.buffers {
        import(&mut gpu, id, size)?;
    }
    let mixed = frame.mixed_targets();
    for (&id, &desc) in &frame.textures {
        // For the comparison, give the managed render surfaces synthetic
        // packed guest storage. The capture doesn't record IOSurface layouts.
        let layout = if desc.storage == 1 && desc.usage & 4 != 0 {
            ensure!(desc.format == 115, "expected RGBA16Float managed target");
            let pitch = u64::from(desc.width) * 8;
            let bytes = pitch
                .checked_mul(desc.height.into())
                .context("oversized render target")?;
            ensure!(bytes <= 256 << 20, "oversized render target");
            import(&mut gpu, id, bytes as usize)?;
            Some(ImageLayout {
                buffer: id,
                offset: 0,
                row_bytes: pitch,
            })
        } else {
            None
        };
        let policy = if layout.is_some() && AttachmentUse::surface() == AttachmentUse::Adaptive {
            AttachmentUse::Adaptive
        } else if mixed.contains(&id) {
            AttachmentUse::General
        } else {
            AttachmentUse::LinearAllowed
        };
        let placement = gpu.texture(id, desc, layout, policy)?;
        if layout.is_some() {
            println!("render surface {id} {placement:?} {policy:?}");
        }
    }
    measure(&mut gpu, iterations, |gpu, _| {
        frame.decode_again()?;
        if batch {
            gpu.run_batch(&frame.segments)
        } else {
            gpu.run(&frame.segments)
        }
    })
}

fn import(gpu: &mut Gpu, id: u32, size: usize) -> Result<()> {
    let len = size.next_multiple_of(PAGE);
    let file = memory::ram(len)?;
    let pages: Vec<_> = (0..len / PAGE).collect();
    gpu.import(
        View::map(&file, &pages)?,
        &[BufferRange {
            id,
            offset: 0,
            size: size as u64,
        }],
    )
}

/// Measure end-to-end wall time with one completed workload per sample.
pub(crate) fn measure(
    gpu: &mut Gpu,
    iterations: usize,
    mut run: impl FnMut(&mut Gpu, usize) -> Result<()>,
) -> Result<()> {
    for n in 0..10 {
        run(gpu, n)?;
    }
    let mut samples = Vec::with_capacity(iterations);
    let before = gpu.submissions();
    let copies = gpu.texture_copies();
    let (over, fetch) = gpu.copy_bytes();
    for n in 0..iterations {
        let start = Instant::now();
        run(gpu, n)?;
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let submissions = gpu.submissions() - before;
    let copies = gpu.texture_copies() - copies;
    let (after_over, after_fetch) = gpu.copy_bytes();
    println!(
        "{} backing bytes, {} attachment read bytes",
        after_over - over,
        after_fetch - fetch
    );
    samples.sort_by(f64::total_cmp);
    let percentile = |p: usize| samples[(iterations * p).div_ceil(100) - 1];
    println!(
        "{iterations} iterations, {submissions} Vulkan submissions, {copies} backing copies, wall time through completion mean {:.3} ms, p50 {:.3} ms, p95 {:.3} ms",
        samples.iter().sum::<f64>() / iterations as f64,
        percentile(50),
        percentile(95)
    );
    Ok(())
}

pub fn replay_cli() -> Result<()> {
    let result = run_cli();
    result.and(Gpu::wait_for_devices())
}

fn run_cli() -> Result<()> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    match args.as_slice() {
        ["serve", path] => live::serve(Path::new(path)),
        ["jump-flood", path, "--edges"] => check::jump::edges(Path::new(path)),
        ["jump-flood", path] => check::jump::verify(Path::new(path)),
        [mode @ ("check" | "check-linear"), "--bench-clear"] => {
            check::draw::bench(None, *mode == "check-linear")
        }
        [
            mode @ ("check" | "check-linear"),
            kernel,
            vertex,
            fragment,
            sample @ ..,
        ] if sample.len() <= 4 => {
            let require_linear = *mode == "check-linear";
            let shaders = check::draw::Shaders {
                vertex: &fs::read(vertex)?,
                fragment: &fs::read(fragment)?,
            };
            if *kernel == "--bench-draw" {
                check::draw::bench(Some(shaders), require_linear)
            } else {
                let kernel = fs::read(kernel)?;
                check::run(&kernel, require_linear)?;
                if let Some(arguments) = sample.get(2) {
                    live::check_tables(&fs::read(arguments)?, &kernel)?;
                }
                if let Some(write) = sample.get(1) {
                    check::verify_readback(&fs::read(write)?)?;
                }
                for scattered in [false, true] {
                    check::draw::verify(shaders, scattered, require_linear)?;
                }
                check::draw::verify_resolve(shaders)?;
                let fixtures = sample.get(3).map(Path::new);
                let sample = sample.first().map(fs::read).transpose()?;
                check::draw::verify_direct(shaders, require_linear, sample.as_deref(), fixtures)
            }
        }
        [
            action @ ("inspect" | "blur" | "render" | "render-linear"),
            path,
            rest @ ..,
        ] => {
            let workload = match (*action, rest) {
                ("blur", _) | ("inspect", []) => Workload::Blur,
                ("render" | "render-linear", _) | ("inspect", ["render"]) => Workload::Render,
                _ => bail!("unexpected arguments"),
            };
            let frame = Frame::load(Path::new(path), workload)?;
            println!(
                "{workload:?} segments {}/{}, draws {}, dispatches {}, pipelines {}, samplers {}, buffers {}, textures {}",
                frame.segments.len(),
                frame.commands,
                frame.draws(),
                frame.dispatches(),
                frame.kernels.len() + frame.graphics.len(),
                frame.samplers.len(),
                frame.buffers.len(),
                frame.textures.len()
            );
            if *action == "inspect" {
                return Ok(());
            }
            let (rest, batch) = match rest.strip_suffix(&["--batch"]) {
                Some(args) => (args, true),
                None => (rest, false),
            };
            let iterations = match rest {
                [] => 100,
                [n] => n.parse()?,
                _ => bail!("unexpected arguments"),
            };
            if batch {
                println!("offline batch, one command buffer per iteration");
            }
            replay(frame, iterations, batch)
        }
        _ => bail!(
            "usage: vvv-pvg-replay serve SOCKET | (check|check-linear) (--bench-clear | (COMPUTE_ADD.metallib|--bench-draw) VERTEX.metallib FRAGMENT.metallib [COMPUTE_SAMPLE.metallib [COMPUTE_TEXWRITE.metallib [ARGUMENT_PROBE.metallib [AIR_FIXTURES]]]]) | jump-flood DIR [--edges] | inspect DIR [render] | (blur|render|render-linear) DIR [ITERATIONS] [--batch]"
        ),
    }
}
