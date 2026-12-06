use anyhow::Result;
use vvv_bridge_proto::{
    InputDevice, InputSender, VirtioInputEvent,
    input::{REL_X, REL_Y, encode_report},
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

    pub fn report_events(&self, events: &[VirtioInputEvent]) -> Result<()> {
        let packet = encode_report(events);
        self.sender.send(self.device, &packet)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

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
        assert_eq!(
            &report[..8],
            &VirtioInputEvent::rel(REL_X, 12).to_le_bytes()
        );
        assert_eq!(
            &report[8..16],
            &VirtioInputEvent::rel(REL_Y, -5).to_le_bytes()
        );
        assert_eq!(&report[16..], &[0; 8]);
        Ok(())
    }
}
