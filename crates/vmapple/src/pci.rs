//! VMApple virtio-blk and virtio-net PCI endpoints on bus zero. BAR1 contains
//! MSI-X. BAR4/5 contains common, ISR, block and queue notification pages.
mod keyboard;
mod xhci;
use crate::input::Input;
use crate::{
    bdif::Drive,
    block::{MAX_QUEUE, MAX_SEGMENT, MAX_SEGMENTS, Overlay, Queue},
    kvm,
};
use anyhow::{Result, bail, ensure};
use hypervisor::{IoOperation, IoParams, Vm, kvm::KvmVm};
use vm_memory::GuestMemory;

const ECAM: u64 = 0x4000_0000;
const BAR1: usize = 0x14;
const BAR4: usize = 0x20;
const MSIX: usize = 0x98;
const MSIX_ENABLE: u8 = 0x80;
const MSIX_MASK: u8 = 0x40;
const FEATURES: u64 = (1 << 32) | (1 << 28) | (1 << 9) | (1 << 6) | (1 << 2) | (1 << 1); // VERSION_1, INDIRECT_DESC, FLUSH, BLK_SIZE, SEG_MAX, SIZE_MAX
const VECTORS: usize = 5;

fn word(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().unwrap())
}
fn dword(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}
fn qword(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}
fn set32(data: &mut [u8], at: usize, val: u32) {
    data[at..at + 4].copy_from_slice(&val.to_le_bytes())
}

fn access(data: &mut [u8], at: usize, op: IoOperation<'_>) -> Result<bool> {
    match op {
        IoOperation::Read(buf) => {
            buf.copy_from_slice(
                data.get(at..at + buf.len())
                    .ok_or_else(|| anyhow::anyhow!("register read out of range"))?,
            );
            Ok(false)
        }
        IoOperation::Write(buf) => {
            data.get_mut(at..at + buf.len())
                .ok_or_else(|| anyhow::anyhow!("register write out of range"))?
                .copy_from_slice(buf);
            Ok(true)
        }
    }
}

fn config() -> [u8; 256] {
    let mut cfg = [0; 256];
    set32(&mut cfg, 0, 0x1a00_106b);
    cfg[6] = 0x10; // capabilities list
    set32(&mut cfg, 8, 0x0100_0001); // SCSI class, revision 1
    cfg[BAR4] = 0xc;
    set32(&mut cfg, 0x2c, 0x1100_1af4);
    cfg[0x34] = 0x40;
    cfg[0x3d] = 1;
    // Apple walks the vendor capabilities in increasing address order.
    for (base, kind, offset, next) in [
        (0x40, 1, 0, 0x50),
        (0x50, 3, 0x1000, 0x60),
        (0x60, 4, 0x2000, 0x70),
        (0x70, 2, 0x3000, 0x84),
    ] {
        cfg[base..base + 5].copy_from_slice(&[9, next, if kind == 2 { 20 } else { 16 }, kind, 4]);
        set32(&mut cfg, base + 8, offset);
        set32(&mut cfg, base + 12, 0x1000);
    }
    set32(&mut cfg, 0x80, 4);
    cfg[0x84..0x88].copy_from_slice(&[9, MSIX as u8, 20, 5]);
    cfg[MSIX..MSIX + 4].copy_from_slice(&[0x11, 0xa4, 1, 0]);
    set32(&mut cfg, MSIX + 4, 1);
    set32(&mut cfg, MSIX + 8, 0x801);
    // Apple vendor capability for an unencrypted VirtualMac disk.
    cfg[0xa4..0xab].copy_from_slice(&[9, 0, 14, 9, 0x6b, 0x10, 1]);
    cfg
}

pub struct Pci {
    aux: Endpoint,
    root: Endpoint,
    net: Endpoint,
    audio: Option<Endpoint>,
    agent: Option<Endpoint>,
    usb: xhci::Xhci,
    touch: crate::touch::Touch,
    inputs: [Endpoint; 2],
}

impl Pci {
    pub fn new(aux: Drive, root: Drive) -> Self {
        Self {
            aux: Endpoint::new(aux, 2),
            root: Endpoint::new(root, 1),
            net: Endpoint::ethernet(),
            audio: None,
            agent: None,
            usb: xhci::Xhci::new(),
            touch: Default::default(),
            inputs: [Input::Tablet, Input::Mouse].map(Endpoint::input),
        }
    }

    pub fn input(&mut self, vm: &KvmVm, kind: Input, event: [u8; 8]) -> Result<()> {
        let dev = match kind {
            Input::Keyboard => return self.usb.input(vm, event),
            Input::Tablet => &mut self.inputs[0],
            Input::Mouse => &mut self.inputs[1],
            Input::Touch => {
                use crate::touch::Gesture;
                use vvv_bridge_proto::VirtioInputEvent as Event;
                return match self.touch.event(Event::from_le_bytes(event)) {
                    Some(Gesture::Zoom(zoom_in)) => self.usb.zoom(vm, zoom_in),
                    Some(Gesture::Scroll(steps)) => {
                        self.input(vm, Input::Mouse, Event::rel(8, steps).to_le_bytes())?;
                        self.input(vm, Input::Mouse, Event::SYN.to_le_bytes())
                    }
                    None => Ok(()),
                };
            }
        };
        if dev.common[20] & 4 != 0 && dev.qregs[0][4] == 1 {
            ensure!(dev.events.len() < 8192, "virtio input queue full");
            dev.events.push_back(event);
            if event[..2] == [0, 0] {
                dev.deliver(vm.get_memory(), 0)?;
                dev.interrupt(vm)?;
            }
        }
        Ok(())
    }

    pub fn connect_console(&mut self, console: crate::console::Console) {
        let mut cfg = config();
        set32(&mut cfg, 0, 0x1043_1af4);
        set32(&mut cfg, 8, 0x0780_0001);
        set32(&mut cfg, 0x2c, 0x0003_1af4);
        cfg[MSIX + 1] = 0;
        cfg[MSIX + 2] = 4;
        cfg[0xa4..].fill(0);
        let mut info = [0; 136];
        set32(&mut info, 4, 1);
        let mut dev = Endpoint::from_config(None, info, cfg);
        dev.console = Some(console);
        dev.reset();
        self.agent = Some(dev);
    }

    pub fn agent_sent(&mut self, vm: &KvmVm) -> Result<()> {
        let dev = self.agent.as_mut().unwrap();
        if dev.console.as_mut().unwrap().sent()
            && dev.cfg[4] & 4 != 0
            && dev.common[20] & 4 != 0
            && dev.qregs[1][4] == 1
        {
            dev.deliver(vm.get_memory(), 1)?;
            dev.interrupt(vm)?;
        }
        Ok(())
    }

    pub fn agent_input(&mut self, vm: &KvmVm, data: &[u8]) -> Result<bool> {
        let dev = self.agent.as_mut().unwrap();
        if !dev.console.as_mut().unwrap().enqueue(data) {
            return Ok(false);
        }
        if dev.cfg[4] & 4 != 0 && dev.common[20] & 4 != 0 && dev.qregs[0][4] == 1 {
            dev.deliver(vm.get_memory(), 0)?;
            dev.interrupt(vm)?;
        }
        Ok(true)
    }

    pub fn connect_sound(&mut self, sound: crate::sound::Sound) {
        let mut cfg = config();
        set32(&mut cfg, 0, 0x1059_1af4);
        set32(&mut cfg, 8, 0x0401_0001);
        set32(&mut cfg, 0x2c, 0x0019_1af4);
        cfg[MSIX + 1] = 0;
        cfg[MSIX + 2] = 4;
        cfg[0xa4..].fill(0);
        let mut info = [0; 136];
        set32(&mut info, 4, 1); // one playback stream
        set32(&mut info, 8, 1); // stereo channel map
        let mut dev = Endpoint::from_config(None, info, cfg);
        dev.sound = Some(sound);
        dev.reset();
        self.audio = Some(dev);
    }

    pub fn play_audio(&mut self, vm: &KvmVm) -> Result<Option<std::time::Duration>> {
        let dev = self.audio.as_mut().unwrap();
        if dev.cfg[4] & 4 == 0 || dev.common[20] & 4 == 0 {
            return Ok(None);
        }
        let (changed, delay) = dev.sound.as_mut().unwrap().process()?;
        for (index, completed) in changed.into_iter().enumerate() {
            if completed {
                dev.notify_queue(index)?;
            }
        }
        dev.interrupt(vm)?;
        Ok(delay)
    }

    pub fn connect_net(&mut self, mac: [u8; 6], mtu: u16, tx: crate::net::Sender) {
        self.net.blk[..6].copy_from_slice(&mac);
        self.net.blk[6] = 1; // VIRTIO_NET_S_LINK_UP
        self.net.blk[10..12].copy_from_slice(&mtu.to_le_bytes());
        self.net.tx = Some(tx);
    }

    pub fn link(&mut self, vm: &KvmVm, up: bool) -> Result<()> {
        let dev = &mut self.net;
        if dev.blk[6] != u8::from(up) {
            dev.blk[6] = u8::from(up);
            dev.common[21] = dev.common[21].wrapping_add(1);
            let vector = word(&dev.common, 16);
            if dev.common[20] & 4 != 0 && dev.features[0] & (1 << 16) != 0 {
                dev.isr |= 2;
                if vector <= u16::from(dev.cfg[MSIX + 2]) {
                    dev.pending |= 1 << vector;
                    dev.interrupt(vm)?;
                }
            }
        }
        Ok(())
    }

    pub fn receive(&mut self, vm: &KvmVm, frame: &[u8]) -> Result<()> {
        let dev = &mut self.net;
        if dev.cfg[4] & 4 != 0
            && dev.common[20] & 4 != 0
            && dev.qregs[0][4] == 1
            && dev.queues[0].receive(vm.get_memory(), frame)?
        {
            dev.notify_queue(0)?;
            dev.interrupt(vm)?;
        }
        Ok(())
    }

    pub fn bdif(&self, aux: bool) -> &Drive {
        if aux { &self.aux.disk } else { &self.root.disk }
            .as_ref()
            .unwrap()
    }

    pub fn access(&mut self, vm: &KvmVm, io: IoParams<'_>) -> Result<()> {
        let addr = io.address;
        let mem = vm.get_memory();
        if addr < 0x5000_0000 {
            let bdf = (addr - ECAM) >> 12;
            let at = (addr & 0xfff) as usize;
            let dev = match bdf {
                16 => &mut self.aux,
                24 => &mut self.root,
                32 => &mut self.net,
                40 => return self.usb.config(at, io.operation),
                72 if self.agent.is_some() => self.agent.as_mut().unwrap(),
                64 if self.audio.is_some() => self.audio.as_mut().unwrap(),
                48 | 56 => &mut self.inputs[(bdf as usize - 48) / 8],
                _ => {
                    if let IoOperation::Read(bytes) = io.operation {
                        bytes.fill(0xff);
                    }
                    return Ok(());
                }
            };
            dev.ecam(mem, at, io.operation)?;
            return dev.interrupt(vm);
        }
        if let Some(at) = self.usb.offset(addr) {
            return self.usb.access(vm, at, io.operation);
        }
        for dev in [&mut self.aux, &mut self.root, &mut self.net]
            .into_iter()
            .chain(&mut self.inputs)
            .chain(&mut self.audio)
            .chain(&mut self.agent)
        {
            if dev.cfg[4] & 2 == 0 {
                continue;
            }
            let msix = addr.wrapping_sub(dword(&dev.cfg, BAR1) as u64);
            let regs = addr.wrapping_sub(qword(&dev.cfg, BAR4) & !0xf);
            if msix < 4096 {
                dev.msix(msix as usize, io.operation)?;
            } else if regs < 0x4000 {
                dev.regs(mem, regs as usize, io.operation)?;
            } else {
                continue;
            }
            return dev.interrupt(vm);
        }
        bail!("unmapped PCI MMIO {addr:#x}")
    }
}

struct Endpoint {
    tx: Option<crate::net::Sender>,
    sound: Option<crate::sound::Sound>,
    console: Option<crate::console::Console>,
    input: Option<Input>,
    events: std::collections::VecDeque<[u8; 8]>,
    disk: Option<Drive>,
    overlay: Overlay,
    cfg: [u8; 256],
    common: [u8; 64],
    blk: [u8; 136],
    table: [u8; VECTORS * 16],
    pending: u8,
    isr: u8,
    queues: [Queue; 4],
    qregs: [[u8; 32]; 4],
    features: [u32; 2],
}

impl Endpoint {
    fn new(disk: Drive, role: u32) -> Self {
        let mut blk = [0; 136];
        blk[..8].copy_from_slice(&(disk.len() / 512).to_le_bytes());
        set32(&mut blk, 8, MAX_SEGMENT);
        set32(&mut blk, 12, MAX_SEGMENTS);
        set32(&mut blk, 20, 512);
        blk[34] = 1;
        set32(&mut blk, 60, role);
        Self::from_config(Some(disk), blk, config())
    }

    // Start with link down. connect_net configures the link before vCPU startup.
    fn ethernet() -> Self {
        let mut cfg = config();
        set32(&mut cfg, 0, 0x1041_1af4);
        set32(&mut cfg, 8, 0x0200_0001);
        cfg[MSIX + 1] = 0;
        cfg[MSIX + 2] = 3;
        cfg[0xa4..].fill(0);
        let mut info = [0; 136];
        info[..6].copy_from_slice(&[0x52, 0x54, 0, 0x76, 0x76, 0x76]);
        Self::from_config(None, info, cfg)
    }

    fn input(kind: Input) -> Self {
        let mut cfg = config();
        set32(&mut cfg, 0, 0x1052_1af4);
        set32(&mut cfg, 8, 0x0900_0001);
        set32(&mut cfg, 0x2c, 0x0012_1af4);
        cfg[MSIX + 1] = 0;
        cfg[MSIX + 2] = 3;
        cfg[0xa4..].fill(0);
        let mut dev = Self::from_config(None, [0; 136], cfg);
        dev.input = Some(kind);
        dev
    }

    fn from_config(disk: Option<Drive>, blk: [u8; 136], cfg: [u8; 256]) -> Self {
        let mut table = [0; VECTORS * 16];
        for entry in table.as_chunks_mut::<16>().0 {
            entry[12] = 1;
        }
        let mut dev = Self {
            tx: None,
            sound: None,
            console: None,
            input: None,
            events: Default::default(),
            disk,
            overlay: Overlay::default(),
            cfg,
            common: [0; 64],
            blk,
            table,
            pending: 0,
            isr: 0,
            queues: Default::default(),
            qregs: [[0; 32]; 4],
            features: [0; 2],
        };
        dev.reset();
        dev
    }

    fn reset(&mut self) {
        self.common.fill(0);
        self.events.clear();
        self.common[16..18].fill(0xff);
        self.common[18] = if let Some(sound) = &mut self.sound {
            sound.reset();
            4
        } else if self.console.is_some() {
            4
        } else if self.disk.is_some() {
            1
        } else {
            2
        };
        self.queues = Default::default();
        for (i, regs) in self.qregs.iter_mut().enumerate() {
            regs.fill(0);
            regs[..2].copy_from_slice(&MAX_QUEUE.to_le_bytes());
            regs[2..4].fill(0xff);
            regs[6] = i as u8;
        }
        self.features = [0; 2];
        self.pending = 0;
        self.isr = 0;
    }

    fn ecam(&mut self, mem: &GuestMemory, at: usize, op: IoOperation<'_>) -> Result<()> {
        if at >= 256 {
            if let IoOperation::Read(bytes) = op {
                bytes.fill(0);
            }
            return Ok(());
        }
        // Virtio PCI_CFG capability accesses BAR4 indirectly.
        if at == 0x94 && self.cfg[0x88] == 4 {
            let offset = dword(&self.cfg, 0x8c) as usize;
            let len = dword(&self.cfg, 0x90) as usize;
            if matches!(len, 1 | 2 | 4) && offset < 0x4000 {
                return self.regs(mem, offset, op);
            }
        }
        let mut incoming = self.cfg;
        if !access(&mut incoming, at, op)? {
            return Ok(());
        }
        self.cfg[4] = incoming[4] & 7;
        self.cfg[5] = incoming[5] & 4;
        self.cfg[0x3c] = incoming[0x3c];
        set32(&mut self.cfg, BAR1, dword(&incoming, BAR1) & !0xfff);
        set32(
            &mut self.cfg,
            BAR4,
            (dword(&incoming, BAR4) & !0x3fff) | 0xc,
        );
        self.cfg[BAR4 + 4..BAR4 + 8].copy_from_slice(&incoming[BAR4 + 4..BAR4 + 8]);
        self.cfg[MSIX + 3] = incoming[MSIX + 3] & 0xc0;
        self.cfg[0x88..0x94].copy_from_slice(&incoming[0x88..0x94]);
        Ok(())
    }

    fn msix(&mut self, at: usize, op: IoOperation<'_>) -> Result<()> {
        if at < self.table.len() {
            access(&mut self.table, at, op)?;
        } else if let IoOperation::Read(buf) = op {
            buf.fill(0);
            if at == 0x800 {
                buf[0] = self.pending;
            }
        }
        Ok(())
    }

    fn interrupt(&mut self, vm: &KvmVm) -> Result<()> {
        if self.pending == 0 || self.cfg[MSIX + 3] & (MSIX_ENABLE | MSIX_MASK) != MSIX_ENABLE {
            return Ok(());
        }
        for (i, entry) in self.table.as_chunks::<16>().0.iter().enumerate() {
            let bit = 1 << i;
            if self.pending & bit != 0 && entry[12] & 1 == 0 {
                let address = qword(entry, 0);
                ensure!(address == 0x1fff_0040, "unexpected MSI target {address:#x}");
                kvm::signal_msi(vm, dword(entry, 8))?;
                self.pending &= !bit;
            }
        }
        Ok(())
    }

    fn regs(&mut self, mem: &GuestMemory, at: usize, op: IoOperation<'_>) -> Result<()> {
        match at {
            0..=0x3f => self.common_access(mem, at, op)?,
            0x1000 => {
                if let IoOperation::Read(bytes) = op {
                    bytes.fill(0);
                    bytes[0] = std::mem::take(&mut self.isr);
                }
            }
            0x2000..=0x2087 if self.input.is_some() => {
                if access(&mut self.blk, at - 0x2000, op)? {
                    self.input.unwrap().query(&mut self.blk);
                }
            }
            0x2000..=0x207f => {
                if let IoOperation::Read(buf) = op {
                    access(&mut self.blk, at - 0x2000, IoOperation::Read(buf))?;
                }
            }
            0x3000 | 0x3004 | 0x3008 | 0x300c => {
                if let IoOperation::Write(_) = op {
                    let q = (at - 0x3000) / 4;
                    self.deliver(mem, q)?;
                }
            }
            _ => bail!("unsupported virtio offset {at:#x} {op:?}"),
        }
        Ok(())
    }

    fn deliver(&mut self, mem: &GuestMemory, q: usize) -> Result<()> {
        let regs = &self.qregs[q];
        ensure!(
            self.cfg[4] & 4 != 0 && self.common[20] & 4 != 0 && regs[4] == 1,
            "inactive virtqueue"
        );
        let notify = match &self.disk {
            Some(disk) => self.queues[q].kick(mem, disk, &mut self.overlay)?,
            None if self.console.is_some() => {
                let console = self.console.as_mut().unwrap();
                let changed = console.kick(mem, &mut self.queues, q)?;
                if q == 3 && self.qregs[2][4] == 1 && console.kick(mem, &mut self.queues, 2)? {
                    self.notify_queue(2)?;
                }
                changed
            }
            None if self.sound.is_some() => {
                self.sound.as_ref().unwrap().kick();
                false
            }
            None if self.input.is_some() && q == 0 => {
                self.queues[q].write_events(mem, &mut self.events)?
            }
            None if q == 1 && self.tx.is_some() => {
                self.queues[q].transmit(mem, self.tx.as_ref().unwrap())?
            }
            None if q == 1 => self.queues[q].drop_tx(mem)?,
            None => false,
        };
        if notify {
            self.notify_queue(q)?;
        }
        Ok(())
    }

    fn notify_queue(&mut self, q: usize) -> Result<()> {
        self.isr |= 1;
        let vector = word(&self.qregs[q], 2) as usize;
        ensure!(
            vector <= self.cfg[MSIX + 2] as usize,
            "no MSI-X queue vector {vector}"
        );
        self.pending |= 1 << vector;
        Ok(())
    }

    fn common_access(&mut self, mem: &GuestMemory, at: usize, op: IoOperation<'_>) -> Result<()> {
        let mut regs = self.common;
        let features = if self.disk.is_some() {
            FEATURES
        } else if self.console.is_some() {
            (1 << 32) | (1 << 1) // MULTIPORT
        } else if self.input.is_some() || self.sound.is_some() {
            1 << 32
        } else {
            // VERSION_1, MAC, STATUS and optional MTU. No checksum or GSO offloads.
            (1 << 32) | (1 << 5) | (1 << 16) | if self.tx.is_some() { 1 << 3 } else { 0 }
        };
        let select = dword(&regs, 0);
        let offered = match select {
            0 => features as u32,
            1 => (features >> 32) as u32,
            _ => 0,
        };
        set32(&mut regs, 4, offered);
        let page = dword(&regs, 8) as usize;
        set32(&mut regs, 12, self.features.get(page).copied().unwrap_or(0));
        let index = word(&regs, 22) as usize;
        let valid = index < regs[18] as usize;
        if valid {
            regs[24..56].copy_from_slice(&self.qregs[index]);
        }
        if !access(&mut regs, at, op)? {
            return Ok(());
        }
        match at {
            0 | 8 | 16 | 22 => {}
            12 => {
                if let Some(v) = self.features.get_mut(page) {
                    *v = dword(&regs, 12);
                }
            }
            20 => {
                if regs[20] == 0 {
                    self.reset();
                    return Ok(());
                }
                if regs[20] & 8 != 0 {
                    let guest = u64::from(self.features[0]) | (u64::from(self.features[1]) << 32);
                    if guest & !features != 0 || guest & (1 << 32) == 0 {
                        regs[20] &= !8;
                    }
                }
            }
            24 | 26 | 28 | 32 | 36 | 40 | 44 | 48 | 52 => {
                if !valid {
                    return Ok(());
                }
                if at == 28 && word(&regs, 28) == 1 {
                    self.queues[index] = Queue::default();
                    self.queues[index].size = word(&regs, 24);
                    self.queues[index].desc = qword(&regs, 32);
                    self.queues[index].avail = qword(&regs, 40);
                    self.queues[index].used = qword(&regs, 48);
                    self.queues[index].validate(mem)?;
                    if let Some(sound) = &mut self.sound {
                        sound.enable(index, &self.queues[index])?;
                    }
                }
            }
            _ => bail!("unsupported common register write {at:#x}"),
        }
        self.common[..24].copy_from_slice(&regs[..24]);
        if at >= 24 {
            self.qregs[index].copy_from_slice(&regs[24..56]);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_memory::GuestAddress;

    #[test]
    fn offline_ethernet_has_separate_rx_and_tx_queues() -> Result<()> {
        let mem = GuestMemory::new(&[(GuestAddress(kvm::RAM), 0x10000)])?;
        let mut net = Endpoint::ethernet();
        assert_eq!(dword(&net.cfg, 0), 0x1041_1af4);
        assert_eq!(word(&net.common, 18), 2);
        assert_eq!(word(&net.blk, 6), 0);
        net.common_access(&mem, 22, IoOperation::Write(&1u16.to_le_bytes()))?;
        net.common_access(&mem, 26, IoOperation::Write(&3u16.to_le_bytes()))?;
        assert_eq!(word(&net.qregs[1], 2), 3);
        assert_eq!(word(&net.qregs[0], 2), u16::MAX);
        net.reset();
        assert_eq!(word(&net.qregs[1], 2), u16::MAX);
        Ok(())
    }

    #[test]
    fn apple_caps_bar_probes_and_queue_reset() -> Result<()> {
        let file = tempfile::NamedTempFile::new_in(env!("CARGO_MANIFEST_DIR"))?;
        file.as_file().set_len(32 << 20)?;
        let pci = Pci::new(Drive::aux(file.path())?, Drive::root(file.path())?);
        let mem = GuestMemory::new(&[(GuestAddress(kvm::RAM), 0x10000)])?;
        for (mut dev, role) in [(pci.aux, 2), (pci.root, 1)] {
            assert_eq!(dword(&dev.cfg, 0), 0x1a00_106b);
            assert_eq!(dword(&dev.blk, 60), role);
            let mut cap = dev.cfg[0x34];
            for next in [0x40, 0x50, 0x60, 0x70, 0x84, 0x98, 0xa4] {
                assert_eq!(cap, next);
                cap = dev.cfg[cap as usize + 1];
            }
            assert_eq!(cap, 0);
            dev.ecam(&mem, BAR4, IoOperation::Write(&[0xff; 4]))?;
            assert_eq!(dword(&dev.cfg, BAR4), 0xffff_c00c);
            dev.ecam(&mem, BAR1, IoOperation::Write(&[0xff; 4]))?;
            assert_eq!(dword(&dev.cfg, BAR1), 0xffff_f000);
            dev.common_access(&mem, 22, IoOperation::Write(&1u16.to_le_bytes()))?;
            let mut size = [1; 2];
            dev.common_access(&mem, 24, IoOperation::Read(&mut size))?;
            assert_eq!(size, [0; 2]);
            dev.common_access(&mem, 20, IoOperation::Write(&[0]))?;
            assert_eq!(word(&dev.qregs[0], 0), MAX_QUEUE);
            assert_eq!(word(&dev.qregs[0], 2), u16::MAX);
        }
        Ok(())
    }
}
