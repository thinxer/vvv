mod audio;
mod core;
mod daemon;
mod scanout;
mod virtio;

use std::{
    env,
    error::Error,
    os::{
        fd::{FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    path::PathBuf,
    process::Command,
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

const USAGE: &str =
    "usage: vvv-bridge SESSION_DIR [--persistent] [--idle-refresh-hz HZ] [--ready-fd FD]";

fn main() -> Result<(), Box<dyn Error>> {
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--venus-worker")) {
        let gpu_exe = env::current_exe()?.with_file_name("vvv-gpu");
        return Err(Command::new(gpu_exe).arg("--venus-worker").exec().into());
    }
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let prev_int = libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        if prev_int == libc::SIG_IGN {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
        }
        libc::signal(
            libc::SIGTERM,
            handle_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGUSR1,
            handle_power_button as *const () as libc::sighandler_t,
        );
    }
    let mut session_dir: Option<PathBuf> = None;
    let mut persistent = false;
    let mut idle_refresh_hz: Option<u32> = None;
    let mut ready_fd: Option<OwnedFd> = None;
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--shm" {
            // Accepted for CLI compatibility; SHM vs DMA-BUF selection now lives in `vvv-gpu`.
        } else if arg == "--persistent" {
            persistent = true;
        } else if arg == "--idle-refresh-hz" {
            let val_str = args.next().ok_or(USAGE)?;
            let hz: u32 = val_str.to_str().ok_or(USAGE)?.parse().map_err(|_| USAGE)?;
            if hz == 0 {
                return Err(USAGE.into());
            }
            idle_refresh_hz = Some(hz);
        } else if arg == "--vram-mib" {
            let val_str = args.next().ok_or(USAGE)?;
            let _: u32 = val_str
                .to_str()
                .ok_or(USAGE)?
                .parse()
                .map_err(|_| USAGE)?;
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
        persistent,
        idle_refresh_hz,
        ready_fd,
        &STOP,
        &POWER_BUTTON,
    )
}
