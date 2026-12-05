use super::Screen;
use crate::cursor;
use anyhow::{Context, Result, bail};
use cuda_scanout::{buffer::DmabufBuffer, dmabuf::DmabufImporter};
use std::{
    collections::HashMap,
    fs::File,
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use vvv_bridge_proto::{BridgeClient, BridgeEvent, InputSender};

pub(crate) struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct GuestCapture {
    hotspots: HashMap<u64, (u16, u16)>,
    explicit_hotspots_seen: bool,
    dmabuf: Option<DmabufImporter>,
    dmabuf_logged: bool,
    last_shm_size: Option<(u32, u32)>,
    screen: Arc<Screen>,
}

impl GuestCapture {
    fn handle(&mut self, event: BridgeEvent) -> Result<()> {
        match event {
            BridgeEvent::ImportDmabuf { buf_id, dmabuf, fd } => {
                let Some(importer) = self.dmabuf.as_mut() else {
                    return Ok(());
                };
                if let Some(alloc_size) = dmabuf.opaque_size {
                    importer
                        .import_opaque(
                            buf_id,
                            File::from(fd),
                            dmabuf.width,
                            dmabuf.height,
                            dmabuf.fourcc,
                            alloc_size,
                        )
                        .context("Vulkan OPAQUE_FD scanout import failed")?;
                } else {
                    importer
                        .import(
                            buf_id,
                            File::from(fd),
                            dmabuf.width,
                            dmabuf.height,
                            dmabuf.fourcc,
                            dmabuf.stride,
                            dmabuf.offset,
                            dmabuf.modifier,
                        )
                        .context("DMA-BUF import failed")?;
                }
                if !self.dmabuf_logged {
                    self.dmabuf_logged = true;
                    let fourcc = dmabuf.fourcc.to_le_bytes();
                    if let Some(alloc_size) = dmabuf.opaque_size {
                        tracing::info!(
                            width = dmabuf.width,
                            height = dmabuf.height,
                            fourcc = %String::from_utf8_lossy(&fourcc),
                            alloc_size,
                            "imported GPU optimal OPAQUE_FD scanout into CUDA"
                        );
                    } else {
                        tracing::info!(
                            width = dmabuf.width,
                            height = dmabuf.height,
                            fourcc = %String::from_utf8_lossy(&fourcc),
                            modifier = format_args!("{:#x}", dmabuf.modifier),
                            "imported GPU DMA-BUF scanout into CUDA"
                        );
                    }
                }
            }
            BridgeEvent::DestroyDmabuf { buf_id } => {
                if let Some(importer) = &mut self.dmabuf {
                    importer.remove(buf_id);
                }
            }
            BridgeEvent::Present {
                scanout_id,
                buf_id,
                timestamp_ns,
            } => {
                let importer = self
                    .dmabuf
                    .as_ref()
                    .context("received DMA-BUF present in --shm mode")?;
                let imported = importer.get(buf_id).context("unknown DMA-BUF present")?;
                imported.wait_ready();
                self.last_shm_size = None;
                self.screen.commit(
                    scanout_id,
                    DmabufBuffer::from_dmabuf(imported),
                    Duration::from_nanos(timestamp_ns),
                );
            }
            BridgeEvent::ScanoutRemoved { scanout_id } => {
                self.screen.remove_scanout(scanout_id);
            }
            BridgeEvent::CursorDmabuf {
                buf_id,
                x,
                y,
                hotspot,
            } => {
                let importer = self
                    .dmabuf
                    .as_ref()
                    .context("received DMA-BUF cursor in --shm mode")?;
                let imported = importer.get(buf_id).context("unknown cursor DMA-BUF")?;
                imported.wait_ready();
                let pixels = imported
                    .read_bgra()
                    .context("DMA-BUF cursor readback failed")?;
                self.cursor(imported.width, imported.height, &pixels, x, y, hotspot);
            }
            BridgeEvent::CursorShm {
                width,
                height,
                x,
                y,
                hotspot,
                pixels,
            } => {
                self.cursor(width, height, &pixels, x, y, hotspot);
            }
            BridgeEvent::CursorHide => {
                self.cursor(0, 0, &[], 0, 0, None);
            }
            BridgeEvent::ShmFrame {
                scanout_id,
                width,
                height,
                timestamp_ns,
                pixels,
            } => {
                if self.last_shm_size != Some((width, height)) {
                    self.last_shm_size = Some((width, height));
                    tracing::info!(scanout_id, width, height, "received 2D SHM scanout frame");
                }
                if let Ok(buffer) = DmabufBuffer::from_bgrx(width, height, pixels) {
                    self.screen
                        .commit(scanout_id, buffer, Duration::from_nanos(timestamp_ns));
                }
            }
            BridgeEvent::DisplayConfig {
                dpi, refresh_hz, ..
            } => {
                self.screen.display_dpi.store(dpi, Ordering::Release);
                self.screen.set_refresh_hz(refresh_hz);
            }
            BridgeEvent::AudioPcm {
                sample_rate,
                channels,
                pcm,
            } => {
                self.screen.push_audio(sample_rate, channels, &pcm);
            }
        }
        Ok(())
    }

    fn cursor(
        &mut self,
        w: u32,
        h: u32,
        pixels: &[u8],
        x: i32,
        y: i32,
        hotspot: Option<(u32, u32)>,
    ) {
        if let Some((hx, hy)) = hotspot
            && (hx != 0 || hy != 0)
            && hx < w
            && hy < h
            && !self.explicit_hotspots_seen
        {
            self.explicit_hotspots_seen = true;
            self.hotspots.clear();
        }
        let explicit_hotspot = hotspot.filter(|_| self.explicit_hotspots_seen);
        let pointer = *self.screen.pointer_position.lock().unwrap();
        let image = cursor::image(
            w,
            h,
            pixels,
            (x, y),
            pointer,
            explicit_hotspot,
            &mut self.hotspots,
        );
        let mut current = self.screen.cursor.lock().unwrap();
        if current.as_ref().map(|c| c.serial) != image.as_ref().map(|c| c.serial) {
            tracing::debug!(
                w,
                h,
                explicit = ?explicit_hotspot,
                hotspot = ?image.as_ref().map(|c| c.hotspot),
                "updated guest cursor"
            );
            let shared = image.map(Arc::new);
            *current = shared.clone();
            drop(current);
            #[cfg(feature = "combined")]
            {
                if let Some(output) = self.screen.output.get().and_then(|r| r.upgrade()) {
                    output.publish_cursor(shared.as_deref());
                }
                self.screen.notify_observers();
            }
        }
    }
}

struct DetachInput(InputSender);
impl Drop for DetachInput {
    fn drop(&mut self) {
        self.0.detach();
    }
}

impl Capture {
    pub(crate) fn start(
        path: PathBuf,
        shm: bool,
        screen: Arc<Screen>,
        input: InputSender,
    ) -> Result<(Self, tokio::sync::oneshot::Receiver<String>)> {
        let stop = Arc::new(AtomicBool::new(false));
        let dmabuf = if shm {
            tracing::info!("CPU SHM scanout capture enabled (--shm)");
            None
        } else {
            let importer = DmabufImporter::new()
                .context("GPU DMA-BUF capture unavailable; pass --shm to allow CPU frame copies")?;
            Some(importer)
        };
        let mut guest = GuestCapture {
            hotspots: HashMap::new(),
            explicit_hotspots_seen: false,
            dmabuf,
            dmabuf_logged: false,
            last_shm_size: None,
            screen,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let stop_flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("guest-capture".into())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    let mut logged_wait = false;
                    let mut client = loop {
                        if stop_flag.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        match BridgeClient::connect(&path) {
                            Ok(client) => break client,
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                                ) =>
                            {
                                if !logged_wait {
                                    tracing::info!(socket = %path.display(), "waiting for guest bridge");
                                    logged_wait = true;
                                }
                                std::thread::sleep(Duration::from_millis(100));
                            }
                            Err(err) => return Err(err.into()),
                        }
                    };
                    input.attach(client.try_clone_stream()?);
                    let _detach = DetachInput(input);
                    while !stop_flag.load(Ordering::Acquire) {
                        match client.recv_timeout(100) {
                            Ok(Some(event)) => guest.handle(event)?,
                            Ok(None) => {}
                            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                                bail!("bridge connection closed");
                            }
                            Err(err) => return Err(err.into()),
                        }
                    }
                    Ok(())
                })();
                let _ = tx.send(
                    result
                        .err()
                        .map_or_else(|| "capture stopped".into(), |e| format!("{e:#}")),
                );
            })?;
        Ok((
            Self {
                stop,
                thread: Some(thread),
            },
            rx,
        ))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
