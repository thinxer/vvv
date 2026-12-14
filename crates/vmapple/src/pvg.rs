//! Apple GPU and IOSurface MMIO. The display worker owns the encode queue.
//! No renderer entry or GPU wait takes the other virtual devices' lock.
use crate::kvm;
use anyhow::{Result, ensure};
use base::AsRawDescriptor;
use hypervisor::{IoOperation, IoParams, Vm, kvm::KvmVm};
use reims_vgpu::{
    Device, DeviceConfig, Display, DisplayConfig, DisplayMode, FrameTarget, HostCallbacks,
    IoSurfaceDevice, IoSurfaceDeviceConfig, MemoryFile, MemoryMap, PixelFormat, RaiseInterrupt,
};
use std::{
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixListener,
    },
    path::Path,
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::Duration,
};

pub struct Pvg {
    gpu: Device,
    surface: IoSurfaceDevice,
}

fn irq(vm: Arc<KvmVm>, index: u32) -> RaiseInterrupt {
    Arc::new(move |_| {
        if let Err(e) = kvm::spi(&vm, index, true).and_then(|_| kvm::spi(&vm, index, false)) {
            eprintln!("PVG interrupt failed: {e}");
        }
    })
}

enum Change {
    Mode(u16, u16),
    Present,
    Resize(u16, u16, u16),
    Local(bool),
    Disconnected,
}

impl Pvg {
    pub fn new(vm: &Arc<KvmVm>, dir: &Path, hz: u16, bridge: Option<bool>) -> Result<Self> {
        let mut map = MemoryMap::new();
        for region in vm.get_memory().regions() {
            if region.guest_addr.0 != kvm::RAM {
                continue;
            }
            // SAFETY: both interrupt closures own the VM, keeping the shared
            // mapping and its backing alive until the devices are destroyed.
            unsafe {
                let fd =
                    BorrowedFd::borrow_raw(region.shm.as_raw_descriptor()).try_clone_to_owned()?;
                map.push_with_file(
                    region.guest_addr.0,
                    region.size as u64,
                    region.host_addr as *mut u8,
                    Some(MemoryFile {
                        fd: Arc::new(fd),
                        offset: region.shm_offset,
                    }),
                );
            }
        }
        ensure!(map.ranges().len() == 1, "expected one shared RAM region");
        let gpu = Device::new(DeviceConfig {
            memory_map: Some(map.clone()),
            use_iosurface_mapper: true,
            process_isolation: true,
            callbacks: HostCallbacks {
                raise_interrupt: Some(irq(vm.clone(), 0x11)),
                ..Default::default()
            },
            ..Default::default()
        })?;
        let surface = IoSurfaceDevice::new(IoSurfaceDeviceConfig {
            memory_map: Some(map),
            raise_interrupt: Some(irq(vm.clone(), 0x10)),
        })?;
        let (tx, rx) = mpsc::channel();
        let mode_tx = tx.clone();
        let resize_tx = tx.clone();
        let local_tx = tx.clone();
        let mut config = DisplayConfig::new(0, 1);
        config.name = Some("vvv".into());
        // macOS infers HiDPI from the fixed physical display size. Keep
        // a 1920-wide Retina client above its density threshold (~147 ppi).
        config.size_in_millimeters = (320., 220.);
        config.callbacks.mode_change = Some(Arc::new(move |w, h, _| {
            let _ = mode_tx.send(Change::Mode(w, h));
        }));
        config.callbacks.new_frame = Some(Arc::new(move || {
            let _ = tx.send(Change::Present);
        }));
        let front = Arc::new(Screen::default());
        let glyph = front.clone();
        config.callbacks.cursor_glyph = Some(Arc::new(move |g| {
            let mut bytes = g.rgba.to_vec();
            for pixel in bytes.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            let mut state = glyph.latest.lock().unwrap();
            state.shape = Some(vvv_bridge_proto::protocol::encode_cursor_shm(
                g.width,
                g.height,
                0,
                0,
                g.hot_spot.0.into(),
                g.hot_spot.1.into(),
                &bytes,
            ));
            state.version += 1;
            glyph.ready.notify_all();
        }));
        config.callbacks.cursor_move = Some(Arc::new(|| {}));
        let visibility = front.clone();
        config.callbacks.cursor_show = Some(Arc::new(move |show| {
            let mut state = visibility.latest.lock().unwrap();
            state.visible = Some(show != 0);
            state.version += 1;
            visibility.ready.notify_all();
        }));
        let display = gpu.new_display(config)?;
        let initial_hz = if bridge.is_some() { 30 } else { hz };
        display.set_modes(&[DisplayMode::new(3840, 2160, initial_hz.into())]);
        let dev = gpu.clone_ref();
        let stats = File::create_new(dir.join("frames.log"))?;
        let listener = UnixListener::bind(dir.join("display.sock"))?;
        if let Some(shm) = bridge {
            let socket = UnixListener::bind(dir.join("scanout.sock"))?;
            let display = front.clone();
            thread::Builder::new()
                .name("bridge-out".into())
                .spawn(move || serve(socket, display, Some(shm), resize_tx))?;
        }
        let screen = front.clone();
        thread::Builder::new()
            .name("screen".into())
            .spawn(move || serve(listener, screen, None, local_tx))?;
        thread::Builder::new()
            .name("scanout".into())
            .stack_size(16 << 20)
            .spawn(move || {
                if let Err(e) = render(dev, display, rx, front, stats, hz, initial_hz) {
                    eprintln!("scanout error: {e:#}");
                    std::process::exit(1);
                }
            })?;
        Ok(Self { gpu, surface })
    }

    pub fn access(&self, io: IoParams<'_>) -> Result<()> {
        let offset = io.address & 0xffff;
        let surface = io.address >= 0x3021_0000;
        match io.operation {
            IoOperation::Read(buf) => {
                ensure!(matches!(buf.len(), 4 | 8), "invalid PVG read size");
                if surface {
                    buf.copy_from_slice(&self.surface.mmio_read(offset).to_le_bytes()[..buf.len()]);
                } else {
                    for (i, word) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        *word = self.gpu.mmio_read(offset + 4 * i as u64).to_le_bytes();
                    }
                }
            }
            IoOperation::Write(buf) => {
                ensure!(matches!(buf.len(), 4 | 8), "invalid PVG write size");
                if surface {
                    let mut word = [0; 8];
                    word[..buf.len()].copy_from_slice(buf);
                    self.surface.mmio_write(offset, u64::from_le_bytes(word));
                } else {
                    for (i, word) in buf.as_chunks::<4>().0.iter().enumerate() {
                        self.gpu
                            .mmio_write(offset + 4 * i as u64, u32::from_le_bytes(*word));
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Completed {
    target: Arc<FrameTarget>,
    width: u32,
    hz: u16,
    seq: u64,
    ns: i64,
}

#[derive(Default)]
struct Screen {
    latest: Mutex<ScreenState>,
    ready: Condvar,
}

#[derive(Default)]
struct ScreenState {
    frame: Option<Completed>,
    version: u64,
    visible: Option<bool>,
    shape: Option<vvv_bridge_proto::protocol::OutMsg>,
}

fn serve(
    listener: UnixListener,
    front: Arc<Screen>,
    bridge: Option<bool>,
    tx: mpsc::Sender<Change>,
) {
    for stream in listener.incoming().flatten() {
        let Ok(mut input) = stream.try_clone() else {
            continue;
        };
        let closed = std::sync::atomic::AtomicBool::new(false);
        // A local reader measures the unrestricted display. Detect its departure
        // even on a static desktop where no further write would discover EOF.
        thread::scope(|scope| {
            scope.spawn(|| {
                use vvv_bridge_proto::protocol as wire;
                if bridge.is_some() {
                    let mut msg = [0; wire::HEADER_LEN + 16];
                    while input.read_exact(&mut msg).is_ok() {
                        let wire::DecodeFrame::Complete {
                            value:
                                wire::StreamerCommand::Resize {
                                    width,
                                    height,
                                    refresh_hz,
                                    ..
                                },
                            ..
                        } = wire::decode_streamer_command(&msg)
                        else {
                            break;
                        };
                        if tx
                            .send(Change::Resize(
                                width as u16,
                                height as u16,
                                refresh_hz as u16,
                            ))
                            .is_err()
                        {
                            break;
                        }
                    }
                    let _ = tx.send(Change::Disconnected);
                } else {
                    let _ = tx.send(Change::Local(true));
                    let _ = input.read(&mut [0u8; 1]);
                    let _ = tx.send(Change::Local(false));
                }
                let _guard = front.latest.lock().unwrap();
                closed.store(true, std::sync::atomic::Ordering::Relaxed);
                front.ready.notify_all();
            });
            if let Err(err) = send_frames(&stream, &front, bridge, &closed) {
                if bridge.is_some() {
                    eprintln!("scanout disconnected: {err:#}");
                }
            }
            let _ = stream.shutdown(std::net::Shutdown::Both);
        });
    }
}

// Hold only the frame being sent. A slow client skips to the latest
// completed target and never holds the scanout mutex during I/O.
fn send_frames(
    mut stream: &std::os::unix::net::UnixStream,
    front: &Screen,
    bridge: Option<bool>,
    closed: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    use vvv_bridge_proto::protocol as wire;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut packed = Vec::new();
    let mut output = bridge.map(crate::scanout::Output::new).transpose()?;
    let (mut last, mut cursor) = (0, 0);
    loop {
        let (frame, shape) = {
            let state = front
                .ready
                .wait_while(front.latest.lock().unwrap(), |s| {
                    !closed.load(std::sync::atomic::Ordering::Relaxed)
                        && s.frame.as_ref().is_none_or(|f| f.seq == last)
                        && (output.is_none() || s.version == cursor)
                })
                .unwrap();
            if closed.load(std::sync::atomic::Ordering::Relaxed) {
                return Ok(());
            }
            let shape = if output.is_some() && cursor != state.version {
                cursor = state.version;
                if state.visible == Some(false) {
                    Some(wire::encode_cursor_hide())
                } else {
                    state.shape.as_ref().map(|msg| wire::OutMsg {
                        bytes: msg.bytes.clone(),
                        offset: 0,
                        fd: None,
                    })
                }
            } else {
                None
            };
            (
                state.frame.as_ref().filter(|f| f.seq != last).cloned(),
                shape,
            )
        };
        if let Some(shape) = shape {
            wire::send_msg_blocking(stream.as_fd(), shape)?;
        }
        let Some(frame) = frame else { continue };
        let target = &frame.target;
        let (w, h) = (frame.width, target.height());
        let stride = target.width() as usize * 4;
        // SAFETY: published only after frame.wait. The frame Arc keeps the
        // target out of the free pool for the entire read.
        let data =
            unsafe { std::slice::from_raw_parts(target.mapped_pixels(), stride * h as usize) };
        // Raw and SHM sockets have no stride field. DMA-BUF consumers accept
        // aligned rows, including the padding outside the render viewport.
        let data = if w != target.width() && bridge != Some(false) {
            packed.clear();
            packed.reserve(w as usize * 4 * h as usize);
            for row in data.chunks_exact(stride) {
                packed.extend_from_slice(&row[..w as usize * 4]);
            }
            &packed[..]
        } else {
            data
        };
        if let Some(out) = &mut output {
            // Retry the newest frame if the ring is full. The guest may
            // remain idle indefinitely after this particular presentation.
            if !out.present(stream, w, h, frame.hz, frame.ns as u64, data)? {
                continue;
            }
        } else {
            writeln!(stream, "BGRA {w} {h} {} {}", frame.seq, frame.ns)?;
            stream.write_all(data)?;
        }
        last = frame.seq;
    }
}

fn render(
    dev: Device,
    display: Display,
    rx: mpsc::Receiver<Change>,
    front: Arc<Screen>,
    mut stats: File,
    local_hz: u16,
    initial_hz: u16,
) -> Result<()> {
    let mut offered = (3840, 2160, initial_hz);
    let mut remote_hz = initial_hz;
    let mut local = false;
    let mut mode = (0, 0);
    let mut pool: Vec<Arc<FrameTarget>> = Vec::new();
    let mut count = 0u64;
    while let Ok(first) = rx.recv() {
        let mut present = false;
        let mut requested = offered;
        for event in std::iter::once(first).chain(rx.try_iter()) {
            match event {
                Change::Mode(w, h) => {
                    eprintln!("PVG mode {w}x{h}");
                    mode = (w as u32, h as u32);
                    pool.clear();
                    front.latest.lock().unwrap().frame = None;
                }
                Change::Present => present = true,
                Change::Resize(w, h, hz) => {
                    requested.0 = w;
                    requested.1 = h;
                    remote_hz = hz;
                }
                Change::Local(active) => local = active,
                Change::Disconnected => remote_hz = 30,
            }
        }
        requested.2 = if local { local_hz } else { remote_hz };
        if requested != offered {
            offered = requested;
            let (w, h, hz) = offered;
            eprintln!("PVG requested {w}x{h} @ {hz} Hz");
            display.set_modes(&[DisplayMode::new(w, h, hz.into())]);
        }
        if !present || mode.0 == 0 || mode.1 == 0 {
            continue;
        }
        // Each reader holds at most one target in addition to the published one. No weak
        // references exist, so an exclusively owned target stays exclusive.
        let slot = match pool.iter_mut().position(|t| Arc::get_mut(t).is_some()) {
            Some(i) => i,
            None => {
                // Reims requires 256-byte aligned BGRA rows.
                let target = dev.new_mapped_frame_target(
                    mode.0.next_multiple_of(64),
                    mode.1,
                    PixelFormat::Bgra8Unorm,
                )?;
                ensure!(!target.mapped_pixels().is_null(), "unmapped BGRA target");
                pool.push(Arc::new(target));
                pool.len() - 1
            }
        };
        let target = &pool[slot];
        let viewport = reims_vgpu::Region {
            x: 0,
            y: 0,
            width: mode.0.into(),
            height: mode.1.into(),
        };
        let mut frame = match display.encode_frame(target, Some(viewport)) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("encode: {e}");
                continue;
            }
        };
        frame.commit()?;
        frame.wait()?;
        drop(frame);
        count += 1;
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: now is a writable timespec.
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
        }
        let ns = now.tv_sec * 1_000_000_000 + now.tv_nsec;
        front.latest.lock().unwrap().frame = Some(Completed {
            target: target.clone(),
            width: mode.0,
            hz: remote_hz,
            seq: count,
            ns,
        });
        front.ready.notify_all();
        writeln!(
            stats,
            "{ns} {count} {} {} {}",
            mode.0,
            mode.1,
            display.guest_present_count()
        )?;
    }
    Ok(())
}
