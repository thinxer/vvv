//! Guest daemon bridging `/dev/xnu-fb` + `/dev/input/event*` to `virtio-gpu` KMS + `/dev/xnu-input`.

mod drm;
mod evdev;

use std::env;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

static SHUTDOWN_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    SHUTDOWN_FLAG.store(true, Ordering::Relaxed);
}

struct Config {
    fb_dev: String,
    input_dev: String,
    drm_dev: String,
    fps: u32,
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config {
        fb_dev: "/dev/xnu-fb".to_owned(),
        input_dev: "/dev/xnu-input".to_owned(),
        drm_dev: "/dev/dri/card0".to_owned(),
        fps: 60,
    };
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fb-dev" => cfg.fb_dev = args.next().ok_or("missing --fb-dev value")?,
            "--input-dev" => cfg.input_dev = args.next().ok_or("missing --input-dev value")?,
            "--drm-dev" => cfg.drm_dev = args.next().ok_or("missing --drm-dev value")?,
            "--fps" => {
                let raw = args.next().ok_or("missing --fps value")?;
                cfg.fps = raw
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --fps value: {raw}"))?;
                if cfg.fps == 0 || cfg.fps > 240 {
                    return Err("--fps must be between 1 and 240".to_owned());
                }
            }
            "-h" | "--help" => {
                println!(
                    "Usage: vvv-xnu-presenter [--fb-dev PATH] [--input-dev PATH] [--drm-dev PATH] [--fps HZ]"
                );
                process::exit(0);
            }
            other => return Err(format!("unknown option: {other}")),
        }
    }
    Ok(cfg)
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("xnu-presenter: {e}");
            process::exit(2);
        }
    };

    unsafe {
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
    }

    let input_dev = cfg.input_dev.clone();
    let input_thread = thread::spawn(move || {
        evdev::run_input_loop(&input_dev, &SHUTDOWN_FLAG);
    });

    drm::run_presenter_loop(&cfg.fb_dev, &cfg.drm_dev, cfg.fps, &SHUTDOWN_FLAG);
    SHUTDOWN_FLAG.store(true, Ordering::Relaxed);
    let _ = input_thread.join();
}
