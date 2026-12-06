//! Standalone RDP streamer/server connected directly to `vvv-bridge`.
use anyhow::Result;
use clap::Parser;
use cuda_scanout::buffer::DmabufBuffer;
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};
use vvv_bridge_client::{
    Capture, DesktopOutput, GuestDisplay, Screen, VirtioInput, start_view_updates,
};
use vvv_bridge_proto::{InputDevice as BridgeInputDevice, InputSender, VirtioInputEvent};
use vvv_desktop::CursorImage;
use vvv_rdp::{
    Encoder, RdpEvent, Receiver,
    input::{Input, InputDevice as RdpInputDevice},
};
use vvv_session::ViewerSeat;

pub const DEFAULT_RDP_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 3389));

#[derive(Clone, Debug, Parser)]
pub struct RdpConfig {
    /// Unix socket (`streamer.sock`) hosted by `vvv-bridge`.
    #[arg(long)]
    pub socket: PathBuf,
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
            socket,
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
        if buffer.is_gpu() {
            self.0.shared_gpu_frame(buffer.clone());
        } else {
            let _ = buffer.with_read(|g| {
                self.0.frame(
                    buffer.width,
                    buffer.height,
                    g.stride as u32,
                    bytes::Bytes::copy_from_slice(g.bytes()),
                )
            });
        }
    }

    fn publish_cursor(&self, cursor: Option<&CursorImage>) {
        self.0.cursor(cursor);
    }

    fn publish_audio(&self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        self.0.audio_pcm(sample_rate, channels, pcm);
    }

    fn refresh_views(&self) {
        self.0.refresh_views();
    }

    fn set_refresh_hz(&self, hz: u32) {
        self.0.set_refresh_hz(hz);
    }
}

pub async fn serve(
    args: RdpConfig,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    let screen = Arc::new(Screen::default());
    let bridge = InputSender::new();
    let keyboard = Arc::new(VirtioInput::new(bridge.clone(), BridgeInputDevice::Keyboard));
    let tablet = Arc::new(VirtioInput::new(bridge.clone(), BridgeInputDevice::Tablet));
    let mouse = Arc::new(VirtioInput::new(bridge.clone(), BridgeInputDevice::Mouse));
    let seat = Arc::new(ViewerSeat::default());
    start_view_updates(&screen, &seat)?;
    let (_capture, mut capture_end) = Capture::start(
        args.socket.clone(),
        args.shm,
        screen.clone(),
        bridge.clone(),
        Some(seat.clone()),
    )?;
    let display = Arc::new(GuestDisplay::new(screen.clone(), bridge.clone(), args.max_fps));
    let desktop = screen.clone();
    let pointer_bridge = bridge;
    let input = Mutex::new(
        Input::from_devices(Box::new(Device(keyboard)), Box::new(Device(tablet)))
            .with_mouse(Box::new(Device(mouse))),
    );
    let addr = args.listen;
    let encoder = args.encoder();
    let receiver = Arc::new(vvv_rdp::start_on(
        addr,
        Arc::new(move |event| match event {
            RdpEvent::Resize(layout) => {
                let (w, h) = layout.backing;
                if (320..=7680).contains(&w) && (200..=4320).contains(&h) {
                    let layout = layout.with_refresh_hz(display.default_rdp_refresh_hz());
                    if let Err(e) = display.apply_layout(layout) {
                        tracing::warn!("RDP resize: {e:#}");
                    }
                }
            }
            event => {
                if !matches!(event, RdpEvent::Reset) {
                    *desktop.last_input.lock().unwrap() = Some(Instant::now());
                }
                let mut input = input.lock().unwrap();
                let (w, h) = desktop.size_or_configured();
                input.size = (w.into(), h.into());
                if let Some(pos) = *desktop.pointer_position.lock().unwrap() {
                    input.position = pos;
                }
                let moved = matches!(event, RdpEvent::Move { .. } | RdpEvent::Relative { .. });
                input.event(event);
                if moved {
                    desktop.set_pointer_local(input.position, &pointer_bridge);
                }
            }
        }),
        true,
        encoder,
        Some(seat),
    )?);
    let output: Arc<dyn DesktopOutput> = Arc::new(RdpOutput(receiver.clone()));
    screen.attach_output(output.clone())?;
    tracing::info!(
        listen = %addr,
        socket = %args.socket.display(),
        ?encoder,
        "shared desktop RDP listener ready"
    );
    let res = tokio::select! {
        _ = shutdown => Ok(()),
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
    fn rdp_defaults_to_nvenc_and_falls_back_in_shm_or_software_mode() {
        let cli = RdpConfig::try_parse_from(["vvv-rdp", "--socket", "streamer.sock"]).unwrap();
        let sdk = RdpConfig::new("streamer.sock".into());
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
