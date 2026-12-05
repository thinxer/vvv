//! Pure-Rust `vhost-user-rtc` backend exposing host UTC time and ARM64 cross-timestamps.

pub mod device;
pub mod protocol;

pub use device::{ClockSource, HostClock, VirtioRtcDevice};
use protocol::{NUM_QUEUES, REQUEST_QUEUE};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::fs;
use std::io;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use vhost_gpu::vhost::VhostState;

/// `vhost-user-rtc` Unix socket server handling `crosvm --vhost-user type=rtc,...`.
pub struct VhostRtcServer<C = HostClock> {
    sock_path: PathBuf,
    listener: UnixListener,
    conn: Option<VhostState>,
    device: VirtioRtcDevice<C>,
}

impl VhostRtcServer<HostClock> {
    /// Binds a non-blocking `vhost-user-rtc` Unix listener at `sock_path`.
    pub fn bind(sock_path: PathBuf) -> io::Result<Self> {
        Self::bind_with_clock(sock_path, HostClock, cfg!(target_arch = "aarch64"))
    }
}

impl<C: ClockSource> VhostRtcServer<C> {
    /// Binds a non-blocking `vhost-user-rtc` Unix listener with a custom clock source.
    pub fn bind_with_clock(
        sock_path: PathBuf,
        clock: C,
        cross_tstamp_enabled: bool,
    ) -> io::Result<Self> {
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            sock_path,
            listener,
            conn: None,
            device: VirtioRtcDevice::with_clock(clock, cross_tstamp_enabled),
        })
    }

    pub fn push_poll_fds<'a>(&'a self, out: &mut Vec<PollFd<'a>>) {
        out.push(PollFd::new(&self.listener, PollFlags::IN));
        if let Some(conn) = &self.conn {
            out.push(PollFd::new(&conn.stream, PollFlags::IN));
            for q in &conn.queues {
                if let Some(kfd) = &q.kick_fd {
                    out.push(PollFd::new(kfd, PollFlags::IN));
                }
            }
        }
    }

    pub fn poll_once(&mut self) -> io::Result<()> {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    self.conn = Some(VhostState::new_with_queues(stream, NUM_QUEUES)?);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }

        if let Some(conn) = &mut self.conn {
            let alive = match conn.handle_readable(&mut self.device) {
                Ok(alive) => alive,
                Err(err) => {
                    eprintln!("vhost-rtc: vhost-user connection error: {err}");
                    false
                }
            };
            if !alive {
                self.conn = None;
                return Ok(());
            }

            let reqq = &mut conn.queues[REQUEST_QUEUE];
            reqq.drain_kick();
            self.device.process_requestq(&conn.mem, reqq)?;
        }

        Ok(())
    }

    /// Runs the `vhost-user-rtc` event loop on the current thread until `stop` is set.
    pub fn run_until_stopped(&mut self, stop: &AtomicBool) -> io::Result<()> {
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        while !stop.load(Ordering::Acquire) {
            {
                let mut fds = Vec::with_capacity(4);
                self.push_poll_fds(&mut fds);
                if let Err(err) = poll(&mut fds, Some(&timeout)) {
                    if err == rustix::io::Errno::INTR {
                        continue;
                    }
                    return Err(io::Error::from_raw_os_error(err.raw_os_error()));
                }
            }
            self.poll_once()?;
        }
        Ok(())
    }
}

impl<C> Drop for VhostRtcServer<C> {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.sock_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::*;
    use std::fs::File;
    use std::io::Write;
    use std::mem::size_of;
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};
    use vhost_gpu::protocol::{Pod, as_pod_bytes, read_pod};
    use vhost_gpu::vhost::VhostHandler;
    use vhost_gpu::vring::{GuestMemory, SplitVring};

    const RING_BASE_HVA: u64 = 0x7f00_0000_0000;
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

    struct MockClock {
        realtime_ns: u64,
        cycles: u64,
        arm_vct: bool,
    }

    impl ClockSource for MockClock {
        fn read_realtime_ns(&self) -> io::Result<u64> {
            Ok(self.realtime_ns)
        }

        fn supports_arm_vct(&self) -> bool {
            self.arm_vct
        }

        fn read_cross_arm_vct(&self) -> io::Result<(u64, u64)> {
            if !self.arm_vct {
                return Err(io::Error::from(io::ErrorKind::Unsupported));
            }
            Ok((self.realtime_ns, self.cycles))
        }
    }

    fn setup_mem_and_queue() -> (GuestMemory, SplitVring, OwnedFd) {
        let size = 128 * 1024;
        // SAFETY: `memfd_create` takes a valid static C string.
        let raw = unsafe { libc::memfd_create(c"vhost-rtc-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw >= 0);
        // SAFETY: `raw` is a newly created valid file descriptor.
        let mut f = unsafe { File::from_raw_fd(raw) };
        f.write_all(&vec![0u8; size]).unwrap();
        let fd: OwnedFd = f.into();
        let mem = GuestMemory::from_mmap_regions(&[(
            0x1000_0000,
            size as u64,
            RING_BASE_HVA,
            0,
            fd.as_fd(),
        )])
        .unwrap();

        let mut q = SplitVring::default();
        q.size = 16;
        q.enabled = true;
        q.set_addrs(
            &mem,
            RING_BASE_HVA,
            RING_BASE_HVA + 0x2000,
            RING_BASE_HVA + 0x1000,
        )
        .unwrap();
        (mem, q, fd)
    }

    fn write_gpa(mem: &GuestMemory, gpa: u64, bytes: &[u8]) {
        let ptr = mem.gpa_to_ptr_mut(gpa, bytes.len()).unwrap();
        // SAFETY: `gpa_to_ptr_mut` verified the region covers `bytes.len()` writable bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        }
    }

    fn push_req_chain(mem: &GuestMemory, q: &SplitVring, req: &[u8], resp_cap: usize) -> u64 {
        let req_gpa = DATA_GPA;
        let resp_gpa = DATA_GPA + 0x1000;
        let d0 = TestDesc {
            addr: req_gpa,
            len: req.len() as u32,
            flags: DESC_FLAGS_NEXT,
            next: 1,
        };
        let d1 = TestDesc {
            addr: resp_gpa,
            len: resp_cap as u32,
            flags: DESC_FLAGS_WRITE,
            next: 0,
        };
        write_gpa(mem, req_gpa, req);
        write_gpa(mem, resp_gpa, &vec![0xaau8; resp_cap]);
        // SAFETY: TestDesc is plain C-repr POD.
        let d0_bytes = unsafe {
            std::slice::from_raw_parts((&d0 as *const TestDesc).cast::<u8>(), size_of::<TestDesc>())
        };
        // SAFETY: TestDesc is plain C-repr POD.
        let d1_bytes = unsafe {
            std::slice::from_raw_parts((&d1 as *const TestDesc).cast::<u8>(), size_of::<TestDesc>())
        };
        write_gpa(mem, 0x1000_0000, d0_bytes);
        write_gpa(mem, 0x1000_0010, d1_bytes);

        let mut avail_idx_bytes = [0u8; 2];
        mem.read_gpa(0x1000_1002, &mut avail_idx_bytes).unwrap();
        let idx = u16::from_le_bytes(avail_idx_bytes);
        let slot_gpa = 0x1000_1004 + u64::from(idx % q.size) * 2;
        write_gpa(mem, slot_gpa, &0u16.to_le_bytes());
        write_gpa(mem, 0x1000_1002, &idx.wrapping_add(1).to_le_bytes());
        resp_gpa
    }

    fn read_used_len(mem: &GuestMemory, used_slot: u16) -> u32 {
        let elem_gpa = 0x1000_2004 + u64::from(used_slot) * 8;
        let mut buf = [0u8; 8];
        mem.read_gpa(elem_gpa, &mut buf).unwrap();
        u32::from_le_bytes(buf[4..8].try_into().unwrap())
    }

    fn xfer<C: ClockSource, Req: Pod, Resp: Pod>(
        dev: &mut VirtioRtcDevice<C>,
        mem: &GuestMemory,
        q: &mut SplitVring,
        used_slot: u16,
        req: &Req,
    ) -> (Resp, u32) {
        let resp_gpa = push_req_chain(mem, q, as_pod_bytes(req), size_of::<Resp>());
        dev.process_requestq(mem, q).unwrap();
        let len = read_used_len(mem, used_slot);
        let mut resp_bytes = vec![0u8; size_of::<Resp>()];
        mem.read_gpa(resp_gpa, &mut resp_bytes).unwrap();
        let resp = read_pod::<Resp>(&resp_bytes).unwrap();
        (resp, len)
    }

    #[test]
    fn handles_cfg_and_clock_cap() {
        let (mem, mut q, _fd) = setup_mem_and_queue();
        let mut dev = VirtioRtcDevice::with_clock(
            MockClock {
                realtime_ns: 1_764_900_000_123_456_789,
                cycles: 42_000_000,
                arm_vct: true,
            },
            true,
        );
        assert_eq!(dev.queue_num(), 1);

        let cfg_req = VirtioRtcReqHead {
            msg_type: VIRTIO_RTC_REQ_CFG.to_le(),
            reserved: [0; 6],
        };
        let (cfg_resp, len): (VirtioRtcRespCfg, u32) = xfer(&mut dev, &mem, &mut q, 0, &cfg_req);
        assert_eq!(len as usize, size_of::<VirtioRtcRespCfg>());
        assert_eq!(cfg_resp.head.status, VIRTIO_RTC_S_OK);
        assert_eq!(u16::from_le(cfg_resp.num_clocks), 1);

        let cap_req = VirtioRtcReqClockCap {
            head: VirtioRtcReqHead {
                msg_type: VIRTIO_RTC_REQ_CLOCK_CAP.to_le(),
                reserved: [0; 6],
            },
            clock_id: 0u16.to_le(),
            reserved: [0; 6],
        };
        let (cap_resp, len): (VirtioRtcRespClockCap, u32) =
            xfer(&mut dev, &mem, &mut q, 1, &cap_req);
        assert_eq!(len as usize, size_of::<VirtioRtcRespClockCap>());
        assert_eq!(cap_resp.head.status, VIRTIO_RTC_S_OK);
        assert_eq!(cap_resp.clock_type, VIRTIO_RTC_CLOCK_UTC_SMEARED);
        assert_eq!(cap_resp.leap_second_smearing, VIRTIO_RTC_SMEAR_UNSPECIFIED);
        assert_eq!(cap_resp.flags, 0);

        let bad_cap_req = VirtioRtcReqClockCap {
            clock_id: 1u16.to_le(),
            ..cap_req
        };
        let (bad_cap_resp, len): (VirtioRtcRespHead, u32) =
            xfer(&mut dev, &mem, &mut q, 2, &bad_cap_req);
        assert_eq!(len as usize, size_of::<VirtioRtcRespHead>());
        assert_eq!(bad_cap_resp.status, VIRTIO_RTC_S_ENODEV);
    }

    #[test]
    fn handles_cross_cap_read_and_errors() {
        let (mem, mut q, _fd) = setup_mem_and_queue();
        let mut dev = VirtioRtcDevice::with_clock(
            MockClock {
                realtime_ns: 1_764_900_000_987_654_321,
                cycles: 99_887_766,
                arm_vct: true,
            },
            true,
        );

        let cross_cap_arm = VirtioRtcReqCrossCap {
            head: VirtioRtcReqHead {
                msg_type: VIRTIO_RTC_REQ_CROSS_CAP.to_le(),
                reserved: [0; 6],
            },
            clock_id: 0,
            hw_counter: VIRTIO_RTC_COUNTER_ARM_VCT,
            reserved: [0; 5],
        };
        let (resp, len): (VirtioRtcRespCrossCap, u32) =
            xfer(&mut dev, &mem, &mut q, 0, &cross_cap_arm);
        assert_eq!(len as usize, size_of::<VirtioRtcRespCrossCap>());
        assert_eq!(resp.head.status, VIRTIO_RTC_S_OK);
        assert_eq!(resp.flags, VIRTIO_RTC_FLAG_CROSS_CAP);

        let cross_cap_x86 = VirtioRtcReqCrossCap {
            hw_counter: VIRTIO_RTC_COUNTER_X86_TSC,
            ..cross_cap_arm
        };
        let (resp_x86, _): (VirtioRtcRespCrossCap, u32) =
            xfer(&mut dev, &mem, &mut q, 1, &cross_cap_x86);
        assert_eq!(resp_x86.head.status, VIRTIO_RTC_S_OK);
        assert_eq!(resp_x86.flags, 0);

        dev.set_cross_tstamp_enabled(false);
        let (resp_off, _): (VirtioRtcRespCrossCap, u32) =
            xfer(&mut dev, &mem, &mut q, 2, &cross_cap_arm);
        assert_eq!(resp_off.head.status, VIRTIO_RTC_S_OK);
        assert_eq!(resp_off.flags, 0);

        let read_cross_req = VirtioRtcReqReadCross {
            head: VirtioRtcReqHead {
                msg_type: VIRTIO_RTC_REQ_READ_CROSS.to_le(),
                reserved: [0; 6],
            },
            clock_id: 0,
            hw_counter: VIRTIO_RTC_COUNTER_ARM_VCT,
            reserved: [0; 5],
        };
        let (rc_off, _): (VirtioRtcRespHead, u32) =
            xfer(&mut dev, &mem, &mut q, 3, &read_cross_req);
        assert_eq!(rc_off.status, VIRTIO_RTC_S_EOPNOTSUPP);

        dev.set_cross_tstamp_enabled(true);
        let (rc_on, len): (VirtioRtcRespReadCross, u32) =
            xfer(&mut dev, &mem, &mut q, 4, &read_cross_req);
        assert_eq!(len as usize, size_of::<VirtioRtcRespReadCross>());
        assert_eq!(rc_on.head.status, VIRTIO_RTC_S_OK);
        assert_eq!(u64::from_le(rc_on.clock_reading), 1_764_900_000_987_654_321);
        assert_eq!(u64::from_le(rc_on.counter_cycles), 99_887_766);

        let read_req = VirtioRtcReqRead {
            head: VirtioRtcReqHead {
                msg_type: VIRTIO_RTC_REQ_READ.to_le(),
                reserved: [0; 6],
            },
            clock_id: 0,
            reserved: [0; 6],
        };
        let (rd, len): (VirtioRtcRespRead, u32) = xfer(&mut dev, &mem, &mut q, 5, &read_req);
        assert_eq!(len as usize, size_of::<VirtioRtcRespRead>());
        assert_eq!(rd.head.status, VIRTIO_RTC_S_OK);
        assert_eq!(u64::from_le(rd.clock_reading), 1_764_900_000_987_654_321);

        let alarm_req = VirtioRtcReqHead {
            msg_type: VIRTIO_RTC_REQ_READ_ALARM.to_le(),
            reserved: [0; 6],
        };
        let (alarm_resp, len): (VirtioRtcRespHead, u32) =
            xfer(&mut dev, &mem, &mut q, 6, &alarm_req);
        assert_eq!(len as usize, size_of::<VirtioRtcRespHead>());
        assert_eq!(alarm_resp.status, VIRTIO_RTC_S_EOPNOTSUPP);
    }

    #[test]
    fn host_clock_reads_realtime_and_cross() {
        let clk = HostClock;
        let ns1 = clk.read_realtime_ns().unwrap();
        assert!(ns1 > 1_700_000_000_000_000_000);
        if clk.supports_arm_vct() {
            let (ns2, cnt) = clk.read_cross_arm_vct().unwrap();
            assert!(ns2 >= ns1);
            assert!(cnt > 0);
        }
    }
}
