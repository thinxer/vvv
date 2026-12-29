//! IOSurface descriptors describe scattered physical pages independently
//! of the GPU task's virtual address space.
use super::ram::{PAGE, Ram, page, wide, word};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    os::fd::{AsFd, OwnedFd},
};

pub struct Surface {
    scanout: std::cell::OnceCell<crate::memory::View>,
    pub texture_buffer: crate::gpu::SurfaceBuffer,
    pub gpu_source: std::cell::OnceCell<crate::gpu::scanout::Source>,
    desc: u64,
    pub pages: Vec<u64>,
    pub planes: Vec<(u64, u64)>,
    pub offset: u64,
    pub size: u64,
    pub width: u64,
    pub height: u64,
    pub stride: u64,
    pub format: u32,
    pub read_only: bool,
}

pub struct Mapper {
    irq: OwnedFd,
    base: u64,
    count: u64,
    table: u64,
    produced: u64,
    consumed: u64,
    v2: bool,
    pub(super) video: Option<std::sync::Arc<super::video::Registry>>,
    pub surfaces: BTreeMap<u32, Surface>,
}

impl Mapper {
    pub fn new(irq: OwnedFd) -> Self {
        Self {
            irq,
            base: 0,
            count: 0,
            table: 0,
            produced: 0,
            consumed: 0,
            v2: false,
            video: None,
            surfaces: BTreeMap::new(),
        }
    }
    fn clear(&mut self) {
        if let Some(video) = &self.video {
            video.clear();
        }
        self.surfaces.clear();
    }
    pub fn read(&self, off: u64, size: u8) -> u64 {
        let v = match off {
            0x1000 => self.base,
            0x1008 => self.count,
            0x1010 => self.table,
            0x1018 => self.produced,
            0x1020 => self.consumed,
            0x1028 => 1,
            0x1030 => u64::from(self.v2),
            _ => u64::MAX,
        };
        if size == 4 { v & 0xffff_ffff } else { v }
    }
    pub fn write(&mut self, ram: &Ram, off: u64, value: u64) -> Result<()> {
        match off {
            0x1000 => self.base = value,
            0x1008 => {
                ensure!(value <= 65536, "oversize surface ring");
                self.count = value;
            }
            0x1010 => {
                self.clear();
                self.table = value;
            }
            0x1018 => {
                self.produced = value;
                self.run(ram)?;
            }
            0x1020 if self.base == 0 || self.count == 0 => self.consumed = value,
            0x1030 => {
                self.v2 = value & 1 != 0;
                self.table = 0;
                self.clear();
            }
            _ => {}
        }
        Ok(())
    }
    fn run(&mut self, ram: &Ram) -> Result<()> {
        if self.base == 0 || self.count == 0 || self.table == 0 {
            return Ok(());
        }
        ram.offset(self.base, self.count as usize * 16)?;
        ram.offset(self.table, PAGE as usize)?;
        ensure!(
            self.produced.wrapping_sub(self.consumed) <= self.count,
            "surface ring overrun"
        );
        while self.consumed != self.produced {
            let slot = self.base + self.consumed % self.count * 16;
            let mut data = [0; 8];
            ram.read(slot, &mut data)?;
            let id = word(&data, 4)?;
            let op = word(&data, 0)?;
            let result = match op {
                1 => self.map(ram, id).map(|()| 0),
                2 => self.unmap(ram, id),
                _ => Err(anyhow::anyhow!("unsupported surface opcode")),
            };
            let status = result.unwrap_or_else(|error| {
                eprintln!("IOSurface {op} id {id}: {error:#}");
                if op > 2 { 0xe00002c7 } else { 0xe00002c2 }
            });
            ram.put(slot + 8, status)?;
            self.consumed = self.consumed.wrapping_add(1);
            vvv_pvg_proto::signal_eventfd(self.irq.as_fd())?;
        }
        Ok(())
    }
    fn unmap(&mut self, ram: &Ram, id: u32) -> Result<u32> {
        if let Some(video) = &self.video
            && !video.unmap(id)
        {
            return Ok(0xe000_02d5); // kIOReturnBusy
        }
        let s = self.surfaces.remove(&id).context("unknown surface")?;
        ram.put(s.desc, ram.word(s.desc)? & !2)?;
        Ok(0)
    }
    fn map(&mut self, ram: &Ram, id: u32) -> Result<()> {
        ensure!(
            id < 8192 && !self.surfaces.contains_key(&id),
            "bad or duplicate surface id"
        );
        let n = u64::from(id) * if self.v2 { 1024 } else { 512 };
        let entry = ram.word(self.table + n / PAGE * 4)?;
        ensure!(entry & 1 != 0, "invalid descriptor page");
        let desc = page(entry >> 2) + n % PAGE;
        let mut data = [0; 1024];
        ram.read(desc, &mut data[..if self.v2 { 1024 } else { 512 }])?;
        let root = word(&data, 0)?;
        ensure!(root & 1 != 0, "invalid descriptor");
        let format = word(&data, 4)?;
        let (offset, size, width, height, stride, flags) = if self.v2 {
            (
                wide(&data, 8)?,
                wide(&data, 24)?,
                wide(&data, 32)?,
                wide(&data, 40)?,
                wide(&data, 48)?,
                data[65],
            )
        } else {
            (
                word(&data, 8)?.into(),
                word(&data, 16)?.into(),
                (word(&data, 20)? >> 8).into(),
                (word(&data, 24)? >> 8).into(),
                word(&data, 28)?.into(),
                data[39] & 1,
            )
        };
        ensure!(size <= 1 << 32 && offset <= size, "invalid allocation size");
        let pages = if flags & 2 != 0 {
            Vec::new()
        } else {
            walk(ram, page(root >> 2), size.div_ceil(PAGE))?
        };
        let plane_count = if self.v2 { data[62] } else { data[36] };
        ensure!(plane_count <= 7, "too many planes");
        let mut planes = Vec::new();
        for plane in 1..=usize::from(plane_count) {
            let (base, pitch) = if self.v2 {
                (
                    wide(&data, 128 * plane + 8)?,
                    wide(&data, 128 * plane + 48)?,
                )
            } else {
                (
                    u64::from(word(&data, 64 * plane + 8)?),
                    u64::from(word(&data, 64 * plane + 28)?),
                )
            };
            ensure!(base < size, "invalid plane offset");
            planes.push((base, pitch));
        }
        if !planes.is_empty() && crate::trace() {
            eprintln!(
                "surface {id} {format:#x} {width}x{height} size {size} plane layouts {planes:?}"
            );
        }
        let s = Surface {
            scanout: Default::default(),
            texture_buffer: Default::default(),
            gpu_source: Default::default(),
            planes,
            desc,
            pages,
            offset,
            size,
            width,
            height,
            stride,
            format,
            read_only: flags & 1 != 0,
        };
        if crate::trace() {
            eprintln!(
                "surface {id} {}x{} fmt={:#x} pitch={} offset={} size={} pages={} ro={}",
                s.width,
                s.height,
                s.format,
                s.stride,
                s.offset,
                s.size,
                s.pages.len(),
                s.read_only
            );
        }
        ram.put(desc, root | 2)?;
        if let Some(video) = &self.video
            && plane_count == 2
            && !s.pages.is_empty()
        {
            let dimensions = |i: usize| -> Result<(u64, u64)> {
                if self.v2 {
                    Ok((wide(&data, i * 128 + 32)?, wide(&data, i * 128 + 40)?))
                } else {
                    Ok((
                        (word(&data, i * 64 + 20)? >> 8).into(),
                        (word(&data, i * 64 + 24)? >> 8).into(),
                    ))
                }
            };
            // Graphics may use layouts outside VideoToolbox's 4:2:0 subset.
            if let Err(error) = video.map(ram, id, &s, [dimensions(1)?, dimensions(2)?])
                && crate::trace()
            {
                eprintln!("surface {id} unavailable to codecs: {error:#}");
            }
        }
        self.surfaces.insert(id, s);
        Ok(())
    }
}

fn walk(ram: &Ram, root: u64, count: u64) -> Result<Vec<u64>> {
    let mut pages = Vec::with_capacity(count as usize);
    let entries = PAGE / 4;
    let mut data = [0; PAGE as usize];
    for i in 0..count.div_ceil(entries) {
        let table = if count <= entries {
            root
        } else {
            let entry = ram.word(root + 4 * i)?;
            ensure!(entry & 3 == 3, "invalid surface page table");
            page(entry >> 2)
        };
        ram.read(table, &mut data)?;
        for &e in data
            .as_chunks::<4>()
            .0
            .iter()
            .take((count - i * entries) as usize)
        {
            let entry = u32::from_le_bytes(e);
            ensure!(entry & 3 == 1, "invalid surface page");
            let addr = page(entry >> 2);
            ram.offset(addr, PAGE as usize)?;
            pages.push(addr);
        }
    }
    Ok(pages)
}

impl Surface {
    /// Reuse a CPU mapping only until this IOSurface is unmapped. The same
    /// guest ID can later name an unrelated set of physical pages.
    pub fn scanout(&self, ram: &Ram) -> Result<&crate::memory::View> {
        if self.scanout.get().is_none() {
            let view = ram.view(&self.pages)?;
            ensure!(view.len() as u64 >= self.size, "short mapped surface");
            let _ = self.scanout.set(view);
        }
        Ok(self.scanout.get().unwrap())
    }

    pub fn snapshot(&self, ram: &Ram, mut offset: u64, len: usize) -> Result<Vec<u8>> {
        ensure!(
            len <= 256 << 20
                && offset
                    .checked_add(len as u64)
                    .is_some_and(|n| n <= self.size),
            "surface range"
        );
        let mut data = vec![0; len];
        let mut dst = &mut data[..];
        while !dst.is_empty() {
            let page = self
                .pages
                .get((offset / PAGE) as usize)
                .context("missing IOSurface page")?;
            let chunk = dst.len().min((PAGE - offset % PAGE) as usize);
            ram.read(*page + offset % PAGE, &mut dst[..chunk])?;
            dst = &mut dst[chunk..];
            offset += chunk as u64;
        }
        Ok(data)
    }
    /// RGB10_420_2P exposes the three raw codes as Cr, Y, Cb. The pinned
    /// runtime has a native two-plane sampler for 505 but lacks one for 543.
    pub fn codes(&self, ram: &Ram, width: u32, height: u32) -> Result<Vec<u8>> {
        let [(y_offset, y_pitch), (uv_offset, uv_pitch)] = self.planes[..] else {
            anyhow::bail!("expected two planes")
        };
        let (w, h) = (width as usize, height as usize);
        ensure!(
            w > 0
                && h > 0
                && w <= 8192
                && h <= 8192
                && w as u64 <= self.width
                && h as u64 <= self.height,
            "invalid 420 extent"
        );
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        ensure!(
            y_pitch >= width as u64 * 2
                && y_pitch <= 65536
                && uv_pitch >= cw as u64 * 4
                && uv_pitch <= 65536,
            "bad plane stride"
        );
        let (yp, up) = (y_pitch as usize, uv_pitch as usize);
        let y = self.snapshot(ram, y_offset, (h - 1) * yp + w * 2)?;
        let uv = self.snapshot(ram, uv_offset, (ch - 1) * up + cw * 4)?;
        let mut pixels = vec![0; w * h * 4];
        let code = |a: &[u8], i: usize| u32::from(u16::from_le_bytes([a[i], a[i + 1]]) >> 6);
        // Centred 4:2:0 chroma. Adjacent pairs of luma texels use the
        // same nearest chroma and a neighbour on the left/right or above/below.
        let neighbour = |i: usize, n: usize| {
            if i.is_multiple_of(2) {
                (i / 2).saturating_sub(1)
            } else {
                (i / 2 + 1).min(n - 1)
            }
        };
        for (j, row) in pixels.chunks_exact_mut(w * 4).enumerate() {
            let a = j / 2 * up;
            let b = neighbour(j, ch) * up;
            for (i, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let l = code(&y, j * yp + 2 * i);
                let x = i / 2 * 4;
                let z = neighbour(i, cw) * 4;
                let c = |k| {
                    (9 * code(&uv, a + x + k)
                        + 3 * code(&uv, a + z + k)
                        + 3 * code(&uv, b + x + k)
                        + code(&uv, b + z + k)
                        + 8)
                        >> 4
                };
                *pixel = (c(2) | l << 10 | c(0) << 20 | 3 << 30).to_le_bytes();
            }
        }
        Ok(pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codec_mapping_holds_the_original_pages_until_release() -> Result<()> {
        use super::super::video::Registry;
        use reims_vgpu_video_core::surfaces::{MappingId, Surfaces};
        use std::sync::Arc;

        // Two discontiguous planes. The final allocation stops short of
        // the last page boundary. Exercise both guest descriptor layouts.
        let ram = Ram::new(crate::memory::ram(8 * PAGE as usize)?, page(8), 8 * PAGE, 0)?;
        let registry = Arc::new(Registry::default());
        let mut mapper = Mapper::new(vvv_pvg_proto::create_eventfd()?);
        mapper.video = Some(registry.clone());
        const ID: u32 = 1;
        for v2 in [false, true] {
            mapper.write(&ram, 0x1030, v2.into())?;
            mapper.write(&ram, 0x1010, page(8))?;
            ram.put(page(8), 9 << 2 | 1)?;
            let step = if v2 { 128 } else { 64 };
            let desc = page(9) + 8 * step;
            ram.put(desc, 10 << 2 | 1)?;
            ram.put(desc + 4, u32::from_be_bytes(*b"420v"))?;
            ram.put(page(10), 14 << 2 | 1)?;
            ram.put(page(10) + 4, 12 << 2 | 1)?;
            ram.put(page(14), 0x11223344)?;
            ram.put(page(12), 0x55667788)?;
            let size = desc + if v2 { 24 } else { 16 };
            let allocation = PAGE as u32 + 64 * 16;
            ram.put(size, allocation)?;
            for (i, (offset, width, height)) in [(0, 64, 32), (0, 64, 32), (PAGE as u32, 32, 16)]
                .into_iter()
                .enumerate()
            {
                let p = desc + i as u64 * step;
                ram.put(p + 8, offset)?;
                if v2 {
                    ram.put(p + 32, width)?;
                    ram.put(p + 40, height)?;
                    ram.put(p + 48, 64)?;
                } else {
                    ram.put(p + 20, width << 8)?;
                    ram.put(p + 24, height << 8)?;
                    ram.put(p + 28, 64)?;
                }
            }
            ram.write(desc + if v2 { 62 } else { 36 }, &[2])?;
            mapper.map(&ram, ID)?;
            assert!(registry.retain(MappingId((1 << 32) | 1)).is_err());
            let held = registry.retain(MappingId(1))?;
            assert_eq!(held.layout().planes[1].offset, PAGE as usize);
            let memory = held.device_memory().unwrap();
            let identity = memory.identity();
            let view = memory.host_view()?;
            assert_eq!(memory.length(), allocation as usize);
            assert!(held.read(&mut |_| panic!()).is_err());
            assert!(held.write(&mut |_| panic!()).is_err());
            assert_eq!(mapper.unmap(&ram, ID)?, 0xe000_02d5);
            assert_ne!(ram.word(desc)? & 2, 0);
            drop(held);
            assert_eq!(mapper.unmap(&ram, ID)?, 0);
            assert!(!identity.is_live());
            assert!(registry.retain(MappingId(1)).is_err());
            // The import's view outlives the mapping and stays in page order.
            assert_eq!(view.size, 2 * PAGE as usize);
            // SAFETY: both words are aligned and inside the live test view.
            unsafe {
                assert_eq!(view.first.cast::<u32>().as_ptr().read(), 0x11223344);
                assert_eq!(
                    view.first.add(PAGE as usize).cast::<u32>().as_ptr().read(),
                    0x55667788
                );
            }
            // A shortened surface is still a valid graphics mapping, but
            // the codec must not use page padding as a writable last row.
            ram.put(size, allocation - 1)?;
            mapper.map(&ram, ID)?;
            assert!(registry.retain(MappingId(1)).is_err());
            assert_eq!(mapper.unmap(&ram, ID)?, 0);
            ram.put(size, allocation)?;
            ram.write(desc + if v2 { 65 } else { 39 }, &[1])?;
            mapper.map(&ram, ID)?;
            let source = registry.retain(MappingId(1))?;
            assert!(source.device_memory().is_none());
            assert_ne!(
                identity.key(),
                source.source_memory().unwrap().identity().key()
            );
            mapper.write(&ram, 0x1010, 0)?;
            assert!(registry.retain(MappingId(1)).is_err());
        }
        Ok(())
    }

    #[test]
    fn raw_codes_preserve_channel_order_and_filter_centered_chroma() -> Result<()> {
        let ram = Ram::new(crate::memory::ram(PAGE as usize * 2)?, page(3), PAGE * 2, 0)?;
        let s = Surface {
            scanout: Default::default(),
            texture_buffer: Default::default(),
            gpu_source: Default::default(),
            desc: 0,
            pages: vec![page(4), page(3)],
            planes: vec![(PAGE - 8, 8), (PAGE, 8)],
            offset: 0,
            size: PAGE + 8,
            width: 4,
            height: 1,
            stride: 0,
            format: u32::from_be_bytes(*b"x420"),
            read_only: true,
        };
        let encode = |v: [u16; 4]| {
            v.into_iter()
                .flat_map(|x| (x << 6).to_le_bytes())
                .collect::<Vec<_>>()
        };
        ram.write(page(5) - 8, &encode([100, 200, 300, 400]))?;
        ram.write(page(3), &encode([64, 960, 128, 64]))?;
        let pixels = s.codes(&ram, 4, 1)?;
        let packed = |cr: u32, y: u32, cb: u32| cr | (y << 10) | (cb << 20) | (3 << 30);
        assert_eq!(word(&pixels, 0)?, packed(960, 100, 64));
        assert_eq!(word(&pixels, 4)?, packed(736, 200, 80));
        assert_eq!(word(&pixels, 8)?, packed(288, 300, 112));
        assert_eq!(word(&pixels, 12)?, packed(64, 400, 128));
        assert!(s.snapshot(&ram, PAGE, 9).is_err());
        Ok(())
    }
    #[test]
    fn surface_pages_follow_table_order_and_validate_each_leaf() -> Result<()> {
        let ram = Ram::new(crate::memory::ram(4 * PAGE as usize)?, page(8), 4 * PAGE, 0)?;
        ram.put(page(8), 11 << 2 | 1)?;
        ram.put(page(8) + 4, 10 << 2 | 1)?;
        assert_eq!(walk(&ram, page(8), 2)?, [page(11), page(10)]);
        ram.put(page(8) + 4, 12 << 2 | 1)?;
        assert!(walk(&ram, page(8), 2).is_err());
        ram.put(page(8) + 4, 10 << 2 | 3)?;
        assert!(walk(&ram, page(8), 2).is_err());
        ram.put(page(8), 9 << 2 | 3)?;
        ram.put(page(8) + 4, 10 << 2 | 3)?;
        ram.write(page(9), &(11_u32 << 2 | 1).to_le_bytes().repeat(4096))?;
        ram.put(page(10), 11 << 2 | 1)?;
        assert_eq!(walk(&ram, page(8), 4097)?.len(), 4097);
        ram.put(page(10), 0)?;
        assert!(walk(&ram, page(8), 4097).is_err());
        Ok(())
    }
}
