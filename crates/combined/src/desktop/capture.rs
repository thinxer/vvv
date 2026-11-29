use super::Screen;
use crate::cursor;
use anyhow::{Context, Result};
use cuda_scanout::{buffer::DmabufBuffer, dmabuf::DmabufImporter};
use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct GuestCapture {
    hotspots: std::collections::HashMap<u64, (u16, u16)>,
    dmabuf: Option<DmabufImporter>,
    dmabuf_logged: bool,
    screen: Arc<Screen>,
    stop: Arc<AtomicBool>,
}

impl wayland_capture::CaptureSink for GuestCapture {
    fn frame(&mut self, id: u32, w: u32, h: u32, pixels: Vec<u8>) {
        if let Ok(buffer) = DmabufBuffer::from_bgrx(w, h, pixels) {
            self.screen.commit(id, buffer);
        }
    }
    fn import_dmabuf(
        &mut self,
        id: u64,
        dmabuf: &wayland_capture::Dmabuf,
        fd: BorrowedFd<'_>,
    ) -> io::Result<()> {
        let importer = self
            .dmabuf
            .as_mut()
            .ok_or_else(|| io::Error::other("DMA-BUF importer not initialized"))?;
        importer
            .import(
                id,
                fd.as_raw_fd(),
                dmabuf.width,
                dmabuf.height,
                dmabuf.fourcc,
                dmabuf.stride,
                dmabuf.offset,
                dmabuf.modifier,
            )
            .map_err(|e| io::Error::other(format!("DMA-BUF import failed: {e:#}")))?;
        if !self.dmabuf_logged {
            self.dmabuf_logged = true;
            let fourcc = dmabuf.fourcc.to_le_bytes();
            tracing::info!(
                width = dmabuf.width,
                height = dmabuf.height,
                fourcc = %String::from_utf8_lossy(&fourcc),
                modifier = format_args!("{:#x}", dmabuf.modifier),
                "imported GPU DMA-BUF scanout into CUDA"
            );
        }
        Ok(())
    }
    fn frame_dmabuf(
        &mut self,
        display: u32,
        id: u64,
        _dmabuf: &wayland_capture::Dmabuf,
        fd: BorrowedFd<'_>,
    ) -> io::Result<()> {
        let importer = self
            .dmabuf
            .as_ref()
            .ok_or_else(|| io::Error::other("DMA-BUF importer not initialized"))?;
        let frame = importer
            .capture_buffer(id, fd.as_raw_fd())
            .map_err(|e| io::Error::other(format!("DMA-BUF frame capture failed: {e:#}")))?;
        self.screen.commit(display, frame);
        Ok(())
    }
    fn cursor_dmabuf(
        &mut self,
        id: u64,
        dmabuf: &wayland_capture::Dmabuf,
        fd: BorrowedFd<'_>,
        x: i32,
        y: i32,
    ) -> io::Result<()> {
        let importer = self
            .dmabuf
            .as_ref()
            .ok_or_else(|| io::Error::other("DMA-BUF importer not initialized"))?;
        let pixels = importer
            .capture_buffer(id, fd.as_raw_fd())
            .and_then(|f| f.with_read(|view| view.bytes().to_vec()))
            .map_err(|e| io::Error::other(format!("DMA-BUF cursor capture failed: {e:#}")))?;
        self.cursor(dmabuf.width, dmabuf.height, &pixels, x, y);
        Ok(())
    }
    fn destroy_dmabuf(&mut self, id: u64) {
        if let Some(importer) = &mut self.dmabuf {
            importer.remove(id);
        }
    }
    fn cursor(&mut self, w: u32, h: u32, pixels: &[u8], x: i32, y: i32) {
        let pointer = *self.screen.pointer_position.lock().unwrap();
        #[cfg(feature = "combined")]
        if let Some(output) = self.screen.output.get().and_then(|r| r.upgrade()) {
            output.publish_cursor((w, h), pixels, (x, y), pointer.unwrap_or_default());
        }
        let image = cursor::image(w, h, pixels, (x, y), pointer, &mut self.hotspots);
        let mut current = self.screen.cursor.lock().unwrap();
        if current.as_ref().map(|c| c.serial) != image.as_ref().map(|c| c.serial) {
            *current = image.map(Arc::new);
            drop(current);
            #[cfg(feature = "combined")]
            self.screen.notify_observers();
        }
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

impl Capture {
    pub(crate) fn start(
        path: PathBuf,
        shm: bool,
        screen: Arc<Screen>,
    ) -> Result<(Self, tokio::sync::oneshot::Receiver<String>)> {
        let stop = Arc::new(AtomicBool::new(false));
        let (mode, dmabuf) = if shm {
            tracing::info!("Wayland SHM scanout enabled (--shm)");
            (wayland_capture::CaptureMode::Shm, None)
        } else {
            let importer = DmabufImporter::new()
                .context("GPU DMA-BUF capture unavailable; pass --shm to allow CPU frame copies")?;
            (wayland_capture::CaptureMode::Dmabuf, Some(importer))
        };
        let sink = GuestCapture {
            hotspots: Default::default(),
            dmabuf,
            dmabuf_logged: false,
            screen,
            stop: stop.clone(),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("guest-capture".into())
            .spawn(move || {
                let result = wayland_capture::run(path, mode, sink);
                let _ = tx.send(
                    result
                        .err()
                        .map_or_else(|| "capture stopped".into(), |e| e.to_string()),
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
