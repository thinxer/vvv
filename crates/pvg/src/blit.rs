//! Plan byte-preserving transfers in guest RAM. Never copy a row's padding.
//! The runtime handles transfers involving standalone images and other formats.
use crate::abi::{Side, Texture2D};
use crate::memory::ImageLayout;
use anyhow::{Context, Result, ensure};

#[derive(Clone, Copy, Debug)]
pub struct Image {
    pub desc: Texture2D,
    pub layout: Option<ImageLayout>,
}

#[derive(Debug, PartialEq)]
pub struct Rows {
    pub from: ImageLayout,
    pub to: ImageLayout,
    pub count: u32,
    pub bytes: u64,
}

/// Both images must have the same uncompressed format. These are Metal's
/// RGBA8 and BGRA8 (including sRGB) and RGBA16Float.
fn texel(format: u32) -> Option<u64> {
    match format {
        70 | 71 | 80 | 81 => Some(4),
        115 => Some(8),
        _ => None,
    }
}

fn region(image: Image, origin: [u32; 3], size: [u32; 3]) -> Result<Option<ImageLayout>> {
    // A standalone image may be a volume. Its native descriptor holds
    // the depth and the runtime validates all three axes.
    let Some(mut layout) = image.layout else {
        return Ok(None);
    };
    let [x, y, z] = origin;
    let [w, h, depth] = size;
    let Texture2D {
        width,
        height,
        format,
        ..
    } = image.desc;
    ensure!(
        z == 0
            && depth == 1
            && w != 0
            && h != 0
            && x.checked_add(w).is_some_and(|end| end <= width)
            && y.checked_add(h).is_some_and(|end| end <= height),
        "blit outside 2D texture"
    );
    let Some(unit) = texel(format) else {
        return Ok(None);
    };
    ensure!(
        layout.row_bytes >= u64::from(width) * unit,
        "short image pitch"
    );
    layout.offset = u64::from(y)
        .checked_mul(layout.row_bytes)
        .and_then(|n| n.checked_add(u64::from(x) * unit))
        .and_then(|n| n.checked_add(layout.offset))
        .context("image offset overflow")?;
    Ok(Some(layout))
}

fn end(layout: ImageLayout, rows: u32, bytes: u64, length: u64) -> Result<u64> {
    ensure!(
        rows == 1 || layout.row_bytes >= bytes,
        "overlapping blit rows"
    );
    let end = u64::from(rows - 1)
        .checked_mul(layout.row_bytes)
        .and_then(|n| n.checked_add(layout.offset))
        .and_then(|n| n.checked_add(bytes))
        .context("blit range overflow")?;
    ensure!(end <= length, "blit exceeds buffer {}", layout.buffer);
    Ok(end)
}

/// The live allocation, independent of a guest slot that may have been reused.
pub struct Allocation {
    pub block: u64,
    pub offset: u64,
    pub length: u64,
}

impl Allocation {
    fn address(&self, offset: u64) -> Result<u64> {
        self.offset
            .checked_add(offset)
            .context("block offset overflow")
    }
}

/// Resolve both sides and check the entire footprint before encoding a row.
pub fn plan(
    from: Side,
    to: Side,
    size: [u32; 3],
    image: impl Fn(u32) -> Result<Image>,
    allocation: impl Fn(Side) -> Result<Allocation>,
) -> Result<Option<Rows>> {
    let mut format = None;
    let mut resolve = |side| match side {
        Side::Buffer {
            id,
            offset,
            row_bytes,
            ..
        } => Ok(Some(ImageLayout {
            buffer: id,
            offset,
            row_bytes,
        })),
        // The imported row layout only describes level zero. Let the
        // runtime validate and encode copies involving other mip levels.
        Side::Texture { level: 1.., .. } | Side::Texture { slice: 1.., .. } => Ok(None),
        Side::Texture { id, origin, .. } => {
            let img = image(id)?;
            if format
                .replace(img.desc.format)
                .is_some_and(|old| old != img.desc.format)
            {
                return Ok(None);
            }
            region(img, origin, size)
        }
    };
    let (Some(src), Some(dst)) = (resolve(from)?, resolve(to)?) else {
        return Ok(None);
    };
    let unit = format.and_then(texel).context("blit needs an image")?;
    let bytes = u64::from(size[0]) * unit;
    let count = size[1];
    let identical = from == to;
    let (a, b) = (allocation(from)?, allocation(to)?);
    let (from, to) = (src, dst);
    let from_end = end(from, count, bytes, a.length)?;
    let to_end = end(to, count, bytes, b.length)?;
    if a.block == b.block {
        let (src, dst) = (a.address(from.offset)?, b.address(to.offset)?);
        let (src_end, dst_end) = (a.address(from_end)?, b.address(to_end)?);
        // Maps can copy an atlas edge onto itself. Validate the entire region
        // as usual, but never encode an overlapping buffer copy for it.
        if identical {
            return Ok(Some(Rows {
                from,
                to,
                count: 0,
                bytes,
            }));
        }
        if src < dst_end && dst < src_end {
            // The enclosing spans include gaps between rows. Merge the two
            // sorted lists of row starts so even aliases with different
            // pitches are checked against earlier and later rows.
            let starts = |base, pitch| (0..count).map(move |i| base + u64::from(i) * pitch);
            let mut reads = starts(src, from.row_bytes).peekable();
            let mut writes = starts(dst, to.row_bytes).peekable();
            while let (Some(&read), Some(&write)) = (reads.peek(), writes.peek()) {
                ensure!(
                    read.abs_diff(write) >= bytes,
                    "overlapping image transfers unsupported"
                );
                if read < write {
                    reads.next();
                } else {
                    writes.next();
                }
            }
        }
    }
    // For a packed surface emit a single copy, regardless of its height.
    let packed = from.row_bytes == bytes && to.row_bytes == bytes;
    Ok(Some(Rows {
        from,
        to,
        count: if packed { 1 } else { count },
        bytes: if packed {
            from_end - from.offset
        } else {
            bytes
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(id: u32) -> Image {
        Image {
            desc: Texture2D {
                samples: 1,
                width: 8,
                height: 4,
                format: 80,
                usage: 5,
                storage: 0,
                swizzle: [2, 3, 4, 5],
            },
            layout: Some(ImageLayout {
                buffer: id,
                offset: 64,
                row_bytes: 32,
            }),
        }
    }

    fn texture(id: u32, x: u32, y: u32) -> Side {
        Side::Texture {
            level: 0,
            slice: 0,
            id,
            origin: [x, y, 0],
        }
    }

    fn buffer(offset: u64, row_bytes: u64) -> Side {
        Side::Buffer {
            id: 1,
            offset,
            row_bytes,
            image_bytes: 0,
        }
    }

    fn rows(from: Side, to: Side, size: [u32; 3]) -> Result<Rows> {
        plan(
            from,
            to,
            size,
            |id| Ok(image(id)),
            |side| {
                let (Side::Buffer { id, .. } | Side::Texture { id, .. }) = side;
                Ok(Allocation {
                    block: id.into(),
                    offset: 0,
                    length: 192,
                })
            },
        )?
        .context("expected a direct blit")
    }

    #[test]
    fn packed_to_packed_uses_one_copy_in_either_direction() -> Result<()> {
        let b = buffer(12, 32);
        let t = texture(2, 0, 0);
        for (from, to, a, b) in [
            (b, t, 12, 64),
            (t, b, 64, 12),
            (t, texture(3, 0, 0), 64, 64),
        ] {
            let r = rows(from, to, [8, 4, 1])?;
            assert_eq!(
                (r.from.offset, r.to.offset, r.count, r.bytes),
                (a, b, 1, 128)
            );
        }
        Ok(())
    }

    #[test]
    fn subregion_preserves_pitch_and_starts_at_origin() -> Result<()> {
        let r = rows(texture(2, 2, 1), buffer(20, 40), [6, 3, 1])?;
        assert_eq!((r.from.offset, r.from.row_bytes), (104, 32));
        assert_eq!((r.to.offset, r.to.row_bytes), (20, 40));
        assert_eq!((r.count, r.bytes), (3, 24));
        // The row stride is unused for a single row.
        assert_eq!(rows(buffer(168, 0), texture(2, 2, 3), [6, 1, 1])?.bytes, 24);
        Ok(())
    }

    #[test]
    fn disjoint_columns_in_the_same_texture() -> Result<()> {
        let left = texture(385, 0, 0);
        let right = texture(385, 258, 0);
        for (from, to) in [(left, right), (right, left)] {
            let r = plan(
                from,
                to,
                [1, 20, 1],
                |id| {
                    let mut img = image(id);
                    img.desc.width = 259;
                    img.desc.height = 20;
                    img.layout.as_mut().unwrap().row_bytes = 1088;
                    Ok(img)
                },
                |_| {
                    Ok(Allocation {
                        block: 7,
                        offset: 32,
                        length: 64 + 20 * 1088,
                    })
                },
            )?
            .unwrap();
            assert_eq!((r.count, r.bytes), (20, 4));
            assert_eq!(r.from.offset.abs_diff(r.to.offset), 258 * 4);
        }
        Ok(())
    }

    #[test]
    fn identical_region_needs_no_copy_but_still_checks_bounds() -> Result<()> {
        let t = texture(2, 0, 0);
        assert_eq!(rows(t, t, [8, 4, 1])?.count, 0);
        assert!(rows(t, t, [8, 5, 1]).is_err());
        assert!(rows(t, texture(2, 1, 0), [7, 4, 1]).is_err());
        assert!(rows(t, texture(2, 0, 1), [8, 3, 1]).is_err());
        Ok(())
    }

    #[test]
    fn aliased_rows_compare_across_different_pitches() {
        // Texture rows start at 64, 96 and 128. Buffer rows at 72, 88
        // and 104 fit in the gaps. Moving them one byte aliases row two.
        let t = texture(1, 0, 0);
        for b in [buffer(72, 16), buffer(73, 16), buffer(96, 32)] {
            for (from, to) in [(t, b), (b, t)] {
                let result = rows(from, to, [2, 3, 1]);
                assert_eq!(result.is_ok(), b == buffer(72, 16));
            }
        }
    }

    #[test]
    fn overlap_is_relative_to_the_shared_block() {
        let check = |offset| {
            plan(
                texture(2, 0, 0),
                buffer(0, 32),
                [8, 4, 1],
                |id| Ok(image(id)),
                |side| {
                    Ok(Allocation {
                        block: 7,
                        offset: if matches!(side, Side::Buffer { .. }) {
                            offset
                        } else {
                            0
                        },
                        length: 192,
                    })
                },
            )
        };
        assert!(check(191).is_err());
        assert!(check(192).unwrap().is_some());
    }

    #[test]
    fn rejects_invalid_footprints_before_any_copy() {
        let t = texture(2, 0, 0);
        for b in [
            buffer(65, 32),
            buffer(u64::MAX, 32),
            buffer(0, u64::MAX),
            buffer(0, 31),
            texture(2, 0, 1),
            texture(3, 1, 0),
            texture(3, u32::MAX, 0),
        ] {
            assert!(rows(b, t, [8, 4, 1]).is_err(), "{b:?}");
        }
        for size in [[0, 1, 1], [8, 5, 1], [8, 4, 2]] {
            assert!(rows(t, buffer(0, 32), size).is_err());
        }
    }

    #[test]
    fn delegates_standalone_and_unhandled_formats_to_image_encoder() -> Result<()> {
        let mut standalone = image(3);
        standalone.layout = None;
        let mut other = image(3);
        other.desc.format = 70;
        for second in [standalone, other] {
            let resolved = plan(
                texture(2, 0, 0),
                texture(3, 0, 0),
                [8, 4, 1],
                |id| Ok(if id == 2 { image(2) } else { second }),
                |_| unreachable!(),
            )?;
            assert!(resolved.is_none());
        }
        other.desc.format = 999;
        assert!(
            plan(
                texture(3, 0, 0),
                buffer(0, 32),
                [8, 4, 1],
                |_| Ok(other),
                |_| unreachable!()
            )?
            .is_none()
        );
        Ok(())
    }
}
