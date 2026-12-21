// SPDX-License-Identifier: MIT
use crate::{GpuSource, dmabuf::ImportedDmabuf, overlay::Stamp};
use anyhow::{Result, ensure};
use std::sync::{Arc, Mutex};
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
        Self::from_shared_bgrx(width, height, pixels)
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
            Storage::Leased { pixels, format, .. } if self.badge.is_none() => {
                Some((*format, pixels.as_ref().as_ref()))
            }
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

    /// Only unmodified, full-size SDR frames can bypass bitmap composition.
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

    pub fn p3_pq10(&self) -> Result<Vec<u32>> {
        self.with_read(|guard| {
            guard
                .bytes()
                .chunks_exact(4)
                .map(crate::hdr::from_bgrx)
                .collect()
        })
    }

    pub fn from_dmabuf(dmabuf: Arc<ImportedDmabuf>) -> Self {
        Self {
            width: dmabuf.width,
            height: dmabuf.height,
            storage: Storage::Dmabuf(dmabuf),
            lease: None,
            badge: None,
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
        matches!(self.storage, Storage::Dmabuf(_) | Storage::Fitted(_))
    }

    pub fn with_gpu_source<T>(
        &self,
        f: impl FnOnce(GpuSource, Option<&Stamp>) -> Result<T>,
    ) -> Option<Result<T>> {
        let badge = self.badge.as_deref();
        match &self.storage {
            Storage::Cpu(_) | Storage::Leased { .. } => None,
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
        Self::from_bgrx(w.into(), h.into(), preview)
    }

    pub fn with_read<T>(&self, read: impl FnOnce(&ReadGuard<'_>) -> T) -> Result<T> {
        let len = self.width as usize * self.height as usize * 4;
        let owned;
        let pixels = match &self.storage {
            Storage::Leased {
                pixels,
                format,
                preference,
            } => {
                if *format == Format::Bgra && self.badge.is_none() {
                    pixels.as_ref().as_ref()
                } else {
                    if let Some(pref) = preference {
                        pref.set(Format::Bgra);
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
            Storage::Dmabuf(dmabuf) => {
                let mut bgra = dmabuf.read_bgra()?;
                if let Some(stamp) = &self.badge {
                    stamp.draw_bitmap(&mut bgra, self.width as usize, self.height as usize, true);
                }
                owned = bgra;
                &owned[..]
            }
            Storage::Fitted(frame) => {
                let mut bgra = frame.lock().unwrap().bgra()?;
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
