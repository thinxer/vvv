//! One isolated PVG device per VMM connection. The control socket carries
//! the boot handshake and optional video channel handoffs. MMIO uses
//! the shared ring.
mod arguments;
mod batch;
mod bundles;
mod display;
mod fifo;
mod imports;
mod output;
mod ram;
mod submit;
mod surface;
mod task;
mod video;
use crate::gpu::Gpu;
use anyhow::{Context, Result, bail, ensure};
pub(crate) use arguments::check_tables;
use fifo::{Command, Fifo};
use ram::{PAGE, Ram, page, wide, word};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    os::fd::{AsFd, FromRawFd, OwnedFd},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use task::Task;
use vvv_pvg_proto::{self as wire, MmioShm, PVG_MMIO_BASE};

pub fn serve(path: &Path) -> Result<()> {
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    let (stream, _) = listener.accept()?;
    run_worker(stream, None)
}

// A worker runs once per process. Block termination before creating any
// Vulkan or output threads so their inherited masks route the supervisor's
// request to the same poll that watches for a disconnected VMM.
fn termination_fd() -> std::io::Result<OwnedFd> {
    // SAFETY: sigemptyset initializes the local set. Both functions borrow
    // it only for the call. signalfd(-1, ...) returns a fresh fd on success.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        let error = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error));
        }
        let fd = libc::signalfd(-1, &set, libc::SFD_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

pub(crate) fn run_worker(stream: UnixStream, scanout: Option<PathBuf>) -> Result<()> {
    let (init, fds) = wire::recv_init(&stream)?;
    if init.gb10_split {
        // Bind before loading Vulkan so the ICD and runtime inherit the mask.
        wire::gb10::Pool::Renderer.bind_current();
    }
    let bridge = init.bridged.then(|| {
        let path = scanout.unwrap_or_else(|| init.work_dir.join("scanout.sock"));
        (path, init.refresh_hz)
    });
    let mmio = Arc::new(MmioShm::map(fds.mmio_shm_fd.as_fd())?);
    let ram = Ram::new(
        fds.ram_fd.into(),
        init.ram_gpa,
        init.ram_size,
        init.ram_shm_offset,
    )?;
    eprintln!(
        "C1 live worker, RAM {:#x}+{:#x} file offset {:#x}",
        init.ram_gpa, init.ram_size, init.ram_shm_offset
    );
    let stop = termination_fd()?;
    let mut gpu = Gpu::new_live()?;
    if gpu.enable_ordered_color() {
        eprintln!("C1 enabled ordered color on GB10");
    }
    let reporter = bridge
        .as_ref()
        .and_then(|(path, _)| crate::report::serve(path.parent()?));
    // This entry point runs in its own process. An output thread can still
    // hold a frame and its device handle after the VMM disconnects. Follow
    // metal2vulkan's "Quiesce and exit" contract while those handles and
    // mappings are live. The reaper gets a final chance to save pipelines.
    let finish = |gpu: &Gpu, result: Result<()>| -> ! {
        drop(reporter);
        if let Err(error) = &result {
            eprintln!("PVG worker failed: {error:#}");
        }
        if !gpu.quiesce(Duration::from_secs(2)) {
            eprintln!("PVG runtime shutdown exceeded its deadline");
        }
        // SAFETY: only the dedicated worker reaches this point. Driver
        // exit handlers must not run with a live device, even on timeout.
        unsafe { libc::_exit(i32::from(result.is_err())) }
    };
    let mut device = Device {
        ram,
        pending: VecDeque::new(),
        burst: 0,
        activity: gpu.is_gb10().then(Activity::default),
        outstanding: 0,
        group: std::env::var("VVV_C1_GROUP").as_deref() != Ok("0"),
        mmio: mmio.clone(),
        irq: fds.irq_gpu_fd,
        stamp_irq: None,
        stamp_retries: 0,
        surfaces: surface::Mapper::new(fds.irq_iosurface_fd),
        regs: [0; 0x100],
        fifos: BTreeMap::new(),
        tasks: BTreeMap::new(),
        display: 0,
        screen: match display::Screen::new(&init.work_dir, bridge, mmio.clone(), &gpu) {
            Ok(screen) => screen,
            Err(error) => finish(&gpu, Err(error)),
        },
        gpu,
        hz: init.refresh_hz,
        touchscreen: init.touchscreen,
        strict: std::env::var_os("VVV_C1_STRICT").is_some(),
    };
    device.regs[0xf] = u32::MAX;
    if init.video {
        match video::start(&stream) {
            Ok(registry) => device.surfaces.video = Some(registry),
            Err(error) => eprintln!("videotoolbox unavailable: {error:#}"),
        }
    }
    let video_ready = device.surfaces.video.is_some();
    let state = RefCell::new(device);
    if let Err(error) = wire::send_ready_ack(&stream, video_ready) {
        finish(&state.borrow().gpu, Err(error.into()));
    }
    let shutdown = mmio.clone();
    std::thread::spawn(move || {
        use rustix::event::{PollFd, PollFlags, poll};
        let mut fds = [
            PollFd::new(&stream, PollFlags::empty()),
            PollFd::new(&stop, PollFlags::IN),
        ];
        while poll(&mut fds, None) == Err(rustix::io::Errno::INTR) {}
        shutdown.close();
    });
    let failure = RefCell::new(None);
    mmio.serve_with_poll(
        |addr, size| state.borrow_mut().read(addr, size),
        |addr, size, value| {
            if failure.borrow().is_none()
                && let Err(e) = state.borrow_mut().write(addr, size, value)
            {
                eprintln!("PVG write {addr:#x}={value:#x} failed: {e:#}");
                failure.replace(Some(e));
                mmio.close();
            }
        },
        || {
            if failure.borrow().is_none()
                && let Err(e) = state.borrow_mut().host_event()
            {
                failure.replace(Some(e));
                mmio.close();
            }
        },
        || {
            if failure.borrow().is_some() {
                return None;
            }
            match state.borrow_mut().retry_stamp_irq() {
                Ok(timeout) => timeout,
                Err(e) => {
                    failure.replace(Some(e));
                    mmio.close();
                    None
                }
            }
        },
        || {
            let device = state.borrow();
            device.activity.as_ref().map_or(Duration::ZERO, |active| {
                active.poll_for(Instant::now(), device.outstanding != 0)
            })
        },
    );
    let mut device = state.into_inner();
    if let Some(error) = failure.into_inner() {
        device.gpu.log_device_loss();
        // Nothing after a fatal error may advance the guest stamp, even
        // when the later command buffers have already finished successfully.
        for job in device.pending.drain(..) {
            let _ = device.gpu.retire(job.job);
        }
        finish(&device.gpu, Err(error));
    }
    let result = device.flush().inspect_err(|_| device.gpu.log_device_loss());
    finish(&device.gpu, result)
}

// Keep the live window below the runtime queue's 64-buffer limit. Leave
// room for paging and synchronous submissions. This also bounds how long
// a second ready FIFO can be deferred by a stream of indirect work.
const MAX_PENDING: usize = 32;
const IRQ_INTERVAL: usize = 4;

// Multi-packet bursts on the A725 repeatedly lose the core's active clock
// between an interrupt and the next FIFO doorbell. Cover short gaps while
// that workload lasts. Single submissions, cursor updates and unrelated
// MMIO never extend the window.
#[derive(Default)]
struct Activity {
    until: Option<Instant>,
}
impl Activity {
    const WINDOW: Duration = Duration::from_millis(32);
    // A completion normally follows a commit quickly. An empty GPU
    // queue leaves a longer gap until the next guest doorbell.
    const COMPLETION: Duration = Duration::from_micros(900);
    const DOORBELL: Duration = Duration::from_millis(5);

    fn submitted(&mut self, burst: usize, now: Instant) {
        if burst >= 3 {
            self.until = Some(now + Self::WINDOW);
        }
    }

    fn poll_for(&self, now: Instant, pending: bool) -> Duration {
        let budget = if pending {
            Self::COMPLETION
        } else {
            Self::DOORBELL
        };
        self.until.map_or(Duration::ZERO, |end| {
            end.saturating_duration_since(now).min(budget)
        })
    }
}

// An irqfd edge can be consumed before the guest reads the stamp mask.
// Later completions join that mask without postponing its first retry.
struct StampIrq {
    mask: u32,
    retry_at: Instant,
    retries: u32,
}

struct Submission {
    fifo: u32,
    task: u32,
    stamp: u32,
    following: Vec<u32>,
    job: crate::gpu::Completion,
}

struct Device {
    pending: VecDeque<Submission>,
    burst: usize,
    activity: Option<Activity>,
    // Count guest packets, including each stamp in a group.
    outstanding: usize,
    group: bool,
    mmio: Arc<MmioShm>,
    ram: Ram,
    gpu: Gpu,
    irq: OwnedFd,
    stamp_irq: Option<StampIrq>,
    stamp_retries: u64,
    surfaces: surface::Mapper,
    regs: [u32; 0x100],
    fifos: BTreeMap<u32, Fifo>,
    tasks: BTreeMap<u32, Task>,
    display: u64,
    screen: display::Screen,
    hz: u16,
    touchscreen: bool,
    strict: bool,
}

impl Device {
    fn read(&mut self, address: u64, size: u8) -> u64 {
        let addr = address.wrapping_sub(PVG_MMIO_BASE);
        if addr >= 0x10000 {
            return self.surfaces.read(addr - 0x10000, size);
        }
        let mut v = u64::from(self.reg(addr));
        if size == 8 {
            v |= u64::from(self.reg(addr + 4)) << 32;
        }
        v
    }
    fn reg(&mut self, addr: u64) -> u32 {
        match addr {
            0x100c => self.fifos.get(&0).map_or(0, |f| f.read),
            0x1014 => std::mem::take(&mut self.regs[5]),
            0x1018 => self.stamp_irq.take().map_or(0, |irq| irq.mask),
            0x102c => u32::from(self.fifos.values().any(|q| q.fault.is_some())),
            0x1000 | 0x101c | 0x1034 | 0x103c | 0x1200 | 0x1210..=0x121c | 0x1228 => {
                self.regs[((addr - 0x1000) / 4) as usize]
            }
            0x1204 | 0x122c => 1,
            0x120c => {
                if self.regs[0x82] == 0 {
                    3840 | (2160 << 16)
                } else {
                    u32::MAX
                }
            }
            0x1224 => 256,
            _ => 0,
        }
    }
    fn write(&mut self, address: u64, size: u8, value: u64) -> Result<()> {
        let addr = address
            .checked_sub(PVG_MMIO_BASE)
            .context("below register window")?;
        if addr >= 0x10000 {
            self.flush()?;
            return self.surfaces.write(&self.ram, addr - 0x10000, value);
        }
        self.set(addr, value as u32)?;
        if size == 8 {
            self.set(addr + 4, (value >> 32) as u32)?;
        }
        Ok(())
    }
    fn set(&mut self, addr: u64, value: u32) -> Result<()> {
        if !(0x1000..0x1400).contains(&addr) {
            return Ok(());
        }
        if matches!(addr, 0x1000 | 0x101c | 0x1030) {
            self.flush()?;
        }
        let index = ((addr - 0x1000) / 4) as usize;
        match addr {
            0x1000 => {
                self.fifos.clear();
                self.regs[2] = 0;
                if value != 0 {
                    self.fifos.insert(
                        0,
                        Fifo::root(&self.ram, self.regs[12], self.regs[4], self.regs[1])?,
                    );
                }
                self.regs[0] = value;
            }
            0x101c => {
                self.tasks.clear();
                self.fifos.clear();
                self.display = 0;
                if self.regs[7] != 0 {
                    self.regs[5] = 0;
                    self.stamp_irq = None;
                }
                self.regs[7] = value;
            }
            0x1008 => {
                self.regs[2] = value;
                self.drain()?;
            }
            0x1020 => self.drain()?,
            0x1024 | 0x1028 => {
                let id = if addr == 0x1024 { 0 } else { value };
                if let Some(q) = self.fifos.get_mut(&id)
                    && let Some(stamp) = q.fault.take()
                {
                    if let Some(node) = q.node {
                        self.ram.put(node + 8, u32::MAX)?;
                    }
                    self.ram
                        .put(page(self.regs[12]) + u64::from(q.stamp) * 4, stamp)?;
                    let slot = q.stamp;
                    self.signal_stamp(slot, true)?;
                }
                self.drain()?;
            }
            0x1034 if value <= i32::MAX as u32 => self.regs[13] = value.min(245),
            0x1004 | 0x1010 | 0x1030 | 0x1200 | 0x1208 | 0x1210..=0x121c | 0x1228 => {
                self.regs[index] = value
            }
            _ => {}
        }
        Ok(())
    }
    fn host_event(&mut self) -> Result<()> {
        self.update_mode(false)?;
        // A mapping change may already have flushed the last job while
        // its callback was pending. Recheck any queues it unblocked.
        self.drain()
    }

    fn publish(&mut self, slot: u32, stamp: u32) -> Result<()> {
        self.ram
            .put(page(self.regs[12]) + u64::from(slot) * 4, stamp)?;
        // A single slot is active while jobs are in flight. Guest polling
        // sees every completed stamp. Coalesce the interrupt while there is
        // more work on that slot and always signal the end of the burst.
        if self.outstanding != 0 && !(self.burst - self.outstanding).is_multiple_of(IRQ_INTERVAL) {
            return Ok(());
        }
        self.signal_stamp(slot, false)
    }

    fn signal_stamp(&mut self, slot: u32, resume: bool) -> Result<()> {
        let signal = resume || self.stamp_irq.is_none();
        let pending = self.stamp_irq.get_or_insert_with(|| StampIrq {
            mask: 0,
            retry_at: Instant::now() + Duration::from_millis(32),
            retries: 0,
        });
        pending.mask |= 1 << slot;
        if signal {
            wire::signal_eventfd(self.irq.as_fd())?;
        }
        Ok(())
    }

    fn retry_stamp_irq(&mut self) -> Result<Option<Duration>> {
        let Some(irq) = &mut self.stamp_irq else {
            return Ok(None);
        };
        let now = Instant::now();
        if now >= irq.retry_at {
            // Only repeat the edge. The guest owns the read-to-clear mask
            // and may already have used the completed stamps in RAM.
            wire::signal_eventfd(self.irq.as_fd())?;
            irq.retries = irq.retries.saturating_add(1);
            self.stamp_retries = self.stamp_retries.saturating_add(1);
            // A slow boot can delay many independent acknowledgements.
            // Bound the log volume while still reporting persistent waits.
            if self.stamp_retries.is_power_of_two()
                || (irq.retries > 1 && irq.retries.is_power_of_two())
            {
                eprintln!(
                    "PVG retry stamp IRQ {} pending={:#x} total={}",
                    irq.retries, irq.mask, self.stamp_retries
                );
            }
            let delay = match irq.retries {
                1 => Duration::from_millis(128),
                2 => Duration::from_millis(512),
                _ => Duration::from_secs(1),
            };
            irq.retry_at = now + delay;
        }
        Ok(Some(irq.retry_at - now))
    }

    fn retire(&mut self, wait: bool) -> Result<()> {
        while let Some(next) = self.pending.front() {
            if !wait && !next.job.ready() {
                break;
            }
            let job = self.pending.pop_front().unwrap();
            // A GPU execution failure invalidates any later work that was
            // already submitted. Do not publish speculative completions.
            self.gpu
                .retire(job.job)
                .with_context(|| format!("FIFO {} GPU completion stamp {}", job.fifo, job.stamp))?;
            let slot = self.fifos[&job.fifo].stamp;
            for stamp in std::iter::once(job.stamp).chain(job.following) {
                self.outstanding -= 1;
                self.publish(slot, stamp)?;
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.retire(true)
    }

    fn drain(&mut self) -> Result<()> {
        // Wake all queues whose dependencies may have just retired. A queue
        // waiting on a different FIFO never blocks the MMIO thread.
        loop {
            self.retire(false)?;
            if self.pending.is_empty() {
                self.burst = 0;
            }
            let mut progress = false;
            // The root may add or remove children during this sweep. Visit
            // occupied slots in the same order, including any new children.
            let mut next = 0;
            while let Some((&id, q)) = self.fifos.range(next..).next() {
                next = id + 1;
                if q.fault.is_some() {
                    continue;
                }
                // Only the active queue may run ahead. Avoid copying another
                // queue's head until retirement or the burst limit below.
                if self.burst < MAX_PENDING && self.pending.back().is_some_and(|job| job.fifo != id)
                {
                    continue;
                }
                let written = match q.node {
                    Some(n) => self.ram.word(n)?,
                    None => self.regs[2],
                };
                let Some(cmd) = q.peek(&self.ram, written)? else {
                    continue;
                };
                let stamps = page(self.regs[12]);
                if !cmd.ready(&self.ram, stamps)? {
                    continue;
                }
                let slot = q.stamp;
                // Only consecutive submits in one task and FIFO can run
                // ahead. Hold lifecycle, mapping and display changes until
                // the completion callback wakes the MMIO thread.
                let task = word(&cmd.payload, 0).unwrap_or_default();
                if let Some(prev) = self.pending.back()
                    && (id != prev.fifo || cmd.opcode != 67 || prev.task != task)
                {
                    // Give other ready FIFOs a turn even when this
                    // producer supplies an unbroken stream of commands.
                    if self.burst < MAX_PENDING {
                        continue;
                    }
                    self.flush()?;
                }
                if self.outstanding == MAX_PENDING {
                    return Ok(());
                }
                let start = self.gpu.start_sample();
                let mut following = Vec::new();
                let result = self.execute(id, &cmd, &mut following).with_context(|| {
                    format!("FIFO {id} opcode {} stamp {}", cmd.opcode, cmd.stamp)
                });
                if let Some(start) = start {
                    self.gpu.record_command(cmd.opcode, start);
                }
                // A synchronous submission can encounter device loss before
                // any completion callback. No guest queue can recover it.
                match result {
                    Ok(Some(_)) => {}
                    Err(error) if self.gpu.device_lost() => return Err(error),
                    _ => self.flush()?,
                }
                // Never retry a failed lookup against a recycled ID.
                let cancelled = !self.strict
                    && id != 0
                    && cmd.opcode == 67
                    && result.as_ref().is_err_and(|error| {
                        let Some(missing) = error.downcast_ref::<task::EmptyObject>() else {
                            return false;
                        };
                        self.tasks.get(&task).is_some_and(|t| {
                            submit::cancelled(&self.ram, t, &self.fifos, slot, &cmd, missing)
                                .unwrap_or(false)
                        })
                    });
                let q = self.fifos.get_mut(&id).context("queue vanished")?;
                let offset = q.cursor;
                q.advance(&self.ram, &cmd)?;
                match result {
                    Ok(Some(job)) => {
                        let mut stamps = Vec::with_capacity(following.len());
                        for next in following {
                            q.advance(&self.ram, &next)?;
                            stamps.push(next.stamp);
                        }
                        self.burst += 1 + stamps.len();
                        if let Some(active) = &mut self.activity {
                            active.submitted(self.burst, Instant::now());
                        }
                        self.outstanding += 1 + stamps.len();
                        self.pending.push_back(Submission {
                            fifo: id,
                            task,
                            stamp: cmd.stamp,
                            following: stamps,
                            job,
                        });
                    }
                    Ok(None) => self.publish(slot, cmd.stamp)?,
                    Err(error) if cancelled => {
                        eprintln!("PVG cancelled during task teardown: {error:#}");
                        self.publish(slot, cmd.stamp)?;
                    }
                    Err(error) => {
                        // Only the guest can resume a rejected submission. Report
                        // the failing byte offset and withhold the completion.
                        if !matches!(cmd.opcode, 67 | 69) || self.strict {
                            return Err(error);
                        }
                        let node = q.node.context("expected child submission")?;
                        eprintln!("PVG queue fault: {error:#}");
                        q.fault = Some(cmd.stamp);
                        self.ram.put(node + 8, offset)?;
                        wire::signal_eventfd(self.irq.as_fd())?;
                    }
                }
                progress = true;
            }
            if !progress {
                return Ok(());
            }
        }
    }
    fn execute(
        &mut self,
        id: u32,
        cmd: &Command,
        following: &mut Vec<Command>,
    ) -> Result<Option<crate::gpu::Completion>> {
        let p = &cmd.payload;
        match cmd.opcode {
            0 | 30 => {}
            48 if id == 0 => {
                let child = word(p, 0)?;
                ensure!(!self.fifos.contains_key(&child), "duplicate queue");
                self.fifos
                    .insert(child, Fifo::child(&self.ram, self.regs[7], child)?);
            }
            49 if id == 0 => {
                let child = word(p, 0)?;
                ensure!(child > 0, "cannot delete root");
                if let Some(node) = self.fifos.remove(&child).and_then(|q| q.node) {
                    self.ram.write(node + 14, &[0, 0])?;
                }
            }
            56 => {
                let task = word(p, 0)? >> 1;
                ensure!(!self.tasks.contains_key(&task), "duplicate task {task}");
                let t = Task::new(self.gpu.task(), &self.ram, word(p, 12)?, wide(p, 4)?)?;
                self.tasks.insert(task, t);
            }
            32 => {
                self.tasks.remove(&word(p, 0)?);
            }
            51 | 68 => {
                let t = self.tasks.get_mut(&word(p, 0)?).context("unknown task")?;
                if cmd.opcode == 51 {
                    t.set_lists(&self.ram, (page(word(p, 4)?), word(p, 8)?), (0, 0))?;
                } else {
                    t.set_lists(
                        &self.ram,
                        (wide(p, 4)?, word(p, 20)?),
                        (wide(p, 12)?, word(p, 24)?),
                    )?;
                }
            }
            34 => {
                // No persistent task virtual mapping. Each import owns its pages.
                let t = self.tasks.get(&word(p, 0)?).context("unknown task")?;
                t.check(wide(p, 4)?, wide(p, 12)?)?;
            }
            52 => {
                let t = self.tasks.get(&word(p, 0)?).context("unknown task")?;
                let count = word(p, 4)? as usize;
                ensure!(p.len() == 8 + count * 8, "bad invalidation list");
                for r in p[8..].as_chunks::<8>().0 {
                    t.gpu.validity(word(r, 0)?, r[4..].try_into()?);
                }
            }
            53 | 62 | 63 => {
                let t = self.tasks.get_mut(&word(p, 0)?).context("unknown task")?;
                let count = word(p, 4)? as usize;
                ensure!(p.len() == 8 + count * 4, "bad resource list");
                for r in p[8..].as_chunks::<4>().0 {
                    let id = word(r, 0)?;
                    if cmd.opcode != 63 {
                        t.gpu.synchronize(id)?;
                    }
                    if cmd.opcode != 53 {
                        t.discard(id);
                    }
                }
            }
            37 | 40 => {
                let t = self.tasks.get_mut(&word(p, 0)?).context("unknown task")?;
                if cmd.opcode == 37 {
                    t.delete(word(p, 4)?);
                } else {
                    t.delete_object(word(p, 4)?, word(p, 12)?);
                }
            }
            67 | 69 => {
                let mmio = self.mmio.clone();
                let task_id = word(p, 0)?;
                let more = (self.group && cmd.opcode == 67 && id != 0).then(|| batch::Lookahead {
                    fifo: &self.fifos[&id],
                    stamps: page(self.regs[12]),
                    skip: cmd.len,
                    capacity: MAX_PENDING - self.outstanding,
                    task_id,
                    following,
                });
                return self
                    .tasks
                    .get_mut(&task_id)
                    .context("unknown GPU task")?
                    .indirect(&self.ram, &self.surfaces, cmd, more, move || {
                        mmio.notify_host_event()
                    });
            }
            58 => self.info(word(p, 0)?, word(p, 4)?, page(word(p, 8)?))?,
            1 => {
                ensure!(word(p, 0)? == 0, "only display 0");
                self.display = page(word(p, 4)?);
                if self.display != 0 {
                    self.connect_display()?;
                }
            }
            2 => {
                let ack = word(p, 4)?;
                ensure!(
                    self.display != 0 && self.ram.word(self.display + 0x200)? == ack,
                    "bad display ack"
                );
                self.ram.put(self.display + 0xfbc, ack)?;
                self.ram.write(self.display + 0xfa9, &[0])?;
                self.ram.put(self.display + 0xfc0, 2)?;
                self.update_mode(false)?;
            }
            4 | 5 | 8..=10 | 12 => self.display_command(cmd.opcode, p)?,
            op => bail!("unhandled command {op} length {}", p.len()),
        }
        Ok(None)
    }

    fn info(&self, max_key: u32, count: u32, addr: u64) -> Result<()> {
        self.ram.write(
            addr,
            &Self::info_bytes(max_key, count, self.gpu.max_samples()),
        )
    }

    fn info_bytes(max_key: u32, count: u32, max_samples: u32) -> Vec<u8> {
        // Expose CPU indirect commands (key 42 bit 0). Keep tier 2 off
        // (key 33 bit 5) since shader-written command buffers are unsupported.
        let profile: [(u32, u32); 37] = [
            (1, max_samples),
            (2, 0),
            (3, 1024),
            (4, 1024),
            (5, 64),
            (6, 32768),
            (7, 1),
            (8, 0),
            (9, 1),
            (10, 8),
            (11, 31),
            // Guest Metal gates non-private depth/stencil textures on
            // dual-plane support. WebGPU requests shared depth on Apple GPUs.
            (12, 1),
            // Match the linear texture pitch returned by guest Metal.
            // C1 falls back to a separate image for non-native pitches.
            (13, 16),
            (14, 1),
            (15, 16384),
            (16, 1),
            (17, 1),
            (18, 0x20007),
            (20, 1),
            (21, 0),
            // WindowServer can use compute imageblocks for blur. The
            // runtime supports these independently of tile render passes.
            (23, 0), // tile shaders
            (24, 1), // imageblocks
            (25, 0),
            (26, 1),
            (27, 1),
            (28, 1),
            (29, 1024),
            (30, 31),
            (31, 32768),
            (32, 16),
            (33, 0x43),
            (35, 2048),
            (37, 1005),
            (40, 256),
            (41, 1),
            (42, 1),
            (0, 0),
        ];
        let mut bytes = Vec::new();
        for (k, v) in profile
            .into_iter()
            .filter(|(k, _)| *k < max_key)
            .take(count as usize)
        {
            bytes.extend(k.to_le_bytes());
            bytes.extend(v.to_le_bytes());
        }
        bytes
    }

    fn connect_display(&mut self) -> Result<()> {
        self.screen.asleep = false;
        let a = self.display;
        let r = &self.ram;
        r.offset(a, PAGE as usize)?;
        r.put(a, 1)?;
        r.write(a + 4, b"vvv\0")?;
        r.put(a + 0x14, 320 | (220 << 16))?;
        r.put(a + 0x18, 256 | (256 << 16))?;
        r.put(a + 0x1c, 1024)?;
        r.put(a + 0x20, 3)?;
        r.put(a + 0x24, 320f32.to_bits())?;
        r.put(a + 0x28, 220f32.to_bits())?;
        // Zero lets macOS infer the Retina scale from the physical display.
        r.write(a + 0x50, &[0])?;
        for i in 0..3 {
            r.put(a + 0xa10 + i * 20, 1f32.to_bits())?;
        }
        r.write(a + 0xa73, &[1])?;
        // macOS associates the digitizer with this panel across resizes.
        let mut uuid = [0; 39];
        if self.touchscreen {
            let id = wire::TOUCH_DISPLAY_UUID.as_bytes();
            uuid[..id.len()].copy_from_slice(id);
        }
        r.write(a + 0xa74, &uuid)?;
        self.update_mode(true)
    }

    // Only the MMIO thread may update the display page. If the compositor
    // has not acknowledged the previous list, recheck on its next ACK.
    fn update_mode(&mut self, connect: bool) -> Result<()> {
        let a = self.display;
        let r = &self.ram;
        if a == 0 || (!connect && r.word(a + 0xfc0)? != 2) {
            return Ok(());
        }
        let (w, h, rate) = self.screen.requested().unwrap_or((3840, 2160, self.hz));
        let size = u32::from(w) | (u32::from(h) << 16);
        let hz = u32::from(rate.max(self.hz)) << 16;
        let color = self.screen.requested_color();
        if !connect
            && color == self.screen.color
            && r.word(a + 0x210)? == size
            && r.word(a + 0x214)? == hz
        {
            return Ok(());
        }
        if connect || color != self.screen.color {
            self.screen.set_color(color);
            for (i, x) in color.primaries().into_iter().enumerate() {
                r.put(a + 0x2c + 4 * i as u64, x.to_bits())?;
            }
            for (i, x) in color.luminance().into_iter().enumerate() {
                r.put(a + 0x70 + 4 * i as u64, x.to_bits())?;
            }
            eprintln!("PVG display profile {color:?}");
        }
        eprintln!("PVG requested {w}x{h} @ {} Hz", hz >> 16);
        r.write(a + 0x208, &1u16.to_le_bytes())?;
        r.put(a + 0x210, size)?;
        r.put(a + 0x214, hz)?;
        // The flags byte follows the size and refresh rate in each mode.
        let mut flags = [0];
        r.read(a + 0x218, &mut flags)?;
        flags[0] = (flags[0] & !3) | self.screen.color.mode_flags();
        r.write(a + 0x218, &flags)?;
        r.put(a + 0x200, r.word(a + 0x200)?.wrapping_add(1))?;
        r.write(a + 0xfa9, &[1])?;
        r.put(a + 0xfc0, 1)?;
        let interrupt = if connect { 4 } else { 12 };
        r.put(a + 0x100, r.word(a + 0x100)? | interrupt)?;
        if r.word(a + 0x104)? & interrupt != 0 {
            self.regs[5] |= 1;
            wire::signal_eventfd(self.irq.as_fd())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_polling_stops_without_new_multi_packet_work() {
        let mut activity = Activity::default();
        let start = Instant::now();
        activity.submitted(2, start);
        assert_eq!(activity.poll_for(start, true), Duration::ZERO);
        activity.submitted(3, start);
        assert_eq!(activity.poll_for(start, true), Activity::COMPLETION);
        assert_eq!(activity.poll_for(start, false), Activity::DOORBELL);
        let end = start + Activity::WINDOW;
        let tail = Duration::from_micros(50);
        activity.submitted(1, end - tail);
        assert_eq!(activity.poll_for(end - tail, true), tail);
        assert_eq!(activity.poll_for(end - tail, false), tail);
        assert_eq!(activity.poll_for(end, true), Duration::ZERO);
        activity.submitted(4, end);
        assert_eq!(activity.poll_for(end, true), Activity::COMPLETION);
    }

    #[test]
    fn bounded_profile_advertises_compute_imageblocks_without_tile_shaders() {
        let data = Device::info_bytes(25, 64, 4);
        let pairs = data
            .as_chunks::<8>()
            .0
            .iter()
            .map(|p| (word(p, 0).unwrap(), word(p, 4).unwrap()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(pairs[&1], 4);
        assert_eq!(pairs[&12], 1);
        assert_eq!(pairs[&13], 16);
        assert_eq!(pairs[&23], 0);
        assert_eq!(pairs[&24], 1);
        assert!(!pairs.contains_key(&25));
        assert_eq!(pairs[&0], 0);
        assert_eq!(Device::info_bytes(25, 2, 4), data[..16]);
        assert!(Device::info_bytes(25, 0, 4).is_empty());
        let profile = Device::info_bytes(43, 64, 4);
        let entry = |key| {
            profile
                .as_chunks::<8>()
                .0
                .iter()
                .find(|p| word(*p, 0).unwrap() == key)
                .map(|p| word(p, 4).unwrap())
        };
        assert_eq!(entry(33), Some(0x43));
        assert_eq!(entry(42), Some(1));
    }
}
