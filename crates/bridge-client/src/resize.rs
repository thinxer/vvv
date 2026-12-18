use crate::{InputSender, Screen};
use anyhow::{Context, Result};
use std::sync::{Arc, Mutex, atomic::Ordering};

#[derive(Default)]
pub(crate) struct Handoff {
    pub(crate) active: Option<u32>,
}

impl Handoff {
    pub(crate) fn accepts(&self, id: u32) -> bool {
        self.active.is_none_or(|active| active == id)
    }
}

pub struct GuestDisplay {
    pub screen: Arc<Screen>,
    bridge: InputSender,
    mode: Mutex<(u32, u32)>,
    max_fps: u32,
}

impl GuestDisplay {
    pub fn new(screen: Arc<Screen>, bridge: InputSender, max_fps: u32) -> Self {
        let seeded = screen.display_dpi.load(Ordering::Acquire);
        let dpi = if (48..=768).contains(&seeded) {
            seeded
        } else {
            96
        };
        let refresh_hz = screen.refresh_hz();
        let max_fps = max_fps.clamp(vvv_desktop::MIN_REFRESH_HZ, vvv_desktop::MAX_REFRESH_HZ);
        tracing::info!(
            dpi,
            refresh_hz,
            max_fps,
            "synced guest display mode from bridge"
        );
        Self {
            screen,
            bridge,
            mode: Mutex::new((dpi, refresh_hz)),
            max_fps,
        }
    }

    pub fn max_fps(&self) -> u32 {
        self.max_fps
    }

    pub fn default_rdp_refresh_hz(&self) -> u32 {
        vvv_desktop::DEFAULT_REFRESH_HZ.min(self.max_fps)
    }

    /// Skip cursor updates while a monitor handoff is in progress.
    pub fn cursor_scale_eighths(&self) -> Option<u16> {
        self.mode
            .try_lock()
            .ok()
            .map(|mode| ((mode.0 + 6) / 12).clamp(8, 32) as u16)
    }

    fn layout_dpi(layout: vvv_desktop::DisplayLayout) -> u32 {
        let scale = f64::from(layout.backing.0) / f64::from(layout.logical.0);
        (96.0 * scale.clamp(1.0, 4.0)).round() as u32
    }

    /// Send the initial mode even when the previous source had identical
    /// dimensions. Do not block the switcher waiting for a guest hotplug.
    pub fn replay_layout(&self, layout: vvv_desktop::DisplayLayout) -> Result<()> {
        let (w, h) = layout.backing;
        let dpi = Self::layout_dpi(layout);
        let hz = layout.refresh_hz.min(self.max_fps);
        self.bridge.resize(w.into(), h.into(), dpi, hz)?;
        *self.mode.lock().unwrap() = (dpi, hz);
        Ok(())
    }

    pub fn apply_layout(&self, layout: vvv_desktop::DisplayLayout) -> Result<()> {
        let (w, h) = layout.backing;
        self.resize(
            w.into(),
            h.into(),
            Self::layout_dpi(layout),
            layout.refresh_hz,
        )
    }

    pub fn resize(&self, w: u32, h: u32, dpi: u32, refresh_hz: u32) -> Result<()> {
        let refresh_hz = refresh_hz.clamp(vvv_desktop::MIN_REFRESH_HZ, self.max_fps);
        let mut active = self.mode.lock().unwrap();
        let target = (w as u16, h as u16);
        if self.screen.size() == target
            && *active == (dpi, refresh_hz)
            && self.screen.refresh_hz() == refresh_hz
        {
            return Ok(());
        }
        self.bridge
            .resize(w, h, dpi, refresh_hz)
            .context("failed to send resize to bridge")?;
        if self.screen.size() != target {
            let state = self.screen.displays.lock().unwrap();
            let _guard = self
                .screen
                .display_changed
                .wait_timeout_while(state, std::time::Duration::from_secs(4), |_| {
                    self.screen.size() != target
                })
                .unwrap()
                .0;
            if self.screen.size() != target {
                anyhow::bail!("guest did not present {w}x{h}");
            }
        }
        *active = (dpi, refresh_hz);
        self.screen.set_refresh_hz(refresh_hz);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cuda_scanout::buffer::DmabufBuffer;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    #[test]
    fn refresh_only_resize_updates_rate_without_waiting_and_clamps_to_max_fps() -> Result<()> {
        let screen = Arc::new(Screen::default());
        screen.publish(
            DmabufBuffer::from_bgrx(1280, 720, vec![0; 1280 * 720 * 4])?,
            Duration::ZERO,
        );
        let (tx, mut rx) = UnixStream::pair()?;
        rx.set_read_timeout(Some(Duration::from_secs(1)))?;
        let bridge = InputSender::new();
        bridge.attach(tx);
        let display = GuestDisplay::new(screen.clone(), bridge, 90);

        let layout = vvv_desktop::DisplayLayout::from_rdp((1280, 720), None).with_refresh_hz(120);
        display.apply_layout(layout)?;
        assert_eq!(screen.refresh_hz(), 90);

        let mut buf = [0u8; vvv_bridge_proto::protocol::HEADER_LEN + 16];
        rx.read_exact(&mut buf)?;
        let (tag, flags, len) =
            vvv_bridge_proto::protocol::decode_header(buf[..8].try_into().unwrap())?;
        assert_eq!(
            (tag, flags, len),
            (vvv_bridge_proto::protocol::TAG_RESIZE, 0, 16)
        );
        let payload = &buf[vvv_bridge_proto::protocol::HEADER_LEN..];
        let decoded = (
            vvv_bridge_proto::protocol::decode_u32(&payload[0..4]),
            vvv_bridge_proto::protocol::decode_u32(&payload[4..8]),
            vvv_bridge_proto::protocol::decode_u32(&payload[8..12]),
            vvv_bridge_proto::protocol::decode_u32(&payload[12..16]),
        );
        assert_eq!(decoded, (1280, 720, 96, 90));

        // Simulate bridge dropping refresh rate while idle (--idle-refresh-hz 30)
        // and a viewer reconnecting with the same dimensions and 90 Hz.
        screen.set_refresh_hz(30);
        display.apply_layout(layout)?;
        assert_eq!(screen.refresh_hz(), 90);
        rx.read_exact(&mut buf)?;
        let payload = &buf[vvv_bridge_proto::protocol::HEADER_LEN..];
        let reconnected = (
            vvv_bridge_proto::protocol::decode_u32(&payload[0..4]),
            vvv_bridge_proto::protocol::decode_u32(&payload[4..8]),
            vvv_bridge_proto::protocol::decode_u32(&payload[8..12]),
            vvv_bridge_proto::protocol::decode_u32(&payload[12..16]),
        );
        assert_eq!(reconnected, (1280, 720, 96, 90));

        display.apply_layout(layout)?;
        rx.set_nonblocking(true)?;
        let mut extra = [0u8; 1];
        assert!(rx.read(&mut extra).is_err());

        assert_eq!(display.default_rdp_refresh_hz(), 60);
        let capped = GuestDisplay::new(screen, InputSender::new(), 48);
        assert_eq!(capped.default_rdp_refresh_hz(), 48);
        assert_eq!(
            (
                u32::from(vvv_desktop::MIN_DISPLAY_WIDTH),
                u32::from(vvv_desktop::MAX_DISPLAY_WIDTH),
                u32::from(vvv_desktop::MIN_DISPLAY_HEIGHT),
                u32::from(vvv_desktop::MAX_DISPLAY_HEIGHT),
            ),
            (
                vvv_bridge_proto::protocol::MIN_DISPLAY_WIDTH,
                vvv_bridge_proto::protocol::MAX_DISPLAY_WIDTH,
                vvv_bridge_proto::protocol::MIN_DISPLAY_HEIGHT,
                vvv_bridge_proto::protocol::MAX_DISPLAY_HEIGHT,
            )
        );
        Ok(())
    }
}
