use super::{Gpu, State, rt};
use crate::abi::render::Stage;
use anyhow::{Context, Result, bail, ensure};
use metal2vulkan::bind::{ArgumentLayoutError, ArgumentType};
use std::{
    cell::{OnceCell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

pub(super) struct Kernel {
    pub(super) state: State<rt::ComputePipelineState>,
    pub(super) function: Shader,
}

pub(super) struct Shader {
    desc: rt::StageSource,
    may_use_tables: OnceCell<bool>,
    layouts: RefCell<BTreeMap<u32, Option<Rc<Table>>>>,
}
impl Shader {
    pub(super) fn new(desc: rt::StageSource) -> Self {
        Self {
            desc,
            may_use_tables: OnceCell::new(),
            layouts: Default::default(),
        }
    }
    pub(super) fn descriptor(&self) -> Result<&rt::FunctionDescriptor> {
        match &self.desc {
            rt::StageSource::Function(f) => Ok(f),
            _ => bail!("expected Metal function"),
        }
    }
    // Only a negative answer bypasses per-slot reflection. Include parameters
    // gated by function constants and let layout() handle specialization.
    fn may_use_tables(&self) -> bool {
        *self.may_use_tables.get_or_init(|| {
            use metal2vulkan_air::{abi::ParamRole, budget::Meter};
            let Ok(desc) = self.descriptor() else {
                return true;
            };
            let mut meter = Meter::new(&metal2vulkan::Budget::standard());
            let Ok(decoded) = metal2vulkan_air::decode(desc.function.bitcode(), &mut meter) else {
                return true;
            };
            decoded.abi.entries.is_empty()
                || decoded.abi.entries.iter().any(|entry| {
                    entry
                        .params
                        .iter()
                        .any(|param| matches!(param.role, ParamRole::ArgumentBuffer(_)))
                })
        })
    }
    fn layout(&self, slot: u32) -> Result<Option<Rc<Table>>> {
        if let Some(layout) = self.layouts.borrow().get(&slot) {
            return Ok(layout.clone());
        }
        let desc = self.descriptor()?;
        let layout = match desc.function.argument_buffer_layout(
            slot,
            &desc.constants,
            &metal2vulkan::Budget::standard(),
        ) {
            Ok(layout) => {
                ensure!(
                    (1..=4096).contains(&layout.encoded_length)
                        && layout.alignment.is_power_of_two(),
                    "bad argument layout"
                );
                let mut fields = Vec::new();
                // WebKit can omit RFLT, and full Metal reflection can fail on
                // other parameters. Read the pointee sizes directly from AIR.
                let sizes = if layout.members.iter().any(|m| m.ty == ArgumentType::Buffer) {
                    pointer_sizes(&desc.function, slot)?
                } else {
                    BTreeMap::new()
                };
                let mut end = 0;
                for m in layout.members {
                    ensure!(
                        m.count == 1 && m.layout.is_none() && m.offset >= end,
                        "unsupported compound argument at {}",
                        m.offset
                    );
                    end = m.offset.checked_add(m.size).context("argument overflow")?;
                    ensure!(end <= layout.encoded_length, "short argument layout");
                    if m.ty == ArgumentType::Constant {
                        continue;
                    }
                    ensure!(m.size == 8, "invalid argument width");
                    let kind = match m.ty {
                        ArgumentType::Buffer => Kind::Buffer(sizes.get(&m.offset).copied()),
                        ArgumentType::Texture => Kind::Texture,
                        ArgumentType::Sampler => Kind::Sampler,
                        _ => bail!("unsupported argument type {:?}", m.ty),
                    };
                    fields.push((m.offset as usize, kind));
                }
                Some(Rc::new(Table {
                    len: layout.encoded_length,
                    align: layout.alignment,
                    fields,
                }))
            }
            Err(ArgumentLayoutError::NoArgumentBuffer { .. }) => None,
            Err(error) => bail!("argument slot {slot}: {error:?}"),
        };
        self.layouts.borrow_mut().insert(slot, layout.clone());
        Ok(layout)
    }
}
impl Gpu {
    // A missing pipeline in a lookahead packet needs ordinary processing.
    pub(crate) fn may_use_tables(&self, id: u32, render: bool) -> bool {
        if render {
            self.graphics.get(&id).is_none_or(|g| {
                g.vertex.may_use_tables() || g.fragment.as_ref().is_some_and(Shader::may_use_tables)
            })
        } else {
            self.pipelines
                .get(&id)
                .is_none_or(|k| k.function.may_use_tables())
        }
    }

    pub(super) fn shader(&self, id: u32, stage: Option<Stage>) -> Result<Option<&Shader>> {
        if let Some(stage) = stage {
            let g = self
                .graphics
                .get(&id)
                .context("missing graphics pipeline")?;
            Ok(match stage {
                Stage::Vertex => Some(&g.vertex),
                Stage::Fragment => g.fragment.as_ref(),
            })
        } else {
            Ok(Some(
                &self
                    .pipelines
                    .get(&id)
                    .context("missing compute pipeline")?
                    .function,
            ))
        }
    }
    pub(crate) fn argument_table(
        &self,
        pipeline: u32,
        stage: Option<Stage>,
        slot: u32,
    ) -> Result<Option<Rc<Table>>> {
        match self.shader(pipeline, stage)? {
            Some(s) => s.layout(slot),
            None => Ok(None),
        }
    }
    pub(crate) fn indirect_resource(&self, id: u32) -> Result<Resource> {
        if self.textures.contains_key(&id) {
            Ok(Resource::Texture(self.texture_host_info(id)?[0]))
        } else {
            let b = self.buffer(id)?;
            Ok(Resource::Buffer {
                base: b.gpu_address(),
                len: b.length(),
            })
        }
    }
    pub(crate) fn has_sampler(&self, handle: u64) -> bool {
        handle != 0
            && self
                .samplers
                .values()
                .any(|s| s.gpu_resource_id().to_bits() == handle)
    }
}
pub(crate) enum Resource {
    Buffer { base: u64, len: u64 },
    Texture(u64),
}
pub(crate) struct Table {
    pub len: u64,
    pub align: u64,
    pub fields: Vec<(usize, Kind)>,
}
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Buffer(Option<(u64, u64)>),
    Texture,
    Sampler,
}

fn pointer_sizes(
    function: &metal2vulkan::library::Function,
    slot: u32,
) -> Result<BTreeMap<u64, (u64, u64)>> {
    use metal2vulkan_air::{
        abi::{AbiInt, MemberKind, ParamRole},
        budget::Meter,
    };
    let mut meter = Meter::new(&metal2vulkan::Budget::standard());
    let abi = metal2vulkan_air::decode(function.bitcode(), &mut meter)?.abi;
    let entry = match abi.entries.as_slice() {
        [e] => e,
        entries => entries
            .iter()
            .find(|e| e.name.to_string() == function.info().name)
            .context("missing AIR entry")?,
    };
    let mut sizes = BTreeMap::new();
    for param in &entry.params {
        let ParamRole::ArgumentBuffer(buffer) = &param.role else {
            continue;
        };
        if buffer.location.index != AbiInt::Const(slot) {
            continue;
        }
        let index = buffer
            .layout
            .context("missing indirect buffer structure")?
            .0;
        let info = abi
            .structs
            .get(index as usize)
            .context("bad AIR structure")?;
        for member in &info.members {
            let MemberKind::Indirect(arg) = &member.kind else {
                continue;
            };
            let ParamRole::Buffer(b) = &arg.role else {
                continue;
            };
            if let (Some(size), Some(align)) = (arg.ty.size.or(b.buffer_size), arg.ty.align) {
                ensure!(
                    sizes
                        .insert(
                            u64::from(member.offset),
                            (u64::from(size), u64::from(align))
                        )
                        .is_none(),
                    "duplicate argument member"
                );
            }
        }
    }
    Ok(sizes)
}
