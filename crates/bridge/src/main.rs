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
    let mut net_enabled = false;
    let mut tcp_ports: Option<String> = None;
    let mut udp_ports: Option<String> = None;
    let mut net_mac: Option<[u8; 6]> = None;
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--shm" {
            shm = true;
        } else if arg == "--net" {
            net_enabled = true;
        } else if arg == "--net-tcp-ports" {
            let raw = args
                .next()
                .ok_or("missing port spec for --net-tcp-ports")?
                .into_string()
                .map_err(|_| "invalid UTF-8 for --net-tcp-ports")?;
            net_enabled = true;
            tcp_ports = Some(raw);
        } else if arg == "--net-udp-ports" {
            let raw = args
                .next()
                .ok_or("missing port spec for --net-udp-ports")?
                .into_string()
                .map_err(|_| "invalid UTF-8 for --net-udp-ports")?;
            net_enabled = true;
            udp_ports = Some(raw);
        } else if arg == "--net-mac" {
            let raw = args
                .next()
                .ok_or("missing MAC address for --net-mac")?
                .into_string()
                .map_err(|_| "invalid UTF-8 for --net-mac")?;
            net_mac = Some(vhost_gpu::parse_mac(&raw)?);
        } else if session_dir.is_none() {
            session_dir = Some(PathBuf::from(arg));
        } else {
            return Err(
                "usage: vvv-bridge SESSION_DIR [--shm] [--net] [--net-tcp-ports SPEC] [--net-udp-ports SPEC] [--net-mac MAC]"
                    .into(),
            );
        }
    }
    let session_dir = session_dir.ok_or(
        "usage: vvv-bridge SESSION_DIR [--shm] [--net] [--net-tcp-ports SPEC] [--net-udp-ports SPEC] [--net-mac MAC]",
    )?;
    if net_mac.is_some() && !net_enabled {
        return Err("--net-mac requires --net".into());
    }
    let net = net_enabled.then_some(vvv_bridge::NetBridgeConfig {
        tcp_ports,
        udp_ports,
        mac: net_mac,
    });
    vvv_bridge::run_with_options(&session_dir, shm, net, &STOP, &POWER_BUTTON)
}
