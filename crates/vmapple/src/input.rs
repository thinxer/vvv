//! Virtio pointer capabilities and vvv's 8-byte evdev streams.
use crate::Machine;
use anyhow::Result;
use std::{io::Read, os::unix::net::UnixStream, path::Path, sync::Arc, thread};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Input {
    Keyboard,
    Tablet,
    Mouse,
    Touch,
}
impl Input {
    pub const ALL: [Self; 4] = [Self::Keyboard, Self::Tablet, Self::Mouse, Self::Touch];

    // AppleVirtIOInput reports evdev BTN_RIGHT as AppKit otherMouseDown
    // and BTN_MIDDLE as rightMouseDown on both pointer devices.
    fn guest_event(self, mut event: [u8; 8]) -> [u8; 8] {
        if matches!(self, Self::Tablet | Self::Mouse) && event[..2] == 1u16.to_le_bytes() {
            let code = u16::from_le_bytes([event[2], event[3]]);
            let button = match code {
                0x111 => 0x112u16,
                0x112 => 0x111u16,
                _ => return event,
            };
            event[2..4].copy_from_slice(&button.to_le_bytes());
        }
        event
    }

    pub fn query(self, config: &mut [u8; 136]) {
        let (sel, sub) = (config[0], config[1]);
        config[2..].fill(0);
        let data = &mut config[8..];
        let size = match (sel, sub) {
            (1, _) => {
                let name = format!("vvv {self:?}");
                data[..name.len()].copy_from_slice(name.as_bytes());
                name.len()
            }
            (2, _) => {
                let serial = format!("vvv-{}", self as u8);
                data[..serial.len()].copy_from_slice(serial.as_bytes());
                serial.len()
            }
            (3, _) => {
                for (i, id) in [6u16, 0x1af4, self as u16 + 1, 1].iter().enumerate() {
                    data[2 * i..2 * i + 2].copy_from_slice(&id.to_le_bytes());
                }
                8
            }
            (0x10, _) if self == Self::Tablet => {
                data[0] = 2;
                1
            }
            (0x11, 1) => {
                data[0x110 / 8] = 0x1f;
                35
            }
            (0x11, 2) => {
                data[0] = if self == Self::Mouse { 0x43 } else { 0x40 };
                data[1] = 1;
                2
            }
            (0x11, 3) if self == Self::Tablet => {
                data[0] = 3;
                1
            }
            (0x12, 0 | 1) if self == Self::Tablet => {
                data[4..8].copy_from_slice(&32767u32.to_le_bytes());
                20
            }
            _ => 0,
        };
        config[2] = size as u8;
    }
}

pub(super) fn connect(machine: &Arc<Machine>, dir: &Path) -> Result<()> {
    for (kind, name) in Input::ALL
        .into_iter()
        .zip(["keyboard", "mouse", "mouse-rel", "touch"])
    {
        let mut socket = UnixStream::connect(dir.join(format!("{name}.sock")))?;
        let m = machine.clone();
        thread::Builder::new()
            .name(format!("input-{name}"))
            .spawn(move || {
                let mut event = [0u8; 8];
                while socket.read_exact(&mut event).is_ok() {
                    if let Err(e) =
                        m.devices
                            .lock()
                            .unwrap()
                            .pci
                            .input(&m.vm, kind, kind.guest_event(event))
                    {
                        let _ = m.tx.send(Err(e));
                        break;
                    }
                }
            })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_swaps_secondary_and_middle_only_on_pointer_devices() {
        use vvv_bridge_proto::VirtioInputEvent as Event;
        for kind in [Input::Tablet, Input::Mouse] {
            for down in [true, false] {
                for (src, dst) in [
                    (0x110, 0x110),
                    (0x111, 0x112),
                    (0x112, 0x111),
                    (0x113, 0x113),
                ] {
                    assert_eq!(
                        kind.guest_event(Event::key(src, down).to_le_bytes()),
                        Event::key(dst, down).to_le_bytes()
                    );
                }
            }
            let other = Event::abs(0x111, 1).to_le_bytes();
            assert_eq!(kind.guest_event(other), other);
        }
        for kind in [Input::Keyboard, Input::Touch] {
            let event = Event::key(0x111, true).to_le_bytes();
            assert_eq!(kind.guest_event(event), event);
        }
    }

    #[test]
    fn tablet_matches_rdp_and_vnc_absolute_coordinates() {
        for axis in [0, 1] {
            let mut cfg = [0; 136];
            cfg[..2].copy_from_slice(&[0x12, axis]);
            Input::Tablet.query(&mut cfg);
            assert_eq!(cfg[2], 20);
            assert_eq!(&cfg[8..12], &0u32.to_le_bytes());
            assert_eq!(&cfg[12..16], &32767u32.to_le_bytes());
            Input::Mouse.query(&mut cfg);
            assert_eq!(cfg[2], 0);
        }
    }
}
