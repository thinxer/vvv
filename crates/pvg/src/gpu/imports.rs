//! Retain the mapping of a retired guest allocation. A new Metal buffer
//! still gets its own bounds, and textures and their validity start fresh.
use super::{Gpu, Texture, Texture2D, View, rt};
use crate::memory::{ImageLayout, PAGE};
use anyhow::{Result, ensure};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::{Rc, Weak},
};

const MAX_PAGES: usize = (64 << 20) / PAGE;
const MAX_IMPORTS: usize = 128;

// WebKit rotates through dozens of 1024 x 1024 BGRA tiles. Bound both
// the number of retained bindings and the size of each import.
const MAX_SURFACES: usize = 96;
const SURFACE_PAGES: std::ops::RangeInclusive<usize> = (1 << 20) / PAGE..=(4 << 20) / PAGE;

const MAX_IMAGES: usize = 16;
const MAX_IMAGE_BYTES: u64 = 128 << 20;

// In-place views have no separate pixel storage. Keep their descriptor
// leases, but never let an idle view keep the Rust buffer identity live.
// A new buffer over the same pages or even the same block must miss.
struct IdleImage {
    task: Weak<()>,
    buffer: Weak<rt::Buffer>,
    offset: u64,
    pitch: u64,
    bytes: u64,
    texture: Texture,
}

struct Entry {
    pages: Box<[u64]>,
    size: u64,
    block: rt::Block,
    task: Rc<()>,
    // Deletion retires the buffer ID, but another texture, a staged level
    // or a view of either can still hold the original buffer.
    users: Weak<rt::Buffer>,
}

#[derive(Default)]
struct Pool {
    // The device already owns the live buffers. Bound the bookkeeping for
    // them separately so their creation does not evict reusable mappings.
    live: VecDeque<Entry>,
    retired: VecDeque<Entry>,
    images: VecDeque<IdleImage>,
    surfaces: VecDeque<Weak<SurfacePin>>,
}

fn insert(entries: &mut VecDeque<Entry>, entry: Entry) {
    let total = entry.pages.len() + entries.iter().map(|e| e.pages.len()).sum::<usize>();
    if total > MAX_PAGES || entries.len() >= MAX_IMPORTS {
        // The driver can hold queue submissions behind a series of frees.
        // Replace the oldest mapping that makes enough room on its own.
        // An active buffer always retains its own reference to the block.
        let needed = total.saturating_sub(MAX_PAGES);
        let Some(oldest) = entries.iter().position(|e| e.pages.len() >= needed) else {
            return;
        };
        entries.remove(oldest);
    }
    entries.push_back(entry);
}

// Both limits apply device-wide. A task can evict another task's entries but
// can only reuse its own. The token is independent of guest object IDs.
#[derive(Default)]
pub(super) struct GuestImports {
    pool: Rc<RefCell<Pool>>,
    task: Rc<()>,
}

impl Drop for GuestImports {
    fn drop(&mut self) {
        let mut pool = self.pool.borrow_mut();
        let other = |e: &Entry| !Rc::ptr_eq(&self.task, &e.task);
        pool.live.retain(other);
        pool.retired.retain(other);
        let task = Rc::downgrade(&self.task);
        pool.images
            .retain(|image| !image.task.ptr_eq(&task) && image.buffer.strong_count() != 0);
    }
}

impl GuestImports {
    pub(super) fn recycle_image(&self, mut texture: Texture) {
        let Some((rows, buffer)) = texture.rows.take() else {
            return;
        };
        // Both the row binding and the ID being deleted are about to go
        // away. Only another live owner can present this same buffer again.
        let bytes = buffer.length();
        if Rc::strong_count(&buffer) <= 2 || bytes > (MAX_PAGES * PAGE) as u64 {
            return;
        }
        let mut pool = self.pool.borrow_mut();
        let images = &mut pool.images;
        images.retain(|image| image.buffer.strong_count() != 0);
        let mut total = bytes + images.iter().map(|image| image.bytes).sum::<u64>();
        while images.len() >= MAX_IMAGES || total > MAX_IMAGE_BYTES {
            total -= images.pop_front().unwrap().bytes;
        }
        images.push_back(IdleImage {
            task: Rc::downgrade(&self.task),
            buffer: Rc::downgrade(&buffer),
            offset: rows.offset,
            pitch: rows.row_bytes,
            bytes,
            texture,
        });
    }

    pub(super) fn take_image(
        &self,
        buffer: &Rc<rt::Buffer>,
        rows: ImageLayout,
        spec: Texture2D,
    ) -> Option<Texture> {
        let task = Rc::downgrade(&self.task);
        let source = Rc::downgrade(buffer);
        let mut pool = self.pool.borrow_mut();
        let pos = pool.images.iter().rposition(|image| {
            image.buffer.ptr_eq(&source)
                && image.task.ptr_eq(&task)
                && image.offset == rows.offset
                && image.pitch == rows.row_bytes
                && image.texture.desc == spec
        })?;
        let mut texture = pool.images.remove(pos)?.texture;
        texture.rows = Some((rows, buffer.clone()));
        Some(texture)
    }

    pub(super) fn task(&self) -> Self {
        Self {
            pool: self.pool.clone(),
            task: Rc::default(),
        }
    }

    pub(super) fn forget(&self, buffer: &rt::Buffer) {
        let id = buffer.block();
        self.pool.borrow_mut().live.retain(|e| e.block.id != id);
    }

    pub(super) fn retire(&self, buffer: &Rc<rt::Buffer>) {
        let id = buffer.block();
        let mut pool = self.pool.borrow_mut();
        if Rc::strong_count(buffer) == 1 && !pool.images.is_empty() {
            let last = Rc::downgrade(buffer);
            pool.images.retain(|image| !image.buffer.ptr_eq(&last));
        }
        if let Some(pos) = pool.live.iter().position(|e| e.block.id == id) {
            let mut entry = pool.live.remove(pos).unwrap();
            entry.users = Rc::downgrade(buffer);
            insert(&mut pool.retired, entry);
        }
    }

    fn available(&self, pages: &[u64], size: u64) -> Option<usize> {
        self.pool.borrow().retired.iter().rposition(|e| {
            e.size == size
                && Rc::ptr_eq(&self.task, &e.task)
                && e.users.strong_count() == 0
                && &*e.pages == pages
        })
    }

    fn take(&self, pages: &[u64], size: u64) -> Option<Entry> {
        let pos = self.available(pages, size)?;
        self.pool.borrow_mut().retired.remove(pos)
    }
}

/// The mapper owns one of these for the lifetime of an IOSurface mapping.
/// Unlike a retired block, this is the very same live buffer. Two tasks
/// given this mapping by the guest can bind it under different object IDs.
#[derive(Default)]
pub(crate) struct SurfaceBuffer {
    current: RefCell<Weak<rt::Buffer>>,
    pin: Rc<SurfacePin>,
}

// The mapping owns the extra buffer reference, so unmapping releases it
// immediately. Eviction only drops that reference. Other bindings and views
// remain live and can still share the buffer through SurfaceBuffer::current.
#[derive(Default)]
struct SurfacePin(Cell<Option<Rc<rt::Buffer>>>);

impl Pool {
    fn retain_surface(&mut self, pin: &Rc<SurfacePin>, buffer: &Rc<rt::Buffer>) {
        let key = Rc::downgrade(pin);
        self.surfaces
            .retain(|old| old.strong_count() != 0 && !old.ptr_eq(&key));
        if self.surfaces.len() == MAX_SURFACES
            && let Some(old) = self.surfaces.pop_front().and_then(|old| old.upgrade())
        {
            old.0.take();
        }
        pin.0.set(Some(buffer.clone()));
        self.surfaces.push_back(key);
    }
}

impl Gpu {
    pub(crate) fn cached_import(&self, pages: &[u64], size: u64) -> bool {
        self.guest_imports.available(pages, size).is_some()
    }

    pub(crate) fn import_surface(
        &mut self,
        surface: &SurfaceBuffer,
        id: u32,
        pages: &[u64],
        size: u64,
        map: impl FnOnce() -> Result<View>,
    ) -> Result<()> {
        let mut current = surface.current.borrow_mut();
        // An expired weak reference still identifies a previous binding,
        // even when the guest released every ID between frames.
        let repeat = !current.ptr_eq(&Weak::new());
        if let Some(buffer) = current.upgrade() {
            ensure!(!self.buffers.contains_key(&id), "live buffer {id}");
            ensure!(buffer.length() == size, "changed surface length");
            self.buffers.insert(id, buffer);
        } else {
            self.import_pages(id, pages, size, map)?;
            *current = Rc::downgrade(self.shared_buffer(id)?);
        }
        // Only promote a mapping on a second binding. Streaming images
        // seen once should not displace the compositor's rotating surfaces.
        if repeat && self.is_gb10() && SURFACE_PAGES.contains(&pages.len()) {
            self.guest_imports
                .pool
                .borrow_mut()
                .retain_surface(&surface.pin, self.shared_buffer(id)?);
        }
        Ok(())
    }

    /// A live task always uses one RAM window. Compare the freshly translated
    /// physical pages in order, including the final partially used page.
    pub fn import_pages(
        &mut self,
        id: u32,
        pages: &[u64],
        size: u64,
        map: impl FnOnce() -> Result<View>,
    ) -> Result<()> {
        ensure!(!self.buffers.contains_key(&id), "live buffer {id}");
        let (buffer, entry) = self.guest_buffer(pages, size, map)?;
        self.buffers.insert(id, buffer);
        if let Some(entry) = entry {
            insert(&mut self.guest_imports.pool.borrow_mut().live, entry);
        }
        Ok(())
    }

    // A delayed transfer can first run through a view, after the guest
    // buffer number has been recycled. Never put it back under that number.
    // The weak reference keeps the block unavailable until the last view
    // drops. The same page and entry budgets cover both kinds of import.
    pub(super) fn staging_buffer(
        &self,
        pages: &crate::memory::Pages,
        size: u64,
    ) -> Result<Rc<rt::Buffer>> {
        let (buffer, entry) = self.guest_buffer(pages.guest(), size, || pages.map())?;
        if let Some(mut entry) = entry {
            entry.users = Rc::downgrade(&buffer);
            insert(&mut self.guest_imports.pool.borrow_mut().retired, entry);
        }
        Ok(buffer)
    }

    fn guest_buffer(
        &self,
        pages: &[u64],
        size: u64,
        map: impl FnOnce() -> Result<View>,
    ) -> Result<(Rc<rt::Buffer>, Option<Entry>)> {
        if let Some(mut entry) = self.guest_imports.take(pages, size) {
            let buffer = self.device.new_buffer(entry.block.id, 0, size, None)?;
            entry.users = Weak::new();
            return Ok((Rc::new(buffer), Some(entry)));
        }
        let view = map()?;
        ensure!(
            view.len() / PAGE == pages.len(),
            "guest page count mismatch"
        );
        ensure!(
            size > 0 && size <= view.len() as u64,
            "buffer exceeds guest view"
        );
        let block = self.import_view(view)?;
        let buffer = self.device.new_buffer(block.id, 0, size, None)?;
        let entry = (pages.len() <= MAX_PAGES).then(|| Entry {
            task: self.guest_imports.task.clone(),
            pages: pages.into(),
            size,
            block,
            users: Weak::new(),
        });
        Ok((Rc::new(buffer), entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        abi::{Encoder, Op, Segment},
        gpu::TEST_DEVICE,
        memory,
    };
    use std::os::unix::fs::FileExt;

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn surface_mapping_shares_only_its_live_buffer() -> Result<()> {
        let _guard = TEST_DEVICE.lock().unwrap();
        let device = Gpu::new()?;
        let mut writer = device.task();
        let mut reader = device.task();
        let file = memory::ram(2 * PAGE)?;
        let size = PAGE as u64;
        let mapping = SurfaceBuffer::default();
        let fresh = SurfaceBuffer::default();
        let map = || View::map(&file, &[0]);
        let unexpected = || anyhow::bail!("imported live surface twice");
        writer.import_surface(&mapping, 1, &[0], size, map)?;
        reader.import_surface(&mapping, 4, &[0], size, unexpected)?;
        assert!(Rc::ptr_eq(
            writer.shared_buffer(1)?,
            reader.shared_buffer(4)?
        ));
        assert!(
            reader
                .import_surface(&mapping, 4, &[0], size, unexpected)
                .is_err()
        );
        assert!(
            reader
                .import_surface(&mapping, 5, &[0], 4, unexpected)
                .is_err()
        );

        writer.delete(1);
        let old = reader.buffer(4)?.block();
        // A different surface can use the same number while the previous
        // mapping is still bound in a different task.
        writer.import_surface(&fresh, 1, &[size], size, || View::map(&file, &[1]))?;
        assert_ne!(writer.buffer(1)?.block(), old);
        writer.import_pages(2, &[0], size, map)?;
        assert_ne!(writer.buffer(2)?.block(), old);
        drop(writer);
        reader.run(&[Segment {
            encoder: Encoder::Blit,
            ops: vec![Op::Fill {
                id: 4,
                start: 0,
                end: 4,
                value: 0x5a,
            }],
        }])?;
        let mut bytes = [0; 4];
        file.read_exact_at(&mut bytes, 0)?;
        assert_eq!(bytes, [0x5a; 4]);
        file.read_exact_at(&mut bytes, size)?;
        assert_eq!(bytes, [0; 4]);
        reader.delete(4);
        assert!(mapping.current.borrow().upgrade().is_none());
        reader.import_surface(&mapping, 6, &[0], size, map)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn repeated_surface_binding_survives_ids_but_not_unmapping() -> Result<()> {
        let _guard = TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let mut reader = gpu.task();
        let mapping = SurfaceBuffer::default();
        let count = *SURFACE_PAGES.start();
        let size = (count * PAGE) as u64;
        let file = memory::ram(2 * count * PAGE)?;
        let pages: Vec<_> = (0..count as u64).collect();
        let offsets: Vec<_> = (0..count).collect();
        let map = || View::map(&file, &offsets);
        gpu.import_surface(&mapping, 1, &pages, size, map)?;
        gpu.delete(1);
        assert!(mapping.current.borrow().upgrade().is_none());

        // A second binding can arrive after the first buffer has expired.
        gpu.import_surface(&mapping, 2, &pages, size, map)?;
        let saved = Rc::downgrade(gpu.shared_buffer(2)?);
        gpu.delete(2);
        if !gpu.is_gb10() {
            assert!(saved.upgrade().is_none());
            return Ok(());
        }
        assert!(!gpu.cached_import(&pages, size));
        drop(gpu);
        reader.import_surface(&mapping, 1, &pages, size, || {
            anyhow::bail!("remapped a retained surface")
        })?;
        assert!(saved.ptr_eq(&Rc::downgrade(reader.shared_buffer(1)?)));
        assert_eq!(reader.guest_imports.pool.borrow().surfaces.len(), 1);
        reader.delete(1);
        assert!(saved.upgrade().is_some());
        drop(mapping);
        assert!(saved.upgrade().is_none());

        // A new mapping can reuse the same ID with different guest pages.
        let other = SurfaceBuffer::default();
        let next = (count..2 * count).collect::<Vec<_>>();
        let other_pages = (count as u64..2 * count as u64).collect::<Vec<_>>();
        reader.import_surface(&other, 1, &other_pages, size, || View::map(&file, &next))?;
        reader.run(&[Segment {
            encoder: Encoder::Blit,
            ops: vec![Op::Fill {
                id: 1,
                start: 0,
                end: 4,
                value: 0x55,
            }],
        }])?;
        let mut bytes = [0; 4];
        file.read_exact_at(&mut bytes, 0)?;
        assert_eq!(bytes, [0; 4]);
        file.read_exact_at(&mut bytes, size)?;
        assert_eq!(bytes, [0x55; 4]);
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn surface_pins_are_bounded_and_refresh_in_access_order() -> Result<()> {
        let _guard = TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(PAGE)?;
        gpu.import_pages(1, &[0], PAGE as u64, || View::map(&file, &[0]))?;
        let buffer = gpu.shared_buffer(1)?;
        let pool = &mut *gpu.guest_imports.pool.borrow_mut();
        let pins: Vec<_> = (0..MAX_SURFACES)
            .map(|_| Rc::new(SurfacePin::default()))
            .collect();
        for pin in &pins {
            pool.retain_surface(pin, buffer);
        }
        pool.retain_surface(&pins[0], buffer);
        let extra = Rc::new(SurfacePin::default());
        pool.retain_surface(&extra, buffer);
        assert_eq!(pool.surfaces.len(), MAX_SURFACES);
        assert!(pins[1].0.take().is_none());
        drop(extra);
        let fresh = Rc::new(SurfacePin::default());
        pool.retain_surface(&fresh, buffer);
        assert_eq!(pool.surfaces.len(), MAX_SURFACES);
        assert!(pins[0].0.take().is_some());
        assert!(pins[2].0.take().is_some());
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn sampled_surface_reuse_requires_the_same_live_buffer_task_and_layout() -> Result<()> {
        use super::super::{AttachmentUse, Placement};
        let _guard = TEST_DEVICE.lock().unwrap();
        let mut owner = Gpu::new()?;
        let mut reader = owner.task();
        let file = memory::ram(2 * PAGE)?;
        let surface = SurfaceBuffer::default();
        let size = PAGE as u64;
        owner.import_surface(&surface, 1, &[0], size, || View::map(&file, &[0]))?;
        let bind = |gpu: &mut Gpu, id| {
            gpu.import_surface(&surface, id, &[0], size, || {
                anyhow::bail!("duplicate import")
            })
        };
        let rows = |buffer| ImageLayout {
            buffer,
            offset: 0,
            row_bytes: 256,
        };
        let spec = Texture2D {
            samples: 1,
            width: 64,
            height: 64,
            format: 80,
            usage: 1,
            storage: 1,
            swizzle: [2, 3, 4, 5],
        };
        let pool = reader.guest_imports.pool.clone();
        bind(&mut reader, 2)?;
        let policy = AttachmentUse::Adaptive;
        let placement = reader.texture(2, spec, Some(rows(2)), policy)?;
        reader.delete(2);
        if placement == Placement::Copied {
            assert!(pool.borrow().images.is_empty());
            assert!(!reader.is_gb10());
            return Ok(());
        }
        assert_eq!(pool.borrow().images.len(), 1);
        let original = owner.shared_buffer(1)?;
        let misses = |gpu: &Gpu, buffer: &Rc<rt::Buffer>, layout, desc| {
            assert!(gpu.guest_imports.take_image(buffer, layout, desc).is_none());
        };
        misses(&owner, original, rows(1), spec);
        misses(
            &reader,
            original,
            ImageLayout {
                offset: 64,
                ..rows(2)
            },
            spec,
        );
        misses(
            &reader,
            original,
            ImageLayout {
                row_bytes: 512,
                ..rows(2)
            },
            spec,
        );
        misses(&reader, original, rows(2), Texture2D { width: 32, ..spec });
        reader.import_pages(2, &[size], size, || View::map(&file, &[1]))?;
        misses(&reader, reader.shared_buffer(2)?, rows(2), spec);
        reader.delete(2);
        bind(&mut reader, 3)?;
        assert_eq!(
            reader.texture(3, spec, Some(rows(3)), policy)?,
            Placement::InPlace
        );
        assert!(pool.borrow().images.is_empty());
        assert_eq!(reader.texture_by_id(3)?.rows.as_ref().unwrap().0.buffer, 3);
        reader.texture_view(4, 3, spec.format, 2, (0..1, 0..1), None)?;
        reader.delete(3);
        assert!(pool.borrow().images.is_empty());
        reader.delete(4);
        bind(&mut reader, 5)?;
        reader.texture(5, spec, Some(rows(5)), policy)?;
        reader.delete(5);
        assert_eq!(pool.borrow().images.len(), 1);

        // Concurrent bindings cannot borrow each other's descriptor.
        // After retirement the limit applies across all the reader IDs.
        let ids = 6..=6 + MAX_IMAGES as u32;
        for id in ids.clone() {
            bind(&mut reader, id)?;
            reader.texture(id, spec, Some(rows(id)), policy)?;
        }
        assert!(pool.borrow().images.is_empty());
        for id in ids {
            reader.delete(id);
        }
        assert_eq!(pool.borrow().images.len(), MAX_IMAGES);
        owner.delete(1);
        assert!(pool.borrow().images.is_empty());
        assert!(surface.current.borrow().upgrade().is_none());
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn surviving_texture_prevents_reusing_the_parents_block() -> Result<()> {
        use crate::{abi::Texture2D, gpu::AttachmentUse, memory::ImageLayout};
        let _guard = TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(2 * PAGE)?;
        for alias in [false, true] {
            let page = usize::from(alias);
            let map = || View::map(&file, &[page]);
            let pages = [page as u64];
            gpu.import_pages(1, &pages, PAGE as u64, map)?;
            let original = gpu.buffer(1)?.block();
            let texture = if alias { 1 } else { 2 };
            gpu.texture(
                texture,
                Texture2D {
                    samples: 1,
                    width: 64,
                    height: 64,
                    format: 80,
                    usage: 1,
                    storage: 0,
                    swizzle: [2, 3, 4, 5],
                },
                Some(ImageLayout {
                    buffer: 1,
                    offset: 0,
                    row_bytes: 256,
                }),
                AttachmentUse::General,
            )?;
            if alias {
                gpu.texture_view(2, 1, 80, 2, (0..1, 0..1), None)?;
            }
            gpu.delete(1);
            gpu.import_pages(1, &pages, PAGE as u64, map)?;
            assert_ne!(gpu.buffer(1)?.block(), original);
            gpu.delete(2);
            gpu.import_pages(3, &pages, PAGE as u64, || panic!("texture already retired"))?;
            assert_eq!(gpu.buffer(3)?.block(), original);
            gpu.delete(3);
            gpu.delete(1);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn staged_levels_hold_an_import_until_the_last_view_drops() -> Result<()> {
        use crate::{abi::Texture2D, gpu::Shape, memory::ImageLayout};
        let _guard = TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(PAGE)?;
        let map = || View::map(&file, &[0]);
        let len = PAGE as u64;
        gpu.import_pages(1, &[0], len, map)?;
        let original = gpu.buffer(1)?.block();
        let spec = Texture2D {
            samples: 1,
            width: 32,
            height: 32,
            format: 80,
            usage: 1,
            storage: 2,
            swizzle: [2, 3, 4, 5],
        };
        let levels = [0, 8192].map(|offset| ImageLayout {
            buffer: 1,
            offset,
            row_bytes: 256,
        });
        gpu.upload_levels(2, spec, Shape::Flat, &levels)?;
        gpu.texture_view(3, 2, spec.format, 2, (0..1, 0..1), None)?;
        gpu.delete(1);
        gpu.delete(2);
        gpu.import_pages(1, &[0], len, map)?;
        assert_ne!(gpu.buffer(1)?.block(), original);
        gpu.delete(3);
        gpu.import_pages(4, &[0], len, || panic!("staged texture already retired"))?;
        assert_eq!(gpu.buffer(4)?.block(), original);
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn planar_images_bypass_retired_imports() -> Result<()> {
        use crate::abi::Texture2D;
        let _guard = TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(2 * PAGE)?;
        let map = || View::map(&file, &[0, 1]);
        let len = (2 * PAGE) as u64;
        let spec = Texture2D {
            samples: 1,
            width: 64,
            height: 64,
            format: rt::PixelFormat::YCBCR84202P as u32,
            usage: 1,
            storage: 0,
            swizzle: [2, 3, 4, 5],
        };
        gpu.import_pages(1, &[0, 1], len, map)?;
        let planes = [(0, 256), (PAGE as u64, 256)];
        assert!(gpu.planar(1, spec, &planes, u32::from_be_bytes(*b"420v"))?);
        gpu.delete(1);
        assert!(gpu.guest_imports.pool.borrow().retired.is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn delayed_transfer_shares_the_import_budget_and_waits_for_views() -> Result<()> {
        use std::sync::Arc;
        let _guard = TEST_DEVICE.lock().unwrap();
        let file = Arc::new(memory::ram(4 * PAGE)?);
        let mut gpu = Gpu::new()?;
        let pages = memory::Pages::new(file.clone(), vec![3, 1], vec![9, 7])?;
        let length = PAGE as u64 + 64;
        let first = gpu.staging_buffer(&pages, length)?;
        let block = first.block();
        let view = first.clone();
        drop(first);
        assert_eq!(gpu.guest_imports.pool.borrow().retired.len(), 1);
        // Both kinds of live user prevent rebinding, even across ID reuse.
        gpu.import_pages(1, pages.guest(), length, || pages.map())?;
        assert_ne!(gpu.buffer(1)?.block(), block);
        drop(view);
        let other = gpu.task();
        let foreign = other.staging_buffer(&pages, length)?;
        assert_ne!(foreign.block(), block);
        let reversed = memory::Pages::new(file, vec![1, 3], vec![7, 9])?;
        let changed = gpu.staging_buffer(&reversed, length)?;
        assert_ne!(changed.block(), block);
        let shortened = gpu.staging_buffer(&pages, length - 4)?;
        assert_ne!(shortened.block(), block);
        let again = gpu.staging_buffer(&pages, length)?;
        assert_eq!(again.block(), block);
        assert_eq!(again.length(), length);
        drop(again);
        gpu.import_pages(2, pages.guest(), length, || {
            panic!("remapped private backing")
        })?;
        assert_eq!(gpu.buffer(2)?.block(), block);
        gpu.delete(2);
        assert_eq!(gpu.staging_buffer(&pages, length)?.block(), block);
        assert!(gpu.staging_buffer(&pages, 2 * PAGE as u64 + 1).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn reuse_preserves_page_order_bounds_and_guest_writes() -> Result<()> {
        let _guard = TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(3 * PAGE)?;
        let length = PAGE as u64 + 256;
        let pages = [2, 0];
        let map = || View::map(&file, &[2, 0]);
        gpu.import_pages(1, &pages, length, map)?;
        let first = gpu.buffer(1)?.block();
        assert!(gpu.import_pages(1, &pages, length, map).is_err());
        gpu.import_pages(2, &pages, length, map)?;
        assert_ne!(gpu.buffer(2)?.block(), first);
        gpu.delete(1);
        gpu.import_pages(1, &[0, 2], length, || View::map(&file, &[0, 2]))?;
        assert_ne!(gpu.buffer(1)?.block(), first);
        gpu.import_pages(3, &pages, length - 4, map)?;
        assert_ne!(gpu.buffer(3)?.block(), first);
        assert_eq!(gpu.buffer_length(3)?, length - 4);
        let mut other = gpu.task();
        other.import_pages(1, &pages, length, map)?;
        assert_ne!(other.buffer(1)?.block(), first);
        assert!(
            gpu.import_pages(4, &[2, 2], length, || View::map(&file, &[2, 2]))
                .is_err()
        );
        assert!(
            gpu.import_pages(4, &pages, 2 * PAGE as u64 + 1, map)
                .is_err()
        );
        other.delete(1);
        assert_eq!(gpu.guest_imports.pool.borrow().retired.len(), 2);
        drop(other);
        assert_eq!(gpu.guest_imports.pool.borrow().retired.len(), 1);
        file.write_all_at(&[4, 5, 6, 7], 2 * PAGE as u64)?;
        gpu.import_pages(4, &pages, length, || panic!("remapped a retired import"))?;
        assert_eq!(gpu.buffer(4)?.block(), first);
        gpu.import_pages(5, &[1], 256, || View::map(&file, &[1]))?;
        gpu.run(&[Segment {
            encoder: Encoder::Blit,
            ops: vec![
                Op::Copy {
                    src: 4,
                    dst: 5,
                    from: 0,
                    to: 0,
                    size: 4,
                },
                Op::Fill {
                    id: 4,
                    start: PAGE as u64,
                    end: PAGE as u64 + 4,
                    value: 0x55,
                },
            ],
        }])?;
        let mut result = [0u8; 4];
        file.read_exact_at(&mut result, PAGE as u64)?;
        assert_eq!(result, [4, 5, 6, 7]);
        file.read_exact_at(&mut result, 0)?;
        assert_eq!(result, [0x55; 4]);
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn one_import_does_not_displace_multiple_retired_blocks() -> Result<()> {
        let _guard = TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(MAX_PAGES * PAGE)?;
        let pool = gpu.guest_imports.pool.clone();
        let mut retire = |count: usize| -> Result<()> {
            let pages = (0..count as u64).collect::<Vec<_>>();
            let offsets = (0..count).collect::<Vec<_>>();
            gpu.import_pages(1, &pages, (count * PAGE) as u64, || {
                View::map(&file, &offsets)
            })?;
            gpu.delete(1);
            Ok(())
        };
        let cached = || {
            pool.borrow()
                .retired
                .iter()
                .map(|e| e.pages.len())
                .collect::<Vec<_>>()
        };
        let quarter = MAX_PAGES / 4;
        retire(quarter)?;
        retire(3 * quarter)?;
        // Skip the oldest mapping when it cannot make enough room.
        retire(2 * quarter)?;
        assert_eq!(cached(), [quarter, 2 * quarter]);
        // Replacing either mapping alone would still exceed the budget.
        retire(MAX_PAGES)?;
        assert_eq!(cached(), [quarter, 2 * quarter]);
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn eviction_bounds_the_device_and_preserves_live_buffers() -> Result<()> {
        let _guard = TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let mut other = gpu.task();
        let file = memory::ram((MAX_PAGES + 1) * PAGE)?;
        let len = PAGE as u64;
        gpu.import_pages(1, &[0], len, || View::map(&file, &[0]))?;
        let first = gpu.buffer(1)?.block();
        for i in 1..=MAX_IMPORTS + 1 {
            other.import_pages(1, &[i as u64], len, || View::map(&file, &[i]))?;
            other.delete(1);
        }
        let pool = gpu.guest_imports.pool.clone();
        assert_eq!(pool.borrow().retired.len(), MAX_IMPORTS);
        assert_eq!(pool.borrow().retired[0].pages.as_ref(), &[2]);
        assert_eq!(pool.borrow().live[0].block.id, first);
        assert_eq!(gpu.buffer(1)?.block(), first);
        drop(other);
        assert!(pool.borrow().retired.is_empty());
        gpu.delete(1);
        // Two entries just over half the byte budget should evict the first
        // even though we are far below the entry limit.
        let count = MAX_PAGES / 2 + 1;
        let offsets: Vec<_> = (0..count).collect();
        let pages: Vec<_> = (0..count as u64).collect();
        let size = count as u64 * len;
        gpu.import_pages(2, &pages, size, || View::map(&file, &offsets))?;
        let mut other = gpu.task();
        other.import_pages(2, &pages, size, || View::map(&file, &offsets))?;
        assert_eq!(pool.borrow().live.len(), 1);
        assert_eq!(pool.borrow().live[0].block.id, other.buffer(2)?.block());
        assert_eq!(gpu.buffer_length(2)?, size);
        // Churn in live buffers did not displace the retired page.
        gpu.import_pages(1, &[0], len, || panic!("evicted by live buffers"))?;
        assert_eq!(gpu.buffer(1)?.block(), first);
        other.delete(2);
        gpu.import_pages(3, &pages, size, || View::map(&file, &offsets))?;
        gpu.delete(3);
        assert_eq!(pool.borrow().retired.len(), 1);
        assert!(Rc::ptr_eq(
            &pool.borrow().retired[0].task,
            &gpu.guest_imports.task
        ));
        Ok(())
    }
}
