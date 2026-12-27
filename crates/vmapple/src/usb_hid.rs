//! Minimal single-slot PCI xHCI 1.0 USB HID controller for a boot keyboard, mouse, touchscreen or trackpad (`PciDevice` behind crosvm `PciRoot`).
//!
//! Darwin 27.2's `AppleUserHIDDrivers.dext` (`"HID Keyboard Driver"`) requires the passive IOKit
//! match key `"HIDDefaultBehavior"`, which `AppleVirtIOInputKeyboard` omits on `IOHIDInterface`
//! while `"USBHostFamily Override Generic Keyboard"` injects on USB boot keyboards
//! (`bInterfaceClass = 3, bInterfaceSubClass = 1, bInterfaceProtocol = 1`).
//! The USB mouse uses independent interrupt endpoints for clicks and continuous scrolling.
mod mouse;
mod touch;
mod trackpad;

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
use vvv_bridge_proto::input::{EV_KEY, EV_SYN, SYN_REPORT, VirtioInputEvent};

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

const KEYBOARD_REPORT: &[u8] = &[
    0x05, 1, 0x09, 6, 0xa1, 1, 0x05, 7, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 8,
    0x81, 2, 0x95, 1, 0x75, 8, 0x81, 1, 0x95, 5, 0x75, 1, 0x05, 8, 0x19, 1, 0x29, 5, 0x91, 2, 0x95,
    1, 0x75, 3, 0x91, 1, 0x95, 6, 0x75, 8, 0x15, 0, 0x26, 0xff, 0, 0x05, 7, 0x19, 0, 0x29, 0xff,
    0x81, 0, 0xc0,
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Function {
    Keyboard,
    Touchscreen,
    Trackpad,
    Mouse,
}

impl Function {
    fn label(self) -> &'static str {
        match self {
            Self::Keyboard => "usb-kbd",
            Self::Trackpad => "usb-trackpad",
            Self::Touchscreen => "usb-touch",
            Self::Mouse => "usb-mouse",
        }
    }
}

enum Input {
    Keyboard { held: Vec<u8> },
    Touchscreen(touch::Touchscreen),
    Trackpad(trackpad::Pad),
    Mouse(mouse::Mouse),
}

struct Hid {
    function: Function,
    descriptor: Vec<u8>,
    reports: VecDeque<Vec<u8>>,
    precision_reports: VecDeque<Vec<u8>>,
    last: Vec<u8>,
    input: Input,
    idle: [u8; 2],
    protocol: u8,
}

fn enqueue(reports: &mut VecDeque<Vec<u8>>, report: &[u8]) {
    if reports.len() >= 256 {
        reports.clear();
    }
    reports.push_back(report.to_vec());
}

impl Hid {
    fn new(function: Function) -> Self {
        let (input, descriptor, last) = match function {
            Function::Keyboard => (
                Input::Keyboard { held: vec![] },
                KEYBOARD_REPORT.to_vec(),
                vec![0; 8],
            ),
            Function::Mouse => (
                Input::Mouse(mouse::Mouse::default()),
                mouse::DESCRIPTOR.to_vec(),
                vec![0; mouse::REPORT_SIZE],
            ),
            Function::Trackpad => (
                Input::Trackpad(trackpad::Pad::default()),
                trackpad::descriptor(),
                vec![0; trackpad::PACKET_SIZE],
            ),
            Function::Touchscreen => {
                let mut report = vec![0; touch::REPORT_SIZE];
                report[0] = touch::INPUT_ID;
                (
                    Input::Touchscreen(touch::Touchscreen::default()),
                    touch::descriptor(),
                    report,
                )
            }
        };
        Self {
            function,
            descriptor,
            last,
            reports: VecDeque::new(),
            precision_reports: VecDeque::new(),
            input,
            idle: [0; 2],
            protocol: 0,
        }
    }

    fn control(&mut self, setup: [u8; 8]) -> Option<Vec<u8>> {
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        let keyboard = self.function == Function::Keyboard;
        let (product, boot, protocol, interval, name) = match self.function {
            Function::Keyboard => (1, 1, 1, 8, "crosvm-vmapple USB Keyboard"),
            Function::Trackpad => (4, 1, 2, 1, "Magic Trackpad 2"),
            Function::Touchscreen => (2, 0, 0, 1, "crosvm-vmapple USB Touchscreen"),
            Function::Mouse => (3, 0, 0, 1, "crosvm-vmapple USB Mouse"),
        };
        let composite = self.function == Function::Mouse;
        let interface = if setup[0] & 0x1f == 1 {
            usize::from(u16::from_le_bytes([setup[4], setup[5]]))
        } else {
            0
        };
        if interface > usize::from(composite) {
            return None;
        }
        let descriptor = if interface == 1 {
            mouse::PRECISION_DESCRIPTOR
        } else {
            &self.descriptor
        };
        let hid_descriptor = |length: usize| {
            let [lo, hi] = (length as u16).to_le_bytes();
            [9, 0x21, 0x11, 1, 0, 1, 0x22, lo, hi]
        };
        if let Input::Mouse(mouse) = &self.input
            && (setup[0], setup[1], value) == (0xa1, 1, 0x100)
        {
            return Some(if interface == 0 {
                mouse.idle_report().to_vec()
            } else {
                vec![0; mouse::PRECISION_SIZE]
            });
        }
        if self.function == Function::Trackpad {
            match (setup[0], setup[1], value) {
                // USB identity required by AppleMultitouchTrackpadHIDEventDriver.
                (0x80, 6, 0x100) => {
                    return Some(vec![
                        18, 1, 0, 2, 0, 0, 0, 64, 0xac, 5, 0x65, 2, 0x10, 1, 1, 2, 0, 1,
                    ]);
                }
                (0x21, 9, 0x301 | 0x302) | (0x21, 11, _) => return Some(Vec::new()),
                (0xa1, 1, 0x300..=0x3ff) => {
                    if value == 0x300 && self.reports.is_empty() {
                        self.reports.push_back(trackpad::IDLE.to_vec());
                    }
                    return trackpad::feature(value as u8);
                }
                _ => {}
            }
        }
        let bytes: &[u8] = match (setup[0], setup[1]) {
            (0x80 | 0x81, 6) => match value {
                0x100 => &[
                    18, 1, 0, 2, 0, 0, 0, 8, 0xf4, 0x1a, product, 0x10, 1, 0, 1, 2, 0, 1,
                ],
                0x200 => {
                    let count = 1 + u8::from(composite);
                    let mut config = vec![9, 2, 9 + 25 * count, 0, count, 1, 0, 0x80, 25];
                    let mut add = |index: u8, length: usize, size: usize| {
                        config.extend([9, 4, index, 0, 1, 3, boot, protocol, 0]);
                        config.extend(hid_descriptor(length));
                        config.extend([7, 5, 0x81 + index, 3, size as u8, 0, interval]);
                    };
                    add(0, self.descriptor.len(), self.last.len());
                    if composite {
                        add(1, mouse::PRECISION_DESCRIPTOR.len(), mouse::PRECISION_SIZE);
                    }
                    return Some(config);
                }
                0x300 => &[4, 3, 9, 4],
                0x301 | 0x302 => {
                    let text = if value == 0x301 {
                        "crosvm-vmapple"
                    } else {
                        name
                    };
                    let mut descriptor = vec![2 + text.len() as u8 * 2, 3];
                    for c in text.encode_utf16() {
                        descriptor.extend(c.to_le_bytes());
                    }
                    return Some(descriptor);
                }
                0x2100 => return Some(hid_descriptor(descriptor.len()).to_vec()),
                0x2200 => descriptor,
                _ => return None,
            },
            (0x80..=0x82, 0) => &[0, 0],
            (0x80, 8) => &[1],
            (0x81, 10) => &[0],
            (0x00..=0x02, 1 | 3 | 5 | 9 | 11) => &[],
            (0x21, 9) if keyboard => &[],
            (0x21, 10) => {
                self.idle[interface] = setup[3];
                &[]
            }
            (0x21, 11) if keyboard => {
                self.protocol = setup[2];
                &[]
            }
            (0xa1, 1) if keyboard => &self.last,
            (0xa1, 1) if self.function == Function::Touchscreen && value == 0x101 => &self.last,
            (0xa1, 1) if self.function == Function::Touchscreen && value == 0x302 => {
                &touch::MAX_CONTACTS
            }
            (0xa1, 2) => std::slice::from_ref(&self.idle[interface]),
            (0xa1, 3) if keyboard => std::slice::from_ref(&self.protocol),
            _ => return None,
        };
        Some(bytes.to_vec())
    }

    fn event(&mut self, event: [u8; 8]) {
        let event = VirtioInputEvent::from_le_bytes(event);
        let mut send = |report: &[u8]| {
            // Relative motion is additive and trackpad packets vary in size.
            // Neither can use the fixed-size keyboard/touchscreen cache.
            if !matches!(self.function, Function::Mouse | Function::Trackpad) {
                if report == self.last {
                    return;
                }
                self.last.copy_from_slice(report);
            }
            enqueue(&mut self.reports, report);
        };
        let sync = event.kind == EV_SYN && event.code == SYN_REPORT;
        match &mut self.input {
            Input::Trackpad(pad) if sync => pad.sync(send),
            Input::Trackpad(pad) => pad.event(event),
            Input::Mouse(mouse) if sync => {
                mouse.sync(send, |report| enqueue(&mut self.precision_reports, report))
            }
            Input::Mouse(mouse) => mouse.event(event),
            Input::Touchscreen(touch) if sync => touch.sync(send),
            Input::Touchscreen(touch) => touch.event(event),
            Input::Keyboard { held } if event.kind == EV_KEY => {
                let key = usage(event.code);
                if key != 0 {
                    held.retain(|&k| k != key);
                    if event.value != 0 {
                        held.push(key);
                    }
                }
            }
            Input::Keyboard { held } if sync => {
                let mut report = [0; 8];
                let mut next = 2;
                for &key in held.iter() {
                    if (224..232).contains(&key) {
                        report[0] |= 1 << (key - 224);
                    } else if next < 8 {
                        report[next] = key;
                        next += 1;
                    } else {
                        report[2..].fill(1);
                    }
                }
                send(&report);
            }
            _ => {}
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
    slot_enabled: bool,
    // xHCI device context indices 1, 3 and 5 are EP0, EP1 IN and EP2 IN.
    pipes: [Ring; 6],
    context: u64,
    producer: [u32; 4],
    cycle: [bool; 4],
    pending: [bool; 4],
    clock: Instant,
    hid: Hid,
}

impl XhciState {
    fn new(msi_tube: Tube, function: Function) -> Self {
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
            slot_enabled: false,
            pipes: Default::default(),
            context: 0,
            producer: [0; 4],
            cycle: [true; 4],
            pending: [false; 4],
            clock: Instant::now(),
            hid: Hid::new(function),
        };
        // USB3 port 1 is empty. The HID device is attached to USB2 port 2.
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
        // The touch panel is integrated into the virtual display. xHCI
        // PORTSC.DR marks its port non-removable.
        let integrated = u32::from(self.hid.function == Function::Touchscreen) << 30;
        self.put(PORT, 0x20681 | integrated);
        self.command = Ring(0);
        self.slot_enabled = false;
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
                device_name: self.hid.function.label().to_string(),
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
            0x2004 if self.endpoints().contains(&((v & 255) as usize)) => {
                self.transfer(mem, (v & 255) as usize)?
            }
            MSI..=0x303f => {
                let idx = (at - MSI) / 16;
                self.sync_msix_route(idx)?;
            }
            _ => {}
        }
        self.irq()
    }

    fn endpoints(&self) -> &'static [usize] {
        if self.hid.function == Function::Mouse {
            &[1, 3, 5]
        } else {
            &[1, 3]
        }
    }

    fn commands(&mut self, mem: &GuestMemory) -> Result<()> {
        for _ in 0..256 {
            let Some(t) = self.command.pop(mem)? else {
                return Ok(());
            };
            let kind = t.kind();
            let ep = (t.flags >> 16 & 31) as usize;
            let mut slot_id = t.flags >> 24;
            let mut completion = 1;
            match kind {
                23 => (),
                // macOS probes for a free slot before tearing down the
                // current device. Never hand out the live slot twice.
                9 if self.slot_enabled => {
                    completion = 9; // No Slots Available
                    slot_id = 0;
                }
                9 => {
                    self.slot_enabled = true;
                    slot_id = 1;
                }
                10 => {
                    self.slot_enabled = false;
                    self.context = 0;
                    self.pipes = Default::default();
                    self.hid.reports.clear();
                    self.hid.precision_reports.clear();
                }
                17 if self.context != 0 => {
                    // Reset Device leaves the slot and control endpoint live.
                    // Evaluate Context may follow before Address Device.
                    let mut slot = read::<32>(mem, self.context)?;
                    let route = dword(&slot, 0) & 0x07ff_ffff;
                    set32(&mut slot, 0, route | 1 << 27); // only EP0
                    set32(&mut slot, 12, 1 << 27); // Default state, address 0
                    write(mem, self.context, &slot)?;
                    for &ep in &self.endpoints()[1..] {
                        write(mem, self.context + ep as u64 * 32, &[0; 32])?;
                        self.pipes[ep] = Ring::default();
                    }
                    self.hid.reports.clear();
                    self.hid.precision_reports.clear();
                    self.hid.idle = [0; 2];
                    self.hid.protocol = 0;
                }
                17 => completion = 11, // Slot Not Enabled
                11..=13 => {
                    let input_addr = t.arg & !15;
                    let input = read::<64>(mem, input_addr)?;
                    let add = dword(&input, 4);
                    if kind == 11 {
                        let dcbaa = self.get64(DCBAA) & !63;
                        let slots = read::<16>(mem, dcbaa)?;
                        self.context = qword(&slots, 8) & !63;
                    }
                    check(
                        mem,
                        self.context,
                        if self.hid.function == Function::Mouse {
                            192
                        } else {
                            128
                        },
                    )?;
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
                    for &i in self.endpoints() {
                        if add & (1 << i) == 0 {
                            continue;
                        }
                        let offset = self.context + (i * 32) as u64;
                        let src = read::<32>(mem, input_addr + (32 + i * 32) as u64)?;
                        let mut pipe = read::<32>(mem, offset)?;
                        if kind == 13 {
                            pipe[6..8].copy_from_slice(&src[6..8]);
                        } else {
                            pipe = src;
                            pipe[0] = (pipe[0] & !7) | 1;
                            self.pipes[i] = Ring(qword(&pipe, 8));
                        }
                        write(mem, offset, &pipe)?;
                    }
                }
                14..=16 if self.endpoints().contains(&ep) && self.context != 0 => {
                    let at = self.context + 32 * ep as u64;
                    write(mem, at, &[3])?;
                    if kind == 16 {
                        self.pipes[ep] = Ring(t.arg);
                        write(mem, at + 8, &t.arg.to_le_bytes())?;
                    }
                }
                _ => completion = 5,
            }
            self.post(mem, 0, t.at, completion << 24, (33 << 10) | (slot_id << 24))?;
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
                    let reply = self.hid.control(setup);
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
                1 if matches!(ep, 3 | 5) => {
                    let reports = if ep == 5 {
                        &mut self.hid.precision_reports
                    } else {
                        &mut self.hid.reports
                    };
                    let Some(report) = reports.pop_front() else {
                        break;
                    };
                    let n = (report.len() as u32).min(len);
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
        self.hid.event(event);
        if self.get(CMD) & 1 != 0
            && (!self.hid.reports.is_empty() || !self.hid.precision_reports.is_empty())
        {
            if !self.hid.reports.is_empty() {
                self.transfer(mem, 3)?;
            }
            if !self.hid.precision_reports.is_empty() {
                self.transfer(mem, 5)?;
            }
            self.irq()?;
        }
        Ok(())
    }
}

pub struct UsbHidPci {
    pci_address: Option<PciAddress>,
    bar0: Option<PciBarConfiguration>,
    mem: GuestMemory,
    state: Arc<Mutex<XhciState>>,
}

impl UsbHidPci {
    pub fn new(
        mem: GuestMemory,
        msi_tube: Tube,
        mut socket: UnixStream,
        function: Function,
    ) -> Result<Self> {
        let state = Arc::new(Mutex::new(XhciState::new(msi_tube, function)));
        let thread_mem = mem.clone();
        let thread_state = state.clone();
        thread::Builder::new()
            .name(function.label().to_string())
            .spawn(move || {
                let mut event = [0u8; 8];
                while socket.read_exact(&mut event).is_ok() {
                    if let Err(e) = thread_state.lock().push_evdev(&thread_mem, event) {
                        eprintln!("{} transfer failed: {e:#}", function.label());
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

impl Suspendable for UsbHidPci {}

impl PciDevice for UsbHidPci {
    fn debug_label(&self) -> String {
        self.state.lock().hid.function.label().to_string()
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
                format!("{}-bar0", self.debug_label()),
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
            eprintln!("USB HID MMIO write {offset:#x} failed: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use vvv_bridge_proto::input::{
        ABS_MT_POSITION_X as X, ABS_MT_POSITION_Y as Y, ABS_MT_SLOT as SLOT,
        ABS_MT_TRACKING_ID as TRACKING, ABS_X, BTN_TOUCH,
    };

    fn frame(hid: &mut Hid, events: &[(u16, i32)]) {
        for &(code, value) in events {
            hid.event(VirtioInputEvent::abs(code, value).to_le_bytes());
        }
        hid.event(VirtioInputEvent::SYN.to_le_bytes());
    }

    #[test]
    fn descriptors_and_hid_class_requests_match_the_attached_function() {
        let mut keys = Hid::new(Function::Keyboard);
        let mut panel = Hid::new(Function::Touchscreen);
        let get_config = [0x80, 6, 0, 2, 0, 0, 34, 0];
        let config = keys.control(get_config).unwrap();
        assert_eq!(&config[14..17], &[3, 1, 1]);
        assert_eq!(config[31], 8);
        assert_eq!(
            keys.control([0x81, 6, 0, 0x22, 0, 0, 255, 0]).unwrap(),
            KEYBOARD_REPORT
        );
        let config = panel.control(get_config).unwrap();
        assert_eq!(&config[14..17], &[3, 0, 0]);
        assert_eq!(config[31] as usize, touch::REPORT_SIZE);
        let descriptor = panel.control([0x81, 6, 0, 0x22, 0, 0, 255, 255]).unwrap();
        assert_eq!(
            u16::from_le_bytes([config[25], config[26]]) as usize,
            descriptor.len()
        );
        assert_eq!(&descriptor[..6], &[5, 13, 9, 4, 0xa1, 1]);
        let max = panel.control([0xa1, 1, 2, 3, 0, 0, 2, 0]).unwrap();
        assert_eq!(max, [2, 11]);
        assert_eq!(
            descriptor
                .windows(4)
                .filter(|w| *w == [9, 0x22, 0xa1, 2])
                .count(),
            max[1] as usize
        );
        assert!(panel.control([0xa1, 3, 0, 0, 0, 0, 1, 0]).is_none());
    }

    #[test]
    fn trackpad_exposes_a_sensor_and_variable_length_contact_reports() {
        let mut pad = Hid::new(Function::Trackpad);
        let device = pad.control([0x80, 6, 0, 1, 0, 0, 18, 0]).unwrap();
        assert_eq!(&device[8..12], &[0xac, 5, 0x65, 2]);
        let config = pad.control([0x80, 6, 0, 2, 0, 0, 34, 0]).unwrap();
        assert_eq!(config[31], 64);
        assert_eq!(pad.control([0xa1, 1, 0, 3, 0, 0, 2, 0]).unwrap(), [0, 0]);
        assert_eq!(pad.reports.pop_front().unwrap(), trackpad::IDLE);
        assert!(pad.control([0x21, 9, 1, 3, 0, 0, 2, 0]).is_some());
        let size = pad.control([0xa1, 1, 1, 3, 0, 0, 5, 0]).unwrap();
        let data = pad.control([0xa1, 1, 0xdb, 3, 0, 0, 74, 0]).unwrap();
        assert_eq!(size, [1, 0xdb, 0, 73, 0]);
        assert_eq!(data.len(), usize::from(size[3]) + 1);
        assert_eq!(&data[..2], &[0xdb, 1]);
        assert!(pad.control([0x21, 9, 2, 3, 0, 0, 2, 0]).is_some());
        assert!(pad.control([0xa1, 1, 0xee, 3, 0, 0, 2, 0]).is_none());

        frame(
            &mut pad,
            &[
                (SLOT, 0),
                (TRACKING, 12),
                (X, 1450),
                (Y, 1240),
                (SLOT, 1),
                (TRACKING, 13),
                (X, 2050),
                (Y, 1240),
            ],
        );
        let start = pad.reports.pop_front().unwrap();
        assert_eq!(start.len(), 30);
        assert_eq!(&start[..9], &[2, 0, 0, 0, 0, 0, 0, 3, 0x31]);
        let pos = |frame: &[u8], slot: usize| {
            let off = 12 + 9 * slot;
            let bits = i32::from_le_bytes(frame[off..off + 4].try_into().unwrap());
            (bits << 19 >> 19, bits << 6 >> 19, (bits as u32) >> 29)
        };
        assert_eq!(pos(&start, 0), (-300, -20, 4));
        assert_eq!(pos(&start, 1), (300, -20, 4));
        frame(&mut pad, &[(SLOT, 0), (Y, 1260), (SLOT, 1), (Y, 1260)]);
        let motion = pad.reports.pop_front().unwrap();
        assert_eq!(pos(&motion, 0), (-300, 20, 4));
        assert_eq!(pos(&motion, 1), (300, 20, 4));
        assert_eq!(motion[20], start[20]);
        assert_eq!(motion[29], start[29]);
        frame(
            &mut pad,
            &[(SLOT, 0), (TRACKING, -1), (SLOT, 1), (TRACKING, -1)],
        );
        let up = pad.reports.pop_front().unwrap();
        assert_eq!(pos(&up, 0), (-300, 20, 7));
        assert_eq!(pos(&up, 1), (300, 20, 7));
        assert_eq!(pad.reports.pop_front().unwrap().len(), 12);
        assert!(pad.reports.is_empty());
    }

    #[test]
    fn mouse_exposes_separate_resolutions_on_one_usb_device() {
        let mut hid = Hid::new(Function::Mouse);
        let config = hid.control([0x80, 6, 0, 2, 0, 0, 255, 0]).unwrap();
        assert_eq!(config.len(), 59);
        assert_eq!(&config[2..5], &[59, 0, 2]);
        for (index, descriptor, size) in [
            (0, mouse::DESCRIPTOR, mouse::REPORT_SIZE),
            (1, mouse::PRECISION_DESCRIPTOR, mouse::PRECISION_SIZE),
        ] {
            let at = 9 + usize::from(index) * 25;
            assert_eq!(&config[at..at + 9], &[9, 4, index, 0, 1, 3, 0, 0, 0]);
            assert_eq!(
                &config[at + 18..at + 25],
                &[7, 5, 0x81 + index, 3, size as u8, 0, 1]
            );
            assert_eq!(
                hid.control([0x81, 6, 0, 0x21, index, 0, 9, 0]).unwrap(),
                config[at + 9..at + 18]
            );
            assert_eq!(
                hid.control([0x81, 6, 0, 0x22, index, 0, 255, 0]).unwrap(),
                descriptor
            );
            assert_eq!(
                hid.control([0xa1, 1, 0, 1, index, 0, 8, 0]).unwrap(),
                vec![0; size]
            );
        }
        assert!(hid.control([0x81, 6, 0, 0x22, 2, 0, 255, 0]).is_none());
    }

    #[test]
    fn mouse_keeps_buttons_held_and_sends_only_one_resolution_per_report() {
        let mut hid = Hid::new(Function::Mouse);
        let mut event = |ev: VirtioInputEvent| hid.event(ev.to_le_bytes());
        event(VirtioInputEvent::key(0x111, true));
        event(VirtioInputEvent::key(0x114, true));
        event(VirtioInputEvent::rel(0, 512));
        event(VirtioInputEvent::rel(1, -3));
        event(VirtioInputEvent::SYN);
        for continuous in [false, true, true, false] {
            if continuous {
                event(VirtioInputEvent::SCROLL_GESTURE);
            }
            event(VirtioInputEvent::rel(11, 120));
            event(VirtioInputEvent::rel(8, 1));
            event(VirtioInputEvent::rel(12, -240));
            event(VirtioInputEvent::rel(6, -2));
            event(VirtioInputEvent::SYN);
        }
        event(VirtioInputEvent::SYN);
        assert_eq!(hid.reports.len(), 3);
        assert_eq!(hid.reports[0], [18, 0, 2, 253, 255, 0, 0]);
        assert_eq!(hid.reports[1], [18, 0, 0, 0, 0, 255, 2]);
        assert_eq!(hid.reports[2], hid.reports[1]);
        assert_eq!(hid.precision_reports.len(), 2);
        for report in &hid.precision_reports {
            assert_eq!(report, &[0, 0, 136, 255, 240, 0]);
        }
        assert_eq!(
            hid.control([0xa1, 1, 0, 1, 0, 0, 7, 0]).unwrap(),
            [18, 0, 0, 0, 0, 0, 0]
        );
        for code in [0x111, 0x114] {
            hid.event(VirtioInputEvent::key(code, false).to_le_bytes());
        }
        hid.event(VirtioInputEvent::SYN.to_le_bytes());
        assert_eq!(hid.reports[3], [0; mouse::REPORT_SIZE]);
    }

    #[test]
    fn precision_endpoint_clamps_extremes_and_resets_each_frame() {
        let mut hid = Hid::new(Function::Mouse);
        for (code, value) in [(11, i32::MIN), (12, i32::MAX)] {
            hid.event(VirtioInputEvent::SCROLL_GESTURE.to_le_bytes());
            hid.event(VirtioInputEvent::rel(code, value).to_le_bytes());
            hid.event(VirtioInputEvent::SYN.to_le_bytes());
        }
        assert!(hid.reports.is_empty());
        assert_eq!(hid.precision_reports[0], [0, 0, 0, 0x32, 0, 0]);
        assert_eq!(hid.precision_reports[1], [0, 0, 0, 0, 0, 0xce]);
    }

    #[test]
    fn mouse_endpoints_can_be_polled_in_either_order() -> Result<()> {
        let base = kvm::RAM;
        let mem = GuestMemory::new(&[(Gpa(base), 0x10000)])?;
        let (_host, device) = Tube::pair()?;
        let mut xhci = XhciState::new(device, Function::Mouse);
        xhci.context = base;
        xhci.put(CMD, 1);
        for event in [
            VirtioInputEvent::rel(8, 1),
            VirtioInputEvent::SYN,
            VirtioInputEvent::SCROLL_GESTURE,
            VirtioInputEvent::rel(11, 8),
            VirtioInputEvent::SYN,
        ] {
            xhci.push_evdev(&mem, event.to_le_bytes())?;
        }
        for (ep, expected) in [
            (5, &[0, 0, 248, 255, 0, 0][..]),
            (3, &[0, 0, 0, 0, 0, 255, 0][..]),
        ] {
            let ring = base + 0x1000 * ep as u64;
            let dest = ring + 0x100;
            xhci.pipes[ep] = Ring(ring | 1);
            mem.write_obj_at_addr(dest, Gpa(ring))?;
            mem.write_obj_at_addr(expected.len() as u32, Gpa(ring + 8))?;
            mem.write_obj_at_addr(1u32 << 10 | IOC | 1, Gpa(ring + 12))?;
            xhci.mmio_write(&mem, 0x2004, &(ep as u32).to_le_bytes())?;
            assert_eq!(&read::<8>(&mem, dest)?[..expected.len()], expected);
        }
        assert!(xhci.hid.reports.is_empty() && xhci.hid.precision_reports.is_empty());
        Ok(())
    }

    #[test]
    fn sparse_touch_contacts_move_and_lift_independently() {
        let mut hid = Hid::new(Function::Touchscreen);
        hid.event(VirtioInputEvent::key(BTN_TOUCH, true).to_le_bytes());
        frame(
            &mut hid,
            &[
                (ABS_X, 50),
                (SLOT, -1),
                (TRACKING, 2),
                (SLOT, 11),
                (TRACKING, 3),
            ],
        );
        assert!(hid.reports.is_empty());
        frame(
            &mut hid,
            &[
                (SLOT, 10),
                (TRACKING, 0),
                (X, 65535),
                (Y, -1),
                (SLOT, 0),
                (TRACKING, 1),
                (X, 512),
                (Y, 32768),
            ],
        );
        let both = hid.reports.pop_front().unwrap();
        assert_eq!(&both[..6], &[1, 0x17, 0, 1, 0, 64]);
        assert!(both[6..51].iter().all(|&b| b == 0));
        assert_eq!(&both[51..], &[0xb7, 255, 127, 0, 0]);
        frame(&mut hid, &[(TRACKING, 1), (X, 512)]);
        assert!(hid.reports.is_empty());
        frame(&mut hid, &[(TRACKING, -1), (SLOT, 10), (Y, 65536)]);
        let moving = hid.reports.pop_front().unwrap();
        assert_eq!(&moving[1..6], &[0x14, 0, 1, 0, 64]);
        assert_eq!(&moving[51..], &[0xb7, 255, 127, 255, 127]);
        assert_eq!(hid.control([0xa1, 1, 1, 1, 0, 0, 56, 0]).unwrap(), moving);
        frame(&mut hid, &[(TRACKING, -1)]);
        assert_eq!(hid.reports[0][51], 0xb4);
        assert_eq!(hid.reports[0][1], 0);
    }

    #[test]
    fn slot_reuse_in_one_frame_sends_a_lift_at_the_previous_position() {
        let mut hid = Hid::new(Function::Touchscreen);
        frame(
            &mut hid,
            &[(TRACKING, 0), (X, 10), (Y, 20), (SLOT, 1), (TRACKING, 3)],
        );
        frame(
            &mut hid,
            &[(SLOT, 0), (TRACKING, -1), (TRACKING, 0), (X, 40), (Y, 100)],
        );
        assert_eq!(hid.reports.len(), 3);
        assert_eq!(&hid.reports[1][1..7], &[0x14, 5, 0, 10, 0, 0x27]);
        assert_eq!(&hid.reports[2][1..7], &[0x17, 20, 0, 50, 0, 0x27]);
    }

    #[test]
    fn probing_for_a_second_slot_does_not_reassign_the_live_device() -> Result<()> {
        let base = kvm::RAM;
        let mem = GuestMemory::new(&[(Gpa(base), 0x10000)])?;
        let (_host, device) = Tube::pair()?;
        let mut xhci = XhciState::new(device, Function::Touchscreen);
        let ring = base + 0x1000;
        let table = base + 0x2000;
        let events = base + 0x3000;
        xhci.command = Ring(ring | 1);
        xhci.put(IMAN + 8, 1);
        xhci.put(ERST, table as u32);
        xhci.put(ERST + 4, (table >> 32) as u32);
        mem.write_obj_at_addr(events, Gpa(table))?;
        mem.write_obj_at_addr(8u32, Gpa(table + 8))?;
        // Enable, probe while busy, disable, then enable again.
        for (i, command) in [9u32, 9, 10, 9].into_iter().enumerate() {
            let id = u32::from(command == 10);
            mem.write_obj_at_addr(id << 24 | command << 10 | 1, Gpa(ring + 16 * i as u64 + 12))?;
        }
        xhci.commands(&mem)?;
        for (i, expected) in [(1, 1), (9, 0), (1, 1), (1, 1)].into_iter().enumerate() {
            let event = read::<16>(&mem, events + 16 * i as u64)?;
            assert_eq!((event[11], event[15]), expected);
        }
        Ok(())
    }

    #[test]
    fn reset_device_preserves_ep0_for_the_next_evaluate_context() -> Result<()> {
        let base = kvm::RAM;
        let mem = GuestMemory::new(&[(Gpa(base), 0x10000)])?;
        let (_host, device) = Tube::pair()?;
        let mut xhci = XhciState::new(device, Function::Touchscreen);
        xhci.context = base;
        xhci.pipes[1] = Ring(base + 0x3001);
        xhci.pipes[3] = Ring(base + 0x4001);
        let ring = base + 0x1000;
        let input = base + 0x2000;
        xhci.command = Ring(ring | 1);
        mem.write_obj_at_addr(3u32 << 27 | 1, Gpa(base + 12))?;
        mem.write_obj_at_addr(1u32, Gpa(base + 96))?;
        // Reset Device, then evaluate EP0's max packet size without re-addressing.
        mem.write_obj_at_addr(17u32 << 10 | 1, Gpa(ring + 12))?;
        mem.write_obj_at_addr(input, Gpa(ring + 16))?;
        mem.write_obj_at_addr(13u32 << 10 | 1, Gpa(ring + 28))?;
        mem.write_obj_at_addr(2u32, Gpa(input + 4))?;
        mem.write_obj_at_addr(8u16, Gpa(input + 64 + 6))?;
        xhci.commands(&mem)?;
        assert_eq!(xhci.context, base);
        assert_eq!(xhci.pipes[1].0, base + 0x3001);
        assert_eq!(xhci.pipes[3].0, 0);
        let ctx = read::<128>(&mem, base)?;
        assert_eq!(dword(&ctx, 0) >> 27, 1);
        assert_eq!(dword(&ctx, 12), 1 << 27);
        assert_eq!(dword(&ctx, 36) >> 16, 8);
        assert_eq!(dword(&ctx, 96), 0);
        Ok(())
    }

    #[test]
    fn interrupt_endpoint_delivers_one_complete_touch_frame_per_poll() -> Result<()> {
        let base = kvm::RAM;
        let mem = GuestMemory::new(&[(Gpa(base), 0x10000)])?;
        let (_host, device) = Tube::pair()?;
        let mut xhci = XhciState::new(device, Function::Touchscreen);
        xhci.context = base;
        xhci.put(CMD, 1);
        let ring = base + 0x1000;
        let dest = base + 0x2000;
        xhci.pipes[3] = Ring(ring | 1);
        mem.write_obj_at_addr(dest, Gpa(ring))?;
        mem.write_obj_at_addr(touch::REPORT_SIZE as u32, Gpa(ring + 8))?;
        mem.write_obj_at_addr(1u32 << 10 | IOC | 1, Gpa(ring + 12))?;
        xhci.transfer(&mem, 3)?;
        for (code, value) in [(SLOT, 10), (TRACKING, 0), (X, 18), (Y, 36)] {
            xhci.push_evdev(&mem, VirtioInputEvent::abs(code, value).to_le_bytes())?;
        }
        assert_eq!(xhci.pipes[3].0, ring | 1);
        xhci.push_evdev(&mem, VirtioInputEvent::SYN.to_le_bytes())?;
        let report = read::<{ touch::REPORT_SIZE }>(&mem, dest)?;
        assert_eq!(&report[51..], &[0xb7, 9, 0, 18, 0]);
        assert_eq!(xhci.pipes[3].0, (ring + 16) | 1);
        assert!(xhci.hid.reports.is_empty());
        Ok(())
    }

    #[test]
    fn chord_and_command_zoom_reports() {
        let mut k = Hid::new(Function::Keyboard);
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
