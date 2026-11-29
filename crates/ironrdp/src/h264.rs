use crate::nvenc::Nvenc;
use anyhow::{Result, ensure};
use ironrdp_server::BitmapUpdate;
use yuv::{
    YuvBiPlanarImageMut, YuvChromaSubsampling, YuvConversionMode, YuvRange, YuvStandardMatrix,
    bgra_to_yuv_nv12,
};

#[derive(Clone, Copy, PartialEq)]
pub enum Encoder {
    ClearCodec,
    Nvenc(std::num::NonZeroU32),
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
        full_chroma: Option<bool>,
    ) -> Option<Self> {
        let encoder = match full_chroma {
            Some(_) => Nvenc::with_picture_rate(
                width.checked_next_multiple_of(16)?,
                height.checked_next_multiple_of(16)?,
                avg_bitrate,
                120,
            ),
            None => Nvenc::new(width, height, avg_bitrate),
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

    pub fn encode_frame(&mut self, frame: &crate::Frame) -> Result<(&[u8], Option<&[u8]>)> {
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
            crate::Frame::Gpu(f) => self.encode_gpu(f)?,
            crate::Frame::Bitmap(f) => self.encode(f)?,
        };
        Ok((packet, None))
    }

    pub fn set_bitrate(&mut self, target: u32) {
        self.encoder.set_bitrate(target);
    }

    pub fn encode_gpu(&mut self, frame: &cuda_scanout::Frame) -> Result<&[u8]> {
        self.encoder.encode_gpu(frame)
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
