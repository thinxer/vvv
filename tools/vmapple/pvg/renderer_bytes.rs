//! Renderer-owned backing in this per-boot process. Compiled into either
//! pinned metal2vulkan runtime. A guest import is never a new allocation.
use ash::vk;
use std::{
    collections::HashMap,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

type Storage = HashMap<(vk::Device, vk::DeviceMemory), u64>;
static OWNED: LazyLock<Mutex<Storage>> = LazyLock::new(Mutex::default);
static BYTES: AtomicU64 = AtomicU64::new(0);

/// Record an allocation at its owner once, including any unused pool capacity.
pub fn record(device: &ash::Device, memory: vk::DeviceMemory, size: u64) {
    let mut owned = OWNED.lock().unwrap_or_else(|e| e.into_inner());
    if owned.insert((device.handle(), memory), size).is_some() {
        // Stop reporting if the lifetime hooks ever missed a release.
        BYTES.store(u64::MAX, Ordering::Relaxed);
    } else {
        // Writers hold OWNED. Only the snapshot reader is lock-free.
        let total = BYTES.load(Ordering::Relaxed);
        BYTES.store(total.saturating_add(size), Ordering::Relaxed);
    }
}

/// Detach before vkFreeMemory so another thread can immediately reuse the handle.
pub fn release(device: &ash::Device, memory: vk::DeviceMemory) {
    let mut owned = OWNED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(size) = owned.remove(&(device.handle(), memory)) {
        let total = BYTES.load(Ordering::Relaxed);
        if total != u64::MAX {
            BYTES.store(
                total.checked_sub(size).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
    }
}

/// The reader never takes a lock or calls Vulkan.
pub fn snapshot() -> Option<u64> {
    let value = BYTES.load(Ordering::Relaxed);
    (value != u64::MAX).then_some(value)
}
