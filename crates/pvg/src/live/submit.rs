//! Materialize referenced objects lazily in the submitting task's namespace.
//! The worker retires the FIFO stamp only after the final encoder completes.
use super::{
    imports::Accesses,
    ram::{Ram, page, wide, word},
    surface::Mapper,
    task::{EmptyObject, Task},
};
use crate::{
    abi::{self, Op, Side, Texture2D, render::Cmd, state},
    gpu::{AttachmentUse, Completion, Gpu, Shape},
    memory::ImageLayout,
};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeSet;

mod uploads;
use uploads::{PagedLayout, paged_layout};

pub(super) fn texture(id: u32, record: &[u8]) -> Result<Texture2D> {
    texture_levels(id, record, 1)
}
fn texture_levels(id: u32, record: &[u8], levels: u32) -> Result<Texture2D> {
    texture_descriptor(texture_record(id, record)?, levels)
}
fn texture_record(id: u32, record: &[u8]) -> Result<&[u8]> {
    let code = word(record, 0)?;
    ensure!(
        word(record, 4)? as usize == record.len() && word(record, 8)? == id,
        "bad texture record"
    );
    let offset = match code {
        52 | 57 => 12,
        55 => 32,
        56 => 16,
        _ => bail!("unknown texture command {code}"),
    };
    let d = record
        .get(offset..offset + 39)
        .context("short texture descriptor")?;
    Ok(d)
}

fn texture_descriptor(d: &[u8], levels: u32) -> Result<Texture2D> {
    let (spec, shape) = texture_shape(d, levels)?;
    ensure!(shape == Shape::Flat, "expected 2D texture");
    Ok(spec)
}

fn texture_shape(d: &[u8], levels: u32) -> Result<(Texture2D, Shape)> {
    ensure!(d.len() >= 39, "short descriptor");
    let kind = d[0] & 15;
    let samples = word(d, 21)? & 0xffff;
    let depth = word(d, 15)?;
    let layers = word(d, 23)? & 65535;
    let shape = match (kind, layers, depth, samples) {
        (2, 1, 1, 1) | (4, 1, 1, 2 | 4) => Shape::Flat,
        (3, 1..=2048, 1, 1) => Shape::Array(layers),
        (5, 1, 1, 1) | (6, 1..=341, 1, 1) => Shape::Cube(layers),
        (7, 1, 1..=2048, 1) => Shape::Volume(depth),
        _ => {
            bail!("invalid texture type {kind}, layers {layers}, depth {depth}, samples {samples}")
        }
    };
    let storage = u32::from(d[25] >> 4) & 15;
    ensure!(
        (samples == 1 || levels == 1 && matches!(storage, 0 | 2 | 3))
            && (1..=15).contains(&levels)
            && word(d, 19)? & 0xffff == levels,
        "unsupported texture type, layers, mips or samples"
    );
    let spec = Texture2D {
        width: word(d, 7)?,
        height: word(d, 11)?,
        format: word(d, 1)? & 0xffff,
        usage: word(d, 3)?,
        storage,
        samples,
        swizzle: d[35..39].try_into()?,
    };
    ensure!(
        spec.width > 0 && spec.height > 0 && spec.width <= 16384 && spec.height <= 16384,
        "bad texture size"
    );
    Ok((spec, shape))
}

fn indirect_parts(p: &[u8]) -> Result<(&[[u8; 8]], &[u8])> {
    let refs = word(p, 4)? as usize;
    let count = word(p, 8)? as usize;
    ensure!(
        p.len() == 12 + 8 * refs + 16 * count,
        "bad indirect lengths"
    );
    let (resources, commands) = p[12..].split_at(refs * 8);
    Ok((resources.as_chunks::<8>().0, commands))
}

/// Look ahead without consuming any deletes or releasing resources.
/// One resource FIFO must account for all revoked IDs in the same task.
pub(super) fn cancelled(
    ram: &Ram,
    task: &Task,
    fifos: &std::collections::BTreeMap<u32, super::Fifo>,
    slot: u32,
    cmd: &super::Command,
    missing: &EmptyObject,
) -> Result<bool> {
    let (refs, _) = indirect_parts(&cmd.payload)?;
    if refs.is_empty() || refs.len() > 256 {
        return Ok(false);
    }
    let Some(needed) = task.revoked_objects(ram, missing, refs) else {
        return Ok(false);
    };
    Ok(fifos.values().any(|fifo| {
        fifo.stamp != slot && pending_deletes(ram, fifo, slot, cmd, &needed).unwrap_or(false)
    }))
}

fn pending_deletes(
    ram: &Ram,
    fifo: &super::Fifo,
    slot: u32,
    cmd: &super::Command,
    required: &BTreeSet<u32>,
) -> Result<bool> {
    let Some(node) = fifo.node else {
        return Ok(false);
    };
    let task = word(&cmd.payload, 0)?;
    let mut needed = required.clone();
    let written = ram.word(node)?;
    let mut skip = 0;
    for _ in 0..256 {
        let Some(delete) = fifo.peek_at(ram, written, skip)? else {
            break;
        };
        skip += delete.len;
        // Concurrent WebKit clients share this FIFO. Setting another
        // task's object lists cannot change the generation of our IDs.
        if matches!((delete.opcode, delete.payload.len()), (51, 12) | (68, 28))
            && word(&delete.payload, 0)? != task
        {
            continue;
        }
        if delete.opcode != 37 || delete.payload.len() != 8 {
            break;
        }
        if word(&delete.payload, 0)? == task
            && delete
                .waits
                .iter()
                .any(|&(s, target)| s == slot && (target.wrapping_sub(cmd.stamp) as i32) >= 0)
        {
            needed.remove(&word(&delete.payload, 4)?);
            if needed.is_empty() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn bindings<E>(
    segment: &abi::Segment,
    mut prepare: impl FnMut(u32) -> Result<(), E>,
) -> Result<(), E> {
    visit_bindings(segment, |id, _| prepare(id))
}

fn visit_bindings<E>(
    segment: &abi::Segment,
    mut visit: impl FnMut(u32, &Op) -> Result<(), E>,
) -> Result<(), E> {
    for op in &segment.ops {
        let mut prepare = |id| visit(id, op);
        match *op {
            Op::UseResources { ref ids, .. } => {
                for &id in ids {
                    prepare(id)?;
                }
            }
            Op::Render(Cmd::Tests(id)) if id != 0 => prepare(id)?,
            Op::Render(Cmd::VisibilityBuffer(id)) => prepare(id)?,
            Op::Render(Cmd::IndirectDraw { id, index, .. }) => {
                prepare(id)?;
                if let Some((id, ..)) = index {
                    prepare(id)?;
                }
            }
            Op::Render(Cmd::Depth { id, .. } | Cmd::Stencil { id, .. }) => prepare(id)?,
            Op::Render(Cmd::Color { id, resolve, .. }) => {
                prepare(id)?;
                if let Some(target) = resolve {
                    prepare(target)?;
                }
            }
            Op::Mipmaps(id)
            | Op::UpdateFence(id)
            | Op::WaitForFence(id)
            | Op::DispatchIndirect { id, .. }
            | Op::Fill { id, .. }
            | Op::Pipeline(id)
            | Op::Render(Cmd::Indexed { id, .. }) => prepare(id)?,
            // Only setter commands accept nil to clear an existing slot.
            Op::Sampler { id, .. }
            | Op::Buffer { id, .. }
            | Op::Texture { id, .. }
            | Op::Render(
                Cmd::Buffer { id, .. } | Cmd::Texture { id, .. } | Cmd::Sampler { id, .. },
            ) if id != 0 => prepare(id)?,
            Op::CopyCommands { src, dst, .. }
            | Op::Copy { src, dst, .. }
            | Op::CopyLevels { src, dst, .. } => {
                prepare(src)?;
                prepare(dst)?;
            }
            Op::Transfer { from, to, .. } => {
                for side in [from, to] {
                    let (Side::Texture { id, .. } | Side::Buffer { id, .. }) = side;
                    prepare(id)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

enum FirstUse<'a> {
    Unknown,
    Binding(&'a Op),
    DeclaredWrite(&'a mut bool),
}

fn paged_color_layout(spec: Texture2D, layout: ImageLayout, size: u64) -> bool {
    // Validate even if the initial clear makes a buffer blit unnecessary.
    let texel = match spec.format {
        80 => 4,  // BGRA8Unorm
        115 => 8, // RGBA16Float
        _ => return false,
    };
    spec.storage == 2
        && spec.samples == 1
        && matches!(spec.usage, 5 | 0x10005)
        && layout.offset == 0
        && layout.row_bytes >= u64::from(spec.width) * texel
        && layout.row_bytes.is_multiple_of(texel)
        && layout.row_bytes <= u64::from(u32::MAX)
        && layout.row_bytes * u64::from(spec.height) <= size
}

// The runtime intersects the requested area with every attachment. An
// explicit size alone cannot prove that the clear reaches the last texel.
fn clear_area(gpu: &Gpu, segment: &abi::Segment, id: u32) -> Option<[u32; 2]> {
    let abi::Encoder::Render { width, height } = segment.encoder else {
        return None;
    };
    let Some(Op::Render(Cmd::Color {
        slot: 0,
        id: target,
        load: abi::render::Load::Clear(_),
        store: true,
        location: [0, 0, 0],
        resolve: None,
    })) = segment.ops.first()
    else {
        return None;
    };
    if *target != id || width == 0 || height == 0 {
        return None;
    }
    let target = gpu.texture_info(id).ok()?;
    let mut extent = [target.width, target.height];
    for op in &segment.ops[1..] {
        let Op::Render(Cmd::Color {
            id: other,
            slot,
            location,
            resolve,
            ..
        }) = *op
        else {
            break;
        };
        if slot == 0 || location != [0, 0, 0] || resolve.is_some() || other == id {
            return None;
        }
        let t = gpu.texture_info(other).ok()?;
        extent = [extent[0].min(t.width), extent[1].min(t.height)];
    }
    // RenderPassDescriptor rounds load and store operations to 32 pixels
    // on both axes. Only draws stop at the unrounded size.
    if width > extent[0] || height > extent[1] {
        return None;
    }
    Some([
        width.checked_next_multiple_of(32)?.min(extent[0]),
        height.checked_next_multiple_of(32)?.min(extent[1]),
    ])
}

fn discarded_color(op: &Op) -> bool {
    matches!(
        op,
        Op::Render(Cmd::Color {
            location: [0, 0, 0],
            load: abi::render::Load::Discard,
            store: false,
            resolve: None,
            ..
        })
    )
}

/// Valid only while collecting one same-task group. Its followers can
/// add private textures, but cannot replace a binding, change staged
/// validity or remove a mapping. Rejection ends the group before rollback
/// can make a successful check stale.
pub(super) struct GroupResources {
    pub created: Vec<u32>,
    // Store the full ID so a collision only costs another lookup. A write
    // also proves read residency, but a shared staged read cannot prove a
    // write. Refresh and sync always need the original checks.
    checked: [(u32, u8); 128],
}

impl GroupResources {
    pub fn new() -> Self {
        Self {
            created: Vec::new(),
            checked: [(0, 0); 128],
        }
    }

    fn covers(&self, id: u32, flags: u8) -> bool {
        let (known, access) = self.checked[id as usize % self.checked.len()];
        id != 0 && id == known && flags & !access == 0
    }

    fn remember(&mut self, id: u32, flags: u8) {
        self.checked[id as usize % self.checked.len()] = (id, flags & 2);
    }
}

impl Task {
    /// Only resident resources, private placements and standalone discarded
    /// colors. No new imports, staging transfers or explicit synchronization.
    pub(super) fn resident_segment(
        &mut self,
        ram: &Ram,
        p: &[u8],
        group: &mut GroupResources,
        used: &mut Accesses,
        writes: &mut Vec<u32>,
    ) -> Option<abi::Segment> {
        let (resources, commands) = indirect_parts(p).ok()?;
        if commands.len() != 16 || resources.len() > 1024 {
            return None;
        }
        for record in resources {
            let id = word(record, 0).ok()?;
            if id == 0 {
                continue;
            }
            let flags = record[4];
            if group.covers(id, flags) {
                continue;
            }
            let first = used.track(&self.imports, id)?;
            // The guest can mark freshly filled buffer bytes valid. The
            // ordinary path's validity() is a no-op on a plain import.
            // Never let this cross an earlier use or a physical alias.
            if flags & 4 != 0
                || flags & 1 != 0 && !(first && self.gpu.plain_buffer(id))
                || !self.gpu.resident(id, flags)
            {
                return None;
            }
            group.remember(id, flags);
        }
        let len = wide(commands, 8).ok()?;
        if len > 128 << 10 {
            return None;
        }
        let bytes = self.read(ram, wide(commands, 0).ok()?, len).ok()?;
        let segment = abi::decode(&bytes).ok()?;
        // Never snapshot an argument buffer speculatively. An earlier
        // packet may still be populating it.
        if self.needs_resolution(&segment) {
            return None;
        }
        bindings(&segment, |id| {
            if group.covers(id, 0) {
                return Ok(());
            }
            used.add(&self.imports, id).ok_or(())
        })
        .ok()?;
        let before = group.created.len();
        if visit_bindings(&segment, |id, op| -> Result<()> {
            if !group.covers(id, 0) {
                self.prepare_binding(ram, id, op, &mut group.created)?;
                group.remember(id, 0);
            }
            Ok(())
        })
        .is_err()
        {
            for id in group.created.drain(before..) {
                self.delete(id);
            }
            return None;
        }
        for r in resources {
            if r[4] & 2 != 0 {
                let id = word(r, 0).ok()?;
                if id != 0 {
                    writes.push(id);
                }
            }
        }
        Some(segment)
    }

    fn prepare_binding(
        &mut self,
        ram: &Ram,
        id: u32,
        op: &Op,
        created: &mut Vec<u32>,
    ) -> Result<()> {
        if self.gpu.resident(id, 0) {
            return Ok(());
        }
        ensure!(
            !self.gpu.contains(id) && !self.bundles.contains_key(&id),
            "needs upload"
        );
        let (kind, d) = self.object(ram, id)?;
        match (kind, word(&d, 0)?) {
            (8, 56) => {
                let levels = word(&d, 16 + 19)? & 65535;
                let spec = texture_levels(id, &d, levels)?;
                ensure!(spec.storage == 2, "not a private texture");
                self.gpu
                    .heap_texture(id, spec, levels, word(&d, 12)?, wide(&d, 60)?)?;
            }
            (9, 52) if discarded_color(op) => {
                let spec = texture(id, &d)?;
                ensure!(spec.storage == 3, "not memoryless");
                self.gpu
                    .texture(id, spec, None, AttachmentUse::DiscardedColor)?;
            }
            _ => bail!("not a private placement or a discarded color"),
        }
        created.push(id);
        Ok(())
    }

    fn import(&mut self, ram: &Ram, id: u32, pages: &[u64], size: u64) -> Result<()> {
        self.gpu.import_pages(id, pages, size, || ram.view(pages))?;
        self.imports.insert(id, pages);
        Ok(())
    }
    fn function(&self, ram: &Ram, id: u32) -> Result<Vec<u8>> {
        let (kind, d) = self.object(ram, id)?;
        ensure!(
            kind == 6 && word(&d, 12)? == 15 && word(&d, 20)? == id,
            "invalid shader function {id}"
        );
        self.read(ram, wide(&d, 0)?, word(&d, 8)?.into())
    }
    fn ensure_object(&mut self, ram: &Ram, surfaces: &Mapper, id: u32, depth: u32) -> Result<()> {
        self.materialize(ram, surfaces, id, depth, FirstUse::Unknown)
    }

    fn materialize(
        &mut self,
        ram: &Ram,
        surfaces: &Mapper,
        id: u32,
        depth: u32,
        first_use: FirstUse<'_>,
    ) -> Result<()> {
        if self.gpu.contains(id) || self.bundles.contains_key(&id) {
            return Ok(());
        }
        ensure!(depth < 8, "recursive resource {id}");
        let (kind, data) = self
            .object(ram, id)
            .with_context(|| format!("read object {id}"))?;
        let d = &data[..];
        let make = || -> Result<()> {
            match kind {
                20 => {
                    self.bundles.insert(id, super::bundles::Bundle::parse(d)?);
                }
                1 | 19 => {
                    let size = wide(d, 0)?;
                    let pages = self.pages(ram, page(word(d, 8)?), size)?;
                    self.import(ram, id, &pages, size)?;
                }
                13 => {
                    ensure!(d.get(12).context("short heap")? & 1 != 0, "shared heap");
                    self.gpu.private_heap(id, wide(d, 4)?)?;
                }
                14 => {
                    let heap = word(d, 0)?;
                    self.ensure_object(ram, surfaces, heap, depth + 1)?;
                    self.gpu.heap_buffer(id, heap, wide(d, 4)?, wide(d, 12)?)?;
                }
                7 => match word(d, 0)? {
                    3 => self.gpu.sampler(id, state::sampler(id, d)?)?,
                    4 => self.gpu.tests(id, state::tests(id, d)?)?,
                    11 => {
                        let spec = state::compute_descriptor(id, d)?;
                        let f = self.function(ram, spec.function)?;
                        self.gpu.compute_pipeline(id, &f, &spec)?;
                    }
                    13 => {
                        ensure!(
                            d.len() == 12 && word(d, 4)? == 12 && word(d, 8)? == id,
                            "invalid fence record"
                        );
                        self.gpu.new_fence(id);
                    }
                    14 => {
                        let p = state::pipeline(id, d)?;
                        let vs = self.function(ram, p.vertex)?;
                        let fs = p.fragment.map(|f| self.function(ram, f)).transpose()?;
                        self.gpu.render_pipeline(id, &p, &vs, fs.as_deref())?;
                    }
                    code => bail!("state command {code}"),
                },
                11 | 15 => {
                    let mapping = u32::try_from(wide(d, 0)?)?;
                    let s = surfaces
                        .surfaces
                        .get(&mapping)
                        .with_context(|| format!("missing surface {mapping}"))?;
                    if kind == 11 {
                        let spec = texture(id, &d[8..])?;
                        let plane = word(d, 60)? as usize;
                        if plane == 0 && spec.format == 543 && spec.usage == 1 {
                            let pixels = s.codes(ram, spec.width, spec.height)?;
                            return self.gpu.rgb_codes(id, spec, mapping, &pixels);
                        }
                        if plane == 0 && s.planes.is_empty() {
                            // Key the shared buffer by this mapping, never by the
                            // reusable guest surface number or a page fingerprint.
                            self.gpu.import_surface(
                                &s.texture_buffer,
                                id,
                                &s.pages,
                                s.size,
                                || ram.view(&s.pages),
                            )?;
                            self.imports.insert(id, &s.pages);
                        } else {
                            self.import(ram, id, &s.pages, s.size)?;
                        }
                        if plane == 0 && self.gpu.planar(id, spec, &s.planes, s.format)? {
                            return Ok(());
                        }
                        let (offset, row_bytes) = if plane == 0 && s.planes.is_empty() {
                            (s.offset, s.stride)
                        } else {
                            *s.planes.get(plane).context("invalid plane or rotation")?
                        };
                        let layout = ImageLayout {
                            buffer: id,
                            offset,
                            row_bytes,
                        };
                        let policy = if s.planes.is_empty() {
                            AttachmentUse::surface()
                        } else {
                            AttachmentUse::General
                        };
                        self.gpu.texture(id, spec, Some(layout), policy)?;
                    } else {
                        self.import(ram, id, &s.pages, s.size)?;
                    }
                }
                8 | 9 if matches!(word(d, 0)?, 8 | 27) => {
                    let swizzled = word(d, 0)? == 27;
                    let len = if swizzled { 56 } else { 52 };
                    ensure!(
                        d.len() == len && word(d, 4)? as usize == len && word(d, 8)? == id,
                        "invalid texture view"
                    );
                    let base = word(d, 12)?;
                    let format = word(d, 16)?;
                    let slice = u32::try_from(wide(d, 36)?)?;
                    let slices = u32::try_from(wide(d, 44)?)?;
                    ensure!(
                        slices > 0 && slice.checked_add(slices).is_some(),
                        "bad slice range"
                    );
                    let level = u32::try_from(wide(d, 20)?)?;
                    let count = u32::try_from(wide(d, 28)?)?;
                    ensure!(
                        level < 15 && count > 0 && count <= 15 - level,
                        "bad mip range"
                    );
                    self.ensure_object(ram, surfaces, base, depth + 1)?;
                    let channels = if swizzled {
                        Some(d[52..].try_into()?)
                    } else {
                        None
                    };
                    self.gpu.texture_view(
                        id,
                        base,
                        format & 65535,
                        format >> 16,
                        (level..level + count, slice..slice + slices),
                        channels,
                    )?;
                    self.imports.inherit(id, base);
                }
                8 | 9 => {
                    if word(d, 0)? == 56 {
                        let levels = word(d, 16 + 19)? & 65535;
                        let spec = texture_levels(id, d, levels)?;
                        let heap = word(d, 12)?;
                        self.ensure_object(ram, surfaces, heap, depth + 1)?;
                        return self.gpu.heap_texture(id, spec, levels, heap, wide(d, 60)?);
                    }
                    let spec = texture(id, d)?;
                    let layout = if word(d, 0)? == 55 {
                        let buffer = word(d, 12)?;
                        self.ensure_object(ram, surfaces, buffer, depth + 1)?;
                        Some(ImageLayout {
                            buffer,
                            offset: wide(d, 16)?,
                            row_bytes: wide(d, 24)?,
                        })
                    } else {
                        None
                    };
                    let policy = if layout.is_some() {
                        AttachmentUse::BufferTexture
                    } else if kind == 9
                        && word(d, 0)? == 52
                        && matches!(first_use, FirstUse::Binding(op) if discarded_color(op))
                    {
                        AttachmentUse::DiscardedColor
                    } else {
                        AttachmentUse::General
                    };
                    self.gpu.texture(id, spec, layout, policy)?;
                    if let Some(layout) = layout {
                        self.imports.inherit(id, layout.buffer);
                    }
                }
                2 | 3 | 12 => {
                    let size = wide(d, 0)?;
                    let pages = self.pages(ram, page(word(d, 8)?), size)?;
                    let PagedLayout {
                        spec,
                        shape,
                        compressed,
                        layouts,
                    } = paged_layout(id, kind, d, size)?;
                    if spec.samples > 1 {
                        // A multisample attachment has no linear buffer view.
                        // Its samples stay on the GPU, and resolve writes the
                        // separate single-sample target, which may be shared.
                        ensure!(spec.usage & 4 != 0, "unsupported multisample usage");
                        self.gpu.texture(id, spec, None, AttachmentUse::General)?;
                        return Ok(());
                    }
                    if let FirstUse::DeclaredWrite(deferred) = first_use
                        && kind == 2
                        && !compressed
                        && shape == Shape::Flat
                        && let [layout] = layouts.as_slice()
                        && paged_color_layout(spec, *layout, size)
                    {
                        let backing = ram.backing(pages)?;
                        self.imports.insert(id, backing.guest());
                        self.gpu.paged_color(id, spec, backing, size, *layout)?;
                        *deferred = true;
                        return Ok(());
                    }
                    self.import(ram, id, &pages, size)?;
                    // A paged private texture has a GPU owner between explicit
                    // PVG paging operations. Wrapping its bytes as a shared
                    // image forces a full restore on every submission.
                    // Depth and stencil formats also require their own image,
                    // even when WebGPU asks Metal for shared storage.
                    if compressed
                        || shape != Shape::Flat
                        || layouts.len() > 1
                        || spec.needs_staging()?
                    {
                        self.gpu.upload_levels(id, spec, shape, &layouts)?;
                    } else {
                        self.gpu
                            .texture(id, spec, Some(layouts[0]), AttachmentUse::General)?;
                    }
                }
                _ => bail!("unsupported object kind"),
            }
            Ok(())
        };
        make()
            .inspect_err(|_| self.delete(id))
            .with_context(|| format!("object {id} type {kind} length {}", d.len()))
    }

    // Metal can initialize every color sample with a buffer upload. The
    // runtime accepts a render clear for this case. Inspect CPU-backed RAM
    // only at the beginning of the submission, before any GPU writes.
    fn multisample_init(&self, ram: &Ram, segment: &mut abi::Segment) -> Result<()> {
        let [
            Op::Transfer {
                from:
                    Side::Buffer {
                        id: src,
                        offset,
                        row_bytes,
                        ..
                    },
                to:
                    Side::Texture {
                        id,
                        slice: 0,
                        level: 0,
                        origin: [0, 0, 0],
                    },
                size: [width, height, 1],
            },
        ] = segment.ops[..]
        else {
            return Ok(());
        };
        let spec = self.gpu.texture_info(id)?;
        if spec.samples == 1 {
            return Ok(());
        }
        ensure!(
            matches!(spec.format, 70 | 71 | 80 | 81)
                && spec.usage & 4 != 0
                && width > 0
                && height > 0
                && width == spec.width
                && height == spec.height,
            "partial or unsupported MSAA upload"
        );
        let bytes = u64::from(width) * u64::from(spec.samples) * 4;
        let span = row_bytes
            .checked_mul(u64::from(height - 1))
            .and_then(|n| n.checked_add(bytes))
            .context("MSAA upload overflow")?;
        let (kind, d) = self.object(ram, src)?;
        let length = wide(&d, 0)?;
        ensure!(
            matches!(kind, 1 | 19)
                && row_bytes >= bytes
                && offset.checked_add(span).is_some_and(|n| n <= length),
            "invalid MSAA source {src} type {kind}"
        );
        let start = page(word(&d, 8)?)
            .checked_add(offset)
            .context("MSAA offset overflow")?;
        let data = self.read(ram, start, span)?;
        ensure!(
            data.chunks(row_bytes as usize)
                .all(|row| row[..bytes as usize].iter().all(|&v| v == 0)),
            "nonzero MSAA upload"
        );
        segment.encoder = abi::Encoder::Render { width, height };
        segment.ops[0] = Op::Render(Cmd::Color {
            slot: 0,
            location: [0; 3],
            id,
            load: abi::render::Load::Clear([0.; 4]),
            store: true,
            resolve: None,
        });
        Ok(())
    }

    pub fn indirect(
        &mut self,
        ram: &Ram,
        surfaces: &Mapper,
        cmd: &super::Command,
        more: Option<super::batch::Lookahead<'_>>,
        wake: impl FnOnce() + Send + 'static,
    ) -> Result<Option<Completion>> {
        let id = word(&cmd.payload, 0)?;
        // Grouped packets share their first stamp. Tags are diagnostic only.
        let tag = (u64::from(id) << 32) | u64::from(cmd.stamp);
        self.submit(ram, surfaces, cmd, tag, more, wake)
            .with_context(|| format!("task {id}"))
    }
    // One compute segment and its shared texture copies have a single
    // guest completion boundary. Keep separate waits for explicit syncs
    // and distinct host mappings which may alias in physical memory.
    fn compute_outputs(&self, resources: &[[u8; 8]], segment: &abi::Segment) -> Option<Vec<u32>> {
        if segment.encoder != abi::Encoder::Compute || resources.len() > 256 {
            return None;
        }
        let mut used = Accesses::default();
        let mut outputs = Vec::new();
        for record in resources {
            let id = word(record, 0).ok()?;
            let flags = record[4];
            if flags & 4 != 0 {
                return None;
            }
            used.add(&self.imports, id)?;
            if self.gpu.needs_writeback(id, flags) {
                if outputs.len() == 16 {
                    return None;
                }
                outputs.push(id);
            }
        }
        let mut remaining = 1024usize;
        bindings(segment, |id| {
            remaining = remaining.checked_sub(1).ok_or(())?;
            used.add(&self.imports, id).ok_or(())
        })
        .ok()?;
        (!outputs.is_empty()).then_some(outputs)
    }

    fn submit(
        &mut self,
        ram: &Ram,
        surfaces: &Mapper,
        cmd: &super::Command,
        tag: u64,
        more: Option<super::batch::Lookahead<'_>>,
        wake: impl FnOnce() + Send + 'static,
    ) -> Result<Option<Completion>> {
        let (resources, commands) = indirect_parts(&cmd.payload)?;
        // A first redraw can issue dozens of small allocations in
        // medium-sized packets. Leave small sets eligible for later reuse.
        let mut uploaded = if resources.len() >= 8 {
            let minimum = if resources.len() >= 128 { 2 } else { 4 };
            self.import_batch(ram, resources, minimum)?
        } else {
            BTreeSet::new()
        };
        // The guest may retire the object descriptor after declaring a
        // resource, even if this segment never binds it directly.
        let codes = |mapping, w, h| {
            surfaces
                .surfaces
                .get(&mapping)
                .context("missing code surface")?
                .codes(ram, w, h)
        };
        let mut writeback = false;
        let mut pending = BTreeSet::new();
        for record in resources {
            let id = word(record, 0)?;
            if id != 0 {
                if !uploaded.remove(&id) && record[4] & 1 != 0 {
                    self.gpu.validity(id, [1, 0, 0, 1]);
                }
                let mut deferred = false;
                let usage = if cmd.opcode == 67 && commands.len() == 16 && record[4] & 6 == 2 {
                    FirstUse::DeclaredWrite(&mut deferred)
                } else {
                    FirstUse::Unknown
                };
                self.materialize(ram, surfaces, id, 0, usage)
                    .with_context(|| format!("declared resource {id} flags {}", record[4]))?;
                writeback |= self.gpu.needs_writeback(id, record[4]);
                if deferred {
                    pending.insert(id);
                } else {
                    self.gpu.prepare(id, codes)?;
                }
            }
        }
        let mut segments = Vec::new();
        let mut written = std::collections::BTreeSet::new();
        let mut decoder = abi::Decoder::default();
        let mut total = 0;
        for (index, cb) in commands.as_chunks::<16>().0.iter().enumerate() {
            let len = wide(cb, 8)?;
            total += usize::try_from(len)?.min(64 << 20);
            ensure!(total <= 32 << 20, "large submission");
            let bytes = self.read(ram, wide(cb, 0)?, len)?;
            if cmd.opcode == 69 {
                self.query(ram, surfaces, &bytes)?;
                continue;
            }
            let Some(mut segment) = decoder
                .push(&bytes)
                .with_context(|| format!("segment {index} ({} bytes)", bytes.len()))?
            else {
                continue;
            };
            if segment
                .ops
                .iter()
                .any(|op| matches!(op, Op::Render(Cmd::Execute { .. })))
            {
                for op in &segment.ops {
                    if let Op::Render(Cmd::Execute { id, .. }) = *op {
                        self.ensure_object(ram, surfaces, id, 0)?;
                    }
                }
                self.expand_bundles(ram, &mut segment, &written)?;
            }
            visit_bindings(&segment, |id, op| -> Result<()> {
                self.materialize(ram, surfaces, id, 0, FirstUse::Binding(op))
                    .with_context(|| format!("binding {id} in {:?} encoder", segment.encoder))?;
                // A previously rejected command may have left a private
                // texture with only its guest backing valid. A binding can
                // name it (or a view) without declaring it again.
                if !pending.contains(&id) {
                    self.gpu.prepare(id, codes)?;
                }
                Ok(())
            })?;
            if segment.encoder == abi::Encoder::Blit
                && segment
                    .ops
                    .iter()
                    .any(|op| matches!(op, Op::CopyCommands { .. }))
            {
                self.copy_bundles(ram, &mut segment, &written)?;
            }
            if segments.is_empty() && segment.encoder == abi::Encoder::Blit {
                self.multisample_init(ram, &mut segment)?;
            }
            if self.needs_resolution(&segment) {
                self.resolve_arguments(ram, &mut segment, &written)
                    .with_context(|| format!("encoder {index}, {} refs", resources.len()))?;
            }
            // Only CPU-authored argument tables may be snapshotted before
            // encoding. Carry possible buffer writes across encoder breaks.
            for op in &segment.ops {
                match *op {
                    Op::Fill { id, .. }
                    | Op::Copy { dst: id, .. }
                    | Op::Transfer {
                        to: Side::Buffer { id, .. },
                        ..
                    }
                    | Op::Render(Cmd::VisibilityBuffer(id))
                    | Op::Buffer { id, .. } => {
                        written.insert(id);
                    }
                    Op::UseResources { ref ids, usage, .. } if usage & 2 != 0 => {
                        written.extend(ids.iter().copied())
                    }
                    _ => {}
                }
            }
            segments.push(segment);
        }
        decoder.finish()?;
        // A pending GPU job could still write these pages through an alias.
        // Only snapshot them on the CPU when the entire device is idle.
        let read = more
            .as_ref()
            .filter(|ahead| ahead.capacity == super::MAX_PENDING)
            .map(|_| |addr, dst: &mut [u8]| ram.read(addr, dst));
        for id in pending {
            if let [one] = &segments[..]
                && let Some(area) = clear_area(&self.gpu, one, id)
                && self.gpu.prepare_clear(id, area, read)?
            {
                continue;
            }
            self.gpu.prepare(id, codes)?;
        }
        let mut combined = false;
        let pending = if segments.len() == 1 && !writeback {
            let job = match more {
                Some(more) => more.enqueue(self, ram, resources, segments, tag, wake)?,
                None => self.gpu.enqueue(self.gpu.record(&segments)?, tag, wake)?,
            };
            Some(job)
        } else if writeback
            && let [segment] = segments.as_slice()
            && let Some(outputs) = self.compute_outputs(resources, segment)
            && self.gpu.run_with_readbacks(segment, tag, &outputs)?
        {
            combined = true;
            None
        } else {
            self.gpu.run_tagged(&segments, tag)?;
            None
        };
        // Shared memory must be current by completion. A private texture's
        // guest backing becomes readable at an explicit synchronize.
        for record in resources {
            let id = word(record, 0)?;
            if combined && self.gpu.needs_writeback(id, record[4]) {
                continue;
            }
            self.gpu
                .finish_resource(id, record[4] & 2 != 0, record[4] & 4 != 0)?;
        }
        Ok(pending)
    }
    fn query(&mut self, ram: &Ram, surfaces: &Mapper, data: &[u8]) -> Result<()> {
        ensure!(
            word(data, 0)? as usize == data.len() && word(data, 4)? & 0xffffff == 4,
            "bad info segment"
        );
        let mut remaining = &data[8..];
        while !remaining.is_empty() {
            let command = word(remaining, 0)?;
            let n = word(remaining, 4)? as usize;
            let p = remaining.get(8..n).context("bad info record length")?;
            let mut result = Vec::new();
            let reply_at = match command {
                461 | 462 | 464 | 465 => {
                    ensure!(p.len() == 16, "bad resource info request");
                    let id = word(p, 0)?;
                    self.ensure_object(ram, surfaces, id, 0)?;
                    if command == 461 {
                        result.extend(self.guest_buffer_address(id)?.to_le_bytes());
                    } else {
                        let info = if command == 465 {
                            ensure!(
                                self.bundles.contains_key(&id),
                                "expected indirect command buffer"
                            );
                            // A task-local token, never a shader-visible device address.
                            [u64::from(id); 2]
                        } else if command == 464 {
                            self.gpu.sampler_host_info(id)?
                        } else {
                            self.guest_texture_info(id)?
                        };
                        for v in info {
                            result.extend(v.to_le_bytes());
                        }
                    }
                    4
                }
                469 => {
                    let levels = word(p, 19)? & 65535;
                    let spec = texture_descriptor(p, levels)?;
                    let (size, align) = self.gpu.heap_size(spec, levels)?;
                    result.extend(size.to_le_bytes());
                    result.extend(align.to_le_bytes());
                    40
                }
                450 => {
                    let id = word(p, 0)?;
                    self.ensure_object(ram, surfaces, id, 0)?;
                    let (info, indirect) = self.gpu.compute_info(id)?;
                    for v in info {
                        result.extend(v.to_le_bytes());
                    }
                    result.extend(u32::from(indirect).to_le_bytes());
                    4
                }
                _ => bail!("unsupported info request {command}"),
            };
            let id = word(p, reply_at)?;
            let offset = wide(p, reply_at + 4)?;
            self.reply(ram, id, offset, &result)?;
            remaining = &remaining[n..];
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_checks_cover_only_the_same_id_and_proven_access() {
        let mut group = GroupResources::new();
        assert!(!group.covers(0, 0));
        group.remember(7, 0);
        assert!(group.covers(7, 0));
        assert!(!group.covers(7, 2));
        group.remember(7, 3);
        assert!(group.covers(7, 0));
        assert!(group.covers(7, 2));
        for flags in [1, 3, 4, 6, 8] {
            assert!(!group.covers(7, flags));
        }
        let other = 7 + group.checked.len() as u32;
        assert!(!group.covers(other, 0));
        group.remember(other, 0);
        assert!(!group.covers(7, 0));
        assert!(!GroupResources::new().covers(other, 0));
    }

    #[test]
    fn cancellation_requires_dependent_deletes_for_every_declared_resource() -> Result<()> {
        use crate::{
            live::{Command, Fifo, ram::PAGE},
            memory,
        };

        let ram = Ram::new(memory::ram(3 * PAGE as usize)?, page(1), 3 * PAGE, 0)?;
        let node = page(1) + 0x400;
        ram.put(node + 12, 2)?;
        ram.put(node + 16, 2)?;
        ram.put(page(2), 3)?;
        let fifo = Fifo::child(&ram, 1, 1)?;
        let cmd = Command {
            opcode: 67,
            stamp: 0xffff_ff00,
            waits: Vec::new(),
            len: 56,
            payload: [29u32, 2, 1, 31, 226, 50, 224, 0, 0, 0, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
        };
        let pending = || pending_deletes(&ram, &fifo, 1, &cmd, &BTreeSet::from([31, 50]));
        let delete = |offset, task, object, slot, stamp| -> Result<()> {
            for (i, v) in [37 | (1 << 16), 28, 512, slot, stamp, task, object]
                .into_iter()
                .enumerate()
            {
                ram.put(page(3) + offset + 4 * i as u64, v)?;
            }
            Ok(())
        };
        delete(0, 29, 31, 1, cmd.stamp)?;
        ram.put(node, 28)?;
        assert!(!pending()?);
        ram.put(node, 56)?;
        for (task, object, slot, target) in [
            (28, 50, 1, cmd.stamp),
            (29, 51, 1, cmd.stamp),
            (29, 50, 2, cmd.stamp),
            (29, 50, 1, cmd.stamp - 256),
        ] {
            delete(28, task, object, slot, target)?;
            assert!(!pending()?);
        }
        delete(28, 29, 50, 1, 256)?;
        assert!(pending()?);
        assert_eq!(ram.word(node + 4)?, 0);
        assert_eq!(fifo.peek(&ram, 56)?.unwrap().stamp, 512);
        // An interleaved object list update is only safe to look past
        // for a different task. A same-task update may recycle an ID.
        for (opcode, len) in [(51, 24), (68, 40)] {
            ram.put(page(3) + 28, opcode)?;
            ram.put(page(3) + 32, len)?;
            ram.put(page(3) + 40, 29)?;
            delete(28 + u64::from(len), 29, 50, 1, 256)?;
            ram.put(node, 56 + len)?;
            assert!(!pending()?);
            ram.put(page(3) + 40, 30)?;
            assert!(pending()?);
            ram.put(page(3) + 28, 32)?;
            assert!(!pending()?);
        }
        assert_eq!(ram.word(node + 4)?, 0);
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan"]
    fn an_empty_binding_alone_does_not_imply_task_teardown() -> Result<()> {
        let _lock = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, task) = test_buffers()?;
        let missing = task.object(&ram, 4).unwrap_err().context("outer");
        assert!(missing.is::<crate::live::task::EmptyObject>());
        let absent = missing.downcast_ref::<EmptyObject>().unwrap();
        let revoked = |ids: &[u32]| {
            let refs: Vec<_> = ids.iter().map(|&id| u64::from(id).to_le_bytes()).collect();
            task.revoked_objects(&ram, absent, &refs)
        };
        assert!(revoked(&[4]).is_none());
        assert!(revoked(&[2, 4]).is_none());
        assert!(revoked(&[4, 6]).is_none());
        assert!(
            !task
                .object(&ram, 6)
                .unwrap_err()
                .is::<crate::live::task::EmptyObject>()
        );
        for id in 1..=3 {
            ram.put(page(3) + 12 * id, 0)?;
        }
        assert_eq!(revoked(&[1]), Some(BTreeSet::from([1])));
        assert!(revoked(&[]).is_none());
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn surviving_input_must_be_resident_and_need_no_coherency_work() -> Result<()> {
        let _lock = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, mut task) = test_buffers()?;
        let missing = task.object(&ram, 4).unwrap_err();
        let missing = missing.downcast_ref::<EmptyObject>().unwrap();
        ram.put(page(3) + 2 * 12, 0)?;
        ram.put(page(3) + 3 * 12, 0)?;
        let refs = |input: u32, output: u32| {
            [(1, input), (2, output), (3, 112)]
                .map(|(id, flags)| (u64::from(flags) << 32 | id).to_le_bytes())
        };
        assert!(
            task.revoked_objects(&ram, missing, &refs(112, 114))
                .is_none()
        );
        task.import(&ram, 1, &[page(4)], 1024)?;
        assert_eq!(
            task.revoked_objects(&ram, missing, &refs(112, 114)),
            Some(BTreeSet::from([2, 3, 4]))
        );
        for (input, output) in [(113, 114), (114, 114), (116, 114), (112, 112), (112, 118)] {
            assert!(
                task.revoked_objects(&ram, missing, &refs(input, output))
                    .is_none()
            );
        }
        // The declared color target itself can be the failed lookup.
        let target = task.object(&ram, 2).unwrap_err();
        let target = target.downcast_ref::<EmptyObject>().unwrap();
        let pair = refs(192, 194);
        assert_eq!(
            task.revoked_objects(&ram, target, &pair[..2]),
            Some(BTreeSet::from([2]))
        );
        assert!(task.revoked_objects(&ram, target, &pair[1..2]).is_none());
        // WebKit keeps an IOSurface texture as an input while deleting
        // the color target. A buffer cached under that ID is insufficient.
        ram.put(page(3) + 12, 11 | (64 << 8))?;
        assert!(task.revoked_objects(&ram, target, &pair[..2]).is_none());
        task.delete(1);
        task.gpu.texture(
            1,
            Texture2D {
                samples: 1,
                width: 8,
                height: 8,
                format: 80,
                usage: 1,
                storage: 2,
                swizzle: [2, 3, 4, 5],
            },
            None,
            AttachmentUse::General,
        )?;
        assert_eq!(
            task.revoked_objects(&ram, target, &pair[..2]),
            Some(BTreeSet::from([2]))
        );
        assert!(
            task.revoked_objects(&ram, target, &refs(18, 18)[..2])
                .is_none()
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan"]
    fn partial_teardown_needs_the_missing_binding_and_all_declared_deletes() -> Result<()> {
        use crate::live::{Command, Fifo};
        let _lock = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, task) = test_buffers()?;
        // Entry 1 stays live. Entries 2 and 3 were declared, while entry
        // 4 was only discovered when decoding the draw's bindings.
        let missing = task.object(&ram, 4).unwrap_err();
        let missing = missing.downcast_ref::<EmptyObject>().unwrap();
        let node = page(1) + 0x400;
        ram.put(node + 12, 2)?;
        ram.put(node + 16, 4)?;
        ram.put(page(4), 5)?;
        let fifos = [(1, Fifo::child(&ram, 1, 1)?)].into_iter().collect();
        let cmd = Command {
            opcode: 67,
            stamp: 256,
            waits: Vec::new(),
            len: 56,
            payload: [30u32, 2, 1, 2, 226, 3, 224, 0, 0, 0, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
        };
        let check = || cancelled(&ram, &task, &fifos, 1, &cmd, missing);
        for (i, id) in [2, 3, 4].into_iter().enumerate() {
            for (j, word) in [37 | (1 << 16), 28, 512, 1, 768, 30, id]
                .into_iter()
                .enumerate()
            {
                ram.put(page(5) + (28 * i + 4 * j) as u64, word)?;
            }
        }
        ram.put(node, 84)?;
        ram.put(page(3) + 2 * 12, 0)?;
        assert!(!check()?);
        ram.put(page(3) + 3 * 12, 0)?;
        ram.put(node, 56)?;
        assert!(!check()?);
        ram.put(node, 84)?;
        assert!(check()?);
        ram.put(page(3) + 4 * 12, 7)?;
        assert!(!check()?);
        assert_eq!(ram.word(node + 4)?, 0);
        Ok(())
    }

    fn test_buffers() -> Result<(Ram, Task)> {
        mapped_buffers(&[3, 4, 5])
    }

    fn mapped_buffers(pages: &[u32]) -> Result<(Ram, Task)> {
        use crate::{live::ram::PAGE, memory};
        let len = pages.len() as u64 * PAGE;
        let size = len + 2 * PAGE;
        let ram = Ram::new(memory::ram(size as usize)?, page(1), size, 0)?;
        ram.put(page(1), 2)?;
        ram.put(page(1) + 4, 1)?;
        for (i, &pn) in pages.iter().enumerate() {
            ram.put(page(2) + 4 * i as u64, pn)?;
        }
        let mut task = Task::new(Gpu::new()?, &ram, 1, len)?;
        task.set_lists(&ram, (0, 12 * 6), (0, 0))?;
        for (i, pn) in [(1, 1), (2, 2), (3, 1)] {
            let rec = 256 + 16 * i;
            ram.put(page(3) + 12 * i, 1 | (12 << 8))?;
            ram.write(page(3) + 12 * i + 4, &rec.to_le_bytes())?;
            ram.write(page(3) + rec, &1024u64.to_le_bytes())?;
            ram.put(page(3) + rec + 8, pn)?;
        }
        Ok((ram, task))
    }

    #[test]
    #[ignore = "requires Vulkan"]
    fn encoder_fences_are_task_local_and_retired_by_delete() -> Result<()> {
        use crate::memory;
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, mut task) = test_buffers()?;
        let surfaces = Mapper::new(memory::ram(memory::PAGE)?.into());
        let slot = page(3) + 4 * 12;
        ram.put(slot, 7 | (12 << 8))?;
        ram.write(slot + 4, &512u64.to_le_bytes())?;
        let record = page(3) + 512;
        ram.put(record, 13)?;
        ram.put(record + 4, 12)?;
        ram.put(record + 8, 5)?;
        assert!(task.ensure_object(&ram, &surfaces, 4, 0).is_err());
        ram.put(record + 8, 4)?;
        let segments = [
            abi::Segment {
                encoder: abi::Encoder::Blit,
                ops: vec![Op::UpdateFence(4)],
            },
            abi::Segment {
                encoder: abi::Encoder::Compute,
                ops: vec![Op::WaitForFence(4)],
            },
        ];
        assert!(task.gpu.record(&segments).is_err());
        for segment in &segments {
            bindings(segment, |id| task.ensure_object(&ram, &surfaces, id, 0))?;
        }
        task.gpu.run(&segments)?;
        assert!(!task.gpu.task().contains(4));
        task.delete_object(1009, 4);
        assert!(!task.gpu.contains(4));
        assert!(task.gpu.record(&segments).is_err());
        Ok(())
    }

    #[test]
    fn private_color_layout_requires_whole_pixels_and_valid_backing() -> Result<()> {
        use crate::live::ram::PAGE;
        let (spec, layout) = (
            Texture2D {
                samples: 1,
                width: 64,
                height: 40,
                format: 115,
                usage: 5,
                storage: 2,
                swizzle: [2, 3, 4, 5],
            },
            ImageLayout {
                buffer: 4,
                offset: 0,
                row_bytes: 576,
            },
        );
        let len = 40 * 576;
        assert!(paged_color_layout(spec, layout, len));
        assert!(!paged_color_layout(spec, layout, len - 1));
        assert!(!paged_color_layout(
            spec,
            ImageLayout {
                offset: 8,
                ..layout
            },
            len + 8
        ));
        for row_bytes in [0, 504, 513, u64::MAX] {
            assert!(!paged_color_layout(
                spec,
                ImageLayout {
                    row_bytes,
                    ..layout
                },
                u64::MAX
            ));
        }
        for other in [
            Texture2D { storage: 0, ..spec },
            Texture2D { format: 70, ..spec },
            Texture2D { samples: 2, ..spec },
            Texture2D { usage: 7, ..spec },
        ] {
            assert!(!paged_color_layout(other, layout, len));
        }
        let ram = Ram::new(
            crate::memory::ram(3 * PAGE as usize)?,
            page(1),
            2 * PAGE,
            PAGE,
        )?;
        assert!(ram.backing(vec![page(1), page(1)]).is_err());
        assert!(ram.backing(vec![page(2), page(3)]).is_err());
        assert!(ram.backing(vec![page(1) + 4]).is_err());
        ram.backing(vec![page(2), page(1)])?;
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn first_full_clear_can_delay_private_pages_until_a_surviving_view_syncs() -> Result<()> {
        use crate::{
            live::{Command, ram::PAGE},
            memory,
        };
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, mut task) = test_buffers()?;
        let surfaces = Mapper::new(memory::ram(memory::PAGE)?.into());
        // Two pages in reverse order. Rows cross a page and have 64 bytes of padding.
        ram.put(page(2) + 4, 5)?;
        ram.put(page(2) + 8, 4)?;
        let mut d = [0u8; 124];
        d[..8].copy_from_slice(&(2 * PAGE).to_le_bytes());
        d[8] = 1;
        d[12..16].copy_from_slice(&0x10001u32.to_le_bytes());
        d[52..60].copy_from_slice(&576u64.to_le_bytes());
        d[72] = 52;
        d[76] = 52;
        d[80] = 4;
        let spec = &mut d[84..];
        spec[0] = 2;
        spec[7] = 64;
        spec[11] = 40;
        for i in [15, 19, 21, 23] {
            spec[i] = 1;
        }
        spec[25] = 2 << 4;
        spec[35..39].copy_from_slice(&[2, 3, 4, 5]);
        ram.put(page(3) + 48, 2 | (124 << 8))?;
        ram.write(page(3) + 52, &512u64.to_le_bytes())?;
        let cmd = Command {
            opcode: 67,
            stamp: 256,
            waits: vec![],
            len: 48,
            payload: [19u32, 1, 1, 4, 2, 1024, 0, 600, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
        };
        let mut words = [0u32; 150];
        words[0] = 600;
        words[2..4].copy_from_slice(&[0x1a, 592]);
        words[23] = 4;
        words[35] = 0x3ff00000;
        words[37] = 0x3ff00000;
        words[148] = 40;
        for (format, usage, pixel) in [
            (115u32, 5u32, &[0, 0, 0, 0, 0, 60, 0, 60][..]),
            (80, 0x10005, &[255, 0, 0, 255][..]),
        ] {
            d[85] = format as u8;
            d[87..91].copy_from_slice(&usage.to_le_bytes());
            ram.write(page(3) + 512, &d)?;
            // Reject an invalid command after resolving the write-only
            // declaration. A later binding-only load still needs the bytes.
            ram.put(page(3) + 1024, 0)?;
            assert!(task.indirect(&ram, &surfaces, &cmd, None, || {}).is_err());
            assert!(task.gpu.waiting_for_backing(4));
            assert!(!task.gpu.resident(4, 0));
            words[28] = 0x10001;
            words[146] = 64;
            let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
            ram.write(page(3) + 1024, &bytes)?;
            ram.write(page(5), &[0x51; 8])?;
            let load = Command {
                opcode: 67,
                stamp: 512,
                waits: vec![],
                len: 40,
                payload: [19u32, 0, 1, 1024, 0, 600, 0]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect(),
            };
            let job = task.indirect(&ram, &surfaces, &load, None, || {})?.unwrap();
            task.gpu.retire(job)?;
            assert!(task.gpu.resident(4, 0));
            ram.write(page(5), &[0x71; 8])?;
            task.gpu.finish_resource(4, true, true)?;
            let mut saved = [0; 8];
            ram.read(page(5), &mut saved)?;
            assert_eq!(saved, [0x51; 8]);
            task.delete(4);
            for (load, width, delay) in [(2, 64, true), (1, 64, false), (2, 32, false)] {
                words[28] = 0x10000 | load;
                words[146] = width;
                let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
                ram.write(page(3) + 1024, &bytes)?;
                let mut expected = vec![0x55; 2 * PAGE as usize];
                ram.write(page(4), &expected)?;
                let job = task.indirect(&ram, &surfaces, &cmd, None, || {})?.unwrap();
                task.gpu.retire(job)?;
                assert_eq!(task.gpu.waiting_for_backing(4), delay);
                assert!(task.gpu.resident(4, 0));
                if delay {
                    let spec = task.gpu.texture_info(4)?;
                    task.gpu.texture(
                        6,
                        Texture2D { height: 39, ..spec },
                        None,
                        AttachmentUse::General,
                    )?;
                    let mut segment = abi::decode(&bytes)?;
                    assert_eq!(clear_area(&task.gpu, &segment, 4), Some([64, 40]));
                    segment.ops.push(Op::Render(Cmd::Color {
                        id: 6,
                        slot: 1,
                        location: [0; 3],
                        load: abi::render::Load::Discard,
                        store: false,
                        resolve: None,
                    }));
                    assert_eq!(clear_area(&task.gpu, &segment, 4), None);
                    task.delete(6);
                }
                task.gpu.texture_view(5, 4, format, 2, (0..1, 0..1), None)?;
                task.delete(4);
                task.gpu.synchronize(5)?;
                if load == 2 {
                    for y in 0..40 {
                        for x in 0..width as usize {
                            let off = y * 576 + pixel.len() * x;
                            expected[off..off + pixel.len()].copy_from_slice(pixel);
                        }
                    }
                }
                let mut actual = vec![0; expected.len()];
                let (first, second) = actual.split_at_mut(PAGE as usize);
                ram.read(page(5), first)?;
                ram.read(page(4), second)?;
                if let Some(i) = actual.iter().zip(expected).position(|(a, b)| *a != b) {
                    bail!(
                        "incorrect load {load} width {width} byte {i}: {}",
                        actual[i]
                    );
                }
                // After a new CPU edit the parent can still reload through the view.
                ram.write(page(5), &[0; 8])?;
                task.gpu.validity(5, [1, 0, 0, 1]);
                assert!(!task.gpu.resident(5, 0));
                task.gpu.prepare(5, |_, _, _| unreachable!())?;
                ram.write(page(5), &[1; 8])?;
                task.gpu.finish_resource(5, true, true)?;
                let mut pixel = [1; 8];
                ram.read(page(5), &mut pixel)?;
                assert_eq!(pixel, [0; 8]);
                task.delete(5);
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn first_partial_clear_preserves_scattered_edges_and_padding() -> Result<()> {
        use crate::{
            abi::render::Load,
            memory::{self, PAGE},
        };
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let device = Gpu::new()?;
        for (format, texel, width, height, second, cleared, reject) in [
            (115, 8, 501, 247, 512, [512, 256], false),
            (115, 8, 453, 217, 476, [476, 224], false),
            (80, 4, 512, 469, 512, [512, 480], false),
            (80, 4, 479, 512, 512, [480, 512], false),
            (115, 8, 453, 217, 512, [480, 224], true),
        ] {
            let mut gpu = device.task();
            let spec = Texture2D {
                width: 512,
                height: 2048 / texel,
                samples: 1,
                format,
                usage: 5,
                storage: 2,
                swizzle: [2, 3, 4, 5],
            };
            let pitch = 512 * texel as usize + 256;
            let size = pitch * spec.height as usize;
            let ram = Ram::new(memory::ram(size)?, 0, size as u64, 0)?;
            let pages: Vec<_> = (0..(size / PAGE) as u32).rev().map(page).collect();
            let mut expected: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
            for (&addr, row) in pages.iter().zip(expected.as_chunks::<PAGE>().0) {
                ram.write(addr, row)?;
            }
            let layout = ImageLayout {
                buffer: 1,
                offset: 0,
                row_bytes: pitch as u64,
            };
            assert!(paged_color_layout(spec, layout, size as u64));
            gpu.paged_color(1, spec, ram.backing(pages.clone())?, size as u64, layout)?;
            let mut pass = abi::Segment {
                encoder: abi::Encoder::Render { width, height },
                ops: vec![Op::Render(Cmd::Color {
                    slot: 0,
                    id: 1,
                    location: [0; 3],
                    load: Load::Clear([0.; 4]),
                    store: true,
                    resolve: None,
                })],
            };
            gpu.texture(
                2,
                Texture2D {
                    width: second,
                    ..spec
                },
                None,
                AttachmentUse::General,
            )?;
            pass.ops.push(Op::Render(Cmd::Color {
                slot: 1,
                id: 2,
                location: [0; 3],
                load: Load::Discard,
                store: false,
                resolve: None,
            }));
            let area = clear_area(&gpu, &pass, 1).unwrap();
            assert_eq!(area, cleared);
            let read = |addr, dst: &mut [u8]| ram.read(addr, dst);
            // No reader while a GPU alias might be in flight.
            assert_eq!(
                gpu.prepare_clear(1, area, None::<fn(u64, &mut [u8]) -> Result<()>>)?,
                area == [spec.width, spec.height]
            );
            assert!(!gpu.prepare_clear(1, [32, 32], Some(read))?);
            assert!(gpu.prepare_clear(1, area, Some(read))?);
            assert!(!gpu.resident(1, 0));
            assert!(gpu.waiting_for_backing(1));
            if reject {
                pass.ops.push(Op::Pipeline(u32::MAX));
                assert!(gpu.record(&[pass]).is_err());
                expected[..8].fill(0x73);
                ram.write(pages[0], &expected[..8])?;
                gpu.prepare(1, |_, _, _| unreachable!())?;
            } else {
                gpu.run(&[pass])?;
                for row in expected.chunks_exact_mut(pitch).take(cleared[1] as usize) {
                    row[..cleared[0] as usize * texel as usize].fill(0);
                }
            }
            gpu.finish_resource(1, true, false)?;
            gpu.texture_view(3, 1, format, 2, (0..1, 0..1), None)?;
            gpu.delete(1);
            gpu.synchronize(3)?;
            let mut actual = vec![0; size];
            for (&addr, row) in pages.iter().zip(actual.as_chunks_mut::<PAGE>().0) {
                ram.read(addr, row)?;
            }
            let mismatch = actual.iter().zip(expected).position(|(a, b)| *a != b);
            assert_eq!(
                mismatch, None,
                "format {format} {width}x{height}, reject {reject}"
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn shared_compute_readbacks_retire_with_the_packet() -> Result<()> {
        use crate::{
            live::{Command, ram::PAGE},
            memory,
        };
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, mut task) = test_buffers()?;
        let surfaces = Mapper::new(memory::ram(memory::PAGE)?.into());
        let spec = Texture2D {
            samples: 1,
            width: 8,
            height: 4,
            format: 80,
            usage: 3,
            storage: 0,
            swizzle: [2, 3, 4, 5],
        };
        for id in [1, 2] {
            let addr = page(3 + id);
            ram.write(addr, &[id as u8; 2048])?;
            task.import(&ram, id, &[addr], PAGE)?;
            let layouts = [0, 1024].map(|offset| ImageLayout {
                buffer: id,
                offset,
                row_bytes: 256,
            });
            task.gpu.upload_levels(id, spec, Shape::Flat, &layouts)?;
            // Force the readback to be observable even with an empty
            // compute encoder, including the padding of both mip levels.
            ram.write(addr, &[0x5c; 2048])?;
        }
        let words = |data: &[u32]| {
            data.iter()
                .flat_map(|n| n.to_le_bytes())
                .collect::<Vec<_>>()
        };
        ram.write(page(3) + 512, &words(&[8, 1]))?;
        let cmd = Command {
            opcode: 67,
            stamp: 256,
            waits: Vec::new(),
            len: 56,
            payload: words(&[19, 2, 1, 1, 218, 2, 226, 512, 0, 8, 0]),
        };
        let (refs, _) = indirect_parts(&cmd.payload)?;
        let mut segment = abi::decode(&words(&[8, 1]))?;
        assert_eq!(task.compute_outputs(refs, &segment), Some(vec![1, 2]));
        let mut sync = refs.to_vec();
        sync[1][4] |= 4;
        assert!(task.compute_outputs(&sync, &segment).is_none());
        assert!(!task.gpu.run_with_readbacks(&segment, 12, &[1, 1])?);
        task.import(&ram, 3, &[page(4)], PAGE)?;
        segment.ops.push(Op::Buffer {
            slot: 0,
            id: 3,
            offset: 0,
        });
        assert!(task.compute_outputs(refs, &segment).is_none());

        let before = task.gpu.recent_commands().len();
        assert!(task.indirect(&ram, &surfaces, &cmd, None, || {})?.is_none());
        for id in [1, 2] {
            task.gpu.synchronize(id)?;
            let mut actual = [0; 2048];
            ram.read(page(3 + id), &mut actual)?;
            let mut expected = [0x5c; 2048];
            for row in 0..6 {
                let width = if row < 4 { 32 } else { 16 };
                expected[row * 256..row * 256 + width].fill(id as u8);
            }
            assert_eq!(actual, expected);
        }
        let recent = task.gpu.recent_commands();
        assert_eq!(recent.len(), before + 1);
        assert_eq!(recent.last().unwrap().tag, (19 << 32) | 256);
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan"]
    fn command_copy_checks_both_ranges_and_destination_permissions() -> Result<()> {
        use crate::live::bundles::Bundle;
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, mut task) = test_buffers()?;
        for id in [1, 2] {
            let mut d = [0; 100];
            for (offset, n) in [(0, 256u32), (8, id), (12, 54), (20, 3), (88, 128), (92, 2)] {
                d[offset..offset + 4].copy_from_slice(&n.to_le_bytes());
            }
            task.bundles.insert(id, Bundle::parse(&d)?);
        }
        let copy = |from, to| abi::Segment {
            encoder: abi::Encoder::Blit,
            ops: vec![Op::CopyCommands {
                src: 1,
                dst: 2,
                from,
                to,
                count: 1,
            }],
        };
        ram.write(page(4) + 128, &[8; 128])?;
        let written = std::collections::BTreeSet::new();
        assert!(task.copy_bundles(&ram, &mut copy(1, 0), &written).is_err());
        ram.put(page(2) + 8, 5 | (1 << 31))?;
        assert!(task.copy_bundles(&ram, &mut copy(1, 2), &written).is_err());
        assert!(task.copy_bundles(&ram, &mut copy(2, 0), &written).is_err());
        assert!(
            task.copy_bundles(&ram, &mut copy(1, 0), &[1].into())
                .is_err()
        );
        // Earlier GPU writes can name a different object backed by the
        // same physical page as either side of this CPU-side copy.
        for pa in [page(4), page(5)] {
            task.imports.insert(3, &[pa]);
            let rejected = task.copy_bundles(&ram, &mut copy(1, 0), &[3].into());
            assert!(rejected.is_err(), "accepted alias at {pa:#x}");
            assert_eq!(task.read(&ram, page(2), 128)?, [0; 128]);
        }
        task.imports.insert(3, &[page(3)]);
        let mut segment = copy(1, 0);
        task.copy_bundles(&ram, &mut segment, &[3].into())?;
        assert!(segment.ops.is_empty());
        assert_eq!(task.read(&ram, page(2), 128)?, [8; 128]);
        assert_eq!(task.read(&ram, page(2) + 128, 128)?, [0; 128]);

        // If only the last page overlaps the GPU write, the CPU copy
        // must leave the prefix on the first page untouched as well.
        ram.put(page(2) + 4, 4 | (1 << 31))?;
        task.imports.insert(3, &[page(5)]);
        let start = page(2) - 8;
        let before = task.read(&ram, start, 16)?;
        assert!(
            task.write_checked(&ram, start, &[42; 16], &[3].into())
                .is_err()
        );
        assert_eq!(task.read(&ram, start, 16)?, before);
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn grouped_mip_upload_keeps_per_image_bounds_pixels_and_lifetimes() -> Result<()> {
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, mut task) = test_buffers()?;
        // Two levels on each of two different guest pages. A third
        // texture aliases the first and must stay outside the import.
        for (id, pn) in [(1u8, 1u8), (2, 2), (3, 1)] {
            let mut d = [0u8; 160];
            d[..8].copy_from_slice(&4096u64.to_le_bytes());
            d[8] = pn;
            d[12..16].copy_from_slice(&0x10002u32.to_le_bytes());
            d[52..60].copy_from_slice(&256u64.to_le_bytes());
            d[72..80].copy_from_slice(&2048u64.to_le_bytes());
            d[88..96].copy_from_slice(&256u64.to_le_bytes());
            d[108] = 52;
            d[112] = 52;
            d[116] = id;
            let spec = &mut d[120..];
            spec[0] = 2;
            spec[1] = 115;
            spec[3] = 1;
            spec[7] = 8;
            spec[11] = 4;
            spec[15] = 1;
            spec[19] = 2;
            spec[21] = 1;
            spec[23] = 1;
            spec[25] = 1 << 4;
            spec[35..39].copy_from_slice(&[2, 3, 4, 5]);
            let entry = page(3) + u64::from(id) * 12;
            let addr = 512 + u64::from(id) * 256;
            ram.put(entry, 2 | ((d.len() as u32) << 8))?;
            ram.write(entry + 4, &addr.to_le_bytes())?;
            ram.write(page(3) + addr, &d)?;
        }
        for pn in [4, 5] {
            ram.write(page(pn), &[pn as u8; 4096])?;
        }
        let refs = [1u64, 1, 2, 3].map(u64::to_le_bytes);
        assert!(task.import_batch(&ram, &refs[..2], 2)?.is_empty());
        // A malformed second level on the last texture must not publish
        // either texture or leave a buffer hiding the missing image.
        let second = page(3) + 512 + 2 * 256;
        ram.write(second + 72, &4088u64.to_le_bytes())?;
        assert!(task.import_batch(&ram, &refs, 2).is_err());
        for id in [1, 2] {
            assert!(!task.gpu.contains(id));
            assert_eq!(task.imports.writer(&[id].into(), page(id + 3)), None);
        }
        ram.write(second + 72, &2048u64.to_le_bytes())?;
        let before = task.gpu.submissions();
        assert_eq!(task.import_batch(&ram, &refs, 2)?, [1, 2].into());
        assert_eq!(task.gpu.submissions() - before, 1);
        assert!(!task.gpu.contains(3));
        for id in [1, 2] {
            assert_eq!(task.gpu.buffer_length(id)?, 4096);
            assert_eq!(task.imports.writer(&[id].into(), page(id + 3)), Some(id));
        }
        task.gpu.texture_view(4, 1, 115, 2, (1..2, 0..1), None)?;
        task.delete(1);
        for (id, pn) in [(2, 5), (4, 4)] {
            ram.write(page(pn), &[0; 4096])?;
            task.gpu.validity(id, [1, 2, 1, 0]);
            task.gpu.synchronize(id)?;
            for (base, bytes) in [(0, 64), (2048, 32)] {
                let mut actual = [0; 256];
                ram.read(page(pn) + base, &mut actual)?;
                assert!(actual[..bytes].iter().all(|&b| b == pn as u8));
                assert!(actual[bytes..].iter().all(|&b| b == 0));
            }
            task.gpu.delete(id);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn small_buffer_group_tracks_scattered_pages_and_partial_tails() -> Result<()> {
        use crate::live::ram::PAGE;
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, mut task) = mapped_buffers(&[3, 6, 4, 5])?;
        let record = |id: u64| page(3) + 256 + 16 * id;
        ram.write(record(1), &(PAGE + 16).to_le_bytes())?;
        ram.put(record(2) + 8, 3)?;
        ram.put(record(3) + 8, 2)?; // Aliases the partial tail of buffer 1.
        task.import_batch(&ram, &[1u64, 2, 3].map(u64::to_le_bytes), 2)?;
        assert_eq!(task.gpu.buffer_length(1)?, PAGE + 16);
        assert_eq!(task.gpu.buffer_length(2)?, 1024);
        assert!(!task.gpu.contains(3));
        for pn in [6, 4] {
            assert_eq!(task.imports.writer(&[1].into(), page(pn)), Some(1));
        }
        assert_eq!(task.imports.writer(&[1].into(), page(5)), None);
        task.delete(2);
        task.gpu.run(&[abi::Segment {
            encoder: abi::Encoder::Blit,
            ops: vec![Op::Fill {
                id: 1,
                start: PAGE - 4,
                end: PAGE + 16,
                value: 0x66,
            }],
        }])?;
        assert_eq!(task.read(&ram, 2 * PAGE - 4, 20)?, [0x66; 20]);
        assert_eq!(task.read(&ram, 2 * PAGE + 16, 4)?, [0; 4]);
        assert_eq!(task.read(&ram, 3 * PAGE, 4)?, [0; 4]);
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn small_buffer_group_preserves_bounds_and_independent_lifetimes() -> Result<()> {
        use crate::live::ram::PAGE;
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, mut task) = test_buffers()?;
        let refs = [1u64, 1, 2, 3].map(u64::to_le_bytes);
        task.import_batch(&ram, &refs, 4)?;
        assert!(!task.gpu.contains(1));
        task.import_batch(&ram, &refs, 2)?;
        assert_eq!(task.gpu.buffer_length(1)?, 1024);
        assert_eq!(task.gpu.buffer_length(2)?, 1024);
        // An alias still needs the normal independent import.
        assert!(!task.gpu.contains(3));
        task.delete(1);
        task.gpu.run(&[abi::Segment {
            encoder: abi::Encoder::Blit,
            ops: vec![Op::Fill {
                id: 2,
                start: 0,
                end: 4,
                value: 0x55,
            }],
        }])?;
        assert_eq!(task.read(&ram, PAGE, 4)?, [0; 4]);
        assert_eq!(
            task.read(&ram, 2 * PAGE, 8)?,
            [0x55, 0x55, 0x55, 0x55, 0, 0, 0, 0]
        );
        task.delete(2);
        task.import(&ram, 1, &[page(4)], 1024)?;
        task.delete(1);
        assert!(task.gpu.cached_import(&[page(4)], 1024));
        assert!(!task.gpu.cached_import(&[page(4)], 512));
        task.import_batch(&ram, &refs, 2)?;
        assert!(!task.gpu.contains(1) && !task.gpu.contains(2));
        assert!(task.gpu.cached_import(&[page(4)], 1024));
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn multisample_clear_checks_full_region_and_ignores_only_padding() -> Result<()> {
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, mut task) = test_buffers()?;
        let spec = Texture2D {
            width: 4,
            height: 4,
            format: 80,
            samples: 4,
            usage: 4,
            storage: 2,
            swizzle: [2, 3, 4, 5],
        };
        task.gpu.texture(5, spec, None, AttachmentUse::General)?;
        let transfer = |width| abi::Segment {
            encoder: abi::Encoder::Blit,
            ops: vec![Op::Transfer {
                from: Side::Buffer {
                    id: 1,
                    offset: 0,
                    row_bytes: 256,
                    image_bytes: 1024,
                },
                to: Side::Texture {
                    id: 5,
                    origin: [0; 3],
                    level: 0,
                    slice: 0,
                },
                size: [width, 4, 1],
            }],
        };
        ram.put(page(4) + 64, u32::MAX)?;
        let mut clear = transfer(4);
        task.multisample_init(&ram, &mut clear)?;
        assert!(matches!(
            clear.ops[..],
            [Op::Render(Cmd::Color { id: 5, .. })]
        ));
        assert!(task.multisample_init(&ram, &mut transfer(3)).is_err());
        ram.put(page(4) + 3 * 256 + 60, 1)?;
        assert!(task.multisample_init(&ram, &mut transfer(4)).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan"]
    fn discarded_color_reuse_requires_a_discarding_first_binding() -> Result<()> {
        use crate::{abi::render::Load, memory};
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let (ram, mut task) = test_buffers()?;
        let surfaces = Mapper::new(memory::ram(memory::PAGE)?.into());
        let mut d = [0u8; 52];
        d[0] = 52;
        d[4] = 52;
        d[8] = 4;
        let spec = &mut d[12..];
        spec[0] = 2;
        spec[1] = 115;
        spec[3] = 5;
        for i in [7, 11, 15, 19, 21, 23] {
            spec[i] = 1;
        }
        spec[25] = 3 << 4;
        spec[35..39].copy_from_slice(&[2, 3, 4, 5]);
        ram.put(page(3) + 48, 9 | (52 << 8))?;
        ram.write(page(3) + 52, &512u64.to_le_bytes())?;
        ram.write(page(3) + 512, &d)?;
        let mut bind = |load, store, resolve| -> Result<u64> {
            let color = Op::Render(Cmd::Color {
                slot: 1,
                location: [0; 3],
                id: 4,
                load,
                store,
                resolve,
            });
            task.materialize(&ram, &surfaces, 4, 0, FirstUse::Binding(&color))?;
            let index = task.gpu.texture_host_info(4)?[1];
            task.delete(4);
            Ok(index)
        };
        let cached = bind(Load::Discard, false, None)?;
        assert_ne!(bind(Load::Preserve, false, None)?, cached);
        assert_ne!(bind(Load::Discard, true, None)?, cached);
        assert_ne!(bind(Load::Discard, false, Some(5))?, cached);
        assert_eq!(bind(Load::Discard, false, None)?, cached);

        let color = |load, store, resolve| {
            Op::Render(Cmd::Color {
                id: 4,
                slot: 1,
                location: [0; 3],
                load,
                store,
                resolve,
            })
        };
        let mut created = Vec::new();
        for op in [
            color(Load::Preserve, false, None),
            color(Load::Discard, true, None),
            color(Load::Discard, false, Some(5)),
        ] {
            assert!(task.prepare_binding(&ram, 4, &op, &mut created).is_err());
            assert!(created.is_empty() && !task.gpu.contains(4));
        }
        task.prepare_binding(&ram, 4, &color(Load::Discard, false, None), &mut created)?;
        assert_eq!(created, [4]);
        assert_eq!(task.gpu.texture_host_info(4)?[1], cached);
        task.delete(4);
        assert!(!task.gpu.contains(4));
        Ok(())
    }

    #[test]
    fn nil_is_only_optional_for_slot_setters() -> Result<()> {
        let segment = abi::Segment {
            encoder: abi::Encoder::Render {
                width: 1,
                height: 1,
            },
            ops: vec![
                Op::Render(Cmd::Buffer {
                    stage: abi::render::Stage::Vertex,
                    slot: 3,
                    id: 0,
                    offset: 0,
                }),
                Op::Render(Cmd::Sampler {
                    stage: abi::render::Stage::Fragment,
                    slot: 4,
                    id: 0,
                    lod: None,
                }),
                Op::Render(Cmd::Texture {
                    stage: abi::render::Stage::Vertex,
                    slot: 4,
                    id: 0,
                }),
                Op::Render(Cmd::Sampler {
                    stage: abi::render::Stage::Vertex,
                    slot: 4,
                    id: 8,
                    lod: None,
                }),
                Op::Render(Cmd::Texture {
                    stage: abi::render::Stage::Vertex,
                    slot: 4,
                    id: 9,
                }),
                Op::Render(Cmd::Indexed {
                    primitive: 3,
                    id: 0,
                    count: 1,
                    instances: 1,
                    offset: 0,
                    wide: false,
                    base_vertex: 0,
                    base_instance: 0,
                }),
                Op::Pipeline(5),
            ],
        };
        let mut ids = vec![];
        bindings(&segment, |id| -> Result<()> {
            ids.push(id);
            Ok(())
        })?;
        assert_eq!(ids, [8, 9, 0, 5]);
        Ok(())
    }

    #[test]
    fn multisample_descriptors_require_a_matching_2d_type_and_single_level() -> Result<()> {
        let mut d = [0u8; 39];
        d[0] = 4;
        d[1] = 70;
        d[3] = 4;
        for i in [7, 11, 15, 19, 23] {
            d[i] = 1;
        }
        d[21] = 4;
        assert_eq!(texture_descriptor(&d, 1)?.samples, 4);
        for (at, value) in [
            (0, 2),
            (0, 7),
            (15, 2),
            (21, 1),
            (21, 3),
            (22, 1),
            (23, 2),
            (25, 16),
        ] {
            let mut bad = d;
            bad[at] = value;
            assert!(texture_descriptor(&bad, 1).is_err(), "bad byte {at}");
        }
        d[19] = 2;
        assert!(texture_descriptor(&d, 2).is_err());
        Ok(())
    }

    #[test]
    fn mipmapped_heap_query_and_placement_decode_the_same_texture() -> Result<()> {
        let mut record = [0u8; 68];
        for (index, v) in [56u32, 68, 7, 9].into_iter().enumerate() {
            record[index * 4..][..4].copy_from_slice(&v.to_le_bytes());
        }
        let desc = &mut record[16..55];
        desc[0] = 0x42;
        desc[1] = 115;
        desc[3..7].copy_from_slice(&0x10005u32.to_le_bytes());
        desc[7..11].copy_from_slice(&416u32.to_le_bytes());
        desc[11] = 80;
        desc[15] = 1;
        desc[19..26].copy_from_slice(&[5, 0, 1, 0, 1, 0, 0x20]);
        desc[35..].copy_from_slice(&[4, 3, 2, 5]);
        let query = texture_descriptor(desc, 5)?;
        assert_eq!(query.swizzle, [4, 3, 2, 5]);
        assert_eq!(
            (query.width, query.height, query.storage, query.usage),
            (416, 80, 2, 0x10005)
        );
        assert_eq!(texture_levels(7, &record, 5)?, query);
        assert!(texture_levels(7, &record, 1).is_err());
        record[16 + 21] = 4;
        assert!(texture_levels(7, &record, 5).is_err());
        Ok(())
    }
}
