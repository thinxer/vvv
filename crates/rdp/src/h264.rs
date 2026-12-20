use crate::nvenc::Nvenc;
use anyhow::{Context, Result, ensure};
use rdp_server::BitmapUpdate;
use yuv::{
    YuvBiPlanarImageMut, YuvChromaSubsampling, YuvConversionMode, YuvRange, YuvStandardMatrix,
    bgra_to_yuv_nv12,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    ClearCodec,
    Nvenc(std::num::NonZeroU32),
    /// Experimental opt-in two-picture AVC444/AVC444v2 using independent main and auxiliary
    /// H.264 encoder sessions (currently still triggers 0x200d on Windows App for macOS).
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
    /// Independent H.264 session for AVC444/AVC444v2 `stream2` so main and auxiliary
    /// inter-frame DPBs stay isolated as required by MS-RDPEGFX.
    aux_encoder: Option<Nvenc>,
    views: Option<crate::avc444::Views>,
    main_packet: Vec<u8>,
    nv12: Option<YuvBiPlanarImageMut<'static, u8>>,
    width: u16,
    height: u16,
}

impl H264 {
    pub fn new(
        width: u16,
        height: u16,
        avg_bitrate: std::num::NonZeroU32,
        fps: u32,
        full_chroma: Option<bool>,
    ) -> Option<Self> {
        let (encoder, aux_encoder) = match full_chroma {
            Some(_) => {
                let aligned_w = width.checked_next_multiple_of(16)?;
                let aligned_h = height.checked_next_multiple_of(16)?;
                let per_view_rate =
                    std::num::NonZeroU32::new((avg_bitrate.get() / 2).max(1)).unwrap();
                let main = Nvenc::new(aligned_w, aligned_h, per_view_rate, fps)
                    .inspect_err(|e| tracing::warn!("NVENC main: {e}"))
                    .ok()?;
                let aux = Nvenc::new(aligned_w, aligned_h, per_view_rate, fps)
                    .inspect_err(|e| tracing::warn!("NVENC aux: {e}"))
                    .ok()?;
                (main, Some(aux))
            }
            None => {
                let main = Nvenc::new(width, height, avg_bitrate, fps)
                    .inspect_err(|e| tracing::warn!("NVENC: {e}"))
                    .ok()?;
                (main, None)
            }
        };
        Some(Self {
            encoder,
            aux_encoder,
            nv12: None,
            views: full_chroma.map(|v2| crate::avc444::Views::new(width, height, v2)),
            main_packet: Vec::new(),
            width,
            height,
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
            let aux = self
                .aux_encoder
                .as_mut()
                .context("missing AVC444 auxiliary encoder")?
                .encode(y, uv)?;
            return Ok((&self.main_packet, Some(aux)));
        }
        let packet = match frame {
            crate::SubmitFrame::Lease(buf) => {
                if let Some(planes) = buf.video_planes(cuda_scanout::buffer::Format::Nv12Avc) {
                    ensure!(
                        (buf.width, buf.height) == (self.width.into(), self.height.into()),
                        "NV12 lease size changed"
                    );
                    let (y, uv) = planes.split_at(buf.width as usize * buf.height as usize);
                    self.encoder.encode(y, uv)?
                } else {
                    self.encode(&frame.bitmap()?)?
                }
            }
            crate::SubmitFrame::Gpu(buf) => buf
                .with_gpu_source(|src, badge| self.encoder.encode_gpu(src, badge))
                .context("missing CUDA source for GPU frame")??,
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
        if let Some(aux) = &mut self.aux_encoder {
            aux.set_bitrate(rate);
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.encoder.set_fps(fps);
        if let Some(aux) = &mut self.aux_encoder {
            aux.set_fps(fps);
        }
    }

    pub fn encode(&mut self, frame: &BitmapUpdate) -> Result<&[u8]> {
        ensure!(
            self.width == frame.width.get() && self.height == frame.height.get(),
            "NVENC surface size changed"
        );
        let nv12 = self.nv12.get_or_insert_with(|| {
            YuvBiPlanarImageMut::alloc(
                self.width.into(),
                self.height.into(),
                YuvChromaSubsampling::Yuv420,
            )
        });
        bgra_to_yuv_nv12(
            nv12,
            &frame.data,
            frame.stride.get().try_into()?,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
            YuvConversionMode::Balanced,
        )?;
        self.encoder
            .encode(nv12.y_plane.borrow(), nv12.uv_plane.borrow())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires NVENC and ffmpeg"]
    fn decode_limited_range_avc_lease() -> Result<()> {
        use cuda_scanout::buffer::DmabufBuffer;
        use rustix::fs::{MemfdFlags, memfd_create};
        use std::{
            fs::File,
            io::Write,
            process::{Command, Stdio},
        };
        use vvv_bridge_proto::shm::{self, Format, Mapping};
        let mut file = File::from(memfd_create(
            "avc",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        let n = 256 * 256;
        file.write_all(&vec![81; n])?;
        file.write_all(&[90, 240].repeat(n / 4))?;
        shm::seal(&file)?;
        // SAFETY: this test owns the immutable fixture through the encode.
        let pixels = unsafe { Mapping::with_format(shm::lend(&file)?, 256, 256, Format::Nv12Avc)? };
        let pref = std::sync::Arc::new(shm::Preference::default());
        let source =
            DmabufBuffer::from_lease(256, 256, pixels, Format::Nv12Avc, Some(pref.clone()))?;
        let mut h264 =
            H264::new(256, 256, 8_000_000u32.try_into()?, 60, None).context("open NVENC")?;
        let (packet, aux) = h264.encode_frame(&crate::SubmitFrame::Lease(&source))?;
        assert!(aux.is_none());
        assert_eq!(pref.get(), Format::Nv12Avc);
        let mut child = Command::new("ffmpeg")
            .args([
                "-v", "error", "-f", "h264", "-i", "pipe:0", "-f", "rawvideo", "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(packet)?;
        let output = child.wait_with_output()?;
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), n * 3 / 2);
        for (index, want) in [(0, 81), (n, 90), (n + n / 4, 240)] {
            assert!(output.stdout[index].abs_diff(want) <= 4);
        }
        Ok(())
    }

    #[test]
    fn parses_annex_b_4byte_and_3byte_nals_and_sps() {
        let bitstream = [
            0, 0, 0, 1, 0x67, 100, 0x00, 42, 0xac, // SPS (type 7), profile 100, level 42
            0, 0, 1, 0x68, 0xeb, // PPS (type 8)
            0, 0, 0, 1, 0x06, 0x05, // SEI (type 6)
            0, 0, 1, 0x65, 0x88, // IDR (type 5)
        ];
        let types: Vec<u8> = annex_b_nals(&bitstream).into_iter().map(|n| n[0] & 0x1f).collect();
        assert_eq!(types, vec![7, 8, 6, 5]);
        assert_eq!(sps_profile_level(&bitstream), Some((100, 42)));
    }

    #[test]
    fn handles_non_sps_annex_b_packet() {
        let p_frame = [
            0, 0, 0, 1, 0x06, 0x01, // SEI (type 6)
            0, 0, 0, 1, 0x41, 0x9a, // non-IDR slice (type 1)
        ];
        let types: Vec<u8> = annex_b_nals(&p_frame).into_iter().map(|n| n[0] & 0x1f).collect();
        assert_eq!(types, vec![6, 1]);
        assert_eq!(sps_profile_level(&p_frame), None);
    }
}
