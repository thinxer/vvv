//! Polled PL011 subset for Ambrosia and the XNU early console.
use anyhow::{Result, bail};
use hypervisor::IoOperation;
use std::io::Write;

pub const BASE: u64 = 0x2001_0000;
pub const SIZE: u64 = 0x1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Milestone {
    Darwin,
    RootProbe,
    RootMounted,
    Userspace,
}

pub struct Uart<W> {
    input: std::collections::VecDeque<u8>,
    asserted: bool,
    output: W,
    registers: [u32; 0x40 / 4],
    line: Vec<u8>,
    pub milestone: Option<Milestone>,
}

impl<W: Write> Uart<W> {
    pub fn new(output: W) -> Self {
        let mut registers = [0; 0x40 / 4];
        registers[0x18 / 4] = 0x90; // FR: TX and RX FIFOs empty
        registers[0x30 / 4] = 0x300; // CR: enable TX and RX
        registers[0x34 / 4] = 0x12; // IFLS: half-full thresholds
        Self {
            input: Default::default(),
            asserted: false,
            output,
            registers,
            line: Vec::new(),
            milestone: None,
        }
    }

    fn put(&mut self, byte: u8) -> Result<()> {
        self.output.write_all(&[byte])?;
        if byte == b'\n' {
            self.output.flush()?;
            if self.line.starts_with(b"Darwin Kernel Version ") {
                self.milestone = Some(Milestone::Darwin);
            } else if self.milestone == Some(Milestone::Darwin)
                && self
                    .line
                    .starts_with(b"rooting via boot-uuid from /chosen:")
            {
                self.milestone = Some(Milestone::RootProbe);
            }
            let line = String::from_utf8_lossy(&self.line);
            if matches!(
                self.milestone,
                Some(Milestone::Darwin | Milestone::RootProbe)
            ) && line.contains("mounted as the root fs")
            {
                self.milestone = Some(Milestone::RootMounted);
            } else if self.milestone == Some(Milestone::RootMounted)
                && line
                    .split_once("mount-complete volume ")
                    .and_then(|(_, text)| text.split_once(", requested by:"))
                    .is_some_and(|(name, _)| name == "Data" || name.ends_with(" - Data"))
                && line.contains("parent: launchd (pid 1)")
            {
                self.milestone = Some(Milestone::Userspace);
            }
            self.line.clear();
        } else if self.line.len() < 512 {
            self.line.push(byte);
            if self.line.ends_with(b"# ") {
                self.output.flush()?;
            }
        }
        Ok(())
    }

    pub fn receive(&mut self, vm: &hypervisor::kvm::KvmVm, bytes: &[u8]) -> Result<()> {
        self.input.extend(bytes);
        self.interrupt(vm)
    }

    pub fn interrupt(&mut self, vm: &hypervisor::kvm::KvmVm) -> Result<()> {
        self.registers[6] = if self.input.is_empty() { 0x90 } else { 0x80 };
        self.registers[15] = if self.input.is_empty() { 0 } else { 0x50 };
        let level = self.registers[14] & self.registers[15] != 0;
        if self.asserted != level {
            crate::kvm::spi(vm, 1, level)?;
            self.asserted = level;
        }
        Ok(())
    }

    pub fn access(&mut self, offset: u64, op: IoOperation<'_>) -> Result<()> {
        match (offset, op) {
            (0, IoOperation::Write([byte, ..])) => self.put(*byte),
            (0, IoOperation::Read(buf)) => {
                buf.fill(0);
                buf[0] = self.input.pop_front().unwrap_or(0);
                Ok(())
            }
            (0x40, IoOperation::Read(buf)) if buf.len() == 4 => {
                buf.copy_from_slice(&(self.registers[14] & self.registers[15]).to_le_bytes());
                Ok(())
            }
            (0x44, IoOperation::Write(_)) => Ok(()),
            (0x24 | 0x28 | 0x2c | 0x30 | 0x34 | 0x38, IoOperation::Write(bytes)) => {
                self.registers[offset as usize / 4] = u32::from_le_bytes(bytes.try_into()?);
                Ok(())
            }
            (0..=0x3c, IoOperation::Read(bytes))
                if offset.is_multiple_of(4) && bytes.len() <= 4 =>
            {
                let value = self.registers[offset as usize / 4];
                bytes.copy_from_slice(&value.to_le_bytes()[..bytes.len()]);
                Ok(())
            }
            (_, op) => bail!("unsupported PL011 register {offset:#x} {op:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn userspace_requires_the_data_volume_to_finish_mounting() -> Result<()> {
        let mut uart = Uart::new(Vec::new());
        uart.milestone = Some(Milestone::RootMounted);
        for event in [
            "mount-complete volume Preboot",
            "mount-complete volume Metadata",
            "mounting volume Macintosh HD - Data",
            "mount-complete volume Macintosh HD - Data",
        ] {
            let line = format!(
                "disk3s6 {event}, requested by: apfs_boot_util (pid 5); parent: launchd (pid 1)\n"
            );
            assert_eq!(uart.milestone, Some(Milestone::RootMounted));
            for byte in line.bytes() {
                uart.put(byte)?;
            }
        }
        assert_eq!(uart.milestone, Some(Milestone::Userspace));
        Ok(())
    }

    #[test]
    fn root_probe_requires_darwin_and_complete_lines() -> Result<()> {
        let mut uart = Uart::new(Vec::new());
        let probe = b"rooting via boot-uuid from /chosen: test\r\n";
        for byte in probe {
            uart.put(*byte)?;
        }
        assert_eq!(uart.milestone, None);
        for byte in b"Darwin Kernel Version 27.3.0" {
            uart.put(*byte)?;
        }
        assert_eq!(uart.milestone, None);
        uart.put(b'\n')?;
        assert_eq!(uart.milestone, Some(Milestone::Darwin));
        for byte in probe {
            uart.put(*byte)?;
        }
        assert_eq!(uart.milestone, Some(Milestone::RootProbe));
        for byte in b"handle_mount: disk3s1 mounted as the root fs\n" {
            uart.put(*byte)?;
        }
        assert_eq!(uart.milestone, Some(Milestone::RootMounted));
        for byte in b"disk3s5 mount-complete volume Data, requested by: apfs_boot_util (pid 5); parent: launchd (pid 1)\n" {
            uart.put(*byte)?;
        }
        assert_eq!(uart.milestone, Some(Milestone::Userspace));
        Ok(())
    }
}
