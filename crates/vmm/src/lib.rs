//! Rootless per-session VMM provisioner, `crosvm` controller, and `vvv-vnc` / `vvv-rdp` supervisor.
pub mod control;
pub mod cpio;
pub mod provision;
pub mod spec;
pub mod supervisor;

pub use control::{
    ControlCommand, ControlReply, SessionSummary, StreamerAction, StreamerName, list_sessions,
    remove_session, send_control,
};
pub use provision::{find_workspace, session_dir_for, validate_session_name};
pub use spec::{
    AutoBool, DiskSpec, NetSpec, ProfileKind, RdpSpec, SessionSpec, StreamerSelection, VncSpec,
};
pub use supervisor::run_supervisor;
