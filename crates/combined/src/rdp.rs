use crate::{
    Screen, ServerConfig, desktop::DesktopOutput, resize::GuestDisplay, virtio_input::VirtioInput,
};
use anyhow::Result;
use cuda_scanout::buffer::DmabufBuffer;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use vvv_desktop::CursorImage;
use vvv_rdp::{
    Encoder, RdpEvent, Receiver,
    input::{Input, InputDevice},
};
use vvv_session::ViewerSeat;

struct Device(Arc<VirtioInput>);
impl InputDevice for Device {
    fn send(&mut self, events: &[(u16, u16, i32)]) {
        let virtio_events: Vec<_> = events
            .iter()
            .map(|&(kind, code, value)| vvv_bridge_proto::VirtioInputEvent::new(kind, code, value))
            .collect();
        if let Err(e) = self.0.report_events(&virtio_events) {
            tracing::warn!("virtio report: {e}");
        }
    }
}

impl DesktopOutput for Receiver {
    fn publish_frame(&self, buffer: &Arc<DmabufBuffer>) {
        if buffer.is_gpu() {
            self.shared_gpu_frame(buffer.clone());
        } else {
            let _ = buffer.with_read(|g| {
                self.frame(
                    buffer.width,
                    buffer.height,
                    g.stride as u32,
                    bytes::Bytes::copy_from_slice(g.bytes()),
                )
            });
        }
    }

    fn publish_cursor(&self, cursor: Option<&CursorImage>) {
        self.cursor(cursor);
    }

    fn publish_audio(&self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        self.audio_pcm(sample_rate, channels, pcm);
    }

    fn refresh_views(&self) {
        Receiver::refresh_views(self);
    }

    fn set_refresh_hz(&self, hz: u32) {
        Receiver::set_refresh_hz(self, hz);
    }
}

pub(super) fn start(
    args: &ServerConfig,
    screen: &Arc<Screen>,
    display: Arc<GuestDisplay>,
    keyboard: Arc<VirtioInput>,
    tablet: Arc<VirtioInput>,
    mouse: Arc<VirtioInput>,
    seat: Arc<ViewerSeat>,
    encoder: Encoder,
) -> Result<Arc<Receiver>> {
    let desktop = screen.clone();
    let input = Mutex::new(
        Input::from_devices(Box::new(Device(keyboard)), Box::new(Device(tablet)))
            .with_mouse(Box::new(Device(mouse))),
    );
    let mut addr = args.listen;
    addr.set_port(args.rdp_port);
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
                let (w, h) = desktop.size();
                input.size = (w.into(), h.into());
                if let Some(pos) = *desktop.pointer_position.lock().unwrap() {
                    input.position = pos;
                }
                let moved = matches!(event, RdpEvent::Move { .. } | RdpEvent::Relative { .. });
                input.event(event);
                if moved {
                    desktop.set_pointer(input.position);
                }
            }
        }),
        true,
        encoder,
        Some(seat),
    )?);
    screen.attach_output(receiver.clone())?;
    tracing::info!(%addr, "shared desktop RDP listener ready");
    Ok(receiver)
}
