// SPDX-License-Identifier: MIT
//! Single, synchronous HEVC picture sequence. CUDA and NVENC are loaded only on use.
use anyhow::{Context, Result, ensure};
use std::ptr;
use vvv_nvenc_driver::{Handle, Session, sys::*};

#[derive(Default)]
struct Slot {
    output: Handle,
    surface: Option<cuda_scanout::Nv12Surface>,
    registered: Handle,
    mapped: Handle,
    pending: bool,
}

pub(super) struct Nvidia {
    format: NV_ENC_BUFFER_FORMAT,
    input: Handle,
    slots: [Slot; crate::TILE_COUNT],
    tile_count: u32,
    params: NV_ENC_INITIALIZE_PARAMS,
    config: NV_ENC_CONFIG,
    pts: u64,
    driver: Session,
}

// These identifiers come from nvEncodeAPI.h. The SDK defines them as static C aggregates.
const CODEC: GUID = GUID {
    Data1: 0x790cdc88,
    Data2: 0x4522,
    Data3: 0x4d7b,
    Data4: [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 3],
};
const PRESET_P1: GUID = GUID {
    Data1: 0xfc0a8d3e,
    Data2: 0x45f8,
    Data3: 0x4cf8,
    Data4: [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
};
const FREXT: GUID = GUID {
    Data1: 0x51ec32b5,
    Data2: 0x1b4c,
    Data3: 0x453c,
    Data4: [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
};
const MAIN10: GUID = GUID {
    Data1: 0xfa4d2b6c,
    Data2: 0x3a5b,
    Data3: 0x411a,
    Data4: [0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5],
};
const MAIN: GUID = GUID {
    Data1: 0xb514c39a,
    Data2: 0xb55b,
    Data3: 0x40fa,
    Data4: [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
};

macro_rules! call {
    ($s:ident, $name:ident, $($arg:expr),*) => {{
        let f = $s.driver.api().$name.context(concat!("missing NVIDIA function ", stringify!($name)))?;
        let status = unsafe { f($($arg),*) };
        ensure!(status == NV_ENC_SUCCESS, "{} returned NVIDIA status {}", stringify!($name),status);
    }}
}

impl Nvidia {
    pub(super) fn open(layout: super::TileLayout, cfg: &super::EncoderConfig) -> Result<Self> {
        let full_chroma = cfg.chroma == super::Chroma::Yuv444;
        let tile_count = u32::try_from(layout.tile_count)?;
        let mut s = Self {
            format: match (cfg.color.transfer == super::Transfer::Pq, full_chroma) {
                (true, true) => NV_ENC_BUFFER_FORMAT_YUV444_10BIT,
                (true, false) => NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
                (false, true) => NV_ENC_BUFFER_FORMAT_YUV444,
                (false, false) => NV_ENC_BUFFER_FORMAT_NV12,
            },
            driver: Session::open()?,
            input: ptr::null_mut(),
            slots: Default::default(),
            tile_count,
            config: Default::default(),
            params: Default::default(),
            pts: 0,
        };
        let picture_rate = cfg.fps.saturating_mul(tile_count);
        tracing::info!(
            preset = "P1",
            bitrate_bps = ?cfg.bitrate_bps,
            fps = cfg.fps,
            picture_rate,
            "Apple HEVC encoder configuration"
        );
        let mut preset = NV_ENC_PRESET_CONFIG {
            version: RUST_NV_ENC_PRESET_CONFIG_VER,
            ..Default::default()
        };
        preset.presetCfg.version = RUST_NV_ENC_CONFIG_VER;
        call!(
            s,
            nvEncGetEncodePresetConfigEx,
            s.driver.handle(),
            CODEC,
            PRESET_P1,
            NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            &mut preset
        );
        let mut c = preset.presetCfg;
        c.profileGUID = if full_chroma {
            FREXT
        } else if cfg.color.transfer == super::Transfer::Pq {
            MAIN10
        } else {
            MAIN
        };
        c.gopLength = u32::MAX;
        c.frameIntervalP = 1;
        c.rcParams.set_enableLookahead(0);
        c.rcParams.set_zeroReorderDelay(1);
        let bitrate = u32::try_from(cfg.bitrate_bps.context("missing average bitrate")?)?;
        ensure!(picture_rate > 0 && bitrate > 0, "invalid encoder rate");
        c.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
        c.rcParams.averageBitRate = bitrate;
        c.rcParams.vbvBufferSize = bitrate.div_ceil(picture_rate);
        let hevc = unsafe { &mut c.encodeCodecConfig.hevcConfig };
        if cfg.color.transfer == super::Transfer::Pq {
            hevc.inputBitDepth = NV_ENC_BIT_DEPTH_10;
            hevc.outputBitDepth = NV_ENC_BIT_DEPTH_10;
        }
        hevc.idrPeriod = u32::MAX;
        hevc.maxNumRefFramesInDPB = 4;
        hevc.numRefL0 = NV_ENC_NUM_REF_FRAMES_4;
        hevc.set_repeatSPSPPS(1);
        hevc.set_chromaFormatIDC(if full_chroma { 3 } else { 1 });
        let vui = &mut hevc.hevcVUIParameters;
        vui.videoSignalTypePresentFlag = 1;
        vui.videoFullRangeFlag = cfg.color.full_range.into();
        vui.colourDescriptionPresentFlag = 1;
        vui.colourPrimaries = match cfg.color.primaries {
            super::Primaries::Bt709 => 1,
            super::Primaries::DisplayP3 => 12,
        };
        vui.transferCharacteristics = match cfg.color.transfer {
            super::Transfer::Bt709 => 1,
            super::Transfer::Srgb => 13,
            super::Transfer::Pq => 16,
        };
        vui.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
        s.config = c;
        s.params = NV_ENC_INITIALIZE_PARAMS {
            version: RUST_NV_ENC_INITIALIZE_PARAMS_VER,
            encodeGUID: CODEC,
            presetGUID: PRESET_P1,
            tuningInfo: NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            encodeWidth: layout.width,
            encodeHeight: layout.tile_height,
            darWidth: layout.width,
            darHeight: layout.tile_height,
            frameRateNum: picture_rate,
            frameRateDen: 1,
            enablePTD: 1,
            ..Default::default()
        };
        // Keep the borrowed config pointer local; the owning Rust object can move after open.
        let mut params = s.params;
        params.encodeConfig = &mut s.config;
        call!(s, nvEncInitializeEncoder, s.driver.handle(), &mut params);
        let mut input = NV_ENC_CREATE_INPUT_BUFFER {
            version: RUST_NV_ENC_CREATE_INPUT_BUFFER_VER,
            width: layout.width,
            height: layout.tile_height,
            bufferFmt: s.format,
            ..Default::default()
        };
        call!(s, nvEncCreateInputBuffer, s.driver.handle(), &mut input);
        s.input = input.inputBuffer;
        let mut output = NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: RUST_NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
            ..Default::default()
        };
        for slot in &mut s.slots {
            call!(
                s,
                nvEncCreateBitstreamBuffer,
                s.driver.handle(),
                &mut output
            );
            slot.output = output.bitstreamBuffer;
        }
        Ok(s)
    }

    pub(super) fn rate(&mut self, bitrate: u32) -> Result<()> {
        let mut config = self.config;
        ensure!(bitrate > 0, "invalid average bitrate");
        config.rcParams.vbvBufferSize = bitrate.div_ceil(self.params.frameRateNum);
        config.rcParams.averageBitRate = bitrate;
        let mut p = NV_ENC_RECONFIGURE_PARAMS {
            version: RUST_NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: self.params,
            ..Default::default()
        };
        p.reInitEncodeParams.encodeConfig = &mut config;
        call!(self, nvEncReconfigureEncoder, self.driver.handle(), &mut p);
        self.config = config;
        Ok(())
    }

    pub(super) fn set_fps(&mut self, fps: u32) -> Result<()> {
        let picture_rate = fps.clamp(1, 240).saturating_mul(self.tile_count);
        if picture_rate == self.params.frameRateNum {
            return Ok(());
        }
        let mut params = self.params;
        let mut config = self.config;
        params.frameRateNum = picture_rate;
        config.rcParams.vbvBufferSize = config.rcParams.averageBitRate.div_ceil(picture_rate);
        let mut p = NV_ENC_RECONFIGURE_PARAMS {
            version: RUST_NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: params,
            ..Default::default()
        };
        p.reInitEncodeParams.encodeConfig = &mut config;
        call!(self, nvEncReconfigureEncoder, self.driver.handle(), &mut p);
        self.params = params;
        self.config = config;
        Ok(())
    }

    pub(super) fn encode(
        &mut self,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        rows: usize,
        kind: super::PicKind,
    ) -> Result<Vec<u8>> {
        let w = self.params.encodeWidth as usize;
        let h = self.params.encodeHeight as usize;
        let full_chroma = self.format == NV_ENC_BUFFER_FORMAT_YUV444;
        let chroma_size = rows * w / if full_chroma { 1 } else { 4 };
        ensure!(
            rows >= 2
                && rows <= h
                && rows % 2 == 0
                && y.len() >= rows * w
                && u.len() >= chroma_size
                && v.len() >= chroma_size,
            "invalid HEVC tile planes"
        );
        let mut lock = NV_ENC_LOCK_INPUT_BUFFER {
            version: RUST_NV_ENC_LOCK_INPUT_BUFFER_VER,
            inputBuffer: self.input,
            ..Default::default()
        };
        call!(self, nvEncLockInputBuffer, self.driver.handle(), &mut lock);
        let pitch = lock.pitch as usize;
        if lock.bufferDataPtr.is_null() || pitch < w {
            call!(
                self,
                nvEncUnlockInputBuffer,
                self.driver.handle(),
                self.input
            );
            anyhow::bail!("invalid NVENC input surface");
        }
        // Each NV12 allocation has h luma rows and h/2 UV rows at the driver-supplied pitch.
        // Write visible bytes only; padding can be uninitialized.
        for i in 0..h {
            let off = i.min(rows - 1) * w;
            unsafe {
                ptr::copy_nonoverlapping(
                    y[off..].as_ptr(),
                    lock.bufferDataPtr.cast::<u8>().add(i * pitch),
                    w,
                );
            }
        }
        if full_chroma {
            for (plane, src) in [u, v].into_iter().enumerate() {
                for i in 0..h {
                    let off = i.min(rows - 1) * w;
                    unsafe {
                        let dst = lock
                            .bufferDataPtr
                            .cast::<u8>()
                            .add(((plane + 1) * h + i) * pitch);
                        ptr::copy_nonoverlapping(src[off..].as_ptr(), dst, w);
                    }
                }
            }
        } else {
            for i in 0..h / 2 {
                let off = i.min(rows / 2 - 1) * (w / 2);
                let dst = unsafe { lock.bufferDataPtr.cast::<u8>().add((h + i) * pitch) };
                for x in 0..w / 2 {
                    unsafe {
                        dst.add(2 * x).write(u[off + x]);
                        dst.add(2 * x + 1).write(v[off + x]);
                    }
                }
            }
        }
        call!(
            self,
            nvEncUnlockInputBuffer,
            self.driver.handle(),
            self.input
        );
        self.submit_picture(0, self.input, 0, kind)?;
        self.finish(0)
    }

    /// Encode a PQ strip as 10-bit limited-range YCbCr with a BT.709 matrix.
    pub(super) fn encode_pq(
        &mut self,
        rgb: &[u32],
        rows: usize,
        kind: super::PicKind,
    ) -> Result<Vec<u8>> {
        let w = self.params.encodeWidth as usize;
        let h = self.params.encodeHeight as usize;
        let full = self.format == NV_ENC_BUFFER_FORMAT_YUV444_10BIT;
        ensure!(
            rows >= 2 && rows <= h && rows % 2 == 0 && rgb.len() >= w * rows,
            "invalid PQ tile"
        );
        let mut lock = NV_ENC_LOCK_INPUT_BUFFER {
            version: RUST_NV_ENC_LOCK_INPUT_BUFFER_VER,
            inputBuffer: self.input,
            ..Default::default()
        };
        call!(self, nvEncLockInputBuffer, self.driver.handle(), &mut lock);
        let pitch = lock.pitch as usize;
        let valid = !lock.bufferDataPtr.is_null() && pitch >= 2 * w && pitch % 2 == 0;
        if valid {
            // NVENC stores the ten significant bits in the high bits of each word.
            let stride = pitch / 2;
            let planes = if full { 3 * h } else { h + h / 2 };
            let dst = unsafe {
                std::slice::from_raw_parts_mut(lock.bufferDataPtr.cast::<u16>(), stride * planes)
            };
            let convert = |pixel: u32| {
                let r = (pixel & 1023) as f32;
                let g = ((pixel >> 10) & 1023) as f32;
                let b = ((pixel >> 20) & 1023) as f32;
                let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                [
                    64. + y * (876. / 1023.),
                    512. + (b - y) * (896. / (1023. * 1.8556)),
                    512. + (r - y) * (896. / (1023. * 1.5748)),
                ]
            };
            let word = |v: f32| (v.round().clamp(0., 1023.) as u16) << 6;
            for y in (0..h).step_by(2) {
                for x in (0..w).step_by(2) {
                    let mut chroma = [0.; 2];
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let [l, u, v] = convert(rgb[(y + dy).min(rows - 1) * w + x + dx]);
                            let pos = (y + dy) * stride + x + dx;
                            dst[pos] = word(l);
                            if full {
                                dst[h * stride + pos] = word(u);
                                dst[2 * h * stride + pos] = word(v);
                            } else {
                                chroma[0] += u;
                                chroma[1] += v;
                            }
                        }
                    }
                    if !full {
                        let pos = (h + y / 2) * stride + x;
                        dst[pos] = word(chroma[0] / 4.);
                        dst[pos + 1] = word(chroma[1] / 4.);
                    }
                }
            }
        }
        call!(
            self,
            nvEncUnlockInputBuffer,
            self.driver.handle(),
            self.input
        );
        ensure!(valid, "invalid 10-bit input surface");
        self.submit_picture(0, self.input, 0, kind)?;
        self.finish(0)
    }

    pub(super) fn submit_tile(
        &mut self,
        buffer: &crate::capture::DmabufBuffer,
        pic: &super::TilePic,
        y: u32,
        full_range: bool,
    ) -> Result<()> {
        let slot = &mut self.slots[pic.tile];
        ensure!(
            !slot.pending && slot.mapped.is_null(),
            "NVENC tile still in use"
        );
        if slot.surface.is_none() {
            let surface =
                cuda_scanout::Nv12Surface::new(self.params.encodeWidth, self.params.encodeHeight)?;
            let mut registration = NV_ENC_REGISTER_RESOURCE {
                version: RUST_NV_ENC_REGISTER_RESOURCE_VER,
                resourceType: NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
                width: self.params.encodeWidth,
                height: self.params.encodeHeight,
                pitch: surface.pitch(),
                resourceToRegister: surface.device_ptr() as Handle,
                bufferFormat: NV_ENC_BUFFER_FORMAT_NV12,
                ..Default::default()
            };
            call!(
                self,
                nvEncRegisterResource,
                self.driver.handle(),
                &mut registration
            );
            slot.registered = registration.registeredResource;
            slot.surface = Some(surface);
            if pic.tile == 0 {
                tracing::info!(
                    width = self.params.encodeWidth,
                    tile_height = self.params.encodeHeight,
                    "Apple HEVC using pipelined CUDA NV12 tiles"
                );
            }
        }
        let surface = slot.surface.as_mut().unwrap();
        let color = if full_range {
            cuda_scanout::ColorSpace::Bt709Full
        } else {
            cuda_scanout::ColorSpace::Bt709Limited
        };
        buffer
            .with_gpu_source(|src, badge| surface.convert(src, y, color, badge))
            .context("Apple HEVC GPU frame missing CUDA source")??;
        let pitch = surface.pitch();
        let mut map = NV_ENC_MAP_INPUT_RESOURCE {
            version: RUST_NV_ENC_MAP_INPUT_RESOURCE_VER,
            registeredResource: slot.registered,
            ..Default::default()
        };
        call!(self, nvEncMapInputResource, self.driver.handle(), &mut map);
        slot.mapped = map.mappedResource;
        self.submit_picture(pic.tile, map.mappedResource, pitch, pic.kind)
    }

    fn submit_picture(
        &mut self,
        index: usize,
        input: Handle,
        pitch: u32,
        kind: super::PicKind,
    ) -> Result<()> {
        let mut pic = NV_ENC_PIC_PARAMS {
            version: RUST_NV_ENC_PIC_PARAMS_VER,
            inputWidth: self.params.encodeWidth,
            inputHeight: self.params.encodeHeight,
            inputBuffer: input,
            inputPitch: pitch,
            outputBitstream: self.slots[index].output,
            bufferFmt: self.format,
            pictureStruct: NV_ENC_PIC_STRUCT_FRAME,
            encodePicFlags: match kind {
                super::PicKind::Idr => NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS,
                super::PicKind::Intra => NV_ENC_PIC_FLAG_FORCEINTRA,
                super::PicKind::Inter => 0,
            },
            inputTimeStamp: self.pts,
            ..Default::default()
        };
        self.pts += 1;
        call!(self, nvEncEncodePicture, self.driver.handle(), &mut pic);
        self.slots[index].pending = true;
        Ok(())
    }

    pub(super) fn finish(&mut self, index: usize) -> Result<Vec<u8>> {
        let slot = &mut self.slots[index];
        ensure!(slot.pending, "NVENC tile has no pending output");
        let mut bits = NV_ENC_LOCK_BITSTREAM {
            version: RUST_NV_ENC_LOCK_BITSTREAM_VER,
            outputBitstream: slot.output,
            ..Default::default()
        };
        call!(self, nvEncLockBitstream, self.driver.handle(), &mut bits);
        let data = if bits.bitstreamBufferPtr.is_null() || bits.bitstreamSizeInBytes == 0 {
            None
        } else {
            Some(super::nal::strip_sei(unsafe {
                std::slice::from_raw_parts(
                    bits.bitstreamBufferPtr.cast(),
                    bits.bitstreamSizeInBytes as usize,
                )
            }))
        };
        call!(
            self,
            nvEncUnlockBitstream,
            self.driver.handle(),
            slot.output
        );
        slot.pending = false;
        if !slot.mapped.is_null() {
            call!(
                self,
                nvEncUnmapInputResource,
                self.driver.handle(),
                slot.mapped
            );
            slot.mapped = ptr::null_mut();
        }
        data.context("empty NVENC bitstream")
    }
}
impl Drop for Nvidia {
    fn drop(&mut self) {
        // A failure midway through a batch can leave earlier submissions outstanding.
        for index in 0..self.slots.len() {
            if self.slots[index].pending {
                let _ = self.finish(index);
            }
        }
        unsafe {
            for slot in &mut self.slots {
                if !slot.mapped.is_null() {
                    if let Some(f) = self.driver.api().nvEncUnmapInputResource {
                        f(self.driver.handle(), slot.mapped);
                    }
                }
                if !slot.registered.is_null() {
                    if let Some(f) = self.driver.api().nvEncUnregisterResource {
                        f(self.driver.handle(), slot.registered);
                    }
                }
                self.driver.destroy_bitstream(slot.output);
            }
            self.driver.destroy_input(self.input);
        }
    }
}
