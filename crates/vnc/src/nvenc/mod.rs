// SPDX-License-Identifier: Apache-2.0
//! NVIDIA HEVC strip encoder for the Apple Screen Sharing media interface.
mod convert;
mod encoder;

use crate::video::ScanoutBuffer;
use apple_screen_sharing::encode::*;
pub use encoder::NvencEncoder;
use vvv_nvenc_driver::{Session, guid, sys};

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
    /// HEVC Range Extensions, full-resolution chroma.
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

impl EncoderFactory<ScanoutBuffer> for EncoderConfig {
    fn open_with_config(
        &self,
        layout: TileLayout,
        fps: u32,
        bitrate_bps: Option<u64>,
    ) -> anyhow::Result<Encoder<ScanoutBuffer>> {
        let mut cfg = self.clone();
        cfg.fps = fps.max(1);
        if let Some(bps) = bitrate_bps {
            cfg.bitrate_bps = Some(bps);
        }
        Ok(Box::new(NvencEncoder::with_layout(layout, &cfg)?))
    }
}

impl EncoderConfig {
    /// Probe once before advertising Apple media modes. An optional HDR
    /// query failure must leave the working SDR encoder available.
    pub fn probe(chroma: Chroma) -> anyhow::Result<(Self, Option<Self>)> {
        let session = Session::open()?;
        session.preset_config(
            guid::CODEC_HEVC,
            guid::PRESET_P4,
            sys::NV_ENC_TUNING_INFO_LOW_LATENCY,
        )?;
        let mut sdr = Self {
            chroma,
            ..Self::default()
        };
        if chroma == Chroma::Yuv444 && !matches!(session.supports_hevc_yuv444(), Ok(true)) {
            tracing::warn!("Could not confirm HEVC 4:4:4 support, falling back to 4:2:0");
            sdr.chroma = Chroma::Yuv420;
        }
        let hdr = sdr.probe_hdr(&session).unwrap_or_else(|error| {
            tracing::warn!(%error, "NVENC 10-bit HEVC probe failed, offering SDR only");
            None
        });
        Ok((sdr, hdr))
    }

    fn probe_hdr(&self, session: &Session) -> anyhow::Result<Option<Self>> {
        if session.get_encode_caps(guid::CODEC_HEVC, sys::NV_ENC_CAPS_SUPPORT_10BIT_ENCODE)? != 1 {
            return Ok(None);
        }
        // Separate 4:4:4 and 10-bit capability bits do not describe which
        // combinations the driver accepts as input buffers.
        Ok(self.hdr_variant(&session.input_formats(guid::CODEC_HEVC)?))
    }

    fn hdr_variant(&self, formats: &[sys::NV_ENC_BUFFER_FORMAT]) -> Option<Self> {
        let chroma = if self.chroma == Chroma::Yuv444
            && formats.contains(&sys::NV_ENC_BUFFER_FORMAT_YUV444_10BIT)
        {
            Chroma::Yuv444
        } else if formats.contains(&sys::NV_ENC_BUFFER_FORMAT_YUV420_10BIT) {
            Chroma::Yuv420
        } else {
            return None;
        };
        Some(Self {
            chroma,
            color: ColorTags {
                primaries: Primaries::DisplayP3,
                transfer: Transfer::Pq,
                full_range: false,
            },
            ..self.clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_requires_a_usable_ten_bit_input_and_preserves_the_sdr_mode() {
        let full = sys::NV_ENC_BUFFER_FORMAT_YUV444_10BIT;
        let subsampled = sys::NV_ENC_BUFFER_FORMAT_YUV420_10BIT;
        let mut sdr = EncoderConfig::default();
        assert!(sdr.hdr_variant(&[]).is_none());
        assert!(
            sdr.hdr_variant(&[sys::NV_ENC_BUFFER_FORMAT_YUV444])
                .is_none()
        );
        let hdr = sdr.hdr_variant(&[subsampled, full]).unwrap();
        assert_eq!(hdr.chroma, Chroma::Yuv444);
        assert_eq!(hdr.color.primaries, Primaries::DisplayP3);
        assert_eq!(hdr.color.transfer, Transfer::Pq);
        assert!(!hdr.color.full_range);
        assert_eq!(
            sdr.hdr_variant(&[subsampled]).unwrap().chroma,
            Chroma::Yuv420
        );
        assert_eq!(sdr.chroma, Chroma::Yuv444);
        assert_eq!(sdr.color, ColorTags::default());

        sdr.chroma = Chroma::Yuv420;
        assert!(sdr.hdr_variant(&[full]).is_none());
        assert_eq!(
            sdr.hdr_variant(&[full, subsampled]).unwrap().chroma,
            Chroma::Yuv420
        );
    }
}
