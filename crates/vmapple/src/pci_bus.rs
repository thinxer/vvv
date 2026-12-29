//! Crosvm `PciRoot`, `PciConfigMmio`, `VirtioPciDevice`, `VhostUserFrontend`, and virtual HID
//! assembly for the VMApple PCIe complex (`ECAM @ 0x4000_0000`, `MMIO @ 0x5000_0000..0x1_0000_0000`).
use crate::{
    apple_blk::AppleVirtioBlk, apple_pci::AppleVirtioPci, apple_video::AppleVideo, bdif::Drive,
    irqchip::GicV2mIrqChip,
};
use anyhow::{Context, Result, bail};
use base::{RawDescriptor, SendTube, Tube};
use devices::{
    Bus, BusDevice, IrqChip, IrqEventSource, IrqLevelEvent, PciAddress, PciBus, PciConfigMmio,
    PciDevice, PciInterruptPin, PciRoot,
    virtio::{
        DeviceType, Interrupt, Queue, VhostUserFrontend, VirtioDevice, VirtioPciDevice,
        base_features,
    },
};
use hypervisor::{ProtectionType, kvm::KvmVm};
use resources::{AddressRange, SystemAllocator, SystemAllocatorConfig};
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    os::unix::net::UnixStream,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use sync::Mutex;
use vm_control::api::VmMemoryClient;
use vm_memory::{GuestAddress, GuestMemory};

pub const PCIE_ECAM_BASE: u64 = 0x4000_0000;
pub const PCIE_ECAM_SIZE: u64 = 0x1000_0000;
const PCIE_MMIO_START: u64 = 0x5000_0000;
const PCIE_MMIO_END: u64 = 0xffff_ffff;
const LEGACY_INTX_SPI_BASE: u32 = 64;

/// Link-down `virtio-net` placeholder used when no `vhost-user` network backend is attached.
/// macOS WindowServer stalls on a black screen during offline boots if no Ethernet PCI device exists.
struct OfflineVirtioNet {
    features: u64,
    mac: [u8; 6],
}

impl OfflineVirtioNet {
    fn new() -> Self {
        const VIRTIO_NET_F_MAC: u64 = 1 << 5;
        const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
        Self {
            features: base_features(ProtectionType::Unprotected)
                | VIRTIO_NET_F_MAC
                | VIRTIO_NET_F_STATUS,
            mac: [0x02, 0x56, 0x56, 0x56, 0x00, 0x01],
        }
    }
}

impl VirtioDevice for OfflineVirtioNet {
    fn keep_rds(&self) -> Vec<RawDescriptor> {
        Vec::new()
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Net
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[256, 256]
    }

    fn features(&self) -> u64 {
        self.features
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 12];
        cfg[..6].copy_from_slice(&self.mac);
        // `status` at bytes 6..8 remains 0 (link down).
        let start = (offset as usize).min(cfg.len());
        let end = start.saturating_add(data.len()).min(cfg.len());
        let count = end - start;
        data[..count].copy_from_slice(&cfg[start..end]);
        data[count..].fill(0);
    }

    fn activate(
        &mut self,
        _mem: GuestMemory,
        _interrupt: Interrupt,
        _queues: BTreeMap<usize, Queue>,
    ) -> Result<()> {
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        Ok(())
    }
}

fn connect_vhost_user(path: &Path, timeout: Duration) -> Result<vmm_vhost::Connection> {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(path) {
            Ok(sock) => {
                return sock
                    .try_into()
                    .context("construct vmm_vhost::Connection from UnixStream");
            }
            Err(e)
                if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                bail!("connect vhost-user socket {}: {e}", path.display());
            }
        }
    }
}

pub fn create_system_allocator() -> Result<SystemAllocator> {
    SystemAllocator::new(
        SystemAllocatorConfig {
            io: None,
            low_mmio: AddressRange::from_start_and_end(PCIE_MMIO_START, PCIE_MMIO_END),
            high_mmio: AddressRange::empty(),
            platform_mmio: None,
            // Reserve 0..256 for VGICv3 SPIs (including GICv2m pins 128..255); MSI GSIs start at 256.
            first_irq: 256,
        },
        None,
        &[],
    )
    .context("create SystemAllocator")
}

pub struct PciTopologyBuilder {
    mem: GuestMemory,
    vm_evt_wrtube: SendTube,
    devices: Vec<Box<dyn PciDevice>>,
    pub irq_tubes: Vec<Tube>,
    pub memory_tubes: Vec<Tube>,
    pub device_tubes: Vec<Tube>,
}

impl PciTopologyBuilder {
    pub fn new(mem: GuestMemory, vm_evt_wrtube: SendTube) -> Self {
        Self {
            mem,
            vm_evt_wrtube,
            devices: Vec::new(),
            irq_tubes: Vec::new(),
            memory_tubes: Vec::new(),
            device_tubes: Vec::new(),
        }
    }

    fn wrap_virtio_pci(&mut self, dev: Box<dyn VirtioDevice>) -> Result<VirtioPciDevice> {
        let (msi_host, msi_dev) = Tube::pair().context("create MSI tube")?;
        self.irq_tubes.push(msi_host);

        let shared_mem_client = if dev.get_shared_memory_region().is_some() {
            let (shm_host, shm_dev) = Tube::pair().context("create shmem tube")?;
            self.memory_tubes.push(shm_host);
            Some(VmMemoryClient::new(shm_dev))
        } else {
            None
        };

        let (io_host, io_dev) = Tube::pair().context("create ioevent tube")?;
        self.memory_tubes.push(io_host);

        let (ctrl_host, ctrl_dev) = Tube::pair().context("create device control tube")?;
        self.device_tubes.push(ctrl_host);

        VirtioPciDevice::new(
            self.mem.clone(),
            dev,
            msi_dev,
            true,
            shared_mem_client,
            VmMemoryClient::new(io_dev),
            ctrl_dev,
        )
        .context("create VirtioPciDevice")
    }

    pub fn add_apple_block(&mut self, drive: Arc<Drive>, role: u32, pci_dev: u8) -> Result<()> {
        let preferred = PciAddress::new(0, 0, u32::from(pci_dev), 0).ok();
        let blk = AppleVirtioBlk::new(drive, role, preferred);
        let vpci = self.wrap_virtio_pci(Box::new(blk))?;
        self.devices.push(Box::new(AppleVirtioPci::new(vpci)));
        Ok(())
    }

    pub fn add_vhost_user(
        &mut self,
        type_: DeviceType,
        socket_path: &Path,
        max_queue_size: Option<u16>,
    ) -> Result<()> {
        let conn = connect_vhost_user(socket_path, Duration::from_secs(5))?;
        let vu = VhostUserFrontend::new(
            type_,
            base_features(ProtectionType::Unprotected),
            conn,
            self.vm_evt_wrtube
                .try_clone()
                .context("clone vm_evt_wrtube")?,
            max_queue_size,
            None,
            true,
        )
        .with_context(|| format!("initialize vhost-user {type_} ({})", socket_path.display()))?;
        let vpci = self.wrap_virtio_pci(Box::new(vu))?;
        self.devices.push(Box::new(vpci));
        Ok(())
    }

    pub fn add_offline_net(&mut self) -> Result<()> {
        let vpci = self.wrap_virtio_pci(Box::new(OfflineVirtioNet::new()))?;
        self.devices.push(Box::new(vpci));
        Ok(())
    }

    pub fn add_apple_video(&mut self, control: UnixStream) -> Result<()> {
        let pci = self.wrap_virtio_pci(Box::new(AppleVideo::new(control)))?;
        self.devices.push(Box::new(AppleVirtioPci::video(pci)));
        Ok(())
    }

    pub fn add_inputs(&mut self, input_dir: &Path, touchscreen: bool) -> Result<()> {
        let hid = crate::virtual_hid::Device::new(input_dir.to_owned(), touchscreen);
        let pci = self.wrap_virtio_pci(Box::new(hid))?;
        self.devices.push(Box::new(AppleVirtioPci::hid(pci)));
        Ok(())
    }

    pub fn install(
        mut self,
        vm: &KvmVm,
        irq_chip: &GicV2mIrqChip,
        mmio_bus: &Arc<Bus>,
        io_bus: &Arc<Bus>,
        resources: &mut SystemAllocator,
    ) -> Result<(Vec<Tube>, Vec<Tube>, Vec<Tube>)> {
        let mut addrs = Vec::with_capacity(self.devices.len());
        // Allocate preferred BDFs first, then dynamic BDFs.
        for idx in 0..self.devices.len() {
            if self.devices[idx].preferred_address().is_some() {
                let addr = self.devices[idx]
                    .allocate_address(resources)
                    .context("allocate preferred PCI address")?;
                addrs.push((idx, addr));
            }
        }
        for idx in 0..self.devices.len() {
            if self.devices[idx].preferred_address().is_none() {
                let addr = self.devices[idx]
                    .allocate_address(resources)
                    .context("allocate dynamic PCI address")?;
                addrs.push((idx, addr));
            }
        }
        addrs.sort_by_key(|(idx, _)| *idx);

        let root_bus = Arc::new(Mutex::new(PciBus::new(0, 0, false)));
        let mut vm_dyn: &dyn hypervisor::Vm = vm;
        let mut root = PciRoot::new(
            vm_dyn,
            Arc::downgrade(mmio_bus),
            GuestAddress(PCIE_ECAM_BASE),
            12,
            Arc::downgrade(io_bus),
            root_bus,
        )
        .context("create PciRoot")?;

        for (idx, mut device) in self.devices.into_iter().enumerate() {
            let address = addrs[idx].1;
            let io_ranges = device
                .allocate_io_bars(resources)
                .context("allocate PCI IO BARs")?;
            let dev_ranges = device
                .allocate_device_bars(resources)
                .context("allocate PCI device BARs")?;

            // `VirtioPciDevice::activate` requires an assigned `IrqLevelEvent` even when MSI-X is active.
            let gsi = LEGACY_INTX_SPI_BASE + (idx as u32 % 32);
            let intx_evt = IrqLevelEvent::new().context("create INTx event")?;
            device.assign_irq(
                intx_evt.try_clone().context("clone INTx event")?,
                PciInterruptPin::IntA,
                gsi,
            );
            device
                .register_device_capabilities()
                .context("register PCI capabilities")?;
            device.on_device_sandboxed();

            let arced: Arc<Mutex<dyn BusDevice>> = Arc::new(Mutex::new(device));
            irq_chip
                .register_level_irq_event(
                    gsi,
                    &intx_evt,
                    IrqEventSource::from_device(&*arced.lock()),
                )
                .context("register fallback INTx irqfd")?;
            root.add_device(address, arced.clone(), &mut vm_dyn)
                .context("add device to PciRoot")?;
            for range in io_ranges.iter().chain(dev_ranges.iter()) {
                mmio_bus
                    .insert(arced.clone(), range.addr, range.size)
                    .context("insert PCI BAR into mmio_bus")?;
            }
        }

        let pci_root = Arc::new(Mutex::new(root));
        let ecam = Arc::new(Mutex::new(PciConfigMmio::new(pci_root, 12)));
        mmio_bus
            .insert(ecam, PCIE_ECAM_BASE, PCIE_ECAM_SIZE)
            .context("insert PCIe ECAM into mmio_bus")?;

        Ok((self.irq_tubes, self.memory_tubes, self.device_tubes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_video_pci_identity() -> Result<()> {
        let mem = GuestMemory::new(&[(GuestAddress(crate::kvm::RAM), 0x10000)])?;
        let (tx, _rx) = Tube::directional_pair()?;
        let mut bus = PciTopologyBuilder::new(mem, tx);
        let (client, _server) = UnixStream::pair()?;
        bus.add_apple_video(client)?;
        let mut dev = bus.devices.pop().unwrap();
        let mut alloc = create_system_allocator()?;
        dev.allocate_address(&mut alloc)?;
        dev.allocate_io_bars(&mut alloc)?;
        dev.register_device_capabilities()?;
        assert_eq!(dev.read_config_register(0), 0x1a03_106b);
        assert_eq!(dev.read_config_register(2), 0x1200_0001);
        assert_eq!(dev.read_config_register(11), 0x1a03_106b);
        Ok(())
    }
}
