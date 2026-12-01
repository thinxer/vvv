//! MS-RDPEGFX 3.3.8.3: split a full chroma image into two 4:2:0 pictures.
use anyhow::Result;
use rdp_server::BitmapUpdate;
use yuv::{
    YuvChromaSubsampling, YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix,
    bgra_to_yuv444,
};

pub struct Views {
    pub v2: bool,
    source: YuvPlanarImageMut<'static, u8>,
    pub main: Vec<u8>,
    pub auxiliary: Vec<u8>,
}

impl Views {
    pub fn new(w: u16, h: u16, v2: bool) -> Self {
        let size = usize::from(w).next_multiple_of(16) * usize::from(h).next_multiple_of(16);
        Self {
            v2,
            source: YuvPlanarImageMut::alloc(w.into(), h.into(), YuvChromaSubsampling::Yuv444),
            main: vec![0; size * 3 / 2],
            auxiliary: vec![0; size * 3 / 2],
        }
    }

    pub fn pack(&mut self, frame: &BitmapUpdate) -> Result<usize> {
        bgra_to_yuv444(
            &mut self.source,
            &frame.data,
            frame.stride.get().try_into()?,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
            YuvConversionMode::Balanced,
        )?;
        let w = self.source.width as usize;
        let h = self.source.height as usize;
        let pitch = w.next_multiple_of(16);
        let rows = h.next_multiple_of(16);
        let size = pitch * rows;
        let (main_y, main_uv) = self.main.split_at_mut(size);
        let (aux_y, aux_uv) = self.auxiliary.split_at_mut(size);
        let luma = self.source.y_plane.borrow();
        for (y, dst) in main_y.chunks_exact_mut(pitch).enumerate() {
            let start = y.min(h - 1) * w;
            dst[..w].copy_from_slice(&luma[start..start + w]);
            dst[w..].fill(luma[start + w - 1]);
        }
        for (component, src) in [self.source.u_plane.borrow(), self.source.v_plane.borrow()]
            .into_iter()
            .enumerate()
        {
            for y in (0..rows).step_by(2) {
                for x in (0..pitch).step_by(2) {
                    let pos = y.min(h - 2) * w + x.min(w - 2);
                    let [a, b, c, d] = [src[pos], src[pos + 1], src[pos + w], src[pos + w + 1]];
                    let uv = y / 2 * pitch + x;
                    main_uv[uv + component] =
                        ((u16::from(a) + u16::from(b) + u16::from(c) + u16::from(d)) / 4) as u8;
                    if self.v2 {
                        let column = x / 2 + component * pitch / 2;
                        aux_y[y * pitch + column] = b;
                        aux_y[(y + 1) * pitch + column] = d;
                        let chroma_column = x / 4 + component * pitch / 4;
                        aux_uv[y / 2 * pitch + 2 * chroma_column + (x / 2) % 2] = c;
                    } else {
                        let row = y / 16 * 16 + (y % 16) / 2 + component * 8;
                        aux_y[row * pitch + x..row * pitch + x + 2].copy_from_slice(&[c, d]);
                        aux_uv[uv + component] = b;
                    }
                }
            }
        }
        Ok(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use rdp_server::PixelFormat;
    use std::num::{NonZeroU16, NonZeroUsize};

    fn make_bitmap(w: u16, h: u16) -> BitmapUpdate {
        let mut data = vec![0u8; usize::from(w) * usize::from(h) * 4];
        for y in 0..usize::from(h) {
            for x in 0..usize::from(w) {
                let off = (y * usize::from(w) + x) * 4;
                data[off] = ((x * 17 + y * 5) & 0xff) as u8;
                data[off + 1] = ((x * 3 + y * 29) & 0xff) as u8;
                data[off + 2] = ((x * 41 + y * 13) & 0xff) as u8;
                data[off + 3] = 0xff;
            }
        }
        BitmapUpdate {
            x: 0,
            y: 0,
            width: NonZeroU16::new(w).unwrap(),
            height: NonZeroU16::new(h).unwrap(),
            format: PixelFormat::BgrX32,
            data: Bytes::from(data),
            stride: NonZeroUsize::new(usize::from(w) * 4).unwrap(),
        }
    }

    #[test]
    fn packs_v1_and_v2_chroma_with_macroblock_padding() {
        let bmp = make_bitmap(18, 14);
        let expected_size = 32 * 16;

        for v2 in [false, true] {
            let mut views = Views::new(18, 14, v2);
            let luma_size = views.pack(&bmp).unwrap();
            assert_eq!(luma_size, expected_size);
            assert_eq!(views.main.len(), expected_size * 3 / 2);
            assert_eq!(views.auxiliary.len(), expected_size * 3 / 2);

            // Right-edge padding repeats the rightmost visible pixel across macroblock width 32.
            assert_eq!(views.main[18..32], [views.main[17]; 14]);
            // Auxiliary planes carry distinct chroma residuals.
            assert!(views.auxiliary[..luma_size].iter().any(|&b| b != 0));
            assert!(views.auxiliary[luma_size..].iter().any(|&b| b != 0));
        }

        // v1 and v2 pack auxiliary chroma at distinct offsets.
        let mut v1 = Views::new(18, 14, false);
        let mut v2 = Views::new(18, 14, true);
        v1.pack(&bmp).unwrap();
        v2.pack(&bmp).unwrap();
        assert_ne!(v1.auxiliary, v2.auxiliary);
    }
}
