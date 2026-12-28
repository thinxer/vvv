//! Live HEVC throughput and color probes for macOS and Linux guests.
//! Read through Capture and Screen so slow encodes skip stale frames as in VNC.
use super::*;
use anyhow::Context;
use apple_screen_sharing::{capture::monotonic_now, encode::Rect};
use cuda_scanout::buffer::DmabufBuffer;
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
};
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

// Check the bitstream itself. Extracting a raw luma plane alone would
// still pass if the VUI signaled the wrong display range.
fn check_hdr_tags(hevc: &[u8]) -> Result<()> {
    let mut child = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-f",
            "hevc",
            "-show_entries",
            "stream=color_range,color_space,color_transfer,color_primaries",
            "-of",
            "default=noprint_wrappers=1",
            "pipe:0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(hevc)?;
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "ffprobe failed");
    let tags = String::from_utf8(output.stdout)?;
    eprintln!("HDR HEVC tags: {tags}");
    for expected in [
        "color_range=pc",
        "color_space=bt2020nc",
        "color_transfer=smpte2084",
        "color_primaries=bt2020",
    ] {
        ensure!(
            tags.lines().any(|line| line == expected),
            "missing {expected}"
        );
    }
    Ok(())
}

// Each picture represents a strip. Default frame-rate conversion can
// discard strips when the demuxer estimates a lower playback rate.
fn decode_tiles(
    buffer: Arc<DmabufBuffer>,
    config: EncoderConfig,
    filters: &[&str],
) -> Result<Vec<u8>> {
    let (width, height) = (buffer.width, buffer.height);
    let layout = TileLayout::new(width, height);
    let mut encoder = NvencEncoder::with_layout(layout, &config)?;
    let (tx, rx) = mpsc::channel();
    encoder.set_stream_output(tx);
    encoder.submit(&Frame {
        seq: 1,
        buffer: Arc::new(ScanoutBuffer(buffer)),
        damage: vec![Rect {
            x: 0,
            y: 0,
            width,
            height,
        }],
        presented: None,
        requested_at: Instant::now(),
        ready_at: Instant::now(),
    })?;
    let frame = rx.recv_timeout(Duration::from_secs(3))??;
    assert_eq!(frame.tiles.len(), layout.tile_count);
    if config.color.transfer == Transfer::Pq {
        check_hdr_tags(&frame.tiles[0].data)?;
    }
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
        ])
        .args(filters)
        .args(["-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    // Drain decoded output while writing, even for large 4K access units.
    let mut pipe = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        for tile in frame.tiles {
            pipe.write_all(&tile.data)?;
        }
        Ok(())
    });
    let output = child.wait_with_output()?;
    writer.join().unwrap()?;
    ensure!(output.status.success(), "HEVC decode failed");
    Ok(output.stdout)
}

#[test]
#[ignore = "requires NVENC and ffmpeg"]
fn decode_native_tiles_with_padded_tail() -> Result<()> {
    use rustix::fs::{MemfdFlags, memfd_create};
    use std::fs::File;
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
        let out = decode_tiles(
            Arc::new(buffer),
            EncoderConfig {
                chroma,
                ..Default::default()
            },
            &[],
        )?;
        assert_eq!(layout.tile_count, 4);
        let n = layout.tile_height as usize * WIDTH;
        let c = if format == Format::Nv12 { n / 4 } else { n };
        assert_eq!(out.len(), 4 * (n + 2 * c));
        for (tile, color) in out.chunks_exact(n + 2 * c).zip(colors) {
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

#[test]
#[ignore = "requires 10-bit NVENC and ffmpeg"]
fn sdr_desktop_levels_in_sdr_and_hdr_hevc() -> Result<()> {
    let mut canvas = cuda_scanout::Frame::allocate(384, 256)?;
    let row: Vec<_> = [0, 128, 255]
        .into_iter()
        .flat_map(|v| [v, v, v, 255].repeat(128))
        .collect();
    canvas.upload_rgba(
        vvv_desktop::Rect {
            x: 0,
            y: 0,
            width: 384,
            height: 256,
        },
        &row.repeat(256),
    )?;
    let canvas = Arc::new(std::sync::Mutex::new(canvas));
    let buffer = Arc::new(DmabufBuffer::from_fitted(canvas));
    let filters = ["-vf", "crop=iw:2:0:ih/2,extractplanes=y"];
    for chroma in [Chroma::Yuv444, Chroma::Yuv420] {
        let (sdr, hdr) = EncoderConfig::probe(chroma)?;
        let hdr = hdr.ok_or_else(|| anyhow::anyhow!("10-bit HEVC unavailable"))?;
        ensure!(hdr.chroma == chroma, "10-bit {chroma:?} unavailable");
        let plain = decode_tiles(buffer.clone(), sdr, &filters)?;
        let pq = decode_tiles(buffer.clone(), hdr, &filters)?;
        let sdr_levels = [64, 192, 320].map(|x| plain[x]);
        let hdr_levels = [64, 192, 320].map(|x| u16::from_le_bytes([pq[2 * x], pq[2 * x + 1]]));
        eprintln!("{chroma:?} black, mid-gray, white: SDR {sdr_levels:?}, HDR {hdr_levels:?}");
        for (code, expected) in sdr_levels.into_iter().zip([0, 128, 255]) {
            assert!(code.abs_diff(expected) <= 3);
        }
        // Full-range PQ at 0, 21.6 and 100 nits, matching Apple's desktop white.
        for (code, expected) in hdr_levels.into_iter().zip([0, 372, 520]) {
            assert!(code.abs_diff(expected) <= 4);
        }
    }
    Ok(())
}

/// Start this reader first, then run tools/vmapple/pvg/check-edr.js in the guest.
#[test]
#[ignore = "requires 10-bit NVENC, CUDA and ffmpeg"]
fn bt2020_hevc_color_bars() -> Result<()> {
    // An SDR tile in an HDR grid needs both gamut and matrix conversion.
    let mut canvas = cuda_scanout::Frame::allocate(640, 512)?;
    let row: Vec<u8> = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255; 3], [0; 3]]
        .into_iter()
        .flat_map(|[r, g, b]| [r, g, b, 255].repeat(128))
        .collect();
    canvas.upload_rgba(
        vvv_desktop::Rect {
            x: 0,
            y: 0,
            width: 640,
            height: 512,
        },
        &row.repeat(512),
    )?;
    let buffer = Arc::new(DmabufBuffer::from_fitted(Arc::new(std::sync::Mutex::new(
        canvas,
    ))));
    let layout = TileLayout::new(640, 512);
    for chroma in [Chroma::Yuv444, Chroma::Yuv420] {
        let config = EncoderConfig::probe(chroma)?
            .1
            .context("10-bit HEVC unavailable")?;
        assert_eq!(config.chroma, chroma);
        let out = decode_tiles(buffer.clone(), config, &[])?;
        let n = layout.tile_height as usize * 640;
        let sub = if chroma == Chroma::Yuv444 { 1 } else { 2 };
        let c = n / (sub * sub);
        let stride = 2 * (n + 2 * c);
        assert_eq!(out.len(), layout.tile_count * stride);
        for tile in out.chunks_exact(stride) {
            let sample = |i| u16::from_le_bytes([tile[2 * i], tile[2 * i + 1]]);
            let bars = [64, 192, 320, 448, 576].map(|x| {
                let y = layout.tile_height as usize / 2;
                let uv = (y / sub) * (640 / sub) + x / sub;
                [sample(y * 640 + x), sample(n + uv), sample(n + c + uv)]
            });
            eprintln!("{chroma:?} BT.2020 red, green, blue, white, black = {bars:?}");
            let expected = [
                [323, 436, 613],
                [472, 418, 471],
                [202, 674, 540],
                [520, 512, 512],
                [0, 512, 512],
            ];
            for (actual, want) in bars
                .into_iter()
                .flatten()
                .zip(expected.into_iter().flatten())
            {
                assert!(actual.abs_diff(want) <= 5, "got {actual}, expected {want}");
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires a running macOS EDR guest, NVENC and ffmpeg"]
fn live_edr_hevc() -> Result<()> {
    use vvv_bridge_proto::shm::Format;

    // Linear white, two PQ video layers (100 and 203 nits), then 2x, 5x, 10x.
    const PATCHES: [usize; 6] = [1, 2, 3, 10, 12, 13];
    const PQ_CODES: [u16; 6] = [520, 520, 594, 593, 692, 769];
    let Some(socket) = std::env::var_os("VVV_BENCH_SCANOUT") else {
        return Ok(());
    };
    let screen = Arc::new(Screen::default());
    let seat = Arc::new(vvv_bridge_client::ViewerSeat::default());
    let viewer = seat.join("Apple", || {}, |_| {});
    viewer.set_hdr(true);
    let capture = Capture::connect_once(
        Path::new(&socket),
        true,
        screen.clone(),
        Default::default(),
        seat,
        60,
    )?;
    let mut seq = 0;
    let deadline = Instant::now() + Duration::from_secs(30);
    let frame = loop {
        ensure!(
            !capture.finished() && Instant::now() < deadline,
            "missing native EDR patches"
        );
        let Some(frame) = screen.next_frame(seq, Duration::from_millis(100)) else {
            continue;
        };
        seq = frame.seq;
        let buffer = &frame.buffer;
        let Some(bytes) = buffer.video_planes(Format::Bt2020Pq10) else {
            continue;
        };
        let (w, h) = (buffer.width as usize, buffer.height as usize);
        let sample = |i: usize| {
            let pos = (h / 2 * w + w * (2 * i + 1) / 64) * 4;
            u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap())
        };
        let levels = PATCHES.map(sample);
        // Metal presents separate layers. Wait for the final 0.125 gray
        // patch as well as the leading ramp before testing the color bars.
        if levels == PQ_CODES.map(|v| u32::from(v) * 0x100401) && sample(31) == 325 * 0x100401 {
            eprintln!("EDR lease 10-bit PQ codes = {:?}", levels.map(|v| v & 1023));
            // A P3 display also preserves the neutral ramp. Check how
            // WindowServer maps a P3 primary and all three BT.2020 primaries.
            for (index, expected) in [
                (14, [491u32, 247, 0]),
                (20, [520, 0, 0]),
                (21, [0, 520, 0]),
                (22, [0, 0, 520]),
                (24, [473, 278, 181]),
            ] {
                let word = sample(index);
                let rgb = [word & 1023, word >> 10 & 1023, word >> 20 & 1023];
                eprintln!("EDR patch {index} BT.2020 PQ {rgb:?}");
                for (code, want) in rgb.into_iter().zip(expected) {
                    assert!(code.abs_diff(want) <= 3, "patch {index}: {code} vs {want}");
                }
            }
            break frame;
        }
    };
    let (width, height) = (frame.buffer.width, frame.buffer.height);
    let layout = TileLayout::new(width, height);
    for chroma in [Chroma::Yuv444, Chroma::Yuv420] {
        let (_, hdr) = EncoderConfig::probe(chroma)?;
        let config = hdr.ok_or_else(|| anyhow::anyhow!("10-bit HEVC unavailable"))?;
        ensure!(config.chroma == chroma, "10-bit {chroma:?} unavailable");
        let output = decode_tiles(frame.buffer.clone(), config, &["-vf", "crop=iw:2:0:ih/2"])?;
        let row = width as usize * 2;
        let size = row * if chroma == Chroma::Yuv444 { 6 } else { 3 };
        assert_eq!(output.len(), size * layout.tile_count);
        for tile in output.chunks_exact(size) {
            let levels = PATCHES.map(|i| {
                let off = (width as usize * (2 * i + 1) / 64) * 2;
                u16::from_le_bytes(tile[off..off + 2].try_into().unwrap())
            });
            eprintln!("{chroma:?} decoded 10-bit luma = {levels:?}");
            // The crop contains two luma rows and either two or one
            // chroma rows. Sample the centers, clear of color boundaries.
            let sub = if chroma == Chroma::Yuv444 { 1 } else { 2 };
            let c = row * 2 / (sub * sub);
            for (i, expected) in [
                (20, [137, 439, 772]),
                (21, [353, 325, 273]),
                (22, [31, 772, 491]),
            ] {
                let x = 2 * (width as usize * (2 * i + 1) / 64);
                let uv = 2 * row + x / (2 * sub) * 2;
                let yuv = [x, uv, uv + c]
                    .map(|off| u16::from_le_bytes(tile[off..off + 2].try_into().unwrap()));
                for (code, want) in yuv.into_iter().zip(expected) {
                    assert!(
                        code.abs_diff(want) <= 6,
                        "BT.2020 patch {i}: {yuv:?} vs {expected:?}"
                    );
                }
            }
            for (code, expected) in levels.into_iter().zip(PQ_CODES) {
                assert!(code.abs_diff(expected) <= 6);
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires a Linux guest following viewer HDR requests and an idle seat"]
fn live_linux_hdr_switch() -> Result<()> {
    let socket = std::env::var_os("VVV_BENCH_SCANOUT").context("set VVV_BENCH_SCANOUT")?;
    let screen = Arc::new(Screen::default());
    let seat = Arc::new(vvv_bridge_client::ViewerSeat::default());
    let viewer = seat.join("Apple", || {}, |_| {});
    let capture = Capture::connect_once(
        Path::new(&socket),
        false,
        screen.clone(),
        Default::default(),
        seat,
        60,
    )?;
    let mut seq = 0;
    for hdr in [true, false, true] {
        viewer.set_hdr(hdr);
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            ensure!(
                !capture.finished() && Instant::now() < deadline,
                "missing GPU scanout for HDR={hdr}"
            );
            let Some(frame) = screen.next_frame(seq, Duration::from_millis(100)) else {
                continue;
            };
            seq = frame.seq;
            if frame.buffer.is_gpu() && frame.buffer.is_pq_canvas() == hdr {
                eprintln!("GPU scanout HDR={hdr} sequence={seq}");
                break;
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires tools/smoke/linux-hdr.c, calibrated 100 nit white, CUDA, NVENC and ffmpeg"]
fn live_linux_hdr_hevc() -> Result<()> {
    let socket = std::env::var_os("VVV_BENCH_SCANOUT").context("set VVV_BENCH_SCANOUT")?;
    let screen = Arc::new(Screen::default());
    let seat = Arc::new(vvv_bridge_client::ViewerSeat::default());
    let viewer = seat.join("Apple", || {}, |_| {});
    viewer.set_hdr(true);
    let capture = Capture::connect_once(
        Path::new(&socket),
        false,
        screen.clone(),
        Default::default(),
        seat,
        60,
    )?;
    let mut seq = 0;
    let deadline = Instant::now() + Duration::from_secs(12);
    let frame = loop {
        ensure!(
            !capture.finished() && Instant::now() < deadline,
            "missing GPU PQ scanout"
        );
        let Some(frame) = screen.next_frame(seq, Duration::from_millis(100)) else {
            continue;
        };
        seq = frame.seq;
        if frame.buffer.is_gpu() && frame.buffer.is_pq_canvas() {
            break frame;
        }
    };
    // The compositor maps the 203-nit HDR10 reference to desktop white.
    // After calibration that white is 100 nits at full desktop brightness.
    let expected = [0., 100., 200., 500., 1000.]
        .map(|nits| vvv_bridge_proto::hdr::pq10(nits * 100. / 203.) as u16);
    let width = frame.buffer.width as usize;
    let layout = TileLayout::new(frame.buffer.width, frame.buffer.height);
    for chroma in [Chroma::Yuv444, Chroma::Yuv420] {
        let (_, hdr) = EncoderConfig::probe(chroma)?;
        let config = hdr.context("10-bit HEVC unavailable")?;
        ensure!(config.chroma == chroma, "10-bit {chroma:?} unavailable");
        let output = decode_tiles(
            frame.buffer.clone(),
            config,
            &["-vf", "crop=iw:2:0:ih/2,extractplanes=y"],
        )?;
        assert_eq!(output.len(), layout.tile_count * width * 4);
        for tile in output.chunks_exact(width * 4) {
            let levels = [1, 3, 5, 7, 9].map(|i| {
                let off = (width * i / 10) * 2;
                u16::from_le_bytes(tile[off..off + 2].try_into().unwrap())
            });
            eprintln!("{chroma:?} decoded 10-bit luma = {levels:?}");
            for (code, expected) in levels.into_iter().zip(expected) {
                assert!(
                    code.abs_diff(expected) <= 6,
                    "expected {expected}, got {code}"
                );
            }
        }
    }
    Ok(())
}
