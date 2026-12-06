//! Rootless VMM and streamer supervisor library entry points.
pub use vvv_vmm::{
    AutoBool, ControlCommand, ControlReply, DiskSpec, NetSpec, ProfileKind, RdpSpec, SessionSpec,
    SessionSummary, StreamerAction, StreamerName, StreamerSelection, VncSpec, find_workspace,
    list_sessions, remove_session, run_supervisor, send_control, session_dir_for,
    validate_session_name,
};
