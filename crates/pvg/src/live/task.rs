//! Task addresses are offsets into an Apple GPU address space. Only the
//! task root and intermediate table pages are physical addresses.
use super::ram::{PAGE, Ram, page, wide, word};
use crate::gpu::Gpu;
use anyhow::{Result, ensure};
use std::collections::BTreeSet;

#[derive(Debug)]
pub(super) struct EmptyObject(u32);

impl std::fmt::Display for EmptyObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "empty object entry {}", self.0)
    }
}

impl std::error::Error for EmptyObject {}

pub struct Task {
    pub gpu: Gpu,
    pub(super) imports: super::imports::Imports,
    // A discard can release the host import while the object and address
    // previously returned by resource query 461 still exist in the guest.
    pub(super) addresses: std::collections::BTreeMap<u32, u64>,
    next_address: u64,
    pub(super) bundles: std::collections::BTreeMap<u32, super::bundles::Bundle>,
    pub(super) texture_handles: std::collections::BTreeMap<u32, u64>,
    root: u64,
    table: u32,
    depth: u32,
    length: u64,
    objects: (u64, u32),
    placements: (u64, u32),
}

impl Task {
    pub fn new(gpu: Gpu, ram: &Ram, root: u32, length: u64) -> Result<Self> {
        let root = page(root);
        let mut data = [0; 40];
        ram.read(root, &mut data)?;
        let table = word(&data, 0)?;
        let depth = word(&data, 4)?;
        ensure!(
            (1..=3).contains(&depth) && length > 0 && length <= PAGE << (12 * depth),
            "invalid task root"
        );
        ram.offset(page(table), PAGE as usize)?;
        ram.write(root + 20, &length.to_le_bytes())?;
        Ok(Self {
            gpu,
            imports: Default::default(),
            addresses: Default::default(),
            next_address: PAGE,
            bundles: Default::default(),
            texture_handles: Default::default(),
            root,
            table,
            depth,
            length,
            objects: (wide(&data, 8)?, word(&data, 16)?),
            placements: (wide(&data, 28)?, word(&data, 36)?),
        })
    }
    /// WebKit retains the replies across discards. Assign task-local ranges
    /// so a Vulkan address reused for another object cannot alias a guest
    /// pointer. Only validated argument snapshots contain device addresses.
    pub(super) fn guest_buffer_address(&mut self, id: u32) -> Result<u64> {
        let length = self.gpu.buffer_length(id)?;
        if let Some(address) = self.addresses.get(&id) {
            return Ok(*address);
        }
        let address = self.next_address;
        self.next_address = address
            .checked_add(length)
            .and_then(|end| end.checked_next_multiple_of(PAGE))
            .ok_or_else(|| anyhow::anyhow!("guest buffer address overflow"))?;
        self.addresses.insert(id, address);
        Ok(address)
    }

    pub(super) fn guest_texture_info(&mut self, id: u32) -> Result<[u64; 2]> {
        let [handle, _] = self.gpu.texture_host_info(id)?;
        // Preserve the texture metadata in the upper word. The texture
        // object number names the guest slot for the lifetime of the object.
        ensure!(id != 0 && handle != 0, "invalid indirect texture");
        let guest = (handle & !u64::from(u32::MAX)) | u64::from(id);
        ensure!(
            *self.texture_handles.entry(id).or_insert(guest) == guest,
            "changed texture metadata"
        );
        Ok([guest, u64::from(id)])
    }

    pub fn delete(&mut self, id: u32) {
        self.addresses.remove(&id);
        self.texture_handles.remove(&id);
        self.discard(id);
    }

    pub fn discard(&mut self, id: u32) {
        self.bundles.remove(&id);
        self.gpu.delete(id);
        self.imports.remove(id);
    }

    pub fn delete_object(&mut self, code: u32, id: u32) {
        match code {
            1000 | 1001 | 1012 => self.delete(id),
            _ => self.gpu.delete_object(code, id),
        }
    }

    pub fn set_lists(
        &mut self,
        ram: &Ram,
        objects: (u64, u32),
        placements: (u64, u32),
    ) -> Result<()> {
        for (addr, len) in [objects, placements] {
            self.check(addr, len.into())?;
        }
        ram.write(self.root + 8, &objects.0.to_le_bytes())?;
        ram.put(self.root + 16, objects.1)?;
        ram.write(self.root + 28, &placements.0.to_le_bytes())?;
        ram.put(self.root + 36, placements.1)?;
        self.objects = objects;
        self.placements = placements;
        Ok(())
    }
    pub fn check(&self, addr: u64, len: u64) -> Result<()> {
        ensure!(
            addr.checked_add(len).is_some_and(|end| end <= self.length),
            "task range {addr:#x}+{len:#x} outside {:#x}",
            self.length
        );
        Ok(())
    }
    pub fn translate(&self, ram: &Ram, addr: u64) -> Result<(u64, bool)> {
        let mut pn = self.table;
        let mut writable = false;
        for level in (0..self.depth).rev() {
            let index = ((addr / PAGE) >> (level * 12)) & 4095;
            let entry = ram.word(page(pn) + index * 4)?;
            pn = entry & 0x7fffffff;
            ensure!(pn != 0, "hole at {addr:#x} level {level}");
            writable = entry >> 31 != 0;
        }
        Ok((page(pn) + addr % PAGE, writable))
    }
    pub fn read(&self, ram: &Ram, addr: u64, len: u64) -> Result<Vec<u8>> {
        self.read_checked(ram, addr, len, &BTreeSet::new())
    }

    fn check_writer(&self, written: &BTreeSet<u32>, pa: u64) -> Result<()> {
        if let Some(id) = self.imports.writer(written, pa) {
            anyhow::bail!("CPU access aliases GPU-written resource {id}");
        }
        Ok(())
    }

    pub(super) fn read_checked(
        &self,
        ram: &Ram,
        mut addr: u64,
        len: u64,
        written: &BTreeSet<u32>,
    ) -> Result<Vec<u8>> {
        self.check(addr, len)?;
        ensure!(len <= 16 << 20, "oversize task record");
        let mut bytes = vec![0; len as usize];
        let mut dst = &mut bytes[..];
        while !dst.is_empty() {
            let n = dst.len().min((PAGE - addr % PAGE) as usize);
            let pa = self.translate(ram, addr)?.0;
            self.check_writer(written, pa)?;
            ram.read(pa, &mut dst[..n])?;
            dst = &mut dst[n..];
            addr += n as u64;
        }
        Ok(bytes)
    }
    pub fn object(&self, ram: &Ram, id: u32) -> Result<(u8, Vec<u8>)> {
        ensure!(id < self.objects.1 / 12, "object {id} outside list");
        let addr = self
            .objects
            .0
            .checked_add(12 * u64::from(id))
            .ok_or_else(|| anyhow::anyhow!("object table address overflow"))?;
        let entry = self.read(ram, addr, 12)?;
        let tag = word(&entry, 0)?;
        ensure!(tag as u8 != 0, EmptyObject(id));
        let data = self.read(ram, wide(&entry, 4)?, u64::from(tag >> 8))?;
        Ok((tag as u8, data))
    }

    /// After an empty lookup, snapshot the table once. Return the IDs whose
    /// deletion must be confirmed on the resource FIFO before cancellation.
    pub(super) fn revoked_objects(
        &self,
        ram: &Ram,
        missing: &EmptyObject,
        declared: &[[u8; 8]],
    ) -> Option<BTreeSet<u32>> {
        let (addr, len) = self.objects;
        if len == 0 || len > 1 << 20 || !len.is_multiple_of(12) || declared.is_empty() {
            return None;
        }
        let bytes = self.read(ram, addr, len.into()).ok()?;
        let entries = bytes.as_chunks::<12>().0;
        if missing.0 == 0 || entries.get(missing.0 as usize)?[0] != 0 {
            return None;
        }
        let mut revoked = BTreeSet::new();
        let mut lost_output = false;
        let mut live_input = false;
        let mut synchronize = false;
        for record in declared {
            let id = word(record, 0).ok()?;
            if id == 0 {
                continue;
            }
            let flags = record[4];
            synchronize |= flags & 4 != 0;
            match entries.get(id as usize)?[0] {
                0 => {
                    revoked.insert(id);
                    lost_output |= flags & 2 != 0;
                }
                // A cached buffer, texture or IOSurface texture can outlive
                // the draw. Check its type as well as its coherency flags.
                kind if flags & 7 == 0 && self.gpu.resident(id, flags) => {
                    match kind {
                        1 if self.gpu.buffer_length(id).is_ok() => {}
                        2 | 11 if self.gpu.texture_info(id).is_ok() => {}
                        _ => return None,
                    }
                    live_input = true;
                }
                _ => return None,
            }
        }
        if revoked.is_empty() || (live_input && (!lost_output || synchronize)) {
            return None;
        }
        if entries.iter().any(|entry| entry[0] != 0) {
            // WebKit can revoke the last draw's resources before clearing
            // unrelated entries. Require a dependent delete for the failed
            // binding too. If only that ID was revoked, it must be the
            // declared output of a packet whose other inputs are resident.
            revoked.insert(missing.0);
            if revoked.len() == 1 && !live_input {
                return None;
            }
        }
        Some(revoked)
    }
    pub fn pages(&self, ram: &Ram, addr: u64, len: u64) -> Result<Vec<u64>> {
        self.check(addr, len)?;
        ensure!(
            addr.is_multiple_of(PAGE) && len > 0 && len <= 1 << 32,
            "invalid buffer range"
        );
        (0..len.div_ceil(PAGE))
            .map(|i| Ok(self.translate(ram, addr + i * PAGE)?.0))
            .collect()
    }
}
impl Task {
    pub fn reply(&self, ram: &Ram, id: u32, offset: u64, src: &[u8]) -> Result<()> {
        let (kind, d) = self.object(ram, id)?;
        let len = wide(&d, 0)?;
        ensure!(
            matches!(kind, 1 | 19)
                && offset
                    .checked_add(src.len() as u64)
                    .is_some_and(|end| end <= len),
            "invalid reply buffer {id}"
        );
        let start = page(word(&d, 8)?);
        self.check(start, len)?;
        self.write_checked(ram, start + offset, src, &BTreeSet::new())
    }
    pub(super) fn write_checked(
        &self,
        ram: &Ram,
        mut addr: u64,
        mut src: &[u8],
        written: &BTreeSet<u32>,
    ) -> Result<()> {
        self.check(addr, src.len() as u64)?;
        // Check every destination before the first store. Do not translate
        // again after checking a guest-controlled mapping.
        let mut chunks = Vec::new();
        while !src.is_empty() {
            let n = src.len().min((PAGE - addr % PAGE) as usize);
            let (pa, writable) = self.translate(ram, addr)?;
            ensure!(writable, "read-only task page at {addr:#x}");
            self.check_writer(written, pa)?;
            ram.offset(pa, n)?;
            chunks.push((pa, &src[..n]));
            addr += n as u64;
            src = &src[n..];
        }
        for (pa, bytes) in chunks {
            ram.write(pa, bytes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        gpu::TEST_DEVICE,
        memory::{self, BufferRange, View},
    };
    #[test]
    #[ignore = "requires Vulkan"]
    fn texture_handle_survives_descriptor_reuse() -> Result<()> {
        use crate::{abi::Texture2D, gpu::AttachmentUse};
        let _lock = TEST_DEVICE.lock().unwrap();
        let ram = Ram::new(memory::ram(3 * PAGE as usize)?, page(1), 3 * PAGE, 0)?;
        ram.put(page(1), 2)?;
        ram.put(page(1) + 4, 1)?;
        let mut task = Task::new(Gpu::new()?, &ram, 1, PAGE)?;
        let spec = Texture2D {
            width: 8,
            height: 8,
            samples: 1,
            format: 80,
            usage: 1,
            storage: 2,
            swizzle: [2, 3, 4, 5],
        };
        task.gpu.texture(19, spec, None, AttachmentUse::General)?;
        let host = task.gpu.texture_host_info(19)?;
        let guest = task.guest_texture_info(19)?;
        task.discard(19);
        // The first descriptor can now be granted to another texture.
        task.gpu.texture(20, spec, None, AttachmentUse::General)?;
        task.gpu.texture(19, spec, None, AttachmentUse::General)?;
        assert_ne!(host, task.gpu.texture_host_info(19)?);
        assert_eq!(guest, task.guest_texture_info(19)?);
        assert_ne!(guest, task.guest_texture_info(20)?);
        task.delete(19);
        assert!(!task.texture_handles.contains_key(&19));
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn discarded_buffer_keeps_only_the_guest_address_until_deletion() -> Result<()> {
        let _lock = TEST_DEVICE.lock().unwrap();
        let ram = Ram::new(memory::ram(3 * PAGE as usize)?, page(1), 3 * PAGE, 0)?;
        ram.put(page(1), 2)?;
        ram.put(page(1) + 4, 1)?;
        let mut task = Task::new(Gpu::new()?, &ram, 1, PAGE)?;
        let file = memory::ram(3 * PAGE as usize)?;
        let range = BufferRange {
            id: 7,
            offset: 0,
            size: PAGE,
        };
        // Keep a sibling in the first allocation to force the new import
        // onto a different device address.
        let sibling = BufferRange {
            id: 8,
            offset: PAGE,
            size: PAGE,
        };
        task.gpu
            .import(View::map(&file, &[0, 1])?, &[range, sibling])?;
        let address = task.guest_buffer_address(7)?;
        let sibling = task.guest_buffer_address(8)?;
        assert!(address + PAGE <= sibling);
        task.discard(7);
        assert!(!task.gpu.contains(7));
        assert_eq!(task.addresses.get(&7), Some(&address));
        task.gpu.import(View::map(&file, &[2])?, &[range])?;
        assert_ne!(task.gpu.buffer_gpu_address(7)?, address);
        assert_eq!(task.guest_buffer_address(7)?, address);
        task.delete_object(1000, 7);
        assert!(!task.addresses.contains_key(&7));
        task.gpu.import(View::map(&file, &[2])?, &[range])?;
        assert!(task.guest_buffer_address(7)? >= sibling + PAGE);
        Ok(())
    }
}
