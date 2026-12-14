//! One synchronous split virtqueue per disk. No DMA continues after a kick.
//! The disposable overlay belongs to the disk, not to the resettable transport.
use crate::bdif::Drive;
use anyhow::{Result, ensure};
use std::sync::atomic::{Ordering, fence};
use std::{collections::BTreeSet, fs::File, os::unix::fs::FileExt};
use vm_memory::{GuestAddress as Gpa, GuestMemory};

const PAGE: usize = 4096;
pub const MAX_QUEUE: u16 = 256;
pub const MAX_SEGMENT: u32 = 64 << 10;
const MAX_TRANSFER: usize = 16 << 20;
pub const MAX_SEGMENTS: u32 = MAX_QUEUE as u32 - 2;
const APPLE_BARRIER: u32 = 0x10000;

#[derive(Default)]
pub struct Overlay {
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
        // Standalone smoke tests use a sparse unlinked file. Keep only the
        // modified page numbers in memory, including across virtio resets.
        if self.scratch.is_none() && write {
            self.scratch = Some(tempfile::tempfile_in(".")?);
        }
        let Some(file) = &self.scratch else {
            return disk.read_at(buf, offset);
        };
        let mut pos = offset;
        while pos < offset + buf.len() as u64 {
            let base = pos / PAGE as u64 * PAGE as u64;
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

#[derive(Default)]
pub struct Queue {
    pub size: u16,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    next: u16,
}

#[derive(Debug)]
struct Segment {
    addr: u64,
    len: usize,
    write: bool,
}

fn check_range(mem: &GuestMemory, base: u64, len: u64) -> Result<()> {
    ensure!(
        base >= crate::kvm::RAM && mem.is_valid_range(Gpa(base), len),
        "invalid DMA range {base:#x} + {len:#x}"
    );
    Ok(())
}

impl Queue {
    pub fn validate(&self, mem: &GuestMemory) -> Result<()> {
        ensure!(
            self.size.is_power_of_two() && self.size <= MAX_QUEUE,
            "bad queue size {}",
            self.size
        );
        let n = u64::from(self.size);
        check_range(mem, self.desc, 16 * n)?;
        check_range(mem, self.avail, 4 + 2 * n)?;
        check_range(mem, self.used, 4 + 8 * n)
    }

    fn chain(&self, mem: &GuestMemory, mut id: u16) -> Result<Vec<Segment>> {
        let mut table = self.desc;
        let mut entries = self.size;
        let mut indirect = false;
        let mut chain = Vec::new();
        let mut total = 0;
        loop {
            ensure!(
                id < entries && chain.len() < self.size as usize,
                "invalid or cyclic descriptor chain"
            );
            let mut raw = [0; 16];
            mem.read_exact_at_addr(&mut raw, Gpa(table + 16 * u64::from(id)))?;
            let addr = u64::from_le_bytes(raw[..8].try_into()?);
            let len = u32::from_le_bytes(raw[8..12].try_into()?);
            let flags = u16::from_le_bytes(raw[12..14].try_into()?);
            if flags == 4 {
                ensure!(
                    !indirect && len.is_multiple_of(16) && len / 16 <= u32::from(self.size),
                    "bad indirect descriptor"
                );
                check_range(mem, addr, len.into())?;
                table = addr;
                entries = (len / 16) as u16;
                id = 0;
                indirect = true;
                continue;
            }
            // XNU can coalesce buffers beyond size_max (observed 272 KiB
            // for a 256 KiB hint). Enforce the aggregate limit before I/O.
            ensure!(
                flags & !3 == 0,
                "unsupported descriptor {flags:#x} len {len}"
            );
            check_range(mem, addr, len.into())?;
            total += len as usize;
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
        let status = chain.last_mut().unwrap();
        ensure!(status.write, "missing writable status");
        status.len -= 1;
        let status_addr = Gpa(status.addr + status.len as u64);
        let header = &mut chain[0];
        ensure!(!header.write && header.len >= 16, "missing block header");
        let mut raw = [0; 16];
        mem.read_exact_at_addr(&mut raw, Gpa(header.addr))?;
        header.addr += 16;
        header.len -= 16;
        let command = u32::from_le_bytes(raw[..4].try_into()?) & 0x7fff_ffff;
        let sector = u64::from_le_bytes(raw[8..].try_into()?);
        let len = chain.iter().map(|s| s.len).sum::<usize>();
        let mut written = 0;
        let io_result = (|| -> Result<u8> {
            let status = match command {
                0 | 1 => {
                    let write = command == 1;
                    ensure!(
                        chain.iter().all(|s| s.len == 0 || s.write != write),
                        "wrong block DMA direction"
                    );
                    if !len.is_multiple_of(512)
                        || sector > disk.len() / 512
                        || len as u64 > disk.len() - sector * 512
                    {
                        1u8 // IOERR
                    } else {
                        let mut buf = vec![0; len];
                        let mut pos = 0;
                        if !write {
                            overlay.transfer(disk, sector * 512, &mut buf, false)?;
                        }
                        for seg in chain.iter().filter(|s| s.len != 0) {
                            let slice = &mut buf[pos..pos + seg.len];
                            if write {
                                mem.read_exact_at_addr(slice, Gpa(seg.addr))?;
                            } else {
                                mem.write_all_at_addr(slice, Gpa(seg.addr))?;
                            }
                            pos += seg.len;
                        }
                        if write {
                            overlay.transfer(disk, sector * 512, &mut buf, true)?;
                        } else {
                            written = len as u32;
                        }
                        0
                    }
                }
                // FLUSH and Apple's barrier order all prior synchronous operations.
                4 | APPLE_BARRIER if len == 0 => {
                    disk.flush()?;
                    0
                }
                8 => {
                    // GET_ID
                    let mut id = [0u8; 20];
                    id[..11].copy_from_slice(b"vvv-vmapple");
                    for seg in chain.iter().filter(|s| s.len != 0) {
                        ensure!(seg.write, "bad GET_ID buffer");
                        let start = written as usize;
                        let n = seg.len.min(id.len() - start);
                        if n == 0 {
                            break;
                        }
                        mem.write_all_at_addr(&id[start..start + n], Gpa(seg.addr))?;
                        written += n as u32;
                    }
                    0
                }
                _ => 2, // UNSUPP
            };
            Ok(status)
        })();
        let result = io_result.unwrap_or_else(|err| {
            eprintln!("block I/O failed: {err:#}");
            1 // IOERR, keep the VM running
        });
        mem.write_obj_at_addr(result, status_addr)?;
        Ok(written + 1)
    }

    pub fn kick(&mut self, mem: &GuestMemory, disk: &Drive, overlay: &mut Overlay) -> Result<bool> {
        self.consume(mem, usize::MAX, |queue, head| {
            queue.complete(mem, disk, overlay, head)
        })
    }

    // VERSION_1 always includes num_buffers in the 12-byte network header.
    // With no negotiated offloads or merged buffers every RX header is zero.
    const NET_HEADER: usize = 12;

    pub fn transmit(&mut self, mem: &GuestMemory, tx: &crate::net::Sender) -> Result<bool> {
        self.consume(mem, usize::MAX, |q, head| {
            let chain = q.chain(mem, head)?;
            let len = chain.iter().map(|s| s.len).sum::<usize>();
            if !(Self::NET_HEADER + 14..=Self::NET_HEADER + crate::net::MAX_FRAME).contains(&len)
                || chain.iter().any(|s| s.write)
            {
                return Ok(0);
            }
            let mut data = vec![0; len];
            let mut offset = 0;
            for s in chain {
                mem.read_exact_at_addr(&mut data[offset..offset + s.len], Gpa(s.addr))?;
                offset += s.len;
            }
            data.drain(..Self::NET_HEADER);
            let _ = tx.try_send(data); // Congestion drops packets instead of stalling MMIO.
            Ok(0)
        })
    }

    pub fn receive(&mut self, mem: &GuestMemory, frame: &[u8]) -> Result<bool> {
        ensure!(
            frame.len() <= crate::net::MAX_FRAME,
            "oversize Ethernet frame"
        );
        self.consume(mem, 1, |q, head| {
            let chain = q.chain(mem, head)?;
            let len = Self::NET_HEADER + frame.len();
            if chain.iter().any(|s| !s.write) || chain.iter().map(|s| s.len).sum::<usize>() < len {
                return Ok(0);
            }
            let mut data = [0; Self::NET_HEADER + crate::net::MAX_FRAME];
            data[Self::NET_HEADER..len].copy_from_slice(frame);
            let mut offset = 0;
            for s in chain {
                let end = (offset + s.len).min(len);
                mem.write_all_at_addr(&data[offset..end], Gpa(s.addr))?;
                offset = end;
                if offset == len {
                    break;
                }
            }
            Ok(len as u32)
        })
    }

    pub fn console_rx(
        &mut self,
        mem: &GuestMemory,
        bytes: &mut std::collections::VecDeque<u8>,
    ) -> Result<bool> {
        let mut notify = false;
        while !bytes.is_empty() {
            let before = self.next;
            notify |= self.consume(mem, 1, |q, head| {
                let mut len = 0;
                for s in q.chain(mem, head)? {
                    ensure!(s.write, "console RX direction");
                    let n = s.len.min(bytes.len());
                    if n == 0 {
                        break;
                    }
                    mem.write_all_at_addr(&bytes.make_contiguous()[..n], Gpa(s.addr))?;
                    bytes.drain(..n);
                    len += n;
                }
                Ok(len as u32)
            })?;
            if before == self.next {
                break;
            }
        }
        Ok(notify)
    }

    pub fn console_tx(
        &mut self,
        mem: &GuestMemory,
        limit: usize,
        mut send: impl FnMut(Vec<u8>) -> Result<()>,
    ) -> Result<bool> {
        self.consume(mem, limit, |q, head| {
            let mut data = Vec::new();
            for s in q.chain(mem, head)? {
                let at = data.len();
                ensure!(
                    !s.write && at + s.len <= 65536,
                    "invalid console TX descriptor"
                );
                data.resize(at + s.len, 0);
                mem.read_exact_at_addr(&mut data[at..], Gpa(s.addr))?;
            }
            send(data)?;
            Ok(0)
        })
    }

    pub fn drop_tx(&mut self, mem: &GuestMemory) -> Result<bool> {
        self.consume(mem, usize::MAX, |_, _| Ok(0))
    }

    pub fn write_events(
        &mut self,
        mem: &GuestMemory,
        events: &mut std::collections::VecDeque<[u8; 8]>,
    ) -> Result<bool> {
        self.consume(mem, events.len(), |queue, head| {
            let chain = queue.chain(mem, head)?;
            let first = &chain[0];
            ensure!(
                first.write && first.len >= 8,
                "invalid virtio input event buffer"
            );
            mem.write_all_at_addr(&events.pop_front().unwrap(), Gpa(first.addr))?;
            Ok(8)
        })
    }

    fn consume(
        &mut self,
        mem: &GuestMemory,
        limit: usize,
        mut request: impl FnMut(&Self, u16) -> Result<u32>,
    ) -> Result<bool> {
        self.validate(mem)?;
        let avail = mem.read_obj_from_addr_volatile::<u16>(Gpa(self.avail + 2))?;
        let count = avail.wrapping_sub(self.next);
        ensure!(count <= self.size, "overrun in virtio block queue");
        fence(Ordering::Acquire);
        let count = usize::from(count).min(limit);
        for _ in 0..count {
            let pos = u64::from(self.next % self.size);
            let head = mem.read_obj_from_addr::<u16>(Gpa(self.avail + 4 + 2 * pos))?;
            ensure!(head < self.size, "queue head out of range");
            let len = request(self, head)?;
            let slot = self.used + 4 + 8 * pos;
            mem.write_obj_at_addr(u32::from(head), Gpa(slot))?;
            mem.write_obj_at_addr(len, Gpa(slot + 4))?;
            self.next = self.next.wrapping_add(1);
        }
        if count == 0 {
            return Ok(false);
        }
        fence(Ordering::Release);
        mem.write_obj_at_addr_volatile(self.next, Gpa(self.used + 2))?;
        Ok(mem.read_obj_from_addr_volatile::<u16>(Gpa(self.avail))? & 1 == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kvm::RAM;
    use std::os::unix::fs::FileExt;

    fn disk() -> Result<(tempfile::NamedTempFile, Drive)> {
        let f = tempfile::NamedTempFile::new_in(env!("CARGO_MANIFEST_DIR"))?;
        f.as_file().write_all_at(&[0x11; 4608], 0)?;
        let disk = Drive::root(f.path())?;
        Ok((f, disk))
    }

    #[test]
    fn partial_pages_and_final_sector_are_disposable() -> Result<()> {
        let (_file, disk) = disk()?;
        let mut overlay = Overlay::default();
        overlay.transfer(&disk, 3584, &mut [0x55; 1024], true)?;
        let mut bytes = [0; 4608];
        overlay.transfer(&disk, 0, &mut bytes, false)?;
        assert_eq!(&bytes[..3584], &[0x11; 3584]);
        assert_eq!(&bytes[3584..], &[0x55; 1024]);
        assert!(overlay.transfer(&disk, 4096, &mut [0; 1024], true).is_err());
        disk.read_at(&mut bytes, 0)?;
        assert_eq!(bytes, [0x11; 4608]);
        Ok(())
    }

    fn queue() -> Queue {
        Queue {
            desc: RAM,
            avail: RAM + 0x1000,
            used: RAM + 0x2000,
            size: 8,
            next: 0,
        }
    }

    fn descriptor(
        mem: &GuestMemory,
        index: u64,
        offset: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) -> Result<()> {
        let at = RAM + 16 * index;
        mem.write_obj_at_addr(RAM + offset, Gpa(at))?;
        mem.write_obj_at_addr(len, Gpa(at + 8))?;
        mem.write_obj_at_addr(flags, Gpa(at + 12))?;
        mem.write_obj_at_addr(next, Gpa(at + 14))?;
        Ok(())
    }

    #[test]
    fn ethernet_scatter_gather_and_backpressure() -> Result<()> {
        let mem = GuestMemory::new(&[(Gpa(RAM), 0x10000)])?;
        let mut q = queue();
        let frame = [0x63; crate::net::MAX_FRAME];
        // No posted buffers, then a header split across two descriptors.
        assert!(!q.receive(&mem, &frame)?);
        descriptor(&mem, 0, 0x3000, 8, 3, 1)?;
        descriptor(&mem, 1, 0x4000, 2048, 2, 0)?;
        mem.write_obj_at_addr(1u16, Gpa(q.avail + 2))?;
        assert!(q.receive(&mem, &frame)?);
        assert_eq!(mem.read_obj_from_addr::<u32>(Gpa(q.used + 8))?, 1526);
        assert_eq!(mem.read_obj_from_addr::<u64>(Gpa(RAM + 0x3000))?, 0);
        assert_eq!(mem.read_obj_from_addr::<u32>(Gpa(RAM + 0x4000))?, 0);

        // Feed the same bytes back through TX. A full backend still completes TX.
        descriptor(&mem, 0, 0x3000, 8, 1, 1)?;
        descriptor(&mem, 1, 0x4000, 1518, 0, 0)?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        for count in 2..=3u16 {
            mem.write_obj_at_addr(count, Gpa(q.avail + 2))?;
            assert!(q.transmit(&mem, &tx)?);
            assert_eq!(mem.read_obj_from_addr::<u16>(Gpa(q.used + 2))?, count);
        }
        assert_eq!(rx.try_recv()?, frame);
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn ethernet_short_rx_does_not_write_partial_data() -> Result<()> {
        let mem = GuestMemory::new(&[(Gpa(RAM), 0x10000)])?;
        let mut q = queue();
        descriptor(&mem, 0, 0x3000, 32, 2, 0)?;
        mem.write_obj_at_addr(1u16, Gpa(q.avail + 2))?;
        mem.write_obj_at_addr(0xffu8, Gpa(RAM + 0x3000))?;
        assert!(q.receive(&mem, &[1; 64])?);
        assert_eq!(mem.read_obj_from_addr::<u32>(Gpa(q.used + 8))?, 0);
        assert_eq!(mem.read_obj_from_addr::<u8>(Gpa(RAM + 0x3000))?, 0xff);
        Ok(())
    }

    #[test]
    fn split_queue_write_barrier_read_and_wrap() -> Result<()> {
        let (_file, disk) = disk()?;
        let mem = GuestMemory::new(&[(Gpa(RAM), 0x10000)])?;
        let mut q = queue();
        let mut overlay = Overlay::default();
        q.next = u16::MAX;
        mem.write_all_at_addr(&[0x42; 512], Gpa(RAM + 0x4000))?;
        for (cmd, sector, status, used) in [
            (1, 8u64, 0u8, 1u32),
            (APPLE_BARRIER, 0, 0, 1),
            (4, 0, 0, 1),
            (0, 8, 0, 513),
            (0, u64::MAX, 1, 1),
            (0x9876, 0, 2, 1),
        ] {
            let pos = u64::from(q.next % q.size);
            let end = q.next.wrapping_add(1);
            descriptor(&mem, 0, 0x3000, 16, 1, if cmd <= 1 { 1 } else { 3 })?;
            let flags = if cmd == 1 { 1 } else { 3 };
            descriptor(&mem, 1, 0x4000, 128, flags, 2)?;
            descriptor(&mem, 2, 0x4080, 384, flags, 3)?;
            descriptor(&mem, 3, 0x5000, 1, 2, 0)?;
            mem.write_obj_at_addr(cmd, Gpa(RAM + 0x3000))?;
            mem.write_obj_at_addr(sector, Gpa(RAM + 0x3008))?;
            mem.write_obj_at_addr(0xffu8, Gpa(RAM + 0x5000))?;
            mem.write_obj_at_addr(end, Gpa(q.avail + 2))?;
            assert!(q.kick(&mem, &disk, &mut overlay)?);
            assert_eq!(mem.read_obj_from_addr::<u16>(Gpa(q.used + 2))?, end);
            assert_eq!(
                mem.read_obj_from_addr::<u32>(Gpa(q.used + 8 + 8 * pos))?,
                used
            );
            assert_eq!(mem.read_obj_from_addr::<u8>(Gpa(RAM + 0x5000))?, status);
            if cmd == 1 {
                mem.write_all_at_addr(&[0; 512], Gpa(RAM + 0x4000))?;
            }
        }
        assert!(!q.kick(&mem, &disk, &mut overlay)?);
        let mut bytes = [0; 512];
        mem.read_exact_at_addr(&mut bytes, Gpa(RAM + 0x4000))?;
        assert_eq!(bytes, [0x42; 512]);
        disk.read_at(&mut bytes, 4096)?;
        assert_eq!(bytes, [0x11; 512]);
        Ok(())
    }

    #[test]
    fn coalescing_is_bounded_by_the_request_limit() -> Result<()> {
        let mem = GuestMemory::new(&[(Gpa(RAM), 0x2000000)])?;
        let q = queue();
        descriptor(&mem, 0, 0x4000, MAX_SEGMENT + 16384, 2, 0)?;
        assert_eq!(q.chain(&mem, 0)?[0].len, MAX_SEGMENT as usize + 16384);
        descriptor(&mem, 0, 0x4000, MAX_TRANSFER as u32, 1, 1)?;
        descriptor(&mem, 1, 0x4000, 512, 2, 0)?;
        assert!(q.chain(&mem, 0).is_err());
        Ok(())
    }

    #[test]
    fn indirect_table_indices_are_local_and_bounded() -> Result<()> {
        let mem = GuestMemory::new(&[(Gpa(RAM), 0x10000)])?;
        let q = queue();
        descriptor(&mem, 3, 0x500, 32, 4, 0)?;
        descriptor(&mem, 0x50, 0x3000, 16, 1, 1)?;
        descriptor(&mem, 0x51, 0x4000, 1, 2, 0)?;
        let chain = q.chain(&mem, 3)?;
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[1].addr, RAM + 0x4000);
        assert!(chain[1].write);
        descriptor(&mem, 0x51, 0x600, 16, 4, 0)?;
        assert!(q.chain(&mem, 3).is_err());
        descriptor(&mem, 0x50, 0x3000, 16, 1, 2)?;
        assert!(q.chain(&mem, 3).is_err());
        for len in [0, 17, 16 * 9] {
            descriptor(&mem, 3, 0x500, len, 4, 0)?;
            assert!(q.chain(&mem, 3).is_err());
        }
        Ok(())
    }

    #[test]
    fn reject_cyclic_and_invalid_dma_before_io() -> Result<()> {
        let mem = GuestMemory::new(&[(Gpa(RAM), 0x10000)])?;
        let mut q = queue();
        descriptor(&mem, 0, 0x3000, 16, 1, 0)?;
        assert!(q.chain(&mem, 0).is_err());
        descriptor(&mem, 0, 0xffff, 16, 0, 0)?;
        assert!(q.chain(&mem, 0).is_err());
        descriptor(&mem, 0, 0x3000, 0, 0, 0)?;
        assert!(q.chain(&mem, 0).is_err());
        q.desc = u64::MAX;
        assert!(q.validate(&mem).is_err());
        Ok(())
    }
}
