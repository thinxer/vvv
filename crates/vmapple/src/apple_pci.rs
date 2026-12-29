//! Apple block, video and HID PCI identities over crosvm's virtio BARs, ioeventfds and MSI-X.
use base::{RawDescriptor, SharedMemory};
use devices::{
    BarRange, IrqLevelEvent, PciAddress, PciBarConfiguration, PciBarIndex, PciDevice,
    PciDeviceError, PciInterruptPin, PreferredIrq, Suspendable, virtio::VirtioPciDevice,
};
use resources::SystemAllocator;

enum Kind {
    Block,
    Hid,
    Video,
}

pub struct AppleVirtioPci {
    inner: VirtioPciDevice,
    kind: Kind,
    caps: Option<(usize, usize)>,
}

impl AppleVirtioPci {
    pub fn new(inner: VirtioPciDevice) -> Self {
        Self {
            inner,
            caps: None,
            kind: Kind::Block,
        }
    }

    pub fn video(inner: VirtioPciDevice) -> Self {
        Self {
            inner,
            caps: None,
            kind: Kind::Video,
        }
    }

    pub fn hid(inner: VirtioPciDevice) -> Self {
        Self {
            inner,
            caps: None,
            kind: Kind::Hid,
        }
    }
}

impl Suspendable for AppleVirtioPci {}

impl PciDevice for AppleVirtioPci {
    fn debug_label(&self) -> String {
        self.inner.debug_label()
    }

    fn preferred_address(&self) -> Option<PciAddress> {
        self.inner.preferred_address()
    }

    fn allocate_address(
        &mut self,
        resources: &mut SystemAllocator,
    ) -> std::result::Result<PciAddress, PciDeviceError> {
        self.inner.allocate_address(resources)
    }

    fn keep_rds(&self) -> Vec<RawDescriptor> {
        self.inner.keep_rds()
    }

    fn preferred_irq(&self) -> PreferredIrq {
        self.inner.preferred_irq()
    }

    fn assign_irq(&mut self, irq_evt: IrqLevelEvent, pin: PciInterruptPin, irq_num: u32) {
        self.inner.assign_irq(irq_evt, pin, irq_num);
    }

    fn allocate_io_bars(
        &mut self,
        resources: &mut SystemAllocator,
    ) -> std::result::Result<Vec<BarRange>, PciDeviceError> {
        self.inner.allocate_io_bars(resources)
    }

    fn allocate_device_bars(
        &mut self,
        resources: &mut SystemAllocator,
    ) -> std::result::Result<Vec<BarRange>, PciDeviceError> {
        self.inner.allocate_device_bars(resources)
    }

    fn get_bar_configuration(&self, bar_num: usize) -> Option<PciBarConfiguration> {
        self.inner.get_bar_configuration(bar_num)
    }

    fn register_device_capabilities(&mut self) -> std::result::Result<(), PciDeviceError> {
        self.inner.register_device_capabilities()?;
        if !matches!(self.kind, Kind::Block) {
            return Ok(());
        }
        // Only AppleVirtIOBlockStorage needs the 14-byte Apple vendor capability.
        let cfg_byte = |offset: usize| -> u8 {
            self.inner.read_config_register(offset / 4).to_le_bytes()[offset % 4]
        };
        let mut ptr = cfg_byte(0x34) as usize;
        assert!(
            ptr >= 0x40 && ptr.is_multiple_of(4),
            "missing PCI capabilities"
        );
        loop {
            let next = cfg_byte(ptr + 1) as usize;
            if next == 0 {
                break;
            }
            ptr = next;
        }
        let tail_len = match cfg_byte(ptr) {
            0x01 => 8usize,
            0x11 => 12usize,
            0x09 => cfg_byte(ptr + 2) as usize,
            _ => 8usize,
        };
        let apple_cap_offset = (ptr + tail_len + 3) & !3;
        assert!(apple_cap_offset + 16 <= 256, "PCI capability space full");
        self.caps = Some((ptr / 4, apple_cap_offset / 4));
        Ok(())
    }

    fn read_config_register(&self, reg_idx: usize) -> u32 {
        if matches!(self.kind, Kind::Video) {
            return match reg_idx {
                0 | 11 => 0x1a03_106b,
                2 => 0x1200_0001, // Processing accelerator, revision 1
                _ => self.inner.read_config_register(reg_idx),
            };
        }
        if matches!(self.kind, Kind::Hid) {
            return match reg_idx {
                0 | 11 => 0x1a04_106b, // Apple HID bridge, including subsystem IDs
                2 => 0x0980_0001,      // Other input controller, revision 1
                _ => self.inner.read_config_register(reg_idx),
            };
        }
        match (reg_idx, self.caps) {
            (0, _) => 0x1a00_106b,
            (2, _) => 0x0100_0001, // SCSI mass storage controller, rev 1
            (11, _) => 0x1100_1af4,
            (idx, Some((tail_reg, apple_reg))) if idx == tail_reg => {
                let mut bytes = self.inner.read_config_register(idx).to_le_bytes();
                bytes[1] = (apple_reg * 4) as u8;
                u32::from_le_bytes(bytes)
            }
            (idx, Some((_, apple_reg))) if idx == apple_reg => u32::from_le_bytes([9, 0, 14, 9]),
            (idx, Some((_, apple_reg))) if idx == apple_reg + 1 => {
                u32::from_le_bytes([0x6b, 0x10, 1, 0])
            }
            (idx, Some((_, apple_reg))) if idx == apple_reg + 2 || idx == apple_reg + 3 => 0,
            _ => self.inner.read_config_register(reg_idx),
        }
    }

    fn write_config_register(&mut self, reg_idx: usize, offset: u64, data: &[u8]) {
        self.inner.write_config_register(reg_idx, offset, data);
    }

    fn setup_pci_config_mapping(
        &mut self,
        _shmem: &SharedMemory,
        _base: usize,
        _len: usize,
    ) -> std::result::Result<bool, PciDeviceError> {
        // Route ECAM reads through `read_config_register` so vendor/device ID overrides apply.
        Ok(false)
    }

    fn read_bar(&mut self, bar_index: PciBarIndex, offset: u64, data: &mut [u8]) {
        self.inner.read_bar(bar_index, offset, data);
    }

    fn write_bar(&mut self, bar_index: PciBarIndex, offset: u64, data: &[u8]) {
        self.inner.write_bar(bar_index, offset, data);
    }

    fn on_device_sandboxed(&mut self) {
        self.inner.on_device_sandboxed();
    }

    fn destroy_device(&mut self) {
        self.inner.destroy_device();
    }
}
