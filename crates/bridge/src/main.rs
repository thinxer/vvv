use std::{
    env,
    error::Error,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

static STOP: AtomicBool = AtomicBool::new(false);
static POWER_BUTTON: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

extern "C" fn handle_power_button(_sig: libc::c_int) {
    POWER_BUTTON.store(true, Ordering::Release);
}

fn main() -> Result<(), Box<dyn Error>> {
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--venus-worker")) {
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        venus_renderer::run_worker_from_inherited_fds(
            venus_renderer::WORKER_CTRL_FD,
            venus_renderer::WORKER_FENCE_FD,
        )?;
        return Ok(());
    }
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        // Preserve inherited SIG_IGN on SIGINT when backgrounded under start-session.sh
        // so interactive Ctrl-C triggers two-phase shutdown instead of killing vvv-bridge early.
        let prev_int = libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        if prev_int == libc::SIG_IGN {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
        }
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGUSR1, handle_power_button as *const () as libc::sighandler_t);
    }
    let mut session_dir: Option<PathBuf> = None;
    let mut shm = false;
    for arg in env::args_os().skip(1) {
        if arg == "--shm" {
            shm = true;
        } else if session_dir.is_none() {
            session_dir = Some(PathBuf::from(arg));
        } else {
            return Err("usage: vvv-bridge SESSION_DIR [--shm]".into());
        }
    }
    let session_dir = session_dir.ok_or("usage: vvv-bridge SESSION_DIR [--shm]")?;
    vvv_bridge::run_with_power_button(&session_dir, shm, &STOP, &POWER_BUTTON)
}
