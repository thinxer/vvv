//! Unified-memory Apple PVG worker and offline replay runner.
mod abi;
mod blit;
mod check;
mod color;
mod daemon;
mod fixture;
mod gpu;
mod live;
mod memory;
mod replay;
mod report;

pub use daemon::run;
pub use replay::replay_cli;

fn trace() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("VVV_C1_TRACE").is_some())
}
