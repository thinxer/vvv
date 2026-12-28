//! NVIDIA API 13 driver bindings, GUIDs, CUDA primary-context retention, and shared NVENC session helpers.
#[allow(
    non_snake_case,
    non_camel_case_types,
    non_upper_case_globals,
    dead_code,
    unsafe_op_in_unsafe_fn,
    unnecessary_transmutes
)]
pub mod sys {
    include!("generated.rs");
}

use anyhow::{Context, Result, ensure};
use libloading::Library;
use std::{
    ffi::c_void,
    marker::PhantomData,
    ptr::{self, NonNull},
    slice,
    sync::Arc,
};
use sys::*;

pub type Handle = *mut c_void;
type ReleaseContext = unsafe extern "C" fn(i32) -> i32;
const NV_ENC_CAPS_PARAM_VER: u32 = RUST_NVENCAPI_VERSION | (1 << 16) | (0x7 << 28);

/// Static NVENC API 13 codec, preset, and profile GUIDs from `nvEncodeAPI.h`.
pub mod guid {
    use super::sys::GUID;

    pub const CODEC_H264: GUID = GUID {
        Data1: 0x6bc82762,
        Data2: 0x4e63,
        Data3: 0x4ca4,
        Data4: [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
    };
    pub const CODEC_HEVC: GUID = GUID {
        Data1: 0x790cdc88,
        Data2: 0x4522,
        Data3: 0x4d7b,
        Data4: [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 3],
    };
    pub const PRESET_P1: GUID = GUID {
        Data1: 0xfc0a8d3e,
        Data2: 0x45f8,
        Data3: 0x4cf8,
        Data4: [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
    };
    pub const PRESET_P2: GUID = GUID {
        Data1: 0xf581cfb8,
        Data2: 0x88d6,
        Data3: 0x4381,
        Data4: [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
    };
    pub const PRESET_P4: GUID = GUID {
        Data1: 0x90a7b826,
        Data2: 0xdf06,
        Data3: 0x4862,
        Data4: [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81],
    };
    pub const PROFILE_H264_HIGH: GUID = GUID {
        Data1: 0xe7cbc309,
        Data2: 0x4f7a,
        Data3: 0x4b89,
        Data4: [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
    };
    pub const PROFILE_HEVC_MAIN: GUID = GUID {
        Data1: 0xb514c39a,
        Data2: 0xb55b,
        Data3: 0x40fa,
        Data4: [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
    };
    pub const PROFILE_HEVC_MAIN10: GUID = GUID {
        Data1: 0xfa4d2b6c,
        Data2: 0x3a5b,
        Data3: 0x411a,
        Data4: [0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5],
    };
    pub const PROFILE_HEVC_FREXT: GUID = GUID {
        Data1: 0x51ec32b5,
        Data2: 0x1b4c,
        Data3: 0x453c,
        Data4: [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
    };
}

macro_rules! nvenc_call {
    ($inner:expr, $name:ident $(, $arg:expr)*) => {{
        let inner = &$inner;
        let f = inner
            .api
            .$name
            .context(concat!("missing NVIDIA function ", stringify!($name)))?;
        let status = unsafe { f(inner.handle $(, $arg)*) };
        ensure!(
            status == NV_ENC_SUCCESS,
            "{} returned NVIDIA status {}",
            stringify!($name),
            status
        );
    }};
}

struct SessionInner {
    handle: Handle,
    api: NV_ENCODE_API_FUNCTION_LIST,
    device: i32,
    release: ReleaseContext,
    _cuda: Library,
    _driver: Library,
}

// SAFETY: `Session` is !Clone and codecs serialize NVENC calls via `&mut self`. Sharing
// `Arc<SessionInner>` across RAII resource wrappers only orders destruction so buffers and
// registered/mapped resources are destroyed before `nvEncDestroyEncoder` and `cuDevicePrimaryCtxRelease_v2`.
unsafe impl Send for SessionInner {}
unsafe impl Sync for SessionInner {}

impl Drop for SessionInner {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null()
                && let Some(destroy) = self.api.nvEncDestroyEncoder
            {
                destroy(self.handle);
            }
            (self.release)(self.device);
        }
    }
}

/// Owns one encoder session and the retained CUDA context it uses.
pub struct Session {
    inner: Arc<SessionInner>,
}

/// Input selection passed to [`Session::encode_picture`].
pub enum EncodeInput<'a> {
    Cpu(&'a InputBuffer),
    Mapped(&'a MappedResource),
}

impl EncodeInput<'_> {
    fn raw_handle(&self) -> Handle {
        match self {
            Self::Cpu(buf) => buf.handle.as_ptr(),
            // `MappedResource::handle` stays `Some` until consumed by `unmap` or `Drop`.
            Self::Mapped(res) => res.handle.expect("mapped resource already unmapped").as_ptr(),
        }
    }
}

/// Optional HEVC Long-Term Reference (LTR) directives for one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HevcLtrParams {
    /// Mark this picture as an LTR frame at `0..ltrNumFrames`.
    pub mark_frame_idx: Option<u32>,
    /// Restrict prediction of this picture to the LTR slots in this bitmask.
    pub use_frame_bitmap: Option<u32>,
}

/// Parameters describing one frame submitted to [`Session::encode_picture`].
pub struct PictureParams {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: NV_ENC_BUFFER_FORMAT,
    pub flags: u32,
    pub timestamp: u64,
}

/// View of a locked NVENC CPU input buffer returned inside [`InputBuffer::with_locked`].
pub struct LockedInput<'a> {
    ptr: *mut u8,
    pitch: usize,
    _marker: PhantomData<&'a mut InputBuffer>,
}

impl LockedInput<'_> {
    pub fn pitch(&self) -> usize {
        self.pitch
    }

    /// Borrow `total_rows * self.pitch()` writable bytes, checking non-null pointer and `pitch >= min_pitch`.
    pub fn bytes_mut(&mut self, min_pitch: usize, total_rows: usize) -> Result<&mut [u8]> {
        ensure!(
            !self.ptr.is_null() && self.pitch >= min_pitch,
            "invalid NVENC input surface"
        );
        let byte_len = self
            .pitch
            .checked_mul(total_rows)
            .context("NVENC input surface size overflow")?;
        // SAFETY: NVENC guarantees the locked allocation covers `total_rows` rows of stride `self.pitch`.
        Ok(unsafe { slice::from_raw_parts_mut(self.ptr, byte_len) })
    }

    /// Borrow `total_rows * (self.pitch() / 2)` writable `u16` words for 10-bit input planes.
    pub fn words_mut(&mut self, min_pitch: usize, total_rows: usize) -> Result<&mut [u16]> {
        ensure!(
            !self.ptr.is_null()
                && self.pitch >= min_pitch
                && self.pitch.is_multiple_of(2)
                && (self.ptr as usize).is_multiple_of(std::mem::align_of::<u16>()),
            "invalid 10-bit NVENC input surface"
        );
        let word_len = (self.pitch / 2)
            .checked_mul(total_rows)
            .context("10-bit NVENC input surface size overflow")?;
        // SAFETY: `self.ptr` is non-null, `u16`-aligned, and spans `word_len` `u16` words while locked.
        Ok(unsafe { slice::from_raw_parts_mut(self.ptr.cast::<u16>(), word_len) })
    }
}

/// RAII-managed driver-allocated CPU input buffer.
pub struct InputBuffer {
    session: Arc<SessionInner>,
    handle: NonNull<c_void>,
}

// SAFETY: `Session` is externally serialized by its owning encoder; `InputBuffer` is `!Clone`.
unsafe impl Send for InputBuffer {}

impl InputBuffer {
    /// Lock the CPU input buffer, run `f`, and always unlock before returning.
    pub fn with_locked<R>(&mut self, f: impl FnOnce(&mut LockedInput<'_>) -> Result<R>) -> Result<R> {
        let mut req = NV_ENC_LOCK_INPUT_BUFFER {
            version: RUST_NV_ENC_LOCK_INPUT_BUFFER_VER,
            inputBuffer: self.handle.as_ptr(),
            ..Default::default()
        };
        nvenc_call!(self.session, nvEncLockInputBuffer, &mut req);

        struct UnlockOnDrop<'a> {
            buf: &'a InputBuffer,
            armed: bool,
        }
        impl Drop for UnlockOnDrop<'_> {
            fn drop(&mut self) {
                if self.armed
                    && let Some(unlock) = self.buf.session.api.nvEncUnlockInputBuffer
                {
                    unsafe { unlock(self.buf.session.handle, self.buf.handle.as_ptr()) };
                }
            }
        }

        let mut guard = UnlockOnDrop {
            buf: self,
            armed: true,
        };
        let mut locked = LockedInput {
            ptr: req.bufferDataPtr.cast::<u8>(),
            pitch: req.pitch as usize,
            _marker: PhantomData,
        };
        let res = f(&mut locked);
        guard.armed = false;
        let unlock_res = self.unlock();
        match res {
            Ok(val) => {
                unlock_res?;
                Ok(val)
            }
            Err(err) => Err(err),
        }
    }

    fn unlock(&self) -> Result<()> {
        nvenc_call!(self.session, nvEncUnlockInputBuffer, self.handle.as_ptr());
        Ok(())
    }
}

impl Drop for InputBuffer {
    fn drop(&mut self) {
        if let Some(destroy) = self.session.api.nvEncDestroyInputBuffer {
            unsafe { destroy(self.session.handle, self.handle.as_ptr()) };
        }
    }
}

/// RAII-managed NVENC output bitstream buffer tracking its lock state.
pub struct BitstreamBuffer {
    session: Arc<SessionInner>,
    handle: NonNull<c_void>,
    locked: bool,
    last_qp: u32,
}

// SAFETY: `BitstreamBuffer` is `!Clone` and serialized by its owning encoder.
unsafe impl Send for BitstreamBuffer {}

impl BitstreamBuffer {
    /// Average quantizer of the last successfully locked picture.
    pub fn last_qp(&self) -> u32 {
        self.last_qp
    }

    /// Lock the bitstream buffer and return a slice valid until `unlock` or next `&mut` call.
    pub fn lock(&mut self) -> Result<&[u8]> {
        self.unlock()?;
        let mut bits = NV_ENC_LOCK_BITSTREAM {
            version: RUST_NV_ENC_LOCK_BITSTREAM_VER,
            outputBitstream: self.handle.as_ptr(),
            ..Default::default()
        };
        nvenc_call!(self.session, nvEncLockBitstream, &mut bits);
        if bits.bitstreamBufferPtr.is_null() || bits.bitstreamSizeInBytes == 0 {
            if let Some(unlock) = self.session.api.nvEncUnlockBitstream {
                unsafe { unlock(self.session.handle, self.handle.as_ptr()) };
            }
            anyhow::bail!("empty NVENC bitstream");
        }
        self.last_qp = bits.frameAvgQP;
        self.locked = true;
        // SAFETY: NVENC guarantees `bitstreamSizeInBytes` readable bytes at `bitstreamBufferPtr` while locked.
        Ok(unsafe {
            slice::from_raw_parts(
                bits.bitstreamBufferPtr.cast::<u8>(),
                bits.bitstreamSizeInBytes as usize,
            )
        })
    }

    /// Unlock the bitstream buffer if it is currently locked.
    pub fn unlock(&mut self) -> Result<()> {
        if self.locked {
            nvenc_call!(self.session, nvEncUnlockBitstream, self.handle.as_ptr());
            self.locked = false;
        }
        Ok(())
    }

    /// Lock the bitstream, run `f` on its encoded bytes, and unlock before returning.
    pub fn with_locked<R>(&mut self, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
        let out = {
            let bytes = self.lock()?;
            f(bytes)
        };
        self.unlock()?;
        Ok(out)
    }
}

impl Drop for BitstreamBuffer {
    fn drop(&mut self) {
        unsafe {
            if self.locked
                && let Some(unlock) = self.session.api.nvEncUnlockBitstream
            {
                unlock(self.session.handle, self.handle.as_ptr());
            }
            if let Some(destroy) = self.session.api.nvEncDestroyBitstreamBuffer {
                destroy(self.session.handle, self.handle.as_ptr());
            }
        }
    }
}

/// RAII-managed CUDA surface registered with an NVENC session.
///
/// Owners must declare any mapped handle (`MappedResource`) BEFORE this value and this
/// value BEFORE the backing CUDA allocation so Drop runs unmap -> unregister -> cuMemFree.
pub struct RegisteredResource {
    session: Arc<SessionInner>,
    handle: NonNull<c_void>,
}

// SAFETY: `RegisteredResource` is `!Clone` and serialized by its owning encoder.
unsafe impl Send for RegisteredResource {}

impl Drop for RegisteredResource {
    fn drop(&mut self) {
        if let Some(unreg) = self.session.api.nvEncUnregisterResource {
            unsafe { unreg(self.session.handle, self.handle.as_ptr()) };
        }
    }
}

/// RAII-managed active NVENC input mapping created from a [`RegisteredResource`].
pub struct MappedResource {
    session: Arc<SessionInner>,
    handle: Option<NonNull<c_void>>,
    format: NV_ENC_BUFFER_FORMAT,
}

// SAFETY: `MappedResource` is `!Clone` and serialized by its owning encoder.
unsafe impl Send for MappedResource {}

impl MappedResource {
    pub fn format(&self) -> NV_ENC_BUFFER_FORMAT {
        self.format
    }

    /// Explicitly unmap this resource and report any NVENC error.
    pub fn unmap(mut self) -> Result<()> {
        if let Some(handle) = self.handle.take() {
            nvenc_call!(self.session, nvEncUnmapInputResource, handle.as_ptr());
        }
        Ok(())
    }
}

impl Drop for MappedResource {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take()
            && let Some(unmap) = self.session.api.nvEncUnmapInputResource
        {
            unsafe { unmap(self.session.handle, handle.as_ptr()) };
        }
    }
}

impl Session {
    pub fn open() -> Result<Self> {
        let cuda = unsafe { Library::new("libcuda.so.1")? };
        let driver = unsafe { Library::new("libnvidia-encode.so.1")? };
        let mut api = NV_ENCODE_API_FUNCTION_LIST {
            version: RUST_NV_ENCODE_API_FUNCTION_LIST_VER,
            ..Default::default()
        };
        let mut device = 0;
        let mut context = ptr::null_mut();
        let release;
        // All required symbols are resolved before retaining the context.
        unsafe {
            let create =
                driver
                    .get::<unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS>(
                        b"NvEncodeAPICreateInstance",
                    )?;
            ensure!(
                create(&mut api) == NV_ENC_SUCCESS,
                "NVENC API 13 unavailable"
            );
            api.nvEncDestroyEncoder
                .context("missing nvEncDestroyEncoder")?;
            let init = cuda.get::<unsafe extern "C" fn(u32) -> i32>(b"cuInit")?;
            let get = cuda.get::<unsafe extern "C" fn(*mut i32, i32) -> i32>(b"cuDeviceGet")?;
            let retain = cuda.get::<unsafe extern "C" fn(*mut Handle, i32) -> i32>(
                b"cuDevicePrimaryCtxRetain",
            )?;
            release = *cuda.get::<ReleaseContext>(b"cuDevicePrimaryCtxRelease_v2")?;
            ensure!(
                init(0) == 0 && get(&mut device, 0) == 0,
                "CUDA device 0 unavailable"
            );
            ensure!(
                retain(&mut context, device) == 0,
                "retain CUDA primary context"
            );
        }
        let mut inner = SessionInner {
            handle: ptr::null_mut(),
            api,
            device,
            release,
            _cuda: cuda,
            _driver: driver,
        };
        let mut params = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
            version: RUST_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
            apiVersion: RUST_NVENCAPI_VERSION,
            deviceType: NV_ENC_DEVICE_TYPE_CUDA,
            device: context,
            ..Default::default()
        };
        let open = inner
            .api
            .nvEncOpenEncodeSessionEx
            .context("missing nvEncOpenEncodeSessionEx")?;
        let mut handle = ptr::null_mut();
        let status = unsafe { open(&mut params, &mut handle) };
        ensure!(
            status == NV_ENC_SUCCESS,
            "nvEncOpenEncodeSessionEx returned {status}"
        );
        inner.handle = handle;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Query an encoder capability value for `codec`.
    pub fn get_encode_caps(&self, codec: GUID, cap: NV_ENC_CAPS) -> Result<i32> {
        let mut param = NV_ENC_CAPS_PARAM {
            version: NV_ENC_CAPS_PARAM_VER,
            capsToQuery: cap,
            ..Default::default()
        };
        let mut val: std::os::raw::c_int = 0;
        nvenc_call!(self.inner, nvEncGetEncodeCaps, codec, &mut param, &mut val);
        Ok(val)
    }

    /// Return whether the hardware supports HEVC 4:4:4 (`chromaFormatIDC == 3`) encoding.
    pub fn supports_hevc_yuv444(&self) -> Result<bool> {
        Ok(self.get_encode_caps(guid::CODEC_HEVC, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE)? != 0)
    }

    /// Query the input buffer formats NVENC accepts for this codec.
    pub fn input_formats(&self, codec: GUID) -> Result<Vec<NV_ENC_BUFFER_FORMAT>> {
        let mut count = 0;
        nvenc_call!(self.inner, nvEncGetInputFormatCount, codec, &mut count);
        let mut formats = vec![NV_ENC_BUFFER_FORMAT_UNDEFINED; count as usize];
        if count != 0 {
            let mut written = 0;
            nvenc_call!(
                self.inner,
                nvEncGetInputFormats,
                codec,
                formats.as_mut_ptr(),
                count,
                &mut written
            );
            ensure!(written <= count, "invalid NVENC input format count");
            formats.truncate(written as usize);
        }
        Ok(formats)
    }

    /// Query the default preset configuration for a codec/preset/tuning tuple.
    pub fn preset_config(
        &self,
        codec: GUID,
        preset: GUID,
        tuning: NV_ENC_TUNING_INFO,
    ) -> Result<NV_ENC_CONFIG> {
        let mut cfg = NV_ENC_PRESET_CONFIG {
            version: RUST_NV_ENC_PRESET_CONFIG_VER,
            ..Default::default()
        };
        cfg.presetCfg.version = RUST_NV_ENC_CONFIG_VER;
        nvenc_call!(self.inner, nvEncGetEncodePresetConfigEx, codec, preset, tuning, &mut cfg);
        Ok(cfg.presetCfg)
    }

    /// Initialize the encoder session while keeping the `encodeConfig` pointer strictly local.
    pub fn initialize_encoder(
        &self,
        params: &NV_ENC_INITIALIZE_PARAMS,
        config: &mut NV_ENC_CONFIG,
    ) -> Result<()> {
        let mut local = *params;
        local.encodeConfig = config;
        nvenc_call!(self.inner, nvEncInitializeEncoder, &mut local);
        Ok(())
    }

    /// Reconfigure an active encoder session with updated `params` and `config`.
    pub fn reconfigure_encoder(
        &self,
        params: &NV_ENC_INITIALIZE_PARAMS,
        config: &mut NV_ENC_CONFIG,
    ) -> Result<()> {
        let mut req = NV_ENC_RECONFIGURE_PARAMS {
            version: RUST_NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: *params,
            ..Default::default()
        };
        req.reInitEncodeParams.encodeConfig = config;
        nvenc_call!(self.inner, nvEncReconfigureEncoder, &mut req);
        Ok(())
    }

    pub fn create_input_buffer(
        &self,
        width: u32,
        height: u32,
        format: NV_ENC_BUFFER_FORMAT,
    ) -> Result<InputBuffer> {
        let mut req = NV_ENC_CREATE_INPUT_BUFFER {
            version: RUST_NV_ENC_CREATE_INPUT_BUFFER_VER,
            width,
            height,
            bufferFmt: format,
            ..Default::default()
        };
        nvenc_call!(self.inner, nvEncCreateInputBuffer, &mut req);
        let handle = NonNull::new(req.inputBuffer).context("nvEncCreateInputBuffer returned null")?;
        Ok(InputBuffer {
            session: Arc::clone(&self.inner),
            handle,
        })
    }

    pub fn create_bitstream_buffer(&self) -> Result<BitstreamBuffer> {
        let mut req = NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: RUST_NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
            ..Default::default()
        };
        nvenc_call!(self.inner, nvEncCreateBitstreamBuffer, &mut req);
        let handle =
            NonNull::new(req.bitstreamBuffer).context("nvEncCreateBitstreamBuffer returned null")?;
        Ok(BitstreamBuffer {
            session: Arc::clone(&self.inner),
            handle,
            locked: false,
            last_qp: 0,
        })
    }

    pub fn register_cuda_nv12(
        &self,
        device_ptr: u64,
        width: u32,
        height: u32,
        pitch: u32,
    ) -> Result<RegisteredResource> {
        self.register_cuda_surface(device_ptr, width, height, pitch, NV_ENC_BUFFER_FORMAT_NV12)
    }

    pub fn register_cuda_yuv444(
        &self,
        device_ptr: u64,
        width: u32,
        height: u32,
        pitch: u32,
    ) -> Result<RegisteredResource> {
        self.register_cuda_surface(device_ptr, width, height, pitch, NV_ENC_BUFFER_FORMAT_YUV444)
    }

    /// Register a pitched CUDA input in the session's NVENC buffer format.
    /// Keep the allocation alive until the returned registration is dropped.
    pub fn register_cuda_surface(
        &self,
        device_ptr: u64,
        width: u32,
        height: u32,
        pitch: u32,
        buffer_format: NV_ENC_BUFFER_FORMAT,
    ) -> Result<RegisteredResource> {
        let mut reg = NV_ENC_REGISTER_RESOURCE {
            version: RUST_NV_ENC_REGISTER_RESOURCE_VER,
            resourceType: NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
            width,
            height,
            pitch,
            resourceToRegister: device_ptr as Handle,
            bufferFormat: buffer_format,
            ..Default::default()
        };
        nvenc_call!(self.inner, nvEncRegisterResource, &mut reg);
        let handle =
            NonNull::new(reg.registeredResource).context("nvEncRegisterResource returned null")?;
        Ok(RegisteredResource {
            session: Arc::clone(&self.inner),
            handle,
        })
    }

    pub fn map_input_resource(&self, registered: &RegisteredResource) -> Result<MappedResource> {
        let mut map = NV_ENC_MAP_INPUT_RESOURCE {
            version: RUST_NV_ENC_MAP_INPUT_RESOURCE_VER,
            registeredResource: registered.handle.as_ptr(),
            ..Default::default()
        };
        nvenc_call!(self.inner, nvEncMapInputResource, &mut map);
        let handle =
            NonNull::new(map.mappedResource).context("nvEncMapInputResource returned null")?;
        Ok(MappedResource {
            session: Arc::clone(&self.inner),
            handle: Some(handle),
            format: map.mappedBufferFmt,
        })
    }

    pub fn invalidate_ref_frames(&self, invalid_ref_timestamp: u64) -> Result<()> {
        nvenc_call!(self.inner, nvEncInvalidateRefFrames, invalid_ref_timestamp);
        Ok(())
    }

    pub fn encode_picture(
        &self,
        input: EncodeInput<'_>,
        output: &BitstreamBuffer,
        params: PictureParams,
    ) -> Result<()> {
        self.encode_picture_with_hevc_ltr(input, output, params, HevcLtrParams::default())
    }

    pub fn encode_picture_with_hevc_ltr(
        &self,
        input: EncodeInput<'_>,
        output: &BitstreamBuffer,
        params: PictureParams,
        ltr: HevcLtrParams,
    ) -> Result<()> {
        self.encode_hevc_picture(input, output, params, ltr, &[])
    }

    /// HEVC supports one packed NVENC_EXTERNAL_ME_HINT per 16x16 block.
    /// When enabled at initialization a table is required on every P picture.
    pub fn encode_hevc_picture(
        &self,
        input: EncodeInput<'_>,
        output: &BitstreamBuffer,
        params: PictureParams,
        ltr: HevcLtrParams,
        hints: &[u32],
    ) -> Result<()> {
        let mut pic = NV_ENC_PIC_PARAMS {
            version: RUST_NV_ENC_PIC_PARAMS_VER,
            inputWidth: params.width,
            inputHeight: params.height,
            inputBuffer: input.raw_handle(),
            inputPitch: params.pitch,
            outputBitstream: output.handle.as_ptr(),
            bufferFmt: params.format,
            pictureStruct: NV_ENC_PIC_STRUCT_FRAME,
            encodePicFlags: params.flags,
            inputTimeStamp: params.timestamp,
            ..Default::default()
        };
        if !hints.is_empty() {
            const _: () = assert!(
                size_of::<NVENC_EXTERNAL_ME_HINT>() == size_of::<u32>()
                    && align_of::<NVENC_EXTERNAL_ME_HINT>() == align_of::<u32>()
            );
            let blocks = params.width.div_ceil(16) as usize * params.height.div_ceil(16) as usize;
            ensure!(hints.len() == blocks, "incorrect HEVC motion hint count");
            pic.meHintCountsPerBlock[0].set_numCandsPerBlk16x16(1);
            // NVENC's input-only field uses a mutable pointer in the C ABI.
            pic.meExternalHints = hints.as_ptr().cast_mut().cast();
            pic.meHintRefPicDist[0] = 1;
        }
        if ltr.mark_frame_idx.is_some() || ltr.use_frame_bitmap.is_some() {
            let hevc = unsafe { &mut pic.codecPicParams.hevcPicParams };
            if let Some(idx) = ltr.mark_frame_idx {
                hevc.set_ltrMarkFrame(1);
                hevc.ltrMarkFrameIdx = idx;
            }
            if let Some(bitmap) = ltr.use_frame_bitmap {
                hevc.set_ltrUseFrames(1);
                hevc.ltrUseFrameBitmap = bitmap;
                hevc.ltrUsageMode = 0;
            }
        }
        nvenc_call!(self.inner, nvEncEncodePicture, &mut pic);
        Ok(())
    }
}
