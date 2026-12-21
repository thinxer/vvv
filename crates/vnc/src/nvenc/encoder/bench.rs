//! Live, local HEVC throughput probe driven by tools/vmapple/pvg/bench-video.
//! Read through Capture and Screen so slow encodes skip stale frames as in VNC.
use super::*;
use apple_screen_sharing::{capture::monotonic_now, encode::Rect};
use std::{path::Path, sync::Arc};
use vvv_bridge_client::{Capture, Screen};

#[test]
#[ignore = "requires a running C1 guest and NVENC"]
fn live_scanout_hevc() -> Result<()> {
    let Some(socket) = std::env::var_os("VVV_BENCH_SCANOUT") else {
        return Ok(());
    };
    let screen = Arc::new(Screen::default());
    let capture = Capture::connect_once(
        Path::new(&socket),
        true,
        screen.clone(),
        Default::default(),
        Arc::default(),
        120,
    )?;
    let first = screen
        .next_frame(0, Duration::from_secs(6))
        .ok_or_else(|| anyhow::anyhow!("no scanout"))?;
    let (width, height) = (first.buffer.width, first.buffer.height);
    drop(first);
    let cfg = EncoderConfig {
        fps: 120,
        chroma: if std::env::var_os("VVV_BENCH_420").is_some() {
            Chroma::Yuv420
        } else {
            Chroma::Yuv444
        },
        ..Default::default()
    };
    let layout = TileLayout::new(width, height);
    let mut encoder = NvencEncoder::with_layout(layout, &cfg)?;
    let (tx, rx) = mpsc::channel();
    encoder.set_stream_output(tx);
    let mut seq = 0;
    let (end_tx, end_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_line(&mut String::new());
        let _ = end_tx.send(());
    });
    eprintln!("READY {width} {height}");
    while end_rx.try_recv().is_err() {
        ensure!(!capture.finished(), "capture disconnected");
        let Some(frame) = screen.next_frame(seq, Duration::from_millis(100)) else {
            continue;
        };
        seq = frame.seq;
        let received = monotonic_now();
        let presented = frame.presented.unwrap_or_default();
        let format = frame.buffer.lease_format().map_or(0, |f| f as u8);
        encoder.submit(&Frame {
            seq,
            buffer: Arc::new(ScanoutBuffer(frame.buffer)),
            damage: vec![Rect {
                x: 0,
                y: 0,
                width,
                height,
            }],
            presented: frame.presented,
            requested_at: frame.requested_at,
            ready_at: frame.ready_at,
        })?;
        let coded = rx.recv_timeout(Duration::from_secs(3))??;
        let finished = monotonic_now();
        ensure!(
            coded.tiles.len() == layout.tile_count
                && coded.tiles.iter().all(|t| !t.data.is_empty()),
            "incomplete HEVC frame"
        );
        let bytes: usize = coded.tiles.iter().map(|t| t.data.len()).sum();
        eprintln!(
            "FRAME {seq} {format} {} {} {} {} {} {bytes}",
            presented.as_nanos(),
            received.as_nanos(),
            finished.as_nanos(),
            coded.timings.convert.as_nanos(),
            coded.timings.encode.as_nanos()
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires NVENC and ffmpeg"]
fn decode_native_tiles_with_padded_tail() -> Result<()> {
    use cuda_scanout::buffer::DmabufBuffer;
    use rustix::fs::{MemfdFlags, memfd_create};
    use std::{
        fs::File,
        io::Write,
        process::{Command, Stdio},
    };
    use vvv_bridge_proto::shm::{self, Format, Mapping};
    const WIDTH: usize = 256;
    const HEIGHT: usize = 500;
    let layout = TileLayout::new(WIDTH as u32, HEIGHT as u32);
    for (format, chroma) in [
        (Format::Yuv444, Chroma::Yuv444),
        (Format::Nv12, Chroma::Yuv420),
    ] {
        let mut data = Vec::new();
        let colors = [
            [54, 99, 255],
            [182, 30, 12],
            [18, 255, 116],
            [128, 128, 128],
        ];
        for plane in 0..if format == Format::Yuv444 { 3 } else { 2 } {
            let nv = plane == 1 && format == Format::Nv12;
            for row in 0..HEIGHT / if nv { 2 } else { 1 } {
                let tile = row * if nv { 2 } else { 1 } / layout.tile_height as usize;
                for x in 0..WIDTH {
                    data.push(colors[tile][if nv { 1 + x % 2 } else { plane }]);
                }
            }
        }
        let mut owner = File::from(memfd_create(
            "tiles",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        owner.write_all(&data)?;
        shm::seal(&owner)?;
        // SAFETY: this fixture never modifies the file after publication.
        let lease = unsafe {
            Mapping::with_format(shm::lend(&owner)?, layout.width, layout.height, format)?
        };
        let buffer = DmabufBuffer::from_lease(layout.width, layout.height, lease, format, None)?;
        let mut encoder = NvencEncoder::with_layout(
            layout,
            &EncoderConfig {
                chroma,
                ..Default::default()
            },
        )?;
        let (tx, rx) = mpsc::channel();
        encoder.set_stream_output(tx);
        encoder.submit(&Frame {
            seq: 1,
            buffer: Arc::new(ScanoutBuffer(Arc::new(buffer))),
            damage: vec![Rect {
                x: 0,
                y: 0,
                width: layout.width,
                height: layout.height,
            }],
            presented: None,
            requested_at: Instant::now(),
            ready_at: Instant::now(),
        })?;
        let frame = rx.recv_timeout(Duration::from_secs(3))??;
        assert_eq!(frame.tiles.len(), 4);
        // Each picture represents a strip. Default frame-rate conversion can
        // discard strips when the demuxer estimates a lower playback rate.
        let mut child = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "hevc",
                "-i",
                "pipe:0",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut pipe = child.stdin.take().unwrap();
        for tile in frame.tiles {
            pipe.write_all(&tile.data)?;
        }
        drop(pipe);
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        let n = layout.tile_height as usize * WIDTH;
        let c = if format == Format::Nv12 { n / 4 } else { n };
        assert_eq!(out.stdout.len(), 4 * (n + 2 * c));
        for (tile, color) in out.stdout.chunks_exact(n + 2 * c).zip(colors) {
            for (i, want) in [n - 1, n + c - 1, n + 2 * c - 1].into_iter().zip(color) {
                assert!(
                    tile[i].abs_diff(want) <= 4,
                    "{format:?} channel {} expected {want}",
                    tile[i]
                );
            }
        }
    }
    Ok(())
}
