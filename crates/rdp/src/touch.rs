//! RDPEI reports individual contact changes. Feed the picker and the guest
//! a complete snapshot after each frame, including the final empty one.
use crate::session::Session;
use ironrdp_rdpei::{
    RdpeiHandler, RdpeiServer,
    pdu::{CsReadyPdu, TouchContactFlags as Flags, TouchEventPdu, TouchFrame},
};
use std::sync::{Arc, OnceLock};
use vvv_bridge_client::{TouchContact, Viewer};
use vvv_mux::TouchUpdate;

pub(crate) struct TouchChannel {
    desktop: Arc<vvv_mux::Desktop>,
    viewer: Arc<OnceLock<Viewer>>,
    active: Vec<TouchContact>,
    limit: usize,
}

impl TouchChannel {
    pub fn server(session: &Session) -> Option<RdpeiServer> {
        Some(RdpeiServer::new(Box::new(Self {
            desktop: session.mux.clone()?,
            viewer: session.viewer.clone(),
            active: Vec::new(),
            limit: 0,
        })))
    }

    fn frame(&mut self, frame: TouchFrame) {
        let size = self.desktop.screen.size_or_configured();
        let mut update = TouchUpdate::Snapshot;
        let mut changed = false;
        for contact in frame.contacts {
            let id = contact.contact_id;
            let flags = contact.contact_flags;
            let current = self.active.iter().position(|c| c.id == id);
            if flags.contains(Flags::INCONTACT) {
                let c = TouchContact::from_pixel(id, contact.x, contact.y, size);
                if let Some(i) = current {
                    self.active[i] = c;
                } else if flags.contains(Flags::DOWN) && self.active.len() < self.limit {
                    self.active.push(c);
                } else {
                    continue;
                }
            } else if let Some(i) = current {
                if flags.contains(Flags::CANCELED) || !flags.contains(Flags::UP) {
                    update = TouchUpdate::Cancel;
                } else if matches!(update, TouchUpdate::Snapshot) {
                    update =
                        TouchUpdate::Lift(TouchContact::from_pixel(id, contact.x, contact.y, size));
                }
                self.active.remove(i);
            } else {
                continue;
            }
            changed = true;
        }
        if changed {
            self.dispatch(update);
        }
    }

    fn dispatch(&self, update: TouchUpdate) {
        let Some(viewer) = self.viewer.get() else {
            return;
        };
        tracing::trace!(target: "vvv_mux::touch", contacts = self.active.len(), "RDP touch");
        if self
            .desktop
            .controls
            .touch(self.active.iter().copied(), update)
        {
            return;
        }
        // Hit-test Take Control in viewer coordinates before fitting input.
        let down = if self.active.is_empty() { 0 } else { 8 };
        let pos = self.active.first().map_or((0, 0), |c| {
            c.pixel(self.desktop.screen.size_or_configured())
        });
        let result = viewer.pointer(8, down, pos, || {
            self.desktop
                .touch
                .report(&self.desktop.screen, self.active.iter().copied())
        });
        if let Some(Err(e)) = result {
            tracing::warn!("RDP touch input: {e:#}");
        }
    }

    fn cancel(&mut self) {
        if !self.active.is_empty() {
            self.active.clear();
            self.dispatch(TouchUpdate::Cancel);
        }
    }
}

impl RdpeiHandler for TouchChannel {
    fn cs_ready(&mut self, pdu: CsReadyPdu) {
        self.cancel();
        self.limit = usize::from(pdu.max_touch_contacts);
    }

    fn touch(&mut self, pdu: TouchEventPdu) {
        for frame in pdu.frames {
            self.frame(frame);
        }
    }
}

impl Drop for TouchChannel {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_rdpei::pdu::{CsReadyFlags, RdpInputProtocolVersion, TouchContact as WireContact};

    #[test]
    fn rdpei_tracks_unchanged_contacts_and_releases_cancellations() {
        let desktop = Arc::new(vvv_mux::Desktop::new(vvv_mux::Mux::new(|| Ok(Vec::new()))));
        let viewer = desktop.seat.join("RDP", || {}, |_| {});
        let mut channel = TouchChannel {
            desktop,
            viewer: Arc::new(OnceLock::from(viewer)),
            active: Vec::new(),
            limit: 0,
        };
        let down = Flags::DOWN | Flags::INCONTACT | Flags::INRANGE;
        let moved = Flags::UPDATE | Flags::INCONTACT | Flags::INRANGE;
        let frame = |id, x, flags| TouchFrame::new(0, vec![WireContact::new(id, x, 340, flags)]);
        channel.frame(frame(200, 100, down));
        assert!(channel.active.is_empty());
        channel.cs_ready(CsReadyPdu::new(
            CsReadyFlags::empty(),
            RdpInputProtocolVersion::V200,
            5,
        ));
        channel.touch(TouchEventPdu::new(
            0,
            vec![
                frame(200, 100, down),
                frame(9, 500, down),
                frame(9, 600, moved),
                frame(3, 800, Flags::UPDATE | Flags::INRANGE),
            ],
        ));
        assert_eq!(
            channel.active,
            [
                TouchContact::from_pixel(200, 100, 340, (1280, 720)),
                TouchContact::from_pixel(9, 600, 340, (1280, 720)),
            ]
        );
        channel.frame(frame(200, 100, Flags::UP));
        assert_eq!(channel.active.len(), 1);
        assert_eq!(channel.active[0].id, 9);
        channel.frame(frame(9, 600, Flags::UP | Flags::CANCELED));
        channel.frame(frame(9, 610, moved));
        assert!(channel.active.is_empty());
    }
}
