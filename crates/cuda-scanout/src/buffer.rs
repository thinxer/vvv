// SPDX-License-Identifier: MIT
use crate::{GpuSource, dmabuf::ImportedDmabuf, overlay::Stamp};
use anyhow::{Context, Result, ensure};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct DmabufBuffer {
    pub width: u32,
    pub height: u32,
    storage: Storage,
    badge: Option<Arc<Stamp>>,
    pq10: Option<Arc<[u32]>>,
}

#[derive(Clone)]
enum Storage {
    Cpu(Arc<[u8]>),
    Dmabuf(Arc<ImportedDmabuf>),
    Fitted(Arc<Mutex<crate::Frame>>),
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
            storage: Storage::Cpu(pixels.into()),
            badge: None,
            pq10: None,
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

    pub fn from_dmabuf(dmabuf: Arc<ImportedDmabuf>) -> Self {
        Self {
            width: dmabuf.width,
            height: dmabuf.height,
            storage: Storage::Dmabuf(dmabuf),
            badge: None,
            pq10: None,
        }
    }

    pub fn from_fitted(frame: Arc<Mutex<crate::Frame>>) -> Self {
        let (width, height) = {
            let guard = frame.lock().unwrap();
            (u32::from(guard.width), u32::from(guard.height))
        };
        Self {
            width,
            height,
            storage: Storage::Fitted(frame),
            badge: None,
            pq10: None,
        }
    }

    pub fn with_badge(&self, badge: Option<Arc<Stamp>>) -> Self {
        Self {
            width: self.width,
            height: self.height,
            storage: self.storage.clone(),
            badge,
            pq10: self.pq10.clone(),
        }
    }

    pub fn without_badge(&self) -> Self {
        self.with_badge(None)
    }

    pub fn badge(&self) -> Option<&Arc<Stamp>> {
        self.badge.as_ref()
    }

    pub fn is_gpu(&self) -> bool {
        matches!(self.storage, Storage::Dmabuf(_) | Storage::Fitted(_))
    }

    pub fn with_gpu_source<T>(
        &self,
        f: impl FnOnce(GpuSource, Option<&Stamp>) -> Result<T>,
    ) -> Option<Result<T>> {
        let badge = self.badge.as_deref();
        match &self.storage {
            Storage::Cpu(_) => None,
            Storage::Dmabuf(dmabuf) => Some(f(dmabuf.gpu_source(), badge)),
            Storage::Fitted(frame) => {
                let guard = frame.lock().unwrap();
                Some(f(guard.gpu_source(), badge))
            }
        }
    }

    pub fn fitted_cpu(
        &self,
        w: u16,
        h: u16,
        cursor: Option<&crate::overlay::ObserverCursor>,
    ) -> Result<Self> {
        let (sw, sh) = (self.width as usize, self.height as usize);
        let (dw, dh) = (usize::from(w), usize::from(h));
        let preview = self.with_read(|guard| {
            crate::overlay::fit_bitmap_with_cursor(
                guard.bytes(),
                guard.stride,
                sw,
                sh,
                dw,
                dh,
                cursor,
            )
        })?;
        let mut frame = Self::from_bgrx(w.into(), h.into(), preview)?;
        if let Some(src) = &self.pq10 {
            let (left, top, fw, fh) = crate::overlay::viewport(sw, sh, dw, dh);
            let mut fitted = vec![0; dw * dh];
            for y in 0..fh {
                for x in 0..fw {
                    fitted[(top + y) * dw + left + x] = src[(y * sh / fh) * sw + x * sw / fw];
                }
            }
            frame.pq10 = Some(fitted.into());
        }
        Ok(frame)
    }

    pub fn with_read<T>(&self, read: impl FnOnce(&ReadGuard<'_>) -> T) -> Result<T> {
        let len = self.width as usize * self.height as usize * 4;
        let owned;
        let pixels = match &self.storage {
            Storage::Cpu(data) => {
                if let Some(stamp) = &self.badge {
                    let mut copy = data[..len].to_vec();
                    stamp.draw_bitmap(&mut copy, self.width as usize, self.height as usize, true);
                    owned = copy;
                    &owned[..]
                } else {
                    &data[..len]
                }
            }
            Storage::Dmabuf(dmabuf) => {
                let mut bgra = dmabuf.read_bgra()?;
                if let Some(stamp) = &self.badge {
                    stamp.draw_bitmap(&mut bgra, self.width as usize, self.height as usize, true);
                }
                owned = bgra;
                &owned[..]
            }
            Storage::Fitted(frame) => {
                owned = frame.lock().unwrap().bgra()?;
                &owned[..]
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
