//! One immutable latest frame. Local capture and the SHM bridge can fall
//! behind independently without blocking the GPU or queuing old frames.
use crate::gpu::scanout::Pixels;
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::Shutdown,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use vvv_bridge_proto::{protocol as wire, shm};

// In addition to the current output and conversion scratch space. A stuck
// reader can pin at most this many exported targets across reconnections.
const MAX_LEASES: usize = 4;

// Leave room for the bridge and the reader in a 60 Hz interval. Never
// accumulate a queue to compensate for sustained slow rendering.
fn pacing_delay(elapsed: Duration) -> Duration {
    Duration::from_millis(15)
        .saturating_sub(elapsed)
        .min(Duration::from_millis(12))
}

pub(super) struct Frame {
    pub width: u32,
    pub height: u32,
    pub sequence: u64,
    pub ns: u64,
    pub pixels: Pixels,
    // One per socket until the kernel drops its last page reference. An
    // interrupted writer deliberately leaves its count set to block reuse.
    pub loans: AtomicUsize,
}

#[derive(Default)]
struct Latest {
    frame: Option<Arc<Frame>>,
    // Stays blank through wake until the guest presents a fresh surface.
    removed: bool,
    retired: VecDeque<Arc<Frame>>,
    cursor: Option<Arc<[u8]>>,
    hidden: bool,
    version: u64,
    requested: Option<(u16, u16, u16)>,
}

#[derive(Default)]
pub(super) struct Output {
    latest: Mutex<Latest>,
    leased: Mutex<Vec<Arc<Frame>>>,
    edr: AtomicBool,
    video: std::sync::atomic::AtomicU8,
    bitmap_reader: AtomicBool,
    ready: Condvar,
    mmio: Option<Arc<vvv_pvg_proto::MmioShm>>,
}

impl Output {
    pub fn edr_requested(&self) -> bool {
        self.edr.load(Ordering::Acquire)
    }

    fn request_video(&self, format: shm::Format, edr: Option<bool>) {
        self.video.store(format as u8, Ordering::Release);
        if let Some(enabled) = edr
            && self.edr.swap(enabled, Ordering::AcqRel) != enabled
            && let Some(mmio) = &self.mmio
        {
            mmio.notify_host_event();
        }
    }

    pub fn format(&self, w: u32, h: u32) -> shm::Format {
        if self.bitmap_reader.load(Ordering::Acquire) {
            return shm::Format::Bgra;
        }
        shm::Format::decode(self.video.load(Ordering::Acquire))
            .filter(|f| f.len(w, h).is_some())
            .unwrap_or_default()
    }
    pub fn requested(&self) -> Option<(u16, u16, u16)> {
        self.latest.lock().unwrap().requested
    }
    pub fn new(
        dir: &Path,
        bridge: Option<(PathBuf, u16)>,
        mmio: Arc<vvv_pvg_proto::MmioShm>,
    ) -> io::Result<Arc<Self>> {
        // A previous boot may have left a local capture socket behind.
        let listener = vvv_pvg_proto::bind_unix(&dir.join("display.sock"))?;
        let front = Arc::new(Self {
            mmio: Some(mmio),
            ..Self::default()
        });
        let local = front.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                local.bitmap_reader.store(true, Ordering::Release);
                let _ = local.send(stream, None);
                local.bitmap_reader.store(false, Ordering::Release);
            }
        });
        if let Some((path, hz)) = bridge {
            let output = front.clone();
            thread::spawn(move || {
                loop {
                    if let Ok(stream) = UnixStream::connect(&path) {
                        let _ = output.send(stream, Some(hz));
                        output.request_video(shm::Format::Bgra, None);
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            });
        }
        Ok(front)
    }

    pub fn remove_scanout(&self) {
        let mut latest = self.latest.lock().unwrap();
        latest.removed = true;
        let old = latest.frame.take();
        drop(latest);
        self.ready.notify_all();
        drop(old);
    }

    pub fn present(&self, frame: Frame) -> Pixels {
        let mut latest = self.latest.lock().unwrap();
        latest.removed = false;
        if let Some(old) = latest.frame.replace(Arc::new(frame)) {
            latest.retired.push_back(old);
        }
        // Keep a small pool. A writer may still be releasing a socket loan
        // from two presents ago. A stalled reader never blocks the producer.
        let free = latest
            .retired
            .iter()
            .position(|f| Arc::strong_count(f) == 1);
        let spare = free.and_then(|idx| latest.retired.remove(idx));
        let excess = (latest.retired.len() > MAX_LEASES + 1).then(|| latest.retired.pop_front());
        drop(latest);
        self.ready.notify_all();
        drop(excess);
        spare
            .and_then(Arc::into_inner)
            .filter(|f| f.loans.load(Ordering::Acquire) == 0)
            .map(|f| f.pixels)
            .unwrap_or_default()
    }

    pub fn cursor(&self, width: u32, height: u32, hotspot: u32, pixels: &[u8]) {
        let msg =
            wire::encode_cursor_shm(width, height, 0, 0, hotspot & 65535, hotspot >> 16, pixels);
        let mut s = self.latest.lock().unwrap();
        s.cursor = Some(msg.bytes.into());
        s.version += 1;
        self.ready.notify_all();
    }

    pub fn show(&self, show: bool) {
        let mut s = self.latest.lock().unwrap();
        s.hidden = !show;
        s.version += 1;
        self.ready.notify_all();
    }

    fn lend(&self, frame: &Arc<Frame>) -> io::Result<Option<OwnedFd>> {
        let Pixels::Device(target) = &frame.pixels else {
            return Ok(None);
        };
        if !target.shareable {
            return Ok(None);
        }
        let mut leased = self.leased.lock().unwrap();
        leased.retain(|old| match &old.pixels {
            Pixels::Device(t) => !shm::released(&t.file),
            Pixels::Host(..) => false,
        });
        let replay = leased.iter().any(|old| Arc::ptr_eq(old, frame));
        if !replay && leased.len() >= MAX_LEASES {
            return Ok(None);
        }
        let fd = shm::lend(&target.file)?;
        if !replay {
            leased.push(frame.clone());
        }
        Ok(Some(fd))
    }

    fn send(&self, stream: UnixStream, bridge: Option<u16>) -> io::Result<()> {
        // Let the two ends run independently for a few rows of a 4K
        // frame. The kernel may cap this hint at the local wmem_max.
        let bytes: libc::c_int = 1 << 20;
        // SAFETY: setsockopt copies this int during the call.
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                std::ptr::from_ref(&bytes).cast(),
                std::mem::size_of_val(&bytes) as _,
            );
        }
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        // Notice an idle viewer closing even if the desktop never changes.
        let closed = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut input = &stream;
                if bridge.is_some() {
                    let mut data = [0; wire::HEADER_LEN + 16];
                    while input.read_exact(&mut data[..wire::HEADER_LEN]).is_ok() {
                        if data[0] == wire::TAG_SCANOUT_FORMAT {
                            let header = data.first_chunk::<{ wire::HEADER_LEN }>().unwrap();
                            let Ok((_, flags, 0)) = wire::decode_header(header) else {
                                break;
                            };
                            let Some((format, edr)) = wire::decode_scanout_request(flags) else {
                                break;
                            };
                            self.request_video(format, edr);
                            continue;
                        }
                        if data[0] != wire::TAG_RESIZE
                            || input.read_exact(&mut data[wire::HEADER_LEN..]).is_err()
                        {
                            break;
                        }
                        let wire::DecodeFrame::Complete {
                            value:
                                wire::StreamerCommand::Resize {
                                    width,
                                    height,
                                    refresh_hz,
                                    ..
                                },
                            ..
                        } = wire::decode_streamer_command(&data)
                        else {
                            break;
                        };
                        if width > 4096 || height > 4096 {
                            eprintln!("ignoring oversized resize {width}x{height}");
                            continue;
                        }
                        let requested = (width as u16, height as u16, refresh_hz as u16);
                        let mut s = self.latest.lock().unwrap();
                        if s.requested != Some(requested) {
                            s.requested = Some(requested);
                            drop(s);
                            if let Some(mmio) = &self.mmio {
                                mmio.notify_host_event();
                            }
                            self.ready.notify_all();
                        }
                    }
                } else {
                    let _ = input.read(&mut [0]);
                }
                let _guard = self.latest.lock().unwrap();
                closed.store(true, Ordering::Relaxed);
                self.ready.notify_all();
            });
            let result = self.frames(&stream, bridge, &closed);
            let _ = stream.shutdown(Shutdown::Both);
            result
        })
    }

    // Only the SHM writer waits. Releasing the lock lets the GPU publish
    // its next frame and lets a cursor, resize or disconnect wake us.
    fn pace_lease<'a>(
        &'a self,
        state: MutexGuard<'a, Latest>,
        held: &mut Arc<Frame>,
        delay: Duration,
        closed: &AtomicBool,
    ) -> MutexGuard<'a, Latest> {
        let (cursor, requested) = (state.version, state.requested);
        let (state, _) = self
            .ready
            .wait_timeout_while(state, delay, |s| {
                !closed.load(Ordering::Relaxed)
                    && s.version == cursor
                    && s.requested == requested
                    && s.frame.as_ref().is_some_and(|f| Arc::ptr_eq(f, held))
            })
            .unwrap();
        // Release this frame early on its immediate successor. Otherwise
        // return to latest-only delivery after a mode change or a stall.
        if let Some(next) = &state.frame
            && !Arc::ptr_eq(next, held)
            && (state.requested != requested
                || next.sequence != held.sequence + 1
                || (next.width, next.height) != (held.width, held.height)
                || next.pixels.format() != held.pixels.format())
        {
            *held = next.clone();
        }
        state
    }

    fn frames(
        &self,
        mut stream: &UnixStream,
        bridge: Option<u16>,
        closed: &AtomicBool,
    ) -> io::Result<()> {
        let (mut last, mut cursor) = (0, 0);
        let mut blanked = false;
        let mut cpu = shm::LeasePool::default();
        let mut cpu_charge = crate::report::Charge::default();
        let pace = std::env::var("VVV_C1_PACE").as_deref() == Ok("1");
        let mut sent: Option<(Instant, shm::Format)> = None;
        let mut mode = (0, 0, 0);
        let mut loan: Option<Arc<Frame>> = None;
        loop {
            let mut s = self
                .ready
                .wait_while(self.latest.lock().unwrap(), |s| {
                    !closed.load(Ordering::Relaxed)
                        && s.frame.as_ref().is_none_or(|f| f.sequence == last)
                        && bridge.is_none_or(|hz| {
                            if s.removed {
                                return blanked;
                            }
                            s.version == cursor
                                && (s.frame.is_none() || s.requested.map_or(hz, |m| m.2) == mode.2)
                        })
                })
                .unwrap();
            if closed.load(Ordering::Relaxed) {
                return Ok(());
            }
            let mut frame = s.frame.clone().filter(|f| f.sequence != last);
            if let Some((when, format)) = sent
                && let Some(f) = &mut frame
                && f.sequence == last + 1
                && s.version == cursor
                && (f.width, f.height, s.requested.map_or(mode.2, |m| m.2)) == mode
                && f.pixels.format() == format
                && matches!(&f.pixels, Pixels::Device(t) if t.shareable)
            {
                let delay = pacing_delay(when.elapsed());
                if !delay.is_zero() {
                    s = self.pace_lease(s, f, delay, closed);
                    if closed.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                }
            }
            // Sleep can interrupt a paced write. Discard its held frame too.
            if s.removed {
                drop(s);
                if bridge.is_some() {
                    stream.write_all(&wire::encode_scanout_removed(0).bytes)?;
                    stream.write_all(&wire::encode_cursor_hide().bytes)?;
                    blanked = true;
                    cursor = 0;
                    sent = None;
                }
                continue;
            }
            blanked = false;
            let shape = if bridge.is_some() && s.version != cursor {
                cursor = s.version;
                if s.hidden {
                    Some(wire::encode_cursor_hide().bytes.into())
                } else {
                    s.cursor.clone()
                }
            } else {
                None
            };
            let hz = bridge.map(|default| s.requested.map_or(default, |m| m.2));
            let size = s.frame.as_ref().map(|f| (f.width, f.height));
            drop(s);
            if let Some(previous) = loan.take() {
                // sendfile can leave references to the memfd in the Unix
                // socket. A slow or disconnected reader forfeits recycling,
                // even if its last userspace Arc has already been dropped.
                let mut bytes: libc::c_int = -1;
                // SAFETY: a live socket and writable int for the queue size.
                if unsafe { libc::ioctl(stream.as_raw_fd(), libc::TIOCOUTQ, &mut bytes) } == 0
                    && bytes == 0
                {
                    previous.loans.fetch_sub(1, Ordering::Release);
                } else {
                    loan = Some(previous);
                }
            }
            if let (Some(hz), Some((w, h))) = (hz, size)
                && mode != (w, h, hz)
            {
                let mut config = wire::encode_video_offer(w, h, 192, hz.into());
                config.bytes[1] |= wire::DISPLAY_FLAG_EDR;
                stream.write_all(&config.bytes)?;
                mode = (w, h, hz);
            }
            if let Some(msg) = shape {
                stream.write_all(&msg)?;
            }
            let Some(f) = frame else { continue };
            let (w, h) = (f.width, f.height);
            last = f.sequence;
            sent = None;
            if bridge.is_some() {
                let lease = match &f.pixels {
                    Pixels::Device(t) if t.shareable => self.lend(&f)?,
                    _ => {
                        let fd = cpu.publish(&f.pixels)?;
                        cpu_charge.resize(cpu.allocated_bytes());
                        fd
                    }
                };
                let Some(fd) = lease else {
                    // Recheck the newest frame after a release even if the
                    // guest has gone idle. Never block the display thread.
                    drop(f);
                    last = 0;
                    thread::sleep(Duration::from_millis(4));
                    continue;
                };
                wire::send_msg_blocking(
                    stream.as_fd(),
                    wire::lease_with_format(0, w, h, f.ns, fd, f.pixels.format()),
                )?;
                sent = pace.then(|| (Instant::now(), f.pixels.format()));
                continue;
            }
            // display.sock is a separate local bitmap diagnostic.
            writeln!(stream, "BGRA {w} {h} {} {}", f.sequence, f.ns)?;
            if f.pixels.format() != shm::Format::Bgra {
                stream.write_all(&f.pixels.format().to_bgra(&f.pixels, w, h))?;
                continue;
            }
            if let Pixels::Device(t) = &f.pixels
                && loan.is_none()
            {
                f.loans.fetch_add(1, Ordering::Relaxed);
                send_pixels(stream, &t.file, &f.pixels)?;
                loan = Some(f);
            } else {
                stream.write_all(&f.pixels)?;
            }
        }
    }
}

// The offset belongs to this reader. The bridge and the local capture
// socket may be sending the same immutable pixels concurrently.
fn send_pixels(mut stream: &UnixStream, file: &std::fs::File, pixels: &[u8]) -> io::Result<()> {
    let mut offset: libc::off_t = 0;
    while (offset as usize) < pixels.len() {
        let left = pixels.len() - offset as usize;
        // SAFETY: both fds stay live. The kernel updates the local offset.
        let n = unsafe { libc::sendfile(stream.as_raw_fd(), file.as_raw_fd(), &mut offset, left) };
        if n < 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => {
                    return stream.write_all(&pixels[offset as usize..]);
                }
                _ => return Err(e),
            }
        }
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;

    #[test]
    fn display_starts_in_sdr_and_changes_only_on_explicit_range_requests() {
        let output = Output::default();
        assert!(!output.edr_requested());
        output.request_video(shm::Format::Bt2020Pq10, None);
        assert!(!output.edr_requested());
        output.request_video(shm::Format::Bgra, Some(true));
        assert!(output.edr_requested());
        assert_eq!(output.format(4, 2), shm::Format::Bgra);
        output.request_video(shm::Format::Bt2020Pq10, None);
        assert!(output.edr_requested());
        output.request_video(shm::Format::Bgra, None);
        assert!(output.edr_requested());
        output.request_video(shm::Format::Bgra, Some(false));
        assert!(!output.edr_requested());
    }

    #[test]
    fn pacing_bounds_the_wait_and_never_delays_a_late_frame() {
        for (elapsed, wait) in [(0, 12), (2, 12), (8, 7), (15, 0), (100, 0)] {
            assert_eq!(
                pacing_delay(Duration::from_millis(elapsed)),
                Duration::from_millis(wait)
            );
        }
    }

    #[test]
    fn pacing_releases_in_order_but_skips_stale_sizes_and_backlogs() {
        for (sequence, width, expected) in [(3, 1, 2), (3, 2, 3), (4, 1, 4)] {
            let output = latest();
            let closed = AtomicBool::new(false);
            let state = output.latest.lock().unwrap();
            let mut held = state.frame.clone().unwrap();
            thread::scope(|scope| {
                scope.spawn(|| {
                    output.present(Frame {
                        width,
                        height: 1,
                        sequence,
                        ns: sequence * 10,
                        loans: Default::default(),
                        pixels: Pixels::Host(
                            vec![0; 4 * width as usize],
                            Default::default(),
                            shm::Format::Bgra,
                        ),
                    });
                });
                let state = output.pace_lease(state, &mut held, Duration::from_secs(2), &closed);
                assert_eq!(state.frame.as_ref().unwrap().sequence, sequence);
                assert_eq!((held.sequence, held.ns), (expected, expected * 10));
            });
        }
    }

    #[test]
    fn cursor_update_wakes_a_paced_sender_without_a_new_frame() {
        let output = latest();
        let state = output.latest.lock().unwrap();
        let mut held = state.frame.clone().unwrap();
        let closed = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| output.show(false));
            let state = output.pace_lease(state, &mut held, Duration::from_secs(2), &closed);
            assert!(state.hidden);
            assert_eq!(held.ns, 20);
        });
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn stalled_leases_are_bounded_and_reused_only_after_release() -> anyhow::Result<()> {
        use crate::{
            gpu::{Gpu, scanout::Scanout},
            memory::{self, PAGE, View},
        };
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let gpu = Gpu::new()?;
        let mut scanout = Scanout::new(&gpu, crate::color::Display::Srgb)?;
        let input = memory::ram(PAGE)?;
        let source = scanout.source(View::map(&input, &[0])?)?;
        let out = Output::default();
        let mut readers = Vec::new();
        let mut spare = Pixels::default();
        for n in 1..=MAX_LEASES + 3 {
            let pixels = scanout.convert(&source, 0, 8, (1, 1), Default::default(), spare)?;
            spare = out.present(Frame {
                width: 1,
                height: 1,
                sequence: n as u64,
                ns: n as u64,
                pixels,
                loans: Default::default(),
            });
            let f = out.latest.lock().unwrap().frame.clone().unwrap();
            if n <= MAX_LEASES {
                readers.push(out.lend(&f)?.unwrap());
            } else {
                assert!(out.lend(&f)?.is_none());
            }
        }
        let f = out.latest.lock().unwrap().frame.clone().unwrap();
        let alias = readers[0].try_clone()?;
        readers.remove(0);
        assert!(out.lend(&f)?.is_none());
        drop(alias);
        assert!(out.lend(&f)?.is_some());
        Ok(())
    }

    #[test]
    fn concurrent_readers_get_only_the_active_prefix() -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        let file = crate::memory::ram(1024 * 1024).unwrap();
        let data: Vec<_> = (0..950_001).map(|i| (i % 253) as u8).collect();
        file.write_all_at(&data, 0)?;
        thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let (server, mut client) = UnixStream::pair().unwrap();
                    let expected = &data;
                    scope.spawn(move || {
                        let mut got = Vec::new();
                        client.read_to_end(&mut got).unwrap();
                        assert_eq!(&got, expected);
                    });
                    send_pixels(&server, &file, &data).unwrap();
                });
            }
        });
        Ok(())
    }

    #[test]
    fn slow_or_interrupted_reader_cannot_recycle_its_pixels() {
        let output = Output::default();
        let send = |n| {
            output.present(Frame {
                width: 1,
                height: 1,
                sequence: n,
                ns: n,
                loans: Default::default(),
                pixels: Pixels::Host(vec![n as u8; 4], Default::default(), shm::Format::Bgra),
            })
        };
        assert!(send(1).is_empty());
        let reader = output.latest.lock().unwrap().frame.clone().unwrap();
        assert!(send(2).is_empty());
        assert_eq!(&*send(3), &[2; 4]);
        assert_eq!(&*reader.pixels, &[1; 4]);
        reader.loans.fetch_add(1, Ordering::Relaxed);
        drop(reader);
        assert!(send(4).is_empty());
        assert_eq!(&*send(5), &[3; 4]);
    }

    fn latest() -> Output {
        let output = Output::default();
        output.present(Frame {
            width: 1,
            height: 1,
            sequence: 1,
            ns: 10,
            loans: Default::default(),
            pixels: Pixels::Host(vec![0; 4], Default::default(), shm::Format::Bgra),
        });
        output.present(Frame {
            width: 1,
            height: 1,
            sequence: 2,
            ns: 20,
            loans: Default::default(),
            pixels: Pixels::Host(vec![4, 3, 2, 1], Default::default(), shm::Format::Bgra),
        });
        output
    }

    #[test]
    fn a_new_capture_gets_the_latest_frame_even_on_an_idle_desktop() -> io::Result<()> {
        let output = latest();
        for _ in 0..2 {
            let (server, mut client) = UnixStream::pair()?;
            client.set_read_timeout(Some(Duration::from_secs(2)))?;
            thread::scope(|scope| {
                scope.spawn(|| output.send(server, None).unwrap());
                let mut got = [0; 18];
                client.read_exact(&mut got).unwrap();
                drop(client);
                assert_eq!(&got, b"BGRA 1 1 2 20\n\x04\x03\x02\x01");
            });
        }
        Ok(())
    }

    #[test]
    fn exhausted_host_pool_retries_the_latest_idle_frame() -> io::Result<()> {
        let _guard = crate::gpu::TEST_DEVICE.lock().unwrap();
        let output = Output::default();
        let (server, client) = UnixStream::pair()?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        thread::scope(|scope| {
            scope.spawn(|| output.send(server, Some(60)).unwrap());
            let read = || {
                let (tag, flags, data, fd) = wire::read_frame(client.as_fd()).unwrap().unwrap();
                assert_eq!((tag, flags, data.len()), (wire::TAG_SHM_FRAME, 1, 20));
                let ns = u64::from_le_bytes(data[12..].try_into().unwrap());
                // SAFETY: the read-only lease stays alive through the mapping.
                let map = unsafe { shm::Mapping::new(fd.unwrap(), 1, 1).unwrap() };
                assert_eq!(map.as_ref(), &[ns as u8; 4]);
                (ns, map)
            };
            let mut held = Vec::new();
            for sequence in 1..=7 {
                output.present(Frame {
                    width: 1,
                    height: 1,
                    sequence,
                    ns: sequence,
                    pixels: Pixels::Host(
                        vec![sequence as u8; 4],
                        Default::default(),
                        shm::Format::Bgra,
                    ),
                    loans: Default::default(),
                });
                if sequence == 1 {
                    assert_eq!(
                        wire::read_frame(client.as_fd()).unwrap().unwrap().0,
                        wire::TAG_DISPLAY_CONFIG
                    );
                }
                if sequence <= 4 {
                    held.push(read().1);
                }
            }
            // A cursor change crosses the same writer even when all four
            // slots are held. It also proves the writer has seen frame 7.
            output.show(false);
            assert_eq!(
                wire::read_frame(client.as_fd()).unwrap().unwrap().0,
                wire::TAG_CURSOR_HIDE
            );
            for (i, map) in held.iter().enumerate() {
                assert_eq!(map.as_ref(), &[i as u8 + 1; 4]);
            }
            held.pop();
            assert_eq!(read().0, 7);
            drop(client);
        });
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn bridge_lends_the_original_target_in_every_viewer_format() -> anyhow::Result<()> {
        use crate::{
            gpu::{Gpu, scanout::Scanout},
            memory::{self, PAGE, View},
        };
        use shm::Format;
        use std::os::unix::fs::MetadataExt;
        let _guard = crate::gpu::TEST_DEVICE.lock().unwrap();
        let gpu = Gpu::new()?;
        let mut scanout = Scanout::new(&gpu, crate::color::Display::Edr)?;
        let input = memory::ram(PAGE)?;
        let source = scanout.source(View::map(&input, &[0])?)?;
        let output = Output::default();
        let (server, client) = UnixStream::pair()?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        thread::scope(|scope| -> anyhow::Result<()> {
            scope.spawn(|| output.send(server, Some(60)).unwrap());
            let mut client = client;
            let mut spare = Pixels::default();
            for (i, format) in [
                Format::Nv12,
                Format::Nv12Avc,
                Format::Yuv444,
                Format::Bt2020Pq10,
                Format::Bgra,
            ]
            .into_iter()
            .enumerate()
            {
                client.write_all(&wire::request_format(format).bytes)?;
                let deadline = Instant::now() + Duration::from_secs(2);
                while output.format(4, 2) != format {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                let pixels = scanout.convert(&source, 0, 32, (4, 2), format, spare)?;
                let Pixels::Device(ref target) = pixels else {
                    unreachable!()
                };
                let inode = target.file.metadata()?.ino();
                let ns = 100 + i as u64;
                spare = output.present(Frame {
                    width: 4,
                    height: 2,
                    sequence: i as u64 + 1,
                    ns,
                    pixels,
                    loans: Default::default(),
                });
                if i == 0 {
                    let (tag, flags, ..) = wire::read_frame(client.as_fd())?.unwrap();
                    assert_eq!(tag, wire::TAG_DISPLAY_CONFIG);
                    assert_eq!(flags, wire::DISPLAY_FLAG_VIDEO | wire::DISPLAY_FLAG_EDR);
                }
                let (tag, flags, data, fd) = wire::read_frame(client.as_fd())?.unwrap();
                assert_eq!((tag, flags), (wire::TAG_SHM_FRAME, format as u8));
                assert_eq!(&data[..12], &[0, 0, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0]);
                assert_eq!(&data[12..], &ns.to_le_bytes());
                let file = std::fs::File::from(fd.unwrap());
                shm::validate_format(file.as_fd(), 4, 2, format)?;
                assert_eq!(file.metadata()?.ino(), inode);
            }
            Ok(())
        })
    }

    #[test]
    fn sleep_removes_the_replay_frame_until_the_next_present() -> io::Result<()> {
        let _guard = crate::gpu::TEST_DEVICE.lock().unwrap();
        let output = latest();
        output.cursor(1, 1, 0, &[1, 2, 3, 255]);
        for reconnect in [false, true] {
            let (server, client) = UnixStream::pair()?;
            client.set_read_timeout(Some(Duration::from_secs(2)))?;
            thread::scope(|scope| {
                scope.spawn(|| output.send(server, Some(60)).unwrap());
                let read = || wire::read_frame(client.as_fd()).unwrap().unwrap();
                if !reconnect {
                    assert_eq!(read().0, wire::TAG_DISPLAY_CONFIG);
                    assert_eq!(read().0, wire::TAG_CURSOR_SHM);
                    assert_eq!(read().0, wire::TAG_SHM_FRAME);
                    output.remove_scanout();
                }
                let (tag, _, data, _) = read();
                assert_eq!(
                    (tag, data.as_slice()),
                    (wire::TAG_SCANOUT_REMOVED, &[0; 4][..])
                );
                assert_eq!(read().0, wire::TAG_CURSOR_HIDE);
                assert!(output.latest.lock().unwrap().frame.is_none());
                if reconnect {
                    output.present(Frame {
                        width: 1,
                        height: 1,
                        sequence: 3,
                        ns: 30,
                        pixels: Pixels::Host(vec![3; 4], Default::default(), shm::Format::Bgra),
                        loans: Default::default(),
                    });
                    assert_eq!(read().0, wire::TAG_DISPLAY_CONFIG);
                    assert_eq!(read().0, wire::TAG_CURSOR_SHM);
                    let (tag, _, data, _) = read();
                    assert_eq!(tag, wire::TAG_SHM_FRAME);
                    assert_eq!(wire::decode_u64(&data[12..]), 30);
                }
                drop(client);
            });
        }
        Ok(())
    }

    #[test]
    fn bridge_sees_config_pixels_and_cursor_changes() -> io::Result<()> {
        let _guard = crate::gpu::TEST_DEVICE.lock().unwrap();
        let output = latest();
        let (server, client) = UnixStream::pair()?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        thread::scope(|scope| {
            scope.spawn(|| output.send(server, Some(60)).unwrap());
            let read = || {
                let (tag, _, bytes, fd) = wire::read_frame(client.as_fd()).unwrap().unwrap();
                if tag == wire::TAG_SHM_FRAME {
                    assert_eq!(bytes.len(), 20);
                    let pixels = unsafe { shm::Mapping::new(fd.unwrap(), 1, 1).unwrap() };
                    assert_eq!(pixels.as_ref(), &[4, 3, 2, 1]);
                } else {
                    assert!(fd.is_none());
                }
                (tag, bytes)
            };
            assert_eq!(read().0, wire::TAG_DISPLAY_CONFIG);
            assert_eq!(read().0, wire::TAG_SHM_FRAME);
            (&client)
                .write_all(&wire::encode_resize(1920, 1080, 192, 120).bytes)
                .unwrap();
            let (tag, config) = read();
            assert_eq!(tag, wire::TAG_DISPLAY_CONFIG);
            assert_eq!(&config[12..], &120u32.to_le_bytes());
            assert_eq!(output.requested(), Some((1920, 1080, 120)));
            output.cursor(1, 1, 0, &[0, 0, 0, 255]);
            assert_eq!(read().0, wire::TAG_CURSOR_SHM);
            output.show(false);
            assert_eq!(read().0, wire::TAG_CURSOR_HIDE);
            drop(client);
        });
        Ok(())
    }
}
