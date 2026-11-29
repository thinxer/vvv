// SPDX-License-Identifier: MIT
use anyhow::{Context, Result, ensure};
use std::sync::Arc;

pub struct DmabufBuffer {
    pub width: u32,
    pub height: u32,
    storage: Storage,
    pq10: Option<Arc<[u32]>>,
}
enum Storage {
    Cpu(Vec<u8>),
    Gpu(Arc<crate::Frame>),
}
pub struct ReadGuard<'a> {
    data: &'a [u8],
    pub stride: usize,
}
impl ReadGuard<'_> {
    pub fn bytes(&self) -> &[u8] {
        self.data
    }
}
impl DmabufBuffer {
    pub fn from_bgrx(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self> {
        ensure!(
            width > 0
                && height > 0
                && (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|n| n.checked_mul(4))
                    == Some(pixels.len()),
            "invalid BGRX frame"
        );
        Ok(Self {
            width,
            height,
            pq10: None,
            storage: Storage::Cpu(pixels),
        })
    }
    /// Full-range A2B10G10R10 samples encoded in P3-D65 with the PQ transfer.
    pub fn from_p3_pq10(width: u32, height: u32, pixels: Vec<u32>) -> Result<Self> {
        ensure!(
            pixels.len()
                == (width as usize)
                    .checked_mul(height as usize)
                    .context("frame too large")?,
            "invalid PQ plane"
        );
        let preview = pixels
            .iter()
            .flat_map(|&p| crate::hdr::to_bgrx(p))
            .collect();
        let mut frame = Self::from_bgrx(width, height, preview)?;
        frame.pq10 = Some(pixels.into());
        Ok(frame)
    }

    pub fn p3_pq10(&self) -> Result<Vec<u32>> {
        self.with_read(|guard| {
            guard
                .bytes()
                .chunks_exact(4)
                .enumerate()
                .map(|(i, px)| {
                    if let Some(raw) = &self.pq10 {
                        let original = raw[i];
                        if crate::hdr::to_bgrx(original)[..3] == px[..3] {
                            return original;
                        }
                    }
                    crate::hdr::from_bgrx(px)
                })
                .collect()
        })
    }
    pub fn from_cuda(frame: crate::Frame) -> Self {
        Self {
            width: frame.width.into(),
            height: frame.height.into(),
            pq10: None,
            storage: Storage::Gpu(Arc::new(frame)),
        }
    }
    pub fn stamp_status(&mut self, stamp: &crate::overlay::Stamp) -> Result<()> {
        match &mut self.storage {
            Storage::Cpu(data) => {
                stamp.draw_bitmap(data, self.width as usize, self.height as usize, true)
            }
            Storage::Gpu(f) => Arc::get_mut(f)
                .ok_or_else(|| anyhow::anyhow!("scanout already published"))?
                .stamp(stamp, true)?,
        }
        Ok(())
    }
    pub fn clean_copy(&self, status: Option<&crate::overlay::Stamp>) -> Result<Self> {
        match &self.storage {
            Storage::Gpu(f) => Ok(Self::from_cuda(f.clean_copy(status)?)),
            Storage::Cpu(data) => {
                let mut copy = data.clone();
                if let Some(stamp) = status {
                    stamp.restore_bitmap(&mut copy, self.width as usize, self.height as usize);
                }
                let mut frame = Self::from_bgrx(self.width, self.height, copy)?;
                frame.pq10 = self.pq10.clone();
                Ok(frame)
            }
        }
    }
    pub fn fitted(
        &self,
        w: u16,
        h: u16,
        cursor: Option<&crate::overlay::ObserverCursor>,
    ) -> Result<Self> {
        match &self.storage {
            Storage::Gpu(f) => Ok(Self::from_cuda(f.fitted_with_cursor(w, h, cursor)?)),
            Storage::Cpu(data) => {
                let (sw, sh) = (self.width as usize, self.height as usize);
                let (dw, dh) = (usize::from(w), usize::from(h));
                let preview =
                    crate::overlay::fit_bitmap_with_cursor(data, sw * 4, sw, sh, dw, dh, cursor);
                let mut frame = Self::from_bgrx(w.into(), h.into(), preview)?;
                if let Some(src) = &self.pq10 {
                    let (left, top, fw, fh) = crate::overlay::viewport(sw, sh, dw, dh);
                    let mut fitted = vec![0; dw * dh];
                    for y in 0..fh {
                        for x in 0..fw {
                            fitted[(top + y) * dw + left + x] =
                                src[(y * sh / fh) * sw + x * sw / fw];
                        }
                    }
                    frame.pq10 = Some(fitted.into());
                }
                Ok(frame)
            }
        }
    }
    pub fn cuda(&self) -> Option<&Arc<crate::Frame>> {
        match &self.storage {
            Storage::Gpu(f) => Some(f),
            Storage::Cpu(_) => None,
        }
    }
    pub fn with_read<T>(&self, read: impl FnOnce(&ReadGuard<'_>) -> T) -> Result<T> {
        let readback;
        let pixels = match &self.storage {
            Storage::Cpu(data) => &data[..self.width as usize * self.height as usize * 4],
            Storage::Gpu(frame) => {
                readback = frame.bgra()?;
                &readback
            }
        };
        Ok(read(&ReadGuard {
            data: pixels,
            stride: self.width as usize * 4,
        }))
    }
}
impl vvv_desktop::FrameBuffer for DmabufBuffer {
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}
