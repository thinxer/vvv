//! Rootless per-session VM manager, `systemd --user` integration, and `vvv-vnc` / `vvv-rdp` supervisor.
pub mod control;
pub mod cpio;
pub mod provision;
pub mod spec;
pub mod supervisor;
pub mod systemd;

pub use control::{
    ControlCommand, ControlReply, SessionSummary, StreamerAction, StreamerName, list_sessions,
    remove_session, send_control,
};
pub use provision::{find_workspace, session_dir_for, validate_session_name};
pub use spec::{
    AutoBool, DiskSpec, NetSpec, ProfileKind, RdpSpec, SessionSpec, StreamerSelection, VncSpec,
};
pub use supervisor::run_supervisor;
pub use systemd::{
    cleanup_session_unit, disable_session_service, enable_session_service, is_linger_enabled,
    reboot_session, start_session_service, stop_session, unit_name, unit_state_summary,
};
