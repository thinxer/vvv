//! Translate the validated PVG state into the C1 backend.
use super::{Gpu, IndexLease, State, ordered, rt};
use crate::abi::{
    Op,
    render::{Cmd, Load, Stage},
    state::{Pipeline, Sampler},
};
use anyhow::{Context, Result, bail, ensure};
use metal2vulkan::pipeline::{VertexAttributeDescriptor, VertexBufferLayoutDescriptor};

fn viewport([origin_x, origin_y, width, height, znear, zfar]: [f64; 6]) -> rt::Viewport {
    rt::Viewport {
        origin_x,
        origin_y,
        width,
        height,
        znear,
        zfar,
    }
}

fn scissor([x, y, width, height]: [u64; 4]) -> rt::ScissorRect {
    rt::ScissorRect {
        x,
        y,
        width,
        height,
    }
}

pub(super) struct Graphics {
    state: RenderState,
    pub(super) ordered: Option<ordered::Variant>,
    pub(super) vertex: super::arguments::Shader,
    pub(super) fragment: Option<super::arguments::Shader>,
}

enum RenderState {
    Fixed(State<rt::RenderPipelineState>),
    Discard(Box<Discard>),
}

// WebKit validates indirect draws with a vertex-only pipeline in the
// application's render pass. It has rasterization disabled and specifies
// no targets. Vulkan still requires the formats of the active attachments.
struct Discard {
    descriptor: rt::RenderPipelineDescriptor,
    variants: std::cell::RefCell<Vec<(Targets, State<rt::RenderPipelineState>)>>,
}

#[derive(Default, PartialEq, Eq)]
struct Targets {
    colors: [Option<rt::PixelFormat>; 8],
    depth: Option<rt::PixelFormat>,
    stencil: Option<rt::PixelFormat>,
    samples: u32,
}
impl Targets {
    fn new(pass: &rt::RenderPassDescriptor) -> Self {
        let mut samples = pass.default_raster_sample_count;
        let mut format = |t: &Option<rt::Texture>| {
            t.as_ref().map(|t| {
                let d = t.descriptor();
                samples = d.sample_count;
                d.pixel_format
            })
        };
        let colors = std::array::from_fn(|i| format(&pass.color_attachments[i].texture));
        let depth = format(&pass.depth_attachment.texture);
        let stencil = format(&pass.stencil_attachment.texture);
        Self {
            colors,
            depth,
            stencil,
            samples,
        }
    }
}

impl State<rt::RenderPipelineState> {
    pub(super) fn tagged(
        id: u32,
        object: rt::RenderPipelineState,
        slots: Vec<IndexLease>,
    ) -> Result<Self, rt::Error> {
        // Guest IDs are reused across tasks and boots. Include a prefix of
        // the already computed pipeline digest in the fault history so a
        // replay can be compared with the original draw, even after teardown.
        let [a, b, c, d, ..] = object.content_digest()?;
        let prefix = u32::from_be_bytes([a, b, c, d]);
        object.set_tag((u64::from(prefix) << 32) | u64::from(id));
        Ok(Self {
            object,
            _slots: slots,
        })
    }
}

impl Gpu {
    fn compile_render(
        &self,
        id: u32,
        desc: &rt::RenderPipelineDescriptor,
    ) -> Result<State<rt::RenderPipelineState>> {
        let mut slots = Vec::new();
        let object = self
            .device
            .new_render_pipeline_state(desc, |s| self.sampler_ids(&mut slots, s.len()))?;
        Ok(State::tagged(id, object, slots)?)
    }

    fn bind_pipeline(
        &self,
        encoder: &mut rt::RenderCommandEncoder,
        id: u32,
        pass: &rt::RenderPassDescriptor,
    ) -> Result<()> {
        let graphics = self
            .graphics
            .get(&id)
            .with_context(|| format!("missing render pipeline {id}"))?;
        match &graphics.state {
            RenderState::Fixed(state) => encoder.set_render_pipeline_state(state)?,
            RenderState::Discard(discard) => {
                let formats = Targets::new(pass);
                let mut variants = discard.variants.borrow_mut();
                if let Some((_, state)) = variants.iter().find(|(key, _)| *key == formats) {
                    encoder.set_render_pipeline_state(state)?;
                } else {
                    let mut desc = discard.descriptor.clone();
                    desc.color_attachments = formats
                        .colors
                        .map(|f| f.map(rt::ColorAttachmentDescriptor::new));
                    desc.depth_format = formats.depth;
                    desc.stencil_format = formats.stencil;
                    desc.raster_sample_count = formats.samples;
                    let state = self
                        .compile_render(id, &desc)
                        .context("vertex-only validation pipeline")?;
                    encoder.set_render_pipeline_state(&state)?;
                    variants.push((formats, state));
                }
            }
        }
        Ok(())
    }

    pub fn tests(&mut self, id: u32, spec: crate::abi::state::Tests) -> Result<()> {
        let face = |f: Option<crate::abi::state::Face>| -> Result<rt::StencilDescriptor> {
            let Some(f) = f else {
                return Ok(Default::default());
            };
            let mut d = rt::StencilDescriptor::default();
            d.stencil_compare_function = f.compare.try_into()?;
            d.stencil_failure_operation = f.fail.try_into()?;
            d.depth_failure_operation = f.depth_fail.try_into()?;
            d.depth_stencil_pass_operation = f.pass.try_into()?;
            d.read_mask = f.read;
            d.write_mask = f.write;
            Ok(d)
        };
        let mut desc = rt::DepthStencilDescriptor::default();
        desc.depth_compare_function = spec.compare.try_into()?;
        desc.depth_write_enabled = spec.write;
        desc.front_face_stencil = face(spec.front)?;
        desc.back_face_stencil = face(spec.back)?;
        self.tests
            .insert(id, self.device.new_depth_stencil_state(&desc));
        Ok(())
    }
    pub fn sampler(&mut self, id: u32, sampler: Sampler) -> Result<()> {
        ensure!(!self.samplers.contains_key(&id), "duplicate sampler {id}");
        let mut desc = rt::SamplerDescriptor::new();
        desc.normalized_coordinates = sampler.normalized;
        desc.lod_average = sampler.lod_average;
        desc.lod_min_clamp = sampler.lod_min;
        desc.lod_max_clamp = sampler.lod_max;
        desc.min_filter = sampler.min.try_into()?;
        desc.mag_filter = sampler.mag.try_into()?;
        desc.mip_filter = sampler.mip.try_into()?;
        desc.s_address_mode = sampler.address[0].try_into()?;
        desc.t_address_mode = sampler.address[1].try_into()?;
        desc.r_address_mode = sampler.address[2].try_into()?;
        desc.compare_function = sampler.compare.try_into()?;
        desc.border_color = sampler.border.try_into()?;
        desc.max_anisotropy = sampler.anisotropy;
        let lease = self.index(rt::IndexClass::Sampler)?;
        self.samplers.insert(
            id,
            State {
                object: self.device.new_sampler_state(&desc, lease.0)?,
                _slots: vec![lease],
            },
        );
        Ok(())
    }

    pub fn render_pipeline(
        &mut self,
        id: u32,
        spec: &Pipeline,
        vertex: &[u8],
        fragment: Option<&[u8]>,
    ) -> Result<()> {
        self.render_with_fragment(id, spec, vertex, fragment.map(Self::stage).transpose()?)
    }

    /// The public offline fixtures include LLVM bitcode for framebuffer
    /// fetch. Live pipelines continue to require Metal library containers.
    pub(crate) fn check_air_pipeline(
        &mut self,
        id: u32,
        spec: &Pipeline,
        vertex: &[u8],
        air: &[u8],
    ) -> Result<()> {
        let fragment = Self::library_stage(rt::Library::from_air(air)?)?;
        self.render_with_fragment(id, spec, vertex, Some(fragment))
    }

    fn render_with_fragment(
        &mut self,
        id: u32,
        spec: &Pipeline,
        vertex: &[u8],
        fragment: Option<rt::StageSource>,
    ) -> Result<()> {
        ensure!(
            !self.graphics.contains_key(&id),
            "duplicate render pipeline {id}"
        );
        let mut desc = rt::RenderPipelineDescriptor::new(Self::stage(vertex)?);
        desc.raster_sample_count = spec.samples;
        desc.rasterization_enabled = !spec.rasterization_disabled;
        desc.alpha_to_coverage = spec.alpha_to_coverage;
        desc.support_indirect_command_buffers = spec.indirect;
        desc.input_primitive_topology = spec.topology.try_into()?;
        if spec.depth != 0 {
            desc.depth_format = Some(spec.depth.try_into()?);
        }
        if spec.stencil != 0 {
            desc.stencil_format = Some(spec.stencil.try_into()?);
        }
        desc.fragment = fragment;
        for (&slot, c) in &spec.colors {
            let mut color = rt::ColorAttachmentDescriptor::new(c.format.try_into()?);
            color.blending_enabled = c.blend;
            color.source_rgb_blend_factor = c.src_rgb.try_into()?;
            color.source_alpha_blend_factor = c.src_alpha.try_into()?;
            color.rgb_blend_operation = c.rgb_op.try_into()?;
            color.alpha_blend_operation = c.alpha_op.try_into()?;
            color.destination_rgb_blend_factor = c.dst_rgb.try_into()?;
            color.destination_alpha_blend_factor = c.dst_alpha.try_into()?;
            color.write_mask = c.mask.try_into()?;
            *desc
                .color_attachments
                .get_mut(slot)
                .context("bad color slot")? = Some(color);
        }
        if !spec.attributes.is_empty() {
            let mut v = rt::VertexDescriptor::new();
            for (&slot, a) in &spec.attributes {
                v.attributes.insert(
                    slot,
                    VertexAttributeDescriptor::new(a.format.try_into()?, a.offset, a.buffer),
                );
            }
            for (&slot, layout) in &spec.layouts {
                let mut desc = VertexBufferLayoutDescriptor::new(Some(layout.stride));
                desc.step_function = layout.step.try_into()?;
                desc.step_rate = layout.rate;
                v.layouts.insert(slot, desc);
            }
            desc.vertex_descriptor = Some(v);
        }
        let state = if spec.rasterization_disabled
            && spec.colors.is_empty()
            && spec.depth == 0
            && spec.stencil == 0
        {
            RenderState::Discard(Box::new(Discard {
                descriptor: desc.clone(),
                variants: Default::default(),
            }))
        } else {
            RenderState::Fixed(
                self.compile_render(id, &desc)
                    .with_context(|| format!("compile render pipeline {id}"))?,
            )
        };
        let ordered = match &state {
            RenderState::Fixed(original) if self.ordered.is_some() => {
                ordered::Variant::new(spec, &desc, original)
            }
            _ => None,
        };
        self.graphics.insert(
            id,
            Graphics {
                state,
                ordered,
                vertex: super::arguments::Shader::new(desc.vertex),
                fragment: desc.fragment.map(super::arguments::Shader::new),
            },
        );
        Ok(())
    }

    pub(super) fn render(
        &self,
        cb: &rt::CommandBuffer,
        width: u32,
        height: u32,
        ops: &[Op],
    ) -> Result<()> {
        let mut pass = rt::RenderPassDescriptor {
            render_target_width: width,
            render_target_height: height,
            ..Default::default()
        };
        let mut commands = ops.iter().peekable();
        let load = |action| match action {
            1 => rt::LoadAction::Load,
            2 => rt::LoadAction::Clear,
            _ => rt::LoadAction::DontCare,
        };
        let store_action = |store| {
            if store {
                rt::StoreAction::Store
            } else {
                rt::StoreAction::DontCare
            }
        };
        if let Some(&&Op::Render(Cmd::Depth {
            id,
            load: action,
            store,
            clear,
        })) = commands.peek()
        {
            let a = &mut pass.depth_attachment;
            a.texture = Some(self.image(id)?.clone());
            a.load_action = load(action);
            a.store_action = store_action(store);
            a.clear_depth = clear;
            commands.next();
        }
        if let Some(&&Op::Render(Cmd::Stencil {
            id,
            load: action,
            store,
            clear,
        })) = commands.peek()
        {
            let a = &mut pass.stencil_attachment;
            a.texture = Some(self.image(id)?.clone());
            a.load_action = load(action);
            a.store_action = store_action(store);
            a.clear_stencil = clear;
            commands.next();
        }
        while let Some(&&Op::Render(Cmd::Color {
            slot,
            location,
            id,
            load,
            store,
            resolve,
        })) = commands.peek()
        {
            let target = pass
                .color_attachments
                .get_mut(slot)
                .context("bad attachment slot")?;
            [target.level, target.slice, target.depth_plane] = location.map(u32::from);
            target.texture = Some(self.image(id)?.clone());
            target.resolve_texture = resolve.map(|id| self.image(id).cloned()).transpose()?;
            target.store_action = match (store, resolve.is_some()) {
                (false, false) => rt::StoreAction::DontCare,
                (true, false) => rt::StoreAction::Store,
                (false, true) => rt::StoreAction::MultisampleResolve,
                (true, true) => rt::StoreAction::StoreAndMultisampleResolve,
            };
            target.load_action = match load {
                Load::Discard => rt::LoadAction::DontCare,
                Load::Preserve => rt::LoadAction::Load,
                Load::Clear([red, green, blue, alpha]) => {
                    target.clear_color = rt::ClearColor {
                        red,
                        green,
                        blue,
                        alpha,
                    };
                    rt::LoadAction::Clear
                }
            };
            commands.next();
        }
        if let Some(&&Op::Render(Cmd::RasterSamples(n))) = commands.peek() {
            pass.default_raster_sample_count = n;
            commands.next();
        }
        if let Some(&&Op::Render(Cmd::VisibilityBuffer(id))) = commands.peek() {
            pass.visibility_result_buffer = Some(self.buffer(id)?.clone());
            commands.next();
        }
        let attachments = &ops[..ops.len() - commands.len()];
        #[cfg(pvg_linear)]
        self.select_attachments(attachments, &ops[attachments.len()..], &mut pass)?;
        let target = self.ordered_target(ops, true);
        if let Some(image) = target {
            // The missing color no longer supplies the sample count or
            // clips a requested render area to the storage image bounds.
            let extent = |requested: u32, size| {
                if requested == 0 {
                    size
                } else {
                    requested.min(size)
                }
            };
            pass.default_raster_sample_count = 1;
            pass.render_target_width = extent(width, image.descriptor().width);
            pass.render_target_height = extent(height, image.descriptor().height);
            pass.color_attachments[0] = Default::default();
        }
        let mut encoder = cb.render_command_encoder(&pass)?;
        if let Some(image) = target {
            encoder.set_fragment_texture(Some(image), ordered::SLOT)?;
            encoder.use_resource(rt::Resource::Texture(image), super::resource_usage(3)?)?;
        }
        let mut wrote_texture = false;
        for op in commands {
            match *op {
                Op::Pipeline(id) if target.is_some() => {
                    let variant = self.graphics[&id]
                        .ordered
                        .as_ref()
                        .context("missing ordered variant")?;
                    // Interlock orders accesses to the same pixel. A pass
                    // can also copy color into a second texture and then
                    // read a different pixel from it in the next draw.
                    if wrote_texture || variant.writes_texture {
                        encoder.memory_barrier()?;
                    }
                    wrote_texture = variant.writes_texture;
                    encoder.set_render_pipeline_state(
                        variant.state().context("ordered pipeline unavailable")?,
                    )?;
                }
                Op::Pipeline(id) => self.bind_pipeline(&mut encoder, id, &pass)?,
                Op::UpdateFence(id) => encoder.update_fence(self.fence(id)?)?,
                Op::WaitForFence(id) => encoder.wait_for_fence(self.fence(id)?)?,
                Op::UseResources { ref ids, usage, .. } => {
                    let access = super::resource_usage(usage)?;
                    for &id in ids {
                        // A paged texture owns a backing buffer with the same
                        // guest ID. The shader reaches the texture in this case.
                        let resource = if self.textures.contains_key(&id) {
                            rt::Resource::Texture(self.render_image(id, attachments, &pass)?)
                        } else {
                            rt::Resource::Buffer(self.buffer(id)?)
                        };
                        encoder.use_resource(resource, access)?;
                    }
                }
                Op::Arguments {
                    stage: Some(stage),
                    slot,
                    ref bytes,
                } => match stage {
                    Stage::Vertex => encoder.set_vertex_bytes(bytes, slot)?,
                    Stage::Fragment => encoder.set_fragment_bytes(bytes, slot)?,
                },
                Op::Render(ref cmd) => self
                    .render_command(&mut encoder, cmd, attachments, &pass)
                    .with_context(|| format!("render command {cmd:?}"))?,
                _ => bail!("non-render operation"),
            }
        }
        encoder.end_encoding();
        Ok(())
    }

    // GB10 cannot read a linear attachment through the feedback layout.
    // Keep the general image for the entire pass if a draw could need a
    // shadow copy. A pipeline fetch and an explicit binding are independent.
    #[cfg(pvg_linear)]
    pub(super) fn pass_without_feedback(&self, attachments: &[Op], commands: &[Op]) -> bool {
        let target = |id| {
            attachments
                .iter()
                .any(|op| matches!(op, Op::Render(Cmd::Color { id: color, .. }) if *color == id))
        };
        commands.iter().all(|op| match op {
            Op::Pipeline(id) => matches!(
                self.graphics.get(id).map(|g| &g.state),
                Some(RenderState::Fixed(state)) if !state.fetches_color()
            ),
            Op::Render(Cmd::Texture { id, .. }) => !target(*id),
            Op::UseResources { ids, .. } => !ids.iter().copied().any(target),
            // An immutable argument table can hold a texture handle.
            Op::Arguments { .. } => false,
            _ => true,
        })
    }

    fn render_command(
        &self,
        encoder: &mut rt::RenderCommandEncoder,
        cmd: &Cmd,
        attachments: &[Op],
        pass: &rt::RenderPassDescriptor,
    ) -> Result<()> {
        match *cmd {
            Cmd::RasterSamples(_) | Cmd::VisibilityBuffer(_) => bail!("late render pass state"),
            Cmd::Visibility { mode, offset } => {
                let mode = match mode {
                    0 => rt::VisibilityResultMode::Disabled,
                    1 => rt::VisibilityResultMode::Boolean,
                    2 => rt::VisibilityResultMode::Counting,
                    _ => bail!("bad visibility mode"),
                };
                encoder.set_visibility_result_mode(mode, offset)?;
            }
            Cmd::IndirectDraw {
                primitive,
                id,
                offset,
                index,
            } => {
                let args = self.buffer(id)?;
                let bytes = if index.is_some() { 20 } else { 16 };
                ensure!(
                    offset
                        .checked_add(bytes)
                        .is_some_and(|end| end <= args.length()),
                    "short indirect draw arguments"
                );
                let primitive = primitive.try_into()?;
                if let Some((indices, start, wide)) = index {
                    let buffer = self.buffer(indices)?;
                    ensure!(start < buffer.length(), "indirect index buffer offset");
                    encoder.draw_indexed_primitives_indirect(
                        primitive,
                        rt::IndexBuffer {
                            buffer,
                            offset: start,
                            index_type: if wide {
                                rt::IndexType::UInt32
                            } else {
                                rt::IndexType::UInt16
                            },
                        },
                        args,
                        offset,
                    )?;
                } else {
                    encoder.draw_primitives_indirect(primitive, args, offset)?;
                }
            }
            Cmd::Barrier => encoder.memory_barrier()?,
            Cmd::BlendColor([r, g, b, a]) => encoder.set_blend_color(r, g, b, a),
            Cmd::Cull(mode) => encoder.set_cull_mode(mode.try_into()?),
            Cmd::DepthBias(bias, slope, clamp) => encoder.set_depth_bias(bias, slope, clamp),
            Cmd::DepthClip(mode) => encoder.set_depth_clip_mode(mode.try_into()?)?,
            Cmd::TriangleFill(mode) => encoder.set_triangle_fill_mode(mode.try_into()?)?,
            Cmd::Winding(mode) => encoder.set_front_facing_winding(mode.try_into()?),
            Cmd::Tests(id) => encoder.set_depth_stencil_state(if id == 0 {
                None
            } else {
                Some(self.tests.get(&id).context("missing depth state")?)
            })?,
            Cmd::Reference(front, back) => {
                encoder.set_stencil_front_back_reference_value(front, back)
            }
            Cmd::Execute { .. } => bail!("unresolved indirect commands"),
            Cmd::Depth { .. } | Cmd::Stencil { .. } | Cmd::Color { .. } => bail!("late attachment"),
            Cmd::Viewport(view) => encoder.set_viewport(viewport(view))?,
            Cmd::Viewports(ref views) => {
                let views: Vec<_> = views.iter().copied().map(viewport).collect();
                encoder.set_viewports(&views)?;
            }
            Cmd::Scissor(rect) => encoder.set_scissor_rect(scissor(rect)),
            Cmd::Scissors(ref rects) => {
                let rects: Vec<_> = rects.iter().copied().map(scissor).collect();
                encoder.set_scissor_rects(&rects)?;
            }
            Cmd::Buffer {
                stage,
                slot,
                id,
                offset,
            } => {
                let buffer = self.bound_buffer(id, offset)?;
                match stage {
                    Stage::Vertex => encoder.set_vertex_buffer(buffer, offset, slot)?,
                    Stage::Fragment => encoder.set_fragment_buffer(buffer, offset, slot)?,
                }
            }
            Cmd::Offset {
                stage,
                slot,
                offset,
            } => match stage {
                Stage::Vertex => encoder.set_vertex_buffer_offset(offset, slot)?,
                Stage::Fragment => encoder.set_fragment_buffer_offset(offset, slot)?,
            },
            Cmd::Sampler {
                stage,
                slot,
                id,
                lod,
            } => {
                let sampler = self.bound_sampler(id)?;
                match (stage, lod) {
                    (Stage::Vertex, None) => encoder.set_vertex_sampler_state(sampler, slot)?,
                    (Stage::Fragment, None) => encoder.set_fragment_sampler_state(sampler, slot)?,
                    (Stage::Vertex, Some((min, max))) => {
                        encoder
                            .set_vertex_sampler_state_with_lod_clamps(sampler, min, max, slot)?;
                    }
                    (Stage::Fragment, Some((min, max))) => {
                        encoder
                            .set_fragment_sampler_state_with_lod_clamps(sampler, min, max, slot)?;
                    }
                }
            }
            Cmd::Texture { stage, slot, id } => {
                let image = (id != 0)
                    .then(|| self.render_image(id, attachments, pass))
                    .transpose()?;
                match stage {
                    Stage::Vertex => encoder.set_vertex_texture(image, slot)?,
                    Stage::Fragment => encoder.set_fragment_texture(image, slot)?,
                }
            }
            Cmd::Draw {
                primitive,
                start,
                count,
                instances,
                base_instance,
            } => encoder.draw_primitives(
                primitive.try_into()?,
                start,
                count,
                instances,
                base_instance,
            )?,
            Cmd::Indexed {
                base_vertex,
                base_instance,
                instances,
                primitive,
                id,
                offset,
                count,
                wide,
            } => {
                let buffer = self.buffer(id)?;
                let index_type = if wide {
                    rt::IndexType::UInt32
                } else {
                    rt::IndexType::UInt16
                };
                encoder.draw_indexed_primitives(
                    primitive.try_into()?,
                    count,
                    rt::IndexBuffer {
                        buffer,
                        offset,
                        index_type,
                    },
                    instances,
                    base_vertex,
                    base_instance,
                )?;
            }
        }
        Ok(())
    }
}
