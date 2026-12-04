use clap::Parser;
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::PathBuf,
};

const DEFAULT_LISTEN: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5990));
const DEFAULT_MEDIA_PORT: u16 = 5992;
#[cfg(feature = "combined")]
const DEFAULT_RDP_PORT: u16 = 3389;

#[derive(Parser)]
pub struct ServerConfig {
    /// Unix socket (`streamer.sock`) hosted by `vvv-bridge`.
    #[arg(long)]
    pub socket: PathBuf,
    /// Use CPU-copied SHM scanouts via `vvv-bridge` instead of zero-copy GPU DMA-BUF capture.
    #[arg(long)]
    pub shm: bool,
    /// Average NVENC video bitrate in bits per second per stream.
    #[arg(long, default_value_t = vvv_desktop::DEFAULT_AVG_BITRATE)]
    pub avg_bitrate: std::num::NonZeroU32,
    /// Maximum guest refresh rate in Hz negotiated with viewers.
    #[arg(long, default_value_t = vvv_desktop::MAX_REFRESH_HZ, value_parser = clap::value_parser!(u32).range(24..=120))]
    pub max_fps: u32,
    /// Use HEVC Range Extensions for an Apple HP viewer that can decode 4:4:4.
    #[arg(long)]
    pub apple_444: bool,
    /// Offer 10-bit P3/PQ video to Apple viewers requesting an HDR display mode.
    #[arg(long)]
    pub apple_hdr: bool,
    /// SRP verifier created with vvv-combined set-password.
    #[arg(long, conflicts_with = "dev_login")]
    pub srp_file: Option<PathBuf>,
    /// Development receiver: accept fixed credentials (`user` / `pass`) via Apple SRP (36) or DH (30).
    #[arg(long)]
    pub dev_login: bool,
    #[arg(long, default_value_t = DEFAULT_LISTEN)]
    pub listen: SocketAddr,
    #[arg(long, default_value_t = DEFAULT_MEDIA_PORT)]
    pub media_port: u16,
    /// Enable experimental two-picture RDP AVC444/AVC444v2 (currently broken on macOS Windows App with 0x200d).
    #[cfg(feature = "combined")]
    #[arg(long)]
    pub rdp_444: bool,
    #[cfg(feature = "combined")]
    #[arg(long, default_value_t = DEFAULT_RDP_PORT)]
    pub rdp_port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Protocol {
    Apple,
    #[cfg(feature = "combined")]
    Rdp,
    #[cfg(feature = "combined")]
    Both,
}

impl ServerConfig {
    /// Construct an embedded receiver with the same defaults as the CLI.
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            shm: false,
            apple_444: false,
            apple_hdr: false,
            avg_bitrate: vvv_desktop::DEFAULT_AVG_BITRATE,
            max_fps: vvv_desktop::MAX_REFRESH_HZ,
            srp_file: None,
            dev_login: false,
            listen: DEFAULT_LISTEN,
            media_port: DEFAULT_MEDIA_PORT,
            #[cfg(feature = "combined")]
            rdp_444: false,
            #[cfg(feature = "combined")]
            rdp_port: DEFAULT_RDP_PORT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sdk_and_command_line_share_listener_defaults() {
        let cli = ServerConfig::try_parse_from(["vvv-combined", "--socket", "frame.sock"]).unwrap();
        let sdk = ServerConfig::new("frame.sock".into());
        assert_eq!(cli.listen, sdk.listen);
        assert_eq!(cli.media_port, sdk.media_port);
        assert_eq!(cli.avg_bitrate, sdk.avg_bitrate);
        assert_eq!(cli.max_fps, sdk.max_fps);
        #[cfg(feature = "combined")]
        {
            assert_eq!(cli.rdp_444, sdk.rdp_444);
            assert!(!cli.rdp_444);
            assert_eq!(cli.rdp_port, sdk.rdp_port);
        }
    }
}
