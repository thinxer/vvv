//! Crosvm `PciRoot`, `PciConfigMmio`, `VirtioPciDevice`, `VhostUserFrontend`, and `virtio::input`
//! assembly for the VMApple PCIe complex (`ECAM @ 0x4000_0000`, `MMIO @ 0x5000_0000..0x1_0000_0000`).
use crate::{
    apple_blk::AppleVirtioBlk,
    apple_pci::AppleVirtioPci,
    apple_video::AppleVideo,
    bdif::Drive,
    irqchip::GicV2mIrqChip,
    usb_hid::{Function, UsbHidPci},
};
use anyhow::{Context, Result, bail};
use base::{AsRawDescriptor, Event, RawDescriptor, SendTube, Tube};
use devices::{
    Bus, BusDevice, IrqChip, IrqEventSource, IrqLevelEvent, PciAddress, PciBus, PciConfigMmio,
    PciDevice, PciInterruptPin, PciRoot,
    virtio::{
        DeviceType, Interrupt, Queue, QueueConfig, VhostUserFrontend, VirtioDevice,
        VirtioPciDevice, base_features, input,
    },
};
use hypervisor::{ProtectionType, kvm::KvmVm};
use resources::{AddressRange, SystemAllocator, SystemAllocatorConfig};
use std::{
    collections::BTreeMap,
    io::{self, ErrorKind, Read, Write},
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

const APPLE_TABLET_JSON: &str = r#"{
  "name": "crosvm-vmapple Tablet",
  "serial_name": "vmapple-tablet-0",
  "properties": {
    "INPUT_PROP_DIRECT": 1
  },
  "events": [
    {
      "event_type": "EV_KEY",
      "event_type_code": 1,
      "supported_events": {
        "BTN_LEFT": 272,
        "BTN_RIGHT": 273,
        "BTN_MIDDLE": 274,
        "BTN_SIDE": 275,
        "BTN_EXTRA": 276
      }
    },
    {
      "event_type": "EV_REL",
      "event_type_code": 2,
      "supported_events": {
        "REL_HWHEEL": 6,
        "REL_WHEEL": 8
      }
    },
    {
      "event_type": "EV_ABS",
      "event_type_code": 3,
      "supported_events": {
        "ABS_X": 0,
        "ABS_Y": 1
      }
    }
  ],
  "axis_info": [
    {
      "axis": "ABS_X",
      "axis_code": 0,
      "min": 0,
      "max": 32767
    },
    {
      "axis": "ABS_Y",
      "axis_code": 1,
      "min": 0,
      "max": 32767
    }
  ]
}"#;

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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AppleInputKind {
    Tablet = 2,
    Mouse = 3,
}

/// Thin Darwin `AppleVirtIOInput` compatibility adapter over `crosvm::devices::virtio::input::Input`:
/// 1. Supplies an unnotified placeholder `statusq` (queue 1) when macOS activates only `eventq`
///    (queue 0), satisfying crosvm `Input::activate`'s 2-queue check.
/// 2. Extends crosvm's 16-byte `virtio_input_absinfo` (`min, max, fuzz, flat`) to the Virtio 1.1
///    20-byte layout (`+ res: le32`) required by `AppleVirtIOInputTrackpad`, and hides `(0x11, 0)`
///    summary bits to match Apple's probe expectations.
/// 3. Ensures horizontal wheel (`REL_HWHEEL`), 5 pointer buttons, and virtio PCI `ID_DEVIDS`
///    (`select=0x03`) are advertised.
struct AppleInput<D> {
    inner: D,
    kind: AppleInputKind,
    select: u8,
    subsel: u8,
}

impl<D> AppleInput<D> {
    fn new(inner: D, kind: AppleInputKind) -> Self {
        Self {
            inner,
            kind,
            select: 0,
            subsel: 0,
        }
    }
}

impl<D: VirtioDevice> VirtioDevice for AppleInput<D> {
    fn keep_rds(&self) -> Vec<RawDescriptor> {
        self.inner.keep_rds()
    }

    fn device_type(&self) -> DeviceType {
        self.inner.device_type()
    }

    fn queue_max_sizes(&self) -> &[u16] {
        self.inner.queue_max_sizes()
    }

    fn features(&self) -> u64 {
        self.inner.features()
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        for (i, &byte) in data.iter().enumerate() {
            match offset.saturating_add(i as u64) {
                0 => self.select = byte,
                1 => self.subsel = byte,
                _ => break,
            }
        }
        self.inner.write_config(offset, data);
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 136];
        self.inner.read_config(0, &mut cfg);
        match (self.select, self.subsel) {
            (0x03, _) => {
                cfg[2] = 8;
                cfg[8..].fill(0);
                for (i, id) in [6u16, 0x1af4, self.kind as u16, 1].into_iter().enumerate() {
                    cfg[8 + 2 * i..10 + 2 * i].copy_from_slice(&id.to_le_bytes());
                }
            }
            (0x11, 0) if self.kind == AppleInputKind::Tablet => {
                cfg[2] = 0;
                cfg[8..].fill(0);
            }
            (0x11, 1) if self.kind == AppleInputKind::Mouse => {
                cfg[8 + 0x110 / 8] |= 0x1f;
                cfg[2] = cfg[2].max(35);
            }
            (0x11, 2) if self.kind == AppleInputKind::Mouse => {
                cfg[8] |= 0x43; // REL_X (0), REL_Y (1), REL_HWHEEL (6)
                cfg[9] |= 0x01; // REL_WHEEL (8)
                cfg[2] = cfg[2].max(2);
            }
            (0x12, _) if cfg[2] == 16 => {
                // crosvm's `virtio_input_absinfo` omits `res: le32`; Virtio 1.1 and
                // `AppleVirtIOInputTrackpad` require `size == 20`.
                cfg[2] = 20;
                cfg[24..28].fill(0);
            }
            _ => {}
        }
        let start = (offset as usize).min(cfg.len());
        let end = start.saturating_add(data.len()).min(cfg.len());
        let count = end - start;
        data[..count].copy_from_slice(&cfg[start..end]);
        data[count..].fill(0);
    }

    fn activate(
        &mut self,
        mem: GuestMemory,
        interrupt: Interrupt,
        mut queues: BTreeMap<usize, Queue>,
    ) -> Result<()> {
        if queues.contains_key(&0) && !queues.contains_key(&1) {
            let mut placeholder = QueueConfig::new(64, 0);
            placeholder.set_ready(true);
            let status_q = placeholder
                .activate(
                    &mem,
                    Event::new().context("create placeholder statusq event")?,
                    interrupt.clone(),
                )
                .context("activate placeholder statusq")?;
            queues.insert(1, status_q);
        }
        self.inner.activate(mem, interrupt, queues)
    }

    fn reset(&mut self) -> Result<()> {
        self.select = 0;
        self.subsel = 0;
        self.inner.reset()
    }
}

/// Translates `vvv-bridge` pointer button conventions (`BTN_RIGHT 0x111 <-> BTN_MIDDLE 0x112`)
/// to Darwin `AppleVirtIOInput`'s button mapping while preserving 8-byte `virtio_input_event`
/// framing across partial socket reads.
struct ApplePointerStream {
    inner: UnixStream,
    partial: [u8; 8],
    partial_len: usize,
}

impl ApplePointerStream {
    fn new(inner: UnixStream) -> Self {
        Self {
            inner,
            partial: [0; 8],
            partial_len: 0,
        }
    }
}

fn swap_apple_pointer_buttons(events: &mut [u8]) {
    for ev in events.as_chunks_mut::<8>().0 {
        if ev[0] == 1 && ev[1] == 0 && ev[3] == 1 && (ev[2] == 0x11 || ev[2] == 0x12) {
            ev[2] ^= 0x03;
        }
    }
}

impl AsRawDescriptor for ApplePointerStream {
    fn as_raw_descriptor(&self) -> RawDescriptor {
        self.inner.as_raw_descriptor()
    }
}

impl Read for ApplePointerStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.len() < 8 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "virtio_input_event buffer smaller than 8 bytes",
            ));
        }
        buf[..self.partial_len].copy_from_slice(&self.partial[..self.partial_len]);
        let mut total = self.partial_len;
        self.partial_len = 0;
        loop {
            match self.inner.read(&mut buf[total..]) {
                Ok(0) => return Ok(0),
                Ok(n) => {
                    total += n;
                    let aligned = total & !7;
                    let rem = total - aligned;
                    if rem != 0 {
                        self.partial[..rem].copy_from_slice(&buf[aligned..total]);
                        self.partial_len = rem;
                    }
                    if aligned > 0 {
                        swap_apple_pointer_buttons(&mut buf[..aligned]);
                        return Ok(aligned);
                    }
                }
                Err(e) => {
                    self.partial[..total].copy_from_slice(&buf[..total]);
                    self.partial_len = total;
                    return Err(e);
                }
            }
        }
    }
}

impl Write for ApplePointerStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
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
        self.devices.push(Box::new(AppleVirtioPci::block(vpci)));
        Ok(())
    }

    pub fn add_apple_video(&mut self, control: UnixStream) -> Result<()> {
        let vpci = self.wrap_virtio_pci(Box::new(AppleVideo::new(control)))?;
        self.devices.push(Box::new(AppleVirtioPci::video(vpci)));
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

    pub fn add_inputs(&mut self, input_dir: &Path, touchscreen: bool) -> Result<()> {
        let features = 1u64 << 32; // VIRTIO_F_VERSION_1

        // Each emulated controller has a single slot. Keep the boot keyboard
        // and its polling endpoint independent of touchscreen traffic.
        self.add_usb_hid(input_dir, "keyboard.sock", Function::Keyboard)?;

        let mut tablet_cfg = tempfile::NamedTempFile::new().context("create tablet config")?;
        Write::write_all(&mut tablet_cfg, APPLE_TABLET_JSON.as_bytes())?;
        let tablet_sock =
            UnixStream::connect(input_dir.join("mouse.sock")).context("connect mouse.sock")?;
        let tablet = AppleInput::new(
            input::new_custom(
                0,
                ApplePointerStream::new(tablet_sock),
                tablet_cfg.path().to_path_buf(),
                features,
            )
            .context("create virtio tablet")?,
            AppleInputKind::Tablet,
        );
        let tablet_pci = self.wrap_virtio_pci(Box::new(tablet))?;
        self.devices.push(Box::new(tablet_pci));

        let rel_sock = UnixStream::connect(input_dir.join("mouse-rel.sock"))
            .context("connect mouse-rel.sock")?;
        let rel = AppleInput::new(
            input::new_mouse(0, ApplePointerStream::new(rel_sock), features)
                .context("create virtio mouse")?,
            AppleInputKind::Mouse,
        );
        let rel_pci = self.wrap_virtio_pci(Box::new(rel))?;
        self.devices.push(Box::new(rel_pci));

        if touchscreen {
            self.add_usb_hid(input_dir, "touch.sock", Function::Touchscreen)?;
        }
        Ok(())
    }

    fn add_usb_hid(&mut self, input_dir: &Path, name: &str, function: Function) -> Result<()> {
        let socket =
            UnixStream::connect(input_dir.join(name)).with_context(|| format!("connect {name}"))?;
        let (host, device) = Tube::pair().context("create USB HID MSI tube")?;
        let controller = UsbHidPci::new(self.mem.clone(), device, socket, function)?;
        self.irq_tubes.push(host);
        self.devices.push(Box::new(controller));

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

    #[test]
    fn apple_input_adapts_single_queue_activation_and_darwin_config() {
        let mut cfg = [0u8; 136];
        let mut tablet_file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut tablet_file, APPLE_TABLET_JSON.as_bytes()).unwrap();
        let (_host_tab, guest_tab) = UnixStream::pair().unwrap();
        let mut tablet = AppleInput::new(
            input::new_custom(0, guest_tab, tablet_file.path().to_path_buf(), 1u64 << 32).unwrap(),
            AppleInputKind::Tablet,
        );
        tablet.write_config(0, &[0x11, 0]);
        tablet.read_config(0, &mut cfg);
        assert_eq!(cfg[2], 0);

        tablet.write_config(0, &[0x12, 0]);
        tablet.read_config(0, &mut cfg);
        assert_eq!(cfg[2], 20);
        assert_eq!(&cfg[12..16], &32767u32.to_le_bytes());

        let mem = GuestMemory::new(&[(GuestAddress(0x1_0000_0000), 0x10_000)]).unwrap();
        let interrupt = Interrupt::new(IrqLevelEvent::new().unwrap(), None, 0xffff);
        let mut q0_cfg = QueueConfig::new(64, 0);
        q0_cfg.set_ready(true);
        let q0 = q0_cfg
            .activate(&mem, Event::new().unwrap(), interrupt.clone())
            .unwrap();
        tablet
            .activate(mem, interrupt, BTreeMap::from([(0, q0)]))
            .unwrap();
        tablet.reset().unwrap();

        let (_host_rel, guest_rel) = UnixStream::pair().unwrap();
        let mut rel = AppleInput::new(
            input::new_mouse(0, guest_rel, 1u64 << 32).unwrap(),
            AppleInputKind::Mouse,
        );
        rel.write_config(0, &[0x11, 2]);
        rel.read_config(0, &mut cfg);
        assert_eq!(cfg[8] & 0x43, 0x43);
        assert_eq!(cfg[9] & 0x01, 0x01);
    }

    #[test]
    fn apple_pointer_stream_swaps_secondary_and_middle_buttons_across_split_reads() {
        let (mut tx, rx) = UnixStream::pair().unwrap();
        let mut stream = ApplePointerStream::new(rx);
        let mk_key = |code: u16| -> [u8; 8] {
            let mut b = [0u8; 8];
            b[0..2].copy_from_slice(&1u16.to_le_bytes());
            b[2..4].copy_from_slice(&code.to_le_bytes());
            b[4..8].copy_from_slice(&1i32.to_le_bytes());
            b
        };
        let right = mk_key(0x111);
        let middle = mk_key(0x112);
        let left = mk_key(0x110);

        tx.write_all(&right[..3]).unwrap();
        tx.write_all(&right[3..]).unwrap();
        let mut out = [0u8; 24];
        assert_eq!(stream.read(&mut out).unwrap(), 8);
        assert_eq!(&out[..8], &middle);

        tx.write_all(&middle).unwrap();
        tx.write_all(&left).unwrap();
        assert_eq!(stream.read(&mut out).unwrap(), 16);
        assert_eq!(&out[..8], &right);
        assert_eq!(&out[8..16], &left);
    }
}
