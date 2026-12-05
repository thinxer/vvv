//! Pure-Rust `vhost-user-snd` backend exposing a single 48 kHz stereo playback stream.

pub mod device;
pub mod protocol;

pub use device::{AudioSink, VirtioSndDevice};
use protocol::{CTRL_QUEUE, NUM_QUEUES, RX_QUEUE, TX_QUEUE};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use vhost_core::vhost::VhostState;

const MIN_TIMER_ARM: Duration = Duration::from_micros(100);

pub struct VhostSndServer {
    sock_path: PathBuf,
    listener: UnixListener,
    conn: Option<VhostState>,
    device: VirtioSndDevice,
    timer_fd: OwnedFd,
    timer_armed: bool,
}

impl VhostSndServer {
    pub fn bind(sock_path: PathBuf) -> io::Result<Self> {
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        listener.set_nonblocking(true)?;
        let timer_fd = create_timerfd()?;
        Ok(Self {
            sock_path,
            listener,
            conn: None,
            device: VirtioSndDevice::new(),
            timer_fd,
            timer_armed: false,
        })
    }

    pub fn push_poll_fds<'a>(&'a self, out: &mut Vec<PollFd<'a>>) {
        out.push(PollFd::new(&self.listener, PollFlags::IN));
        out.push(PollFd::new(&self.timer_fd, PollFlags::IN));
        if let Some(conn) = &self.conn {
            out.push(PollFd::new(&conn.stream, PollFlags::IN));
            for q in &conn.queues {
                if let Some(kfd) = &q.kick_fd {
                    out.push(PollFd::new(kfd, PollFlags::IN));
                }
            }
        }
    }

    pub fn poll_once(&mut self, sink: &mut impl AudioSink) -> io::Result<()> {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    self.device.reset_device();
                    self.set_timer(None)?;
                    self.conn = Some(VhostState::new(stream, NUM_QUEUES)?);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }

        drain_timerfd(borrow_fd(&self.timer_fd));

        if let Some(conn) = &mut self.conn {
            let alive = match conn.handle_readable(&mut self.device) {
                Ok(alive) => alive,
                Err(err) => {
                    eprintln!("vhost-snd: vhost-user connection error: {err}");
                    false
                }
            };
            if !alive {
                self.device.reset_device();
                self.conn = None;
                self.set_timer(None)?;
                return Ok(());
            }

            for q in &conn.queues {
                q.drain_kick();
            }

            let now = Instant::now();
            // Split queues to borrow ctrlq (0), txq (2), rxq (3) simultaneously.
            let (head, tail) = conn.queues.split_at_mut(TX_QUEUE);
            let ctrlq = &mut head[CTRL_QUEUE];
            let (tx_slice, rx_slice) = tail.split_at_mut(RX_QUEUE - TX_QUEUE);
            let txq = &mut tx_slice[0];
            let rxq = &mut rx_slice[0];

            self.device.process_ctrlq(&conn.mem, ctrlq, txq, now)?;
            self.device.process_txq(&conn.mem, txq, now)?;
            self.device.process_rxq(&conn.mem, rxq)?;
            let next_due = self.device.drain_due_tx(txq, Instant::now(), sink);
            self.set_timer(next_due)?;
        } else {
            self.set_timer(None)?;
        }

        Ok(())
    }

    /// Runs the `vhost-user-snd` event loop on the current thread until `stop` is set.
    pub fn run_until_stopped(&mut self, stop: &AtomicBool, sink: &mut impl AudioSink) -> io::Result<()> {
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        while !stop.load(Ordering::Acquire) {
            {
                let mut fds = Vec::with_capacity(8);
                self.push_poll_fds(&mut fds);
                if let Err(err) = poll(&mut fds, Some(&timeout)) {
                    if err == rustix::io::Errno::INTR {
                        continue;
                    }
                    return Err(io::Error::from_raw_os_error(err.raw_os_error()));
                }
            }
            self.poll_once(sink)?;
        }
        Ok(())
    }

    fn set_timer(&mut self, delay: Option<Duration>) -> io::Result<()> {
        match delay {
            Some(d) => {
                arm_timerfd(borrow_fd(&self.timer_fd), Some(d))?;
                self.timer_armed = true;
            }
            None => {
                if self.timer_armed {
                    arm_timerfd(borrow_fd(&self.timer_fd), None)?;
                    self.timer_armed = false;
                }
            }
        }
        Ok(())
    }
}

impl Drop for VhostSndServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.sock_path);
    }
}

fn borrow_fd(fd: &OwnedFd) -> BorrowedFd<'_> {
    use std::os::fd::AsFd;
    fd.as_fd()
}

fn create_timerfd() -> io::Result<OwnedFd> {
    let raw = unsafe {
        libc::timerfd_create(
            libc::CLOCK_MONOTONIC,
            libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn arm_timerfd(fd: BorrowedFd<'_>, delay: Option<Duration>) -> io::Result<()> {
    let value = match delay {
        None => libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        Some(d) => {
            let d = d.max(MIN_TIMER_ARM);
            libc::timespec {
                tv_sec: d.as_secs() as libc::time_t,
                tv_nsec: d.subsec_nanos() as libc::c_long,
            }
        }
    };
    let spec = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: value,
    };
    let rc = unsafe { libc::timerfd_settime(fd.as_raw_fd(), 0, &spec, std::ptr::null_mut()) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn drain_timerfd(fd: BorrowedFd<'_>) {
    let mut buf = [0u8; 8];
    loop {
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::*;
    use std::fs::File;
    use std::io::Write;
    use std::mem::size_of;
    use std::os::fd::AsFd;
    use vhost_core::pod::{as_pod_bytes, read_pod};
    use vhost_core::vhost::{VhostHandler, VhostState, VhostUserMsgHeader};
    use vhost_core::vring::{GuestMemory, SplitVring};

    const RING_STRIDE: u64 = 0x4000;
    const DATA_GPA: u64 = 0x1001_0000;
    const DESC_FLAGS_NEXT: u16 = 1;
    const DESC_FLAGS_WRITE: u16 = 2;

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct TestDesc {
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    }

    #[derive(Default)]
    struct RecordingAudioSink {
        chunks: Vec<(u32, u16, Vec<u8>)>,
    }

    impl AudioSink for RecordingAudioSink {
        fn audio_pcm(&mut self, sample_rate: u32, channels: u16, pcm: &[u8]) {
            self.chunks.push((sample_rate, channels, pcm.to_vec()));
        }
    }

    fn setup_mem_and_queues() -> (GuestMemory, SplitVring, SplitVring, SplitVring, OwnedFd) {
        let size = 256 * 1024;
        let raw = unsafe { libc::memfd_create(c"vhost-snd-test".as_ptr(), libc::MFD_CLOEXEC) };
        let mut f = unsafe { File::from_raw_fd(raw) };
        f.write_all(&vec![0u8; size]).unwrap();
        let fd: OwnedFd = f.into();
        let mem = GuestMemory::from_mmap_regions(&[(
            0x1000_0000,
            size as u64,
            0x7f00_0000_0000,
            0,
            fd.as_fd(),
        )])
        .unwrap();

        let make_q = |idx: usize| {
            let base = 0x7f00_0000_0000u64 + (idx as u64) * RING_STRIDE;
            let mut q = SplitVring::default();
            q.size = 16;
            q.enabled = true;
            q.set_addrs(&mem, base, base + 0x2000, base + 0x1000)
                .unwrap();
            q
        };
        let (q0, q2, q3) = (make_q(0), make_q(2), make_q(3));
        (mem, q0, q2, q3, fd)
    }

    fn write_gpa(mem: &GuestMemory, gpa: u64, bytes: &[u8]) {
        let ptr = mem.gpa_to_ptr_mut(gpa, bytes.len()).unwrap();
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        }
    }

    fn read_gpa(mem: &GuestMemory, gpa: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        mem.read_gpa(gpa, &mut out).unwrap();
        out
    }

    fn enqueue_pair(
        mem: &GuestMemory,
        q: &SplitVring,
        avail_slot: &mut u16,
        req_gpa: u64,
        req: &[u8],
        resp_gpa: u64,
        resp_len: u32,
    ) -> u16 {
        let head = (*avail_slot * 2) % q.size;
        let d0 = TestDesc {
            addr: req_gpa,
            len: req.len() as u32,
            flags: DESC_FLAGS_NEXT,
            next: head + 1,
        };
        let d1 = TestDesc {
            addr: resp_gpa,
            len: resp_len,
            flags: DESC_FLAGS_WRITE,
            next: 0,
        };
        let desc_ptr = mem
            .hva_to_ptr_mut(q.desc_addr, usize::from(q.size) * 16)
            .unwrap();
        let avail_ptr = mem
            .hva_to_ptr_mut(q.avail_addr, 6 + usize::from(q.size) * 2)
            .unwrap();
        write_gpa(mem, req_gpa, req);
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&d0 as *const TestDesc).cast::<u8>(),
                desc_ptr.add(head as usize * 16),
                16,
            );
            std::ptr::copy_nonoverlapping(
                (&d1 as *const TestDesc).cast::<u8>(),
                desc_ptr.add((head + 1) as usize * 16),
                16,
            );
            let avail_idx_ptr = avail_ptr.cast::<u16>().add(1);
            let ring_ptr = avail_ptr.cast::<u16>().add(2 + (*avail_slot % q.size) as usize);
            ring_ptr.write_volatile(head.to_le());
            std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
            *avail_slot += 1;
            avail_idx_ptr.write_volatile(avail_slot.to_le());
        }
        head
    }

    fn used_idx(mem: &GuestMemory, q: &SplitVring) -> u16 {
        let used_ptr = mem
            .hva_to_ptr_mut(q.used_addr, 6 + usize::from(q.size) * 8)
            .unwrap();
        unsafe { u16::from_le((used_ptr as *const u16).add(1).read_volatile()) }
    }

    fn ctrl_call(
        mem: &GuestMemory,
        ctrlq: &mut SplitVring,
        txq: &mut SplitVring,
        avail_slot: &mut u16,
        dev: &mut VirtioSndDevice,
        now: Instant,
        req: &[u8],
        resp_len: usize,
    ) -> Vec<u8> {
        let req_gpa = DATA_GPA;
        let resp_gpa = DATA_GPA + 0x1000;
        write_gpa(mem, resp_gpa, &vec![0u8; resp_len]);
        enqueue_pair(mem, ctrlq, avail_slot, req_gpa, req, resp_gpa, resp_len as u32);
        let before = used_idx(mem, ctrlq);
        dev.process_ctrlq(mem, ctrlq, txq, now).unwrap();
        assert_eq!(used_idx(mem, ctrlq), before + 1);
        read_gpa(mem, resp_gpa, resp_len)
    }

    #[test]
    fn vhost_negotiation_and_config() {
        let mut dev = VirtioSndDevice::new();
        assert_eq!(dev.queue_num(), 4);
        let mut cfg_bytes = [0u8; size_of::<VirtioSndConfig>()];
        dev.read_config(0, &mut cfg_bytes);
        let cfg: VirtioSndConfig = read_pod(&cfg_bytes).unwrap();
        assert_eq!(
            cfg,
            VirtioSndConfig {
                jacks: 0,
                streams: 1,
                chmaps: 1,
                controls: 0,
            }
        );

        let mut vstate = VhostState::in_memory(NUM_QUEUES);
        assert_eq!(vstate.queues.len(), 4);
        // FE_GET_QUEUE_NUM = 17, FLAG_VERSION_1 = 1
        let rep = vstate
            .dispatch_message(
                &VhostUserMsgHeader {
                    request: 17,
                    flags: 1,
                    size: 0,
                },
                &[],
                vec![],
                &mut dev,
            )
            .unwrap()
            .unwrap();
        assert_eq!(read_pod::<u64>(&rep.payload).unwrap(), 4);
    }

    #[test]
    fn pcm_info_chmap_and_param_validation() {
        let (mem, mut ctrlq, mut txq, _rxq, _fd) = setup_mem_and_queues();
        let mut dev = VirtioSndDevice::new();
        let mut ctrl_slot = 0u16;
        let now = Instant::now();

        let resp = ctrl_call(
            &mem,
            &mut ctrlq,
            &mut txq,
            &mut ctrl_slot,
            &mut dev,
            now,
            as_pod_bytes(&VirtioSndQueryInfo {
                hdr: VirtioSndHdr {
                    code: VIRTIO_SND_R_PCM_INFO,
                },
                start_id: 0,
                count: 1,
                size: size_of::<VirtioSndPcmInfo>() as u32,
            }),
            size_of::<VirtioSndHdr>() + size_of::<VirtioSndPcmInfo>(),
        );
        assert_eq!(read_pod::<VirtioSndHdr>(&resp).unwrap().code, VIRTIO_SND_S_OK);
        let info: VirtioSndPcmInfo = read_pod(&resp[size_of::<VirtioSndHdr>()..]).unwrap();
        assert_eq!(info.direction, VIRTIO_SND_D_OUTPUT);
        assert_eq!((info.channels_min, info.channels_max), (2, 2));
        assert_eq!(info.formats, 1u64 << VIRTIO_SND_PCM_FMT_S16);
        assert_eq!(info.rates, 1u64 << VIRTIO_SND_PCM_RATE_48000);

        let resp = ctrl_call(
            &mem,
            &mut ctrlq,
            &mut txq,
            &mut ctrl_slot,
            &mut dev,
            now,
            as_pod_bytes(&VirtioSndQueryInfo {
                hdr: VirtioSndHdr {
                    code: VIRTIO_SND_R_CHMAP_INFO,
                },
                start_id: 0,
                count: 1,
                size: size_of::<VirtioSndChmapInfo>() as u32,
            }),
            size_of::<VirtioSndHdr>() + size_of::<VirtioSndChmapInfo>(),
        );
        assert_eq!(read_pod::<VirtioSndHdr>(&resp).unwrap().code, VIRTIO_SND_S_OK);
        let chmap: VirtioSndChmapInfo = read_pod(&resp[size_of::<VirtioSndHdr>()..]).unwrap();
        assert_eq!(chmap.channels, 2);
        assert_eq!(chmap.positions[0], VIRTIO_SND_CHMAP_FL);
        assert_eq!(chmap.positions[1], VIRTIO_SND_CHMAP_FR);

        // Unsupported sample rate (44.1 kHz) must return VIRTIO_SND_S_NOT_SUPP.
        let bad_rate = VirtioSndPcmSetParams {
            hdr: VirtioSndPcmHdr {
                hdr: VirtioSndHdr {
                    code: VIRTIO_SND_R_PCM_SET_PARAMS,
                },
                stream_id: 0,
            },
            buffer_bytes: 7680,
            period_bytes: 1920,
            features: 0,
            channels: 2,
            format: VIRTIO_SND_PCM_FMT_S16,
            rate: 6,
            padding: 0,
        };
        let resp = ctrl_call(
            &mem,
            &mut ctrlq,
            &mut txq,
            &mut ctrl_slot,
            &mut dev,
            now,
            as_pod_bytes(&bad_rate),
            4,
        );
        assert_eq!(read_pod::<VirtioSndHdr>(&resp).unwrap().code, VIRTIO_SND_S_NOT_SUPP);

        let valid = VirtioSndPcmSetParams {
            rate: VIRTIO_SND_PCM_RATE_48000,
            ..bad_rate
        };
        let resp = ctrl_call(
            &mem,
            &mut ctrlq,
            &mut txq,
            &mut ctrl_slot,
            &mut dev,
            now,
            as_pod_bytes(&valid),
            4,
        );
        assert_eq!(read_pod::<VirtioSndHdr>(&resp).unwrap().code, VIRTIO_SND_S_OK);
    }

    #[test]
    fn tx_pacing_and_release_flushes_pending_before_ctrl_reply() {
        let (mem, mut ctrlq, mut txq, mut rxq, _fd) = setup_mem_and_queues();
        let mut dev = VirtioSndDevice::new();
        let mut ctrl_slot = 0u16;
        let mut tx_slot = 0u16;
        let mut sink = RecordingAudioSink::default();
        let t0 = Instant::now();

        let set_params = VirtioSndPcmSetParams {
            hdr: VirtioSndPcmHdr {
                hdr: VirtioSndHdr {
                    code: VIRTIO_SND_R_PCM_SET_PARAMS,
                },
                stream_id: 0,
            },
            buffer_bytes: 1920 * 4,
            period_bytes: 1920,
            features: 0,
            channels: 2,
            format: VIRTIO_SND_PCM_FMT_S16,
            rate: VIRTIO_SND_PCM_RATE_48000,
            padding: 0,
        };
        assert_eq!(
            read_pod::<VirtioSndHdr>(&ctrl_call(
                &mem,
                &mut ctrlq,
                &mut txq,
                &mut ctrl_slot,
                &mut dev,
                t0,
                as_pod_bytes(&set_params),
                4,
            ))
            .unwrap()
            .code,
            VIRTIO_SND_S_OK
        );
        assert_eq!(
            read_pod::<VirtioSndHdr>(&ctrl_call(
                &mem,
                &mut ctrlq,
                &mut txq,
                &mut ctrl_slot,
                &mut dev,
                t0,
                as_pod_bytes(&VirtioSndPcmHdr {
                    hdr: VirtioSndHdr {
                        code: VIRTIO_SND_R_PCM_PREPARE,
                    },
                    stream_id: 0,
                }),
                4,
            ))
            .unwrap()
            .code,
            VIRTIO_SND_S_OK
        );

        // Pre-buffer 3 x 10ms (1920-byte) periods while in PREPARED state.
        let mut resp_gpas = [0u64; 3];
        for i in 0..3usize {
            let req_gpa = DATA_GPA + 0x2000 + (i as u64) * 0x1000;
            let resp_gpa = DATA_GPA + 0x8000 + (i as u64) * 0x100;
            resp_gpas[i] = resp_gpa;
            let mut pkt = Vec::with_capacity(4 + 1920);
            pkt.extend_from_slice(&0u32.to_le_bytes());
            pkt.extend(std::iter::repeat_n((i + 1) as u8, 1920));
            enqueue_pair(&mem, &txq, &mut tx_slot, req_gpa, &pkt, resp_gpa, 8);
        }
        dev.process_txq(&mem, &mut txq, t0).unwrap();
        // Status is written up front while descriptor completion awaits real-time pacing.
        assert_eq!(used_idx(&mem, &txq), 0);
        assert!(dev.drain_due_tx(&mut txq, t0, &mut sink).is_none());
        assert!(sink.chunks.is_empty());

        // START releases period 0 immediately and schedules period 1 in 10ms.
        assert_eq!(
            read_pod::<VirtioSndHdr>(&ctrl_call(
                &mem,
                &mut ctrlq,
                &mut txq,
                &mut ctrl_slot,
                &mut dev,
                t0,
                as_pod_bytes(&VirtioSndPcmHdr {
                    hdr: VirtioSndHdr {
                        code: VIRTIO_SND_R_PCM_START,
                    },
                    stream_id: 0,
                }),
                4,
            ))
            .unwrap()
            .code,
            VIRTIO_SND_S_OK
        );
        let due = dev.drain_due_tx(&mut txq, t0, &mut sink).unwrap();
        assert_eq!(due, Duration::from_millis(10));
        assert_eq!(used_idx(&mem, &txq), 1);
        assert_eq!(sink.chunks.len(), 1);
        assert_eq!(sink.chunks[0].0, 48_000);
        assert_eq!(sink.chunks[0].1, 2);
        assert_eq!(sink.chunks[0].2, vec![1u8; 1920]);
        let st0: VirtioSndPcmStatus = read_pod(&read_gpa(&mem, resp_gpas[0], 8)).unwrap();
        assert_eq!(st0.status, VIRTIO_SND_S_OK);

        // At +5ms nothing else is due yet.
        let due_mid = dev
            .drain_due_tx(&mut txq, t0 + Duration::from_millis(5), &mut sink)
            .unwrap();
        assert_eq!(due_mid, Duration::from_millis(5));
        assert_eq!(used_idx(&mem, &txq), 1);

        // At +10ms period 1 emits; period 2 remains queued.
        let due2 = dev
            .drain_due_tx(&mut txq, t0 + Duration::from_millis(10), &mut sink)
            .unwrap();
        assert_eq!(due2, Duration::from_millis(10));
        assert_eq!(used_idx(&mem, &txq), 2);
        assert_eq!(sink.chunks.len(), 2);
        assert_eq!(sink.chunks[1].2, vec![2u8; 1920]);

        // STOP then RELEASE flushes remaining period 2 descriptor BEFORE responding OK on ctrlq.
        let t_stop = t0 + Duration::from_millis(12);
        assert_eq!(
            read_pod::<VirtioSndHdr>(&ctrl_call(
                &mem,
                &mut ctrlq,
                &mut txq,
                &mut ctrl_slot,
                &mut dev,
                t_stop,
                as_pod_bytes(&VirtioSndPcmHdr {
                    hdr: VirtioSndHdr {
                        code: VIRTIO_SND_R_PCM_STOP,
                    },
                    stream_id: 0,
                }),
                4,
            ))
            .unwrap()
            .code,
            VIRTIO_SND_S_OK
        );
        assert_eq!(used_idx(&mem, &txq), 2);
        assert_eq!(
            read_pod::<VirtioSndHdr>(&ctrl_call(
                &mem,
                &mut ctrlq,
                &mut txq,
                &mut ctrl_slot,
                &mut dev,
                t_stop,
                as_pod_bytes(&VirtioSndPcmHdr {
                    hdr: VirtioSndHdr {
                        code: VIRTIO_SND_R_PCM_RELEASE,
                    },
                    stream_id: 0,
                }),
                4,
            ))
            .unwrap()
            .code,
            VIRTIO_SND_S_OK
        );
        assert_eq!(used_idx(&mem, &txq), 3);
        assert_eq!(sink.chunks.len(), 2);

        // Capture rxq returns VIRTIO_SND_S_NOT_SUPP rather than stalling guest.
        let mut rx_slot = 0u16;
        let rx_resp_gpa = DATA_GPA + 0x9000;
        enqueue_pair(&mem, &rxq, &mut rx_slot, DATA_GPA, &0u32.to_le_bytes(), rx_resp_gpa, 8);
        dev.process_rxq(&mem, &mut rxq).unwrap();
        assert_eq!(used_idx(&mem, &rxq), 1);
        let rx_st: VirtioSndPcmStatus = read_pod(&read_gpa(&mem, rx_resp_gpa, 8)).unwrap();
        assert_eq!(rx_st.status, VIRTIO_SND_S_NOT_SUPP);
    }

    #[test]
    fn run_until_stopped_exits_when_stop_is_set() {
        let sock_path = std::env::temp_dir().join(format!("vvv-vhost-snd-stop-{}.sock", std::process::id()));
        let mut server = VhostSndServer::bind(sock_path).unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_thread = std::sync::Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut sink = RecordingAudioSink::default();
            server.run_until_stopped(&stop_thread, &mut sink).unwrap();
        });
        stop.store(true, Ordering::Release);
        handle.join().unwrap();
    }
}
