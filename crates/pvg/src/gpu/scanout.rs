//! Convert the guest's half-float display surface into a host-visible
//! frame on the runtime's queue. BGRA uses the CPU path's display lookup.
//! Video planes are computed directly from the display-encoded samples.
//! Nothing here is tracked as a guest Metal resource.
use super::{Gpu, rt};
use crate::color::Display;
use crate::memory::{self, PAGE, View};
use crate::report::Charge;
use anyhow::{Context, Result, ensure};
use ash::vk;
use std::{fs::File, ops::Deref};
use vvv_bridge_proto::shm::Format;

pub struct Source(rt::Buffer);

// The caller only gets a shared byte slice once the fence has signalled.
// Reuse needs ownership, which the output returns only after its last reader.
pub struct Target {
    pub file: File,
    pub shareable: bool,
    pub format: Format,
    buffer: rt::Buffer,
    size: usize,
}

pub enum Pixels {
    Host(Vec<u8>, Charge, Format),
    Device(Target),
}
impl Pixels {
    pub fn format(&self) -> Format {
        match self {
            Self::Host(_, _, f) => *f,
            Self::Device(t) => t.format,
        }
    }
}

impl Default for Pixels {
    fn default() -> Self {
        Self::Host(Vec::new(), Charge::default(), Format::Bgra)
    }
}
impl Deref for Pixels {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Host(v, ..) => v,
            Self::Device(t) => {
                let ptr = t.buffer.contents().unwrap();
                // SAFETY: the imported memory is coherent, initialized and
                // retained by the buffer for the lifetime of the borrow.
                unsafe { std::slice::from_raw_parts(ptr.as_ptr(), t.size) }
            }
        }
    }
}

pub struct Scanout {
    color: Display,
    device: rt::Device,
    table: rt::Buffer,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    video: vk::Pipeline,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
}

// The present queue is shared with metal2vulkan. Report a real loss only
// after releasing its queue lock, including when scanout saw it first.
fn checked(device: &rt::Device, call: &'static str, result: Result<(), vk::Result>) -> Result<()> {
    if result == Err(vk::Result::ERROR_DEVICE_LOST) {
        device.report_loss(rt::DeviceLoss {
            call,
            result: vk::Result::ERROR_DEVICE_LOST,
            fault: None,
        });
    }
    Ok(result?)
}

// After a successful submit neither an allocation failure nor a timeout
// proves the GPU is done using the imported pages. Retry the wait only.
fn finish_scanout(mut wait: impl FnMut(u64) -> Result<(), vk::Result>) -> Result<(), vk::Result> {
    let mut reported = false;
    loop {
        match wait(1_000_000_000) {
            done @ (Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST)) => return done,
            Err(error) => {
                if !reported {
                    use std::io::Write;
                    let _ = writeln!(
                        std::io::stderr(),
                        "PVG scanout fence wait: {error:?}, retrying"
                    );
                    reported = true;
                }
                if error != vk::Result::TIMEOUT {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }
}

impl Drop for Scanout {
    fn drop(&mut self) {
        let vk = self.device.raw().device;
        // SAFETY: this owner waits for each dispatch before returning.
        // Null handles are permitted during partial construction.
        unsafe {
            vk.destroy_fence(self.fence, None);
            vk.destroy_command_pool(self.pool, None);
            vk.destroy_pipeline(self.video, None);
            vk.destroy_pipeline(self.pipeline, None);
            vk.destroy_pipeline_layout(self.layout, None);
        }
    }
}

fn import(device: &rt::Device, view: View, charge: Charge) -> Result<rt::Buffer> {
    let len = view.len() as u64;
    let addr = view.base();
    // SAFETY: the runtime retains the sealed view until its final use.
    let (block, _) = unsafe {
        device.import_host_memory(addr, len, Some(Box::new(move || drop((view, charge)))))
    }?;
    let buffer = device.new_buffer(block.id, 0, len, None)?;
    ensure!(
        buffer.contents().is_some()
            && buffer.gpu_address().is_multiple_of(8)
            && buffer.gpu_address() != 0,
        "unaddressable scanout"
    );
    Ok(buffer)
}
pub(super) fn host(device: &rt::Device, size: usize) -> Result<(rt::Buffer, File)> {
    let n = size.div_ceil(PAGE);
    let file = memory::ram(n * PAGE)?;
    let buffer = import(
        device,
        View::window(&file, 0, n * PAGE)?,
        Charge::new(n * PAGE),
    )?;
    Ok((buffer, file))
}

impl Scanout {
    pub fn set_color(&mut self, color: Display) {
        self.color = color;
        let ptr = self.table.contents().unwrap().cast::<u32>().as_ptr();
        // SAFETY: convert waits for its fence before returning. Both tables
        // have one entry per possible half-float bit pattern.
        for (i, &v) in color.codes().iter().enumerate() {
            unsafe { ptr.add(i).write(v.into()) };
        }
    }

    pub fn new(gpu: &Gpu, color: Display) -> Result<Self> {
        let device = &gpu.device;
        let (table, _) = host(device, 4 * color.codes().len())?;
        let mut this = Self {
            color,
            device: device.clone(),
            table,
            layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            video: vk::Pipeline::null(),
            pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
        };
        this.set_color(color);
        let raw = device.raw();
        let vk = raw.device;

        let ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::COMPUTE,
            offset: 0,
            size: 36,
        }];
        // SAFETY: the shader uses the runtime's enabled buffer device
        // addresses. No descriptors. All Vulkan create infos borrow live data.
        unsafe {
            this.pool = vk.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(raw.queue_family_index),
                None,
            )?;
            this.command = vk.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(this.pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            this.fence = vk.create_fence(&vk::FenceCreateInfo::default(), None)?;
            this.layout = vk.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&ranges),
                None,
            )?;
            let build = |bytes: &[u8]| -> Result<vk::Pipeline> {
                let shader = ash::util::read_spv(&mut std::io::Cursor::new(bytes))?;
                let module = vk.create_shader_module(
                    &vk::ShaderModuleCreateInfo::default().code(&shader),
                    None,
                )?;
                let stage = vk::PipelineShaderStageCreateInfo::default()
                    .module(module)
                    .name(c"main")
                    .stage(vk::ShaderStageFlags::COMPUTE);
                let pipeline = vk.create_compute_pipelines(
                    vk::PipelineCache::null(),
                    &[vk::ComputePipelineCreateInfo::default()
                        .layout(this.layout)
                        .stage(stage)],
                    None,
                );
                vk.destroy_shader_module(module, None);
                Ok(pipeline.map_err(|(_, e)| e)?[0])
            };
            this.pipeline = build(include_bytes!("scanout.spv"))?;
            this.video = build(include_bytes!("video.spv"))?;
        }
        Ok(this)
    }
    pub fn source(&self, view: View) -> Result<Source> {
        Ok(Source(import(&self.device, view, Charge::default())?))
    }
    pub fn convert(
        &mut self,
        src: &Source,
        offset: u64,
        stride: u64,
        size: (u32, u32),
        format: Format,
        spare: Pixels,
    ) -> Result<Pixels> {
        let (width, height) = size;
        ensure!(
            (1..=4096).contains(&width) && (1..=4096).contains(&height),
            "invalid scanout dimensions"
        );
        let row = u64::from(width) * 8;
        ensure!(
            offset.is_multiple_of(8)
                && stride.is_multiple_of(8)
                && (row..=65536).contains(&stride)
                && offset
                    .checked_add(u64::from(height - 1) * stride + row)
                    .is_some_and(|end| end <= src.0.length()),
            "invalid scanout layout"
        );
        let format = self.color.format(format);
        let size = format
            .len(width, height)
            .context("invalid video plane layout")?;
        let mut output = match spare {
            Pixels::Device(t) if t.size == size => t,
            _ => {
                let (buffer, file) = host(&self.device, size)?;
                // The conversion writes through the existing imported mapping.
                // Prevent any receiver from opening a new writable mapping.
                let shareable = vvv_bridge_proto::shm::seal(&file).is_ok();
                Target {
                    buffer,
                    file,
                    size,
                    shareable,
                    format,
                }
            }
        };
        output.format = format;
        let mut args = [0; 36];
        args[..8].copy_from_slice(
            &src.0
                .gpu_address()
                .checked_add(offset)
                .context("scanout offset overflow")?
                .to_ne_bytes(),
        );
        args[8..16].copy_from_slice(&output.buffer.gpu_address().to_ne_bytes());
        let (pipeline, groups) = if matches!(format, Format::Bgra | Format::Bt2020Pq10) {
            args[16..24].copy_from_slice(&self.table.gpu_address().to_ne_bytes());
            (self.pipeline, height)
        } else {
            args[16..20].copy_from_slice(&height.to_ne_bytes());
            args[20..24].copy_from_slice(&(format as u32).to_ne_bytes());
            (self.video, height.div_ceil(8))
        };
        args[24..28].copy_from_slice(&((stride / 8) as u32).to_ne_bytes());
        args[28..32].copy_from_slice(&width.to_ne_bytes());
        // 0 = SDR, 1 = EDR to SDR, 2 = EDR to packed PQ.
        let mode: u32 = match (self.color, format) {
            (Display::Srgb, _) => 0,
            (Display::Edr, Format::Bt2020Pq10) => 2,
            (Display::Edr, _) => 1,
        };
        args[32..].copy_from_slice(&mode.to_ne_bytes());
        let vk = self.device.raw().device;
        let cmd = self.command;
        // SAFETY: queue access is serialized with runtime submissions. All
        // addresses and dispatch bounds were checked above. Inputs and
        // destination stay alive until the fence, including on guest unmap.
        unsafe {
            vk.reset_command_pool(self.pool, vk::CommandPoolResetFlags::empty())?;
            vk.reset_fences(&[self.fence])?;
            vk.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            vk.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)],
                &[],
                &[],
            );
            vk.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
            vk.cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::COMPUTE, 0, &args);
            vk.cmd_dispatch(cmd, width.div_ceil(128), groups, 1);
            vk.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ)],
                &[],
                &[],
            );
            vk.end_command_buffer(cmd)?;
            let submit = self.device.with_present_queue(|queue| {
                vk.queue_submit(
                    queue,
                    &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                    self.fence,
                )
            });
            checked(&self.device, "vkQueueSubmit", submit)?;
            let done = finish_scanout(|timeout| vk.wait_for_fences(&[self.fence], true, timeout));
            checked(&self.device, "vkWaitForFences", done)?;
        }
        Ok(Pixels::Device(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn accounting_distinguishes_guest_views_and_private_backing() -> Result<()> {
        let _guard = crate::gpu::TEST_DEVICE.lock().unwrap();
        let bytes = || rt::renderer_bytes::snapshot().unwrap();
        Gpu::wait_for_devices()?;
        let baseline = bytes();
        let gpu = Gpu::new()?;
        let device = &gpu.device;
        let guest = memory::ram(PAGE)?;
        let view = || View::window(&guest, 0, PAGE);
        // The block-maker thread initializes the zero source and then the
        // parameter ring asynchronously. Sample after both allocations.
        let start = std::time::Instant::now();
        while device.counters().gauges().ring_blocks == 0 {
            assert!(start.elapsed().as_secs() < 10);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let initial = bytes();
        let a = import(device, view()?, Charge::default())?;
        let b = import(device, view()?, Charge::default())?;
        let output = host(device, PAGE)?;
        assert_eq!(bytes(), initial, "imported mappings have separate owners");
        drop((a, b, output));
        let size = 32 << 20;
        let heap = device.take_block(rt::MemoryClass::Private, size)?;
        let allocated = bytes();
        assert!(allocated >= initial + size);
        let alias = device.new_buffer(heap.id, 0, PAGE as u64, None)?;
        assert_eq!(bytes(), allocated);
        assert!(device.new_buffer(heap.id, size, 1, None).is_err());
        assert_eq!(bytes(), allocated);
        drop(alias);
        device.release_block(heap)?;
        drop(gpu);
        Gpu::wait_for_devices()?;
        assert_eq!(bytes(), baseline);
        Ok(())
    }

    #[test]
    fn scanout_holds_imports_through_transient_wait_errors() {
        for outcome in [Ok(()), Err(vk::Result::ERROR_DEVICE_LOST)] {
            let mut results = [
                Err(vk::Result::TIMEOUT),
                Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY),
                Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY),
                outcome,
            ]
            .into_iter();
            let result = finish_scanout(|timeout| {
                assert_eq!(timeout, 1_000_000_000);
                results.next().unwrap()
            });
            assert_eq!(result, outcome);
            assert_eq!(results.len(), 0);
        }
    }

    #[test]
    #[ignore = "requires Vulkan"]
    fn only_device_loss_stops_all_tasks_on_the_shared_queue() -> Result<()> {
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let gpu = Gpu::new()?;
        let task = gpu.task();
        let submit = |e| checked(&gpu.device, "vkQueueSubmit", Err(e));
        assert!(submit(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY).is_err());
        assert!(!task.device_lost());
        assert!(submit(vk::Result::ERROR_DEVICE_LOST).is_err());
        assert!(task.device_lost());
        assert_eq!(task.device.loss().unwrap().call, "vkQueueSubmit");
        Ok(())
    }
}
