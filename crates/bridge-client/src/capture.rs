use crate::session::{RemoteMember, SeatRemote, ViewerSeat};
use crate::{BridgeClient, BridgeEvent, ClipboardEvent, InputSender, Screen, cursor};
use anyhow::{Context, Result};
use cuda_scanout::{buffer::DmabufBuffer, dmabuf::DmabufImporter, hdr::LinuxPqScale};
use std::{
    collections::HashMap,
    fs::File,
    io,
    os::{fd::AsFd, unix::net::UnixStream},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use vvv_bridge_proto::{
    SeatLayoutWire, SeatProtocol,
    protocol::{self, PreviewRequest, Subscription},
    shm::{Format, Mapping, MappingCache},
};
use vvv_desktop::DisplayLayout;

pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    wake: Option<UnixStream>,
    preview: Option<Arc<Mutex<Demand>>>,
}

struct Demand {
    stream: UnixStream,
    screen: Arc<Screen>,
    visible: usize,
    pending: bool,
    // Ignore replies to canceled requests until their ordered Pause echoes arrive.
    pauses: usize,
    mappings: MappingCache,
}

impl Demand {
    fn expects_frame(&self) -> bool {
        self.pending && self.pauses == 0
    }
}

/// One visible tile. All viewers of the same preview share one outstanding
/// request. The final drop pauses delivery and releases the cached lease.
pub struct PreviewInterest(Arc<Mutex<Demand>>);

impl PreviewInterest {
    pub fn request(&self) -> io::Result<()> {
        let mut d = self.0.lock().unwrap();
        if !d.pending {
            let request = if d.screen.size() == (0, 0) {
                PreviewRequest::Replay
            } else {
                PreviewRequest::Next
            };
            protocol::send_msg_blocking(d.stream.as_fd(), protocol::next_frame(request))?;
            d.pending = true;
        }
        Ok(())
    }
}

impl Drop for PreviewInterest {
    fn drop(&mut self) {
        let mut d = self.0.lock().unwrap();
        d.visible -= 1;
        if d.visible == 0 {
            if d.pending {
                if protocol::send_msg_blocking(
                    d.stream.as_fd(),
                    protocol::next_frame(PreviewRequest::Pause),
                )
                .is_ok()
                {
                    d.pauses += 1;
                }
                d.pending = false;
            }
            d.screen.release_preview();
            let mappings = std::mem::take(&mut d.mappings);
            drop(d);
            drop(mappings);
        }
    }
}

struct BridgeSeatRemote {
    sender: InputSender,
    max_fps: u32,
}

impl SeatRemote for BridgeSeatRemote {
    fn join(&self, client_viewer_id: u64, protocol: &'static str) {
        if let Some(proto) = SeatProtocol::from_name(protocol) {
            let _ = self.sender.seat_join(client_viewer_id, proto);
        }
    }

    fn leave(&self, client_viewer_id: u64) {
        let _ = self.sender.seat_leave(client_viewer_id);
    }

    fn hdr(&self, client_viewer_id: u64, enabled: bool) {
        let _ = self.sender.seat_hdr(client_viewer_id, enabled);
    }

    fn layout(&self, client_viewer_id: u64, layout: DisplayLayout) {
        let wire = SeatLayoutWire {
            backing: layout.backing,
            logical: layout.logical,
            refresh_hz: layout.refresh_hz.clamp(24, self.max_fps) as u16,
        };
        let _ = self.sender.seat_layout(client_viewer_id, wire);
    }

    fn take_control(&self, client_viewer_id: u64) {
        let _ = self.sender.seat_take_control(client_viewer_id);
    }
}

struct GuestCapture {
    preview: Option<Arc<Mutex<Demand>>>,
    hotspots: HashMap<u64, (u16, u16)>,
    explicit_hotspots_seen: bool,
    dmabuf: Option<DmabufImporter>,
    dmabuf_logged: bool,
    white_nits: u16,
    pq_scale: Option<LinuxPqScale>,
    last_shm: Option<(u32, u32, Format)>,
    screen: Arc<Screen>,
    seat: Arc<ViewerSeat>,
}

impl GuestCapture {
    fn new(shm: bool, screen: Arc<Screen>, seat: Arc<ViewerSeat>) -> Result<Self> {
        let dmabuf = if shm {
            tracing::info!("CPU SHM scanout capture enabled (--shm)");
            None
        } else {
            let importer = DmabufImporter::new()
                .context("GPU DMA-BUF capture unavailable; pass --shm to allow CPU frame copies")?;
            Some(importer)
        };
        Ok(Self {
            preview: None,
            hotspots: HashMap::new(),
            explicit_hotspots_seen: false,
            dmabuf,
            dmabuf_logged: false,
            white_nits: 0,
            pq_scale: None,
            last_shm: None,
            screen,
            seat,
        })
    }

    fn attach(
        &self,
        client: &mut BridgeClient,
        input: InputSender,
        max_fps: u32,
    ) -> Result<DetachGuard> {
        self.screen.set_gesture_route(crate::GestureRoute::Pending);
        input.attach(client.try_clone_stream()?);
        client.enable_video(input.clone());
        self.seat.clipboard.attach(input.clone());
        self.seat.attach_remote(Arc::new(BridgeSeatRemote {
            sender: input.clone(),
            max_fps: max_fps.clamp(24, 240),
        }));
        Ok(DetachGuard {
            input,
            seat: self.seat.clone(),
        })
    }

    fn reset_connection(&mut self) {
        if let Some(importer) = &mut self.dmabuf {
            importer.clear();
        }
        self.last_shm = None;
        self.screen.reset_scanouts();
    }

    fn commit(&self, id: u32, buffer: DmabufBuffer, timestamp_ns: u64, mappings: MappingCache) {
        // Only publication is serialized with visibility. A GPU fence or an
        // mmap must never delay the mux from hiding this guest.
        let mut demand = self.preview.as_ref().map(|d| d.lock().unwrap());
        if let Some(d) = &mut demand {
            if !d.expects_frame() {
                return;
            }
            d.pending = false;
            d.mappings = mappings;
        }
        self.screen
            .commit(id, buffer, Duration::from_nanos(timestamp_ns));
    }

    fn handle(&mut self, event: BridgeEvent) -> Result<()> {
        let mut mappings = MappingCache::default();
        if let Some(preview) = &self.preview {
            match event {
                BridgeEvent::Present { .. } | BridgeEvent::LeasedFrame { .. } => {
                    let mut d = preview.lock().unwrap();
                    if !d.expects_frame() {
                        return Ok(());
                    }
                    // Map outside the visibility lock. Commit returns the
                    // cache only if the request is still current.
                    mappings = std::mem::take(&mut d.mappings);
                }
                BridgeEvent::ImportDmabuf { .. }
                | BridgeEvent::DestroyDmabuf { .. }
                | BridgeEvent::PreviewPaused
                | BridgeEvent::ScanoutRemoved { .. } => {}
                _ => return Ok(()),
            }
        }
        match event {
            BridgeEvent::PreviewPaused => {
                let preview = self.preview.as_ref().context("unexpected preview pause")?;
                let mut d = preview.lock().unwrap();
                d.pauses = d
                    .pauses
                    .checked_sub(1)
                    .context("unsolicited pause acknowledgment")?;
            }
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
                            dmabuf.color,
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
                            dmabuf.color,
                            dmabuf.stride,
                            dmabuf.offset,
                            dmabuf.modifier,
                        )
                        .context("DMA-BUF import failed")?;
                }
                if dmabuf.color != vvv_bridge_proto::ScanoutColor::Srgb
                    || matches!(&dmabuf.fourcc.to_le_bytes(), b"XR30" | b"AR30")
                {
                    tracing::debug!(buf_id, color = ?dmabuf.color, fourcc = %String::from_utf8_lossy(&dmabuf.fourcc.to_le_bytes()), "imported Linux color scanout");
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
                lease,
                scanout_id,
                buf_id,
                timestamp_ns,
                white_nits: nits,
            } => {
                let importer = self
                    .dmabuf
                    .as_ref()
                    .context("received DMA-BUF present in --shm mode")?;
                let imported = importer.get(buf_id).context("unknown DMA-BUF present")?;
                imported.wait_ready();
                self.last_shm = None;
                if nits != self.white_nits {
                    self.pq_scale = LinuxPqScale::new(nits).unwrap_or_else(|error| {
                        tracing::warn!(%error, nits, "using native Linux PQ levels");
                        None
                    });
                    self.white_nits = nits;
                }
                let buffer =
                    DmabufBuffer::from_dmabuf_with_scale(imported, self.pq_scale.as_ref())?;
                self.commit(
                    scanout_id,
                    buffer.with_lease(lease),
                    timestamp_ns,
                    MappingCache::default(),
                );
            }
            BridgeEvent::ScanoutRemoved { scanout_id } => {
                if let Some(preview) = &self.preview {
                    let retired = std::mem::take(&mut preview.lock().unwrap().mappings);
                    drop(retired);
                }
                self.screen
                    .remove_scanout(scanout_id, self.preview.is_some())?;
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
                // VNC retains its last shape when no image is available. Publish the
                // same transparent shape as a fully transparent guest cursor plane.
                self.cursor(1, 1, &[0; 4], 0, 0, None);
            }
            BridgeEvent::LeasedFrame {
                format,
                preference,
                scanout_id,
                width,
                height,
                timestamp_ns,
                lease,
            } => {
                // SAFETY: the local bridge forwards the producer's shared lock.
                // The mapping owns it until the last screen or encoder clone drops.
                let pixels = unsafe {
                    if self.preview.is_some() {
                        mappings.map(lease, width, height, format)?
                    } else {
                        Mapping::with_format(lease, width, height, format)?
                    }
                };
                let buffer = DmabufBuffer::from_lease(width, height, pixels, format, preference)?;
                if self.last_shm != Some((width, height, format)) {
                    tracing::info!(
                        scanout_id,
                        width,
                        height,
                        ?format,
                        "received leased SHM scanout"
                    );
                    self.last_shm = Some((width, height, format));
                }
                self.commit(scanout_id, buffer, timestamp_ns, mappings);
            }
            BridgeEvent::DisplayConfig {
                gestures,
                edr_capable,
                width,
                height,
                dpi,
                refresh_hz,
            } => {
                self.screen.set_gesture_route(gestures);
                self.seat.set_edr_capable(edr_capable);
                self.screen.set_configured_size(width, height);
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
            BridgeEvent::SeatState {
                self_conn_id,
                promoting,
                members,
            } => {
                let remote_members: Vec<RemoteMember> = members
                    .into_iter()
                    .map(|m| RemoteMember {
                        global_id: m.global_id,
                        is_self: m.conn_id == self_conn_id,
                        client_viewer_id: m.client_viewer_id,
                        protocol: m.protocol.as_str(),
                        preferred: m.preferred.map(|p| DisplayLayout {
                            backing: p.backing,
                            logical: p.logical,
                            refresh_hz: u32::from(p.refresh_hz),
                        }),
                    })
                    .collect();
                self.seat.apply_remote_state(promoting, &remote_members);
            }
            BridgeEvent::PrimaryPointer { x, y } => {
                self.screen.set_pointer((x, y));
            }
            BridgeEvent::ClipboardGrab {
                target_viewer_id,
                formats_mask,
            } => {
                self.seat
                    .clipboard
                    .dispatch(target_viewer_id, ClipboardEvent::Grab { formats_mask });
            }
            BridgeEvent::ClipboardRequest {
                target_viewer_id,
                request_id,
                format,
            } => {
                self.seat.clipboard.dispatch(
                    target_viewer_id,
                    ClipboardEvent::Request { request_id, format },
                );
            }
            BridgeEvent::ClipboardData {
                target_viewer_id,
                request_id,
                format,
                data,
            } => {
                self.seat.clipboard.dispatch(
                    target_viewer_id,
                    ClipboardEvent::Data {
                        request_id,
                        format,
                        data,
                    },
                );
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
            if let Some(output) = self.screen.output.get().and_then(|r| r.upgrade()) {
                output.publish_cursor(shared.as_deref());
            }
            self.screen.notify_observers();
        }
    }
}

struct DetachGuard {
    input: InputSender,
    seat: Arc<ViewerSeat>,
}

impl Drop for DetachGuard {
    fn drop(&mut self) {
        self.input.detach();
        self.seat.detach_remote();
    }
}

impl Capture {
    /// Receive only scanouts, without input, seat, cursor, audio or clipboard routing.
    pub fn preview(path: &std::path::Path, shm: bool, screen: Arc<Screen>) -> Result<Self> {
        Self::read_once(path, shm, screen, None, Arc::default())
    }

    pub fn watch(&self) -> PreviewInterest {
        let demand = self
            .preview
            .as_ref()
            .expect("watch requires a preview capture");
        demand.lock().unwrap().visible += 1;
        PreviewInterest(demand.clone())
    }

    /// Attach synchronously to a specific bridge. A mux must return to the picker
    /// on EOF, never reconnect a viewer to a replacement VM with the same name.
    pub fn connect_once(
        path: &std::path::Path,
        shm: bool,
        screen: Arc<Screen>,
        input: InputSender,
        seat: Arc<ViewerSeat>,
        max_fps: u32,
    ) -> Result<Self> {
        Self::read_once(path, shm, screen, Some((input, max_fps)), seat)
    }

    fn read_once(
        path: &std::path::Path,
        shm: bool,
        screen: Arc<Screen>,
        input: Option<(InputSender, u32)>,
        seat: Arc<ViewerSeat>,
    ) -> Result<Self> {
        let role = if input.is_none() {
            Subscription::Preview
        } else {
            Subscription::Viewer
        };
        let mut client = BridgeClient::subscribe(UnixStream::connect(path)?, role)?;
        let wake = client.try_clone_stream()?;
        let preview = if role == Subscription::Preview {
            Some(Arc::new(Mutex::new(Demand {
                stream: client.try_clone_stream()?,
                screen: screen.clone(),
                visible: 0,
                pending: false,
                pauses: 0,
                mappings: MappingCache::default(),
            })))
        } else {
            None
        };
        let mut guest = GuestCapture::new(shm, screen, seat)?;
        guest.preview = preview.clone();
        let guard = input
            .map(|(input, cap)| guest.attach(&mut client, input, cap))
            .transpose()?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("mux-capture".into())
            .spawn(move || {
                let _attachment = guard;
                while !flag.load(Ordering::Acquire) {
                    let result = match client.recv_timeout(-1) {
                        Ok(Some(event)) => guest.handle(event),
                        Ok(None) => continue,
                        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                        Err(e) => Err(e.into()),
                    };
                    if let Err(e) = result {
                        if !flag.load(Ordering::Acquire) {
                            tracing::warn!("mux capture stopped: {e:#}");
                        }
                        break;
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
            wake: Some(wake),
            preview,
        })
    }

    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    pub fn start(
        path: PathBuf,
        shm: bool,
        screen: Arc<Screen>,
        input: InputSender,
        seat: Arc<ViewerSeat>,
    ) -> Result<(Self, tokio::sync::oneshot::Receiver<String>)> {
        let stop = Arc::new(AtomicBool::new(false));
        let mut guest = GuestCapture::new(shm, screen, seat.clone())?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let stop_flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("guest-capture".into())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    while !stop_flag.load(Ordering::Acquire) {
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
                                        tracing::info!(
                                            socket = %path.display(),
                                            "waiting for guest bridge"
                                        );
                                        logged_wait = true;
                                    }
                                    std::thread::sleep(Duration::from_millis(100));
                                }
                                Err(err) => return Err(err.into()),
                            }
                        };
                        let _detach = guest.attach(&mut client, input.clone(), 240)?;
                        while !stop_flag.load(Ordering::Acquire) {
                            match client.recv_timeout(100) {
                                Ok(Some(event)) => guest.handle(event)?,
                                Ok(None) => {}
                                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                                    tracing::info!(
                                        socket = %path.display(),
                                        "bridge connection closed; waiting for reconnect"
                                    );
                                    guest.reset_connection();
                                    break;
                                }
                                Err(err) => return Err(err.into()),
                            }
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
                wake: None,
                preview: None,
            },
            rx,
        ))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(stream) = &self.wake {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_hide_replaces_the_shape_even_for_late_viewers() {
        let mut guest = GuestCapture {
            preview: None,
            hotspots: HashMap::new(),
            explicit_hotspots_seen: false,
            dmabuf: None,
            dmabuf_logged: false,
            white_nits: 0,
            pq_scale: None,
            last_shm: None,
            screen: Arc::default(),
            seat: Arc::default(),
        };
        let visible = || BridgeEvent::CursorShm {
            width: 1,
            height: 1,
            x: 0,
            y: 0,
            hotspot: Some((0, 0)),
            pixels: vec![0xff; 4],
        };
        let screen = guest.screen.clone();
        let current = || screen.cursor.lock().unwrap().clone().unwrap();
        guest.handle(visible()).unwrap();
        let shape = current();
        guest.handle(BridgeEvent::CursorHide).unwrap();
        let hidden = current();
        assert_eq!(hidden.serial, 0);
        assert_eq!(hidden.pixels, [0]);
        guest.handle(visible()).unwrap();
        assert_eq!(current().serial, shape.serial);
    }
}
