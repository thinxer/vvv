use std::{
    env,
    error::Error,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

fn main() -> Result<(), Box<dyn Error>> {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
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
    vvv_bridge::run(&session_dir, shm, &STOP)
}
