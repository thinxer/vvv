//! A single-slot xHCI 1.0 PCI controller with a fixed full-speed USB keyboard.
//! Only the control pipe and interrupt IN pipe are populated.
use super::{access, dword, keyboard::Keyboard, qword, set32};
use crate::kvm;
use anyhow::{Result, bail, ensure};
use hypervisor::{IoOperation, Vm, kvm::KvmVm};
use std::{
    sync::atomic::{Ordering, fence},
    time::Instant,
};
use vm_memory::{GuestAddress as Gpa, GuestMemory};

const PORT: usize = 0x450;
const IMAN: usize = 0x1020;
const ERST: usize = 0x1030;
const MSI: usize = 0x3000;
const CMD: usize = 0x40;
const STS: usize = 0x44;
const CRCR: usize = 0x58;
const DCBAA: usize = 0x70;
const IOC: u32 = 32;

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

pub struct Xhci {
    cfg: [u8; 256],
    regs: Box<[u8; 0x4000]>,
    command: Ring,
    pipes: [Ring; 4],
    context: u64,
    producer: [u32; 4],
    cycle: [bool; 4],
    pending: [bool; 4],
    clock: Instant,
    keyboard: Keyboard,
    trace: bool,
}
impl Xhci {
    pub fn new() -> Self {
        let mut cfg = [0; 256];
        set32(&mut cfg, 0, 0x000d_1b36);
        set32(&mut cfg, 8, 0x0c03_3001);
        cfg[6] = 16;
        cfg[16] = 4;
        cfg[0x34] = 0x90;
        cfg[0x3d] = 1;
        cfg[0x60] = 0x30;
        cfg[0x90] = 0x11;
        cfg[0x92] = 3;
        set32(&mut cfg, 0x94, MSI as u32);
        set32(&mut cfg, 0x98, 0x3800);
        let mut this = Self {
            cfg,
            regs: Box::new([0; 0x4000]),
            command: Ring(0),
            pipes: Default::default(),
            context: 0,
            producer: [0; 4],
            cycle: [true; 4],
            pending: [false; 4],
            clock: Instant::now(),
            keyboard: Keyboard::default(),
            trace: std::env::var_os("VVV_TRACE_USB").is_some(),
        };
        // USB3 port 1 is empty. The keyboard is on USB2 port 2.
        for (at, val) in [
            (0, 0x0100_0040),
            (4, 0x0200_0401),
            (8, 15),
            (16, 0x0008_0001),
            (20, 0x2000),
            (24, 0x1000),
            (32, 0x0200_0402),
            (36, 0x20425355),
            (40, 0x102),
            (48, 0x0300_0002),
            (52, 0x20425355),
            (56, 0x101),
            (MSI + 12, 1),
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
    pub fn offset(&self, addr: u64) -> Option<usize> {
        let off = addr.wrapping_sub(qword(&self.cfg, 16) & !15);
        (self.cfg[4] & 2 != 0 && off < 0x4000).then_some(off as usize)
    }

    pub fn config(&mut self, at: usize, op: IoOperation<'_>) -> Result<()> {
        if at >= 256 {
            if let IoOperation::Read(b) = op {
                b.fill(0);
            }
            return Ok(());
        }
        let mut cfg = self.cfg;
        if access(&mut cfg, at, op)? {
            self.cfg[4] = cfg[4] & 7;
            self.cfg[5] = cfg[5] & 4;
            self.cfg[0x93] = cfg[0x93] & 0xc0;
            self.cfg[0x3c] = cfg[0x3c];
            self.cfg[16..24].copy_from_slice(&((qword(&cfg, 16) & !0x3fff) | 4).to_le_bytes());
        }
        Ok(())
    }

    fn irq(&mut self, vm: &KvmVm) -> Result<()> {
        for i in 0..4 {
            let base = MSI + i * 16;
            let iman = IMAN + i * 32;
            if self.pending[i]
                && self.get(CMD) & 4 != 0
                && self.get(iman) & 2 != 0
                && self.cfg[0x93] & 0xc0 == 0x80
                && self.get(base + 12) & 1 == 0
            {
                ensure!(self.get64(base) == 0x1fff0040, "bad USB MSI address");
                self.pending[i] = false;
                self.put(iman, self.get(iman) & !1);
                kvm::signal_msi(vm, self.get(base + 8))?;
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

    pub fn access(&mut self, vm: &KvmVm, at: usize, op: IoOperation<'_>) -> Result<()> {
        let mem = vm.get_memory();
        if let IoOperation::Read(_) = op {
            if at == 0x1000 {
                self.put(
                    at,
                    ((self.clock.elapsed().as_micros() / 125) & 0x3fff) as u32,
                );
            }
            access(self.regs.as_mut_slice(), at, op)?;
            return Ok(());
        }
        ensure!(
            at.is_multiple_of(4) && at <= 0x3ffc,
            "invalid xHCI register"
        );
        let prev = self.get(at);
        access(self.regs.as_mut_slice(), at, op)?;
        let v = self.get(at);
        if self.trace && !matches!(at, STS | 0x1038 | 0x103c | IMAN) {
            eprintln!("USB wr {at:#x} {v:#x}");
        }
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
            _ => {}
        }
        self.irq(vm)
    }

    fn commands(&mut self, mem: &GuestMemory) -> Result<()> {
        for _ in 0..256 {
            let Some(t) = self.command.pop(mem)? else {
                return Ok(());
            };
            let kind = t.kind();
            let ep = (t.flags >> 16 & 31) as usize;
            if self.trace {
                eprintln!("USB command {kind} flags={:#x}", t.flags);
            }
            let mut completion = 1;
            match kind {
                9 | 23 => (),
                10 | 17 => {
                    self.context = 0;
                    self.pipes = Default::default();
                }
                11..=13 => {
                    // Input control, slot, and up to three endpoint contexts.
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
                    if self.trace {
                        eprintln!(
                            "USB setup {setup:02x?} reply={} stall={unsupported}",
                            data.len()
                        );
                    }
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
                _ => {
                    if self.trace {
                        eprintln!("USB unexpected transfer {}", t.kind());
                    }
                    break;
                }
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

    pub fn zoom(&mut self, vm: &KvmVm, zoom_in: bool) -> Result<()> {
        self.keyboard.zoom(zoom_in);
        self.send_pending(vm)
    }

    pub fn input(&mut self, vm: &KvmVm, event: [u8; 8]) -> Result<()> {
        self.keyboard.event(event);
        self.send_pending(vm)
    }

    fn send_pending(&mut self, vm: &KvmVm) -> Result<()> {
        if !self.keyboard.reports.is_empty() && self.get(CMD) & 1 != 0 {
            self.transfer(vm.get_memory(), 3)?;
            self.irq(vm)?;
        }
        Ok(())
    }
}
