//! Standalone RDP streamer/server connected directly to `vvv-bridge`.
use crate::{
    Encoder, RdpEvent, Receiver,
    input::{Input, InputDevice as RdpInputDevice},
};
use anyhow::{Context, Result, ensure};
use clap::Parser;
use cuda_scanout::buffer::DmabufBuffer;
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use vvv_bridge_client::{
    Capture, DesktopOutput, GuestDisplay, InputDevice as BridgeInputDevice, InputSender, Screen,
    ViewerSeat, VirtioInput, VirtioInputEvent, start_view_updates,
};
use vvv_desktop::CursorImage;

pub const DEFAULT_RDP_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 3389));

#[derive(Clone, Debug, Parser)]
#[command(group(clap::ArgGroup::new("source").required(true).args(["socket", "mux"])))]
pub struct RdpConfig {
    /// Unix socket (`streamer.sock`) hosted by `vvv-bridge`.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Browse running guests in this workspace. Triple-tap Esc to switch.
    #[arg(long, conflicts_with = "shm")]
    pub mux: bool,
    /// Expose the mux development login (user / pass) beyond loopback.
    #[arg(long, conflicts_with = "socket")]
    pub dev_login: bool,
    /// Use CPU-copied SHM scanouts via `vvv-bridge` instead of zero-copy GPU DMA-BUF capture.
    #[arg(long)]
    pub shm: bool,
    /// Force ClearCodec software encoding even when GPU DMA-BUFs are active.
    #[arg(long)]
    pub software: bool,
    /// Maximum guest refresh rate in Hz negotiated with viewers.
    #[arg(long, default_value_t = vvv_desktop::MAX_REFRESH_HZ, value_parser = clap::value_parser!(u32).range(24..=120))]
    pub max_fps: u32,
    /// Enable experimental two-picture RDP AVC444/AVC444v2.
    #[arg(long)]
    pub rdp_444: bool,
    #[arg(long, default_value_t = DEFAULT_RDP_LISTEN)]
    pub listen: SocketAddr,
}

impl RdpConfig {
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket: Some(socket),
            mux: false,
            dev_login: false,
            shm: false,
            software: false,
            max_fps: vvv_desktop::MAX_REFRESH_HZ,
            rdp_444: false,
            listen: DEFAULT_RDP_LISTEN,
        }
    }

    pub fn encoder(&self) -> Encoder {
        if self.shm || self.software {
            Encoder::ClearCodec
        } else if self.rdp_444 {
            Encoder::Nvenc444(vvv_desktop::DEFAULT_AVG_BITRATE)
        } else {
            Encoder::Nvenc(vvv_desktop::DEFAULT_AVG_BITRATE)
        }
    }
}

struct Device(Arc<VirtioInput>);

impl RdpInputDevice for Device {
    fn send(&mut self, events: &[(u16, u16, i32)]) {
        let virtio_events: Vec<_> = events
            .iter()
            .map(|&(kind, code, value)| VirtioInputEvent::new(kind, code, value))
            .collect();
        if let Err(e) = self.0.report_events(&virtio_events) {
            tracing::warn!("virtio report: {e}");
        }
    }
}

struct RdpOutput(Arc<Receiver>);

impl DesktopOutput for RdpOutput {
    fn publish_frame(&self, buffer: &Arc<DmabufBuffer>) {
        self.0.shared_gpu_frame(buffer.clone());
    }

    fn publish_cursor(&self, cursor: Option<&CursorImage>) {
        self.0.cursor(cursor);
    }

    fn refresh_views(&self) {
        self.0.refresh_views();
    }

    fn set_refresh_hz(&self, hz: u32) {
        self.0.set_refresh_hz(hz);
    }
}

fn event_handler(
    screen: Arc<Screen>,
    bridge: InputSender,
    display: Arc<GuestDisplay>,
    controls: Option<Arc<vvv_mux::Controls>>,
) -> crate::EventHandler {
    let keyboard = Arc::new(VirtioInput::new(
        bridge.clone(),
        BridgeInputDevice::Keyboard,
    ));
    let tablet = Arc::new(VirtioInput::new(bridge.clone(), BridgeInputDevice::Tablet));
    let mouse = Arc::new(VirtioInput::new(bridge.clone(), BridgeInputDevice::Mouse));
    let desktop = screen.clone();
    let pointer_bridge = bridge;
    let input = Mutex::new(
        Input::from_devices(Box::new(Device(keyboard)), Box::new(Device(tablet)))
            .with_mouse(Box::new(Device(mouse))),
    );
    Arc::new(move |event| match event {
        RdpEvent::Resize(layout) => {
            let (w, h) = layout.backing;
            if vvv_desktop::is_valid_display_size(w.into(), h.into()) {
                let layout = layout.with_refresh_hz(display.default_rdp_refresh_hz());
                let result = match &controls {
                    Some(m) => match m.layout(layout) {
                        Some(l) => display.replay_layout(l),
                        None => return,
                    },
                    None => display.apply_layout(layout),
                };
                if let Err(e) = result {
                    tracing::warn!("RDP resize: {e:#}");
                }
            }
        }
        event => {
            let mut input = input.lock().unwrap();
            if let Some(pos) = *desktop.pointer_position.lock().unwrap() {
                input.position = pos;
            }
            let moved = matches!(event, RdpEvent::Move { .. } | RdpEvent::Relative { .. });
            if controls.is_some() {
                let Some(view) = desktop.viewport() else {
                    if matches!(event, RdpEvent::Reset) {
                        input.event(event);
                    }
                    return;
                };
                if !input.viewport_event(view, event) {
                    return;
                }
            } else {
                let (w, h) = desktop.size_or_configured();
                input.size = (w.into(), h.into());
                input.event(event);
            }
            if moved {
                desktop.set_pointer_local(input.position, &pointer_bridge);
            }
        }
    })
}

fn mux_peer(
    mux: Arc<vvv_mux::Mux>,
    sessions: crate::reconnect::SharedSessions,
) -> Result<crate::Peer> {
    let desktop = Arc::new(vvv_mux::Desktop::new(mux));
    let receiver = Arc::new(Receiver::channels());
    let output: Arc<dyn DesktopOutput> = Arc::new(RdpOutput(receiver.clone()));
    desktop.screen.attach_output(output.clone())?;
    Ok(crate::Peer {
        frames: receiver.frames.subscribe(),
        cursor: receiver.cursor.subscribe(),
        handler: event_handler(
            desktop.screen.clone(),
            desktop.input.clone(),
            desktop.display.clone(),
            Some(desktop.controls.clone()),
        ),
        refresh_hz: receiver.refresh_hz.clone(),
        audio: desktop.screen.audio.clone(),
        seat: Some(desktop.seat.clone()),
        mux: Some((desktop, sessions)),
        _output: Some(output),
    })
}

async fn serve_mux(args: RdpConfig, shutdown: impl std::future::Future<Output = ()>) -> Result<()> {
    ensure!(
        args.socket.is_none() && !args.shm,
        "mux uses per-guest capture settings"
    );
    let mux = vvv_mux::Mux::from_workspace(args.listen, args.dev_login, args.max_fps)?;
    let listener = std::net::TcpListener::bind(args.listen)?;
    listener.set_nonblocking(true)?;
    let tls = crate::tls::build_tls_acceptor()?;
    tracing::info!(listen=%args.listen,"RDP mux listening");
    vvv_mux::notify_listening(listener.local_addr()?);
    let mut config = rdp_server::ServerConfig::new(tls);
    config.check_login =
        Some(|user, password| user == vvv_mux::DEV_USER && password == vvv_mux::DEV_PASSWORD);
    let sessions = Arc::default();
    crate::accept_loop(
        listener,
        config,
        true,
        args.encoder(),
        shutdown,
        false,
        move || mux_peer(mux.clone(), Arc::clone(&sessions)),
    )
    .await
}

pub async fn serve(args: RdpConfig, shutdown: impl std::future::Future<Output = ()>) -> Result<()> {
    if args.mux {
        return serve_mux(args, shutdown).await;
    }
    ensure!(!args.dev_login, "--dev-login requires --mux");
    let socket = args
        .socket
        .as_ref()
        .context("supply --socket PATH or --mux")?;
    let screen = Arc::new(Screen::default());
    let bridge = InputSender::new();
    let seat = Arc::new(ViewerSeat::default());
    start_view_updates(&screen, &seat)?;
    let (_capture, mut capture_end) = Capture::start(
        socket.clone(),
        args.shm,
        screen.clone(),
        bridge.clone(),
        seat.clone(),
    )?;
    let display = Arc::new(GuestDisplay::new(
        screen.clone(),
        bridge.clone(),
        args.max_fps,
    ));
    let addr = args.listen;
    let encoder = args.encoder();
    let tls = crate::tls::build_tls_acceptor()?;
    let mut receiver = crate::start_on_with_audio(
        addr,
        tls,
        event_handler(screen.clone(), bridge, display, None),
        true,
        encoder,
        Some(seat),
        screen.audio.clone(),
    )?;
    let stop = receiver.stop.take();
    let receiver = Arc::new(receiver);
    let output: Arc<dyn DesktopOutput> = Arc::new(RdpOutput(receiver.clone()));
    screen.attach_output(output.clone())?;
    tracing::info!(
        listen = %addr,
        socket = %socket.display(),
        ?encoder,
        "shared desktop RDP listener ready"
    );
    let res = tokio::select! {
        _ = shutdown => {
            if let Some(stop) = stop {
                let _ = stop.send(());
            }
            receiver.finished().await
        },
        result = &mut capture_end => Err(anyhow::anyhow!("capture ended: {result:?}")),
        result = receiver.finished() => result.and_then(|()| anyhow::bail!("RDP listener stopped unexpectedly")),
    };
    drop(output);
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mux_and_single_guest_are_exclusive() {
        let mux = RdpConfig::try_parse_from(["vvv-rdp", "--mux"]).unwrap();
        assert!(mux.mux && mux.socket.is_none());
        assert!(RdpConfig::try_parse_from(["vvv-rdp"]).is_err());
        assert!(RdpConfig::try_parse_from(["vvv-rdp", "--mux", "--socket", "x"]).is_err());
        assert!(RdpConfig::try_parse_from(["vvv-rdp", "--socket", "x", "--dev-login"]).is_err());
        assert!(RdpConfig::try_parse_from(["vvv-rdp", "--mux", "--shm"]).is_err());
    }

    #[test]
    fn rdp_defaults_to_nvenc_and_falls_back_in_shm_or_software_mode() {
        let cli = RdpConfig::try_parse_from(["vvv-rdp", "--socket", "streamer.sock"]).unwrap();
        let sdk = RdpConfig::new("streamer.sock".into());
        assert!(!cli.mux && !sdk.mux);
        assert_eq!(cli.socket, sdk.socket);
        assert_eq!(cli.listen, sdk.listen);
        assert_eq!(cli.max_fps, sdk.max_fps);
        assert_eq!(
            cli.encoder(),
            Encoder::Nvenc(vvv_desktop::DEFAULT_AVG_BITRATE)
        );

        let mut rdp444 = RdpConfig::new("streamer.sock".into());
        rdp444.rdp_444 = true;
        assert_eq!(
            rdp444.encoder(),
            Encoder::Nvenc444(vvv_desktop::DEFAULT_AVG_BITRATE)
        );

        let mut shm = RdpConfig::new("streamer.sock".into());
        shm.shm = true;
        assert_eq!(shm.encoder(), Encoder::ClearCodec);
    }
}
