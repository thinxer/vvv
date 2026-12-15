//! Minimal single-slot PCI xHCI 1.0 USB HID boot keyboard (`PciDevice` behind crosvm `PciRoot`).
//!
//! Darwin 27.2's `AppleUserHIDDrivers.dext` (`"HID Keyboard Driver"`) requires the passive IOKit
//! match key `"HIDDefaultBehavior"`, which `AppleVirtIOInputKeyboard` omits on `IOHIDInterface`
//! while `"USBHostFamily Override Generic Keyboard"` injects on USB boot keyboards
//! (`bInterfaceClass = 3, bInterfaceSubClass = 1, bInterfaceProtocol = 1`). Pointer devices
//! (`AppleVirtIOInputTrackpad` and `AppleVirtIOInputMouse`) do not require `"HIDDefaultBehavior"`
//! and use crosvm's native `virtio-input` devices directly.
use crate::kvm;
use anyhow::{Result, bail, ensure};
use base::{AsRawDescriptor, Event, RawDescriptor, Tube};
use devices::{
    BarRange, PciAddress, PciBarConfiguration, PciBarIndex, PciBarPrefetchable, PciBarRegionType,
    PciDevice, PciDeviceError, Suspendable,
};
use resources::{Alloc, AllocOptions, SystemAllocator};
use std::{
    collections::VecDeque,
    io::Read,
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{Ordering, fence},
    },
    thread,
    time::Instant,
};
use sync::Mutex;
use vm_control::{DeviceId, PciId, VmIrqRequest, VmIrqResponse};
use vm_memory::{GuestAddress as Gpa, GuestMemory};

const BAR0_SIZE: u64 = 0x4000;
const PORT: usize = 0x450;
const IMAN: usize = 0x1020;
const ERST: usize = 0x1030;
const MSI: usize = 0x3000;
const CMD: usize = 0x40;
const STS: usize = 0x44;
const CRCR: usize = 0x58;
const DCBAA: usize = 0x70;
const IOC: u32 = 32;

const REPORT: &[u8] = &[
    0x05, 1, 0x09, 6, 0xa1, 1, 0x05, 7, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 8,
    0x81, 2, 0x95, 1, 0x75, 8, 0x81, 1, 0x95, 5, 0x75, 1, 0x05, 8, 0x19, 1, 0x29, 5, 0x91, 2, 0x95,
    1, 0x75, 3, 0x91, 1, 0x95, 6, 0x75, 8, 0x15, 0, 0x26, 0xff, 0, 0x05, 7, 0x19, 0, 0x29, 0xff,
    0x81, 0, 0xc0,
];
const CONFIG: &[u8] = &[
    9,
    2,
    34,
    0,
    1,
    1,
    0,
    0x80,
    25,
    9,
    4,
    0,
    0,
    1,
    3,
    1,
    1,
    0,
    9,
    0x21,
    0x11,
    1,
    0,
    1,
    0x22,
    REPORT.len() as u8,
    0,
    7,
    5,
    0x81,
    3,
    8,
    0,
    8,
];

#[derive(Default)]
struct Keyboard {
    reports: VecDeque<[u8; 8]>,
    held: Vec<u8>,
    last: [u8; 8],
    idle: u8,
    protocol: u8,
}

impl Keyboard {
    fn control(&mut self, setup: [u8; 8]) -> Option<Vec<u8>> {
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        let bytes: &[u8] = match (setup[0], setup[1]) {
            (0x80 | 0x81, 6) => match value {
                0x100 => &[
                    18, 1, 0, 2, 0, 0, 0, 8, 0xf4, 0x1a, 0x01, 0x10, 1, 0, 1, 2, 0, 1,
                ],
                0x200 => CONFIG,
                0x300 => &[4, 3, 9, 4],
                0x301 | 0x302 => {
                    let text = if value == 0x301 {
                        "crosvm-vmapple"
                    } else {
                        "crosvm-vmapple USB Keyboard"
                    };
                    let mut descriptor = vec![2 + text.len() as u8 * 2, 3];
                    for c in text.encode_utf16() {
                        descriptor.extend(c.to_le_bytes());
                    }
                    return Some(descriptor);
                }
                0x2100 => &CONFIG[18..27],
                0x2200 => REPORT,
                _ => return None,
            },
            (0x80..=0x82, 0) => &[0, 0],
            (0x80, 8) => &[1],
            (0x81, 10) => &[0],
            (0x00..=0x02, 1 | 3 | 5 | 9 | 11) | (0x21, 9) => &[],
            (0x21, 10) => {
                self.idle = setup[3];
                &[]
            }
            (0x21, 11) => {
                self.protocol = setup[2];
                &[]
            }
            (0xa1, 1) => &self.last,
            (0xa1, 2) => std::slice::from_ref(&self.idle),
            (0xa1, 3) => std::slice::from_ref(&self.protocol),
            _ => return None,
        };
        Some(bytes.to_vec())
    }

    fn event(&mut self, event: [u8; 8]) {
        match u16::from_le_bytes([event[0], event[1]]) {
            1 => {
                let code = u16::from_le_bytes([event[2], event[3]]);
                let key = usage(code);
                if key == 0 {
                    return;
                }
                self.held.retain(|&k| k != key);
                if event[4] != 0 {
                    self.held.push(key);
                }
            }
            0 => {
                let mut report = [0; 8];
                let mut next = 2;
                for &key in &self.held {
                    if (224..232).contains(&key) {
                        report[0] |= 1 << (key - 224);
                    } else if next < 8 {
                        report[next] = key;
                        next += 1;
                    } else {
                        report[2..].fill(1);
                    }
                }
                if report != self.last {
                    self.last = report;
                    if self.reports.len() >= 256 {
                        self.reports.clear();
                    }
                    self.reports.push_back(report);
                }
            }
            _ => (),
        }
    }
}

fn usage(code: u16) -> u8 {
    // Linux evdev key codes to USB HID usage page 7.
    const KEYS: &[u8] = &[
        0, 41, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 45, 46, 42, 43, 20, 26, 8, 21, 23, 28, 24,
        12, 18, 19, 47, 48, 40, 224, 4, 22, 7, 9, 10, 11, 13, 14, 15, 51, 52, 53, 225, 49, 29, 27,
        6, 25, 5, 17, 16, 54, 55, 56, 229, 85, 226, 44, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67,
        83, 71, 95, 96, 97, 86, 92, 93, 94, 87, 89, 90, 91, 98, 99, 0, 148, 100, 68, 69, 135, 146,
        147, 138, 136, 139, 0, 88, 228, 84, 70, 230, 0, 74, 82, 75, 80, 79, 77, 81, 78, 73, 76, 0,
        127, 129, 128, 102, 103, 0, 72, 0, 133, 144, 145, 137, 227, 231, 101,
    ];
    match code {
        183..=194 => 104 + (code - 183) as u8,
        _ => KEYS.get(code as usize).copied().unwrap_or(0),
    }
}

fn dword(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(buf[at..at + 4].try_into().unwrap())
}

fn qword(buf: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(buf[at..at + 8].try_into().unwrap())
}

fn set32(buf: &mut [u8], at: usize, val: u32) {
    buf[at..at + 4].copy_from_slice(&val.to_le_bytes());
}

#[derive(Clone, Copy)]
struct Trb {
    at: u64,
    arg: u64,
    status: u32,
    flags: u32,
}

impl Trb {
    fn kind(self) -> u32 {
        (self.flags >> 10) & 63
    }
}

fn check(mem: &GuestMemory, at: u64, len: u64) -> Result<()> {
    ensure!(
        at >= kvm::RAM && mem.is_valid_range(Gpa(at), len),
        "invalid USB DMA {at:#x}+{len}"
    );
    Ok(())
}

fn read<const N: usize>(mem: &GuestMemory, at: u64) -> Result<[u8; N]> {
    check(mem, at, N as u64)?;
    let mut bytes = [0; N];
    mem.read_exact_at_addr(&mut bytes, Gpa(at))?;
    Ok(bytes)
}

fn write(mem: &GuestMemory, at: u64, data: &[u8]) -> Result<()> {
    if !data.is_empty() {
        check(mem, at, data.len() as u64)?;
        mem.write_all_at_addr(data, Gpa(at))?;
    }
    Ok(())
}

#[derive(Default, Clone, Copy)]
struct Ring(u64);

impl Ring {
    fn pop(&mut self, mem: &GuestMemory) -> Result<Option<Trb>> {
        for _ in 0..32 {
            let at = self.0 & !15;
            if at == 0 {
                return Ok(None);
            }
            let cycle = self.0 & 1;
            let raw = read::<16>(mem, at)?;
            let t = Trb {
                at,
                arg: qword(&raw, 0),
                status: dword(&raw, 8),
                flags: dword(&raw, 12),
            };
            if t.flags & 1 != cycle as u32 {
                return Ok(None);
            }
            if t.kind() != 6 {
                self.0 += 16;
                return Ok(Some(t));
            }
            self.0 = (t.arg & !15) | (cycle ^ u64::from(t.flags >> 1 & 1));
        }
        bail!("cyclic xHCI link chain")
    }
}

struct IrqRouteSlot {
    gsi: u32,
    irqfd: Event,
    addr: u64,
    data: u32,
}

struct XhciState {
    pci_address: Option<PciAddress>,
    cfg: [u8; 256],
    regs: Box<[u8; 0x4000]>,
    msi_tube: Tube,
    irqs: [Option<IrqRouteSlot>; 4],
    command: Ring,
    pipes: [Ring; 4],
    context: u64,
    producer: [u32; 4],
    cycle: [bool; 4],
    pending: [bool; 4],
    clock: Instant,
    keyboard: Keyboard,
}

impl XhciState {
    fn new(msi_tube: Tube) -> Self {
        let mut cfg = [0u8; 256];
        set32(&mut cfg, 0, 0x000d_1b36);
        set32(&mut cfg, 8, 0x0c03_3001);
        cfg[6] = 0x10;
        cfg[16] = 0x04; // 64-bit MMIO BAR0
        cfg[0x34] = 0x90;
        cfg[0x3d] = 1;
        cfg[0x60] = 0x30; // USB 3.0 SBRN
        cfg[0x90] = 0x11; // MSI-X capability
        cfg[0x92] = 3; // 4 vectors (N-1)
        set32(&mut cfg, 0x94, MSI as u32);
        set32(&mut cfg, 0x98, 0x3800);

        let mut this = Self {
            pci_address: None,
            cfg,
            regs: Box::new([0; 0x4000]),
            msi_tube,
            irqs: [None, None, None, None],
            command: Ring(0),
            pipes: Default::default(),
            context: 0,
            producer: [0; 4],
            cycle: [true; 4],
            pending: [false; 4],
            clock: Instant::now(),
            keyboard: Keyboard::default(),
        };
        // USB3 port 1 is empty. The boot keyboard is attached to USB2 port 2.
        for (at, val) in [
            (0, 0x0100_0040),
            (4, 0x0200_0401),
            (8, 15),
            (16, 0x0008_0001),
            (20, 0x2000),
            (24, 0x1000),
            (32, 0x0200_0402),
            (36, 0x2042_5355),
            (40, 0x102),
            (48, 0x0300_0002),
            (52, 0x2042_5355),
            (56, 0x101),
        ] {
            this.put(at, val);
        }
        for i in 0..4 {
            this.put(MSI + 16 * i + 12, 1);
        }
        this.reset();
        this
    }

    fn reset(&mut self) {
        self.regs[CMD..MSI].fill(0);
        self.put(STS, 1);
        self.put(0x48, 1);
        self.put(0x440, 0x2a0);
        self.put(PORT, 0x20681);
        self.command = Ring(0);
        self.pipes = Default::default();
        self.context = 0;
        self.producer = [0; 4];
        self.cycle = [true; 4];
        self.pending = [false; 4];
        self.clock = Instant::now();
    }

    fn get(&self, at: usize) -> u32 {
        dword(self.regs.as_slice(), at)
    }

    fn get64(&self, at: usize) -> u64 {
        qword(self.regs.as_slice(), at)
    }

    fn put(&mut self, at: usize, v: u32) {
        set32(self.regs.as_mut_slice(), at, v);
    }

    fn sync_msix_route(&mut self, idx: usize) -> Result<()> {
        let base = MSI + idx * 16;
        let addr = self.get64(base);
        let data = self.get(base + 8);
        let masked = self.cfg[0x93] & 0xc0 != 0x80 || self.get(base + 12) & 1 != 0;
        if masked || addr == 0 {
            return Ok(());
        }
        let pci_address = self.pci_address.unwrap_or_default();
        if self.irqs[idx].is_none() {
            let ev = Event::new()?;
            self.msi_tube.send(&VmIrqRequest::AllocateOneMsi {
                irqfd: ev.try_clone()?,
                device_id: DeviceId::PciDeviceId(PciId::new(0x1b36, 0x000d)),
                queue_id: idx,
                device_name: "usb-kbd".to_string(),
            })?;
            let gsi = match self.msi_tube.recv::<VmIrqResponse>()? {
                VmIrqResponse::AllocateOneMsi { gsi } => gsi,
                VmIrqResponse::Err(e) => bail!("AllocateOneMsi failed: {e}"),
                other => bail!("unexpected AllocateOneMsi response: {other:?}"),
            };
            self.irqs[idx] = Some(IrqRouteSlot {
                gsi,
                irqfd: ev,
                addr: 0,
                data: 0,
            });
        }
        let slot = self.irqs[idx].as_mut().unwrap();
        if slot.addr != addr || slot.data != data {
            self.msi_tube.send(&VmIrqRequest::AddMsiRoute {
                gsi: slot.gsi,
                msi_address: addr,
                msi_data: data,
                pci_address,
            })?;
            if let VmIrqResponse::Err(e) = self.msi_tube.recv::<VmIrqResponse>()? {
                bail!("AddMsiRoute failed: {e}");
            }
            slot.addr = addr;
            slot.data = data;
        }
        Ok(())
    }

    fn irq(&mut self) -> Result<()> {
        for i in 0..4 {
            let base = MSI + i * 16;
            let iman = IMAN + i * 32;
            if self.pending[i]
                && self.get(CMD) & 4 != 0
                && self.get(iman) & 2 != 0
                && self.cfg[0x93] & 0xc0 == 0x80
                && self.get(base + 12) & 1 == 0
            {
                self.sync_msix_route(i)?;
                if self.irqs[i].is_some() {
                    self.pending[i] = false;
                    self.put(iman, self.get(iman) & !1);
                    self.irqs[i].as_ref().unwrap().irqfd.signal()?;
                }
            }
        }
        Ok(())
    }

    fn post(
        &mut self,
        mem: &GuestMemory,
        i: usize,
        ptr: u64,
        status: u32,
        control: u32,
    ) -> Result<()> {
        ensure!(i < 4, "bad interrupter");
        let iman = IMAN + i * 32;
        if self.get(iman + 8) == 0 || self.get64(ERST + i * 32) == 0 {
            return Ok(());
        }
        let seg = read::<16>(mem, self.get64(ERST + i * 32) & !63)?;
        let size = dword(&seg, 8) & 0xffff;
        ensure!(self.producer[i] < size, "bad event ring length");
        let at = (qword(&seg, 0) & !63)
            .checked_add(u64::from(self.producer[i]) * 16)
            .ok_or_else(|| anyhow::anyhow!("event ring overflow"))?;
        check(mem, at, 16)?;
        mem.write_obj_at_addr(ptr, Gpa(at))?;
        mem.write_obj_at_addr(status, Gpa(at + 8))?;
        fence(Ordering::Release);
        mem.write_obj_at_addr_volatile(control | u32::from(self.cycle[i]), Gpa(at + 12))?;
        self.producer[i] += 1;
        if self.producer[i] == size {
            self.producer[i] = 0;
            self.cycle[i] = !self.cycle[i];
        }
        self.put(STS, self.get(STS) | 8);
        self.put(iman, self.get(iman) | 1);
        self.put(iman + 24, self.get(iman + 24) | 8);
        self.pending[i] = true;
        Ok(())
    }

    fn mmio_read(&mut self, at: usize, data: &mut [u8]) {
        if at == 0x1000 && data.len() == 4 {
            self.put(
                at,
                ((self.clock.elapsed().as_micros() / 125) & 0x3fff) as u32,
            );
        }
        let end = at.saturating_add(data.len()).min(self.regs.len());
        if at < end {
            let n = end - at;
            data[..n].copy_from_slice(&self.regs[at..end]);
            data[n..].fill(0);
        } else {
            data.fill(0);
        }
    }

    fn mmio_write(&mut self, mem: &GuestMemory, at: usize, data: &[u8]) -> Result<()> {
        ensure!(
            matches!(data.len(), 1 | 2 | 4 | 8)
                && at.is_multiple_of(4)
                && at + data.len() <= self.regs.len(),
            "invalid xHCI register write {at:#x}+{}",
            data.len()
        );
        if data.len() == 8 {
            self.mmio_write(mem, at, &data[..4])?;
            return self.mmio_write(mem, at + 4, &data[4..]);
        }
        let prev = self.get(at);
        self.regs[at..at + data.len()].copy_from_slice(data);
        let v = self.get(at);
        match at {
            CMD if v & 2 != 0 => self.reset(),
            CMD => {
                self.put(STS, (self.get(STS) & !1) | (!v & 1));
                if v & 1 != 0 && prev & 1 == 0 {
                    self.clock = Instant::now();
                    self.put(PORT, self.get(PORT) | 1 << 17);
                    self.put(STS, self.get(STS) | 16);
                    self.post(mem, 0, 2 << 24, 1 << 24, 34 << 10)?;
                }
            }
            STS => self.put(at, prev & !(v & 0x41c)),
            CRCR | 0x5c => self.command = Ring(self.get64(CRCR) & !0x3e),
            0x440 | PORT => {
                let mut port = prev & !(v & 0xfe0000);
                if at == PORT && v & 16 != 0 {
                    port = (port & !0x1e0) | 3 | (1 << 21);
                    self.put(STS, self.get(STS) | 16);
                    self.post(mem, 0, 2 << 24, 1 << 24, 34 << 10)?;
                }
                self.put(at, port);
            }
            IMAN | 0x1040 | 0x1060 | 0x1080 => self.put(at, (prev & !v & 1) | (v & 2)),
            0x1038 | 0x1058 | 0x1078 | 0x1098 => self.put(at, (v & !8) | (prev & !v & 8)),
            0x2000 => self.commands(mem)?,
            0x2004 if v & 255 == 1 => self.transfer(mem, 1)?,
            0x2004 if v & 255 == 3 => self.transfer(mem, 3)?,
            MSI..=0x303f => {
                let idx = (at - MSI) / 16;
                self.sync_msix_route(idx)?;
            }
            _ => {}
        }
        self.irq()
    }

    fn commands(&mut self, mem: &GuestMemory) -> Result<()> {
        for _ in 0..256 {
            let Some(t) = self.command.pop(mem)? else {
                return Ok(());
            };
            let kind = t.kind();
            let ep = (t.flags >> 16 & 31) as usize;
            let mut completion = 1;
            match kind {
                9 | 23 => (),
                10 | 17 => {
                    self.context = 0;
                    self.pipes = Default::default();
                }
                11..=13 => {
                    let input = read::<160>(mem, t.arg & !15)?;
                    let add = dword(&input, 4);
                    if kind == 11 {
                        let dcbaa = self.get64(DCBAA) & !63;
                        let slots = read::<16>(mem, dcbaa)?;
                        self.context = qword(&slots, 8) & !63;
                    }
                    check(mem, self.context, 128)?;
                    if add & 1 != 0 {
                        let mut slot = read::<32>(mem, self.context)?;
                        slot[..12].copy_from_slice(&input[32..44]);
                        if kind != 13 {
                            let state = if kind == 12 {
                                3
                            } else if t.flags & 512 != 0 {
                                1
                            } else {
                                2
                            };
                            set32(&mut slot, 12, state << 27 | u32::from(state > 1));
                        }
                        write(mem, self.context, &slot)?;
                    }
                    for i in [1, 3] {
                        if add & (1 << i) == 0 {
                            continue;
                        }
                        let offset = self.context + (i * 32) as u64;
                        let src = &input[32 + i * 32..64 + i * 32];
                        let mut pipe = read::<32>(mem, offset)?;
                        if kind == 13 {
                            pipe[6..8].copy_from_slice(&src[6..8]);
                        } else {
                            pipe.copy_from_slice(src);
                            pipe[0] = (pipe[0] & !7) | 1;
                            self.pipes[i] = Ring(qword(&pipe, 8));
                        }
                        write(mem, offset, &pipe)?;
                    }
                }
                14..=16 if matches!(ep, 1 | 3) && self.context != 0 => {
                    let at = self.context + 32 * ep as u64;
                    write(mem, at, &[3])?;
                    if kind == 16 {
                        self.pipes[ep] = Ring(t.arg);
                        write(mem, at + 8, &t.arg.to_le_bytes())?;
                    }
                }
                _ => completion = 5,
            }
            self.post(mem, 0, t.at, completion << 24, (33 << 10) | (1 << 24))?;
        }
        bail!("unbounded xHCI command batch")
    }

    fn transfer(&mut self, mem: &GuestMemory, ep: usize) -> Result<()> {
        if self.context == 0 || self.pipes[ep].0 == 0 {
            return Ok(());
        }
        let context = self.context + 32 * ep as u64;
        let mut data = vec![];
        let mut transferred = 0;
        let mut unsupported = false;
        for _ in 0..256 {
            let mut ring = self.pipes[ep];
            let Some(t) = ring.pop(mem)? else { break };
            let len = t.status & 0x1ffff;
            let mut code = 1;
            let mut rem = 0;
            let mut flags = (32 << 10) | (1 << 24) | ((ep as u32) << 16);
            let mut ptr = t.at;
            match t.kind() {
                2 if ep == 1 => {
                    let setup = t.arg.to_le_bytes();
                    let reply = self.keyboard.control(setup);
                    unsupported = reply.is_none();
                    data = reply.unwrap_or_default();
                    data.truncate(u16::from_le_bytes([setup[6], setup[7]]) as usize);
                }
                3 | 1 if ep == 1 => {
                    if t.flags & 0x10000 != 0 || t.kind() == 1 {
                        let n = (len as usize).min(data.len());
                        write(mem, t.arg, &data[..n])?;
                        transferred += n as u32;
                        rem = len - n as u32;
                        if rem > 0 {
                            code = 13;
                        }
                    } else {
                        transferred += len;
                    }
                }
                4 if ep == 1 => {}
                1 if ep == 3 => {
                    let Some(report) = self.keyboard.reports.pop_front() else {
                        break;
                    };
                    let n = 8.min(len);
                    write(mem, t.arg, &report[..n as usize])?;
                    transferred += n;
                    rem = len - n;
                    if rem != 0 {
                        code = 13;
                    }
                }
                7 => {
                    ptr = t.arg;
                    flags |= 4;
                    rem = transferred;
                }
                8 => {}
                _ => break,
            }
            self.pipes[ep] = ring;
            write(mem, context + 8, &ring.0.to_le_bytes())?;
            if unsupported && matches!(t.kind(), 3 | 4) {
                code = 6;
            }
            if code == 6 || t.flags & IOC != 0 || (code == 13 && t.flags & 4 != 0) {
                self.post(mem, (t.status >> 22) as usize, ptr, code << 24 | rem, flags)?;
                transferred = 0;
            }
            if code == 6 {
                write(mem, context, &[2])?;
                return Ok(());
            }
        }
        write(mem, context, &[1])
    }

    fn push_evdev(&mut self, mem: &GuestMemory, event: [u8; 8]) -> Result<()> {
        self.keyboard.event(event);
        if !self.keyboard.reports.is_empty() && self.get(CMD) & 1 != 0 {
            self.transfer(mem, 3)?;
            self.irq()?;
        }
        Ok(())
    }
}

pub struct UsbKeyboardPci {
    pci_address: Option<PciAddress>,
    bar0: Option<PciBarConfiguration>,
    mem: GuestMemory,
    state: Arc<Mutex<XhciState>>,
}

impl UsbKeyboardPci {
    pub fn new(mem: GuestMemory, msi_tube: Tube, mut socket: UnixStream) -> Result<Self> {
        let state = Arc::new(Mutex::new(XhciState::new(msi_tube)));
        let thread_mem = mem.clone();
        let thread_state = state.clone();
        thread::Builder::new()
            .name("usb-kbd".to_string())
            .spawn(move || {
                let mut event = [0u8; 8];
                while socket.read_exact(&mut event).is_ok() {
                    if let Err(e) = thread_state.lock().push_evdev(&thread_mem, event) {
                        eprintln!("usb-kbd transfer failed: {e:#}");
                        break;
                    }
                }
            })?;

        Ok(Self {
            pci_address: None,
            bar0: None,
            mem,
            state,
        })
    }
}

impl Suspendable for UsbKeyboardPci {}

impl PciDevice for UsbKeyboardPci {
    fn debug_label(&self) -> String {
        "usb-kbd".to_string()
    }

    fn allocate_address(
        &mut self,
        resources: &mut SystemAllocator,
    ) -> std::result::Result<PciAddress, PciDeviceError> {
        if self.pci_address.is_none() {
            self.pci_address = resources.allocate_pci(0, self.debug_label());
        }
        let addr = self
            .pci_address
            .ok_or(PciDeviceError::PciAllocationFailed)?;
        self.state.lock().pci_address = Some(addr);
        Ok(addr)
    }

    fn keep_rds(&self) -> Vec<RawDescriptor> {
        vec![self.state.lock().msi_tube.as_raw_descriptor()]
    }

    fn allocate_io_bars(
        &mut self,
        resources: &mut SystemAllocator,
    ) -> std::result::Result<Vec<BarRange>, PciDeviceError> {
        let address = self
            .pci_address
            .expect("allocate_address must precede allocate_io_bars");
        let bar_addr = resources
            .allocate_mmio(
                BAR0_SIZE,
                Alloc::PciBar {
                    bus: address.bus,
                    dev: address.dev,
                    func: address.func,
                    bar: 0,
                },
                "usb-kbd-bar0".to_string(),
                AllocOptions::new()
                    .max_address(u32::MAX.into())
                    .align(BAR0_SIZE),
            )
            .map_err(|e| PciDeviceError::IoAllocationFailed(BAR0_SIZE, e))?;
        let bar = PciBarConfiguration::new(
            0,
            BAR0_SIZE,
            PciBarRegionType::Memory64BitRegion,
            PciBarPrefetchable::NotPrefetchable,
        )
        .set_address(bar_addr);
        self.bar0 = Some(bar);
        self.state.lock().cfg[16..24].copy_from_slice(&(bar_addr | 4).to_le_bytes());

        Ok(vec![BarRange {
            addr: bar_addr,
            size: BAR0_SIZE,
            prefetchable: false,
        }])
    }

    fn get_bar_configuration(&self, bar_num: usize) -> Option<PciBarConfiguration> {
        match bar_num {
            0 => self.bar0,
            _ => None,
        }
    }

    fn read_config_register(&self, reg_idx: usize) -> u32 {
        let at = reg_idx * 4;
        let st = self.state.lock();
        if at + 4 <= st.cfg.len() {
            dword(&st.cfg, at)
        } else {
            0
        }
    }

    fn write_config_register(&mut self, reg_idx: usize, offset: u64, data: &[u8]) {
        let at = reg_idx * 4 + offset as usize;
        let mut st = self.state.lock();
        if at + data.len() > st.cfg.len() {
            return;
        }
        let mut cfg = st.cfg;
        cfg[at..at + data.len()].copy_from_slice(data);
        st.cfg[4] = cfg[4] & 7;
        st.cfg[5] = cfg[5] & 4;
        st.cfg[0x3c] = cfg[0x3c];
        let prev_msix = st.cfg[0x93];
        st.cfg[0x93] = cfg[0x93] & 0xc0;
        let bar_val = (qword(&cfg, 16) & !0x3fff) | 4;
        st.cfg[16..24].copy_from_slice(&bar_val.to_le_bytes());
        if let Some(bar) = self.bar0 {
            self.bar0 = Some(bar.set_address(bar_val & !0xf));
        }
        if st.cfg[0x93] != prev_msix {
            for i in 0..4 {
                let _ = st.sync_msix_route(i);
            }
            let _ = st.irq();
        }
    }

    fn read_bar(&mut self, bar_index: PciBarIndex, offset: u64, data: &mut [u8]) {
        if bar_index != 0 {
            data.fill(0);
            return;
        }
        self.state.lock().mmio_read(offset as usize, data);
    }

    fn write_bar(&mut self, bar_index: PciBarIndex, offset: u64, data: &[u8]) {
        if bar_index != 0 {
            return;
        }
        if let Err(e) = self
            .state
            .lock()
            .mmio_write(&self.mem, offset as usize, data)
        {
            eprintln!("usb-kbd MMIO write {offset:#x} failed: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chord_and_command_zoom_reports() {
        let mut k = Keyboard::default();
        for (code, down) in [(125, 1), (13, 1), (13, 0), (125, 0)] {
            k.event([1, 0, code, 0, down, 0, 0, 0]);
            k.event([0; 8]);
        }
        assert_eq!(k.reports[0], [8, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(k.reports[1], [8, 0, 46, 0, 0, 0, 0, 0]);
        assert_eq!(k.reports[2], [8, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(k.reports[3], [0; 8]);
    }
}
