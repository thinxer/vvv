//! `AppleVirtIOBlockStorage` (`106b:1a00`) running on crosvm's `VirtioPciDevice`, `Queue`,
//! `WorkerThread`, `KVM_IOEVENTFD`, and `KVM_IRQFD` MSI-X transport, with full
//! `VIRTIO_RING_F_INDIRECT_DESC` support so XNU can keep 256 multi-segment APFS requests in flight.
use crate::bdif::Drive;
use anyhow::{Result, bail, ensure};
use base::{EventToken, RawDescriptor, SharedMemory, WaitContext, WorkerThread};
use devices::{
    BarRange, IrqLevelEvent, PciAddress, PciBarConfiguration, PciBarIndex, PciDevice,
    PciDeviceError, PciInterruptPin, PreferredIrq, Suspendable,
    virtio::{
        DeviceType, Interrupt, Queue, VirtioDevice, VirtioPciDevice,
        device_constants::block::{
            VIRTIO_BLK_F_BLK_SIZE, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_S_IOERR,
            VIRTIO_BLK_S_OK, VIRTIO_BLK_S_UNSUPP, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID,
            VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
        },
    },
};
use resources::SystemAllocator;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    os::unix::fs::FileExt,
    sync::{
        Arc, Mutex,
        atomic::{Ordering, fence},
    },
};
use vm_memory::{GuestAddress as Gpa, GuestMemory};

const PAGE: usize = 4096;
const MAX_QUEUE: u16 = 256;
const MAX_SEGMENT: u32 = 64 << 10;
const MAX_SEGMENTS: u32 = MAX_QUEUE as u32 - 2;
const MAX_TRANSFER: usize = 16 << 20;
const VIRTIO_BLK_F_SIZE_MAX: u32 = 1;
const VIRTIO_RING_F_INDIRECT_DESC: u32 = 28;
const VIRTIO_F_VERSION_1: u32 = 32;
const VIRTIO_BLK_T_APPLE_BARRIER: u32 = 0x10000;

/// Sparse scratch overlay for disposable smoke runs where `--state-dir` is omitted.
/// Survives guest virtio resets while keeping backing images strictly read-only.
#[derive(Default)]
struct Overlay {
    pages: BTreeSet<u64>,
    scratch: Option<File>,
}

impl Overlay {
    fn transfer(&mut self, disk: &Drive, offset: u64, buf: &mut [u8], write: bool) -> Result<()> {
        ensure!(
            offset <= disk.len() && buf.len() as u64 <= disk.len() - offset,
            "disk request out of bounds"
        );
        if disk.persistent {
            return if write {
                disk.write_at(buf, offset)
            } else {
                disk.read_at(buf, offset)
            };
        }
        if self.scratch.is_none() && write {
            self.scratch = Some(tempfile::tempfile()?);
        }
        let Some(file) = &self.scratch else {
            return disk.read_at(buf, offset);
        };
        let mut pos = offset;
        while pos < offset + buf.len() as u64 {
            let base = (pos / PAGE as u64) * PAGE as u64;
            let start = (pos - offset) as usize;
            let n = (PAGE - (pos - base) as usize).min(buf.len() - start);
            let bytes = &mut buf[start..start + n];
            if write {
                if !self.pages.contains(&base) {
                    let mut page = [0; PAGE];
                    let size = (disk.len() - base).min(PAGE as u64) as usize;
                    disk.read_at(&mut page[..size], base)?;
                    file.write_all_at(&page[..size], base)?;
                    self.pages.insert(base);
                }
                file.write_all_at(bytes, pos)?;
            } else if self.pages.contains(&base) {
                file.read_exact_at(bytes, pos)?;
            } else {
                disk.read_at(bytes, pos)?;
            }
            pos += n as u64;
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Segment {
    addr: u64,
    len: usize,
    write: bool,
}

/// Split-virtqueue walker supporting `VIRTQ_DESC_F_INDIRECT` (`flags == 4`), backed by
/// crosvm's activated `Queue` ring addresses, `ioeventfd`, and `irqfd` MSI-X vector.
struct IndirectVring {
    size: u16,
    desc: u64,
    avail: u64,
    used: u64,
    next: u16,
}

impl IndirectVring {
    fn from_queue(queue: &Queue) -> Self {
        Self {
            size: queue.size(),
            desc: queue.desc_table().0,
            avail: queue.avail_ring().0,
            used: queue.used_ring().0,
            next: queue.next_avail_to_process(),
        }
    }

    fn check_range(mem: &GuestMemory, base: u64, len: u64) -> Result<()> {
        ensure!(
            base >= crate::kvm::RAM && mem.is_valid_range(Gpa(base), len),
            "invalid DMA range {base:#x} + {len:#x}"
        );
        Ok(())
    }

    fn chain(&self, mem: &GuestMemory, mut id: u16) -> Result<Vec<Segment>> {
        let mut table = self.desc;
        let mut entries = self.size;
        let mut indirect = false;
        let mut chain = Vec::new();
        let mut total = 0usize;
        loop {
            ensure!(
                id < entries && chain.len() < self.size as usize,
                "invalid or cyclic descriptor chain"
            );
            let mut raw = [0u8; 16];
            mem.read_exact_at_addr(&mut raw, Gpa(table + 16 * u64::from(id)))?;
            let addr = u64::from_le_bytes(raw[..8].try_into()?);
            let len = u32::from_le_bytes(raw[8..12].try_into()?);
            let flags = u16::from_le_bytes(raw[12..14].try_into()?);
            if flags == 4 {
                ensure!(
                    !indirect
                        && len > 0
                        && len.is_multiple_of(16)
                        && len / 16 <= u32::from(self.size),
                    "bad indirect descriptor"
                );
                Self::check_range(mem, addr, len.into())?;
                table = addr;
                entries = (len / 16) as u16;
                id = 0;
                indirect = true;
                continue;
            }
            // XNU can coalesce buffers beyond size_max; enforce the aggregate transfer bound.
            ensure!(
                flags & !3 == 0,
                "unsupported descriptor {flags:#x} len {len}"
            );
            Self::check_range(mem, addr, len.into())?;
            total = total.saturating_add(len as usize);
            ensure!(total <= MAX_TRANSFER + 17, "block transfer too large");
            chain.push(Segment {
                addr,
                len: len as usize,
                write: flags & 2 != 0,
            });
            if flags & 1 == 0 {
                break;
            }
            id = u16::from_le_bytes(raw[14..].try_into()?);
        }
        Ok(chain)
    }

    fn complete(
        &self,
        mem: &GuestMemory,
        disk: &Drive,
        overlay: &mut Overlay,
        head: u16,
    ) -> Result<u32> {
        let mut chain = self.chain(mem, head)?;
        let status_seg = chain
            .last_mut()
            .ok_or_else(|| anyhow::anyhow!("empty block descriptor chain"))?;
        ensure!(
            status_seg.write && status_seg.len >= 1,
            "missing writable status"
        );
        status_seg.len -= 1;
        let status_addr = Gpa(status_seg.addr + status_seg.len as u64);

        let header = &mut chain[0];
        ensure!(!header.write && header.len >= 16, "missing block header");
        let mut raw = [0u8; 16];
        mem.read_exact_at_addr(&mut raw, Gpa(header.addr))?;
        header.addr += 16;
        header.len -= 16;

        let command = u32::from_le_bytes(raw[..4].try_into()?) & 0x7fff_ffff;
        let sector = u64::from_le_bytes(raw[8..].try_into()?);
        let len: usize = chain.iter().map(|s| s.len).sum();
        let mut written = 0u32;

        let io_result = (|| -> Result<u8> {
            let status = match command {
                VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT => {
                    let write = command == VIRTIO_BLK_T_OUT;
                    ensure!(
                        chain.iter().all(|s| s.len == 0 || s.write != write),
                        "wrong block DMA direction"
                    );
                    if !len.is_multiple_of(512)
                        || sector > disk.len() / 512
                        || len as u64 > disk.len() - sector * 512
                    {
                        VIRTIO_BLK_S_IOERR
                    } else {
                        let mut buf = vec![0u8; len];
                        let mut pos = 0usize;
                        if !write {
                            overlay.transfer(disk, sector * 512, &mut buf, false)?;
                        }
                        for s in &chain {
                            if write {
                                mem.read_exact_at_addr(&mut buf[pos..pos + s.len], Gpa(s.addr))?;
                            } else {
                                mem.write_all_at_addr(&buf[pos..pos + s.len], Gpa(s.addr))?;
                            }
                            pos += s.len;
                        }
                        if write {
                            overlay.transfer(disk, sector * 512, &mut buf, true)?;
                        } else {
                            written = len as u32;
                        }
                        VIRTIO_BLK_S_OK
                    }
                }
                VIRTIO_BLK_T_FLUSH | VIRTIO_BLK_T_APPLE_BARRIER => {
                    if len == 0 {
                        drive_flush(disk)?
                    } else {
                        VIRTIO_BLK_S_IOERR
                    }
                }
                VIRTIO_BLK_T_GET_ID => {
                    if chain.iter().any(|s| s.len != 0 && !s.write) {
                        bail!("writable buffer required for device ID");
                    }
                    let mut id = [0u8; 20];
                    id[..14].copy_from_slice(b"crosvm-vmapple");
                    let mut pos = 0usize;
                    for s in &chain {
                        let n = s.len.min(id.len().saturating_sub(pos));
                        mem.write_all_at_addr(&id[pos..pos + n], Gpa(s.addr))?;
                        pos += n;
                    }
                    written = pos as u32;
                    VIRTIO_BLK_S_OK
                }
                _ => VIRTIO_BLK_S_UNSUPP,
            };
            Ok(status)
        })();

        let status = match io_result {
            Ok(code) => code,
            Err(e) => {
                eprintln!("apple-blk I/O error (cmd {command:#x} sector {sector}): {e:#}");
                VIRTIO_BLK_S_IOERR
            }
        };
        mem.write_all_at_addr(&[status], status_addr)?;
        Ok(written + 1)
    }

    fn process_batch(
        &mut self,
        mem: &GuestMemory,
        disk: &Drive,
        overlay: &mut Overlay,
    ) -> (bool, Result<()>) {
        if self.size == 0 {
            return (false, Ok(()));
        }
        let mut raw = [0u8; 2];
        if let Err(e) = mem.read_exact_at_addr(&mut raw, Gpa(self.avail + 2)) {
            return (false, Err(e.into()));
        }
        let avail_idx = u16::from_le_bytes(raw);
        if avail_idx == self.next {
            return (false, Ok(()));
        }
        fence(Ordering::Acquire);
        if avail_idx.wrapping_sub(self.next) > self.size {
            return (false, Err(anyhow::anyhow!("virtqueue overflow")));
        }
        if let Err(e) = mem.read_exact_at_addr(&mut raw, Gpa(self.used + 2)) {
            return (false, Err(e.into()));
        }
        let initial_used_idx = u16::from_le_bytes(raw);
        let mut used_idx = initial_used_idx;
        let mut batch_err: Option<anyhow::Error> = None;
        while self.next != avail_idx {
            let slot_res = (|| -> Result<()> {
                let slot = self.avail + 4 + 2 * u64::from(self.next % self.size);
                mem.read_exact_at_addr(&mut raw, Gpa(slot))?;
                let head = u16::from_le_bytes(raw);
                let used_len = self.complete(mem, disk, overlay, head)?;
                let mut elem = [0u8; 8];
                elem[..4].copy_from_slice(&u32::from(head).to_le_bytes());
                elem[4..].copy_from_slice(&used_len.to_le_bytes());
                let dst = self.used + 4 + 8 * u64::from(used_idx % self.size);
                mem.write_all_at_addr(&elem, Gpa(dst))?;
                Ok(())
            })();
            match slot_res {
                Ok(()) => {
                    used_idx = used_idx.wrapping_add(1);
                    self.next = self.next.wrapping_add(1);
                }
                Err(e) => {
                    batch_err = Some(e);
                    break;
                }
            }
        }
        let mut notify = false;
        if used_idx != initial_used_idx {
            fence(Ordering::Release);
            if let Err(e) = mem.write_all_at_addr(&used_idx.to_le_bytes(), Gpa(self.used + 2)) {
                batch_err.get_or_insert_with(|| e.into());
            } else {
                fence(Ordering::SeqCst);
                match mem.read_exact_at_addr(&mut raw, Gpa(self.avail)) {
                    Ok(()) => notify = u16::from_le_bytes(raw) & 1 == 0,
                    Err(e) => {
                        batch_err.get_or_insert_with(|| e.into());
                    }
                }
            }
        }
        (notify, batch_err.map_or(Ok(()), Err))
    }

    #[cfg(test)]
    fn process(&mut self, mem: &GuestMemory, disk: &Drive, overlay: &mut Overlay) -> Result<bool> {
        let (notify, res) = self.process_batch(mem, disk, overlay);
        res.map(|()| notify)
    }
}

fn drive_flush(disk: &Drive) -> Result<u8> {
    disk.flush()?;
    Ok(VIRTIO_BLK_S_OK)
}

#[derive(EventToken)]
enum WorkerToken {
    Queue,
    Kill,
}

pub struct AppleVirtioBlk {
    drive: Arc<Drive>,
    overlay: Arc<Mutex<Overlay>>,
    role: u32,
    preferred_address: Option<PciAddress>,
    features: u64,
    worker: Option<WorkerThread<Queue>>,
}

impl AppleVirtioBlk {
    /// `role`: `1` for root APFS disk, `2` for auxiliary storage.
    pub fn new(drive: Arc<Drive>, role: u32, preferred_address: Option<PciAddress>) -> Self {
        let features = (1u64 << VIRTIO_F_VERSION_1)
            | (1u64 << VIRTIO_RING_F_INDIRECT_DESC)
            | (1u64 << VIRTIO_BLK_F_SIZE_MAX)
            | (1u64 << VIRTIO_BLK_F_SEG_MAX)
            | (1u64 << VIRTIO_BLK_F_BLK_SIZE)
            | (1u64 << VIRTIO_BLK_F_FLUSH);
        Self {
            drive,
            overlay: Arc::default(),
            role,
            preferred_address,
            features,
            worker: None,
        }
    }

    fn config_bytes(&self) -> [u8; 64] {
        let mut cfg = [0u8; 64];
        cfg[0..8].copy_from_slice(&(self.drive.len() / 512).to_le_bytes());
        cfg[8..12].copy_from_slice(&MAX_SEGMENT.to_le_bytes());
        cfg[12..16].copy_from_slice(&MAX_SEGMENTS.to_le_bytes());
        cfg[20..24].copy_from_slice(&512u32.to_le_bytes());
        cfg[34] = 1;
        // AppleVirtIOBlockStorage reads the volume role (1 = root, 2 = aux) at offset 60.
        cfg[60..64].copy_from_slice(&self.role.to_le_bytes());
        cfg
    }
}

impl VirtioDevice for AppleVirtioBlk {
    fn debug_label(&self) -> String {
        format!("apple-blk-{}", if self.role == 2 { "aux" } else { "root" })
    }

    fn keep_rds(&self) -> Vec<RawDescriptor> {
        Vec::new()
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Block
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[MAX_QUEUE]
    }

    fn features(&self) -> u64 {
        self.features
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let cfg = self.config_bytes();
        let start = (offset as usize).min(cfg.len());
        let end = start.saturating_add(data.len()).min(cfg.len());
        let count = end - start;
        data[..count].copy_from_slice(&cfg[start..end]);
        data[count..].fill(0);
    }

    fn pci_address(&self) -> Option<PciAddress> {
        self.preferred_address
    }

    fn activate(
        &mut self,
        mem: GuestMemory,
        interrupt: Interrupt,
        mut queues: BTreeMap<usize, Queue>,
    ) -> Result<()> {
        let queue = queues
            .remove(&0)
            .ok_or_else(|| anyhow::anyhow!("missing apple-blk queue 0"))?;
        let drive = self.drive.clone();
        let overlay = self.overlay.clone();
        let name = self.debug_label();
        self.worker = Some(WorkerThread::start(name, move |kill_evt| {
            let Ok(wait_ctx) = WaitContext::build_with(&[
                (queue.event(), WorkerToken::Queue),
                (&kill_evt, WorkerToken::Kill),
            ]) else {
                return queue;
            };
            let mut vring = IndirectVring::from_queue(&queue);
            let (notify, res) = {
                let mut guard = overlay.lock().unwrap();
                vring.process_batch(&mem, &drive, &mut guard)
            };
            if let Err(e) = res {
                eprintln!("apple-blk ring error: {e:#}");
            }
            if notify {
                interrupt.signal_used_queue(queue.vector());
            }
            'wait: while let Ok(events) = wait_ctx.wait() {
                let mut should_notify = false;
                for event in events {
                    match event.token {
                        WorkerToken::Queue => {
                            let _ = queue.event().wait();
                            let (notify, res) = {
                                let mut guard = overlay.lock().unwrap();
                                vring.process_batch(&mem, &drive, &mut guard)
                            };
                            should_notify |= notify;
                            if let Err(e) = res {
                                eprintln!("apple-blk ring error: {e:#}");
                            }
                        }
                        WorkerToken::Kill => break 'wait,
                    }
                }
                if should_notify {
                    interrupt.signal_used_queue(queue.vector());
                }
            }
            queue
        }));
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            let _ = worker.stop();
        }
        Ok(())
    }
}

/// Thin `PciDevice` wrapper presenting `AppleVirtIOBlockStorage` PCI IDs (`106b:1a00`, class SCSI)
/// and appending the 14-byte Apple vendor capability (`[9, 0, 14, 9, 0x6b, 0x10, 1]`) after
/// crosvm's capabilities while delegating BARs, `ioeventfd`s, and MSI-X to `VirtioPciDevice`.
pub struct AppleBlkPci {
    inner: VirtioPciDevice,
    caps: Option<(usize, usize)>,
}

impl AppleBlkPci {
    pub fn new(inner: VirtioPciDevice) -> Self {
        Self { inner, caps: None }
    }
}

impl Suspendable for AppleBlkPci {}

impl PciDevice for AppleBlkPci {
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

#[cfg(test)]
mod tests {
    use super::*;
    use base::Tube;
    use vm_control::api::VmMemoryClient;

    #[test]
    fn apple_blk_pci_exposes_vendor_id_role_and_ordered_capabilities() -> Result<()> {
        let file = tempfile::NamedTempFile::new_in(env!("CARGO_MANIFEST_DIR"))?;
        file.as_file().set_len(32 << 20)?;
        let drive = Arc::new(Drive::aux(file.path())?);
        let blk = AppleVirtioBlk::new(drive, 2, PciAddress::new(0, 0, 2, 0).ok());

        assert_ne!(blk.features() & (1 << VIRTIO_RING_F_INDIRECT_DESC), 0);
        let mut role_bytes = [0u8; 4];
        blk.read_config(60, &mut role_bytes);
        assert_eq!(u32::from_le_bytes(role_bytes), 2);

        let mem = GuestMemory::new(&[(Gpa(crate::kvm::RAM), 0x10000)])?;
        let (_msi_host, msi_dev) = Tube::pair()?;
        let (_io_host, io_dev) = Tube::pair()?;
        let (_ctrl_host, ctrl_dev) = Tube::pair()?;
        let vpci = VirtioPciDevice::new(
            mem,
            Box::new(blk),
            msi_dev,
            true,
            None,
            VmMemoryClient::new(io_dev),
            ctrl_dev,
        )?;
        let mut dev = AppleBlkPci::new(vpci);
        let mut alloc = crate::pci_bus::create_system_allocator()?;
        dev.allocate_address(&mut alloc)?;
        dev.allocate_io_bars(&mut alloc)?;
        dev.register_device_capabilities()?;

        assert_eq!(dev.read_config_register(0), 0x1a00_106b);
        assert_eq!(dev.read_config_register(2), 0x0100_0001);

        let cfg_byte = |dev: &AppleBlkPci, offset: usize| -> u8 {
            dev.read_config_register(offset / 4).to_le_bytes()[offset % 4]
        };
        let mut ptr = cfg_byte(&dev, 0x34) as usize;
        assert!(ptr >= 0x40);
        let mut prev = 0usize;
        let mut found_apple_cap = false;
        while ptr != 0 {
            assert!(ptr > prev, "capabilities must increase monotonically");
            if cfg_byte(&dev, ptr) == 9
                && cfg_byte(&dev, ptr + 2) == 14
                && cfg_byte(&dev, ptr + 3) == 9
                && cfg_byte(&dev, ptr + 4) == 0x6b
                && cfg_byte(&dev, ptr + 5) == 0x10
            {
                found_apple_cap = true;
            }
            prev = ptr;
            ptr = cfg_byte(&dev, ptr + 1) as usize;
        }
        assert!(found_apple_cap, "missing Apple block vendor capability");
        Ok(())
    }

    #[test]
    fn indirect_vring_writes_reads_and_flushes_apple_barrier() -> Result<()> {
        let file = tempfile::NamedTempFile::new_in(env!("CARGO_MANIFEST_DIR"))?;
        file.as_file().set_len(32 << 20)?;
        let drive = Drive::aux(file.path())?;
        let mut overlay = Overlay::default();
        let base = crate::kvm::RAM;
        let mem = GuestMemory::new(&[(Gpa(base), 0x20000)])?;

        let mut vring = IndirectVring {
            size: 8,
            desc: base,
            avail: base + 0x1000,
            used: base + 0x2000,
            next: 0,
        };
        let indirect_table = base + 0x3000;
        let hdr_addr = base + 0x4000;
        let data_addr = base + 0x5000;
        let status_addr = base + 0x6000;

        let write_desc = |table: u64, idx: u64, addr: u64, len: u32, flags: u16, next: u16| {
            let mut d = [0u8; 16];
            d[..8].copy_from_slice(&addr.to_le_bytes());
            d[8..12].copy_from_slice(&len.to_le_bytes());
            d[12..14].copy_from_slice(&flags.to_le_bytes());
            d[14..16].copy_from_slice(&next.to_le_bytes());
            mem.write_all_at_addr(&d, Gpa(table + idx * 16)).unwrap();
        };

        // Indirect write (VIRTIO_BLK_T_OUT = 1) at sector 4
        let mut hdr = [0u8; 16];
        hdr[..4].copy_from_slice(&1u32.to_le_bytes());
        hdr[8..16].copy_from_slice(&4u64.to_le_bytes());
        mem.write_all_at_addr(&hdr, Gpa(hdr_addr))?;
        mem.write_all_at_addr(&[0xa5u8; 512], Gpa(data_addr))?;
        write_desc(vring.desc, 0, indirect_table, 48, 4, 0);
        write_desc(indirect_table, 0, hdr_addr, 16, 1, 1);
        write_desc(indirect_table, 1, data_addr, 512, 1, 2);
        write_desc(indirect_table, 2, status_addr, 1, 2, 0);
        mem.write_all_at_addr(&0u16.to_le_bytes(), Gpa(vring.avail + 4))?;
        mem.write_all_at_addr(&1u16.to_le_bytes(), Gpa(vring.avail + 2))?;
        assert!(vring.process(&mem, &drive, &mut overlay)?);
        let mut st = [0xffu8; 1];
        mem.read_exact_at_addr(&mut st, Gpa(status_addr))?;
        assert_eq!(st[0], VIRTIO_BLK_S_OK);

        // Indirect read back (VIRTIO_BLK_T_IN = 0) at sector 4
        hdr[..4].copy_from_slice(&0u32.to_le_bytes());
        mem.write_all_at_addr(&hdr, Gpa(hdr_addr))?;
        mem.write_all_at_addr(&[0u8; 512], Gpa(data_addr))?;
        write_desc(indirect_table, 1, data_addr, 512, 1 | 2, 2);
        mem.write_all_at_addr(&0u16.to_le_bytes(), Gpa(vring.avail + 6))?;
        mem.write_all_at_addr(&2u16.to_le_bytes(), Gpa(vring.avail + 2))?;
        assert!(vring.process(&mem, &drive, &mut overlay)?);
        let mut out = [0u8; 512];
        mem.read_exact_at_addr(&mut out, Gpa(data_addr))?;
        assert_eq!(out, [0xa5u8; 512]);
        Ok(())
    }

    #[test]
    fn indirect_vring_publishes_completed_requests_before_malformed_descriptor() -> Result<()> {
        let file = tempfile::NamedTempFile::new_in(env!("CARGO_MANIFEST_DIR"))?;
        file.as_file().set_len(32 << 20)?;
        let drive = Drive::aux(file.path())?;
        let mut overlay = Overlay::default();
        let base = crate::kvm::RAM;
        let mem = GuestMemory::new(&[(Gpa(base), 0x20000)])?;

        let mut vring = IndirectVring {
            size: 8,
            desc: base,
            avail: base + 0x1000,
            used: base + 0x2000,
            next: 0,
        };
        let indirect_table = base + 0x3000;
        let hdr_addr = base + 0x4000;
        let data_addr = base + 0x5000;
        let status_addr = base + 0x6000;

        let write_desc = |table: u64, idx: u64, addr: u64, len: u32, flags: u16, next: u16| {
            let mut d = [0u8; 16];
            d[..8].copy_from_slice(&addr.to_le_bytes());
            d[8..12].copy_from_slice(&len.to_le_bytes());
            d[12..14].copy_from_slice(&flags.to_le_bytes());
            d[14..16].copy_from_slice(&next.to_le_bytes());
            mem.write_all_at_addr(&d, Gpa(table + idx * 16)).unwrap();
        };

        let mut hdr = [0u8; 16];
        hdr[..4].copy_from_slice(&1u32.to_le_bytes());
        hdr[8..16].copy_from_slice(&4u64.to_le_bytes());
        mem.write_all_at_addr(&hdr, Gpa(hdr_addr))?;
        mem.write_all_at_addr(&[0x5au8; 512], Gpa(data_addr))?;
        mem.write_all_at_addr(&[0xffu8], Gpa(status_addr))?;
        write_desc(vring.desc, 0, indirect_table, 48, 4, 0);
        write_desc(indirect_table, 0, hdr_addr, 16, 1, 1);
        write_desc(indirect_table, 1, data_addr, 512, 1, 2);
        write_desc(indirect_table, 2, status_addr, 1, 2, 0);

        mem.write_all_at_addr(&0u16.to_le_bytes(), Gpa(vring.avail + 4))?;
        mem.write_all_at_addr(&99u16.to_le_bytes(), Gpa(vring.avail + 6))?;
        mem.write_all_at_addr(&2u16.to_le_bytes(), Gpa(vring.avail + 2))?;

        let (notify, res) = vring.process_batch(&mem, &drive, &mut overlay);
        assert!(notify);
        assert!(res.is_err());
        assert_eq!(vring.next, 1);
        let mut used_idx_raw = [0u8; 2];
        mem.read_exact_at_addr(&mut used_idx_raw, Gpa(vring.used + 2))?;
        assert_eq!(u16::from_le_bytes(used_idx_raw), 1);
        let mut st = [0xffu8; 1];
        mem.read_exact_at_addr(&mut st, Gpa(status_addr))?;
        assert_eq!(st[0], VIRTIO_BLK_S_OK);
        Ok(())
    }
}
