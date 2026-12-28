//! Standalone Apple PVG segments. Keep guest IDs and byte offsets here.
//! The backend never sees packed records or pointers into the stream.
pub mod render;
pub mod state;
use anyhow::{Context, Result, bail, ensure};

/// 2D texture metadata for the live worker and replay. Format and
/// usage are Metal wire values, independent of the host image layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Texture2D {
    pub samples: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub usage: u32,
    pub storage: u32,
    pub swizzle: [u8; 4],
}

/// One end of a Metal image transfer. Texture slices index array elements or cube faces.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Side {
    Buffer {
        id: u32,
        offset: u64,
        row_bytes: u64,
        image_bytes: u64,
    },
    Texture {
        id: u32,
        slice: u32,
        level: u32,
        origin: [u32; 3],
    },
}

#[derive(Debug, PartialEq)]
pub enum Op {
    Render(render::Cmd),
    UpdateFence(u32),
    WaitForFence(u32),
    Pipeline(u32),
    // Only live resolution can produce this immutable table.
    Arguments {
        stage: Option<render::Stage>,
        slot: u32,
        bytes: Box<[u8]>,
    },
    UseResources {
        ids: Box<[u32]>,
        usage: u32,
        stages: Option<u16>,
    },
    Buffer {
        slot: u32,
        id: u32,
        offset: u64,
    },
    Texture {
        slot: u32,
        id: u32,
    },
    Imageblock(u32, u32),
    Threads([u32; 3], [u32; 3]),
    GroupMemory {
        bytes: u32,
        slot: u32,
    },
    BufferOffset {
        slot: u32,
        offset: u64,
    },
    Sampler {
        slot: u32,
        id: u32,
    },
    Dispatch {
        groups: [u32; 3],
        threads: [u32; 3],
    },
    DispatchIndirect {
        threads: [u32; 3],
        offset: u64,
        id: u32,
    },
    Barrier,
    Transfer {
        from: Side,
        to: Side,
        size: [u32; 3],
    },
    CopyLevels {
        src: u32,
        dst: u32,
        source_level: u32,
        destination_level: u32,
        count: u32,
    },
    CopyCommands {
        src: u32,
        dst: u32,
        from: u32,
        to: u32,
        count: u32,
    },
    Mipmaps(u32),
    Fill {
        id: u32,
        start: u64,
        end: u64,
        value: u8,
    },
    Copy {
        src: u32,
        dst: u32,
        from: u64,
        to: u64,
        size: u64,
    },
}

#[derive(Debug, PartialEq)]
pub enum Encoder {
    Render { width: u32, height: u32 },
    Compute,
    Blit,
}

#[derive(Debug)]
pub struct Segment {
    pub encoder: Encoder,
    pub ops: Vec<Op>,
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        self.0.split_off(..n).context("short PVG record")
    }

    fn record(&mut self) -> Result<(u32, Self)> {
        let code = self.word()?;
        let len = self.word()?.checked_sub(8).context("short record header")?;
        Ok((code, Self(self.take(len as usize)?)))
    }

    fn slots(&mut self, limit: u32) -> Result<std::ops::Range<u32>> {
        let first = self.word()?;
        let end = first.checked_add(self.word()?).context("slot overflow")?;
        ensure!(end <= limit, "slot out of range");
        Ok(first..end)
    }

    fn word(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn wide(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn xyz(&mut self) -> Result<[u32; 3]> {
        let mut dims = [0; 3];
        for d in &mut dims {
            *d = self.wide()?.try_into().context("oversized dimension")?;
        }
        Ok(dims)
    }

    fn size(&mut self) -> Result<[u32; 3]> {
        let dims = self.xyz()?;
        ensure!(!dims.contains(&0), "zero dimension");
        Ok(dims)
    }

    fn buffer(&mut self, id: u32) -> Result<Side> {
        Ok(Side::Buffer {
            id,
            offset: self.wide()?,
            row_bytes: self.wide()?,
            image_bytes: self.wide()?,
        })
    }

    fn texture(&mut self, id: u32, place: u32) -> Result<Side> {
        Ok(Side::Texture {
            id,
            level: place >> 16,
            slice: place & 0xffff,
            origin: self.xyz()?,
        })
    }

    fn transfer(&mut self, code: u32) -> Result<Op> {
        let (src, dst) = (self.word()?, self.word()?);
        // The packed slice/level pairs follow three 24-byte triples.
        // Buffer transfers carry only one pair, then the options.
        let mut body = Reader(self.take(72)?);
        let first = self.word()?;
        let last = self.word()?;
        let head = first >> 16;
        let tail = last >> 16;
        ensure!(
            head < 15
                && match code {
                    300 => last == 0,
                    302 => last & 0xffff == 0, // upper half is padding
                    303 => tail < 15,
                    _ => false,
                },
            "unsupported levels or blit options"
        );
        let from = if code == 300 {
            body.buffer(src)?
        } else {
            body.texture(src, first)?
        };
        let size = body.size()?;
        let to = if code == 302 {
            body.buffer(dst)?
        } else {
            body.texture(dst, if code == 300 { first } else { last })?
        };
        Ok(Op::Transfer { from, to, size })
    }
}

pub fn decode(bytes: &[u8]) -> Result<Segment> {
    decode_with(bytes, Vec::new())
}

// Retain the operation storage between submissions. A failure consumes the
// scratch space and never returns a partially decoded segment.
pub fn decode_with(bytes: &[u8], mut ops: Vec<Op>) -> Result<Segment> {
    ops.clear();
    Decoder::default()
        .part(bytes, ops)?
        .context("unfinished encoder")
}

/// A split only separates records, never bytes within a record. Carry the
/// encoder and its state across consecutive segments of this submission.
#[derive(Default)]
pub(crate) struct Decoder {
    pending: Option<(Segment, bool)>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Option<Segment>> {
        self.part(bytes, Vec::new())
    }

    pub fn finish(self) -> Result<()> {
        ensure!(self.pending.is_none(), "unfinished encoder");
        Ok(())
    }

    fn part(&mut self, bytes: &[u8], mut ops: Vec<Op>) -> Result<Option<Segment>> {
        let mut input = Reader(bytes);
        ensure!(input.word()? as usize == bytes.len(), "bad segment length");
        let header = input.take(4)?;
        let continues = header[1] != 0;
        ensure!(continues == self.pending.is_some(), "broken segment chain");
        let (encoder, mut bound) = if let Some((segment, bound)) = self.pending.take() {
            ensure!(
                matches!(
                    (&segment.encoder, header[0]),
                    (Encoder::Render { .. }, 0) | (Encoder::Compute, 1) | (Encoder::Blit, 2)
                ),
                "continuation encoder changed"
            );
            ops = segment.ops;
            (segment.encoder, bound)
        } else {
            let encoder = match header[0] {
                0 => render::pass(&mut input, &mut ops)?,
                1 => Encoder::Compute,
                2 => Encoder::Blit,
                tag => bail!("unsupported encoder {tag}"),
            };
            (encoder, false)
        };
        while !input.0.is_empty() {
            let at = bytes.len() - input.0.len();
            let (code, mut r) = input.record()?;
            match (&encoder, code) {
                (Encoder::Render { .. }, 0x18 | 0x19)
                | (Encoder::Compute, 0xd4 | 0xd5)
                | (Encoder::Blit, 316 | 317) => {
                    let id = r.word()?;
                    ensure!(id != 0, "null fence");
                    if matches!(encoder, Encoder::Render { .. }) {
                        // afterStages for updates, beforeStages for waits.
                        // The runtime orders the entire encoder in both cases.
                        ensure!(r.word()? & !31 == 0, "unknown fence stages");
                    }
                    ops.push(if matches!(code, 0x18 | 0xd4 | 316) {
                        Op::UpdateFence(id)
                    } else {
                        Op::WaitForFence(id)
                    });
                }
                (Encoder::Render { .. }, _) => render::command(code, &mut r, &mut ops, &mut bound)
                    .with_context(|| format!("render command {code:#x} at byte {at}"))?,
                (Encoder::Compute, 0x87) => render::command(code, &mut r, &mut ops, &mut bound)?,
                (Encoder::Compute, 0xdb) if !continues && at == 8 => {
                    ensure!(r.word()? == 0, "only serial compute is supported");
                }
                (Encoder::Compute, 0xd0) => {
                    ops.push(Op::Pipeline(r.word()?));
                    bound = true;
                }
                (Encoder::Compute, 0xcb | 0xce) => {
                    for slot in r.slots(if code == 0xcb { 31 } else { 128 })? {
                        let id = r.word()?;
                        let op = if code == 0xcb {
                            Op::Buffer {
                                slot,
                                id,
                                offset: r.wide()?,
                            }
                        } else {
                            Op::Texture { slot, id }
                        };
                        ops.push(op);
                    }
                }
                (Encoder::Compute, 0xca) => {
                    ensure!(bound, "dispatch before pipeline");
                    ops.push(Op::Threads(r.size()?, r.size()?));
                }
                (Encoder::Compute, 0xd3) => {
                    let bytes = r
                        .wide()?
                        .try_into()
                        .context("threadgroup memory exceeds u32")?;
                    let slot = r.word()?;
                    ensure!(slot < 31, "invalid group memory slot");
                    ops.push(Op::GroupMemory { bytes, slot });
                }
                (Encoder::Compute, 0xcf) => {
                    let slot = r.word()?;
                    ensure!(slot < 31, "bad buffer offset slot");
                    ops.push(Op::BufferOffset {
                        slot,
                        offset: r.wide()?,
                    });
                }
                (Encoder::Compute, 0xcc) => {
                    for slot in r.slots(16)? {
                        ops.push(Op::Sampler {
                            slot,
                            id: r.word()?,
                        });
                    }
                }
                (Encoder::Compute, 0xd8) => ops.push(Op::Imageblock(r.word()?, r.word()?)),
                (Encoder::Compute, 0xc8) => {
                    ensure!(bound, "dispatch before pipeline");
                    ops.push(Op::Dispatch {
                        groups: r.size()?,
                        threads: r.size()?,
                    });
                }
                (Encoder::Compute, 0xc9) => {
                    ensure!(bound, "indirect dispatch before pipeline");
                    let threads = r.size()?;
                    let offset = r.wide()?;
                    let id = r.word()?;
                    ensure!(id != 0, "nil indirect dispatch buffer");
                    ensure!(
                        offset.is_multiple_of(4) && offset.checked_add(12).is_some(),
                        "invalid indirect dispatch offset"
                    );
                    ops.push(Op::DispatchIndirect {
                        threads,
                        offset,
                        id,
                    });
                }
                (Encoder::Compute, 0xd7) => {
                    // The upper half is padding. The replay backend uses a full barrier.
                    ensure!(r.word()? & 0xffff == 3, "unsupported barrier scope");
                    ops.push(Op::Barrier);
                }
                (Encoder::Blit, 300 | 302 | 303) => ops.push(r.transfer(code)?),
                (Encoder::Blit, 318) => {
                    let (src, dst) = (r.word()?, r.word()?);
                    let (from, to, counts) = (r.word()?, r.word()?, r.word()?);
                    ensure!(
                        (from | to) & 0xffff == 0 && counts & 0xffff == 1,
                        "expected one texture slice"
                    );
                    let (source_level, destination_level, count) =
                        (from >> 16, to >> 16, counts >> 16);
                    ensure!(
                        count > 0 && source_level.max(destination_level) + count <= 15,
                        "invalid mip copy range"
                    );
                    ops.push(Op::CopyLevels {
                        src,
                        dst,
                        source_level,
                        destination_level,
                        count,
                    });
                }
                (Encoder::Blit, 305) => {
                    let src = r.word()?;
                    let dst = r.word()?;
                    let from = u32::try_from(r.wide()?)?;
                    let count = u32::try_from(r.wide()?)?;
                    let to = u32::try_from(r.wide()?)?;
                    ensure!(
                        src != 0
                            && dst != 0
                            && from.checked_add(count).is_some()
                            && to.checked_add(count).is_some(),
                        "invalid indirect copy"
                    );
                    ops.push(Op::CopyCommands {
                        src,
                        dst,
                        from,
                        to,
                        count,
                    });
                }
                (Encoder::Blit, 307) => ops.push(Op::Mipmaps(r.word()?)),
                (Encoder::Blit, 306) => {
                    let id = r.word()?;
                    let start = r.wide()?;
                    let end = start
                        .checked_add(r.wide()?)
                        .context("buffer fill overflow")?;
                    ops.push(Op::Fill {
                        id,
                        start,
                        end,
                        value: r.word()? as u8,
                    });
                }
                (Encoder::Blit, 301) => ops.push(Op::Copy {
                    src: r.word()?,
                    dst: r.word()?,
                    from: r.wide()?,
                    to: r.wide()?,
                    size: r.wide()?,
                }),
                _ => bail!("unsupported {encoder:?} command {code:#x} at byte {at}"),
            }
            ensure!(r.0.is_empty(), "unexpected data in {code:#x} at byte {at}");
        }
        let segment = Segment { encoder, ops };
        if header[2] != 0 {
            self.pending = Some((segment, bound));
            return Ok(None);
        }
        // WebKit also creates empty serial compute and blit encoders.
        Ok(Some(segment))
    }
}

fn descriptor(code: u32, id: u32, bytes: &[u8]) -> Result<&[u8]> {
    let mut r = Reader(bytes);
    ensure!(
        r.word()? == code && r.word()? as usize == bytes.len(),
        "invalid pipeline record"
    );
    ensure!(r.word()? == id, "pipeline ID mismatch");
    let len = r.word()? as usize;
    let desc = r.take(len)?;
    ensure!(
        r.0.len() == len.next_multiple_of(4) - len,
        "bad descriptor padding"
    );
    Ok(desc)
}

/// Extract the function referenced by a serialized compute pipeline.
pub fn compute_function(id: u32, bytes: &[u8]) -> Result<u32> {
    Ok(state::compute_descriptor(id, bytes)?.function)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_blit_encoder_yields_no_work() -> Result<()> {
        let s = decode(&[8, 0, 0, 0, 2, 0, 0, 0])?;
        assert_eq!(s.encoder, Encoder::Blit);
        assert!(s.ops.is_empty());
        assert!(decode(&[8, 0, 0, 0, 0, 0, 0, 0]).is_err());
        Ok(())
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|i| i.to_le_bytes()).collect()
    }

    #[test]
    fn copy_command_ranges_use_wide_fields() -> Result<()> {
        let mut data = [48, 2, 305, 40, 1, 2, 3, 0, 4, 0, 5, 0];
        assert_eq!(
            decode(&words(&data))?.ops,
            [Op::CopyCommands {
                src: 1,
                dst: 2,
                from: 3,
                count: 4,
                to: 5
            }]
        );
        data[7] = 1;
        assert!(decode(&words(&data)).is_err());
        data[7] = 0;
        data[10] = u32::MAX;
        assert!(decode(&words(&data)).is_err());
        Ok(())
    }

    #[test]
    fn render_continuations_preserve_state_and_check_boundaries() -> Result<()> {
        let data = crate::check::draw::segment(8, 4, [0, 0, 8, 4], true, false);
        let part = |flags, body: &[u8]| {
            let mut bytes = words(&[8 + body.len() as u32, flags]);
            bytes.extend(body);
            bytes
        };
        let first = part(0x10000, &data[8..612]);
        let middle = part(0x10100, &data[612..668]);
        let last = part(0x100, &data[668..]);
        let mut decoder = Decoder::default();
        assert!(decoder.push(&first)?.is_none());
        assert!(decoder.push(&middle)?.is_none());
        let pass = decoder.push(&last)?.unwrap();
        decoder.finish()?;
        assert_eq!(pass.ops, decode(&data)?.ops);
        assert!(decode(&first).is_err());
        assert!(decode(&last).is_err());
        assert!(decode(&part(0x10000, &data[8..611])).is_err());
        for bad in [part(0x101, &[]), part(0, &[]), part(0x102, &[])] {
            let mut decoder = Decoder::default();
            decoder.push(&first)?;
            assert!(decoder.push(&bad).is_err());
        }
        let mut decoder = Decoder::default();
        decoder.push(&first)?;
        assert!(decoder.finish().is_err());
        Ok(())
    }

    #[test]
    fn webgpu_render_state_and_empty_compute() -> Result<()> {
        let mut data = crate::check::draw::segment(8, 4, [0, 0, 8, 4], true, false);
        data.extend(words(&[
            0x17,
            12,
            0x02010003,
            0x65,
            24,
            0,
            0,
            0,
            1f32.to_bits(),
        ]));
        let len = data.len() as u32;
        data[..4].copy_from_slice(&len.to_le_bytes());
        let ops = decode(&data)?.ops;
        assert!(ops.ends_with(&[
            Op::Render(render::Cmd::Barrier),
            Op::Render(render::Cmd::BlendColor([0., 0., 0., 1.]))
        ]));
        assert!(decode(&words(&[20, 1, 0xdb, 12, 0]))?.ops.is_empty());
        Ok(())
    }

    #[test]
    fn fence_operations_use_encoder_specific_records() -> Result<()> {
        for (kind, update, wait) in [(1, 0xd4, 0xd5), (2, 316, 317)] {
            let ops = decode(&words(&[32, kind, update, 12, 7, wait, 12, 8]))?.ops;
            assert_eq!(ops, [Op::UpdateFence(7), Op::WaitForFence(8)]);
            assert!(decode(&words(&[20, kind, wait, 12, 0])).is_err());
            assert!(decode(&words(&[24, kind, update, 16, 1, 2])).is_err());
        }
        let render = |cmd: &[u32]| {
            let mut data = crate::check::draw::segment(8, 4, [0, 0, 8, 4], true, false);
            data.extend(words(cmd));
            let len = data.len() as u32;
            data[..4].copy_from_slice(&len.to_le_bytes());
            decode(&data)
        };
        let pass = render(&[0x19, 16, 7, 1, 0x18, 16, 8, 2])?;
        assert!(
            pass.ops
                .ends_with(&[Op::WaitForFence(7), Op::UpdateFence(8)])
        );
        assert!(render(&[0x19, 16, 0, 1]).is_err());
        assert!(render(&[0x18, 16, 7, 32]).is_err());
        assert!(render(&[0x18, 12, 7]).is_err());
        Ok(())
    }

    #[test]
    fn indirect_threadgroups_use_a_packed_buffer_reference() -> Result<()> {
        let input = [64, 1, 0xd0, 12, 7, 0xc9, 44, 8, 0, 4, 0, 2, 0, 12, 1, 9];
        assert_eq!(
            decode(&words(&input))?.ops,
            [
                Op::Pipeline(7),
                Op::DispatchIndirect {
                    threads: [8, 4, 2],
                    offset: (1 << 32) + 12,
                    id: 9,
                }
            ]
        );
        for (index, bad) in [(7, 0), (8, 1), (13, 3), (15, 0)] {
            let mut invalid = input;
            invalid[index] = bad;
            assert!(decode(&words(&invalid)).is_err());
        }
        let mut overflow = input;
        overflow[13..15].copy_from_slice(&[u32::MAX - 3, u32::MAX]);
        assert!(decode(&words(&overflow)).is_err());
        let mut bare = vec![52, 1];
        bare.extend_from_slice(&input[5..]);
        assert!(decode(&words(&bare)).is_err());
        Ok(())
    }

    #[test]
    fn packed_offsets_and_barrier_padding() {
        let b = words(&[48, 1, 0xcb, 28, 3, 1, 5, 7, 2, 0xd7, 12, 0x3ff00003]);
        assert_eq!(
            decode(&b).unwrap().ops,
            [
                Op::Buffer {
                    slot: 3,
                    id: 5,
                    offset: (2 << 32) + 7
                },
                Op::Barrier
            ]
        );
        for n in 0..b.len() {
            assert!(decode(&b[..n]).is_err());
        }
    }

    #[test]
    fn reject_unimplemented_or_malformed_records() {
        for b in [
            &[20, 1, 0xdb, 12, 1][..],
            &[20, 0x101, 0xd0, 12, 1],
            &[20, 1, 0xff, 12, 1],
            &[20, 1, 0xd0, 7, 1],
            &[20, 1, 0xd0, 13, 1],
            &[24, 1, 0xce, 16, 3, u32::MAX],
            &[20, 2, 0xd0, 12, 1],
            &[20, 1, 0xc8, 12, 0],
        ] {
            assert!(decode(&words(b)).is_err(), "{b:?}");
        }
    }

    #[test]
    fn whole_texture_copies_unpack_and_check_level_ranges() {
        let cmd = [36, 2, 318, 28, 3, 8, 1 << 16, 2 << 16, (3 << 16) | 1];
        assert_eq!(
            decode(&words(&cmd)).unwrap().ops,
            [Op::CopyLevels {
                src: 3,
                dst: 8,
                source_level: 1,
                destination_level: 2,
                count: 3
            }]
        );
        for (field, value) in [(6, 1), (7, 1), (8, 1), (8, 0x10002), (6, 14 << 16)] {
            let mut bad = cmd;
            bad[field] = value;
            assert!(decode(&words(&bad)).is_err());
        }
    }

    #[test]
    fn texture_copies_check_options_and_ignore_only_padding() {
        for code in [300, 302, 303] {
            let mut cmd = [0; 26];
            cmd[..6].copy_from_slice(&[104, 2, code, 96, 1, 2]);
            cmd[12] = 3;
            cmd[14] = 2;
            cmd[16] = 1;
            assert!(decode(&words(&cmd)).is_ok());
            for (field, value) in [(24, 1), (24, 1 << 16), (25, 1), (25, 1 << 16)] {
                let mut invalid = cmd;
                invalid[field] = value;
                assert_eq!(
                    decode(&words(&invalid)).is_ok(),
                    field == 24 || code == 303 || code == 302 && value == 1 << 16
                );
            }
            cmd[13] = 1;
            assert!(decode(&words(&cmd)).is_err());
        }
    }

    #[test]
    fn transfers_use_the_correct_texture_level() -> Result<()> {
        let mut cmd = [0; 26];
        cmd[..6].copy_from_slice(&[104, 2, 300, 96, 1, 2]);
        cmd[12] = 3;
        cmd[14] = 2;
        cmd[16] = 1;
        cmd[24] = (2 << 16) | 5;
        assert!(matches!(
            decode(&words(&cmd))?.ops[0],
            Op::Transfer {
                to: Side::Texture {
                    level: 2,
                    slice: 5,
                    ..
                },
                ..
            }
        ));
        cmd[2] = 302;
        assert!(matches!(
            decode(&words(&cmd))?.ops[0],
            Op::Transfer {
                from: Side::Texture {
                    level: 2,
                    slice: 5,
                    ..
                },
                ..
            }
        ));
        cmd[2] = 303;
        cmd[25] = 3 << 16;
        assert!(matches!(
            decode(&words(&cmd))?.ops[0],
            Op::Transfer {
                from: Side::Texture {
                    level: 2,
                    slice: 5,
                    ..
                },
                to: Side::Texture { level: 3, .. },
                ..
            }
        ));
        cmd[25] = 15 << 16;
        assert!(decode(&words(&cmd)).is_err());
        Ok(())
    }

    #[test]
    fn compute_buffer_mutability_is_bounded() -> Result<()> {
        let mut data = words(&[11, 52, 42, 34]);
        data.extend_from_slice(&[2, 0, 4, 5, 0, 0, 0, 6, 4, 13, 0, 0, 0]);
        data.extend(words(&[1, 8]));
        data.extend_from_slice(&[2, 0, 4, 3, 0, 0, 0, 1, 4, 2, 0, 0, 0, 0, 0]);
        let d = state::compute_descriptor(42, &data)?;
        assert_eq!(d.function, 5);
        assert_eq!(d.buffers[&3], 2);
        for (at, value) in [(25, 0), (29, 32), (33, 1), (40, 31), (46, 3)] {
            let mut invalid = data.clone();
            invalid[at] = value;
            assert!(state::compute_descriptor(42, &invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn pipeline_must_match_descriptor_and_manifest() {
        let mut bytes = words(&[11, 24, 42, 7]);
        bytes.extend_from_slice(&[1, 0, 4, 5, 0, 0, 0, 0]);
        assert_eq!(compute_function(42, &bytes).unwrap(), 5);
        assert!(compute_function(41, &bytes).is_err());
        for i in 0..bytes.len() {
            assert!(compute_function(42, &bytes[..i]).is_err());
        }
        bytes[17] = 2; // Label points into the descriptor, no function.
        assert!(compute_function(42, &bytes).is_err());
        bytes[17] = 3;
        assert!(compute_function(42, &bytes).is_err());
        bytes[17] = 0;
        bytes[12] = 8;
        bytes[18] = 8;
        assert!(compute_function(42, &bytes).is_err());
    }
}
