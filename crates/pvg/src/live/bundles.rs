//! CPU-authored Metal indirect render commands. A command can carry its
//! own pipeline. Expand it before binding resolution, so guest tables and
//! GPU pointers go through exactly the same checks as ordinary draws.
use super::{
    Task,
    ram::{Ram, page, wide, word},
};
use crate::abi::{
    Op, Segment,
    render::{Cmd, Stage},
};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Bundle {
    base: u64,
    count: u32,
    types: u32,
    flags: u16,
    vertex: u8,
    fragment: u8,
    kind: usize,
    barrier: usize,
    pipeline: usize,
    bindings: [usize; 2],
    arguments: usize,
    stride: usize,
}

impl Bundle {
    pub(super) fn parse(d: &[u8]) -> Result<Self> {
        ensure!(
            d.len() == 100 && word(d, 12)? == 54,
            "invalid indirect command buffer descriptor"
        );
        let spec = Self {
            base: page(word(d, 8)?),
            count: word(d, 92)?,
            types: word(d, 20)?,
            vertex: d[24],
            fragment: d[25],
            flags: u16::from_le_bytes([d[34], d[35]]),
            kind: word(d, 40)? as u16 as usize,
            barrier: (word(d, 40)? >> 16) as usize,
            pipeline: word(d, 48)? as usize,
            bindings: [word(d, 52)? as usize, word(d, 56)? as usize],
            arguments: word(d, 84)? as usize,
            stride: word(d, 88)? as usize,
        };
        ensure!(
            spec.count > 0
                && spec.stride >= 4
                && spec.stride as u64 * u64::from(spec.count) <= wide(d, 0)?
                && spec.types != 0
                && spec.types & !3 == 0
                && spec.vertex <= 31
                && spec.fragment <= 31
                && spec.flags & 12 == 0,
            "unsupported indirect descriptor {spec:?}, length {}",
            wide(d, 0)?
        );
        Ok(spec)
    }

    fn records(&self, first: u32, count: u32) -> Result<(u64, u64)> {
        ensure!(
            first.checked_add(count).is_some_and(|n| n <= self.count),
            "indirect range outside buffer"
        );
        let stride = self.stride as u64;
        let start = self
            .base
            .checked_add(u64::from(first) * stride)
            .context("indirect offset overflow")?;
        Ok((start, u64::from(count) * stride))
    }

    fn draw(&self, record: &[u8], ty: u32) -> Result<Cmd> {
        let a = record
            .get(self.arguments..)
            .context("bad indirect draw offset")?;
        let packed = word(a, 0)?;
        let primitive = packed & 65535;
        ensure!(
            primitive <= 4 && ty & self.types == ty,
            "invalid indirect primitive or command"
        );
        let u32_at = |i| Ok::<_, anyhow::Error>(u32::try_from(wide(a, i)?)?);
        match ty {
            1 => Ok(Cmd::Draw {
                primitive,
                start: u32_at(2)?,
                count: u32_at(10)?,
                instances: u32_at(18)?,
                base_instance: u32_at(26)?,
            }),
            2 => {
                let index_type = packed >> 16;
                let id = word(a, 4)?;
                let offset = wide(a, 24)?;
                ensure!(
                    index_type <= 1
                        && !matches!(id, 0 | u32::MAX)
                        && offset.is_multiple_of(2 << index_type),
                    "invalid indirect index buffer {id}"
                );
                Ok(Cmd::Indexed {
                    primitive,
                    id,
                    offset,
                    wide: index_type == 1,
                    count: u32_at(8)?,
                    instances: u32_at(32)?,
                    base_vertex: (wide(a, 40)? as i64).try_into()?,
                    base_instance: u32_at(48)?,
                })
            }
            _ => bail!("invalid indirect command {ty}"),
        }
    }

    fn emit(&self, bytes: &[u8], pipeline: Option<u32>, out: &mut Vec<Op>) -> Result<()> {
        let mut bound = BTreeMap::new();
        let mut current = pipeline;
        ensure!(
            bytes.len().is_multiple_of(self.stride),
            "short indirect command"
        );
        for record in bytes.chunks_exact(self.stride) {
            let ty = word(record, self.kind)?;
            if ty == 0 {
                continue;
            }
            if self.flags & 1 == 0 {
                let id = word(record, self.pipeline)?;
                ensure!(id != 0, "missing indirect pipeline");
                if current != Some(id) {
                    out.push(Op::Pipeline(id));
                    current = Some(id);
                }
            }
            ensure!(current.is_some(), "indirect draw without a pipeline");
            if self.flags & 2 == 0 {
                for (i, (stage, n)) in [
                    (Stage::Vertex, self.vertex),
                    (Stage::Fragment, self.fragment),
                ]
                .into_iter()
                .enumerate()
                {
                    for slot in 0..u32::from(n) {
                        let at = self.bindings[i] + 20 * slot as usize;
                        let id = word(record, at)?;
                        let offset = if id == 0 { 0 } else { wide(record, at + 12)? };
                        ensure!(id != u32::MAX, "indirect buffer by address");
                        if bound.insert((stage, slot), (id, offset)) != Some((id, offset)) {
                            out.push(Op::Render(Cmd::Buffer {
                                stage,
                                slot,
                                id,
                                offset,
                            }));
                        }
                    }
                }
            }
            if word(record, self.barrier)? != 0 {
                out.push(Op::Render(Cmd::Barrier));
            }
            out.push(Op::Render(self.draw(record, ty)?));
            ensure!(out.len() <= 1 << 20, "oversized indirect expansion");
        }
        Ok(())
    }
}

impl Task {
    /// A blit between CPU-encoded ICBs copies whole command records. Like
    /// execution, only use host-visible records with no pending GPU writes.
    pub(super) fn copy_bundles(
        &self,
        ram: &Ram,
        segment: &mut Segment,
        written: &BTreeSet<u32>,
    ) -> Result<()> {
        let mut total = 0;
        for op in &segment.ops {
            let Op::CopyCommands {
                src,
                dst,
                from,
                to,
                count,
            } = *op
            else {
                continue;
            };
            ensure!(
                !written.contains(&src) && !written.contains(&dst),
                "GPU-written indirect copy"
            );
            let a = *self.bundles.get(&src).context("missing indirect source")?;
            let b = *self
                .bundles
                .get(&dst)
                .context("missing indirect destination")?;
            ensure!(
                Bundle {
                    base: b.base,
                    count: b.count,
                    ..a
                } == b,
                "incompatible indirect command layouts {a:?} {b:?}"
            );
            let (start, len) = a.records(from, count)?;
            let (out, _) = b.records(to, count)?;
            total += len;
            ensure!(total <= 32 << 20, "oversized indirect copy");
            let copy = self.read_checked(ram, start, len, written)?;
            self.write_checked(ram, out, &copy, written)?;
        }
        segment
            .ops
            .retain(|op| !matches!(op, Op::CopyCommands { .. }));
        Ok(())
    }

    pub(super) fn expand_bundles(
        &self,
        ram: &Ram,
        segment: &mut Segment,
        written: &BTreeSet<u32>,
    ) -> Result<()> {
        if !segment
            .ops
            .iter()
            .any(|op| matches!(op, Op::Render(Cmd::Execute { .. })))
        {
            return Ok(());
        }
        let mut pipeline = None;
        let mut slots = BTreeMap::new();
        let mut total = 0;
        let mut result = Vec::new();
        for op in std::mem::take(&mut segment.ops) {
            match op {
                Op::Pipeline(id) => pipeline = Some(id),
                Op::Render(Cmd::Buffer {
                    stage,
                    slot,
                    id,
                    offset,
                }) => {
                    slots.insert((stage, slot), (id, offset));
                }
                Op::Render(Cmd::Offset {
                    stage,
                    slot,
                    offset,
                }) => {
                    slots
                        .get_mut(&(stage, slot))
                        .context("offset before binding")?
                        .1 = offset;
                }
                Op::Render(Cmd::Execute { id, first, count }) => {
                    ensure!(!written.contains(&id), "GPU-written command buffer {id}");
                    let b = self
                        .bundles
                        .get(&id)
                        .context("missing indirect command buffer")?;
                    let (start, len) = b.records(first, count)?;
                    total += len;
                    ensure!(total <= 32 << 20, "oversized indirect command buffers");
                    if len == 0 {
                        continue;
                    }
                    let bytes = self.read_checked(ram, start, len, written)?;
                    b.emit(&bytes, pipeline, &mut result)
                        .with_context(|| format!("indirect commands {id}"))?;
                    // An execution leaves the parent encoder's state unchanged.
                    if b.flags & 1 == 0
                        && let Some(id) = pipeline
                    {
                        result.push(Op::Pipeline(id));
                    }
                    if b.flags & 2 == 0 {
                        for (stage, n) in [(Stage::Vertex, b.vertex), (Stage::Fragment, b.fragment)]
                        {
                            for slot in 0..u32::from(n) {
                                let (id, offset) =
                                    slots.get(&(stage, slot)).copied().unwrap_or_default();
                                result.push(Op::Render(Cmd::Buffer {
                                    stage,
                                    slot,
                                    id,
                                    offset,
                                }));
                            }
                        }
                    }
                    continue;
                }
                _ => {}
            }
            result.push(op);
        }
        segment.ops = result;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn typed_draws_and_guest_ranges() -> Result<()> {
        let mut descriptor = [0; 100];
        let put =
            |data: &mut [u8], at: usize, n: u32| data[at..at + 4].copy_from_slice(&n.to_le_bytes());
        for (at, n) in [
            (0, 256),
            (8, 1),
            (12, 54),
            (20, 3),
            (24, 1),
            (40, 4 << 16),
            (48, 8),
            (52, 12),
            (84, 32),
            (88, 128),
            (92, 2),
        ] {
            put(&mut descriptor, at, n);
        }
        let b = Bundle::parse(&descriptor)?;
        assert_eq!(b.records(1, 1)?, (page(1) + 128, 128));
        assert!(b.records(1, 2).is_err());
        assert!(b.records(u32::MAX, 1).is_err());
        let mut cmd = [0; 128];
        for (at, n) in [
            (0, 2),
            (8, 77),
            (12, 123),
            (24, 16),
            (32, 65539),
            (36, 88),
            (40, 12),
            (56, 4),
            (64, 1),
        ] {
            put(&mut cmd, at, n);
        }
        let mut ops = vec![];
        b.emit(&cmd, None, &mut ops)?;
        assert_eq!(ops[0], Op::Pipeline(77));
        assert_eq!(
            ops[1],
            Op::Render(Cmd::Buffer {
                stage: Stage::Vertex,
                slot: 0,
                id: 123,
                offset: 16
            })
        );
        assert!(matches!(
            ops[2],
            Op::Render(Cmd::Indexed {
                id: 88,
                count: 12,
                wide: true,
                ..
            })
        ));
        assert!(b.emit(&cmd[..30], None, &mut ops).is_err());
        put(&mut cmd, 56, 2);
        assert!(b.emit(&cmd, None, &mut ops).is_err());
        put(&mut descriptor, 88, 0);
        assert!(Bundle::parse(&descriptor).is_err());
        Ok(())
    }
}
