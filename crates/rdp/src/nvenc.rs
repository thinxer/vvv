//! NVIDIA API 13 H.264 encoder. The driver owns the buffers; each session is used serially.
use anyhow::{Result, ensure};

use vvv_nvenc_driver::{
    BitstreamBuffer, EncodeInput, InputBuffer, PictureParams, RegisteredResource, Session, guid,
    sys::*,
};

pub struct Nvenc {
    input: Option<InputBuffer>,
    output: BitstreamBuffer,
    // Declare `gpu_registered` BEFORE `gpu_surface` so Drop runs unregister -> cuMemFree.
    gpu_registered: Option<RegisteredResource>,
    gpu_surface: Option<cuda_scanout::Nv12Surface>,
    visible: (usize, usize),
    coded: (u32, u32),
    pts: u64,
    config: NV_ENC_CONFIG,
    params: NV_ENC_INITIALIZE_PARAMS,
    attempted_rate: u32,
    driver: Session,
}
// The CUDA primary context and NVENC session support calls from different threads.
// Graphics holds the per-session mutex across every operation.
unsafe impl Send for Nvenc {}

impl Nvenc {
    pub fn new(
        width: u16,
        height: u16,
        avg_bitrate: std::num::NonZeroU32,
        fps: u32,
    ) -> Result<Self> {
        ensure!(
            width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0,
            "NV12 requires even dimensions"
        );
        let coded = (
            u32::from(width).next_multiple_of(16),
            u32::from(height).next_multiple_of(16),
        );
        let fps = fps.clamp(1, 240);
        let driver = Session::open()?;
        let (params, config, output) = Self::initialize(&driver, coded, avg_bitrate.get(), fps)?;
        Ok(Self {
            driver,
            input: None,
            output,
            gpu_surface: None,
            gpu_registered: None,
            visible: (width.into(), height.into()),
            coded,
            pts: 0,
            config,
            params,
            attempted_rate: avg_bitrate.get(),
        })
    }

    fn initialize(
        driver: &Session,
        (w, h): (u32, u32),
        avg_bitrate: u32,
        fps: u32,
    ) -> Result<(NV_ENC_INITIALIZE_PARAMS, NV_ENC_CONFIG, BitstreamBuffer)> {
        let preset = if u64::from(w) * u64::from(h) * u64::from(fps) > 3840 * 2160 * 60 {
            guid::PRESET_P1
        } else {
            guid::PRESET_P4
        };
        let mut cfg = driver.preset_config(
            guid::CODEC_H264,
            preset,
            NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
        )?;
        cfg.profileGUID = guid::PROFILE_H264_HIGH;
        cfg.gopLength = fps.saturating_mul(10);
        cfg.frameIntervalP = 1;
        cfg.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
        cfg.rcParams.averageBitRate = avg_bitrate;
        cfg.rcParams.vbvBufferSize = avg_bitrate.div_ceil(fps);
        cfg.rcParams.set_enableLookahead(0);
        cfg.rcParams.set_zeroReorderDelay(1);
        let h264 = unsafe { &mut cfg.encodeCodecConfig.h264Config };
        h264.idrPeriod = cfg.gopLength;
        h264.chromaFormatIDC = 1;
        // Keep optional video signal metadata absent for Windows App.
        h264.h264VUIParameters.videoSignalTypePresentFlag = 0;
        h264.h264VUIParameters.colourDescriptionPresentFlag = 0;
        let params = NV_ENC_INITIALIZE_PARAMS {
            version: RUST_NV_ENC_INITIALIZE_PARAMS_VER,
            encodeGUID: guid::CODEC_H264,
            presetGUID: preset,
            tuningInfo: NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            encodeWidth: w,
            encodeHeight: h,
            darWidth: w,
            darHeight: h,
            frameRateNum: fps,
            frameRateDen: 1,
            enablePTD: 1,
            ..Default::default()
        };
        driver.initialize_encoder(&params, &mut cfg)?;
        let output = driver.create_bitstream_buffer()?;
        Ok((params, cfg, output))
    }

    pub fn set_bitrate(&mut self, target: u32) {
        if target == self.attempted_rate {
            return;
        }
        self.attempted_rate = target;
        if let Err(e) = self.reconfigure(target) {
            tracing::warn!("IronRDP NVENC bitrate update failed: {e}");
        }
    }

    fn reconfigure(&mut self, target: u32) -> Result<()> {
        self.output.unlock()?;
        let mut config = self.config;
        config.rcParams.averageBitRate = target;
        config.rcParams.vbvBufferSize = target.div_ceil(self.params.frameRateNum);
        self.driver.reconfigure_encoder(&self.params, &mut config)?;
        self.config = config;
        tracing::info!("IronRDP H.264 target {target} bps");
        Ok(())
    }

    pub fn set_fps(&mut self, fps: u32) {
        if let Err(e) = self.reconfigure_fps(fps) {
            tracing::warn!("IronRDP H.264 fps reconfigure({fps}) failed: {e:#}");
        }
    }

    fn reconfigure_fps(&mut self, fps: u32) -> Result<()> {
        let fps = fps.clamp(1, 240);
        if fps == self.params.frameRateNum {
            return Ok(());
        }
        self.output.unlock()?;
        let mut params = self.params;
        let mut config = self.config;
        params.frameRateNum = fps;
        config.gopLength = fps.saturating_mul(10);
        config.encodeCodecConfig.h264Config.idrPeriod = config.gopLength;
        config.rcParams.vbvBufferSize = config.rcParams.averageBitRate.div_ceil(fps);
        self.driver.reconfigure_encoder(&params, &mut config)?;
        self.params = params;
        self.config = config;
        tracing::info!("IronRDP H.264 target {fps} fps");
        Ok(())
    }

    pub fn encode(&mut self, y: &[u8], uv: &[u8]) -> Result<&[u8]> {
        let (w, h) = self.visible;
        let (cw, ch) = self.coded;
        ensure!(
            y.len() >= w * h && uv.len() >= w * h / 2,
            "invalid NV12 planes"
        );
        self.output.unlock()?;
        if self.input.is_none() {
            self.input = Some(
                self.driver
                    .create_input_buffer(cw, ch, NV_ENC_BUFFER_FORMAT_NV12)?,
            );
        }
        let input = self.input.as_mut().unwrap();
        input.with_locked(|lock| {
            let pitch = lock.pitch();
            let rows = lock.bytes_mut(cw as usize, (ch as usize) * 3 / 2)?;
            let (luma, chroma) = rows.split_at_mut(pitch * ch as usize);
            upload(luma, pitch, y, w, h, cw as usize, 1);
            upload(chroma, pitch, uv, w, h / 2, cw as usize, 2);
            Ok(())
        })?;
        let ts = self.pts;
        self.pts += 1;
        let input = self.input.as_ref().unwrap();
        self.driver.encode_picture(
            EncodeInput::Cpu(input),
            &self.output,
            PictureParams {
                width: cw,
                height: ch,
                pitch: 0,
                format: NV_ENC_BUFFER_FORMAT_NV12,
                flags: 0,
                timestamp: ts,
            },
        )?;
        self.output.lock()
    }

    pub fn encode_gpu(
        &mut self,
        src: cuda_scanout::GpuSource,
        badge: Option<&cuda_scanout::overlay::Stamp>,
    ) -> Result<&[u8]> {
        let (w, h) = self.coded;
        self.output.unlock()?;
        if self.gpu_surface.is_none() {
            let surface = cuda_scanout::Nv12Surface::new(w, h)?;
            self.gpu_registered = Some(self.driver.register_cuda_nv12(
                surface.device_ptr(),
                w,
                h,
                surface.pitch(),
            )?);
            self.gpu_surface = Some(surface);
        }
        let surface = self.gpu_surface.as_mut().unwrap();
        surface.convert(src, 0, cuda_scanout::ColorSpace::Bt601Limited, badge)?;
        let pitch = surface.pitch();
        let mapped = self
            .driver
            .map_input_resource(self.gpu_registered.as_ref().unwrap())?;
        let ts = self.pts;
        self.pts += 1;
        if let Err(err) = self.driver.encode_picture(
            EncodeInput::Mapped(&mapped),
            &self.output,
            PictureParams {
                width: w,
                height: h,
                pitch,
                format: mapped.format(),
                flags: 0,
                timestamp: ts,
            },
        ) {
            let _ = mapped.unmap();
            return Err(err);
        }
        let bits_res = self.output.lock();
        let unmap_res = mapped.unmap();
        let bits = bits_res?;
        unmap_res?;
        Ok(bits)
    }
}

fn upload(
    dst: &mut [u8],
    pitch: usize,
    src: &[u8],
    w: usize,
    h: usize,
    coded: usize,
    pixel: usize,
) {
    for (y, out) in dst.chunks_exact_mut(pitch).enumerate() {
        let offset = y.min(h - 1) * w;
        let row = &src[offset..offset + w];
        out[..w].copy_from_slice(row);
        for pad in out[w..coded].chunks_exact_mut(pixel) {
            pad.copy_from_slice(&row[w - pixel..]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an NVIDIA GPU with NVENC"]
    fn reconfigure_active_stream() -> Result<()> {
        let mut encoder = Nvenc::new(640, 480, 2_000_000u32.try_into()?, 60)?;
        let y = vec![100; 640 * 480];
        let uv = vec![128; 640 * 240];
        for rate in [2_000_000, 700_000, 2_000_000] {
            encoder.reconfigure(rate)?;
            assert!(!encoder.encode(&y, &uv)?.is_empty());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU with NVENC"]
    fn encode_gpu_frame_zero_realloc() -> Result<()> {
        let frame = cuda_scanout::Frame::allocate(640, 360)?;
        let mut encoder = Nvenc::new(640, 360, 2_000_000u32.try_into()?, 60)?;
        let first = encoder.encode_gpu(frame.gpu_source(), None)?;
        assert!(!first.is_empty());
        let (allocs_before, frees_before) = cuda_scanout::alloc_stats();
        for _ in 0..3 {
            let pkt = encoder.encode_gpu(frame.gpu_source(), None)?;
            assert!(!pkt.is_empty());
        }
        let (allocs_after, frees_after) = cuda_scanout::alloc_stats();
        assert_eq!((allocs_after, frees_after), (allocs_before, frees_before));
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU with NVENC"]
    fn two_picture_sizes_emit_level_42_sps() -> Result<()> {
        for (w, h) in [(1296u16, 992u16), (1488u16, 848u16)] {
            let y = vec![100; usize::from(w) * usize::from(h)];
            let uv = vec![128; usize::from(w) * usize::from(h) / 2];
            let mut encoder = Nvenc::new(w, h, 4_000_000u32.try_into()?, 60)?;

            let pic0 = encoder.encode(&y, &uv)?;
            assert!(!pic0.is_empty());
            assert_eq!(crate::h264::sps_profile_level(pic0), Some((100, 42)));

            let pic1 = encoder.encode(&y, &uv)?;
            assert!(!pic1.is_empty());
        }
        Ok(())
    }
}
