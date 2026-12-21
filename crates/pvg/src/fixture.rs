//! Load selected commands of a local WindowServer frame.txt capture. No
//! runtime objects here, so inspection and validation work without a GPU.
use crate::abi::{
    self, Encoder, Op, Segment, Texture2D,
    render::{Cmd, Stage},
    state,
};

use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Workload {
    Blur,
    Render,
}

impl Workload {
    fn selects(self, role: &str) -> bool {
        match self {
            Self::Blur => role == "blur",
            // Tile shaders require a separate dispatch API. Keep the entire
            // segment out, even if the first draw in it could be encoded.
            Self::Render => matches!(
                role,
                "scene" | "combine" | "init" | "jump1" | "jump2" | "outline" | "last" | "copy"
            ),
        }
    }
}

#[derive(Default)]
pub struct Frame {
    raw: Vec<Vec<u8>>,
    pub segments: Vec<Segment>,
    pub buffers: BTreeMap<u32, usize>,
    pub textures: BTreeMap<u32, Texture2D>,
    pub kernels: BTreeMap<u32, u32>,
    pub functions: BTreeMap<u32, Vec<u8>>,
    pub graphics: BTreeMap<u32, state::Pipeline>,
    pub samplers: BTreeMap<u32, state::Sampler>,
    pub commands: usize,
}

fn insert<T: Eq>(map: &mut BTreeMap<u32, T>, id: &str, value: T) -> Result<()> {
    let id = id.parse()?;
    ensure!(
        map.get(&id).is_none_or(|old| *old == value),
        "conflicting definitions of {id}"
    );
    map.insert(id, value);
    Ok(())
}

pub(crate) fn read(root: &Path, name: &str) -> Result<Vec<u8>> {
    let path = root.join(name);
    ensure!(
        fs::metadata(&path)
            .with_context(|| format!("stat {name}"))?
            .len()
            <= 4 << 20,
        "oversized {name}"
    );
    fs::read(&path).with_context(|| format!("read {name}"))
}

impl Frame {
    pub fn load(root: &Path, workload: Workload) -> Result<Self> {
        let manifest = String::from_utf8(read(root, "frame.txt")?)?;
        Self::parse(workload, &manifest, |name| read(root, name))
    }

    fn parse(
        workload: Workload,
        manifest: &str,
        mut data: impl FnMut(&str) -> Result<Vec<u8>>,
    ) -> Result<Self> {
        let mut frame = Self::default();
        let mut functions = BTreeMap::new();
        let mut pipelines = BTreeMap::new();
        let mut samplers = BTreeMap::new();
        let mut selected = None;
        let mut missing = false;
        for line in manifest.lines() {
            let words = line.split_ascii_whitespace().collect::<Vec<_>>();
            match words.as_slice() {
                ["command", role, stamp] => {
                    ensure!(!missing, "missing segment for {selected:?}");
                    frame.commands += 1;
                    selected = workload.selects(role).then_some(stamp.parse::<u32>()?);
                    missing = selected.is_some();
                }
                ["delete", _] => {}
                _ if selected.is_none() => continue,
                ["seg", name] => {
                    let stamp = selected.unwrap();
                    ensure!(
                        missing && *name == format!("{stamp}-0.seg"),
                        "invalid segment for {stamp}"
                    );
                    let bytes = data(name)?;
                    let segment = abi::decode(&bytes).with_context(|| format!("decode {name}"))?;
                    ensure!(
                        matches!(
                            (workload, &segment.encoder),
                            (Workload::Blur, Encoder::Compute)
                                | (Workload::Render, Encoder::Render { .. })
                        ),
                        "wrong encoder in {name}"
                    );
                    ensure!(
                        segment.ops.iter().any(|op| matches!(
                            op,
                            Op::Dispatch { .. }
                                | Op::DispatchIndirect { .. }
                                | Op::Render(Cmd::Draw { .. } | Cmd::Indexed { .. })
                        )),
                        "{name} has no draw or dispatch"
                    );
                    frame.raw.push(bytes);
                    frame.segments.push(segment);
                    missing = false;
                }
                ["state", kind, id, name] => {
                    let serial: u32 = name
                        .strip_suffix(".state")
                        .context("bad state file")?
                        .parse()?;
                    ensure!(*name == format!("{serial}.state"), "bad state name");
                    let map = match *kind {
                        "Functions" => &mut functions,
                        "ComputePipelineStates" if workload == Workload::Blur => &mut pipelines,
                        "RenderPipelineStates" if workload == Workload::Render => &mut pipelines,
                        "SamplerStates" if workload == Workload::Render => &mut samplers,
                        _ => bail!("unsupported state {kind}"),
                    };
                    insert(map, id, *name)?;
                }
                ["buf", id, len, "0"] => {
                    let size = len.parse()?;
                    ensure!((1..=256 << 20).contains(&size), "invalid buffer size");
                    insert(&mut frame.buffers, id, size)?;
                }
                [
                    "tex",
                    id,
                    w,
                    h,
                    format,
                    usage,
                    storage,
                    "2",
                    "1",
                    "1",
                    "1",
                    "1",
                ] => {
                    let (width, height) = (w.parse()?, h.parse()?);
                    ensure!(width > 0 && height > 0, "empty texture {id}");
                    let storage = storage.parse()?;
                    ensure!(storage <= 3, "bad storage mode");
                    insert(
                        &mut frame.textures,
                        id,
                        Texture2D {
                            samples: 1,
                            width,
                            height,
                            format: format.parse()?,
                            usage: usage.parse()?,
                            storage,
                            swizzle: [2, 3, 4, 5],
                        },
                    )?;
                }
                _ => bail!("unsupported capture record {line}"),
            }
        }
        ensure!(
            !missing && !frame.segments.is_empty(),
            "no complete {workload:?} workload"
        );
        for (id, name) in functions {
            frame.functions.insert(id, data(name)?);
        }
        for (id, name) in samplers {
            frame.samplers.insert(id, state::sampler(id, &data(name)?)?);
        }
        for (id, name) in pipelines {
            let bytes = data(name)?;
            let check_function = |f| -> Result<()> {
                ensure!(frame.functions.contains_key(&f), "missing function {f}");
                Ok(())
            };
            match workload {
                Workload::Blur => {
                    let f = abi::compute_function(id, &bytes)?;
                    check_function(f)?;
                    frame.kernels.insert(id, f);
                }
                Workload::Render => {
                    let spec =
                        state::pipeline(id, &bytes).with_context(|| format!("pipeline {id}"))?;
                    check_function(spec.vertex)?;
                    if let Some(f) = spec.fragment {
                        check_function(f)?;
                    }
                    frame.graphics.insert(id, spec);
                }
            }
        }
        for (i, segment) in frame.segments.iter().enumerate() {
            frame
                .validate(segment)
                .with_context(|| format!("validate segment {i}"))?;
        }
        Ok(frame)
    }

    fn validate(&self, segment: &Segment) -> Result<()> {
        let mut colors = [None; 8];
        let mut buffers = [[0u64; 31]; 2];
        let size = |id| {
            self.buffers
                .get(&id)
                .copied()
                .map(|v| v as u64)
                .with_context(|| format!("missing buffer {id}"))
        };
        let texture = |id| {
            self.textures
                .get(&id)
                .with_context(|| format!("missing texture {id}"))
        };
        let stage_id = |stage| usize::from(stage == Stage::Fragment);
        for op in &segment.ops {
            match *op {
                Op::UseResources { ref ids, .. } => {
                    for id in ids {
                        ensure!(
                            self.textures.contains_key(id) || self.buffers.contains_key(id),
                            "missing render resource {id}"
                        );
                    }
                }
                Op::Pipeline(id) if segment.encoder == Encoder::Compute => {
                    ensure!(self.kernels.contains_key(&id), "missing pipeline {id}")
                }
                Op::Pipeline(id) => {
                    let spec = self
                        .graphics
                        .get(&id)
                        .with_context(|| format!("missing render pipeline {id}"))?;
                    ensure!(spec.samples == 1, "capture manifest has no sample counts");
                    for (slot, &format) in colors.iter().enumerate() {
                        ensure!(
                            format == spec.colors.get(&slot).map(|c| c.format),
                            "pipeline {id} attachment {slot} mismatch"
                        );
                    }
                }
                Op::Render(Cmd::Color {
                    slot, id, resolve, ..
                }) => {
                    ensure!(
                        resolve.is_none(),
                        "capture manifest has no multisample targets"
                    );
                    let t = texture(id)?;
                    ensure!(t.usage == 0 || t.usage & 4 != 0, "bad target {id}");
                    colors[slot] = Some(t.format);
                }
                Op::Buffer { id, offset, .. } if id != 0 => {
                    ensure!(offset < size(id)?, "bad buffer {id}")
                }
                Op::DispatchIndirect { id, offset, .. } => {
                    let end = offset.checked_add(12).context("indirect range overflow")?;
                    ensure!(end <= size(id)?, "short indirect dispatch buffer {id}");
                }
                Op::Render(Cmd::Buffer {
                    stage, slot, id: 0, ..
                }) => {
                    buffers[stage_id(stage)][slot as usize] = 0;
                }
                Op::Render(Cmd::Buffer {
                    stage,
                    slot,
                    id,
                    offset,
                }) => {
                    let len = size(id)?;
                    ensure!(offset < len, "bad render buffer {id}");
                    buffers[stage_id(stage)][slot as usize] = len;
                }
                Op::Render(Cmd::Offset {
                    stage,
                    slot,
                    offset,
                }) => ensure!(
                    offset < buffers[stage_id(stage)][slot as usize],
                    "unbound or short buffer at slot {slot}"
                ),
                Op::Render(Cmd::Indexed {
                    id,
                    offset,
                    count,
                    wide,
                    ..
                }) => {
                    let end = offset
                        .checked_add(u64::from(count) * if wide { 4 } else { 2 })
                        .context("index range overflow")?;
                    ensure!(end <= size(id)?, "short index buffer {id}");
                }
                Op::Texture { id, .. } | Op::Render(Cmd::Texture { id, .. }) if id != 0 => {
                    texture(id)?;
                }
                Op::Render(Cmd::Sampler { id, .. }) if id != 0 => {
                    ensure!(self.samplers.contains_key(&id), "missing sampler {id}")
                }
                _ => {}
            }
        }
        Ok(())
    }

    // The runtime cannot fetch from the temporary target it uses when
    // mixing a restricted linear attachment with a regular image. One such
    // pass in the selected workload rules out that placement for the ID.
    pub fn mixed_targets(&self) -> BTreeSet<u32> {
        let mut ids = BTreeSet::new();
        for segment in &self.segments {
            let targets = segment.ops.iter().filter_map(|op| match op {
                Op::Render(Cmd::Color { id, .. }) => Some(*id),
                _ => None,
            });
            if targets.clone().nth(1).is_some() {
                ids.extend(targets);
            }
        }
        ids
    }

    pub fn draws(&self) -> usize {
        self.segments
            .iter()
            .flat_map(|s| &s.ops)
            .filter(|op| matches!(op, Op::Render(Cmd::Draw { .. } | Cmd::Indexed { .. })))
            .count()
    }

    /// Decode the original immutable bytes into the warmed storage. The
    /// references were resolved against this same manifest on load.
    pub fn decode_again(&mut self) -> Result<()> {
        for (bytes, segment) in self.raw.iter().zip(&mut self.segments) {
            *segment = abi::decode_with(bytes, std::mem::take(&mut segment.ops))?;
        }
        Ok(())
    }

    pub fn dispatches(&self) -> usize {
        self.segments
            .iter()
            .flat_map(|s| &s.ops)
            .filter(|op| matches!(op, Op::Dispatch { .. } | Op::DispatchIndirect { .. }))
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: &str = "command scene 1
seg 1-0.seg
command blur 2
seg 2-0.seg
state Functions 5 10.state
state ComputePipelineStates 7 11.state
buf 9 1024 0
tex 8 16 16 115 65543 0 2 1 1 1 1
";

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|i| i.to_le_bytes()).collect()
    }

    fn sample(name: &str) -> Result<Vec<u8>> {
        match name {
            "10.state" => Ok(b"test kernel".to_vec()),
            "11.state" => {
                let mut bytes = words(&[11, 24, 7, 7]);
                bytes.extend([1, 0, 4, 5, 0, 0, 0, 0]);
                Ok(bytes)
            }
            "2-0.seg" => {
                #[rustfmt::skip]
                let bytes = words(&[
                    124, 1, 0xd0, 12, 7,
                    0xcb, 28, 0, 1, 9, 512, 0,
                    0xce, 20, 1, 1, 8,
                    0xc8, 56, 1, 0, 1, 0, 1, 0, 64, 0, 1, 0, 1, 0,
                ]);
                Ok(bytes)
            }
            _ => panic!("unexpected read of {name}"),
        }
    }

    #[test]
    fn resolves_only_blur_and_reuses_storage() -> Result<()> {
        let mut frame = Frame::parse(
            Workload::Blur,
            &format!("{FRAME}buf 9 1024 0\ndelete 8"),
            sample,
        )?;
        assert_eq!(frame.commands, 2);
        assert_eq!(frame.segments.len(), 1);
        assert_eq!(frame.dispatches(), 1);
        assert_eq!(frame.functions[&frame.kernels[&7]], b"test kernel");
        assert_eq!(frame.buffers.len(), 1);
        let addr = frame.segments[0].ops.as_ptr();
        frame.decode_again()?;
        assert_eq!(frame.segments[0].ops.as_ptr(), addr);
        assert_eq!(frame.segments[0].ops, abi::decode(&sample("2-0.seg")?)?.ops);
        Ok(())
    }

    #[test]
    fn rejects_inconsistent_manifest_before_gpu_setup() {
        for text in [
            FRAME.replace("blur", "scene"),
            FRAME.replace("seg 2-0.seg", ""),
            FRAME.replace("2-0.seg", "../2-0.seg"),
            FRAME.replace("10.state", "../10.state"),
            FRAME.replace("Functions 5", "Functions 4"),
            FRAME.replace("buf 9", "buf 3"),
            FRAME.replace("1024", "512"),
            FRAME.replace("tex 8", "tex 4"),
            FRAME.replace("tex 8 16", "tex 8 0"),
            format!("{FRAME}buf 9 2048 0"),
            format!("{FRAME}seg 2-0.seg"),
            format!("{FRAME}command blur 3"),
        ] {
            assert!(
                Frame::parse(Workload::Blur, &text, sample).is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn rejects_missing_data_or_no_work() {
        assert!(Frame::parse(Workload::Blur, FRAME, |_| bail!("missing file")).is_err());
        for segment in [words(&[20, 1, 0xd0, 12, 7]), words(&[8, 2])] {
            assert!(Frame::parse(Workload::Blur, FRAME, |_| Ok(segment.clone())).is_err());
        }
    }

    const RENDER: &str = "command tile 4
seg 4-0.seg
command last 5
seg 5-0.seg
state Functions 10 10.state
state Functions 11 11.state
state RenderPipelineStates 9 9.state
tex 2 256 256 80 5 0 2 1 1 1 1
buf 3 134 0
";
    fn render_data(name: &str) -> Result<Vec<u8>> {
        use crate::check::draw;
        match name {
            "10.state" | "11.state" => Ok(vec![0]),
            "9.state" => Ok(draw::pipeline()),
            "5-0.seg" => Ok(draw::segment(256, 256, [0, 0, 16, 32], false, true)),
            _ => panic!("unexpected read of {name}"),
        }
    }
    #[test]
    fn validates_render_bindings_and_skips_entire_tile_pass() -> Result<()> {
        let mut f = Frame::parse(Workload::Render, RENDER, render_data)?;
        assert_eq!((f.commands, f.segments.len(), f.draws()), (2, 1, 1));
        let ptr = f.segments[0].ops.as_ptr();
        f.decode_again()?;
        assert_eq!(ptr, f.segments[0].ops.as_ptr());
        for bad in [
            RENDER.replace(" 134 ", " 133 "),
            RENDER.replace(" 80 ", " 115 "),
            RENDER.replace("tex 2 ", "tex 20 "),
            RENDER.replace("Functions 10", "Functions 12"),
            RENDER.replace("RenderPipelineStates", "ComputePipelineStates"),
        ] {
            assert!(
                Frame::parse(Workload::Render, &bad, render_data).is_err(),
                "{bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn mixed_targets_are_conservative_across_passes() -> Result<()> {
        let mut f = Frame::parse(Workload::Render, RENDER, render_data)?;
        assert!(f.mixed_targets().is_empty());
        let mut bytes = render_data("5-0.seg")?;
        bytes[152..156].copy_from_slice(&15u32.to_le_bytes());
        f.segments.push(abi::decode(&bytes)?);
        assert_eq!(f.mixed_targets(), BTreeSet::from([2, 15]));
        Ok(())
    }
}
