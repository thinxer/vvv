use crate::{Guest, Mux};
use anyhow::{Result, ensure};
use std::{fs, io, net::SocketAddr, os::unix::fs::FileTypeExt, path::Path, sync::Arc};
use vvv::{
    SessionSpec, control::probe_locked_supervisor_pid, find_workspace, provision::sessions_root,
    validate_session_name,
};

impl Mux {
    /// Resolve the workspace once. Scan it only while a viewer is picking a guest.
    pub fn from_workspace(listen: SocketAddr, dev_login: bool, max_fps: u32) -> Result<Arc<Self>> {
        ensure!(
            listen.ip().is_loopback() || dev_login,
            "pass --dev-login to expose all sessions with fixed development credentials beyond loopback"
        );
        let root = sessions_root(&find_workspace()?);
        tracing::warn!(%listen, sessions = %root.display(), "mux development login permits access to all running sessions");
        Ok(Self::new(move || discover(&root, max_fps)))
    }
}

// Avoid serial control.sock status RPCs while polling. The supervisor lock
// distinguishes a running session from stale sockets left after a crash.
fn discover(root: &Path, max_fps: u32) -> Result<Vec<Guest>> {
    let entries = match fs::read_dir(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut guests = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if validate_session_name(&name).is_err() || !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        let socket = dir.join("streamer.sock");
        if !socket
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            continue;
        }
        let Ok(Some(supervisor_pid)) = probe_locked_supervisor_pid(&dir) else {
            continue;
        };
        let spec = SessionSpec::load(&dir.join("session.conf")).ok();
        guests.push(Guest {
            name,
            socket,
            supervisor_pid,
            vmapple: spec.as_ref().map(|s| s.vmapple.is_some()),
            shm: spec.as_ref().is_some_and(|s| s.shm),
            max_fps: spec.map_or(max_fps, |s| s.max_fps.min(max_fps)),
        });
    }
    Ok(guests)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::net::UnixListener, path::PathBuf};

    #[test]
    fn workspace_scan_requires_a_running_supervisor_and_a_bridge() -> Result<()> {
        let root = PathBuf::from(format!("target/mux-discovery-{}", std::process::id()));
        assert!(discover(&root, 120)?.is_empty());
        let dir = root.join("demo");
        fs::create_dir_all(&dir)?;
        let mut lock = fs::File::create(dir.join("supervisor.lock"))?;
        let pid = std::process::id();
        writeln!(lock, "{pid}")?;
        lock.lock()?;
        fs::write(
            dir.join("session.conf"),
            "name = demo\nshm = true\nmax_fps = 60\n",
        )?;
        assert!(discover(&root, 120)?.is_empty());

        let socket = dir.join("streamer.sock");
        let _bridge = UnixListener::bind(&socket)?;
        let guests = discover(&root, 120)?;
        assert_eq!(
            guests,
            [Guest {
                name: "demo".into(),
                socket,
                vmapple: Some(false),
                supervisor_pid: pid as i32,
                shm: true,
                max_fps: 60,
            }]
        );
        assert_eq!(discover(&root, 30)?[0].max_fps, 30);
        drop(lock);
        assert!(discover(&root, 120)?.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn non_loopback_mux_requires_explicit_dev_login() {
        let result = Mux::from_workspace("0.0.0.0:3389".parse().unwrap(), false, 120);
        assert!(result.err().unwrap().to_string().contains("--dev-login"));
    }
}
