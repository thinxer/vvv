//! Retain the mapping of a retired guest allocation. A new Metal buffer
//! still gets its own bounds, and textures and their validity start fresh.
use super::{BufferRange, Gpu, View, rt};
use crate::memory::PAGE;
use anyhow::{Result, ensure};
use std::{
    cell::RefCell,
    collections::VecDeque,
    rc::{Rc, Weak},
};

const MAX_PAGES: usize = (64 << 20) / PAGE;
const MAX_IMPORTS: usize = 128;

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
}

fn insert(entries: &mut VecDeque<Entry>, entry: Entry) {
    let mut total = entry.pages.len() + entries.iter().map(|e| e.pages.len()).sum::<usize>();
    while total > MAX_PAGES || entries.len() >= MAX_IMPORTS {
        // An active buffer keeps its own reference to an evicted block.
        total -= entries.pop_front().unwrap().pages.len();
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
    }
}

impl GuestImports {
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
        if let Some(pos) = pool.live.iter().position(|e| e.block.id == id) {
            let mut entry = pool.live.remove(pos).unwrap();
            entry.users = Rc::downgrade(buffer);
            insert(&mut pool.retired, entry);
        }
    }

    fn take(&self, pages: &[u64], size: u64) -> Option<Entry> {
        let mut pool = self.pool.borrow_mut();
        let pos = pool.retired.iter().rposition(|e| {
            e.size == size
                && Rc::ptr_eq(&self.task, &e.task)
                && e.users.strong_count() == 0
                && &*e.pages == pages
        })?;
        pool.retired.remove(pos)
    }
}

impl Gpu {
    /// A live task always uses one RAM window. Compare the freshly translated
    /// physical pages in order, including the final partially used page.
    pub fn import_pages(
        &mut self,
        id: u32,
        pages: &[u64],
        size: u64,
        map: impl FnOnce() -> Result<View>,
    ) -> Result<()> {
        let range = BufferRange {
            id,
            offset: 0,
            size,
        };
        if pages.len() > MAX_PAGES {
            return self.import(map()?, &[range]);
        }
        ensure!(!self.buffers.contains_key(&id), "live buffer {id}");
        let entry = if let Some(mut entry) = self.guest_imports.take(pages, size) {
            // The identical range was checked by import_block on its first use.
            let buffer = self.device.new_buffer(entry.block.id, 0, size, None)?;
            self.buffers.insert(id, Rc::new(buffer));
            entry.users = Weak::new();
            entry
        } else {
            let view = map()?;
            ensure!(
                view.len() == pages.len() * PAGE,
                "guest page count mismatch"
            );
            Entry {
                task: self.guest_imports.task.clone(),
                pages: pages.into(),
                size,
                block: self.import_block(view, &[range])?,
                users: Weak::new(),
            }
        };
        insert(&mut self.guest_imports.pool.borrow_mut().live, entry);
        Ok(())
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
