//! Keep small damage on a shared color surface in guest RAM. Vulkan on
//! GB10 cannot use a linear image as a feedback attachment. A second
//! pipeline reads and writes the pixel through a storage image under
//! ordered fragment interlock. Keep the original pipeline and image for
//! every pass that cannot use this representation from start to finish.
use super::{Backing, Gpu, IndexLease, State, rt};
use crate::abi::{
    Op,
    render::{Cmd, Load, Stage},
    state::Pipeline,
};
use metal2vulkan::pipeline::OrderedColor;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    time::Duration,
};

pub(super) const SLOT: u32 = OrderedColor::SLOT;
type Ready = OnceLock<Option<State<rt::RenderPipelineState>>>;

pub(super) struct Variant {
    pending: Cell<Option<Box<rt::RenderPipelineDescriptor>>>,
    samplers: usize,
    ready: Arc<Ready>,
    pub writes_texture: bool,
}

// Only the two compositor operations with all four channels enabled.
// Other attachment reads, writes and shader outputs also have to pass
// the compiler and runtime checks on the specialized pipeline.
fn operation(spec: &Pipeline) -> Option<OrderedColor> {
    if spec.rasterization_disabled
        || spec.samples != 1
        || spec.alpha_to_coverage
        || spec.depth != 0
        || spec.stencil != 0
        || spec
            .colors
            .iter()
            .any(|(&i, c)| i != 0 && (i != 1 || c.mask != 0))
    {
        return None;
    }
    let c = spec.colors.get(&0)?;
    if c.format != rt::PixelFormat::RGBA16Float as u32 || c.mask != 15 {
        return None;
    }
    if !c.blend {
        return Some(OrderedColor::Replace);
    }
    // Add with One and OneMinusSourceAlpha for both RGB and alpha.
    (c.src_rgb == 1
        && c.src_alpha == 1
        && c.dst_rgb == 5
        && c.dst_alpha == 5
        && c.rgb_op == 0
        && c.alpha_op == 0)
        .then_some(OrderedColor::SourceOver)
}

impl Variant {
    pub fn new(
        spec: &Pipeline,
        desc: &rt::RenderPipelineDescriptor,
        original: &State<rt::RenderPipelineState>,
    ) -> Option<Self> {
        desc.fragment.as_ref()?;
        let op = operation(spec)?;
        let writes_texture = original.ordered_color_access()?;
        let mut desc = Box::new(desc.clone());
        desc.color_attachments[0] = None;
        desc.ordered_color = Some(op);
        Some(Self {
            pending: Cell::new(Some(desc)),
            samplers: original._slots.len(),
            ready: Arc::default(),
            writes_texture,
        })
    }

    fn request(&self, gpu: &Gpu, compiler: &Compiler, id: u32) {
        let Some(desc) = self.pending.take() else {
            return;
        };
        let mut slots = Vec::new();
        let Ok(ids) = gpu.sampler_ids(&mut slots, self.samplers) else {
            let _ = self.ready.set(None);
            return;
        };
        let job = Job {
            id,
            desc,
            slots,
            ids,
            reply: Arc::downgrade(&self.ready),
        };
        if let Some(tx) = compiler.tx.borrow().as_ref()
            && let Err(TrySendError::Full(job)) = tx.try_send(job)
        {
            // A burst of new shaders must never block recording. Retry
            // on the next eligible pass, returning the leases meanwhile.
            self.pending.set(Some(job.desc));
        }
    }

    pub fn state(&self) -> Option<&rt::RenderPipelineState> {
        self.ready.get()?.as_deref()
    }
}

struct Job {
    id: u32,
    desc: Box<rt::RenderPipelineDescriptor>,
    slots: Vec<IndexLease>,
    ids: Vec<u32>,
    reply: Weak<Ready>,
}

impl Job {
    fn run(self, device: &rt::Device) {
        // A deleted pipeline can have its guest ID reused before this
        // job starts. Only the original instance may receive the result.
        let Some(reply) = self.reply.upgrade() else {
            return;
        };
        let result = device
            .new_render_pipeline_state(&self.desc, move |_| Ok(self.ids))
            .and_then(|object| {
                object.finish_pipeline()?;
                State::tagged(self.id, object, self.slots)
            });
        if crate::trace()
            && let Err(error) = &result
        {
            eprintln!(
                "ordered color unavailable for pipeline {}: {error}",
                self.id
            );
        }
        let _ = reply.set(result.ok());
    }
}

// Shared by all tasks of one worker. Compilation starts only when an
// actual pass qualifies. Recording never waits for the result.
pub(super) struct Compiler {
    tx: RefCell<Option<SyncSender<Job>>>,
    cancel: Arc<AtomicBool>,
    done: Receiver<()>,
}

impl Compiler {
    fn start(device: rt::Device) -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel::<Job>(32);
        let (finish, done) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = cancel.clone();
        std::thread::Builder::new()
            .name("pvg-color".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    if cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    job.run(&device);
                }
                drop(rx);
                drop(device);
                let _ = finish.send(());
            })
            .ok()?;
        Some(Self {
            tx: RefCell::new(Some(tx)),
            cancel,
            done,
        })
    }

    pub fn stop(&self, timeout: Duration) -> bool {
        self.cancel.store(true, Ordering::Release);
        self.tx.borrow_mut().take();
        !matches!(
            self.done.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Timeout)
        )
    }
}

/// Only these loads can use either ordered color or an early restore.
pub(super) fn preserved_color(ops: &[Op]) -> Option<u32> {
    match ops.first()? {
        Op::Render(Cmd::Color {
            slot: 0,
            id,
            location: [0, 0, 0],
            load: Load::Preserve,
            store: true,
            resolve: None,
        }) => Some(*id),
        _ => None,
    }
}

impl Gpu {
    // The rounding used for SourceOver has been checked on GB10. Leave
    // replay, other devices and the native attachment experiment alone.
    pub(crate) fn enable_ordered_color(&mut self) -> bool {
        if !self.gb10
            || cfg!(pvg_linear)
            || super::AttachmentUse::surface() != super::AttachmentUse::Adaptive
            || std::env::var("VVV_C1_ORDERED_COLOR").as_deref() == Ok("0")
            || !self.device.has_unified_memory()
            || !self
                .device
                .extensions()
                .iter()
                .any(|n| n.as_bytes() == b"VK_EXT_fragment_shader_interlock")
        {
            return false;
        }
        self.ordered = Compiler::start(self.device.clone()).map(Rc::new);
        self.ordered.is_some()
    }

    /// With prepare, request missing variants and require that every one
    /// is ready. The offline checker also probes eligibility alone.
    pub(crate) fn ordered_target(&self, ops: &[Op], prepare: bool) -> Option<&rt::Texture> {
        let compiler = self.ordered.as_ref()?;
        let id = preserved_color(ops)?;
        let rest = &ops[1..];
        let t = self.textures.get(&id)?;
        let Backing::Adaptive(alt) = &t.backing else {
            return None;
        };
        if !alt.enabled.get()
            || t.desc.samples != 1
            || t.desc.width < 256
            || !t
                .sampled()
                .descriptor()
                .usage
                .contains(rt::TextureUsage::SHADER_WRITE)
        {
            return None;
        }
        let mut pipeline = false;
        let mut ready = true;
        for op in rest {
            match op {
                Op::Render(Cmd::Color {
                    slot: 1,
                    id: second,
                    location: [0, 0, 0],
                    load: Load::Discard,
                    store: false,
                    resolve: None,
                }) if self.textures.get(second)?.desc.storage == 3 => {}
                Op::Render(
                    Cmd::Color { .. }
                    | Cmd::Depth { .. }
                    | Cmd::Stencil { .. }
                    | Cmd::VisibilityBuffer(_)
                    | Cmd::Visibility { .. }
                    | Cmd::Execute { .. },
                ) => return None,
                Op::Render(Cmd::RasterSamples(n)) if *n != 1 => return None,
                Op::Render(Cmd::Texture {
                    stage: Stage::Fragment,
                    slot: SLOT,
                    ..
                }) => return None,
                Op::Render(Cmd::Texture { id: read, .. }) if id == *read => return None,
                Op::UseResources { ids, .. } if ids.contains(&id) => return None,
                Op::Arguments { .. } => return None,
                Op::Pipeline(pipe) => {
                    let variant = self.graphics.get(pipe)?.ordered.as_ref()?;
                    if variant.ready.get().is_some_and(Option::is_none) {
                        return None;
                    }
                    ready &= variant.state().is_some();
                    pipeline = true;
                }
                _ => {}
            }
        }
        if !pipeline {
            return None;
        }
        if prepare && !ready {
            // First check the whole pass. A later incompatible pipeline
            // can rule out the optimization for every earlier draw.
            for op in rest {
                if let Op::Pipeline(pipe) = op {
                    self.graphics
                        .get(pipe)?
                        .ordered
                        .as_ref()?
                        .request(self, compiler, *pipe);
                }
            }
            return None;
        }
        Some(t.sampled())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::state::Color;

    #[test]
    fn accepts_only_full_rgba16f_replace_and_premultiplied_over() {
        let c = Color {
            format: rt::PixelFormat::RGBA16Float as u32,
            blend: true,
            src_rgb: 1,
            src_alpha: 1,
            dst_rgb: 5,
            dst_alpha: 5,
            rgb_op: 0,
            alpha_op: 0,
            mask: 15,
        };
        let mut spec = Pipeline {
            samples: 1,
            colors: [(0, c)].into(),
            ..Default::default()
        };
        assert_eq!(operation(&spec), Some(OrderedColor::SourceOver));
        spec.colors.insert(0, Color { blend: false, ..c });
        assert_eq!(operation(&spec), Some(OrderedColor::Replace));
        for other in [
            Color { format: 80, ..c },
            Color { mask: 7, ..c },
            Color { src_rgb: 4, ..c },
            Color { src_alpha: 4, ..c },
            Color { dst_rgb: 1, ..c },
            Color { dst_alpha: 1, ..c },
            Color { rgb_op: 1, ..c },
            Color { alpha_op: 1, ..c },
        ] {
            spec.colors.insert(0, other);
            assert_eq!(operation(&spec), None);
        }
        spec.colors.insert(0, c);
        spec.colors.insert(1, c);
        assert_eq!(operation(&spec), None);
        spec.colors.insert(1, Color { mask: 0, ..c });
        assert_eq!(operation(&spec), Some(OrderedColor::SourceOver));
        spec.samples = 4;
        assert_eq!(operation(&spec), None);
        spec.samples = 1;
        spec.alpha_to_coverage = true;
        assert_eq!(operation(&spec), None);
        spec.alpha_to_coverage = false;
        spec.depth = 252;
        assert_eq!(operation(&spec), None);
    }
}
