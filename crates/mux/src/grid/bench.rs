//! Run with cargo test --release -p vvv-mux bench_grid -- --ignored --nocapture --test-threads=1
use super::*;
use cuda_scanout::Frame;
use std::{os::fd::OwnedFd, sync::Mutex, time::Instant};
use vvv_bridge_proto::shm::{LeasePool, Mapping, MappingCache};

enum Source {
    Device(Arc<DmabufBuffer>),
    Lease(OwnedFd, Format),
}

impl Source {
    fn frame(&self, w: u32, h: u32) -> Result<Arc<DmabufBuffer>> {
        self.publish(w, h, None)
    }

    fn publish(
        &self,
        w: u32,
        h: u32,
        cache: Option<&mut MappingCache>,
    ) -> Result<Arc<DmabufBuffer>> {
        match self {
            Self::Device(frame) => Ok(Arc::new((**frame).clone())),
            Self::Lease(fd, format) => {
                // SAFETY: the published descriptor holds the immutable frame.
                let mapping = unsafe {
                    match cache {
                        Some(cache) => cache.map(fd.try_clone()?, w, h, *format)?,
                        None => Mapping::with_format(fd.try_clone()?, w, h, *format)?,
                    }
                };
                Ok(Arc::new(DmabufBuffer::from_lease(
                    w, h, mapping, *format, None,
                )?))
            }
        }
    }
}

fn source(w: u32, h: u32, format: Option<Format>, seed: u8) -> Result<Source> {
    let len = format.unwrap_or(Format::Bgra).len(w, h).unwrap();
    let data: Vec<u8> = (0..len)
        .map(|i| seed.wrapping_add((i * 37) as u8))
        .collect();
    if let Some(format) = format {
        let fd = LeasePool::default().publish(&data)?.unwrap();
        Ok(Source::Lease(fd, format))
    } else {
        let mut src = Frame::allocate(w, h)?;
        src.upload_rgba(
            Rect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            },
            &data,
        )?;
        Ok(Source::Device(Arc::new(DmabufBuffer::from_fitted(
            Arc::new(Mutex::new(src)),
        ))))
    }
}

#[test]
#[ignore = "requires CUDA"]
fn bench_grid() -> Result<()> {
    assert!(GridCompositor::available());
    for (count, active, w, h) in [
        (1, 1, 3840, 2160),
        (9, 9, 1920, 1080),
        (4, 4, 3840, 2160),
        (9, 9, 3840, 2160),
        (9, 1, 3840, 2160),
    ] {
        let grid = Grid::new((1920, 1080), count, 0);
        let guests: Vec<_> = (0..count)
            .map(|i| Guest {
                name: format!("guest{i}"),
                socket: Default::default(),
                shm: false,
                max_fps: 60,
                vmapple: None,
                supervisor_pid: 1,
            })
            .collect();
        let memory = vec![Memory::default(); count];
        let r = grid.previews[0];
        let (_, _, fw, fh) = viewport(w as usize, h as usize, r.width as usize, r.height as usize);
        for format in [
            None,
            Some(Format::Bgra),
            Some(Format::Nv12),
            Some(Format::Bt2020Pq10),
        ] {
            for cached in [false, true] {
                if format.is_none() && cached {
                    continue;
                }
                let mut caches = (0..count)
                    .map(|_| MappingCache::default())
                    .collect::<Vec<_>>();
                let mut renderer = Renderer::default();
                renderer.set_hdr(format == Some(Format::Bt2020Pq10));
                // Rotate distinct source buffers and keep the last published canvas alive.
                let frames = (0..2 * count)
                    .map(|i| source(w, h, format, i as u8))
                    .collect::<Result<Vec<_>>>()?;
                let mut current = frames[..count]
                    .iter()
                    .map(|src| Ok(Some((0, src.frame(w, h)?))))
                    .collect::<Result<Vec<_>>>()?;
                let mut previous = None;
                let mut times = Vec::new();
                let mut total = Vec::new();
                for seq in 1..=110 {
                    let offset = (seq as usize % 2) * count;
                    let begin = Instant::now();
                    // Each present carries a new lease, alternating two backings per guest.
                    for (i, slot) in current.iter_mut().take(active).enumerate() {
                        *slot = Some((
                            seq,
                            frames[offset + i].publish(w, h, cached.then_some(&mut caches[i]))?,
                        ));
                    }
                    let start = Instant::now();
                    let next = renderer
                        .render(&grid, &guests, 0, &current, &memory)?
                        .unwrap();
                    let ms = start.elapsed().as_secs_f64() * 1000.;
                    std::hint::black_box(previous.replace(next));
                    let elapsed = begin.elapsed().as_secs_f64() * 1000.;
                    if seq > 10 {
                        total.push(elapsed);
                        times.push(ms);
                    }
                }
                times.sort_by(f64::total_cmp);
                total.sort_by(f64::total_cmp);
                println!(
                    "{active}/{count} {w}x{h} -> {fw}x{fh} {format:?} cached={cached} \
                     median={:.3}ms p95={:.3}ms total={:.3}ms total_p95={:.3}ms",
                    times[49], times[94], total[49], total[94]
                );
            }
        }
    }
    Ok(())
}

/// Exercise the last 1x1 neighbor and the reverse transition at a 60 Hz cadence.
#[test]
#[ignore = "requires CUDA"]
fn bench_grid_expansion() -> Result<()> {
    let (w, h) = (2752, 2064);
    let size = (w as u16, h as u16);
    let count = 4;
    let focus = 3;
    let grid = Grid::new(size, count, focus);
    let guests: Vec<_> = (0..count)
        .map(|i| Guest {
            name: format!("guest-{i}"),
            socket: Default::default(),
            shm: false,
            max_fps: 60,
            vmapple: Some(i == focus),
            supervisor_pid: 1,
        })
        .collect();
    let memory = vec![Memory::default(); count];
    let mut inputs = Vec::new();
    for i in 0..count {
        let format = (i > 0).then_some(Format::Bt2020Pq10);
        let src = source(w, h, format, i as u8)?.frame(w, h)?;
        let buf = if i == 1 || i == 2 {
            let rect = Rect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            };
            Arc::new(GridCompositor::default().thumbnail(&src, rect, true)?)
        } else {
            src
        };
        inputs.push(Some((1, buf)));
    }
    for opening in [true, false] {
        let mut prep = Vec::new();
        let mut measures = vec![vec![]; 13];
        for rep in 0..=15 {
            let mut renderer = Renderer::default();
            renderer.set_hdr(true);
            let mut frames = inputs.clone();
            let start = Instant::now();
            renderer.prepare_expansion(&grid, focus, &mut frames)?;
            if rep != 0 {
                prep.push(start.elapsed().as_secs_f64() * 1000.);
            }
            let mut last = None;
            for n in 0..=12 {
                let step = if opening { n } else { 12 - n };
                let start = Instant::now();
                let g = grid.expansion(focus, step as f32 / 12.);
                let next = renderer
                    .render(&g, &guests, focus, &frames, &memory)?
                    .unwrap();
                let ms = start.elapsed().as_secs_f64() * 1000.;
                std::hint::black_box(last.replace(next));
                if rep != 0 {
                    measures[step].push(ms);
                }
            }
        }
        prep.sort_by(f64::total_cmp);
        let mut all = Vec::new();
        for (step, times) in measures.iter_mut().enumerate() {
            times.sort_by(f64::total_cmp);
            all.extend_from_slice(times);
            println!(
                "opening={opening} step={step} median={:.3} max={:.3}",
                times[7], times[14]
            );
        }
        all.sort_by(f64::total_cmp);
        println!(
            "opening={opening} prep={:.3}ms median={:.3}ms p95={:.3}ms max={:.3}ms over_budget={}/{}",
            prep[7],
            all[all.len() / 2],
            all[all.len() * 95 / 100],
            all.last().unwrap(),
            all.iter().filter(|t| **t > 1000. / 60.).count(),
            all.len()
        );
    }
    Ok(())
}
