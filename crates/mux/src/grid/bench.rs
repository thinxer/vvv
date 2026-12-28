//! Run with cargo test --release -p vvv-mux bench_grid -- --ignored --nocapture
use super::*;
use cuda_scanout::Frame;
use std::{os::fd::OwnedFd, sync::Mutex, time::Instant};
use vvv_bridge_proto::shm::{LeasePool, Mapping};

enum Source {
    Device(Arc<DmabufBuffer>),
    Lease(OwnedFd, Format),
}

impl Source {
    fn frame(&self, w: u32, h: u32) -> Result<Arc<DmabufBuffer>> {
        match self {
            Self::Device(frame) => Ok(Arc::new((**frame).clone())),
            Self::Lease(fd, format) => {
                // SAFETY: the published descriptor holds the immutable frame.
                let mapping = unsafe { Mapping::with_format(fd.try_clone()?, w, h, *format)? };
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
            for seq in 1..=110 {
                let offset = (seq as usize % 2) * count;
                // Each present carries a new mapping. Include the cost of first access.
                for (i, slot) in current.iter_mut().take(active).enumerate() {
                    *slot = Some((seq, frames[offset + i].frame(w, h)?));
                }
                let start = Instant::now();
                let next = renderer
                    .render(&grid, &guests, 0, &current, &memory)?
                    .unwrap();
                let ms = start.elapsed().as_secs_f64() * 1000.;
                std::hint::black_box(previous.replace(next));
                if seq > 10 {
                    times.push(ms);
                }
            }
            times.sort_by(f64::total_cmp);
            println!(
                "{active}/{count} {w}x{h} -> {fw}x{fh} {format:?} median={:.3}ms p95={:.3}ms",
                times[49], times[94]
            );
        }
    }
    Ok(())
}
