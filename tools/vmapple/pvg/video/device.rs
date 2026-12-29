//! NVENC inputs backed by CUDA allocations, one per in-flight slot.
//! DMA completes during the guest surface hold. NVENC can then reorder
//! frames, and the existing session owns each slot through its output lock.
use super::{Buffer, BufferKind, Error, Session, ffi};
use crate::cuda::{DeviceMemory, ffi as cu};
use reims_vgpu_video_core::device_memory::GuestTarget;
use std::ffi::c_void;
use vvv_nvenc_driver::sys as nv;

// The workspace bindings cover the two resource structs in the pinned
// backend. Review their ABI again if either side changes its SDK version.
const _: () = assert!(nv::RUST_NVENCAPI_VERSION == 13 && ffi::NVENCAPI_VERSION == 13 | (1 << 24));

pub(super) struct Input {
    allocation: DeviceMemory,
    registered: *mut c_void,
    pitch: u32,
}

impl Input {
    // Session::drop has drained outstanding frames and made the context
    // current. A stalled session takes its inputs to its finishing thread.
    pub(super) fn release(&self, session: &Session, mapped: *mut c_void) {
        let api = &session.nvenc.api;
        if !mapped.is_null() {
            // SAFETY: the session owns this mapping until the next upload or teardown.
            let status = unsafe { api.nvEncUnmapInputResource.unwrap()(session.encoder, mapped) };
            if let Err(e) = session.check("nvEncUnmapInputResource", status) {
                log::warn!("{e}");
            }
        }
        // SAFETY: create_cuda_input checked both destruction functions before
        // registering the allocation, which stays alive until Session drops.
        let status =
            unsafe { api.nvEncUnregisterResource.unwrap()(session.encoder, self.registered) };
        if let Err(e) = session.check("nvEncUnregisterResource", status) {
            log::warn!("{e}");
        }
    }
}

impl Session {
    pub(super) fn create_cuda_input(
        &mut self,
        width: u32,
        height: u32,
        format: ffi::NV_ENC_BUFFER_FORMAT,
    ) -> Result<Buffer, Error> {
        let register = entry!(self.nvenc, nvEncRegisterResource)?;
        let _ = entry!(self.nvenc, nvEncUnregisterResource)?;
        let _ = entry!(self.nvenc, nvEncMapInputResource)?;
        let _ = entry!(self.nvenc, nvEncUnmapInputResource)?;
        let sample = match format {
            ffi::NV_ENC_BUFFER_FORMAT_NV12 => 1,
            ffi::NV_ENC_BUFFER_FORMAT_YUV420_10BIT => 2,
            _ => return Err(Error::Unsupported("expected NV12 or P010".into())),
        };
        let overflow = || Error::Unsupported("oversize NVENC input".into());
        let pitch = width
            .checked_mul(sample)
            .and_then(|n| n.checked_next_multiple_of(256))
            .ok_or_else(overflow)?;
        let rows = height
            .checked_add(height.div_ceil(2))
            .ok_or_else(overflow)?;
        let size = (pitch as usize)
            .checked_mul(rows as usize)
            .ok_or_else(overflow)?;
        let allocation = DeviceMemory::new(&self.gpu, size)?;
        let mut reg = nv::NV_ENC_REGISTER_RESOURCE {
            // The vvv bindings describe these same two structs at API 13.0.
            // Both calls must carry the minor version of this 13.1 session.
            version: nv::RUST_NV_ENC_REGISTER_RESOURCE_VER | ffi::NVENCAPI_VERSION,
            resourceType: nv::NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
            resourceToRegister: allocation.address() as *mut c_void,
            bufferFormat: format as u32,
            bufferUsage: nv::NV_ENC_INPUT_IMAGE,
            width,
            height,
            pitch,
            ..Default::default()
        };
        {
            let _current = self.gpu.push()?;
            // SAFETY: the CUDA allocation covers both pitched planes and the
            // session owns it until after unregistering this handle.
            self.check("nvEncRegisterResource", unsafe {
                register(self.encoder, (&raw mut reg).cast())
            })?;
        }
        let input = self.keep(
            "nvEncRegisterResource",
            reg.registeredResource,
            BufferKind::Input {
                width,
                height,
                format,
            },
        )?;
        self.buffers[input.0].handle = std::ptr::null_mut();
        self.cuda_inputs.insert(
            input.0,
            Input {
                allocation,
                registered: reg.registeredResource,
                pitch,
            },
        );
        Ok(input)
    }

    pub(super) fn upload_cuda(
        &mut self,
        input: Buffer,
        source: &GuestTarget<'_>,
        row_bytes: usize,
        rows: usize,
    ) -> Result<u32, Error> {
        self.check_not_stalled()?;
        let (mapped, width, height, format) = self.input(input)?;
        let slot = self
            .cuda_inputs
            .get(&input.0)
            .ok_or_else(|| super::not_for_the_call(input))?;
        let pitch = slot.pitch as usize;
        let sample = source.pixel_format().bytes_per_sample();
        if width != (source.width() & !1)
            || height != (source.height() & !1)
            || rows != height as usize
            || row_bytes != width as usize * sample
            || (sample == 2) != (format == ffi::NV_ENC_BUFFER_FORMAT_YUV420_10BIT)
            || row_bytes > pitch
            || (rows + rows.div_ceil(2)) * pitch > slot.allocation.len()
        {
            return Err(Error::Unsupported(
                "guest frame does not match NVENC input".into(),
            ));
        }
        let registration =
            crate::zero_copy::register(&self.gpu, source.memory()).map_err(Error::Unsupported)?;
        let _current = self.gpu.push()?;
        if !mapped.is_null() {
            let unmap = entry!(self.nvenc, nvEncUnmapInputResource)?;
            // SAFETY: the caller excludes pending slots, including delayed B frames.
            self.check("nvEncUnmapInputResource", unsafe {
                unmap(self.encoder, mapped)
            })?;
            self.buffers[input.0].handle = std::ptr::null_mut();
        }
        let cuda = self.gpu.cuda();
        let mut dst = slot.allocation.address();
        for (plane, lines) in source.planes().into_iter().zip([rows, rows.div_ceil(2)]) {
            if row_bytes > plane.row_bytes || lines > plane.rows as usize {
                return Err(Error::Unsupported("short guest plane".into()));
            }
            // SAFETY: the all-zero descriptor contains integers and nullable
            // pointers only. Both array arguments are unused.
            let mut copy: cu::CUDA_MEMCPY2D = unsafe { std::mem::zeroed() };
            copy.srcMemoryType = cu::CU_MEMORYTYPE_HOST;
            copy.srcHost = registration
                .first()
                .as_ptr()
                .wrapping_add(plane.offset)
                .cast();
            copy.srcPitch = plane.bytes_per_row;
            copy.dstMemoryType = cu::CU_MEMORYTYPE_DEVICE;
            copy.dstDevice = dst;
            copy.dstPitch = pitch;
            copy.WidthInBytes = row_bytes;
            copy.Height = lines;
            // SAFETY: GuestTarget bounds both source planes, the destination
            // fits the slot, and the registered pages are held through this
            // synchronous transfer. No slice of guest RAM is constructed.
            cuda.check("cuMemcpy2D", unsafe {
                (cuda.f.cuMemcpy2D_v2)(&raw const copy)
            })?;
            dst += (pitch * lines) as u64;
        }
        let map = entry!(self.nvenc, nvEncMapInputResource)?;
        let mut req = nv::NV_ENC_MAP_INPUT_RESOURCE {
            version: nv::RUST_NV_ENC_MAP_INPUT_RESOURCE_VER | ffi::NVENCAPI_VERSION,
            registeredResource: slot.registered,
            ..Default::default()
        };
        // SAFETY: this slot belongs to the current session and is unmapped.
        self.check("nvEncMapInputResource", unsafe {
            map(self.encoder, (&raw mut req).cast())
        })?;
        self.buffers[input.0].handle = req.mappedResource;
        if req.mappedResource.is_null() || req.mappedBufferFmt != format as u32 {
            return Err(Error::Unsupported("invalid NVENC input mapping".into()));
        }
        Ok(slot.pitch)
    }
}
