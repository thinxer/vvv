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
use std::{ffi::c_void, ptr};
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
    ($self:ident, $name:ident $(, $arg:expr)*) => {{
        let f = $self
            .api
            .$name
            .context(concat!("missing NVIDIA function ", stringify!($name)))?;
        let status = unsafe { f($self.handle $(, $arg)*) };
        ensure!(
            status == NV_ENC_SUCCESS,
            "{} returned NVIDIA status {}",
            stringify!($name),
            status
        );
    }};
}

/// Owns one encoder session and the retained CUDA context it uses. The codec
/// owner releases its registered surfaces and buffers before dropping this.
pub struct Session {
    handle: Handle,
    api: NV_ENCODE_API_FUNCTION_LIST,
    device: i32,
    release: ReleaseContext,
    _cuda: Library,
    _driver: Library,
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
        let mut session = Self {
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
        let open = session
            .api
            .nvEncOpenEncodeSessionEx
            .context("missing nvEncOpenEncodeSessionEx")?;
        let mut handle = ptr::null_mut();
        let status = unsafe { open(&mut params, &mut handle) };
        ensure!(
            status == NV_ENC_SUCCESS,
            "nvEncOpenEncodeSessionEx returned {status}"
        );
        session.handle = handle;
        Ok(session)
    }

    pub fn handle(&self) -> Handle {
        self.handle
    }

    pub fn api(&self) -> &NV_ENCODE_API_FUNCTION_LIST {
        &self.api
    }

    /// Query an encoder capability value for `codec`.
    pub fn get_encode_caps(&self, codec: GUID, cap: NV_ENC_CAPS) -> Result<i32> {
        let mut param = NV_ENC_CAPS_PARAM {
            version: NV_ENC_CAPS_PARAM_VER,
            capsToQuery: cap,
            ..Default::default()
        };
        let mut val: std::os::raw::c_int = 0;
        nvenc_call!(self, nvEncGetEncodeCaps, codec, &mut param, &mut val);
        Ok(val)
    }

    /// Return whether the hardware supports HEVC 4:4:4 (`chromaFormatIDC == 3`) encoding.
    pub fn supports_hevc_yuv444(&self) -> Result<bool> {
        Ok(self.get_encode_caps(guid::CODEC_HEVC, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE)? != 0)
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
        nvenc_call!(self, nvEncGetEncodePresetConfigEx, codec, preset, tuning, &mut cfg);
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
        nvenc_call!(self, nvEncInitializeEncoder, &mut local);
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
        nvenc_call!(self, nvEncReconfigureEncoder, &mut req);
        Ok(())
    }

    pub fn create_input_buffer(
        &self,
        width: u32,
        height: u32,
        format: NV_ENC_BUFFER_FORMAT,
    ) -> Result<Handle> {
        let mut req = NV_ENC_CREATE_INPUT_BUFFER {
            version: RUST_NV_ENC_CREATE_INPUT_BUFFER_VER,
            width,
            height,
            bufferFmt: format,
            ..Default::default()
        };
        nvenc_call!(self, nvEncCreateInputBuffer, &mut req);
        Ok(req.inputBuffer)
    }

    pub fn create_bitstream_buffer(&self) -> Result<Handle> {
        let mut req = NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: RUST_NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
            ..Default::default()
        };
        nvenc_call!(self, nvEncCreateBitstreamBuffer, &mut req);
        Ok(req.bitstreamBuffer)
    }

    pub fn lock_input_buffer(&self, input: Handle) -> Result<NV_ENC_LOCK_INPUT_BUFFER> {
        let mut lock = NV_ENC_LOCK_INPUT_BUFFER {
            version: RUST_NV_ENC_LOCK_INPUT_BUFFER_VER,
            inputBuffer: input,
            ..Default::default()
        };
        nvenc_call!(self, nvEncLockInputBuffer, &mut lock);
        Ok(lock)
    }

    pub fn unlock_input_buffer(&self, input: Handle) -> Result<()> {
        nvenc_call!(self, nvEncUnlockInputBuffer, input);
        Ok(())
    }

    pub fn register_cuda_nv12(
        &self,
        device_ptr: u64,
        width: u32,
        height: u32,
        pitch: u32,
    ) -> Result<Handle> {
        self.register_cuda_surface(device_ptr, width, height, pitch, NV_ENC_BUFFER_FORMAT_NV12)
    }

    pub fn register_cuda_yuv444(
        &self,
        device_ptr: u64,
        width: u32,
        height: u32,
        pitch: u32,
    ) -> Result<Handle> {
        self.register_cuda_surface(device_ptr, width, height, pitch, NV_ENC_BUFFER_FORMAT_YUV444)
    }

    fn register_cuda_surface(
        &self,
        device_ptr: u64,
        width: u32,
        height: u32,
        pitch: u32,
        buffer_format: NV_ENC_BUFFER_FORMAT,
    ) -> Result<Handle> {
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
        nvenc_call!(self, nvEncRegisterResource, &mut reg);
        Ok(reg.registeredResource)
    }

    pub fn map_input_resource(&self, registered: Handle) -> Result<(Handle, NV_ENC_BUFFER_FORMAT)> {
        let mut map = NV_ENC_MAP_INPUT_RESOURCE {
            version: RUST_NV_ENC_MAP_INPUT_RESOURCE_VER,
            registeredResource: registered,
            ..Default::default()
        };
        nvenc_call!(self, nvEncMapInputResource, &mut map);
        Ok((map.mappedResource, map.mappedBufferFmt))
    }

    pub fn unmap_input_resource(&self, mapped: Handle) -> Result<()> {
        nvenc_call!(self, nvEncUnmapInputResource, mapped);
        Ok(())
    }

    pub fn encode_picture(&self, pic: &mut NV_ENC_PIC_PARAMS) -> Result<()> {
        nvenc_call!(self, nvEncEncodePicture, pic);
        Ok(())
    }

    pub fn lock_bitstream(&self, bitstream: Handle) -> Result<NV_ENC_LOCK_BITSTREAM> {
        let mut bits = NV_ENC_LOCK_BITSTREAM {
            version: RUST_NV_ENC_LOCK_BITSTREAM_VER,
            outputBitstream: bitstream,
            ..Default::default()
        };
        nvenc_call!(self, nvEncLockBitstream, &mut bits);
        Ok(bits)
    }

    pub fn unlock_bitstream(&self, bitstream: Handle) -> Result<()> {
        nvenc_call!(self, nvEncUnlockBitstream, bitstream);
        Ok(())
    }

    /// # Safety
    /// A non-null handle must be a registered resource owned by this session with no active map.
    pub unsafe fn unregister_resource(&self, registered: Handle) {
        if !registered.is_null()
            && let Some(f) = self.api.nvEncUnregisterResource
        {
            unsafe { f(self.handle, registered) };
        }
    }

    /// # Safety
    /// A non-null buffer must be an unlocked, live input buffer owned by this session.
    pub unsafe fn destroy_input(&self, buffer: Handle) {
        if !buffer.is_null()
            && let Some(destroy) = self.api.nvEncDestroyInputBuffer
        {
            unsafe { destroy(self.handle, buffer) };
        }
    }

    /// # Safety
    /// A non-null buffer must be an unlocked, live bitstream buffer owned by this session.
    pub unsafe fn destroy_bitstream(&self, buffer: Handle) {
        if !buffer.is_null()
            && let Some(destroy) = self.api.nvEncDestroyBitstreamBuffer
        {
            unsafe { destroy(self.handle, buffer) };
        }
    }
}

impl Drop for Session {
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
