use crate::InputSender;
use anyhow::Result;
use vvv_bridge_proto::{InputDevice, VirtioInputEvent, input::encode_report};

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

    pub fn report_events(&self, events: &[VirtioInputEvent]) -> Result<()> {
        let packet = encode_report(events);
        self.sender.send(self.device, &packet)?;
        Ok(())
    }
}
