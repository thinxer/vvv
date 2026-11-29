mod dmabuf;
mod metadata;
use rustix::event::{PollFd, PollFlags, poll};
mod protocol;
mod shm;
use std::os::{
    fd::{AsFd, BorrowedFd},
    unix::net::UnixStream,
};
use std::{
    collections::HashMap,
    error::Error,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use wayland_server::{
    Display, ListeningSocket, Resource,
    backend::{ClientData, ClientId, DisconnectReason, ObjectId},
    protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
};

#[derive(Default)]
struct Guest {
    clients: AtomicUsize,
    had_client: AtomicBool,
}
impl ClientData for Guest {
    fn initialized(&self, _client_id: ClientId) {
        self.clients.fetch_add(1, Ordering::Relaxed);
        self.had_client.store(true, Ordering::Relaxed);
    }
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        self.clients.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Capture {
    surfaces: HashMap<ObjectId, protocol::Surface>,
    serial: u32,
    scanouts: HashMap<ObjectId, Option<u32>>,
    written: HashMap<ObjectId, Instant>,
    next_dmabuf_id: u64,
    fatal: Option<io::Error>,
    cursor: Vec<u8>,
    output: Output,
    start: Instant,
}

fn write_image(path: &Path, header: String, pixels: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(header.as_bytes())?;
    file.write_all(pixels)?;
    fs::rename(tmp, path)
}

impl Capture {
    fn capture(&mut self, surface: &WlSurface, buffer: &WlBuffer) -> io::Result<()> {
        let scanout = self.scanouts.get(&surface.id()).copied().flatten();
        if scanout.is_none()
            && self
                .surfaces
                .get(&surface.id())
                .and_then(|s| s.parent.as_ref())
                .is_none()
        {
            return Ok(());
        }
        if matches!(self.output, Output::Snapshots(_))
            && scanout.is_some()
            && self
                .written
                .get(&surface.id())
                .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
        {
            return Ok(());
        }
        if let Some(image) = buffer.data::<dmabuf::StreamImage>() {
            if let Output::Stream {
                mode: CaptureMode::Dmabuf | CaptureMode::Bridge,
                sink,
            } = &mut self.output
            {
                if let Some(id) = scanout {
                    sink.frame_dmabuf(id, image.id, &image.info, image.file.as_fd())?;
                } else {
                    let (x, y) = self.surfaces[&surface.id()].position;
                    sink.cursor_dmabuf(image.id, &image.info, image.file.as_fd(), x, y)?;
                }
                return Ok(());
            }
            return Err(io::Error::other("unexpected streaming DMA-BUF"));
        }
        if matches!(
            self.output,
            Output::Stream {
                mode: CaptureMode::Dmabuf,
                ..
            }
        ) && scanout.is_some()
        {
            return Err(io::Error::other(
                "received SHM scanout while DMA-BUF capture is required; pass --shm to allow CPU frame copies",
            ));
        }
        let buffer = buffer
            .data::<shm::Buffer>()
            .ok_or_else(|| io::Error::other("expected SHM buffer"))?;
        let (width, height, stride) = (buffer.width, buffer.height, buffer.stride);
        let pixels = buffer.read_pixels()?;
        let (x, y) = self.surfaces[&surface.id()].position;
        let output = match &mut self.output {
            Output::Snapshots(path) => path,
            Output::Stream { sink, .. } => {
                if let Some(id) = scanout {
                    sink.frame(id, width as u32, height as u32, pixels);
                } else {
                    sink.cursor(width as u32, height as u32, &pixels, x, y);
                }
                return Ok(());
            }
        };
        if let Some(id) = scanout {
            let mut rgb = Vec::with_capacity(width * height * 3);
            for p in pixels.chunks_exact(4) {
                rgb.extend_from_slice(&[p[2], p[1], p[0]]);
            }
            let name = format!("display-{id}-{width}x{height}.ppm");
            write_image(
                &output.join(&name),
                format!("P6\n{width} {height}\n255\n"),
                &rgb,
            )?;
            if self.written.insert(surface.id(), Instant::now()).is_none() {
                println!("scanout {id} {width}x{height} stride={stride}");
            }
        } else if pixels != self.cursor {
            let mut rgba = pixels.clone();
            for p in rgba.chunks_exact_mut(4) {
                p.swap(0, 2);
            }
            write_image(
                &output.join("cursor.pam"),
                format!(
                    "P7\nWIDTH {width}\nHEIGHT {height}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n"
                ),
                &rgba,
            )?;
            println!("cursor changed {width}x{height} position={},{}", x, y);
            self.cursor = pixels;
        }
        Ok(())
    }
}

/// Transport selection for live Wayland scanout capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    /// Require zero-copy DMA-BUF scanouts and reject SHM scanout fallback.
    Dmabuf,
    /// Use Wayland SHM scanouts and decline DMA-BUF buffer negotiation.
    Shm,
    /// Advertise DMA-BUF formats while also forwarding SHM scanouts to the bridge.
    Bridge,
}

enum Output {
    Snapshots(PathBuf),
    Stream {
        mode: CaptureMode,
        sink: Box<dyn CaptureSink>,
    },
}

/// Single-plane Linux DMA-BUF layout received over `zwp_linux_dmabuf_v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dmabuf {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub stride: u32,
    pub offset: u32,
    pub modifier: u64,
}

/// Buffers use tightly packed four-byte BGRX (desktop) or BGRA (cursor) pixels.
pub trait CaptureSink {
    fn frame(&mut self, display: u32, width: u32, height: u32, pixels: Vec<u8>);
    fn cursor(&mut self, width: u32, height: u32, pixels: &[u8], x: i32, y: i32);
    fn stopped(&self) -> bool;

    /// Import a DMA-BUF once when a Wayland `wl_buffer` is created.
    fn import_dmabuf(
        &mut self,
        _id: u64,
        _dmabuf: &Dmabuf,
        _fd: std::os::fd::BorrowedFd<'_>,
    ) -> io::Result<()> {
        Err(io::Error::other("DMA-BUF import unsupported"))
    }

    /// Present a previously imported DMA-BUF `wl_buffer` on `display`.
    /// The buffer is released to the client once this method returns.
    fn frame_dmabuf(
        &mut self,
        _display: u32,
        _id: u64,
        _dmabuf: &Dmabuf,
        _fd: std::os::fd::BorrowedFd<'_>,
    ) -> io::Result<()> {
        Err(io::Error::other("DMA-BUF frame capture unsupported"))
    }

    /// Present a previously imported DMA-BUF `wl_buffer` for the cursor plane.
    fn cursor_dmabuf(
        &mut self,
        _id: u64,
        _dmabuf: &Dmabuf,
        _fd: std::os::fd::BorrowedFd<'_>,
        _x: i32,
        _y: i32,
    ) -> io::Result<()> {
        Err(io::Error::other("DMA-BUF cursor capture unsupported"))
    }

    /// Release any cached import state when the Wayland `wl_buffer` is destroyed.
    fn destroy_dmabuf(&mut self, _id: u64) {}

    /// Notify the sink when a scanout surface is destroyed.
    fn scanout_removed(&mut self, _display: u32) {}
}

/// Poll-driven Wayland capture server for external event loops such as `vvv-bridge`.
pub struct WaylandServer {
    listener: ListeningSocket,
    display: Display<Capture>,
    state: Capture,
    guest: Arc<Guest>,
}

impl WaylandServer {
    pub fn bind(
        socket: PathBuf,
        mode: CaptureMode,
        sink: impl CaptureSink + 'static,
    ) -> Result<Self, Box<dyn Error>> {
        let listener = ListeningSocket::bind_absolute(std::path::absolute(socket)?)?;
        let display = Display::<Capture>::new()?;
        let dh = display.handle();
        protocol::register(&dh);
        metadata::register(&dh);
        let state = Capture {
            surfaces: HashMap::new(),
            serial: 0,
            scanouts: HashMap::new(),
            written: HashMap::new(),
            next_dmabuf_id: 1,
            fatal: None,
            cursor: Vec::new(),
            output: Output::Stream {
                mode,
                sink: Box::new(sink),
            },
            start: Instant::now(),
        };
        Ok(Self {
            listener,
            display,
            state,
            guest: Arc::new(Guest::default()),
        })
    }

    pub fn listener_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }

    pub fn display_fd(&self) -> BorrowedFd<'_> {
        self.display.as_fd()
    }

    pub fn poll_once(&mut self) -> Result<(), Box<dyn Error>> {
        while let Some(stream) = self.listener.accept()? {
            self.display
                .handle()
                .insert_client(stream, self.guest.clone())?;
        }
        self.display.dispatch_clients(&mut self.state)?;
        self.display.flush_clients()?;
        if let Some(err) = self.state.fatal.take() {
            return Err(err.into());
        }
        Ok(())
    }

    pub fn guest_exited(&self) -> bool {
        self.guest.had_client.load(Ordering::Relaxed)
            && self.guest.clients.load(Ordering::Relaxed) == 0
    }
}

pub fn run(
    socket: PathBuf,
    mode: CaptureMode,
    sink: impl CaptureSink + 'static,
) -> Result<(), Box<dyn Error>> {
    let listener = ListeningSocket::bind_absolute(std::path::absolute(socket)?)?;
    serve(
        &listener,
        || listener.accept(),
        Output::Stream {
            mode,
            sink: Box::new(sink),
        },
    )
}

pub fn snapshots(socket: PathBuf, output: PathBuf) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(&output)?;
    let listener = ListeningSocket::bind_absolute(std::path::absolute(socket)?)?;
    serve(&listener, || listener.accept(), Output::Snapshots(output))
}

fn serve(
    listener: &impl AsFd,
    accept: impl Fn() -> io::Result<Option<UnixStream>>,
    output: Output,
) -> Result<(), Box<dyn Error>> {
    let mut display = Display::<Capture>::new()?;
    let dh = display.handle();
    protocol::register(&dh);
    metadata::register(&dh);
    let guest = Arc::new(Guest::default());
    let mut state = Capture {
        surfaces: HashMap::new(),
        serial: 0,
        scanouts: HashMap::new(),
        written: HashMap::new(),
        next_dmabuf_id: 1,
        fatal: None,
        cursor: Vec::new(),
        output,
        start: Instant::now(),
    };
    loop {
        let mut fds = [
            PollFd::new(listener, PollFlags::IN),
            PollFd::new(&display, PollFlags::IN),
        ];
        let timeout = rustix::event::Timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        let timeout = match &state.output {
            Output::Stream { sink, .. } if sink.stopped() => return Ok(()),
            Output::Stream { .. } => Some(&timeout),
            Output::Snapshots(_) => None,
        };
        if let Err(err) = poll(&mut fds, timeout) {
            if err == rustix::io::Errno::INTR {
                continue;
            }
            return Err(err.into());
        }
        while let Some(stream) = accept()? {
            display.handle().insert_client(stream, guest.clone())?;
        }
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        if let Some(err) = state.fatal.take() {
            return Err(err.into());
        }
    }
}
