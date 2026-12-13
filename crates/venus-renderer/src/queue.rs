//! Queue management, per-queue timeline fence wait threads, and sync_fd MESA ops.

use std::collections::VecDeque;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;
pub use venus_backend::FenceChannel;
use venus_backend::RetiredFence;

use crate::device::VenusDevice;
use crate::generated::vk_sys::*;
use crate::generated::wire_commands::*;
use crate::object::{ObjectPayload, ObjectTable};
use crate::pnext;

struct QueueSync {
    fence: VkFence,
    device_lost: bool,
    generation: u64,
    retires: Vec<RetiredFence>,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<QueueSync>();
};

struct SyncThreadState {
    join: bool,
    failed: bool,
    completed: u64,
    pending: VecDeque<QueueSync>,
}

pub struct VenusQueue {
    pub id: AtomicU64,
    pub handle: VkQueue,
    pub ctx_id: u32,
    pub dev: Arc<VenusDevice>,
    pub flags: VkDeviceQueueCreateFlags,
    pub family: u32,
    pub index: u32,
    pub ring_idx: AtomicU32,
    pub vk_mutex: Arc<Mutex<()>>,
    sync_state: Mutex<SyncThreadState>,
    // Sampled and advanced under vk_mutex, including the marker submission.
    submitted: AtomicU64,
    sync_cond: Condvar,
    progress: Condvar,
    sync_thread: Mutex<Option<JoinHandle<()>>>,
    fences: Arc<FenceChannel>,
}

unsafe impl Send for VenusQueue {}
unsafe impl Sync for VenusQueue {}

impl VenusQueue {
    pub fn create(
        ctx_id: u32,
        dev: Arc<VenusDevice>,
        flags: VkDeviceQueueCreateFlags,
        family: u32,
        index: u32,
        handle: VkQueue,
        vk_mutex: Arc<Mutex<()>>,
        fences: Arc<FenceChannel>,
    ) -> Result<Arc<Self>, VkResult> {
        let q = Arc::new(Self {
            id: AtomicU64::new(0),
            handle,
            ctx_id,
            dev,
            flags,
            family,
            index,
            ring_idx: AtomicU32::new(0),
            vk_mutex,
            sync_state: Mutex::new(SyncThreadState {
                join: false,
                failed: false,
                completed: 0,
                pending: VecDeque::new(),
            }),
            submitted: AtomicU64::new(0),
            progress: Condvar::new(),
            sync_cond: Condvar::new(),
            sync_thread: Mutex::new(None),
            fences,
        });

        let q_clone = q.clone();
        let name = format!("vkr-queue-{ctx_id}");
        let jh = thread::Builder::new()
            .name(name)
            .spawn(move || queue_wait_thread(&q_clone))
            .map_err(|_| VK_ERROR_OUT_OF_HOST_MEMORY)?;
        *q.sync_thread.lock().unwrap() = Some(jh);
        Ok(q)
    }

    fn submit_work(&self, submit: impl FnOnce() -> VkResult) -> VkResult {
        let _guard = self.vk_mutex.lock().unwrap();
        let result = submit();
        if result == VK_SUCCESS {
            self.submitted.fetch_add(1, Ordering::Relaxed);
        } else if result == VK_ERROR_DEVICE_LOST {
            self.sync_state.lock().unwrap().failed = true;
            self.progress.notify_all();
        }
        result
    }

    pub fn submit_sync(&self, ring_idx: u32, fence_id: u64) -> bool {
        self.enqueue_marker(Some(RetiredFence {
            ctx_id: self.ctx_id,
            ring_idx,
            fence_id,
        }))
        .is_ok()
    }

    /// Guest fences must each retire in FIFO order once all work up to `generation`
    /// has finished. Both scanout syncs and guest fences reuse an already-completed
    /// generation or an existing pending marker covering `generation`.
    pub(crate) fn enqueue_marker(&self, retire: Option<RetiredFence>) -> Result<u64, i32> {
        let _guard = self.vk_mutex.lock().unwrap();
        let generation = self.submitted.load(Ordering::Relaxed);
        {
            let mut state = self.sync_state.lock().unwrap();
            if state.join || (retire.is_none() && state.failed) {
                return Err(-libc::EIO);
            }
            match retire {
                None => {
                    if state.completed >= generation
                        || state
                            .pending
                            .back()
                            .is_some_and(|s| s.generation >= generation)
                    {
                        return Ok(generation);
                    }
                }
                Some(rf) => {
                    let failed = state.failed;
                    if let Some(back) = state.pending.back_mut()
                        && (failed || back.generation >= generation)
                    {
                        back.retires.push(rf);
                        return Ok(generation);
                    }
                    if state.pending.is_empty() && (failed || state.completed >= generation) {
                        self.fences.push(rf);
                        return Ok(generation);
                    }
                }
            }
        }
        let submit = self.dev.proc_table.QueueSubmit.ok_or(-libc::ENOSYS)?;
        let fence = self.dev.alloc_sync_fence().ok_or(-libc::ENOMEM)?;
        let result = unsafe { submit(self.handle, 0, ptr::null(), fence) };
        if result != VK_SUCCESS && result != VK_ERROR_DEVICE_LOST {
            self.dev.free_sync_fence(fence);
            return Err(-libc::EIO);
        }
        let mut state = self.sync_state.lock().unwrap();
        if result == VK_ERROR_DEVICE_LOST {
            state.failed = true;
            self.progress.notify_all();
        }
        state.pending.push_back(QueueSync {
            fence,
            device_lost: result == VK_ERROR_DEVICE_LOST,
            generation,
            retires: retire.into_iter().collect(),
        });
        self.sync_cond.notify_one();
        Ok(generation)
    }

    /// A presentation timeout leaves the fence owned by the queue waiter.
    pub(crate) fn wait_generation(&self, generation: u64, deadline: Instant) -> Result<(), i32> {
        let mut state = self.sync_state.lock().unwrap();
        loop {
            if state.failed || state.join {
                return Err(-libc::EIO);
            }
            if state.completed >= generation {
                return Ok(());
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(-libc::ETIMEDOUT)?;
            state = self.progress.wait_timeout(state, remaining).unwrap().0;
        }
    }

    /// Wait until all previously submitted work on this queue has completed on the host GPU.
    /// Used during per-context `VenusDevice::destroy` instead of global `vkDeviceWaitIdle`.
    pub fn wait_idle_blocking(&self) {
        let Some(submit_fn) = self.dev.proc_table.QueueSubmit else {
            return;
        };
        let Some(wait_fn) = self.dev.proc_table.WaitForFences else {
            return;
        };
        let Some(fence) = self.dev.alloc_sync_fence() else {
            return;
        };
        let ret = {
            let _vk_guard = self.vk_mutex.lock().unwrap();
            unsafe { submit_fn(self.handle, 0, ptr::null(), fence) }
        };
        if ret == VK_SUCCESS {
            for _ in 0..5 {
                let wait_ret =
                    unsafe { wait_fn(self.dev.handle, 1, &fence, VK_TRUE, 3_000_000_000) };
                if wait_ret == VK_SUCCESS {
                    self.dev.free_sync_fence(fence);
                    break;
                }
                if wait_ret != VK_TIMEOUT {
                    break;
                }
            }
        }
    }

    pub fn destroy(&self, objects: &ObjectTable, sync_queues: &Mutex<[Option<Arc<VenusQueue>>; 64]>) {
        {
            let mut g = self.sync_state.lock().unwrap();
            g.join = true;
            self.progress.notify_all();
            self.sync_cond.notify_one();
        }
        if let Some(jh) = self.sync_thread.lock().unwrap().take() {
            let _ = jh.join();
        }
        let leftover: Vec<QueueSync> = self.sync_state.lock().unwrap().pending.drain(..).collect();
        for s in leftover {
            for retire in s.retires {
                self.fences.push(retire);
            }
            // Only destroy a leftover fence after its submission has finished.
            if !s.device_lost
                && let Some(wait) = self.dev.proc_table.WaitForFences
                && unsafe { wait(self.dev.handle, 1, &s.fence, VK_TRUE, 0) } == VK_SUCCESS
            {
                self.dev.free_sync_fence(s.fence);
            }
        }

        let ridx = self.ring_idx.load(Ordering::Relaxed) as usize;
        if ridx > 0 && ridx < 64 {
            sync_queues.lock().unwrap()[ridx] = None;
        }
        let id = self.id.load(Ordering::Relaxed);
        if id != 0 {
            let _ = objects.remove_typed(VK_OBJECT_TYPE_QUEUE, id);
        }
    }
}

fn queue_wait_thread(q: &VenusQueue) {
    let Some(wait_fn) = q.dev.proc_table.WaitForFences else {
        return;
    };
    let timeout_ns = 3_000_000_000u64;
    let mut g = q.sync_state.lock().unwrap();
    loop {
        while g.pending.is_empty() && !g.join {
            g = q.sync_cond.wait(g).unwrap();
        }
        if g.join {
            break;
        }
        let fence = g.pending.front().unwrap().fence;
        let lost = g.pending.front().unwrap().device_lost;
        drop(g);

        let ret = if lost {
            VK_ERROR_DEVICE_LOST
        } else {
            unsafe { wait_fn(q.dev.handle, 1, &fence, VK_TRUE, timeout_ns) }
        };

        g = q.sync_state.lock().unwrap();
        if ret == VK_TIMEOUT {
            continue;
        }
        if let Some(done) = g.pending.pop_front() {
            if ret == VK_SUCCESS {
                g.completed = done.generation;
                q.dev.free_sync_fence(done.fence);
            } else {
                g.failed = true;
            }
            q.progress.notify_all();
            for retire in done.retires {
                q.fences.push(retire);
            }
        }
    }
}

pub fn dispatch_get_device_queue2(
    objects: &ObjectTable,
    sync_queues: &Mutex<[Option<Arc<VenusQueue>>; 64]>,
    args: &mut Cmd_vkGetDeviceQueue2,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let info = unsafe { &*args.pQueueInfo };
    let Some(queue) = dev.lookup_queue(info.flags, info.queueFamilyIndex, info.queueIndex) else {
        return Err(());
    };
    if queue.id.load(Ordering::Relaxed) != 0 {
        return Err(());
    }

    let timeline_ptr = unsafe {
        pnext::find_struct(info.pNext, VK_STRUCTURE_TYPE_DEVICE_QUEUE_TIMELINE_INFO_MESA)
            as *const VkDeviceQueueTimelineInfoMESA
    };
    if timeline_ptr.is_null() {
        return Err(());
    }
    let ring_idx = unsafe { (*timeline_ptr).ringIdx };
    if ring_idx == 0 || (ring_idx as usize) >= 64 {
        return Err(());
    }

    let guest_id = unsafe { *args.pQueue as usize as u64 };
    if !objects.reserve_check(guest_id) {
        return Err(());
    }

    {
        let mut sq = sync_queues.lock().unwrap();
        if sq[ring_idx as usize].is_some() {
            return Err(());
        }
        queue.ring_idx.store(ring_idx, Ordering::Relaxed);
        queue.id.store(guest_id, Ordering::Relaxed);
        if !objects.insert(
            guest_id,
            VK_OBJECT_TYPE_QUEUE,
            queue.handle as usize as u64,
            ObjectPayload::Queue(queue.clone()),
        ) {
            queue.id.store(0, Ordering::Relaxed);
            queue.ring_idx.store(0, Ordering::Relaxed);
            return Err(());
        }
        sq[ring_idx as usize] = Some(queue);
    }
    Ok(())
}

pub fn dispatch_queue_submit(objects: &ObjectTable, args: &mut Cmd_vkQueueSubmit) -> Result<(), ()> {
    let Some(q) = objects.get_queue(args.queue as usize as u64) else {
        return Err(());
    };
    let Some(f) = q.dev.proc_table.QueueSubmit else {
        return Err(());
    };
    unsafe { vn_replace_vkQueueSubmit_args_handle(args, objects) };
    args.ret =
        q.submit_work(|| unsafe { f(args.queue, args.submitCount, args.pSubmits, args.fence) });
    Ok(())
}

pub fn dispatch_queue_submit2(objects: &ObjectTable, args: &mut Cmd_vkQueueSubmit2) -> Result<(), ()> {
    let Some(q) = objects.get_queue(args.queue as usize as u64) else {
        return Err(());
    };
    let Some(f) = q.dev.proc_table.QueueSubmit2 else {
        return Err(());
    };
    unsafe { vn_replace_vkQueueSubmit2_args_handle(args, objects) };
    args.ret =
        q.submit_work(|| unsafe { f(args.queue, args.submitCount, args.pSubmits, args.fence) });
    Ok(())
}

pub fn dispatch_queue_bind_sparse(
    objects: &ObjectTable,
    args: &mut Cmd_vkQueueBindSparse,
) -> Result<(), ()> {
    let Some(q) = objects.get_queue(args.queue as usize as u64) else {
        return Err(());
    };
    let Some(f) = q.dev.proc_table.QueueBindSparse else {
        return Err(());
    };
    unsafe { vn_replace_vkQueueBindSparse_args_handle(args, objects) };
    args.ret =
        q.submit_work(|| unsafe { f(args.queue, args.bindInfoCount, args.pBindInfo, args.fence) });
    Ok(())
}

pub fn dispatch_reset_fence_resource_mesa(
    objects: &ObjectTable,
    args: &mut Cmd_vkResetFenceResourceMESA,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.GetFenceFdKHR else {
        return Err(());
    };
    unsafe { vn_replace_vkResetFenceResourceMESA_args_handle(args, objects) };
    let info = VkFenceGetFdInfoKHR {
        sType: VK_STRUCTURE_TYPE_FENCE_GET_FD_INFO_KHR,
        pNext: ptr::null(),
        fence: args.fence,
        handleType: VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT,
    };
    let mut fd: libc::c_int = -1;
    let ret = unsafe { f(args.device, &info, &mut fd) };
    if fd >= 0 {
        unsafe { libc::close(fd) };
    }
    if ret != VK_SUCCESS { Err(()) } else { Ok(()) }
}

pub fn dispatch_wait_semaphore_resource_mesa(
    objects: &ObjectTable,
    args: &mut Cmd_vkWaitSemaphoreResourceMESA,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.GetSemaphoreFdKHR else {
        return Err(());
    };
    unsafe { vn_replace_vkWaitSemaphoreResourceMESA_args_handle(args, objects) };
    let info = VkSemaphoreGetFdInfoKHR {
        sType: VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR,
        pNext: ptr::null(),
        semaphore: args.semaphore,
        handleType: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
    };
    let mut fd: libc::c_int = -1;
    let ret = unsafe { f(args.device, &info, &mut fd) };
    if fd >= 0 {
        unsafe { libc::close(fd) };
    }
    if ret != VK_SUCCESS { Err(()) } else { Ok(()) }
}

pub fn dispatch_import_semaphore_resource_mesa(
    objects: &ObjectTable,
    args: &mut Cmd_vkImportSemaphoreResourceMESA,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.ImportSemaphoreFdKHR else {
        return Err(());
    };
    unsafe { vn_replace_vkImportSemaphoreResourceMESA_args_handle(args, objects) };
    let res_info = unsafe { &*args.pImportSemaphoreResourceInfo };
    if res_info.resourceId != 0 {
        return Err(());
    }
    let import_info = VkImportSemaphoreFdInfoKHR {
        sType: VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
        pNext: ptr::null(),
        semaphore: res_info.semaphore,
        flags: VK_SEMAPHORE_IMPORT_TEMPORARY_BIT as u32,
        handleType: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
        fd: -1,
    };
    if unsafe { f(args.device, &import_info) } != VK_SUCCESS {
        Err(())
    } else {
        Ok(())
    }
}
