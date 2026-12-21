//! WebKit declares resources independently of the pipeline and buffer
//! bindings. Resolve at the draw/dispatch, when all three are known.
use super::{
    Task,
    ram::{Ram, page, wide, word},
};
use crate::{
    abi::{
        Encoder, Op, Segment,
        render::{Cmd, Stage},
    },
    gpu::arguments::{Kind, Resource, Table},
};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};

impl Task {
    pub(super) fn needs_resolution(&self, segment: &Segment) -> bool {
        let render = match segment.encoder {
            Encoder::Render { .. } => true,
            Encoder::Compute => false,
            Encoder::Blit => return false,
        };
        // A guest can bind a table before querying a handle, or retain its
        // bytes after deleting the last referenced object. Check the shader
        // even when there is no residency declaration or live handle.
        !self.addresses.is_empty()
            || !self.texture_handles.is_empty()
            || segment.ops.iter().any(|op| match op {
                Op::UseResources { .. } | Op::Render(Cmd::Execute { .. }) => true,
                Op::Pipeline(id) => self.gpu.may_use_tables(*id, render),
                _ => false,
            })
    }
}

#[derive(Clone, Copy, Debug)]
struct Range {
    id: u32,
    base: u64,
    len: u64,
}
#[derive(Default)]
struct Declared {
    buffers: BTreeMap<u64, Range>,
    textures: BTreeMap<u64, u64>,
}

impl Declared {
    fn buffer(&mut self, guest: u64, range: Range) -> Result<()> {
        ensure!(
            guest != 0 && range.base != 0 && range.len > 0,
            "invalid indirect buffer"
        );
        let end = guest
            .checked_add(range.len)
            .context("buffer address overflow")?;
        if let Some((&other, old)) = self.buffers.range(..end).next_back() {
            ensure!(
                old.id == range.id || other + old.len <= guest,
                "ambiguous indirect buffers {} and {}",
                old.id,
                range.id
            );
        }
        self.buffers.insert(guest, range);
        Ok(())
    }

    fn translate(&self, address: u64, extent: Option<(u64, u64)>) -> Result<u64> {
        let (&guest, r) = self
            .buffers
            .range(..=address)
            .next_back()
            .context("no declared buffer at address")?;
        let offset = address - guest;
        ensure!(
            offset < r.len,
            "pointer beyond declared buffer {} of {} bytes",
            r.id,
            r.len
        );
        let current = r
            .base
            .checked_add(offset)
            .context("reimport address overflow")?;
        if let Some((size, align)) =
            extent.filter(|&(size, align)| size != 0 && align.is_power_of_two())
        {
            ensure!(
                address.is_multiple_of(align)
                    && current.is_multiple_of(align)
                    && size <= r.len - offset,
                "buffer {} at {offset} of {} needs {size} bytes aligned to {align}",
                r.id,
                r.len
            );
        } else {
            ensure!(
                offset == 0,
                "unknown extent at offset {offset} in buffer {}",
                r.id
            );
        }
        Ok(current)
    }

    fn validate(
        &self,
        layout: &Table,
        bytes: &mut [u8],
        sampler: impl Fn(u64) -> bool,
    ) -> Result<()> {
        for &(offset, kind) in &layout.fields {
            let value = wide(bytes, offset)?;
            match kind {
                Kind::Buffer(extent) => {
                    let pointer = self
                        .translate(value, extent)
                        .with_context(|| format!("buffer at +{offset}, null={}", value == 0))?;
                    bytes[offset..offset + 8].copy_from_slice(&pointer.to_le_bytes());
                }
                Kind::Texture => {
                    let current = self.textures.get(&value).with_context(|| {
                        format!("undeclared texture {} at +{offset}", value as u32)
                    })?;
                    bytes[offset..offset + 8].copy_from_slice(&current.to_le_bytes());
                }
                Kind::Sampler => ensure!(sampler(value), "unknown sampler at +{offset}"),
            }
        }
        Ok(())
    }
}

type Plane = (u64, u32, crate::abi::Texture2D);

fn video_pair([a, b]: [Plane; 2], [x, y]: [Plane; 2]) -> Option<[usize; 2]> {
    if a.0 != b.0 || x.0 != y.0 {
        return None;
    }
    let [luma, chroma] = if a.1 == 0 { [a, b] } else { [b, a] };
    if luma.1 != 0
        || chroma.1 != 1
        || luma.2.format != 10
        || chroma.2.format != 30
        || luma.2.width.div_ceil(2) != chroma.2.width
        || luma.2.height.div_ceil(2) != chroma.2.height
        || (luma.2.usage | chroma.2.usage) & !1 != 0
    {
        return None;
    }
    let same = |p: Plane, q: Plane| p.1 == q.1 && p.2 == q.2;
    if same(a, x) && same(b, y) {
        Some([0, 1])
    } else if same(a, y) && same(b, x) {
        Some([1, 0])
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug)]
struct Binding {
    stage: Option<Stage>,
    slot: u32,
    id: u32,
    offset: u64,
}
impl Binding {
    fn direct(self) -> Op {
        let Self {
            stage,
            slot,
            id,
            offset,
        } = self;
        if let Some(stage) = stage {
            Op::Render(Cmd::Buffer {
                stage,
                slot,
                id,
                offset,
            })
        } else {
            Op::Buffer { slot, id, offset }
        }
    }
}

impl Task {
    fn snapshot(
        &self,
        ram: &Ram,
        b: Binding,
        layout: &Table,
        written: &BTreeSet<u32>,
    ) -> Result<Vec<u8>> {
        let (kind, record) = self.object(ram, b.id)?;
        let size = wide(&record, 0)?;
        ensure!(
            matches!(kind, 1 | 19)
                && b.offset.is_multiple_of(layout.align)
                && b.offset
                    .checked_add(layout.len)
                    .is_some_and(|end| end <= size),
            "invalid argument range"
        );
        let start = page(word(&record, 8)?);
        self.read_checked(
            ram,
            start
                .checked_add(b.offset)
                .context("argument address overflow")?,
            layout.len,
            written,
        )
    }

    fn plane(&self, ram: &Ram, handle: u64) -> Option<Plane> {
        let id = handle as u32;
        if self.texture_handles.get(&id) != Some(&handle) {
            return None;
        }
        let (kind, record) = self.object(ram, id).ok()?;
        if kind != 11 {
            return None;
        }
        Some((
            wide(&record, 0).ok()?,
            word(&record, 60).ok()?,
            super::submit::texture(id, &record[8..]).ok()?,
        ))
    }

    // With a reused external-texture bind group the CPU table can already
    // refer to another video frame. Only the pair declared on this draw is
    // resident. Require matching luma and chroma planes from a single surface
    // on both sides and preserve the order of the shader's texture fields.
    fn video_planes(
        &self,
        ram: &Ram,
        resources: &Declared,
        layout: &Table,
        bytes: &mut [u8],
    ) -> Result<()> {
        let mut fields = layout
            .fields
            .iter()
            .filter_map(|&(offset, kind)| matches!(kind, Kind::Texture).then_some(offset));
        let (Some(a), Some(b), None) = (fields.next(), fields.next(), fields.next()) else {
            return Ok(());
        };
        let handles = [wide(bytes, a)?, wide(bytes, b)?];
        if handles.iter().all(|h| resources.textures.contains_key(h)) {
            return Ok(());
        }
        let [Some(left), Some(right)] = handles.map(|h| self.plane(ram, h)) else {
            return Ok(());
        };
        let mut keys = resources.textures.keys().copied();
        let (Some(x), Some(y)) = (keys.next(), keys.next()) else {
            return Ok(());
        };
        let [Some(first), Some(second)] = [x, y].map(|h| self.plane(ram, h)) else {
            return Ok(());
        };
        if let Some([p, q]) = video_pair([left, right], [first, second]) {
            bytes[a..a + 8].copy_from_slice(&[x, y][p].to_le_bytes());
            bytes[b..b + 8].copy_from_slice(&[x, y][q].to_le_bytes());
        }
        Ok(())
    }

    pub(super) fn resolve_arguments(
        &self,
        ram: &Ram,
        segment: &mut Segment,
        written: &BTreeSet<u32>,
    ) -> Result<()> {
        let mut total = 0;
        let mut declared = BTreeMap::<Option<Stage>, Declared>::new();
        let render = matches!(segment.encoder, Encoder::Render { .. });
        resolve(&mut segment.ops, render, |event| match event {
            Event::Use(stage, id) => {
                let resources = declared.entry(stage).or_default();
                match self
                    .gpu
                    .indirect_resource(id)
                    .with_context(|| format!("declared {id} at {stage:?}"))?
                {
                    Resource::Texture(handle) => {
                        if let Some(&guest) = self.texture_handles.get(&id) {
                            ensure!(handle != 0, "invalid texture handle");
                            resources.textures.insert(guest, handle);
                        }
                    }
                    Resource::Buffer { base, len } => {
                        if let Some(&guest) = self.addresses.get(&id) {
                            resources.buffer(guest, Range { id, base, len })?;
                        }
                    }
                }
                Ok(None)
            }
            Event::Bind(pipeline, b) => {
                let Some(layout) = self.gpu.argument_table(pipeline, b.stage, b.slot)? else {
                    return Ok(None);
                };
                ensure!(
                    !written.contains(&b.id),
                    "GPU-written argument buffer {}",
                    b.id
                );
                total += layout.len;
                ensure!(total <= 32 << 20, "large argument snapshot");
                let mut bytes = self.snapshot(ram, b, &layout, written)?;
                let resources = declared.entry(b.stage).or_default();
                if b.stage == Some(Stage::Fragment) && resources.textures.len() == 2 {
                    self.video_planes(ram, resources, &layout, &mut bytes)?;
                }
                resources.validate(&layout, &mut bytes, |handle| self.gpu.has_sampler(handle))?;
                Ok(Some(bytes.into_boxed_slice()))
            }
        })
    }
}

#[derive(Debug)]
enum Event {
    Use(Option<Stage>, u32),
    Bind(u32, Binding),
}

// Materialize only changed slots. A pipeline change can turn a plain
// binding into a table, or back again. Offset setters always refer to the
// original guest buffer, never the runtime's inline copy.
fn resolve(
    ops: &mut Vec<Op>,
    render: bool,
    mut visit: impl FnMut(Event) -> Result<Option<Box<[u8]>>>,
) -> Result<()> {
    let mut pipeline = None;
    let mut bindings = BTreeMap::<(Option<Stage>, u32), (Binding, bool)>::new();
    let mut output = Vec::with_capacity(ops.len());
    for op in std::mem::take(ops) {
        match op {
            Op::Pipeline(id) => {
                if pipeline.replace(id) != Some(id) {
                    for (_, dirty) in bindings.values_mut() {
                        *dirty = true;
                    }
                }
            }
            Op::UseResources {
                ref ids, stages, ..
            } => {
                for &id in ids.iter() {
                    match stages.or(render.then_some(3)) {
                        None => {
                            visit(Event::Use(None, id))?;
                        }
                        Some(mask) => {
                            if mask & 1 != 0 {
                                visit(Event::Use(Some(Stage::Vertex), id))?;
                            }
                            if mask & 2 != 0 {
                                visit(Event::Use(Some(Stage::Fragment), id))?;
                            }
                        }
                    }
                }
            }
            Op::Buffer { slot, id, offset }
            | Op::Render(Cmd::Buffer {
                slot, id, offset, ..
            }) => {
                let stage = match op {
                    Op::Render(Cmd::Buffer { stage, .. }) => Some(stage),
                    _ => None,
                };
                bindings.insert(
                    (stage, slot),
                    (
                        Binding {
                            stage,
                            slot,
                            id,
                            offset,
                        },
                        true,
                    ),
                );
                continue;
            }
            Op::BufferOffset { slot, offset } | Op::Render(Cmd::Offset { slot, offset, .. }) => {
                let stage = match op {
                    Op::Render(Cmd::Offset { stage, .. }) => Some(stage),
                    _ => None,
                };
                let (b, dirty) = bindings
                    .get_mut(&(stage, slot))
                    .context("offset before binding")?;
                ensure!(b.id != 0, "offset of nil buffer");
                b.offset = offset;
                *dirty = true;
                continue;
            }
            Op::Render(Cmd::Draw { .. } | Cmd::Indexed { .. } | Cmd::IndirectDraw { .. })
            | Op::Dispatch { .. }
            | Op::DispatchIndirect { .. }
            | Op::Threads(..) => {
                let pipeline = pipeline.context("missing pipeline for indirect access")?;
                for (binding, dirty) in bindings.values_mut() {
                    if !*dirty {
                        continue;
                    }
                    let b = *binding;
                    let snapshot = visit(Event::Bind(pipeline, b))
                        .with_context(|| format!("pipeline {pipeline} {b:?}"))?;
                    output.push(match snapshot {
                        Some(bytes) => Op::Arguments {
                            stage: b.stage,
                            slot: b.slot,
                            bytes,
                        },
                        None => b.direct(),
                    });
                    *dirty = false;
                }
            }
            _ => {}
        }
        output.push(op);
    }
    *ops = output;
    Ok(())
}

// Exercise the same gate as live submission and lookahead. The fixture has
// a nested table, which has to be rejected before recording any GPU command.
pub(crate) fn check_tables(probe: &[u8], plain: &[u8]) -> Result<()> {
    use super::ram::PAGE;
    use crate::{gpu::Gpu, memory};
    let ram = Ram::new(memory::ram(3 * PAGE as usize)?, page(1), 3 * PAGE, 0)?;
    ram.put(page(1), 2)?;
    ram.put(page(1) + 4, 1)?;
    let mut task = Task::new(Gpu::new()?, &ram, 1, PAGE)?;
    task.gpu.pipeline(1, plain)?;
    task.gpu.pipeline(2, probe)?;
    let mut segment = Segment {
        encoder: Encoder::Compute,
        ops: vec![
            Op::Buffer {
                slot: 0,
                id: 3,
                offset: 0,
            },
            Op::Pipeline(1),
            Op::Dispatch {
                groups: [1; 3],
                threads: [1; 3],
            },
        ],
    };
    ensure!(
        !task.needs_resolution(&segment),
        "ordinary buffer took the table path"
    );
    // Reuse the existing binding under another pipeline without useResources.
    segment.ops.push(Op::Pipeline(2));
    segment.ops.push(Op::Dispatch {
        groups: [1; 3],
        threads: [1; 3],
    });
    ensure!(task.needs_resolution(&segment), "skipped unannounced table");
    task.gpu.import(
        ram.view(&[page(3)])?,
        &[memory::BufferRange {
            id: 4,
            offset: 0,
            size: PAGE,
        }],
    )?;
    task.guest_buffer_address(4)?;
    task.delete(4);
    ensure!(
        task.addresses.is_empty() && task.needs_resolution(&segment),
        "table check followed the lifetime of the last queried handle"
    );
    let error = task
        .resolve_arguments(&ram, &mut segment, &BTreeSet::new())
        .err()
        .context("nested argument buffer accepted")?;
    ensure!(
        error
            .root_cause()
            .to_string()
            .contains("unsupported compound argument"),
        "unexpected argument error: {error:#}"
    );
    println!("verified argument table checks before handle queries and after deletion");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_ranges_and_reimports_are_checked() -> Result<()> {
        let mut d = Declared::default();
        let range = Range {
            id: 5,
            base: 32768,
            len: 288,
        };
        d.buffer(65536, range)?;
        d.buffer(65536, range)?;
        assert!(d.buffer(65536 + 16, Range { id: 6, ..range }).is_err());
        assert!(d.buffer(u64::MAX, range).is_err());
        let extent = Some((32, 16));
        assert_eq!(d.translate(65536 + 256, extent)?, 32768 + 256);
        for address in [0, 65520, 65537, 65536 + 272, 65536 + 288, u64::MAX] {
            assert!(d.translate(address, extent).is_err());
        }
        assert!(d.translate(65536 + 16, None).is_err());
        assert_eq!(d.translate(65536, None)?, 32768);
        Ok(())
    }

    #[test]
    fn video_pair_requires_two_matching_planes_from_one_frame() {
        let luma = crate::abi::Texture2D {
            samples: 1,
            width: 1280,
            height: 720,
            format: 10,
            usage: 1,
            storage: 1,
            swizzle: [2, 3, 4, 5],
        };
        let chroma = crate::abi::Texture2D {
            width: 640,
            height: 360,
            format: 30,
            ..luma
        };
        let old = [(12, 0, luma), (12, 1, chroma)];
        let new = [(51, 0, luma), (51, 1, chroma)];
        assert_eq!(video_pair(old, new), Some([0, 1]));
        assert_eq!(video_pair(old, [new[1], new[0]]), Some([1, 0]));
        assert_eq!(video_pair(old, [new[0], old[1]]), None);
        assert_eq!(video_pair([old[0], new[1]], new), None);
        assert_eq!(video_pair(old, [new[1], new[1]]), None);
        assert_eq!(
            video_pair(
                old,
                [
                    new[0],
                    (
                        51,
                        1,
                        crate::abi::Texture2D {
                            height: 361,
                            ..chroma
                        }
                    )
                ]
            ),
            None
        );
    }

    #[test]
    fn validate_compound_table_and_preserve_constants() -> Result<()> {
        let mut d = Declared::default();
        d.buffer(
            128,
            Range {
                id: 3,
                base: 256,
                len: 48,
            },
        )?;
        d.textures.insert(9, 13);
        let layout = Table {
            len: 32,
            align: 8,
            fields: vec![
                (0, Kind::Buffer(Some((32, 16)))),
                (8, Kind::Texture),
                (16, Kind::Sampler),
            ],
        };
        let pack = |words: [u64; 4]| {
            words
                .into_iter()
                .flat_map(u64::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let mut bytes = pack([144, 9, 7, 99]);
        d.validate(&layout, &mut bytes, |s| s == 7)?;
        assert_eq!(bytes, pack([272, 13, 7, 99]));
        for bad in [[0, 9, 7, 99], [128, 8, 7, 99], [128, 9, 8, 99]] {
            assert!(d.validate(&layout, &mut pack(bad), |s| s == 7).is_err());
        }
        Ok(())
    }

    #[test]
    fn snapshots_follow_offsets_and_pipeline_changes() -> Result<()> {
        let stage = Stage::Vertex;
        let draw = || {
            Op::Render(Cmd::Draw {
                primitive: 3,
                start: 0,
                count: 3,
                instances: 1,
                base_instance: 0,
            })
        };
        let mut ops = vec![
            Op::UseResources {
                ids: Box::new([5]),
                usage: 1,
                stages: Some(1),
            },
            Op::Render(Cmd::Buffer {
                stage,
                slot: 23,
                id: 4,
                offset: 0,
            }),
            Op::Pipeline(3),
            draw(),
            draw(),
            Op::Render(Cmd::Offset {
                stage,
                slot: 23,
                offset: 256,
            }),
            draw(),
            Op::Pipeline(6),
            draw(),
        ];
        let mut reads = vec![];
        let mut declarations = vec![];
        resolve(&mut ops, true, |event| {
            if let Event::Use(stage, id) = event {
                declarations.push((stage, id));
            }
            if let Event::Bind(p, b) = event {
                reads.push((p, b.stage, b.slot, b.id, b.offset));
                if p == 3 {
                    return Ok(Some(Box::new([1; 8])));
                }
            }
            Ok(None)
        })?;
        assert_eq!(declarations, [(Some(stage), 5)]);
        assert_eq!(
            reads,
            [
                (3, Some(stage), 23, 4, 0),
                (3, Some(stage), 23, 4, 256),
                (6, Some(stage), 23, 4, 256)
            ]
        );
        assert_eq!(
            ops.iter()
                .filter(|op| matches!(op, Op::Arguments { .. }))
                .count(),
            2
        );
        assert_eq!(
            ops[ops.len() - 2],
            Op::Render(Cmd::Buffer {
                stage,
                slot: 23,
                id: 4,
                offset: 256
            })
        );
        Ok(())
    }

    #[test]
    fn invalid_compute_bindings_abort_resolution() {
        for mut ops in [
            vec![Op::BufferOffset { slot: 0, offset: 1 }],
            vec![Op::Threads([1; 3], [1; 3])],
            vec![
                Op::Buffer {
                    slot: 0,
                    id: 4,
                    offset: 0,
                },
                Op::Pipeline(8),
                Op::Dispatch {
                    groups: [1; 3],
                    threads: [1; 3],
                },
            ],
        ] {
            assert!(resolve(&mut ops, false, |_| anyhow::bail!("undeclared resource")).is_err());
        }
    }
}
