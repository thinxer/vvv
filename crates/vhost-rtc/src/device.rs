//! VirtIO RTC request handler and host/ARM64 generic-timer clock source.

use crate::protocol::*;
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::sync::atomic::{Ordering, compiler_fence};
use vhost_gpu::protocol::{Pod, VHOST_USER_F_PROTOCOL_FEATURES, VIRTIO_F_VERSION_1, as_pod_bytes};
use vhost_gpu::vhost::{BackendReq, VhostHandler};
use vhost_gpu::vring::{GuestMemory, Reader, SplitVring, Writer};

const CROSS_TSTAMP_SAMPLES: usize = 3;

/// Clock backend used by [`VirtioRtcDevice`] for wall-clock and cross-timestamp reads.
pub trait ClockSource {
    /// Returns current UTC-like host wall-clock time in nanoseconds since the Unix epoch.
    fn read_realtime_ns(&self) -> io::Result<u64>;

    /// Returns whether this clock source can report `VIRTIO_RTC_COUNTER_ARM_VCT` cross-timestamps.
    fn supports_arm_vct(&self) -> bool;

    /// Returns `(realtime_ns, cntvct_el0)` captured simultaneously with minimal skew.
    fn read_cross_arm_vct(&self) -> io::Result<(u64, u64)>;
}

/// Host wall-clock (`CLOCK_REALTIME`) and ARM64 virtual counter (`CNTVCT_EL0`) clock source.
#[derive(Copy, Clone, Debug, Default)]
pub struct HostClock;

impl HostClock {
    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn read_arm_cntvct() -> u64 {
        let cnt: u64;
        // SAFETY: CNTVCT_EL0 is readable from EL0; ISB orders counter sampling relative to surrounding calls.
        unsafe {
            std::arch::asm!(
                "isb",
                "mrs {cnt}, cntvct_el0",
                cnt = out(reg) cnt,
                options(nostack, preserves_flags),
            );
        }
        cnt
    }
}

impl ClockSource for HostClock {
    fn read_realtime_ns(&self) -> io::Result<u64> {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` points to valid initialized storage for `clock_gettime`.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if ts.tv_sec < 0 || ts.tv_nsec < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "negative CLOCK_REALTIME",
            ));
        }
        let secs_ns = u64::try_from(ts.tv_sec)
            .ok()
            .and_then(|s| s.checked_mul(1_000_000_000))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "CLOCK_REALTIME overflow"))?;
        let nsec = u64::try_from(ts.tv_nsec)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid tv_nsec"))?;
        secs_ns
            .checked_add(nsec)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "CLOCK_REALTIME ns overflow"))
    }

    fn supports_arm_vct(&self) -> bool {
        cfg!(target_arch = "aarch64")
    }

    #[cfg(target_arch = "aarch64")]
    fn read_cross_arm_vct(&self) -> io::Result<(u64, u64)> {
        let mut best: Option<(u64, u64, u64)> = None;
        for _ in 0..CROSS_TSTAMP_SAMPLES {
            compiler_fence(Ordering::SeqCst);
            let c1 = Self::read_arm_cntvct();
            let ns = self.read_realtime_ns()?;
            let c2 = Self::read_arm_cntvct();
            compiler_fence(Ordering::SeqCst);
            let span = c2.wrapping_sub(c1);
            let mid = c1.wrapping_add(span / 2);
            match best {
                Some((best_span, _, _)) if span >= best_span => {}
                _ => best = Some((span, ns, mid)),
            }
        }
        let (_, ns, mid) = best.ok_or_else(|| io::Error::other("no cross-timestamp sample"))?;
        Ok((ns, mid))
    }

    #[cfg(not(target_arch = "aarch64"))]
    fn read_cross_arm_vct(&self) -> io::Result<(u64, u64)> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Sans-IO VirtIO RTC device serving clock 0 (`VIRTIO_RTC_CLOCK_UTC_SMEARED`) over `requestq`.
pub struct VirtioRtcDevice<C = HostClock> {
    clock: C,
    cross_tstamp_enabled: bool,
}

impl Default for VirtioRtcDevice<HostClock> {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioRtcDevice<HostClock> {
    pub fn new() -> Self {
        Self::with_clock(HostClock, cfg!(target_arch = "aarch64"))
    }
}

impl<C: ClockSource> VirtioRtcDevice<C> {
    pub fn with_clock(clock: C, cross_tstamp_enabled: bool) -> Self {
        Self {
            clock,
            cross_tstamp_enabled,
        }
    }

    pub fn set_cross_tstamp_enabled(&mut self, enabled: bool) {
        self.cross_tstamp_enabled = enabled;
    }

    /// Processes all pending descriptor chains on `requestq` and signals the guest if any completed.
    pub fn process_requestq(
        &mut self,
        mem: &GuestMemory,
        reqq: &mut SplitVring,
    ) -> io::Result<()> {
        let mut completed = false;
        while let Some(chain) = reqq.pop_avail(mem)? {
            let head = chain.head;
            let (mut reader, mut writer) = chain.split();
            self.handle_request(&mut reader, &mut writer);
            let written = writer.written();
            reqq.push_used(head, written);
            completed = true;
        }
        if completed {
            reqq.signal_used();
        }
        Ok(())
    }

    fn handle_request(&self, reader: &mut Reader<'_>, writer: &mut Writer<'_>) {
        let Ok(hdr) = reader.read_pod::<VirtioRtcReqHead>() else {
            let _ = write_status(writer, VIRTIO_RTC_S_EINVAL);
            return;
        };
        let mut hdr_bytes = [0u8; size_of::<VirtioRtcReqHead>()];
        hdr_bytes.copy_from_slice(as_pod_bytes(&hdr));

        match u16::from_le(hdr.msg_type) {
            VIRTIO_RTC_REQ_CFG => {
                let resp = VirtioRtcRespCfg {
                    head: VirtioRtcRespHead::with_status(VIRTIO_RTC_S_OK),
                    num_clocks: 1u16.to_le(),
                    reserved: [0; 6],
                };
                let _ = writer.write_all(as_pod_bytes(&resp));
            }
            VIRTIO_RTC_REQ_CLOCK_CAP => {
                let Some(req) = read_rest::<VirtioRtcReqClockCap>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_RTC_S_EINVAL);
                    return;
                };
                if u16::from_le(req.clock_id) != 0 {
                    let _ = write_status(writer, VIRTIO_RTC_S_ENODEV);
                    return;
                }
                let resp = VirtioRtcRespClockCap {
                    head: VirtioRtcRespHead::with_status(VIRTIO_RTC_S_OK),
                    clock_type: VIRTIO_RTC_CLOCK_UTC_SMEARED,
                    leap_second_smearing: VIRTIO_RTC_SMEAR_UNSPECIFIED,
                    flags: 0,
                    reserved: [0; 5],
                };
                let _ = writer.write_all(as_pod_bytes(&resp));
            }
            VIRTIO_RTC_REQ_CROSS_CAP => {
                let Some(req) = read_rest::<VirtioRtcReqCrossCap>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_RTC_S_EINVAL);
                    return;
                };
                if u16::from_le(req.clock_id) != 0 {
                    let _ = write_status(writer, VIRTIO_RTC_S_ENODEV);
                    return;
                }
                let supported = req.hw_counter == VIRTIO_RTC_COUNTER_ARM_VCT
                    && self.cross_tstamp_enabled
                    && self.clock.supports_arm_vct();
                let resp = VirtioRtcRespCrossCap {
                    head: VirtioRtcRespHead::with_status(VIRTIO_RTC_S_OK),
                    flags: if supported {
                        VIRTIO_RTC_FLAG_CROSS_CAP
                    } else {
                        0
                    },
                    reserved: [0; 7],
                };
                let _ = writer.write_all(as_pod_bytes(&resp));
            }
            VIRTIO_RTC_REQ_READ => {
                let Some(req) = read_rest::<VirtioRtcReqRead>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_RTC_S_EINVAL);
                    return;
                };
                if u16::from_le(req.clock_id) != 0 {
                    let _ = write_status(writer, VIRTIO_RTC_S_ENODEV);
                    return;
                }
                match self.clock.read_realtime_ns() {
                    Ok(ns) => {
                        let resp = VirtioRtcRespRead {
                            head: VirtioRtcRespHead::with_status(VIRTIO_RTC_S_OK),
                            clock_reading: ns.to_le(),
                        };
                        let _ = writer.write_all(as_pod_bytes(&resp));
                    }
                    Err(_) => {
                        let _ = write_status(writer, VIRTIO_RTC_S_EIO);
                    }
                }
            }
            VIRTIO_RTC_REQ_READ_CROSS => {
                let Some(req) = read_rest::<VirtioRtcReqReadCross>(&hdr_bytes, reader) else {
                    let _ = write_status(writer, VIRTIO_RTC_S_EINVAL);
                    return;
                };
                if u16::from_le(req.clock_id) != 0 {
                    let _ = write_status(writer, VIRTIO_RTC_S_ENODEV);
                    return;
                }
                if req.hw_counter != VIRTIO_RTC_COUNTER_ARM_VCT
                    || !self.cross_tstamp_enabled
                    || !self.clock.supports_arm_vct()
                {
                    let _ = write_status(writer, VIRTIO_RTC_S_EOPNOTSUPP);
                    return;
                }
                match self.clock.read_cross_arm_vct() {
                    Ok((ns, cycles)) => {
                        let resp = VirtioRtcRespReadCross {
                            head: VirtioRtcRespHead::with_status(VIRTIO_RTC_S_OK),
                            clock_reading: ns.to_le(),
                            counter_cycles: cycles.to_le(),
                        };
                        let _ = writer.write_all(as_pod_bytes(&resp));
                    }
                    Err(_) => {
                        let _ = write_status(writer, VIRTIO_RTC_S_EIO);
                    }
                }
            }
            VIRTIO_RTC_REQ_READ_ALARM
            | VIRTIO_RTC_REQ_SET_ALARM
            | VIRTIO_RTC_REQ_SET_ALARM_ENABLED
            | _ => {
                let _ = write_status(writer, VIRTIO_RTC_S_EOPNOTSUPP);
            }
        }
    }
}

impl<C: ClockSource> VhostHandler for VirtioRtcDevice<C> {
    fn advertised_features(&self) -> u64 {
        (1u64 << VHOST_USER_F_PROTOCOL_FEATURES) | (1u64 << VIRTIO_F_VERSION_1)
    }

    fn protocol_features(&self) -> u64 {
        RTC_PROTOCOL_FEATURES
    }

    fn queue_num(&self) -> u64 {
        NUM_QUEUES as u64
    }

    fn read_config(&self, _offset: u32, dst: &mut [u8]) {
        dst.fill(0);
    }

    fn reset(&mut self, _backend_req: Option<&dyn BackendReq>) {}
}

fn write_status(writer: &mut Writer<'_>, status: u8) -> io::Result<()> {
    writer.write_all(as_pod_bytes(&VirtioRtcRespHead::with_status(status)))
}

fn read_rest<T: Pod>(hdr_bytes: &[u8; size_of::<VirtioRtcReqHead>()], reader: &mut Reader<'_>) -> Option<T> {
    let total = size_of::<T>();
    let hlen = size_of::<VirtioRtcReqHead>();
    let mut val = MaybeUninit::<T>::uninit();
    // SAFETY: `val` is properly aligned for `T`, and all bytes up to `total` are initialized before `assume_init`.
    let buf = unsafe { std::slice::from_raw_parts_mut(val.as_mut_ptr().cast::<u8>(), total) };
    buf[..hlen].copy_from_slice(hdr_bytes);
    if total > hlen {
        reader.read_exact(&mut buf[hlen..]).ok()?;
    }
    // SAFETY: `T: Pod` permits any bit pattern and all `total` bytes were populated above.
    Some(unsafe { val.assume_init() })
}
