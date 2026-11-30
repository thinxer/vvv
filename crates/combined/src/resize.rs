use super::Screen;
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, atomic::Ordering};

#[derive(Default)]
pub(super) struct Handoff {
    pub(super) active: Option<u32>,
    pub(super) pending: Option<(BTreeSet<u32>, u32, u32)>,
}

impl Handoff {
    pub(super) fn accepts(&self, id: u32, _w: u32, _h: u32) -> bool {
        self.active.is_none_or(|active| active == id)
    }
}

pub struct GuestDisplay {
    pub(super) screen: Arc<Screen>,
    bridge: vvv_bridge::InputSender,
    pub(super) owner: Mutex<Option<u64>>,
    dpi: Mutex<u32>,
    #[cfg(feature = "combined")]
    pub(super) viewer: Mutex<std::sync::Weak<vvv_session::Viewer>>,
}

impl GuestDisplay {
    pub fn new(screen: Arc<Screen>, bridge: vvv_bridge::InputSender) -> Self {
        let seeded = screen.display_dpi.load(Ordering::Acquire);
        let dpi = if (48..=768).contains(&seeded) {
            seeded
        } else {
            96
        };
        tracing::info!(dpi, "synced guest display DPI from bridge");
        Self {
            screen,
            bridge,
            owner: Mutex::new(None),
            dpi: Mutex::new(dpi),
            #[cfg(feature = "combined")]
            viewer: Default::default(),
        }
    }

    /// Skip cursor updates while a monitor handoff is in progress.
    pub(super) fn cursor_scale_eighths(&self) -> Option<u16> {
        self.dpi
            .try_lock()
            .ok()
            .map(|dpi| ((*dpi + 6) / 12).clamp(8, 32) as u16)
    }

    pub(super) fn apply_layout(&self, layout: vvv_desktop::DisplayLayout) -> Result<()> {
        let (w, h) = layout.backing;
        let scale = f64::from(w) / f64::from(layout.logical.0);
        let dpi = (96.0 * scale.clamp(1.0, 4.0)).round() as u32;
        self.resize(w.into(), h.into(), dpi)
    }

    pub(super) fn resize(&self, w: u32, h: u32, dpi: u32) -> Result<()> {
        let mut active_dpi = self.dpi.lock().unwrap();
        let target = (w as u16, h as u16);
        if self.screen.size() == target && *active_dpi == dpi {
            return Ok(());
        }
        self.bridge
            .resize(w, h, dpi)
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
        *active_dpi = dpi;
        Ok(())
    }
}
