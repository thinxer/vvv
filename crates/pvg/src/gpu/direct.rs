//! A second image over the same imported buffer. The worker can sample it
//! and, on supported devices, write individual pixels in raster order.
//! The linear experiment instead uses native attachments without feedback.
use super::{AttachmentUse, Backing, Gpu, ImageLayout, IndexLease, Texture, Texture2D, rt};
#[cfg(any(pvg_linear, test))]
use crate::abi::render::Load;
use crate::abi::{Op, render::Cmd};
use anyhow::Result;
use std::cell::Cell;
#[cfg(pvg_linear)]
use std::cell::OnceCell;

struct LinearImage {
    image: rt::Texture,
    _index: IndexLease,
}

pub(super) struct Alternate {
    direct: LinearImage,
    pub(super) enabled: Cell<bool>,
    #[cfg(pvg_linear)]
    scratch: OnceCell<Option<LinearImage>>,
}

impl AttachmentUse {
    pub fn surface() -> Self {
        static DIRECT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *DIRECT.get_or_init(|| match std::env::var("VVV_C1_DIRECT").as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            // Linear color writes remain an explicit experiment.
            _ => !cfg!(pvg_linear),
        }) {
            Self::Adaptive
        } else {
            Self::General
        }
    }
}

impl Gpu {
    pub(super) fn direct_image(
        &self,
        id: u32,
        spec: Texture2D,
        place: ImageLayout,
    ) -> Result<Backing> {
        // Only the single-level shader-read + render-target usage. Keep
        // storage writes, nonidentity swizzles and private images general.
        if spec.format != rt::PixelFormat::RGBA16Float as u32
            || spec.usage != 5
            || spec.storage > 1
            || spec.swizzle != [2, 3, 4, 5]
        {
            return Ok(Backing::Direct);
        }
        // The guest's descriptor and the original image retain both usage
        // bits. A separate sampled or storage image needs no linear color
        // attachment support.
        let desc = if cfg!(pvg_linear) {
            Self::descriptor(spec, AttachmentUse::LinearAllowed)?
        } else {
            let usage = if self.ordered.is_some() { 3 } else { 1 };
            Self::descriptor(Texture2D { usage, ..spec }, AttachmentUse::General)?
        };
        let buffer = self.buffer(place.buffer)?;
        if buffer
            .texture_copy_cause(&desc, place.offset, place.row_bytes)?
            .is_some()
        {
            return Ok(Backing::Direct);
        }
        let index = match self.index(rt::IndexClass::Texture) {
            Ok(index) => index,
            Err(rt::Error::Limit(rt::Limit::IndexRange { .. })) => return Ok(Backing::Direct),
            Err(err) => return Err(err.into()),
        };
        let image = match buffer.new_texture_in_place(
            &desc,
            Some(index.0),
            place.offset,
            place.row_bytes,
        ) {
            Ok(image) => image,
            // Available allocations can change since texture_copy_cause.
            Err(rt::Error::Refused(rt::Refusal::TextureNotInPlace { .. })) => {
                return Ok(Backing::Direct);
            }
            Err(err) => return Err(err.into()),
        };
        if crate::trace() {
            eprintln!("direct texture {id} {spec:?}");
        }
        Ok(Backing::Adaptive(Box::new(Alternate {
            direct: LinearImage {
                image,
                _index: index,
            },
            enabled: Cell::new(true),
            #[cfg(pvg_linear)]
            scratch: OnceCell::new(),
        })))
    }
}

impl Texture {
    pub(super) fn sampled(&self) -> &rt::Texture {
        match &self.backing {
            Backing::Adaptive(alt) if alt.enabled.get() => &alt.direct.image,
            _ => &self.image,
        }
    }
}

impl Gpu {
    /// The attachment prefix includes depth and stencil. Only an isolated
    /// color or the exact discarded pair can be replaced. Validate both
    /// images before switching either one to linear tiling.
    #[cfg(pvg_linear)]
    pub(super) fn select_attachments(
        &self,
        attachments: &[Op],
        commands: &[Op],
        pass: &mut rt::RenderPassDescriptor,
    ) -> Result<()> {
        let [
            Op::Render(Cmd::Color {
                slot,
                id,
                location: [0, 0, 0],
                ..
            }),
            others @ ..,
        ] = attachments
        else {
            return Ok(());
        };
        let surface = self.texture_by_id(*id)?;
        let Backing::Adaptive(alt) = &surface.backing else {
            return Ok(());
        };
        if !alt.enabled.get() || !self.pass_without_feedback(attachments, commands) {
            return Ok(());
        }
        match others {
            [] => {}
            [
                Op::Render(Cmd::Color {
                    location: [0, 0, 0],
                    slot: 1,
                    id: tmp,
                    load: Load::Discard,
                    resolve: None,
                    store: false,
                }),
            ] if *slot == 0 => {
                let second = self.texture_by_id(*tmp)?;
                let spec = surface.desc;
                if second.desc != (Texture2D { storage: 3, ..spec })
                    || !matches!(second.backing, Backing::Direct | Backing::DiscardedColor)
                    || second.rows.is_some()
                    || second.image.descriptor().mipmap_level_count != 1
                {
                    return Ok(());
                }
                let Some((layout, _)) = &surface.rows else {
                    return Ok(());
                };
                let Some(scratch) = self.scratch(alt, spec, layout.row_bytes)? else {
                    return Ok(());
                };
                pass.color_attachments[1].texture = Some(scratch);
            }
            _ => return Ok(()),
        }
        pass.color_attachments[*slot].texture = Some(alt.direct.image.clone());
        Ok(())
    }

    /// A read of a render target must name the same image the pass writes,
    /// including the temporary attachment. Other inputs can sample RAM.
    pub(super) fn render_image<'a>(
        &'a self,
        id: u32,
        attachments: &[Op],
        pass: &'a rt::RenderPassDescriptor,
    ) -> Result<&'a rt::Texture> {
        let texture = self.texture_by_id(id)?;
        if cfg!(pvg_linear) || matches!(texture.backing, Backing::Adaptive(_)) {
            for op in attachments {
                let Op::Render(Cmd::Color {
                    id: target,
                    slot,
                    resolve,
                    ..
                }) = *op
                else {
                    continue;
                };
                if target == id
                    && let Some(image) = &pass.color_attachments[slot].texture
                {
                    return Ok(image);
                }
                if resolve == Some(id) {
                    return Ok(&texture.image);
                }
            }
        }
        Ok(texture.sampled())
    }

    /// The guest never loads or stores this memoryless attachment. Its
    /// substitute has no guest address and lives as long as the IOSurface.
    #[cfg(pvg_linear)]
    fn scratch(
        &self,
        alt: &Alternate,
        mut spec: Texture2D,
        pitch: u64,
    ) -> Result<Option<rt::Texture>> {
        if let Some(scratch) = alt.scratch.get() {
            return Ok(scratch.as_ref().map(|s| s.image.clone()));
        }
        spec.storage = 0;
        let desc = Self::descriptor(spec, AttachmentUse::LinearAllowed)?;
        let Some(size) = pitch
            .checked_mul(u64::from(spec.height))
            .and_then(|size| usize::try_from(size).ok())
        else {
            return Ok(None);
        };
        // This allocation is optional. Keep the general pair if the host
        // cannot supply another sealed mapping of this size.
        let Ok((buffer, _)) = super::scanout::host(&self.device, size) else {
            let _ = alt.scratch.set(None);
            return Ok(None);
        };
        let scratch = if buffer.texture_copy_cause(&desc, 0, pitch)?.is_none() {
            let index = self.index(rt::IndexClass::Texture)?;
            let image = buffer.new_texture_in_place(&desc, Some(index.0), 0, pitch)?;
            Some(LinearImage {
                image,
                _index: index,
            })
        } else {
            None
        };
        if crate::trace() {
            eprintln!(
                "direct scratch {}x{} placed={}",
                spec.width,
                spec.height,
                scratch.is_some()
            );
        }
        let image = scratch.as_ref().map(|s| s.image.clone());
        let _ = alt.scratch.set(scratch);
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{self, BufferRange, PAGE, View};

    #[cfg(pvg_linear)]
    #[test]
    #[ignore = "requires a Vulkan device"]
    fn feedback_in_any_draw_keeps_both_attachments_general() -> Result<()> {
        use crate::abi::render::Stage;
        let _guard = super::super::TEST_DEVICE.lock().unwrap();
        let gpu = Gpu::new()?;
        let colors = [0, 1].map(|slot| {
            Op::Render(Cmd::Color {
                id: slot as u32 + 3,
                slot,
                location: [0; 3],
                load: Load::Preserve,
                store: true,
                resolve: None,
            })
        });
        let sample = |id| {
            Op::Render(Cmd::Texture {
                id,
                stage: Stage::Fragment,
                slot: 0,
            })
        };
        assert!(gpu.pass_without_feedback(&colors, &[sample(5), sample(0)]));
        for op in [
            sample(3),
            sample(4),
            Op::UseResources {
                ids: Box::new([5, 4]),
                usage: 1,
                stages: None,
            },
            Op::Arguments {
                stage: Some(Stage::Fragment),
                slot: 0,
                bytes: Box::new([0; 8]),
            },
            Op::Pipeline(99),
        ] {
            assert!(!gpu.pass_without_feedback(&colors, &[sample(5), op, sample(6)]));
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn sampling_respects_feedback_resolve_and_persistent_handles() -> Result<()> {
        let _guard = super::super::TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(4 * PAGE)?;
        gpu.import(
            View::map(&file, &[3, 1, 2, 0])?,
            &[BufferRange {
                id: 1,
                offset: 0,
                size: (4 * PAGE) as u64,
            }],
        )?;
        let spec = Texture2D {
            width: 128,
            height: 64,
            format: 115,
            usage: 5,
            storage: 1,
            samples: 1,
            swizzle: [2, 3, 4, 5],
        };
        let layout = Some(ImageLayout {
            buffer: 1,
            offset: 0,
            row_bytes: 1024,
        });
        let placement = gpu.texture(2, spec, layout, AttachmentUse::Adaptive)?;
        let primary = gpu.image(2)?;
        let mut pass = rt::RenderPassDescriptor::default();
        pass.color_attachments[0].texture = Some(primary.clone());
        let color = |id, resolve| {
            Op::Render(Cmd::Color {
                id,
                slot: 0,
                resolve,
                location: [0; 3],
                load: Load::Preserve,
                store: true,
            })
        };
        let handle = |image: &rt::Texture| image.gpu_resource_id().to_bits();
        let original = handle(primary);
        let sampled = handle(gpu.render_image(2, &[], &pass)?);
        let read = Gpu::descriptor(Texture2D { usage: 1, ..spec }, AttachmentUse::General)?;
        if !cfg!(pvg_linear)
            && placement == super::super::Placement::Copied
            && gpu.buffer(1)?.texture_copy_cause(&read, 0, 1024)?.is_none()
        {
            assert_ne!(sampled, original);
        }
        assert_eq!(
            handle(gpu.render_image(2, &[color(2, None)], &pass)?),
            original
        );
        assert_eq!(
            handle(gpu.render_image(2, &[color(3, Some(2))], &pass)?),
            original
        );
        assert_eq!(handle(gpu.render_image(2, &[], &pass)?), sampled);
        assert_eq!(gpu.texture_host_info(2)?[0], original);
        assert_eq!(handle(gpu.render_image(2, &[], &pass)?), original);
        // A persistent view also pins the parent, even after deleting the view.
        gpu.texture(3, spec, layout, AttachmentUse::Adaptive)?;
        let parent = handle(gpu.image(3)?);
        gpu.texture_view(4, 3, spec.format, 2, (0..1, 0..1), None)?;
        gpu.delete(4);
        assert_eq!(handle(gpu.render_image(3, &[], &pass)?), parent);
        Ok(())
    }
}
