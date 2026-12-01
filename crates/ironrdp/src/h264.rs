use crate::nvenc::Nvenc;
use anyhow::{Context, Result, ensure};
use rdp_server::BitmapUpdate;
use yuv::{
    YuvBiPlanarImageMut, YuvChromaSubsampling, YuvConversionMode, YuvRange, YuvStandardMatrix,
    bgra_to_yuv_nv12,
};

#[derive(Clone, Copy, PartialEq)]
pub enum Encoder {
    ClearCodec,
    Nvenc(std::num::NonZeroU32),
    /// Opt-in two-picture AVC444/AVC444v2 (experimental; currently triggers 0x200d on macOS Windows App).
    Nvenc444(std::num::NonZeroU32),
}

impl Encoder {
    pub(crate) fn bitrate(self) -> Option<std::num::NonZeroU32> {
        match self {
            Self::ClearCodec => None,
            Self::Nvenc(rate) | Self::Nvenc444(rate) => Some(rate),
        }
    }

    pub(crate) fn allows_avc444(self) -> bool {
        matches!(self, Self::Nvenc444(_))
    }
}

pub(crate) trait VideoEncoder: Send {
    fn full_chroma(&self) -> Option<bool>;
    fn set_fps(&mut self, fps: u32);
    fn set_bitrate(&mut self, target: u32);
    fn encode_frame(&mut self, frame: &crate::SubmitFrame<'_>) -> Result<(&[u8], Option<&[u8]>)>;
}

pub(crate) trait VideoEncoderFactory: Send + Sync {
    fn create(
        &self,
        width: u16,
        height: u16,
        avg_bitrate: std::num::NonZeroU32,
        fps: u32,
        full_chroma: Option<bool>,
    ) -> Option<Box<dyn VideoEncoder>>;
}

pub(crate) struct NvencFactory;

impl VideoEncoderFactory for NvencFactory {
    fn create(
        &self,
        width: u16,
        height: u16,
        avg_bitrate: std::num::NonZeroU32,
        fps: u32,
        full_chroma: Option<bool>,
    ) -> Option<Box<dyn VideoEncoder>> {
        H264::new(width, height, avg_bitrate, fps, full_chroma)
            .map(|h| Box::new(h) as Box<dyn VideoEncoder>)
    }
}

pub struct H264 {
    encoder: Nvenc,
    views: Option<crate::avc444::Views>,
    main_packet: Vec<u8>,
    nv12: YuvBiPlanarImageMut<'static, u8>,
}

impl H264 {
    pub fn new(
        width: u16,
        height: u16,
        avg_bitrate: std::num::NonZeroU32,
        fps: u32,
        full_chroma: Option<bool>,
    ) -> Option<Self> {
        let encoder = match full_chroma {
            Some(_) => {
                let per_view_rate =
                    std::num::NonZeroU32::new((avg_bitrate.get() / 2).max(1)).unwrap();
                Nvenc::new(
                    width.checked_next_multiple_of(16)?,
                    height.checked_next_multiple_of(16)?,
                    per_view_rate,
                    fps,
                )
            }
            None => Nvenc::new(width, height, avg_bitrate, fps),
        }
        .inspect_err(|e| eprintln!("NVENC: {e}"))
        .ok()?;
        let nv12 =
            YuvBiPlanarImageMut::alloc(width.into(), height.into(), YuvChromaSubsampling::Yuv420);
        Some(Self {
            encoder,
            nv12,
            views: full_chroma.map(|v2| crate::avc444::Views::new(width, height, v2)),
            main_packet: Vec::new(),
        })
    }

    pub fn full_chroma(&self) -> Option<bool> {
        self.views.as_ref().map(|v| v.v2)
    }

    pub(crate) fn encode_frame(
        &mut self,
        frame: &crate::SubmitFrame<'_>,
    ) -> Result<(&[u8], Option<&[u8]>)> {
        if let Some(views) = &mut self.views {
            let size = views.pack(&frame.bitmap()?)?;
            let (y, uv) = views.main.split_at(size);
            self.main_packet.clear();
            self.main_packet
                .extend_from_slice(self.encoder.encode(y, uv)?);
            let (y, uv) = views.auxiliary.split_at(size);
            return Ok((&self.main_packet, Some(self.encoder.encode(y, uv)?)));
        }
        let packet = match frame {
            crate::SubmitFrame::Gpu(buf) => buf
                .with_gpu_source(|src, badge| self.encoder.encode_gpu(src, badge))
                .context("missing CUDA source for GPU frame")??,
            crate::SubmitFrame::Observer(canvas) => {
                canvas.with_gpu_source(|src| self.encoder.encode_gpu(src, None))?
            }
            crate::SubmitFrame::Bitmap(f) => self.encode(f)?,
        };
        Ok((packet, None))
    }

    pub fn set_bitrate(&mut self, target: u32) {
        let rate = if self.views.is_some() {
            (target / 2).max(1)
        } else {
            target
        };
        self.encoder.set_bitrate(rate);
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.encoder.set_fps(fps);
    }

    pub fn encode(&mut self, frame: &BitmapUpdate) -> Result<&[u8]> {
        ensure!(
            self.nv12.width == u32::from(frame.width.get())
                && self.nv12.height == u32::from(frame.height.get()),
            "NVENC surface size changed"
        );
        bgra_to_yuv_nv12(
            &mut self.nv12,
            &frame.data,
            frame.stride.get().try_into()?,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
            YuvConversionMode::Balanced,
        )?;
        self.encoder
            .encode(self.nv12.y_plane.borrow(), self.nv12.uv_plane.borrow())
    }
}

impl VideoEncoder for H264 {
    fn full_chroma(&self) -> Option<bool> {
        H264::full_chroma(self)
    }

    fn set_fps(&mut self, fps: u32) {
        H264::set_fps(self, fps);
    }

    fn set_bitrate(&mut self, target: u32) {
        H264::set_bitrate(self, target);
    }

    fn encode_frame(&mut self, frame: &crate::SubmitFrame<'_>) -> Result<(&[u8], Option<&[u8]>)> {
        H264::encode_frame(self, frame)
    }
}

#[cfg(test)]
fn annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let start = if i + 4 <= data.len() && data[i..i + 4] == [0, 0, 0, 1] {
            i + 4
        } else if data[i..i + 3] == [0, 0, 1] {
            i + 3
        } else {
            i += 1;
            continue;
        };
        let mut end = data.len();
        let mut j = start;
        while j + 3 <= data.len() {
            if data[j..j + 3] == [0, 0, 1] {
                end = if j > start && data[j - 1] == 0 {
                    j - 1
                } else {
                    j
                };
                break;
            }
            j += 1;
        }
        if start < end {
            nals.push(&data[start..end]);
        }
        i = end;
    }
    nals
}

/// Extract `(profile_idc, level_idc)` from the first H.264 SPS NAL unit in an Annex B buffer.
#[cfg(test)]
pub(crate) fn sps_profile_level(data: &[u8]) -> Option<(u8, u8)> {
    annex_b_nals(data)
        .into_iter()
        .find(|nal| nal.len() >= 4 && (nal[0] & 0x1f) == 7)
        .map(|sps| (sps[1], sps[3]))
}

/// Summarize Annex B NAL unit types and any SPS profile/level for diagnostics.
#[cfg(test)]
pub(crate) fn describe_annex_b(data: &[u8]) -> String {
    let nals = annex_b_nals(data);
    let types: Vec<String> = nals.iter().map(|n| (n[0] & 0x1f).to_string()).collect();
    match sps_profile_level(data) {
        Some((profile, level)) => format!("nals=[{}] profile={profile} level={level}", types.join(",")),
        None => format!("nals=[{}]", types.join(",")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_annex_b_4byte_and_3byte_nals_and_sps() {
        let bitstream = [
            0, 0, 0, 1, 0x67, 100, 0x00, 42, 0xac, // SPS (type 7), profile 100, level 42
            0, 0, 1, 0x68, 0xeb, // PPS (type 8)
            0, 0, 0, 1, 0x06, 0x05, // SEI (type 6)
            0, 0, 1, 0x65, 0x88, // IDR (type 5)
        ];
        assert_eq!(sps_profile_level(&bitstream), Some((100, 42)));
        assert_eq!(
            describe_annex_b(&bitstream),
            "nals=[7,8,6,5] profile=100 level=42"
        );
    }

    #[test]
    fn handles_non_sps_annex_b_packet() {
        let p_frame = [
            0, 0, 0, 1, 0x06, 0x01, // SEI (type 6)
            0, 0, 0, 1, 0x41, 0x9a, // non-IDR slice (type 1)
        ];
        assert_eq!(sps_profile_level(&p_frame), None);
        assert_eq!(describe_annex_b(&p_frame), "nals=[6,1]");
    }
}
