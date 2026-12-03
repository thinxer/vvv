//! Pure-Rust Venus Vulkan renderer implementing `venus_backend::VenusBackend`.

mod backend;
mod context;
pub mod cs;
mod device;
mod device_pool;
pub mod generated;
mod instance;
mod memory;
mod nvidia_quirks;
pub mod object;
mod physical_device;
mod pnext;
mod queue;
mod resources;
mod ring;
mod transport;
mod vulkan;

pub use backend::RustVenusBackend;
