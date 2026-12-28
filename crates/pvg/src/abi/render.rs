//! Render passes. Attachment commands form a
//! prefix so decoding into the same operation vector needs no other storage.
use super::{Encoder, Op, Reader};
use anyhow::{Context, Result, bail, ensure};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Load {
    Discard,
    Preserve,
    Clear([f64; 4]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Vertex,
    Fragment,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cmd {
    Depth {
        id: u32,
        load: u16,
        store: bool,
        clear: f64,
    },
    Stencil {
        id: u32,
        load: u16,
        store: bool,
        clear: u32,
    },
    Tests(u32),
    RasterSamples(u32),
    VisibilityBuffer(u32),
    Visibility {
        mode: u32,
        offset: u64,
    },
    Execute {
        id: u32,
        first: u32,
        count: u32,
    },
    IndirectDraw {
        primitive: u32,
        id: u32,
        offset: u64,
        index: Option<(u32, u64, bool)>,
    },
    Barrier,
    BlendColor([f32; 4]),
    Cull(u32),
    DepthBias(f32, f32, f32),
    DepthClip(u32),
    TriangleFill(u32),
    Winding(u32),
    Reference(u32, u32),
    Color {
        slot: usize,
        location: [u16; 3],
        id: u32,
        load: Load,
        store: bool,
        resolve: Option<u32>,
    },
    Viewport([f64; 6]),
    Viewports(Box<[[f64; 6]]>),
    Scissor([u64; 4]),
    Scissors(Box<[[u64; 4]]>),
    Buffer {
        stage: Stage,
        slot: u32,
        id: u32,
        offset: u64,
    },
    Offset {
        stage: Stage,
        slot: u32,
        offset: u64,
    },
    Texture {
        stage: Stage,
        slot: u32,
        id: u32,
    },
    Sampler {
        stage: Stage,
        slot: u32,
        id: u32,
        lod: Option<(f32, f32)>,
    },
    Draw {
        primitive: u32,
        start: u32,
        count: u32,
        instances: u32,
        base_instance: u32,
    },
    Indexed {
        base_vertex: i32,
        base_instance: u32,
        instances: u32,
        primitive: u32,
        id: u32,
        offset: u64,
        count: u32,
        wide: bool,
    },
}

impl Reader<'_> {
    fn target(&mut self) -> Result<(Option<u32>, [u16; 3])> {
        let resolve = self.word()?;
        let location = [self.half()?, self.half()?, self.half()?];
        ensure!(location[0] < 15, "invalid attachment mip");
        // WebKit uses sentinel coordinates when there is no resolve target.
        let coords = self.take(6)?;
        ensure!(resolve == 0 || coords == [0; 6], "layered resolve target");
        Ok(((resolve != 0).then_some(resolve), location))
    }

    fn half(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn scissor(&mut self) -> Result<[u64; 4]> {
        Ok([self.wide()?, self.wide()?, self.wide()?, self.wide()?])
    }

    fn floats<const N: usize>(&mut self) -> Result<[f64; N]> {
        let mut values = [0.; N];
        for v in &mut values {
            *v = f64::from_bits(self.wide()?);
            ensure!(v.is_finite(), "non-finite render state");
        }
        Ok(values)
    }
}

pub(super) fn pass(input: &mut Reader<'_>, ops: &mut Vec<Op>) -> Result<Encoder> {
    let mut samples = None;
    let (code, mut r) = loop {
        let (code, mut r) = input.record()?;
        if code != 0x1e {
            break (code, r);
        }
        let n = r.word()?;
        ensure!(
            matches!(n, 1 | 2 | 4) && r.0.is_empty(),
            "bad raster sample count {n}"
        );
        samples = Some(n);
    };
    ensure!(
        code == 0x1a && r.0.len() == 584,
        "expected render pass descriptor, got {code:#x} ({} bytes)",
        r.0.len()
    );
    let before_attachments = ops.len();
    for len in [40, 36] {
        let mut a = Reader(r.take(len)?);
        let id = a.word()?;
        if id == 0 {
            continue;
        }
        ensure!(
            a.target()? == (None, [0; 3]),
            "unsupported depth or stencil resolve"
        );
        let (load, store) = (a.half()?, a.half()?);
        ensure!(
            load <= 2 && store <= 1 && a.half()? == 0,
            "unsupported depth or stencil actions"
        );
        let store = store == 1;
        a.take(2)?;
        let cmd = if len == 40 {
            Cmd::Depth {
                id,
                load,
                store,
                clear: a.floats::<1>()?[0],
            }
        } else {
            Cmd::Stencil {
                id,
                load,
                store,
                clear: a.word()?,
            }
        };
        ops.push(Op::Render(cmd));
    }
    for slot in 0..8 {
        let mut a = Reader(r.take(60)?);
        let id = a.word()?;
        if id == 0 {
            continue;
        }
        let (resolve, location) = a.target()?;
        let (action, store) = (a.half()?, a.half()?);
        ensure!(
            store <= 3
                && (store >= 2) == resolve.is_some()
                && resolve != Some(id)
                && a.half()? == 0,
            "invalid color store action or resolve target"
        );
        a.take(2)?; // padding before the clear color
        let load = match action {
            0 => Load::Discard,
            1 => Load::Preserve,
            2 => Load::Clear(a.floats()?),
            _ => bail!("unsupported load action {action}"),
        };
        ops.push(Op::Render(Cmd::Color {
            slot,
            location,
            id,
            load,
            store: store & 1 != 0,
            resolve,
        }));
    }
    ensure!(ops.len() > before_attachments, "missing render target");
    let visibility = r.word()?;
    ensure!(r.wide()? <= 1, "layered render pass");
    if let Some(n) = samples {
        ops.push(Op::Render(Cmd::RasterSamples(n)));
    }
    if visibility != 0 {
        ops.push(Op::Render(Cmd::VisibilityBuffer(visibility)));
    }
    Ok(Encoder::Render {
        width: r.wide()?.try_into()?,
        height: r.wide()?.try_into()?,
    })
}

pub(super) fn command(
    code: u32,
    r: &mut Reader<'_>,
    ops: &mut Vec<Op>,
    bound: &mut bool,
) -> Result<()> {
    let mut emit = |cmd| ops.push(Op::Render(cmd));
    match code {
        0x87 | 0x89 => {
            let count = r.word()? as usize;
            let (usage, stages) = if code == 0x89 {
                let usage = u32::from(r.half()?);
                // Metal's vertex, fragment, tile, object and mesh flags.
                // The runtime orders declarations across all stages.
                let stages = r.half()?;
                ensure!(stages & !31 == 0, "unknown render stages");
                (usage, Some(stages))
            } else {
                (r.word()?, None)
            };
            ensure!((1..=7).contains(&usage), "invalid render resource usage");
            let (words, tail) = r.0.as_chunks::<4>();
            ensure!(
                tail.is_empty() && words.len() == count,
                "bad render resource count"
            );
            let ids = words.iter().copied().map(u32::from_le_bytes).collect();
            r.0 = &[];
            ops.push(Op::UseResources { ids, usage, stages });
        }
        0x84 => {
            let offset = r.wide()?;
            let mode = u32::try_from(r.wide()?)?;
            ensure!(
                mode <= 2 && offset.is_multiple_of(8),
                "bad visibility query"
            );
            emit(Cmd::Visibility { mode, offset });
        }
        0x15 => {
            let id = r.word()?;
            let first = u32::try_from(r.wide()?)?;
            let count = u32::try_from(r.wide()?)?;
            ensure!(
                id != 0 && first.checked_add(count).is_some(),
                "invalid indirect range"
            );
            emit(Cmd::Execute { id, first, count });
        }
        0x10 | 0x11 => {
            ensure!(*bound, "indirect draw before pipeline");
            let (primitive, id, offset, index) = if code == 0x10 {
                let offset = r.wide()?;
                let id = r.word()?;
                let primitive = r.half()?;
                r.half()?;
                (primitive, id, offset, None)
            } else {
                let (primitive, ty) = (r.half()?, r.half()?);
                let (indices, args) = (r.word()?, r.word()?);
                let (index_offset, arg_offset) = (r.wide()?, r.wide()?);
                ensure!(
                    indices != 0 && ty <= 1 && index_offset.is_multiple_of(2 << ty),
                    "bad indirect index buffer"
                );
                (
                    primitive,
                    args,
                    arg_offset,
                    Some((indices, index_offset, ty == 1)),
                )
            };
            ensure!(
                primitive <= 4 && id != 0 && offset.is_multiple_of(4),
                "bad indirect draw"
            );
            emit(Cmd::IndirectDraw {
                primitive: primitive.into(),
                id,
                offset,
                index,
            });
        }
        0x17 => {
            // Packed MTLBarrierScope, afterStages, beforeStages. The runtime
            // orders all render resources across stages, a stronger barrier.
            let scope = r.half()?;
            let stages = r.take(2)?;
            ensure!(
                scope & !7 == 0 && (stages[0] | stages[1]) & !31 == 0,
                "invalid render barrier"
            );
            emit(Cmd::Barrier);
        }
        0x65 => {
            let mut color = [0.; 4];
            for c in &mut color {
                *c = f32::from_bits(r.word()?);
                ensure!(c.is_finite(), "non-finite blend color");
            }
            emit(Cmd::BlendColor(color));
        }
        0x68 => emit(Cmd::Tests(r.word()?)),
        0x6b | 0x6d | 0x73 | 0x7c => {
            let mode = u32::try_from(r.wide()?)?;
            ensure!(
                mode <= if code == 0x6b { 2 } else { 1 },
                "invalid rasterizer mode"
            );
            emit(match code {
                0x6b => Cmd::Cull(mode),
                0x6d => Cmd::DepthClip(mode),
                0x73 => Cmd::Winding(mode),
                _ => Cmd::TriangleFill(mode),
            });
        }
        0x6c => {
            let mut float = || -> Result<f32> {
                let f = f32::from_bits(r.word()?);
                ensure!(f.is_finite(), "invalid depth bias");
                Ok(f)
            };
            emit(Cmd::DepthBias(float()?, float()?, float()?));
        }
        0x77 => emit(Cmd::Reference(r.word()?, r.word()?)),
        0x74 => {
            let id = r.word()?;
            ensure!(id != 0, "null pipeline");
            ops.push(Op::Pipeline(id));
            *bound = true;
        }
        // Array setters replace the whole state, including when count is
        // one. Keep that common case inline like the scalar setters.
        0x82 | 0x83 => {
            let count = if code == 0x83 { r.word()? } else { 1 };
            ensure!((1..=16).contains(&count), "bad viewport count {count}");
            if count == 1 {
                emit(Cmd::Viewport(r.floats()?));
            } else {
                let views = (0..count).map(|_| r.floats()).collect::<Result<_>>()?;
                emit(Cmd::Viewports(views));
            }
        }
        0x75 | 0x76 => {
            // Unlike setViewports, setScissorRects uses a 64-bit count.
            let count = if code == 0x76 { r.wide()? } else { 1 };
            ensure!((1..=16).contains(&count), "bad scissor count {count}");
            if count == 1 {
                emit(Cmd::Scissor(r.scissor()?));
            } else {
                let rects = (0..count).map(|_| r.scissor()).collect::<Result<_>>()?;
                emit(Cmd::Scissors(rects));
            }
        }
        0x6e | 0x7d => {
            let stage = if code == 0x7d {
                Stage::Vertex
            } else {
                Stage::Fragment
            };
            for slot in r.slots(31)? {
                emit(Cmd::Buffer {
                    stage,
                    slot,
                    id: r.word()?,
                    offset: r.wide()?,
                });
            }
        }
        0x6f | 0x7e => {
            let stage = if code == 0x7e {
                Stage::Vertex
            } else {
                Stage::Fragment
            };
            let slot = r.word()?;
            ensure!(slot < 31, "bad buffer slot");
            emit(Cmd::Offset {
                stage,
                slot,
                offset: r.wide()?,
            });
        }
        0x70 | 0x71 | 0x7f | 0x80 => {
            let stage = if matches!(code, 0x7f | 0x80) {
                Stage::Vertex
            } else {
                Stage::Fragment
            };
            for slot in r.slots(16)? {
                let id = r.word()?;
                let lod = if matches!(code, 0x71 | 0x80) {
                    let min = f32::from_bits(r.word()?);
                    let max = f32::from_bits(r.word()?);
                    ensure!(
                        min.is_finite() && max.is_finite() && min <= max,
                        "invalid LOD clamps"
                    );
                    Some((min, max))
                } else {
                    None
                };
                emit(Cmd::Sampler {
                    stage,
                    slot,
                    id,
                    lod,
                });
            }
        }
        0x72 | 0x81 => {
            let stage = if code == 0x81 {
                Stage::Vertex
            } else {
                Stage::Fragment
            };
            for slot in r.slots(128)? {
                emit(Cmd::Texture {
                    stage,
                    slot,
                    id: r.word()?,
                });
            }
        }
        0..=11 | 0x1c | 0x1d => {
            ensure!(*bound, "draw before pipeline");
            // Each form puts the primitive type in a different place.
            let draw = match code {
                0 | 2 | 4 => {
                    let mut primitive = 0;
                    if code == 0 {
                        primitive = r.half()?.into();
                        r.half()?;
                    }
                    let start = r.wide()?.try_into()?;
                    let count = r.wide()?.try_into()?;
                    let instances = if code == 0 { 1 } else { r.wide()?.try_into()? };
                    let base_instance = if code == 4 { r.wide()?.try_into()? } else { 0 };
                    if code != 0 {
                        primitive = r.half()?.into();
                        r.half()?;
                    }
                    ensure!(primitive <= 4, "unsupported primitive {primitive}");
                    Cmd::Draw {
                        primitive,
                        start,
                        count,
                        instances,
                        base_instance,
                    }
                }
                1 | 3 | 5 => {
                    let mut primitive = if code == 1 { r.word()? } else { 0 };
                    let start = r.half()?.into();
                    let count = r.half()?.into();
                    let mut base_instance = 0;
                    let instances = if code == 1 {
                        1
                    } else {
                        let n = r.half()?.into();
                        if code == 5 {
                            base_instance = r.half()?.into();
                        }
                        primitive = r.half()?.into();
                        if code == 5 {
                            r.half()?; // tail padding
                        }
                        n
                    };
                    ensure!(primitive <= 4, "unsupported primitive {primitive}");
                    Cmd::Draw {
                        primitive,
                        start,
                        count,
                        instances,
                        base_instance,
                    }
                }
                _ => {
                    let (kind, ty, id) = (r.half()?, r.half()?, r.word()?);
                    ensure!(kind <= 4, "unsupported primitive {kind}");
                    ensure!(ty <= 1, "unknown index type {ty}");
                    // Odd tags use 16-bit fields. The base-vertex forms
                    // put the byte offset before the element count.
                    let compact = code & 1 != 0;
                    let mut number = || -> Result<u64> {
                        if compact {
                            Ok(r.half()?.into())
                        } else {
                            r.wide()
                        }
                    };
                    let (a, b) = (number()?, number()?);
                    let (count, offset) = if code >= 10 { (b, a) } else { (a, b) };
                    let count = count.try_into().context("oversize index count")?;
                    ensure!(offset.is_multiple_of(2 << ty), "misaligned index buffer");
                    let instances = if code >= 8 {
                        number()?.try_into().context("oversize instance count")?
                    } else {
                        1
                    };
                    let mut base_vertex = 0;
                    let mut base_instance = 0;
                    if code >= 10 {
                        let raw = number()?;
                        // 0x0b is unsigned, 0x1d sign-extends a short.
                        let vertex = if code == 0x1d {
                            i64::from(raw as i16)
                        } else {
                            raw as i64
                        };
                        base_vertex = vertex.try_into().context("oversize base vertex")?;
                        base_instance = number()?.try_into().context("oversize base instance")?;
                    }
                    if compact && code >= 9 {
                        r.half()?;
                    }
                    Cmd::Indexed {
                        base_vertex,
                        base_instance,
                        instances,
                        primitive: kind.into(),
                        id,
                        offset,
                        count,
                        wide: ty == 1,
                    }
                }
            };
            emit(draw);
        }
        _ => bail!("unsupported render command {code:#x}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{abi::decode, check::draw::segment};

    #[test]
    fn decodes_color_and_compact_draws() -> Result<()> {
        let rect = [13, 31, 42, 40];
        let s = decode(&segment(256, 128, rect, true, false))?;
        assert_eq!(
            s.encoder,
            Encoder::Render {
                width: 256,
                height: 128
            }
        );
        assert_eq!(
            s.ops[0],
            Op::Render(Cmd::Color {
                slot: 0,
                location: [0; 3],
                id: 2,
                load: Load::Clear([0., 0., 1., 1.]),
                store: true,
                resolve: None,
            })
        );
        assert_eq!(s.ops[3], Op::Render(Cmd::Scissor(rect.map(u64::from))));
        assert_eq!(
            s.ops.last(),
            Some(&Op::Render(Cmd::Draw {
                primitive: 3,
                start: 0,
                count: 3,
                base_instance: 0,
                instances: 1
            }))
        );
        let s = decode(&segment(256, 128, rect, false, true))?;
        assert_eq!(
            s.ops.last(),
            Some(&Op::Render(Cmd::Indexed {
                base_vertex: 0,
                base_instance: 0,
                instances: 1,
                primitive: 3,
                id: 3,
                offset: 128,
                count: 3,
                wide: false
            }))
        );
        Ok(())
    }

    fn decode_command(code: u32, words: &[u32]) -> Result<Vec<Op>> {
        let bytes = words
            .iter()
            .flat_map(|n| n.to_le_bytes())
            .collect::<Vec<_>>();
        let mut ops = Vec::new();
        let mut r = Reader(&bytes);
        let mut bound = true;
        command(code, &mut r, &mut ops, &mut bound)?;
        assert!(r.0.is_empty());
        Ok(ops)
    }

    fn draw(code: u32, words: &[u32]) -> Result<Op> {
        Ok(decode_command(code, words)?.pop().unwrap())
    }

    #[test]
    fn rasterizer_state_rejects_unknown_enums_and_nan() -> Result<()> {
        assert_eq!(draw(0x73, &[1, 0])?, Op::Render(Cmd::Winding(1)));
        assert_eq!(draw(0x6b, &[2, 0])?, Op::Render(Cmd::Cull(2)));
        assert_eq!(draw(0x6d, &[0, 0])?, Op::Render(Cmd::DepthClip(0)));
        for mode in [0, 1] {
            assert_eq!(draw(0x7c, &[mode, 0])?, Op::Render(Cmd::TriangleFill(mode)));
        }
        assert!(draw(0x7c, &[2, 0]).is_err());
        assert!(draw(0x7c, &[0, 1]).is_err());
        assert!(draw(0x7c, &[1]).is_err());
        assert_eq!(
            draw(0x6c, &[0, 1f32.to_bits(), 0])?,
            Op::Render(Cmd::DepthBias(0., 1., 0.))
        );
        assert!(draw(0x73, &[2, 0]).is_err());
        assert!(draw(0x6b, &[0, 1]).is_err());
        assert!(draw(0x6c, &[0, f32::NAN.to_bits(), 0]).is_err());
        Ok(())
    }

    #[test]
    fn maps_passes_keep_the_record_boundaries_at_700_and_716() -> Result<()> {
        // The three prefixes seen on 26C62 differ only in which array
        // setters precede the second cull command. Keep the following draw.
        let pass = segment(2048, 1536, [0, 0, 2048, 1536], true, false);
        for arrays in 0..=2 {
            let mut bytes = pass[..600].to_vec();
            let mut state = vec![
                0x73u32, 16, 0, 0, 0x6b, 16, 0, 0, 0x65, 24, 0, 0, 0, 0, 0x74, 12, 9, 0x68, 12, 0,
                0x6c, 20, 0, 0, 0,
            ];
            assert_eq!(bytes.len() + 4 * state.len(), 700);
            if arrays == 2 {
                state.extend([
                    0x83, 60, 1, 0, 0, 0, 0, 0, 0x40a00000, 0, 0x40980000, 0, 0, 0, 0x3ff00000,
                ]);
            }
            if arrays >= 1 {
                state.extend([0x76, 48, 1, 0, 0, 0, 0, 0, 2048, 0, 1536, 0]);
            }
            state.extend([0x6b, 16, 0, 0, 0x7c, 16, 0, 0, 0x6d, 16, 0, 0]);
            bytes.extend(state.into_iter().flat_map(u32::to_le_bytes));
            bytes.extend_from_slice(&pass[708..]);
            let len = bytes.len() as u32;
            bytes[..4].copy_from_slice(&len.to_le_bytes());
            let ops = decode(&bytes)?.ops;
            assert_eq!(ops[8 + arrays], Op::Render(Cmd::TriangleFill(0)));
            assert_eq!(ops[9 + arrays], Op::Render(Cmd::DepthClip(0)));
            assert!(matches!(ops.last(), Some(Op::Render(Cmd::Draw { .. }))));
        }
        Ok(())
    }

    #[test]
    fn viewport_and_scissor_arrays_are_single_ordered_commands() -> Result<()> {
        let views: [[f64; 6]; 2] = [[0., 0., 32., 64., 0., 1.], [32., 0., 32., 64., 0., 1.]];
        let rects: [[u64; 4]; 2] = [[1, 2, 30, 57], [34, 3, 29, 55]];
        let mut pass = segment(64, 64, [0, 0, 64, 64], true, false);
        // Insert state between the scalar setters and the vertex binding.
        let mut state = [0x7c, 16, 1, 0, 0x83, 108, 2]
            .map(u32::to_le_bytes)
            .concat();
        state.extend(views.into_iter().flatten().flat_map(f64::to_le_bytes));
        state.extend([0x76, 80, 2, 0].into_iter().flat_map(u32::to_le_bytes));
        state.extend(rects.into_iter().flatten().flat_map(u64::to_le_bytes));
        pass.splice(708..708, state);
        let len = pass.len() as u32;
        pass[..4].copy_from_slice(&len.to_le_bytes());
        let ops = decode(&pass)?.ops;
        assert_eq!(ops[4], Op::Render(Cmd::TriangleFill(1)));
        assert_eq!(ops[5], Op::Render(Cmd::Viewports(Box::new(views))));
        assert_eq!(ops[6], Op::Render(Cmd::Scissors(Box::new(rects))));
        assert!(matches!(ops.last(), Some(Op::Render(Cmd::Draw { .. }))));
        Ok(())
    }

    #[test]
    fn raster_arrays_validate_counts_lengths_and_every_viewport() -> Result<()> {
        for (code, header, entry) in [(0x83, 1, 12), (0x76, 2, 8)] {
            let mut words = vec![0; header + entry];
            words[0] = 1;
            let scalar = if code == 0x83 {
                Cmd::Viewport([0.; 6])
            } else {
                Cmd::Scissor([0; 4])
            };
            assert_eq!(draw(code, &words)?, Op::Render(scalar));
            if code == 0x76 {
                words[1] = 1;
                assert!(draw(code, &words).is_err());
                words[1] = 0;
            }
            for count in [2, u32::MAX] {
                words[0] = count;
                assert!(draw(code, &words).is_err());
            }
            words[0] = 0;
            assert!(draw(code, &words[..header]).is_err());
            words[0] = 17;
            words.resize(header + 17 * entry, 0);
            assert!(draw(code, &words).is_err());
            words[0] = 16;
            words.resize(header + 16 * entry, 0);
            draw(code, &words)?;
            if code == 0x83 {
                *words.last_mut().unwrap() = 0x7ff8_0000;
                assert!(draw(code, &words).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn base_vertex_draws_reverse_offset_and_count_and_preserve_sign() -> Result<()> {
        let short = [3, 7, 6 << 16 | 16, 0xfffe0002, 4];
        let expected = |base_vertex| {
            Op::Render(Cmd::Indexed {
                base_vertex,
                base_instance: 4,
                instances: 2,
                primitive: 3,
                id: 7,
                offset: 16,
                count: 6,
                wide: false,
            })
        };
        assert_eq!(draw(0x1d, &short)?, expected(-2));
        assert_eq!(draw(11, &short)?, expected(65534));
        assert_eq!(
            draw(
                0x1c,
                &[3, 7, 16, 0, 6, 0, 2, 0, u32::MAX - 1, u32::MAX, 4, 0]
            )?,
            expected(-2)
        );
        Ok(())
    }

    #[test]
    fn wide_instances_and_indirect_execution_check_ranges() -> Result<()> {
        assert_eq!(
            draw(4, &[1, 0, 6, 0, 3, 0, 42, 0, 3])?,
            Op::Render(Cmd::Draw {
                primitive: 3,
                start: 1,
                count: 6,
                instances: 3,
                base_instance: 42
            })
        );
        assert!(draw(4, &[1, 1, 6, 0, 3, 0, 42, 0, 3]).is_err());
        assert_eq!(
            draw(0x15, &[7, 32, 0, 8, 0])?,
            Op::Render(Cmd::Execute {
                id: 7,
                first: 32,
                count: 8
            })
        );
        for invalid in [[0, 32, 0, 8, 0], [7, 32, 1, 8, 0], [7, u32::MAX, 0, 2, 0]] {
            assert!(draw(0x15, &invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn decodes_instanced_and_wide_index_forms() -> Result<()> {
        assert_eq!(
            draw(9, &[4, 1, 0x1000040, 0xff000004])?,
            Op::Render(Cmd::Indexed {
                base_vertex: 0,
                base_instance: 0,
                primitive: 4,
                instances: 4,
                id: 1,
                count: 64,
                offset: 256,
                wide: false
            })
        );
        assert!(draw(9, &[5, 1, 0x1000040, 4]).is_err());
        assert_eq!(
            draw(3, &[5 | (6 << 16), 2 | (3 << 16)])?,
            Op::Render(Cmd::Draw {
                primitive: 3,
                start: 5,
                count: 6,
                base_instance: 0,
                instances: 2
            })
        );
        assert_eq!(
            draw(5, &[5 | (6 << 16), 2 | (19 << 16), 3])?,
            Op::Render(Cmd::Draw {
                primitive: 3,
                start: 5,
                count: 6,
                instances: 2,
                base_instance: 19
            })
        );
        assert!(draw(5, &[0, 1]).is_err());
        assert_eq!(
            draw(6, &[0x10003, 4, 12, 0, 8, 1])?,
            Op::Render(Cmd::Indexed {
                base_vertex: 0,
                base_instance: 0,
                instances: 1,
                primitive: 3,
                id: 4,
                offset: (1 << 32) + 8,
                count: 12,
                wide: true
            })
        );
        for cmd in [
            [3, 4, 6, 1, 8, 0],
            [0x20003, 4, 6, 0, 8, 0],
            [0x10003, 4, 6, 0, 2, 0],
        ] {
            assert!(draw(6, &cmd).is_err());
        }
        Ok(())
    }

    #[test]
    fn webgl_depth_clear_ignores_only_unused_resolve_coordinates() -> Result<()> {
        let mut pass = segment(128, 64, [0, 0, 128, 64], true, false);
        pass.truncate(600);
        pass[..4].copy_from_slice(&600u32.to_le_bytes());
        pass[92..96].fill(0); // no color target
        assert!(decode(&pass).is_err());
        pass[16] = 2;
        pass[30..34].fill(0xff);
        pass[36] = 2;
        pass[38] = 1;
        pass[44..52].copy_from_slice(&1f64.to_le_bytes());
        assert_eq!(
            decode(&pass)?.ops,
            [Op::Render(Cmd::Depth {
                id: 2,
                load: 2,
                store: true,
                clear: 1.,
            })]
        );
        for at in [20, 24, 26, 28] {
            pass[at] = 1;
            assert!(decode(&pass).is_err());
            pass[at] = 0;
        }
        Ok(())
    }

    #[test]
    fn render_resource_lists_check_count_usage_and_stages() -> Result<()> {
        let mut pass = segment(128, 64, [0, 0, 128, 64], true, false);
        for words in [[0x89, 24, 2, 0x20005, 7, 3], [0x87, 24, 2, 5, 7, 3]] {
            pass.extend(words.into_iter().flat_map(u32::to_le_bytes));
        }
        let len = pass.len() as u32;
        pass[..4].copy_from_slice(&len.to_le_bytes());
        let s = decode(&pass)?;
        for (op, stages) in s.ops.iter().rev().zip([None, Some(2)]) {
            assert_eq!(
                *op,
                Op::UseResources {
                    ids: Box::new([7, 3]),
                    usage: 5,
                    stages,
                }
            );
        }
        for words in [
            [2, 0x20001, 9],
            [0, 0x20001, 9],
            [1, 0x20008, 9],
            [1, 0x200001, 9],
        ] {
            assert!(draw(0x89, &words).is_err());
        }
        assert!(draw(0x87, &[1, 0x20001, 9]).is_err());
        Ok(())
    }

    #[test]
    fn render_textures_are_stage_specific_and_allow_nil() -> Result<()> {
        for (code, stage) in [(0x72, Stage::Fragment), (0x81, Stage::Vertex)] {
            assert_eq!(
                decode_command(code, &[126, 2, 9, 0])?,
                [
                    Op::Render(Cmd::Texture {
                        stage,
                        slot: 126,
                        id: 9
                    }),
                    Op::Render(Cmd::Texture {
                        stage,
                        slot: 127,
                        id: 0
                    }),
                ]
            );
            for words in [[127, 2, 7], [u32::MAX, 1, 7], [0, 2, 7]] {
                assert!(decode_command(code, &words).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn render_sampler_clamps_are_per_binding() -> Result<()> {
        let min = 0.5f32.to_bits();
        let max = 2f32.to_bits();
        for (plain, clamped, stage) in [(0x70, 0x71, Stage::Fragment), (0x7f, 0x80, Stage::Vertex)]
        {
            let binding = |slot, id, lod| {
                Op::Render(Cmd::Sampler {
                    stage,
                    slot,
                    id,
                    lod,
                })
            };
            assert_eq!(
                decode_command(clamped, &[14, 2, 6, min, max, 5, max, max])?,
                [
                    binding(14, 6, Some((0.5, 2.))),
                    binding(15, 5, Some((2., 2.)))
                ]
            );
            assert_eq!(draw(plain, &[15, 1, 6])?, binding(15, 6, None));
            assert!(draw(plain, &[16, 1, 6]).is_err());
            assert!(draw(clamped, &[16, 1, 6, min, max]).is_err());
            assert!(draw(clamped, &[0, 1, 6, max, min]).is_err());
            assert!(draw(clamped, &[0, 1, 6, min, f32::NAN.to_bits()]).is_err());
            assert!(draw(clamped, &[0, 1, 6, min]).is_err());
        }
        Ok(())
    }

    #[test]
    fn resolve_needs_a_separate_base_level_target() -> Result<()> {
        let mut bytes = segment(64, 64, [0, 0, 64, 64], true, false);
        bytes[96] = 5;
        bytes[114] = 3;
        let pass = decode(&bytes)?;
        assert!(matches!(
            pass.ops[0],
            Op::Render(Cmd::Color {
                id: 2,
                resolve: Some(5),
                store: true,
                ..
            })
        ));
        for (index, value) in [
            (96, 0),
            (96, 2),
            (106, 1),
            (108, 1),
            (110, 1),
            (114, 1),
            (114, 4),
        ] {
            let mut bad = bytes.clone();
            bad[index] = value;
            assert!(decode(&bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn depth_and_stencil_can_share_a_texture() -> Result<()> {
        let mut pass = segment(128, 64, [0, 0, 128, 64], true, false);
        for start in [16, 56] {
            pass[start..start + 4].copy_from_slice(&7u32.to_le_bytes());
            pass[start + 20] = 2;
        }
        pass[44..52].copy_from_slice(&1f64.to_le_bytes());
        pass[84..88].copy_from_slice(&42u32.to_le_bytes());
        let ops = decode(&pass)?.ops;
        assert_eq!(
            ops[0],
            Op::Render(Cmd::Depth {
                id: 7,
                load: 2,
                store: false,
                clear: 1.
            })
        );
        assert_eq!(
            ops[1],
            Op::Render(Cmd::Stencil {
                id: 7,
                load: 2,
                store: false,
                clear: 42
            })
        );
        Ok(())
    }
    #[test]
    fn visibility_and_indirect_draws() -> Result<()> {
        let mut s = segment(256, 128, [0, 0, 32, 32], true, false);
        s[572..576].copy_from_slice(&8u32.to_le_bytes());
        assert!(
            decode(&s)?
                .ops
                .contains(&Op::Render(Cmd::VisibilityBuffer(8)))
        );
        assert_eq!(
            draw(0x84, &[16, 0, 2, 0])?,
            Op::Render(Cmd::Visibility {
                mode: 2,
                offset: 16
            })
        );
        assert!(draw(0x84, &[3, 0, 1, 0]).is_err());
        assert!(draw(0x84, &[0, 0, 3, 0]).is_err());
        assert_eq!(
            draw(0x11, &[0x10003, 1, 2, 12, 0, 16, 0])?,
            Op::Render(Cmd::IndirectDraw {
                primitive: 3,
                id: 2,
                offset: 16,
                index: Some((1, 12, true))
            })
        );
        assert!(draw(0x11, &[0x10003, 1, 2, 2, 0, 16, 0]).is_err());
        assert!(draw(0x10, &[5, 0, 2, 3]).is_err());
        Ok(())
    }

    #[test]
    fn rejects_invalid_pass_and_unbound_or_unsupported_draws() {
        let s = segment(256, 128, [0, 0, 32, 32], true, false);
        for (at, value) in [
            (8, 0x1e_u32),
            (12, 588),
            (16, 1),
            (56, 1),
            (92, 0),
            (96, 1),
            (100, 15),
            (112, 0x20001),
            (112, 3),
            (116, 1),
            (576, 2),
            (588, 1),
            (600, 0x74),
            (600, 0x9b),
        ] {
            let mut invalid = s.clone();
            invalid[at..at + 4].copy_from_slice(&value.to_le_bytes());
            if at == 16 || at == 56 {
                invalid[at + 4] = 1;
            }
            if at == 600 && value == 0x74 {
                invalid[608..612].fill(0);
            }
            assert!(decode(&invalid).is_err(), "at {at} value {value}");
        }
        let mut no_pipeline = s.clone();
        no_pipeline.drain(600..612);
        let len = no_pipeline.len() as u32;
        no_pipeline[..4].copy_from_slice(&len.to_le_bytes());
        assert!(decode(&no_pipeline).is_err());
        for len in 4..600 {
            let mut short = s[..len].to_vec();
            short[..4].copy_from_slice(&(len as u32).to_le_bytes());
            assert!(decode(&short).is_err());
        }
    }
}
