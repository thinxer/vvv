//! The serialized pipeline and sampler subset used by WindowServer. Offsets
//! inside a nested descriptor are relative to that descriptor, not the state.
use super::{Reader, descriptor};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sampler {
    pub lod_min: f32,
    pub lod_max: f32,
    pub lod_average: bool,
    pub normalized: bool,
    pub min: u32,
    pub mag: u32,
    pub mip: u32,
    pub address: [u32; 3],
    pub anisotropy: u32,
    pub compare: u32,
    pub border: u32,
}

pub fn sampler(id: u32, bytes: &[u8]) -> Result<Sampler> {
    let mut r = Reader(bytes);
    ensure!(
        bytes.len() == 36 && r.word()? == 3 && r.word()? == 36 && r.word()? == id,
        "invalid sampler record"
    );
    let flags = r.word()?;
    let address = [(flags >> 8) & 15, (flags >> 12) & 15, (flags >> 16) & 15];
    let anisotropy = (flags >> 26) & 31;
    let extra = r.word()?;
    let lod_min = f32::from_bits(r.word()?);
    let lod_max = f32::from_bits(r.word()?);
    ensure!(
        lod_min.is_finite() && lod_max.is_finite() && lod_min >= 0. && lod_min <= lod_max,
        "invalid sampler LOD range"
    );
    ensure!(
        (1..=16).contains(&anisotropy)
            && flags & 3 != 3
            && (flags >> 2) & 3 != 3
            && address.iter().all(|&mode| mode <= 5)
            && (flags >> 24) & 3 != 3
            && (flags >> 20) & 15 <= 2
            // Bit 0 permits use in argument buffers. Direct binds use
            // the same descriptor either way. Reject reduction modes.
            && extra <= 1
            && r.wide()? == 0,
        "unsupported sampler state"
    );
    Ok(Sampler {
        lod_min,
        lod_max,
        normalized: flags >> 31 != 0,
        lod_average: flags & 16 != 0,
        min: flags & 3,
        mag: (flags >> 2) & 3,
        mip: (flags >> 24) & 3,
        address,
        anisotropy,
        compare: (flags >> 5) & 7,
        border: (flags >> 20) & 15,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color {
    pub format: u32,
    pub blend: bool,
    pub src_rgb: u32,
    pub rgb_op: u32,
    pub src_alpha: u32,
    pub alpha_op: u32,
    pub dst_rgb: u32,
    pub dst_alpha: u32,
    pub mask: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attribute {
    pub format: u32,
    pub offset: u32,
    pub buffer: u32,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pipeline {
    pub rasterization_disabled: bool,
    pub alpha_to_coverage: bool,
    pub indirect: bool,
    pub samples: u32,
    pub topology: u32,
    pub depth: u32,
    pub stencil: u32,
    pub vertex: u32,
    pub fragment: Option<u32>,
    pub colors: BTreeMap<usize, Color>,
    pub attributes: BTreeMap<u32, Attribute>,
    pub layouts: BTreeMap<u32, Layout>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub stride: u32,
    pub step: u32,
    pub rate: u32,
}

struct Fields<'a> {
    data: &'a [u8],
    values: BTreeMap<u8, u32>,
}

impl<'a> Fields<'a> {
    fn parse(data: &'a [u8], keys: &[u8]) -> Result<Self> {
        let mut r = Reader(data);
        let mut values = BTreeMap::new();
        for _ in 0..r.take(1)?[0] {
            let field = r.take(2)?;
            let key = field[0];
            ensure!(
                keys.contains(&key) && field[1] == 4 && values.insert(key, r.word()?).is_none(),
                "invalid or unsupported descriptor field {key}, width {}, allowed {keys:?}",
                field[1]
            );
        }
        Ok(Self { data, values })
    }
    fn get(&self, key: u8) -> Result<u32> {
        self.values
            .get(&key)
            .copied()
            .with_context(|| format!("missing descriptor field {key}"))
    }
    fn or(&self, key: u8, default: u32) -> u32 {
        self.values.get(&key).copied().unwrap_or(default)
    }
    fn flag(&self, key: u8) -> Result<bool> {
        let v = self.or(key, 0);
        ensure!(v <= 1, "invalid descriptor flag {key}");
        Ok(v != 0)
    }
    fn child(&self, key: u8) -> Result<&'a [u8]> {
        let offset = self.get(key)? as usize;
        ensure!(
            offset > self.values.len() * 6,
            "descriptor offset inside fields"
        );
        self.data.get(offset..).context("bad descriptor offset")
    }
    fn array(&self, key: u8, limit: u32, keys: &[u8]) -> Result<Vec<Self>> {
        let data = self.child(key)?;
        let mut r = Reader(data);
        let count = r.word()?;
        ensure!(count <= limit, "descriptor array size {count}");
        let mut offsets = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let offset = r.word()? as usize;
            ensure!(
                offset >= (count as usize + 1) * 4
                    && offset < data.len()
                    && offsets.last().is_none_or(|&p| offset > p),
                "invalid descriptor array offset"
            );
            offsets.push(offset);
        }
        offsets.push(data.len());
        offsets
            .windows(2)
            .map(|pair| Self::parse(&data[pair[0]..pair[1]], keys))
            .collect()
    }
}

#[derive(Debug, Default)]
pub struct Compute {
    pub function: u32,
    pub multiple: bool,
    pub indirect: bool,
    pub max: Option<u32>,
    pub buffers: BTreeMap<u32, u32>,
}

pub fn compute_descriptor(id: u32, bytes: &[u8]) -> Result<Compute> {
    let fields = Fields::parse(descriptor(11, id, bytes)?, &[0, 1, 2, 6, 7, 8])?;
    if fields.values.contains_key(&2) {
        ensure!(fields.child(2)?.contains(&0), "bad compute label");
    }
    let mut buffers = BTreeMap::new();
    if fields.values.contains_key(&6) {
        for entry in fields.array(6, 31, &[0, 1])? {
            let slot = entry.get(0)?;
            let mutability = entry.or(1, 0);
            ensure!(
                slot < 31 && mutability <= 2 && buffers.insert(slot, mutability).is_none(),
                "invalid compute buffer descriptor"
            );
        }
    }
    Ok(Compute {
        function: fields.get(0)?,
        multiple: fields.flag(1)?,
        indirect: fields.flag(7)?,
        max: fields.values.get(&8).copied().filter(|&n| n != 0),
        buffers,
    })
}

pub fn pipeline(id: u32, bytes: &[u8]) -> Result<Pipeline> {
    let fields = Fields::parse(
        descriptor(14, id, bytes)?,
        &[0, 1, 2, 3, 4, 5, 7, 8, 9, 10, 11, 25, 46, 55],
    )?;
    // WebKit serializes alphaTestFunction and logicOperation even when
    // disabled. Their enable flags (45 and 47) remain unsupported.
    ensure!(
        fields.or(46, 7) == 7 && fields.or(55, 2) == 2,
        "unsupported alpha test or logic operation"
    );
    if fields.values.contains_key(&0) {
        ensure!(fields.child(0)?.contains(&0), "unterminated pipeline label");
    }
    let samples = fields.or(4, 1);
    ensure!(
        matches!(samples, 1 | 2 | 4),
        "unsupported raster sample count {samples}"
    );
    let mut result = Pipeline {
        rasterization_disabled: fields.values.contains_key(&7) && !fields.flag(7)?,
        samples,
        indirect: fields.flag(25)?,
        alpha_to_coverage: fields.flag(5)?,
        topology: fields.or(11, 0),
        depth: fields.or(9, 0),
        stencil: fields.or(10, 0),
        vertex: fields.get(1)?,
        // A stencil-only draw can rasterize edges without a fragment shader.
        fragment: fields.values.get(&2).copied(),
        ..Default::default()
    };
    if fields.values.contains_key(&8) {
        for c in fields.array(8, 8, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9])? {
            let slot = c.get(0)? as usize;
            ensure!(
                slot < 8 && c.or(2, 0) <= 1 && c.or(9, 15) <= 15,
                "invalid color descriptor"
            );
            let color = Color {
                format: c.get(1)?,
                blend: c.or(2, 0) == 1,
                src_rgb: c.or(3, 1),
                rgb_op: c.or(5, 0),
                src_alpha: c.or(6, 1),
                alpha_op: c.or(8, 0),
                dst_rgb: c.or(4, 0),
                dst_alpha: c.or(7, 0),
                mask: c.or(9, 15),
            };
            ensure!(
                result.colors.insert(slot, color).is_none(),
                "duplicate color slot"
            );
        }
    }
    ensure!(
        (result.rasterization_disabled
            || !result.colors.is_empty()
            || result.depth != 0
            || result.stencil != 0)
            && result.topology <= 3,
        "invalid render pipeline"
    );
    if fields.values.contains_key(&3) {
        let v = Fields::parse(fields.child(3)?, &[0, 1])?;
        for a in v.array(0, 31, &[0, 1, 2, 3])? {
            let slot = a.get(0)?;
            let attribute = Attribute {
                format: a.get(1)?,
                offset: a.or(2, 0),
                buffer: a.or(3, 0),
            };
            ensure!(
                slot < 31 && result.attributes.insert(slot, attribute).is_none(),
                "invalid vertex attribute"
            );
        }
        for l in v.array(1, 31, &[0, 1, 2, 3])? {
            let (slot, stride) = (l.get(0)?, l.get(3)?);
            let layout = Layout {
                stride,
                step: l.or(1, 1),
                rate: l.or(2, 1),
            };
            // The same layout can occur once per attribute.
            ensure!(
                slot < 31
                    && stride > 0
                    && result
                        .layouts
                        .insert(slot, layout)
                        .is_none_or(|old| old == layout),
                "conflicting vertex layouts"
            );
        }
        ensure!(
            result
                .attributes
                .values()
                .all(|a| result.layouts.contains_key(&a.buffer)),
            "missing vertex layout"
        );
    }
    Ok(result)
}

pub struct Face {
    pub compare: u32,
    pub fail: u32,
    pub depth_fail: u32,
    pub pass: u32,
    pub read: u32,
    pub write: u32,
}
pub struct Tests {
    pub compare: u32,
    pub write: bool,
    pub front: Option<Face>,
    pub back: Option<Face>,
}
pub fn tests(id: u32, data: &[u8]) -> Result<Tests> {
    let mut r = Reader(data);
    ensure!(
        data.len() == 40 && r.word()? == 4 && r.word()? == 40 && r.word()? == id,
        "bad depth stencil state"
    );
    let flags = r.word()?;
    let mut face = |bit| -> Result<Option<Face>> {
        let x = r.word()?;
        let f = Face {
            compare: x & 7,
            fail: x >> 3 & 7,
            depth_fail: x >> 6 & 7,
            pass: x >> 9 & 7,
            read: r.word()?,
            write: r.word()?,
        };
        Ok((flags & bit != 0).then_some(f))
    };
    Ok(Tests {
        compare: flags & 7,
        write: flags & 8 != 0,
        front: face(16)?,
        back: face(32)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::draw;

    #[test]
    fn nested_vertex_layout_and_color_defaults() -> Result<()> {
        let p = pipeline(9, &draw::pipeline())?;
        assert_eq!((p.vertex, p.fragment), (10, Some(11)));
        assert_eq!(
            p.layouts[&0],
            Layout {
                stride: 12,
                step: 1,
                rate: 1
            }
        );
        assert_eq!(
            p.attributes[&1],
            Attribute {
                buffer: 0,
                format: 9,
                offset: 8
            }
        );
        assert_eq!(
            p.colors[&0],
            Color {
                format: 80,
                mask: 15,
                blend: false,
                src_rgb: 1,
                rgb_op: 0,
                src_alpha: 1,
                alpha_op: 0,
                dst_alpha: 0,
                dst_rgb: 0
            }
        );
        Ok(())
    }

    #[test]
    fn bounded_raster_sample_counts() -> Result<()> {
        let mut bytes = draw::pipeline();
        assert_eq!(pipeline(9, &bytes)?.samples, 1);
        // Use the optional fragment function field for rasterSampleCount.
        bytes[23] = 4;
        for n in [0u32, 1, 2, 3, 4, 8, 256] {
            bytes[25..29].copy_from_slice(&n.to_le_bytes());
            if matches!(n, 1 | 2 | 4) {
                assert_eq!(pipeline(9, &bytes)?.samples, n);
            } else {
                assert!(pipeline(9, &bytes).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn stencil_edges_pipeline_omits_fragment_function() -> Result<()> {
        let mut bytes = draw::pipeline();
        // Replace the fragment reference with a stencil format.
        bytes[23] = 10;
        bytes[25..29].copy_from_slice(&260u32.to_le_bytes());
        let p = pipeline(9, &bytes)?;
        assert_eq!((p.vertex, p.fragment, p.stencil), (10, None, 260));
        Ok(())
    }

    #[test]
    fn webkit_serializes_disabled_alpha_and_logic_defaults() -> Result<()> {
        let mut bytes = draw::pipeline();
        // Append two scalar fields before the vertex and color tables.
        for at in [4, 12, 31, 37] {
            let n = u32::from_le_bytes(bytes[at..at + 4].try_into()?);
            bytes[at..at + 4].copy_from_slice(&(n + 12).to_le_bytes());
        }
        bytes[16] += 2;
        bytes.splice(41..41, [46, 4, 7, 0, 0, 0, 55, 4, 2, 0, 0, 0]);
        assert_eq!(pipeline(9, &bytes)?, pipeline(9, &draw::pipeline())?);
        for (at, value) in [(41, 45), (43, 0), (47, 47), (49, 1)] {
            let mut invalid = bytes.clone();
            invalid[at] = value;
            assert!(pipeline(9, &invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_bad_offsets_unknown_keys_and_short_tables() {
        let bytes = draw::pipeline();
        assert!(pipeline(8, &bytes).is_err());
        for n in 0..bytes.len() {
            assert!(pipeline(9, &bytes[..n]).is_err());
        }
        for (at, value) in [
            (17, 7),
            (23, 1),
            (18, 8),
            (31, 1),
            (37, 253),
            (47, 0),
            (60, 32),
            (64, 2),
            (68, 12),
        ] {
            let mut bad = bytes.clone();
            bad[at] = value;
            assert!(pipeline(9, &bad).is_err(), "at {at}");
        }
    }

    #[test]
    fn sampler_filters_clamps_and_normalization() -> Result<()> {
        let record = |flags| {
            [3_u32, 36, 12, flags, 0, 0, f32::MAX.to_bits(), 0, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
        };
        for flags in [0x04000000, 0x84000000, 0x84000005, 0x84000010] {
            assert_eq!(
                sampler(12, &record(flags))?,
                Sampler {
                    lod_min: 0.,
                    lod_max: f32::MAX,
                    normalized: flags >> 31 != 0,
                    lod_average: flags & 16 != 0,
                    min: flags & 1,
                    mag: flags & 1,
                    mip: 0,
                    address: [0; 3],
                    anisotropy: 1,
                    compare: 0,
                    border: 0
                }
            );
        }
        let mut clamped = record(0x85002200);
        clamped[24..28].fill(0);
        let base = sampler(12, &clamped)?;
        assert_eq!((base.mip, base.lod_min, base.lod_max), (1, 0., 0.));
        clamped[20..24].copy_from_slice(&1f32.to_le_bytes());
        assert!(sampler(12, &clamped).is_err());
        clamped[24..28].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(sampler(12, &clamped).is_err());
        let mut arg = record(0x04004405);
        arg[16] = 1;
        assert_eq!(sampler(12, &arg)?.address, [4, 4, 0]);
        arg[16] = 2;
        assert!(sampler(12, &arg).is_err());
        assert!(sampler(13, &record(0x04000000)).is_err());
        assert_eq!(sampler(12, &record(0x04044400))?.address, [4; 3]);
        for flags in [0x84000003, 0x84000f00, 0] {
            assert!(sampler(12, &record(flags)).is_err());
        }
        Ok(())
    }
}
