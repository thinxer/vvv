mod audio;
mod core;
mod daemon;
mod virtio;

use std::{
    env,
    error::Error,
    os::fd::{FromRawFd, OwnedFd, RawFd},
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

const USAGE: &str = "usage: vvv-bridge SESSION_DIR [--vmapple] [--shm] [--persistent] [--vram-mib N] [--ready-fd FD]";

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
        let prev_int = libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        if prev_int == libc::SIG_IGN {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
        }
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGUSR1, handle_power_button as *const () as libc::sighandler_t);
    }
    let mut session_dir: Option<PathBuf> = None;
    let mut apple = false;
    let mut shm = false;
    let mut persistent = false;
    let mut vram_mib: Option<u32> = None;
    let mut ready_fd: Option<OwnedFd> = None;
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--vmapple" {
            apple = true;
        } else if arg == "--shm" {
            shm = true;
        } else if arg == "--persistent" {
            persistent = true;
        } else if arg == "--vram-mib" {
            let val_str = args.next().ok_or(USAGE)?;
            let mib: u32 = val_str
                .to_str()
                .ok_or(USAGE)?
                .parse()
                .map_err(|_| USAGE)?;
            vram_mib = (mib > 0).then_some(mib);
        } else if arg == "--ready-fd" {
            let raw_str = args.next().ok_or(USAGE)?;
            let raw: RawFd = raw_str
                .to_str()
                .ok_or(USAGE)?
                .parse()
                .map_err(|_| USAGE)?;
            if raw < 3 || unsafe { libc::fcntl(raw, libc::F_GETFD) } < 0 {
                return Err(format!("invalid --ready-fd {raw}").into());
            }
            unsafe {
                libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            ready_fd = Some(unsafe { OwnedFd::from_raw_fd(raw) });
        } else if session_dir.is_none() {
            session_dir = Some(PathBuf::from(arg));
        } else {
            return Err(USAGE.into());
        }
    }
    let session_dir = session_dir.ok_or(USAGE)?;
    daemon::run_with_options(
        &session_dir,
        apple,
        shm,
        persistent,
        vram_mib,
        ready_fd,
        &STOP,
        &POWER_BUTTON,
    )
}
