//! Shared cross-process VRAM budget tracker for guest Vulkan allocations.
//!
//! Uses a single 4 KiB `memfd` mapped `MAP_SHARED` into `vvv-gpu` and every
//! `--venus-worker` child process so `vkAllocateMemory` / `vkFreeMemory` enforce
//! a session-wide cap with a single lock-free atomic CAS and zero IPC overhead.
//! Per-worker slot counters let the parent reclaim any leaked bytes if a worker
//! process exits abnormally.

use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub const MAX_VRAM_BUDGET_SLOTS: usize = 510;

#[repr(C)]
struct SharedBudgetPage {
    limit_bytes: u64,
    total_used: AtomicU64,
    worker_used: [AtomicU64; MAX_VRAM_BUDGET_SLOTS],
}

const _: () = assert!(size_of::<SharedBudgetPage>() == 4096);

pub struct VramBudget {
    fd: OwnedFd,
    ptr: *mut SharedBudgetPage,
    slot: Option<usize>,
    // Owned by the parent process. Never charged against the guest limit.
    transport: AtomicU64,
}

// SAFETY: `SharedBudgetPage` is a fixed `MAP_SHARED` mapping whose mutable
// fields are all `AtomicU64`; `ptr` remains valid until `VramBudget::drop`.
unsafe impl Send for VramBudget {}
unsafe impl Sync for VramBudget {}

fn last_neg_errno() -> i32 {
    -io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

fn saturating_sub_atomic(atom: &AtomicU64, delta: u64) {
    if delta == 0 {
        return;
    }
    let mut cur = atom.load(Ordering::Acquire);
    loop {
        let next = cur.saturating_sub(delta);
        match atom.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(actual) => cur = actual,
        }
    }
}

impl VramBudget {
    pub(crate) fn from_limit(limit: Option<u64>) -> Result<Option<Arc<Self>>, i32> {
        limit.filter(|&l| l > 0).map(Self::create).transpose()
    }

    /// Creates a new shared VRAM budget. A zero cap tracks usage without limiting it.
    pub fn create(limit_bytes: u64) -> Result<Arc<Self>, i32> {
        let raw_fd = unsafe { libc::memfd_create(c"vkr-vram-budget".as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(last_neg_errno());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size_of::<SharedBudgetPage>() as libc::off_t) }
            != 0
        {
            return Err(last_neg_errno());
        }
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size_of::<SharedBudgetPage>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(last_neg_errno());
        }
        let page = mapped.cast::<SharedBudgetPage>();
        unsafe {
            ptr::write_bytes(page, 0, 1);
            (*page).limit_bytes = limit_bytes;
        }
        Ok(Arc::new(Self {
            fd,
            ptr: page,
            transport: AtomicU64::new(0),
            slot: Some(0),
        }))
    }

    /// Maps an existing shared VRAM budget `memfd` in a worker process for `slot`.
    pub(crate) fn from_fd(fd: OwnedFd, slot: usize) -> Result<Arc<Self>, i32> {
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size_of::<SharedBudgetPage>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(last_neg_errno());
        }
        Ok(Arc::new(Self {
            fd,
            ptr: mapped.cast::<SharedBudgetPage>(),
            transport: AtomicU64::new(0),
            slot: (slot < MAX_VRAM_BUDGET_SLOTS).then_some(slot),
        }))
    }

    #[inline]
    fn page(&self) -> &SharedBudgetPage {
        unsafe { &*self.ptr }
    }

    #[inline]
    pub(crate) fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    #[inline]
    pub fn limit_bytes(&self) -> u64 {
        self.page().limit_bytes
    }

    #[inline]
    pub fn total_used(&self) -> u64 {
        self.page().total_used.load(Ordering::Acquire)
    }

    pub fn host_gpu_bytes(&self) -> u64 {
        self.transport.load(Ordering::Relaxed)
    }

    /// Only the blob-ID-zero branch of create_resource_inner creates new
    /// transport storage. SHM exported from Vulkan already has a reservation.
    pub(crate) fn track_blob(
        self: &Arc<Self>,
        args: &venus_backend::CreateBlobArgs,
    ) -> Option<TransportCharge> {
        if args.blob_id != 0 || args.blob_flags != venus_backend::BLOB_FLAG_USE_MAPPABLE {
            return None;
        }
        let bytes = crate::resources::align_up_u64(args.size, crate::resources::page_size() as u64);
        self.transport.fetch_add(bytes, Ordering::Relaxed);
        Some(TransportCharge {
            budget: self.clone(),
            bytes,
        })
    }

    /// Attempts to reserve `bytes` against the session-wide VRAM budget.
    /// Returns `None` if the allocation would exceed `limit_bytes`.
    pub(crate) fn try_reserve(self: &Arc<Self>, bytes: u64) -> Option<VramReservation> {
        let limit = self.limit_bytes();
        if bytes == 0 {
            return Some(VramReservation {
                budget: Arc::clone(self),
                bytes: 0,
            });
        }
        let page = self.page();
        let mut cur = page.total_used.load(Ordering::Acquire);
        loop {
            let next = cur.checked_add(bytes)?;
            if limit != 0 && next > limit {
                return None;
            }
            match page.total_used.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    if let Some(slot) = self.slot {
                        page.worker_used[slot].fetch_add(bytes, Ordering::Relaxed);
                    }
                    return Some(VramReservation {
                        budget: Arc::clone(self),
                        bytes,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    fn release(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let page = self.page();
        if let Some(slot) = self.slot {
            saturating_sub_atomic(&page.worker_used[slot], bytes);
        }
        saturating_sub_atomic(&page.total_used, bytes);
    }

    /// Reclaims any bytes still attributed to `slot` after a worker exits.
    pub(crate) fn reclaim_worker_slot(&self, slot: usize) -> u64 {
        if slot >= MAX_VRAM_BUDGET_SLOTS {
            return 0;
        }
        let page = self.page();
        let leaked = page.worker_used[slot].swap(0, Ordering::AcqRel);
        if leaked > 0 {
            saturating_sub_atomic(&page.total_used, leaked);
        }
        leaked
    }
}

impl Drop for VramBudget {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast(), size_of::<SharedBudgetPage>());
        }
    }
}

pub(crate) struct TransportCharge {
    budget: Arc<VramBudget>,
    bytes: u64,
}

impl Drop for TransportCharge {
    fn drop(&mut self) {
        self.budget
            .transport
            .fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// RAII guard holding reserved VRAM bytes; releases automatically on drop.
pub struct VramReservation {
    budget: Arc<VramBudget>,
    bytes: u64,
}

impl Drop for VramReservation {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::clone_fd;

    #[test]
    fn transport_is_page_rounded_and_outside_the_cap() {
        let budget = VramBudget::create(1).unwrap();
        let mut args = venus_backend::CreateBlobArgs {
            res_handle: 1,
            ctx_id: 1,
            blob_mem: venus_backend::BLOB_MEM_HOST3D,
            blob_flags: venus_backend::BLOB_FLAG_USE_MAPPABLE,
            blob_id: 0,
            size: 1,
            iovecs: std::ptr::null(),
            num_iovs: 0,
        };
        let charge = budget.track_blob(&args).unwrap();
        assert_eq!(
            budget.host_gpu_bytes(),
            crate::resources::page_size() as u64
        );
        assert_eq!(budget.total_used(), 0);
        args.blob_id = 1;
        assert!(budget.track_blob(&args).is_none());
        let _guest = budget.try_reserve(1).unwrap();
        assert!(budget.try_reserve(1).is_none());
        drop(charge);
        assert_eq!(budget.host_gpu_bytes(), 0);
        assert_eq!(budget.total_used(), 1);
    }

    #[test]
    fn uncapped_usage_includes_workers_and_recovers_on_exit() {
        let budget = VramBudget::create(0).unwrap();
        let worker = VramBudget::from_fd(clone_fd(&budget.fd).unwrap(), 1).unwrap();
        let allocation = worker.try_reserve(1 << 34).unwrap();
        assert_eq!(budget.limit_bytes(), 0);
        assert_eq!(budget.total_used(), 1 << 34);
        drop(allocation);
        assert_eq!(budget.total_used(), 0);
        std::mem::forget(worker.try_reserve(4096).unwrap());
        assert_eq!(budget.reclaim_worker_slot(1), 4096);
        assert_eq!(budget.total_used(), 0);
    }

    #[test]
    fn enforces_cap_and_releases_on_drop() {
        let budget = VramBudget::create(1024).unwrap();
        assert_eq!(budget.limit_bytes(), 1024);
        assert_eq!(budget.total_used(), 0);

        let r1 = budget.try_reserve(600).expect("600 <= 1024");
        assert_eq!(budget.total_used(), 600);
        assert!(budget.try_reserve(500).is_none(), "600 + 500 > 1024");

        let r2 = budget.try_reserve(424).expect("600 + 424 == 1024");
        assert_eq!(budget.total_used(), 1024);
        assert!(budget.try_reserve(1).is_none());

        drop(r1);
        assert_eq!(budget.total_used(), 424);
        let r3 = budget.try_reserve(500).expect("424 + 500 <= 1024");
        assert_eq!(budget.total_used(), 924);

        drop(r2);
        drop(r3);
        assert_eq!(budget.total_used(), 0);
    }

    #[test]
    fn shared_across_workers_and_reclaims_leaked_slot() {
        let parent = VramBudget::create(2048).unwrap();
        let w1 = VramBudget::from_fd(clone_fd(&parent.fd).unwrap(), 1).unwrap();
        let w2 = VramBudget::from_fd(clone_fd(&parent.fd).unwrap(), 2).unwrap();

        let r1 = w1.try_reserve(1000).unwrap();
        let r2 = w2.try_reserve(800).unwrap();
        assert_eq!(parent.total_used(), 1800);
        assert!(w1.try_reserve(300).is_none());

        // Simulate worker 1 crashing without running Drop on r1.
        std::mem::forget(r1);
        let leaked = parent.reclaim_worker_slot(1);
        assert_eq!(leaked, 1000);
        assert_eq!(parent.total_used(), 800);

        // Worker 2 can now allocate into the reclaimed space.
        let r3 = w2.try_reserve(1200).unwrap();
        assert_eq!(parent.total_used(), 2000);
        drop(r2);
        drop(r3);
        assert_eq!(parent.total_used(), 0);
    }
}
