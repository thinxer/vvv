//! Shared-memory Venus command ring worker thread and alive monitor thread.

use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::context::{ContextDispatcher, VenusContext};
use crate::cs::{CsDecoder, CsEncoder};
use crate::generated::vk_sys::*;
use crate::generated::wire_commands::vn_dispatch_command;
use crate::resources::MappedMemory;

pub const VKR_RING_BUFFER_MAX_SIZE: usize = 16 * 1024 * 1024;

#[inline]
pub fn seqno_ge(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) <= i32::MAX as u32
}

#[derive(Copy, Clone, Debug)]
struct Region {
    begin: usize,
    end: usize,
}

impl Region {
    fn from_offset_size(base: usize, size: usize) -> Option<Self> {
        let end = base.checked_add(size)?;
        Some(Self { begin: base, end })
    }

    #[inline]
    fn size(self) -> usize {
        self.end - self.begin
    }

    #[inline]
    fn is_within(self, outer: Self) -> bool {
        self.begin >= outer.begin && self.end <= outer.end
    }

    #[inline]
    fn is_aligned_4(self) -> bool {
        ((self.begin | self.end) & 3) == 0
    }

    #[inline]
    fn is_disjoint(self, other: Self) -> bool {
        self.begin >= other.end || self.end <= other.begin
    }
}

pub struct RingLayout {
    pub head_off: usize,
    pub tail_off: usize,
    pub status_off: usize,
    pub buf_off: usize,
    pub buf_size: usize,
    pub extra_off: usize,
    pub extra_size: usize,
}

impl RingLayout {
    pub fn validate(res_size: usize, info: &VkRingCreateInfoMESA) -> Option<Self> {
        let res_bounds = Region::from_offset_size(0, res_size)?;
        let res_region = Region::from_offset_size(info.offset, info.size)?;
        if !res_region.is_within(res_bounds) {
            return None;
        }
        let head = Region::from_offset_size(info.offset.checked_add(info.headOffset)?, 4)?;
        let tail = Region::from_offset_size(info.offset.checked_add(info.tailOffset)?, 4)?;
        let status = Region::from_offset_size(info.offset.checked_add(info.statusOffset)?, 4)?;
        let buffer = Region::from_offset_size(info.offset.checked_add(info.bufferOffset)?, info.bufferSize)?;
        let extra = Region::from_offset_size(info.offset.checked_add(info.extraOffset)?, info.extraSize)?;

        let regions = [head, tail, status, buffer, extra];
        for r in regions {
            if !r.is_within(res_region) || !r.is_aligned_4() {
                return None;
            }
        }
        for i in 0..regions.len() {
            for j in (i + 1)..regions.len() {
                if !regions[i].is_disjoint(regions[j]) {
                    return None;
                }
            }
        }
        if buffer.size() == 0
            || buffer.size() > VKR_RING_BUFFER_MAX_SIZE
            || !buffer.size().is_power_of_two()
        {
            return None;
        }
        Some(Self {
            head_off: head.begin,
            tail_off: tail.begin,
            status_off: status.begin,
            buf_off: buffer.begin,
            buf_size: buffer.size(),
            extra_off: extra.begin,
            extra_size: extra.size(),
        })
    }
}

pub struct VenusRing {
    pub id: u64,
    pub resource_id: u32,
    pub mem: Arc<MappedMemory>,
    head_ptr: *mut AtomicU32,
    tail_ptr: *const AtomicU32,
    status_ptr: *mut AtomicU32,
    buf_ptr: *const u8,
    buf_size: usize,
    extra_off: usize,
    extra_size: usize,
    pub encoder: CsEncoder,
    pub decoder_res_id: AtomicU32,
    pub monitor: AtomicBool,
    pub started: AtomicBool,
    pub pending_notify: AtomicBool,
    pub idle_timeout_ns: u64,
    pub prio: Option<i32>,
    virtqueue_seqno: AtomicU64,
    wake_mutex: Mutex<()>,
    wake_cond: Condvar,
    thread: Mutex<Option<JoinHandle<()>>>,
}

unsafe impl Send for VenusRing {}
unsafe impl Sync for VenusRing {}

impl VenusRing {
    pub fn create(
        id: u64,
        resource_id: u32,
        mem: Arc<MappedMemory>,
        layout: &RingLayout,
        fatal: Arc<AtomicBool>,
        idle_timeout_ns: u64,
        monitor: bool,
        prio: Option<i32>,
    ) -> Option<Arc<Self>> {
        let base = mem.as_mut_ptr();
        let head_ptr = unsafe { base.add(layout.head_off).cast::<AtomicU32>() };
        let tail_ptr = unsafe { base.add(layout.tail_off).cast::<AtomicU32>().cast_const() };
        let status_ptr = unsafe { base.add(layout.status_off).cast::<AtomicU32>() };
        let buf_ptr = unsafe { base.add(layout.buf_off).cast_const() };

        // We manage head and status; verify initial zeroes.
        if unsafe { (*head_ptr).load(Ordering::Acquire) } != 0
            || unsafe { (*status_ptr).load(Ordering::Acquire) } != 0
        {
            return None;
        }

        Some(Arc::new(Self {
            id,
            resource_id,
            mem,
            head_ptr,
            tail_ptr,
            status_ptr,
            buf_ptr,
            buf_size: layout.buf_size,
            extra_off: layout.extra_off,
            extra_size: layout.extra_size,
            encoder: CsEncoder::new(fatal),
            decoder_res_id: AtomicU32::new(0),
            monitor: AtomicBool::new(monitor),
            started: AtomicBool::new(false),
            pending_notify: AtomicBool::new(false),
            idle_timeout_ns,
            prio,
            virtqueue_seqno: AtomicU64::new(0),
            wake_mutex: Mutex::new(()),
            wake_cond: Condvar::new(),
            thread: Mutex::new(None),
        }))
    }

    pub fn start(self: &Arc<Self>, ctx_id: u32, ctx: Weak<VenusContext>, fatal: Arc<AtomicBool>) -> bool {
        self.started.store(true, Ordering::Release);
        let ring = self.clone();
        let name = format!("vkr-ring-{ctx_id}");
        match thread::Builder::new().name(name).spawn(move || {
            ring_thread(ring, ctx, fatal);
        }) {
            Ok(jh) => {
                *self.thread.lock().unwrap() = Some(jh);
                true
            }
            Err(_) => {
                self.started.store(false, Ordering::Release);
                false
            }
        }
    }

    pub fn stop(&self) -> bool {
        let current = thread::current().id();
        let jh = {
            let mut g = self.thread.lock().unwrap();
            if let Some(ref handle) = *g {
                if handle.thread().id() == current {
                    return false;
                }
            }
            g.take()
        };
        {
            let _wg = self.wake_mutex.lock().unwrap();
            self.started.store(false, Ordering::Release);
            self.wake_cond.notify_all();
        }
        if let Some(handle) = jh {
            let _ = handle.join();
        }
        true
    }

    #[inline]
    pub fn load_head(&self) -> u32 {
        unsafe { (*self.head_ptr).load(Ordering::Acquire) }
    }

    #[inline]
    pub fn store_head(&self, val: u32) {
        unsafe { (*self.head_ptr).store(val, Ordering::Release) };
    }

    #[inline]
    pub fn load_tail(&self) -> u32 {
        unsafe { (*self.tail_ptr).load(Ordering::Acquire) }
    }

    #[inline]
    pub fn set_status_bits(&self, bits: u32) {
        unsafe { (*self.status_ptr).fetch_or(bits, Ordering::SeqCst) };
    }

    #[inline]
    pub fn unset_status_bits(&self, bits: u32) {
        unsafe { (*self.status_ptr).fetch_and(!bits, Ordering::SeqCst) };
    }

    pub fn notify(&self) {
        let _wg = self.wake_mutex.lock().unwrap();
        self.pending_notify.store(true, Ordering::Release);
        self.wake_cond.notify_all();
    }

    pub fn write_extra(&self, offset: usize, value: u32) -> bool {
        let Some(end) = offset.checked_add(4) else {
            return false;
        };
        if (offset & 3) != 0 || end > self.extra_size {
            return false;
        }
        let ptr = unsafe {
            self.mem
                .as_mut_ptr()
                .add(self.extra_off + offset)
                .cast::<AtomicU32>()
        };
        unsafe { (*ptr).store(value, Ordering::Release) };
        true
    }

    pub fn submit_virtqueue_seqno(&self, seqno: u64) {
        let _wg = self.wake_mutex.lock().unwrap();
        self.virtqueue_seqno.store(seqno, Ordering::Release);
        self.wake_cond.notify_all();
    }

    pub fn wait_virtqueue_seqno(&self, seqno: u64) -> bool {
        let mut wg = self.wake_mutex.lock().unwrap();
        while self.started.load(Ordering::Acquire)
            && self.virtqueue_seqno.load(Ordering::Acquire) < seqno
        {
            wg = self.wake_cond.wait(wg).unwrap();
        }
        true
    }
}

fn relax(iter: &mut u32) {
    const BUSY_WAIT_ORDER: u32 = 4;
    const BASE_SLEEP_US: u64 = 10;
    *iter += 1;
    if *iter < (1u32 << BUSY_WAIT_ORDER) {
        thread::yield_now();
        return;
    }
    let msb = 31 - iter.leading_zeros();
    let shift = msb.saturating_sub(BUSY_WAIT_ORDER + 1);
    let us = BASE_SLEEP_US << shift;
    thread::sleep(Duration::from_micros(us));
}

fn read_ring_bytes(buf_ptr: *const u8, buf_size: usize, cur: &mut u32, dst: &mut [u8]) {
    let mask = buf_size - 1;
    let off = (*cur as usize) & mask;
    let n = dst.len();
    if off + n <= buf_size {
        unsafe { ptr::copy_nonoverlapping(buf_ptr.add(off), dst.as_mut_ptr(), n) };
    } else {
        let first = buf_size - off;
        unsafe {
            ptr::copy_nonoverlapping(buf_ptr.add(off), dst.as_mut_ptr(), first);
            ptr::copy_nonoverlapping(buf_ptr, dst.as_mut_ptr().add(first), n - first);
        }
    }
    *cur = cur.wrapping_add(n as u32);
}

fn ring_thread(ring: Arc<VenusRing>, weak_ctx: Weak<VenusContext>, fatal: Arc<AtomicBool>) {
    if let Some(prio) = ring.prio {
        unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, prio) };
    }

    let mut dec = CsDecoder::new(fatal.clone());
    let mut cmd_buf = vec![0u8; ring.buf_size];
    let mut cur: u32 = 0;
    let mut last_submit = Instant::now();
    let mut relax_iter = 0u32;
    let idle_dur = Duration::from_nanos(ring.idle_timeout_ns);
    let mut failed = false;

    while ring.started.load(Ordering::Acquire) {
        let Some(ctx) = weak_ctx.upgrade() else {
            break;
        };

        let wait = if last_submit.elapsed() >= idle_dur {
            ring.pending_notify.store(false, Ordering::Release);
            ring.set_status_bits(VK_RING_STATUS_IDLE_BIT_MESA as u32);
            let same = cur == ring.load_tail();
            if !same {
                ring.unset_status_bits(VK_RING_STATUS_IDLE_BIT_MESA as u32);
            }
            same
        } else {
            false
        };

        if wait {
            let mut wg = ring.wake_mutex.lock().unwrap();
            while ring.started.load(Ordering::Acquire)
                && !ring.pending_notify.load(Ordering::Acquire)
            {
                wg = ring.wake_cond.wait(wg).unwrap();
            }
            ring.unset_status_bits(VK_RING_STATUS_IDLE_BIT_MESA as u32);
            drop(wg);
            if !ring.started.load(Ordering::Acquire) {
                break;
            }
            last_submit = Instant::now();
            relax_iter = 0;
        }

        let tail = ring.load_tail();
        let cmd_size = tail.wrapping_sub(cur) as usize;
        if cmd_size != 0 {
            if cmd_size > ring.buf_size {
                eprintln!(
                    "venus-renderer: ring {} cmd_size({}) > buf_size({})",
                    ring.id, cmd_size, ring.buf_size
                );
                failed = true;
                break;
            }
            let ring_head = cur;
            read_ring_bytes(ring.buf_ptr, ring.buf_size, &mut cur, &mut cmd_buf[..cmd_size]);

            if dec.get_fatal() {
                failed = true;
                break;
            }
            let buf_start = cmd_buf.as_ptr();
            unsafe { dec.set_stream(buf_start, cmd_size) };
            let mut disp = ContextDispatcher {
                ctx: ctx.clone(),
                ring: Some(ring.clone()),
            };
            while dec.has_command() {
                unsafe { vn_dispatch_command(&mut disp, &mut dec, &ring.encoder) };
                if dec.get_fatal() {
                    dec.reset();
                    failed = true;
                    break;
                }
                let consumed = unsafe { dec.cur_ptr().offset_from(buf_start) as u32 };
                let cur_ring_head = ring_head.wrapping_add(consumed);
                ring.store_head(cur_ring_head);
                ctx.on_ring_seqno_update(ring.id, cur_ring_head);
            }
            dec.reset();
            if failed {
                break;
            }
            last_submit = Instant::now();
            relax_iter = 0;
        } else {
            if let Some(wait_seqno) = ctx.get_wait_ring_seqno(ring.id) {
                let tail_now = ring.load_tail();
                if !seqno_ge(tail_now, wait_seqno) {
                    eprintln!(
                        "venus-renderer: ring {} seqno({}) unable to reach wait seqno({})",
                        ring.id, tail_now, wait_seqno
                    );
                    failed = true;
                    break;
                }
            }
            relax(&mut relax_iter);
        }
    }

    if failed {
        ring.set_status_bits(VK_RING_STATUS_FATAL_BIT_MESA as u32);
        if let Some(ctx) = weak_ctx.upgrade() {
            ctx.on_ring_fatal();
        }
    }
}

struct MonitorState {
    started: bool,
    period_us: u32,
}

pub struct RingMonitor {
    state: Arc<(Mutex<MonitorState>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl RingMonitor {
    pub fn start(ctx_id: u32, period_us: u32, weak_ctx: Weak<VenusContext>) -> Option<Self> {
        let state = Arc::new((
            Mutex::new(MonitorState {
                started: true,
                period_us,
            }),
            Condvar::new(),
        ));
        let st_clone = state.clone();
        let name = format!("vkr-ringmon-{ctx_id}");
        let jh = thread::Builder::new()
            .name(name)
            .spawn(move || {
                monitor_thread(st_clone, weak_ctx);
            })
            .ok()?;
        Some(Self {
            state,
            thread: Mutex::new(Some(jh)),
        })
    }

    pub fn update_period(&self, period_us: u32) {
        let (mtx, cv) = &*self.state;
        let mut g = mtx.lock().unwrap();
        if period_us < g.period_us {
            g.period_us = period_us;
            cv.notify_all();
        }
    }

    pub fn stop(&self) {
        {
            let (mtx, cv) = &*self.state;
            let mut g = mtx.lock().unwrap();
            g.started = false;
            cv.notify_all();
        }
        if let Some(jh) = self.thread.lock().unwrap().take() {
            let _ = jh.join();
        }
    }
}

impl Drop for RingMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn monitor_thread(state: Arc<(Mutex<MonitorState>, Condvar)>, weak_ctx: Weak<VenusContext>) {
    let (mtx, cv) = &*state;
    loop {
        let period_us = {
            let g = mtx.lock().unwrap();
            if !g.started {
                return;
            }
            g.period_us
        };

        if let Some(ctx) = weak_ctx.upgrade() {
            ctx.mark_monitored_rings_alive();
        } else {
            return;
        }

        let dur = Duration::from_micros(period_us as u64);
        let mut g = mtx.lock().unwrap();
        let deadline = Instant::now() + dur;
        while g.started {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (ng, res) = cv.wait_timeout(g, rem).unwrap();
            g = ng;
            if res.timed_out() {
                break;
            }
            // If period decreased, recompute sooner next iteration.
            if (g.period_us as u64) < period_us as u64 {
                break;
            }
        }
        if !g.started {
            return;
        }
    }
}
