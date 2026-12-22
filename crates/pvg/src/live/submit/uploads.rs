//! Validate paged image layouts once for individual and grouped imports.
//! The group only shares a mapping. Each object keeps its own buffer bounds,
//! physical page list, access checks and lifetime.
use super::{texture_record, texture_shape};
use crate::{
    abi::Texture2D,
    gpu::{Gpu, Shape},
    live::{
        ram::{PAGE, Ram, page, wide, word},
        task::Task,
    },
    memory::{BufferRange, ImageLayout},
};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;

pub(super) struct PagedLayout {
    pub(super) spec: Texture2D,
    pub(super) shape: Shape,
    pub(super) compressed: bool,
    pub(super) layouts: Vec<ImageLayout>,
}

pub(super) fn paged_layout(id: u32, kind: u8, d: &[u8], size: u64) -> Result<PagedLayout> {
    let dimensions = word(d, 12)?;
    let levels = dimensions & 0x3fff;
    ensure!(
        (1..=15).contains(&levels),
        "invalid plane or level count {dimensions:#x}"
    );
    let plane_len = 24 + 36 * levels as usize;
    let split = 12 + plane_len * if kind == 12 { 2 } else { 1 };
    let record = d.get(split..).context("short planes")?;
    let (spec, mut shape) = texture_shape(texture_record(id, record)?, levels)?;
    let compressed = dimensions & 0x8000 != 0;
    if compressed {
        let block = Gpu::block_size(spec.format)?.context("expected compressed texture")?;
        ensure!(
            kind != 12 && block == [d[32], d[33]].map(u32::from) && d[34] == 1,
            "bad compressed block"
        );
    }
    if kind == 12 {
        ensure!(
            matches!(spec.format, 255 | 260) && shape == Shape::Flat,
            "unsupported two-plane texture {}",
            spec.format
        );
        shape = Shape::DepthStencil;
    }
    let slices = (dimensions >> 16) * if dimensions & 0x4000 != 0 { 6 } else { 1 };
    ensure!(
        slices == shape.slices(),
        "unexpected slice count {slices} for {shape:?}"
    );
    if spec.samples > 1 {
        return Ok(PagedLayout {
            spec,
            shape,
            compressed,
            layouts: Vec::new(),
        });
    }
    let mut layouts = Vec::new();
    for plane in d[12..split].chunks_exact(plane_len) {
        ensure!(
            word(plane, 0)? == dimensions,
            "inconsistent plane dimensions"
        );
        let base = wide(plane, 4)?;
        let pitch = wide(plane, 12)?;
        ensure!(slices == 1 || pitch > 0, "empty slice");
        for slice in 0..slices {
            let start = pitch
                .checked_mul(slice.into())
                .and_then(|n| n.checked_add(base))
                .context("slice overflow")?;
            for mip in plane[24..].as_chunks::<36>().0 {
                let offset = start.checked_add(wide(mip, 0)?).context("mip overflow")?;
                ensure!(offset < size, "mip outside allocation");
                layouts.push(ImageLayout {
                    buffer: id,
                    offset,
                    row_bytes: wide(mip, 16)?,
                });
            }
        }
    }
    Ok(PagedLayout {
        spec,
        shape,
        compressed,
        layouts,
    })
}

#[derive(Default)]
struct Group {
    pages: Vec<u64>,
    ranges: Vec<BufferRange>,
}

impl Group {
    fn bytes(&self) -> u64 {
        self.pages.len() as u64 * PAGE
    }

    fn append(&mut self, id: u32, size: u64, pages: Vec<u64>) {
        self.ranges.push(BufferRange {
            id,
            offset: self.bytes(),
            size,
        });
        self.pages.extend(pages);
    }

    fn import(&self, task: &mut Task, ram: &Ram) -> Result<()> {
        task.gpu.import(ram.view(&self.pages)?, &self.ranges)?;
        for range in &self.ranges {
            let start = (range.offset / PAGE) as usize;
            let end = start + range.size.div_ceil(PAGE) as usize;
            task.imports.insert(range.id, &self.pages[start..end]);
        }
        Ok(())
    }
}

impl Task {
    /// A view can outlive the texture that created it. Keep the mip chains
    /// separate from shorter-lived argument buffers and bound each mapping.
    /// Return the images whose initial upload already includes CPU edits.
    pub(super) fn import_batch(
        &mut self,
        ram: &Ram,
        resources: &[[u8; 8]],
        minimum: usize,
    ) -> Result<BTreeSet<u32>> {
        let mut uploaded = BTreeSet::new();
        for batch in resources.chunks(256) {
            let mut buffers = Group::default();
            let mut textures = Group::default();
            let mut images = Vec::new();
            let mut seen = BTreeSet::new();
            let mut ids = BTreeSet::new();
            for entry in batch {
                let id = word(entry, 0)?;
                if id == 0
                    || self.gpu.contains(id)
                    || self.bundles.contains_key(&id)
                    || !ids.insert(id)
                {
                    continue;
                }
                let (kind, record) = self.object(ram, id)?;
                if !matches!(kind, 1 | 2 | 19) {
                    continue;
                }
                let size = wide(&record, 0)?;
                let (group, image) = if kind == 2 {
                    // Read-only, single-plane with more than one mip level.
                    if entry[4] & 2 != 0
                        || !(1..=1 << 20).contains(&size)
                        || textures.bytes() + size > 8 << 20
                        || !(0x10002..=0x1000f).contains(&word(&record, 12)?)
                    {
                        continue;
                    }
                    let layout = paged_layout(id, kind, &record, size)?;
                    let spec = layout.spec;
                    if layout.shape != Shape::Flat
                        || spec.samples != 1
                        || spec.format != 115
                        || spec.storage > 1
                        || spec.usage != 1
                    {
                        continue;
                    }
                    (&mut textures, Some(layout))
                } else {
                    if !(1..=512 << 10).contains(&size) || buffers.bytes() + size > 4 << 20 {
                        continue;
                    }
                    (&mut buffers, None)
                };
                let pages = self.pages(ram, page(word(&record, 8)?), size)?;
                // A cached mapping needs no driver allocation. Never put
                // two aliases of a physical page into the same import.
                if self.gpu.cached_import(&pages, size) || !pages.iter().all(|&pa| seen.insert(pa))
                {
                    continue;
                }
                group.append(id, size, pages);
                if let Some(image) = image {
                    images.push(image);
                }
            }
            if buffers.ranges.len() >= minimum {
                buffers.import(self, ram)?;
            }
            if images.len() >= 2 {
                textures.import(self, ram)?;
                let upload = textures.ranges.iter().zip(&images).map(|(range, layout)| {
                    (
                        range.id,
                        layout.spec,
                        layout.shape,
                        layout.layouts.as_slice(),
                    )
                });
                // The images are published together after completion. A
                // rejected upload must leave no buffer-only texture IDs.
                if let Err(error) = self.gpu.upload_batch(upload) {
                    for range in textures.ranges {
                        self.delete(range.id);
                    }
                    return Err(error);
                }
                uploaded.extend(textures.ranges.iter().map(|range| range.id));
            }
        }
        Ok(uploaded)
    }
}
