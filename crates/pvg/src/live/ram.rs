//! The VMM sends an fd for a window of guest-physical RAM. Control records
//! are copied into private storage before parsing. GPU mappings use the fd
//! and the same checked address translation.
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

pub const PAGE: u64 = crate::memory::PAGE as u64;
pub fn page(n: u32) -> u64 {
    u64::from(n) * PAGE
}

pub struct Ram {
    file: Arc<File>,
    control: crate::memory::View,
    base: u64,
    size: u64,
    offset: u64,
}

impl Ram {
    pub fn new(file: File, base: u64, size: u64, offset: u64) -> Result<Self> {
        let file_len = file.metadata()?.len();
        ensure!(
            size > 0
                && base.checked_add(size).is_some()
                && offset.checked_add(size).is_some_and(|n| n <= file_len),
            "invalid RAM window"
        );
        Ok(Self {
            control: crate::memory::View::window(&file, offset, size.try_into()?)?,
            file: Arc::new(file),
            base,
            size,
            offset,
        })
    }

    pub fn offset(&self, addr: u64, len: usize) -> Result<u64> {
        let relative = addr
            .checked_sub(self.base)
            .with_context(|| format!("address {addr:#x} below RAM"))?;
        ensure!(
            relative
                .checked_add(len as u64)
                .is_some_and(|e| e <= self.size),
            "address {addr:#x}+{len:#x} outside RAM"
        );
        Ok(self.offset + relative)
    }

    fn offsets(&self, pages: &[u64]) -> Result<Vec<usize>> {
        pages
            .iter()
            .map(|&addr| {
                let offset = self.offset(addr, PAGE as usize)?;
                ensure!(offset.is_multiple_of(PAGE), "unaligned guest RAM file");
                Ok((offset / PAGE) as usize)
            })
            .collect()
    }

    pub fn backing(&self, pages: Vec<u64>) -> Result<crate::memory::Pages> {
        crate::memory::Pages::new(self.file.clone(), self.offsets(&pages)?, pages)
    }

    pub fn view(&self, pages: &[u64]) -> Result<crate::memory::View> {
        crate::memory::View::map(&self.file, &self.offsets(pages)?)
    }

    fn pointer(&self, addr: u64, len: usize) -> Result<*mut u8> {
        let rel = self.offset(addr, len)? - self.offset;
        Ok(self.control.base().as_ptr().wrapping_add(rel as usize))
    }
    pub fn read(&self, addr: u64, dst: &mut [u8]) -> Result<()> {
        let ptr = self.pointer(addr, dst.len())?;
        // SAFETY: host storage is disjoint. Snapshot once before validating
        // a guest record. Never borrow a slice of mutable guest RAM.
        unsafe { std::ptr::copy_nonoverlapping(ptr, dst.as_mut_ptr(), dst.len()) };
        Ok(())
    }
    pub fn write(&self, addr: u64, src: &[u8]) -> Result<()> {
        let ptr = self.pointer(addr, src.len())?;
        // SAFETY: pointer() validated the full write, disjoint from src.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), ptr, src.len()) };
        Ok(())
    }
    pub fn word(&self, addr: u64) -> Result<u32> {
        let p = self.pointer(addr, 4)?.cast::<u32>();
        if p.is_aligned() {
            // SAFETY: this aligned word is in the writable shared mapping.
            Ok(u32::from_le(
                unsafe { AtomicU32::from_ptr(p) }.load(Ordering::Acquire),
            ))
        } else {
            let mut bytes = [0; 4];
            self.read(addr, &mut bytes)?;
            Ok(u32::from_le_bytes(bytes))
        }
    }
    pub fn put(&self, addr: u64, v: u32) -> Result<()> {
        let p = self.pointer(addr, 4)?.cast::<u32>();
        if p.is_aligned() {
            // SAFETY: release guest-visible data before publishing the stamp.
            unsafe { AtomicU32::from_ptr(p) }.store(v.to_le(), Ordering::Release);
            Ok(())
        } else {
            self.write(addr, &v.to_le_bytes())
        }
    }
}

pub fn word(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        data.get(at..)
            .and_then(|s| s.get(..4))
            .context("short u32")?
            .try_into()
            .unwrap(),
    ))
}
pub fn wide(data: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(
        data.get(at..)
            .and_then(|s| s.get(..8))
            .context("short u64")?
            .try_into()
            .unwrap(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn control_mapping_checks_both_ends_and_file_offset() -> Result<()> {
        let file = crate::memory::ram(2 * PAGE as usize)?;
        let start = page(80);
        let ram = Ram::new(file.try_clone()?, start, PAGE, PAGE)?;
        for offset in [0, 11, PAGE - 4] {
            ram.put(start + offset, 0xaabbccdd)?;
            let mut bytes = [0; 4];
            file.read_exact_at(&mut bytes, PAGE + offset)?;
            assert_eq!(bytes, 0xaabbccddu32.to_le_bytes());
            file.write_all_at(&19u32.to_le_bytes(), PAGE + offset)?;
            assert_eq!(ram.word(start + offset)?, 19);
        }
        assert!(ram.word(start - 1).is_err());
        assert!(ram.put(start + PAGE - 3, 0).is_err());
        assert!(ram.read(u64::MAX, &mut [0; 4]).is_err());
        assert!(ram.write(start + PAGE, &[1]).is_err());
        Ok(())
    }
}
