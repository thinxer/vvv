//! AVP RTC. The wall clock is read-only and this clock never raises an IRQ.
use anyhow::{Result, bail, ensure};
use hypervisor::IoOperation;
use std::time::SystemTime;

#[derive(Default)]
pub struct Rtc {
    control: [u8; 8],
    enable: [u8; 8],
}

impl Rtc {
    pub fn access(&mut self, offset: u64, op: IoOperation<'_>) -> Result<()> {
        let start = (offset & 7) as usize;
        let reg = offset & !7;
        match op {
            IoOperation::Read(bytes) => {
                ensure!(start + bytes.len() <= 8, "cross-register RTC read");
                let word = match reg {
                    0 => (SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)?
                        .as_micros() as u64)
                        .to_le_bytes(),
                    0x18 => self.control,
                    0x20 => self.enable,
                    0x30 | 0x38 => [0; 8],
                    0x40 => 0xf001u64.to_le_bytes(),
                    _ => bail!("unimplemented RTC read {offset:#x}"),
                };
                bytes.copy_from_slice(&word[start..start + bytes.len()]);
            }
            IoOperation::Write(bytes) => {
                ensure!(start + bytes.len() <= 8, "cross-register RTC write");
                let word = match reg {
                    0x18 => &mut self.control,
                    0x20 => &mut self.enable,
                    0x38 => return Ok(()),
                    _ => bail!("unimplemented RTC write {offset:#x}"),
                };
                word[start..start + bytes.len()].copy_from_slice(bytes);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn register_access_uses_little_endian_lanes() -> Result<()> {
        let mut rtc = Rtc::default();
        rtc.access(0x1c, IoOperation::Write(&[1, 2, 3, 4]))?;
        let mut value = [0xff; 8];
        rtc.access(0x18, IoOperation::Read(&mut value))?;
        assert_eq!(value, [0, 0, 0, 0, 1, 2, 3, 4]);
        assert!(rtc.access(0x1c, IoOperation::Read(&mut value)).is_err());
        Ok(())
    }
}
