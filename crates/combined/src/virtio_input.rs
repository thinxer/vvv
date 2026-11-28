use anyhow::Result;
use apple_screen_sharing::input::pointer::{Axis, PtrAction};
use std::io::{ErrorKind, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub struct VirtioInput {
    listener: UnixListener,
    path: PathBuf,
    stream: Mutex<Option<UnixStream>>,
}

impl VirtioInput {
    pub fn bind(path: &Path) -> Result<Self> {
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path: path.to_owned(),
            stream: Mutex::new(None),
        })
    }

    pub fn key(&self, code: u32, down: bool) -> Result<()> {
        let mut packet = Vec::with_capacity(16);
        packet.extend(1u16.to_le_bytes());
        packet.extend((code as u16).to_le_bytes());
        packet.extend(i32::from(down).to_le_bytes());
        self.report(packet)
    }

    pub fn pointer(
        &self,
        wheel: &mut vvv_desktop::wheel::Wheel,
        actions: Vec<PtrAction>,
    ) -> Result<()> {
        let mut packet = Vec::new();
        let mut event = |kind: u16, code: u16, value: i32| {
            packet.extend(kind.to_le_bytes());
            packet.extend(code.to_le_bytes());
            packet.extend(value.to_le_bytes());
        };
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
                    event(3, 0, abs(x, width));
                    event(3, 1, abs(y, height));
                }
                PtrAction::Button { code, pressed } => event(1, code as u16, pressed.into()),
                PtrAction::AxisDiscrete { axis, value, .. } | PtrAction::Axis { axis, value } => {
                    // The pointer engine uses 15 units per detent, positive down/right.
                    let units = (value * 8.0).round();
                    match axis {
                        Axis::Vertical => wheel.report(0, -units as i32, &mut event),
                        Axis::Horizontal => wheel.report(units as i32, 0, &mut event),
                    }
                }
                _ => (),
            }
        }
        if packet.is_empty() {
            return Ok(());
        }
        self.report(packet)
    }

    pub(super) fn report(&self, mut packet: Vec<u8>) -> Result<()> {
        packet.extend([0; 8]); // SYN_REPORT ends one virtio input report.
        let mut stream = self.stream.lock().unwrap();
        match self.listener.accept() {
            Ok((new, _)) => *stream = Some(new),
            Err(e) if e.kind() == ErrorKind::WouldBlock => (),
            Err(e) => return Err(e.into()),
        }
        if let Some(client) = stream.as_mut() {
            if let Err(e) = client.write_all(&packet) {
                *stream = None;
                return Err(e.into());
            }
        }
        Ok(())
    }
}

impl Drop for VirtioInput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apple_screen_sharing::input::{ScrollEvent, pointer::PointerEngine};
    use std::io::Read;

    #[test]
    fn one_point_trackpad_motion_reaches_the_tablet_without_a_detent() -> Result<()> {
        let path = std::env::temp_dir().join(format!("vvv-wheel-{}.sock", std::process::id()));
        let tablet = VirtioInput::bind(&path)?;
        let mut guest = UnixStream::connect(&path)?;
        guest.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        let mut pointer = PointerEngine::new(Default::default(), 800, 600);
        let actions = pointer.scroll(&ScrollEvent {
            flags: 2,
            point_x: 1,
            point_y: 1,
            ..Default::default()
        });
        tablet.pointer(&mut Default::default(), actions)?;
        let mut report = [0; 24];
        guest.read_exact(&mut report)?;
        assert_eq!(&report[..8], &[2, 0, 11, 0, 8, 0, 0, 0]);
        assert_eq!(&report[8..16], &[2, 0, 12, 0, 248, 255, 255, 255]);
        assert_eq!(&report[16..], &[0; 8]);
        Ok(())
    }
}
