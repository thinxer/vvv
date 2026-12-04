use anyhow::Result;
use apple_screen_sharing::input::pointer::{Axis, PtrAction};
use vvv_bridge_proto::{
    InputDevice, InputSender, VirtioInputEvent,
    input::{ABS_X, ABS_Y, REL_X, REL_Y, encode_report},
};

pub struct VirtioInput {
    sender: InputSender,
    device: InputDevice,
}

impl VirtioInput {
    pub fn new(sender: InputSender, device: InputDevice) -> Self {
        Self { sender, device }
    }

    pub fn key(&self, code: u32, down: bool) -> Result<()> {
        let packet = encode_report(&[VirtioInputEvent::key(code as u16, down)]);
        self.sender.send(self.device, &packet)?;
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn rel_motion(&self, dx: i32, dy: i32) -> Result<()> {
        let mut events = Vec::with_capacity(2);
        if dx != 0 {
            events.push(VirtioInputEvent::rel(REL_X, dx));
        }
        if dy != 0 {
            events.push(VirtioInputEvent::rel(REL_Y, dy));
        }
        if events.is_empty() {
            return Ok(());
        }
        self.report_events(&events)
    }

    pub fn pointer(
        &self,
        wheel: &mut vvv_desktop::wheel::Wheel,
        actions: Vec<PtrAction>,
    ) -> Result<()> {
        let mut events = Vec::new();
        for action in actions {
            match action {
                PtrAction::Motion {
                    x,
                    y,
                    width,
                    height,
                } => {
                    let abs = |pos: u32, extent: u32| {
                        (pos as i64 * 32767 / i64::from(extent.saturating_sub(1).max(1))) as i32
                    };
                    events.push(VirtioInputEvent::abs(ABS_X, abs(x, width)));
                    events.push(VirtioInputEvent::abs(ABS_Y, abs(y, height)));
                }
                PtrAction::Button { code, pressed } => {
                    events.push(VirtioInputEvent::key(code as u16, pressed));
                }
                PtrAction::AxisDiscrete { axis, value, .. } | PtrAction::Axis { axis, value } => {
                    // The pointer engine uses 15 units per detent, positive down/right.
                    let units = (value * 8.0).round();
                    let mut emit = |kind, code, val| {
                        events.push(VirtioInputEvent::new(kind, code, val));
                    };
                    match axis {
                        Axis::Vertical => wheel.report(0, -units as i32, &mut emit),
                        Axis::Horizontal => wheel.report(units as i32, 0, &mut emit),
                    }
                }
                _ => (),
            }
        }
        if events.is_empty() {
            return Ok(());
        }
        self.report_events(&events)
    }

    pub(super) fn report_events(&self, events: &[VirtioInputEvent]) -> Result<()> {
        let packet = encode_report(events);
        self.sender.send(self.device, &packet)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apple_screen_sharing::input::{ScrollEvent, pointer::PointerEngine};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn one_point_trackpad_motion_reaches_the_tablet_without_a_detent() -> Result<()> {
        let (tx, rx) = UnixStream::pair()?;
        rx.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        let sender = InputSender::new();
        sender.attach(tx);
        let tablet = VirtioInput::new(sender, InputDevice::Tablet);
        let mut pointer = PointerEngine::new(Default::default(), 800, 600);
        let actions = pointer.scroll(&ScrollEvent {
            flags: 2,
            point_x: 1,
            point_y: 1,
            ..Default::default()
        });
        tablet.pointer(&mut Default::default(), actions)?;
        let (tag, flags, report, fd) =
            vvv_bridge_proto::protocol::read_frame(rx.as_fd())?.unwrap();
        assert_eq!(tag, vvv_bridge_proto::protocol::TAG_INPUT);
        assert_eq!(flags, InputDevice::Tablet as u8);
        assert!(fd.is_none());
        assert_eq!(report.len(), 24);
        assert_eq!(&report[..8], &[2, 0, 11, 0, 8, 0, 0, 0]);
        assert_eq!(&report[8..16], &[2, 0, 12, 0, 248, 255, 255, 255]);
        assert_eq!(&report[16..], &[0; 8]);
        Ok(())
    }

    #[test]
    fn rel_motion_forwards_dx_dy_to_mouse_device() -> Result<()> {
        let (tx, rx) = UnixStream::pair()?;
        rx.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        let sender = InputSender::new();
        sender.attach(tx);
        let mouse = VirtioInput::new(sender, InputDevice::Mouse);
        mouse.rel_motion(12, -5)?;
        let (tag, flags, report, fd) =
            vvv_bridge_proto::protocol::read_frame(rx.as_fd())?.unwrap();
        assert_eq!(tag, vvv_bridge_proto::protocol::TAG_INPUT);
        assert_eq!(flags, InputDevice::Mouse as u8);
        assert!(fd.is_none());
        assert_eq!(report.len(), 24);
        assert_eq!(&report[..8], &VirtioInputEvent::rel(REL_X, 12).to_le_bytes());
        assert_eq!(&report[8..16], &VirtioInputEvent::rel(REL_Y, -5).to_le_bytes());
        assert_eq!(&report[16..], &[0; 8]);
        Ok(())
    }
}
