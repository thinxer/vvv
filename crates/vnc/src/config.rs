use clap::Parser;
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::PathBuf,
};

pub const DEFAULT_VNC_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5990));
pub const DEFAULT_MEDIA_PORT: u16 = 5992;

#[derive(Clone, Debug, Parser)]
#[command(group(clap::ArgGroup::new("source").required(true).args(["socket", "mux"])))]
pub struct VncConfig {
    /// Unix socket (`streamer.sock`) hosted by `vvv-bridge`.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Browse running guests in this workspace. Triple-tap Esc to switch.
    #[arg(long, conflicts_with_all = ["shm", "srp_file"])]
    pub mux: bool,
    /// Use CPU-copied SHM scanouts via `vvv-bridge` instead of zero-copy GPU DMA-BUF capture.
    #[arg(long)]
    pub shm: bool,
    /// Maximum guest refresh rate in Hz negotiated with viewers.
    #[arg(long, default_value_t = vvv_desktop::MAX_REFRESH_HZ, value_parser = clap::value_parser!(u32).range(24..=120))]
    pub max_fps: u32,
    /// Force HEVC 4:2:0 for Apple HP viewers instead of the default 4:4:4.
    #[arg(long)]
    pub apple_420: bool,
    /// Offer 10-bit P3/PQ video to Apple viewers requesting an HDR display mode.
    #[arg(long)]
    pub apple_hdr: bool,
    /// SRP verifier file created with `vvv set-password` or `vvv-vnc set-password`.
    #[arg(long, conflicts_with = "dev_login")]
    pub srp_file: Option<PathBuf>,
    /// Accept user / pass via SRP (36) or DH (30). Automatic for --mux on loopback.
    #[arg(long)]
    pub dev_login: bool,
    #[arg(long, default_value_t = DEFAULT_VNC_LISTEN)]
    pub listen: SocketAddr,
    #[arg(long, default_value_t = DEFAULT_MEDIA_PORT)]
    pub media_port: u16,
}

impl VncConfig {
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket: Some(socket),
            mux: false,
            shm: false,
            max_fps: vvv_desktop::MAX_REFRESH_HZ,
            apple_420: false,
            apple_hdr: false,
            srp_file: None,
            dev_login: false,
            listen: DEFAULT_VNC_LISTEN,
            media_port: DEFAULT_MEDIA_PORT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mux_and_single_guest_are_exclusive() {
        let mux = VncConfig::try_parse_from(["vvv-vnc", "--mux"]).unwrap();
        assert!(mux.mux && mux.socket.is_none());
        assert!(VncConfig::try_parse_from(["vvv-vnc"]).is_err());
        assert!(VncConfig::try_parse_from(["vvv-vnc", "--mux", "--socket", "x"]).is_err());
        assert!(VncConfig::try_parse_from(["vvv-vnc", "--mux", "--srp-file", "x"]).is_err());
        assert!(VncConfig::try_parse_from(["vvv-vnc", "--mux", "--shm"]).is_err());
    }

    #[test]
    fn sdk_and_command_line_share_listener_defaults() {
        let cli = VncConfig::try_parse_from(["vvv-vnc", "--socket", "streamer.sock"]).unwrap();
        let sdk = VncConfig::new("streamer.sock".into());
        assert!(!cli.mux && !sdk.mux);
        assert_eq!(cli.socket, sdk.socket);
        assert_eq!(cli.listen, sdk.listen);
        assert_eq!(cli.media_port, sdk.media_port);
        assert_eq!(cli.max_fps, sdk.max_fps);
        assert_eq!(cli.apple_420, sdk.apple_420);
        assert!(!cli.apple_420);
    }
}
