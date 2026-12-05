// SPDX-License-Identifier: Apache-2.0
//! NVIDIA HEVC strip encoder for the Apple Screen Sharing media interface.
pub mod capture;
mod convert;
pub mod nal;
mod nvenc;
pub mod plan;
mod tiles;

use apple_screen_sharing::encode::*;
pub use nvenc::NvencEncoder;

/// VUI colour description. The matrix is always BT.709 (the GPU conversion uses it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorTags {
    pub primaries: Primaries,
    pub transfer: Transfer,
    pub full_range: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Primaries {
    Bt709,
    DisplayP3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    Bt709,
    /// IEC 61966-2-1, what Hyprland outputs and Apple tags.
    Srgb,
    /// SMPTE ST 2084 with 10-bit P3-D65 input.
    Pq,
}

impl Default for ColorTags {
    fn default() -> Self {
        Self {
            primaries: Primaries::Bt709,
            transfer: Transfer::Srgb,
            full_range: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chroma {
    Yuv420,
    /// HEVC Range Extensions, full-resolution 8-bit chroma.
    Yuv444,
}

#[derive(Clone)]
pub struct EncoderConfig {
    pub bitrate_bps: Option<u64>,
    pub fps: u32,
    pub chroma: Chroma,
    pub color: ColorTags,
}
impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            bitrate_bps: Some(20_000_000),
            fps: 60,
            chroma: Chroma::Yuv444,
            color: ColorTags::default(),
        }
    }
}
impl apple_screen_sharing::encode::EncoderFactory<capture::DmabufBuffer> for EncoderConfig {
    fn open(&self, layout: TileLayout) -> anyhow::Result<Encoder<capture::DmabufBuffer>> {
        Ok(Box::new(NvencEncoder::with_layout(layout, self)?))
    }

    fn open_with_fps(
        &self,
        layout: TileLayout,
        fps: u32,
    ) -> anyhow::Result<Encoder<capture::DmabufBuffer>> {
        self.open_with_config(layout, fps, None)
    }

    fn open_with_config(
        &self,
        layout: TileLayout,
        fps: u32,
        bitrate_bps: Option<u64>,
    ) -> anyhow::Result<Encoder<capture::DmabufBuffer>> {
        let mut cfg = self.clone();
        cfg.fps = fps.max(1);
        if let Some(bps) = bitrate_bps {
            cfg.bitrate_bps = Some(bps);
        }
        Ok(Box::new(NvencEncoder::with_layout(layout, &cfg)?))
    }
}
impl EncoderConfig {
    /// Verify the NVIDIA driver, CUDA primary context, and HEVC preset, falling back to 4:2:0 if
    /// the GPU lacks HEVC 4:4:4 support.
    pub fn check_and_resolve(&mut self) -> anyhow::Result<()> {
        let session = vvv_nvenc_driver::Session::open()?;
        let _ = session.preset_config(
            vvv_nvenc_driver::guid::CODEC_HEVC,
            vvv_nvenc_driver::guid::PRESET_P4,
            vvv_nvenc_driver::sys::NV_ENC_TUNING_INFO_LOW_LATENCY,
        )?;
        if self.chroma == Chroma::Yuv444 && !session.supports_hevc_yuv444()? {
            tracing::warn!("GPU does not support HEVC 4:4:4 encoding; falling back to 4:2:0");
            self.chroma = Chroma::Yuv420;
        }
        Ok(())
    }

    /// Verify the NVIDIA driver, CUDA primary context, and HEVC preset are available.
    pub fn check(&self) -> anyhow::Result<()> {
        self.clone().check_and_resolve()
    }
}
