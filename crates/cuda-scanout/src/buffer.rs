// SPDX-License-Identifier: MIT
use crate::{GpuSource, dmabuf::ImportedDmabuf, overlay::Stamp};
use anyhow::{Result, ensure};
use std::{
    borrow::Cow,
    sync::{Arc, Mutex},
};
pub use vvv_bridge_proto::shm::Format;
use vvv_bridge_proto::shm::{Mapping, Preference};

#[derive(Clone)]
pub struct DmabufBuffer {
    pub width: u32,
    pub height: u32,
    storage: Storage,
    // Reusable scanout pools attach a release FD per presentation (shared across clones).
    lease: Option<Arc<std::os::fd::OwnedFd>>,
    badge: Option<Arc<Stamp>>,
}

#[derive(Clone)]
enum Storage {
    Leased {
        pixels: Arc<Mapping>,
        format: Format,
        preference: Option<Arc<Preference>>,
    },
    Cpu(Arc<dyn AsRef<[u8]> + Send + Sync>),
    Bt2020Pq10(Arc<Vec<u32>>),
    Dmabuf(Arc<ImportedDmabuf>),
    Fitted(Arc<Mutex<crate::Frame>>),
    DevicePq(Arc<Mutex<crate::Frame>>),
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
        Self::from_shared_bgrx(width, height, pixels)
    }

    /// A composed HDR canvas owns its samples independently of guest leases.
    pub fn from_bt2020_pq10(width: u32, height: u32, pixels: Vec<u32>) -> Result<Self> {
        ensure!(
            width > 0
                && height > 0
                && (width as usize).checked_mul(height as usize) == Some(pixels.len()),
            "invalid BT.2020 PQ frame"
        );
        Ok(Self {
            width,
            height,
            storage: Storage::Bt2020Pq10(Arc::new(pixels)),
            lease: None,
            badge: None,
        })
    }

    pub fn pq_canvas(&self) -> Option<&[u32]> {
        match &self.storage {
            Storage::Bt2020Pq10(pixels) if self.badge.is_none() => Some(pixels),
            _ => None,
        }
    }

    pub(crate) fn from_device_pq(frame: Arc<Mutex<crate::Frame>>) -> Self {
        let image = frame.lock().unwrap();
        let (width, height) = (image.width.into(), image.height.into());
        drop(image);
        Self {
            width,
            height,
            storage: Storage::DevicePq(frame),
            lease: None,
            badge: None,
        }
    }

    pub(crate) fn device_pq(&self) -> Option<&Arc<Mutex<crate::Frame>>> {
        match &self.storage {
            Storage::DevicePq(frame) => Some(frame),
            _ => None,
        }
    }

    pub fn is_pq_canvas(&self) -> bool {
        self.device_pq().is_some() || self.pq_canvas().is_some()
    }

    /// Keep the original storage alive across clones and deferred reads.
    pub fn from_shared_bgrx(
        width: u32,
        height: u32,
        pixels: impl AsRef<[u8]> + Send + Sync + 'static,
    ) -> Result<Self> {
        ensure!(
            width > 0
                && height > 0
                && (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|n| n.checked_mul(4))
                    == Some(pixels.as_ref().len()),
            "invalid BGRX frame"
        );
        Ok(Self {
            width,
            height,
            storage: Storage::Cpu(Arc::new(pixels)),
            lease: None,
            badge: None,
        })
    }

    pub fn from_lease(
        width: u32,
        height: u32,
        pixels: Mapping,
        format: Format,
        preference: Option<Arc<Preference>>,
    ) -> Result<Self> {
        ensure!(
            format.len(width, height) == Some(pixels.as_ref().len()),
            "invalid scanout lease size"
        );
        Ok(Self {
            width,
            height,
            storage: Storage::Leased {
                pixels: Arc::new(pixels),
                format,
                preference,
            },
            lease: None,
            badge: None,
        })
    }

    /// Unmodified native planes for a format-neutral preview. Reading these
    /// must not feed an encoder preference back to the producer.
    pub fn preview_planes(&self) -> Option<(Format, &[u8])> {
        match &self.storage {
            Storage::Cpu(data) if self.badge.is_none() => {
                Some((Format::Bgra, data.as_ref().as_ref()))
            }
            Storage::Leased { pixels, format, .. } if self.badge.is_none() => {
                Some((*format, pixels.as_ref().as_ref()))
            }
            _ => None,
        }
    }

    pub(crate) fn lease_mapping(&self) -> Option<&Mapping> {
        match &self.storage {
            Storage::Leased { pixels, .. } => Some(pixels),
            _ => None,
        }
    }

    pub fn lease_format(&self) -> Option<Format> {
        if let Storage::Leased { format, .. } = &self.storage {
            Some(*format)
        } else {
            None
        }
    }

    /// Only unmodified, full-size frames can bypass bitmap composition.
    /// The first frame and any frames in transition may still be BGRA.
    pub fn video_planes(&self, wanted: Format) -> Option<&[u8]> {
        let Storage::Leased {
            pixels,
            format,
            preference,
        } = &self.storage
        else {
            return None;
        };
        let next = if self.badge.is_some() || wanted.len(self.width, self.height).is_none() {
            Format::Bgra
        } else {
            wanted
        };
        if let Some(pref) = preference {
            pref.set(next);
        }
        (*format == next && next != Format::Bgra).then(|| pixels.as_ref().as_ref())
    }

    /// Upload initial or SDR-only BGRA pixels directly. Preserve the request
    /// for a native PQ lease while the producer is switching formats.
    pub(crate) fn bgra_for_pq(&self) -> Option<(&[u8], Option<&Stamp>)> {
        let bytes = match &self.storage {
            Storage::Cpu(data) => data.as_ref().as_ref(),
            Storage::Leased {
                pixels,
                format: Format::Bgra,
                ..
            } => {
                self.video_planes(Format::Bt2020Pq10);
                pixels.as_ref().as_ref()
            }
            _ => return None,
        };
        Some((bytes, self.badge.as_deref()))
    }

    /// Borrow a native HDR frame for the lifetime of its read-only lease.
    /// During a format transition keep sending the SDR image in PQ.
    pub fn bt2020_pq10(&self) -> Result<Cow<'_, [u32]>> {
        ensure!(
            self.device_pq().is_none(),
            "CUDA PQ canvas requires device conversion"
        );
        if let Some(pixels) = self.pq_canvas() {
            return Ok(Cow::Borrowed(pixels));
        }
        if let Some(bytes) = self.video_planes(Format::Bt2020Pq10) {
            #[cfg(target_endian = "little")]
            {
                // SAFETY: all u32 patterns are valid. The mapping starts at a
                // page boundary and the checked layout is four bytes per pixel.
                let (head, words, tail) = unsafe { bytes.align_to::<u32>() };
                ensure!(head.is_empty() && tail.is_empty(), "unaligned PQ frame");
                return Ok(Cow::Borrowed(words));
            }
            #[cfg(target_endian = "big")]
            return Ok(Cow::Owned(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(u32::from_le_bytes)
                    .collect(),
            ));
        }
        self.read_bitmap(Format::Bt2020Pq10, |guard| {
            Cow::Owned(
                guard
                    .bytes()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|px| crate::hdr::from_bgrx(px))
                    .collect(),
            )
        })
    }

    pub fn from_dmabuf(dmabuf: Arc<ImportedDmabuf>) -> Result<Self> {
        Self::from_dmabuf_with_scale(dmabuf, None)
    }

    pub fn from_dmabuf_with_scale(
        dmabuf: Arc<ImportedDmabuf>,
        scale: Option<&crate::hdr::LinuxPqScale>,
    ) -> Result<Self> {
        if dmabuf.is_rgb10() || dmabuf.color != vvv_bridge_proto::ScanoutColor::Srgb {
            return crate::hdr::canvas::linux_scanout(
                dmabuf.gpu_source(),
                dmabuf.is_rgb10(),
                dmabuf.color,
                scale,
            );
        }
        Ok(Self {
            width: dmabuf.width,
            height: dmabuf.height,
            storage: Storage::Dmabuf(dmabuf),
            lease: None,
            badge: None,
        })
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
            lease: None,
            badge: None,
        }
    }

    pub fn with_lease(mut self, lease: Option<std::os::fd::OwnedFd>) -> Self {
        self.lease = lease.map(Arc::new);
        self
    }

    pub fn with_badge(&self, badge: Option<Arc<Stamp>>) -> Self {
        Self {
            width: self.width,
            height: self.height,
            storage: self.storage.clone(),
            lease: self.lease.clone(),
            badge,
        }
    }

    pub fn without_badge(&self) -> Self {
        self.with_badge(None)
    }

    pub fn is_gpu(&self) -> bool {
        matches!(
            self.storage,
            Storage::Dmabuf(_) | Storage::Fitted(_) | Storage::DevicePq(_)
        )
    }

    pub(crate) fn grid_texture(&self) -> Result<u64> {
        match &self.storage {
            Storage::Dmabuf(buffer) => buffer.grid_texture(),
            _ => anyhow::bail!("expected an imported texture"),
        }
    }

    pub fn with_gpu_source<T>(
        &self,
        f: impl FnOnce(GpuSource, Option<&Stamp>) -> Result<T>,
    ) -> Option<Result<T>> {
        let badge = self.badge.as_deref();
        match &self.storage {
            Storage::Cpu(_) | Storage::Bt2020Pq10(_) | Storage::Leased { .. } => None,
            Storage::Dmabuf(dmabuf) => Some(f(dmabuf.gpu_source(), badge)),
            Storage::DevicePq(frame) => Some(
                crate::hdr::canvas::display(&frame.lock().unwrap())
                    .and_then(|rgba| f(rgba.gpu_source(), badge)),
            ),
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
        Self::from_bgrx(w.into(), h.into(), preview)
    }

    pub fn with_read<T>(&self, read: impl FnOnce(&ReadGuard<'_>) -> T) -> Result<T> {
        self.read_bitmap(Format::Bgra, read)
    }

    fn read_bitmap<T>(&self, wanted: Format, read: impl FnOnce(&ReadGuard<'_>) -> T) -> Result<T> {
        let len = self.width as usize * self.height as usize * 4;
        let owned;
        let pixels = match &self.storage {
            Storage::Leased {
                pixels,
                format,
                preference,
            } => {
                if *format == Format::Bgra && self.badge.is_none() {
                    // Video encoders read the initial BGRA frame while their
                    // request is in flight. Keep the requested format.
                    pixels.as_ref().as_ref()
                } else {
                    if let Some(pref) = preference {
                        pref.set(if self.badge.is_some() {
                            Format::Bgra
                        } else {
                            wanted
                        });
                    }
                    let mut copy =
                        format.to_bgra(pixels.as_ref().as_ref(), self.width, self.height);
                    if let Some(stamp) = &self.badge {
                        stamp.draw_bitmap(
                            &mut copy,
                            self.width as usize,
                            self.height as usize,
                            true,
                        );
                    }
                    owned = copy;
                    &owned[..]
                }
            }
            Storage::Cpu(data) => {
                let data = data.as_ref().as_ref();
                if let Some(stamp) = &self.badge {
                    let mut copy = data[..len].to_vec();
                    stamp.draw_bitmap(&mut copy, self.width as usize, self.height as usize, true);
                    owned = copy;
                    &owned[..]
                } else {
                    &data[..len]
                }
            }
            Storage::Bt2020Pq10(words) => {
                // Standard RFB may read the last HDR canvas during fallback.
                let mut bgra = Vec::with_capacity(len);
                for &word in words.iter() {
                    let [b, g, r] = vvv_bridge_proto::hdr::bgr(word);
                    bgra.extend_from_slice(&[b, g, r, 255]);
                }
                if let Some(stamp) = &self.badge {
                    stamp.draw_bitmap(&mut bgra, self.width as usize, self.height as usize, true);
                }
                owned = bgra;
                &owned[..]
            }
            Storage::Dmabuf(dmabuf) => {
                let mut bgra = dmabuf.read_bgra()?;
                if let Some(stamp) = &self.badge {
                    stamp.draw_bitmap(&mut bgra, self.width as usize, self.height as usize, true);
                }
                owned = bgra;
                &owned[..]
            }
            Storage::Fitted(frame) | Storage::DevicePq(frame) => {
                let frame = frame.lock().unwrap();
                let mut bgra = if self.device_pq().is_some() {
                    crate::hdr::canvas::display(&frame)?.bgra()?
                } else {
                    frame.bgra()?
                };
                if let Some(stamp) = &self.badge {
                    stamp.draw_bitmap(&mut bgra, self.width as usize, self.height as usize, true);
                }
                owned = bgra;
                &owned[..]
            }
        };
        Ok(read(&ReadGuard {
            data: pixels,
            stride: self.width as usize * 4,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vvv_bridge_proto::shm::LeasePool;

    #[test]
    fn pq_lease_bypasses_sdr_and_requests_survive_transitions() -> Result<()> {
        let mut pool = LeasePool::default();
        let preference = Arc::new(Preference::default());
        let peak = 769u32 * 0x100401;
        let mut frame = |format, bytes: &[u8]| -> Result<DmabufBuffer> {
            let fd = pool.publish(bytes)?.unwrap();
            // SAFETY: the pool retains its backing until this lease closes.
            let pixels = unsafe { Mapping::with_format(fd, 1, 1, format)? };
            DmabufBuffer::from_lease(1, 1, pixels, format, Some(preference.clone()))
        };
        let sdr = frame(Format::Bgra, &[255; 4])?;
        assert_eq!(sdr.bgra_for_pq().unwrap().0, &[255; 4]);
        assert_eq!(preference.get(), Format::Bt2020Pq10);
        assert_eq!(sdr.bt2020_pq10()?.as_ref(), &[520 * 0x100401]);
        assert_eq!(preference.get(), Format::Bt2020Pq10);
        let hdr = frame(Format::Bt2020Pq10, &peak.to_le_bytes())?;
        assert!(hdr.bgra_for_pq().is_none());
        assert_eq!(hdr.bt2020_pq10()?.as_ref(), &[peak]);
        assert_eq!(preference.get(), Format::Bt2020Pq10);
        hdr.with_read(|reader| assert!(reader.bytes()[0] > 250))?;
        assert_eq!(preference.get(), Format::Bgra);
        Ok(())
    }

    #[test]
    fn reading_initial_bitmap_keeps_sdr_video_request() -> Result<()> {
        let mut pool = LeasePool::default();
        let preference = Arc::new(Preference::default());
        let fd = pool.publish(&[0; 32])?.unwrap();
        // SAFETY: the pool retains its backing until this lease closes.
        let pixels = unsafe { Mapping::with_format(fd, 4, 2, Format::Bgra)? };
        let frame = DmabufBuffer::from_lease(4, 2, pixels, Format::Bgra, Some(preference.clone()))?;
        for wanted in [Format::Yuv444, Format::Nv12, Format::Nv12Avc] {
            assert!(frame.video_planes(wanted).is_none());
            frame.with_read(|_| ())?;
            assert_eq!(preference.get(), wanted);
        }
        Ok(())
    }
}
