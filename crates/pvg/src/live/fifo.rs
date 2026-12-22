//! PVG uses free-running byte counts. The ring cursor wraps separately
//! because the payload capacity need not divide 2^32.
use super::ram::{PAGE, Ram, page, word};
use anyhow::{Context, Result, ensure};

pub struct Fifo {
    pub node: Option<u64>,
    pub stamp: u32,
    pages: Vec<u64>,
    start: u32,
    len: u32,
    pub read: u32,
    pub cursor: u32,
    pub fault: Option<u32>,
}

pub struct Command {
    pub opcode: u16,
    pub stamp: u32,
    pub waits: Vec<(u32, u32)>,
    pub payload: Vec<u8>,
    pub len: u32,
}

impl Command {
    pub(super) fn ready(&self, ram: &Ram, stamps: u64) -> Result<bool> {
        for &(slot, target) in &self.waits {
            let current = ram.word(stamps + u64::from(slot) * 4)?;
            if (current.wrapping_sub(target) as i32) < 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Fifo {
    pub fn root(ram: &Ram, base: u32, start: u32, size: u32) -> Result<Self> {
        ensure!(
            size.is_multiple_of(PAGE as u32) && size <= 64 << 20 && start >= 128 && start < size,
            "bad root ring {start:#x}/{size:#x}"
        );
        ram.offset(page(base), size as usize)?;
        let pages = (0..u64::from(size) / PAGE)
            .map(|n| page(base) + n * PAGE)
            .collect();
        Ok(Self {
            node: None,
            stamp: 0,
            pages,
            start,
            len: size - start,
            read: 0,
            cursor: 0,
            fault: None,
        })
    }
    pub fn child(ram: &Ram, root: u32, id: u32) -> Result<Self> {
        ensure!((1..32).contains(&id), "invalid child FIFO {id}");
        let node = page(root) + 0x400 + u64::from(id - 1) * 20;
        let stamp = ram.word(node + 12)? & 0xffff;
        ensure!(stamp < 32, "bad stamp slot {stamp}");
        let mut list = [0; PAGE as usize];
        ram.read(page(ram.word(node + 16)?), &mut list)?;
        let mut pages = Vec::new();
        for &bytes in list.as_chunks::<4>().0 {
            let ppn = u32::from_le_bytes(bytes);
            if ppn == 0 {
                break;
            }
            let addr = page(ppn);
            ram.offset(addr, PAGE as usize)?;
            pages.push(addr);
        }
        ensure!(!pages.is_empty(), "empty child ring");
        let len = pages.len() as u32 * PAGE as u32;
        ram.put(node + 4, 0)?;
        ram.put(node + 8, u32::MAX)?;
        ram.write(node + 14, &1u16.to_le_bytes())?;
        Ok(Self {
            node: Some(node),
            stamp,
            pages,
            start: 0,
            len,
            read: 0,
            cursor: 0,
            fault: None,
        })
    }
    fn copy(&self, ram: &Ram, skip: u32, mut dst: &mut [u8]) -> Result<()> {
        let mut pos = (self.cursor + skip) % self.len;
        while !dst.is_empty() {
            let absolute = u64::from(self.start + pos);
            let off = absolute % PAGE;
            let n = dst
                .len()
                .min((PAGE - off) as usize)
                .min((self.len - pos) as usize);
            ram.read(self.pages[(absolute / PAGE) as usize] + off, &mut dst[..n])?;
            pos = (pos + n as u32) % self.len;
            dst = &mut dst[n..];
        }
        Ok(())
    }
    pub fn peek(&self, ram: &Ram, written: u32) -> Result<Option<Command>> {
        self.peek_at(ram, written, 0)
    }

    /// Snapshot a subsequent packet without publishing a new read cursor.
    pub fn peek_at(&self, ram: &Ram, written: u32, skip: u32) -> Result<Option<Command>> {
        let available = written.wrapping_sub(self.read);
        ensure!(
            available <= self.len,
            "FIFO overrun {available}/{}",
            self.len
        );
        let available = available.checked_sub(skip).context("short FIFO prefix")?;
        if available < 12 {
            return Ok(None);
        }
        let mut header = [0; 12];
        self.copy(ram, skip, &mut header)?;
        let op = word(&header, 0)?;
        let len = word(&header, 4)?;
        const MAX_WAITS: u32 = 64;
        let waits = op >> 16;
        let prefix = 12 + waits * 8;
        ensure!(
            waits <= MAX_WAITS && len >= prefix && len <= self.len && len <= 4 << 20,
            "invalid FIFO command {op:#x} len {len}"
        );
        if len > available {
            return Ok(None);
        }
        // The wait list is bounded. Snapshot it separately so even a large
        // command can go straight into its final payload allocation.
        let mut barriers = Vec::with_capacity(waits as usize);
        if waits != 0 {
            let mut storage = [0; MAX_WAITS as usize * 8];
            let data = &mut storage[..waits as usize * 8];
            self.copy(ram, skip + 12, data)?;
            for w in data.as_chunks::<8>().0 {
                let index = word(w, 0)?;
                ensure!(index < 32, "invalid wait slot");
                barriers.push((index, word(w, 4)?));
            }
        }
        let mut payload = vec![0; (len - prefix) as usize];
        self.copy(ram, skip + prefix, &mut payload)?;
        Ok(Some(Command {
            opcode: op as u16,
            stamp: word(&header, 8)?,
            waits: barriers,
            payload,
            len,
        }))
    }
    pub fn advance(&mut self, ram: &Ram, cmd: &Command) -> Result<()> {
        self.read = self.read.wrapping_add(cmd.len);
        self.cursor = (self.cursor + cmd.len) % self.len;
        if let Some(n) = self.node {
            ram.put(n + 4, self.read)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_waits_must_be_satisfied_across_stamp_wrap() -> Result<()> {
        let ram = Ram::new(crate::memory::ram(PAGE as usize)?, page(1), PAGE, 0)?;
        let stamps = page(1);
        let cmd = Command {
            opcode: 67,
            stamp: 0,
            waits: vec![(0, u32::MAX - 255), (31, 256)],
            payload: vec![],
            len: 28,
        };
        ram.put(stamps, 0)?;
        ram.put(stamps + 4 * 31, u32::MAX - 255)?;
        assert!(!cmd.ready(&ram, stamps)?);
        ram.put(stamps + 4 * 31, 256)?;
        assert!(cmd.ready(&ram, stamps)?);
        ram.put(stamps, u32::MAX - 511)?;
        assert!(!cmd.ready(&ram, stamps)?);
        assert!(cmd.ready(&ram, page(2)).is_err());
        Ok(())
    }

    #[test]
    fn header_crosses_ring_end_and_free_running_counter_wraps() -> Result<()> {
        let ram = Ram::new(crate::memory::ram(PAGE as usize * 2)?, page(5), PAGE, PAGE)?;
        let mut fifo = Fifo::root(&ram, 5, 128, PAGE as u32)?;
        fifo.cursor = fifo.len - 4;
        fifo.read = u32::MAX - 7;
        ram.put(page(6) - 4, 67 | (1 << 16))?;
        let head = page(5) + 128;
        for (i, w) in [24, 768, 3, 512, 17].into_iter().enumerate() {
            ram.put(head + 4 * i as u64, w)?;
        }
        assert!(fifo.peek(&ram, 15)?.is_none());
        let c = fifo.peek(&ram, 16)?.unwrap();
        assert_eq!((c.opcode, c.stamp), (67, 768));
        assert_eq!(c.waits, [(3, 512)]);
        assert_eq!(c.payload, 17u32.to_le_bytes());
        fifo.advance(&ram, &c)?;
        assert_eq!((fifo.read, fifo.cursor), (16, 20));
        assert!(fifo.peek(&ram, 16)?.is_none());
        assert!(fifo.peek(&ram, 15).is_err());
        Ok(())
    }
    #[test]
    fn maximum_wait_list_wraps_and_validates_before_the_payload() -> Result<()> {
        let ram = Ram::new(crate::memory::ram(PAGE as usize)?, page(5), PAGE, 0)?;
        let mut fifo = Fifo::root(&ram, 5, 128, PAGE as u32)?;
        fifo.cursor = fifo.len - 16;
        let start = page(6) - 16;
        let wrap = page(5) + 128;
        let len = 12 + 64 * 8 + 4;
        ram.put(start, 67 | (64 << 16))?;
        ram.put(start + 4, len)?;
        ram.put(start + 12, 31)?;
        ram.put(wrap, 256)?;
        let last = wrap + 63 * 8 - 4;
        ram.put(last, 7)?;
        ram.put(last + 4, 512)?;
        ram.put(last + 8, 17)?;
        assert!(fifo.peek(&ram, len - 1)?.is_none());
        let cmd = fifo.peek(&ram, len)?.unwrap();
        assert_eq!(cmd.waits.len(), 64);
        assert_eq!(cmd.waits[0], (31, 256));
        assert_eq!(cmd.waits[63], (7, 512));
        assert_eq!(cmd.payload, 17u32.to_le_bytes());
        ram.put(last, 32)?;
        assert!(fifo.peek(&ram, len).is_err());
        ram.put(start, 67 | (65 << 16))?;
        ram.put(start + 4, len + 8)?;
        assert!(fifo.peek(&ram, len + 8).is_err());
        assert_eq!(fifo.read, 0);
        Ok(())
    }
    #[test]
    fn lookahead_wraps_without_releasing_the_head() -> Result<()> {
        let ram = Ram::new(crate::memory::ram(PAGE as usize * 2)?, page(5), PAGE, PAGE)?;
        let mut fifo = Fifo::root(&ram, 5, 128, PAGE as u32)?;
        fifo.cursor = fifo.len - 16;
        fifo.read = u32::MAX - 7;
        for (addr, stamp) in [(page(6) - 16, 256u32), (page(5) + 128, 512)] {
            for (i, word) in [67, 16, stamp, 19].into_iter().enumerate() {
                ram.put(addr + i as u64 * 4, word)?;
            }
        }
        let head = fifo.peek(&ram, 24)?.unwrap();
        assert!(fifo.peek_at(&ram, 23, head.len)?.is_none());
        let tail = fifo.peek_at(&ram, 24, head.len)?.unwrap();
        assert_eq!((head.stamp, tail.stamp), (256, 512));
        assert_eq!((fifo.read, fifo.cursor), (u32::MAX - 7, fifo.len - 16));
        assert!(fifo.peek_at(&ram, 24, 33).is_err());
        fifo.advance(&ram, &head)?;
        assert_eq!(fifo.peek(&ram, 24)?.unwrap().stamp, 512);
        fifo.advance(&ram, &tail)?;
        assert_eq!((fifo.read, fifo.cursor), (24, 16));
        Ok(())
    }
}
