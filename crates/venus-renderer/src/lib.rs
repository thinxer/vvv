//! Pure-Rust Venus Vulkan renderer implementing `venus_backend::VenusBackend`.

mod backend;
mod context;
pub mod cs;
mod device;
mod device_pool;
pub mod generated;
mod instance;
mod memory;
mod multiprocess;
mod nvidia_quirks;
pub mod object;
mod physical_device;
mod pnext;
mod queue;
mod resources;
mod ring;
mod transport;
mod vram_budget;
mod vulkan;

use std::sync::OnceLock;

pub use backend::RustVenusBackend;
pub use multiprocess::{
    ProcessVenusBackend, WORKER_CTRL_FD, WORKER_FENCE_FD, run_worker_from_inherited_fds,
};
pub use vram_budget::VramBudget;

pub(crate) fn stall_threshold_ms() -> u64 {
    static THRESHOLD: OnceLock<u64> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("VVV_TRACE_STALL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    })
}

pub(crate) fn monotonic_secs() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as f64 + (ts.tv_nsec as f64) * 1e-9
}
