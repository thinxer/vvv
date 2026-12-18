//! A mux has one canvas per connection. Keep the captured guest frame separate
//! from the viewer frame so a resize or handoff can redraw even an idle guest.
use anyhow::Result;
use cuda_scanout::{
    buffer::DmabufBuffer,
    overlay::{CanvasPool, fit_bitmap_view, viewport},
};
use vvv_desktop::{ObserverCursor, Rect};

type Size = (u16, u16);
type Point = (i32, i32);

#[derive(Clone, Copy, Debug)]
pub struct Viewport {
    pub guest: Size,
    pub canvas: Size,
    pub rect: Rect,
}

impl Viewport {
    pub fn new(guest: Size, canvas: Size) -> Self {
        let (x, y, width, height) = viewport(
            guest.0.into(),
            guest.1.into(),
            canvas.0.into(),
            canvas.1.into(),
        );
        Self {
            guest,
            canvas,
            rect: Rect {
                x: x as u32,
                y: y as u32,
                width: width as u32,
                height: height as u32,
            },
        }
    }

    pub fn contains(self, (x, y): Point) -> bool {
        let r = self.rect;
        (r.x..r.x + r.width).contains(&(x as u32)) && (r.y..r.y + r.height).contains(&(y as u32))
    }

    // Preserve both endpoints when mapping between pixel grids. Clamp drags
    // crossing a letterbox edge so button releases still reach the guest.
    fn axis(p: i32, from: u32, to: u32) -> i32 {
        let last = i64::from((from - 1).max(1));
        let pos = i64::from(p).clamp(0, last);
        ((pos * i64::from(to - 1) + last / 2) / last) as i32
    }

    pub fn to_guest(self, (x, y): Point) -> Point {
        let r = self.rect;
        (
            Self::axis(x.saturating_sub(r.x as i32), r.width, self.guest.0.into()),
            Self::axis(y.saturating_sub(r.y as i32), r.height, self.guest.1.into()),
        )
    }

    pub fn to_canvas(self, (x, y): Point) -> Point {
        let r = self.rect;
        (
            r.x as i32 + Self::axis(x, self.guest.0.into(), r.width),
            r.y as i32 + Self::axis(y, self.guest.1.into(), r.height),
        )
    }

    /// Map absolute digitizer contacts in the inclusive 0..=65535 range.
    pub fn touch(self, x: u16, y: u16) -> Option<(u16, u16)> {
        let r = self.rect;
        let map = |v: u16, extent: u16, start: u32, len: u32| {
            if u32::from(extent) == len {
                return Some(v);
            }
            let relative = i64::from(v) * i64::from(extent - 1) - i64::from(start) * 65535;
            let max = i64::from(len - 1);
            // A pixel converted to normalized coordinates can round just
            // outside the fitted area. Preserve both edge pixels.
            let rounding = i64::from(extent - 1) / 2;
            if !(-rounding..=max * 65535 + rounding).contains(&relative) {
                return None;
            }
            Some(((relative.clamp(0, max * 65535) + max / 2) / max.max(1)) as u16)
        };
        Some((
            map(x, self.canvas.0, r.x, r.width)?,
            map(y, self.canvas.1, r.y, r.height)?,
        ))
    }
}

#[derive(Default)]
pub(crate) struct ViewerCompositor {
    pub source: Option<DmabufBuffer>,
    pub active: bool,
    pool: CanvasPool,
}

impl ViewerCompositor {
    pub fn compose(
        &mut self,
        size: Size,
        observer: bool,
        cursor: Option<&ObserverCursor>,
    ) -> Result<Option<(DmabufBuffer, Viewport)>> {
        let Some(src) = self.source.as_ref().filter(|_| self.active) else {
            return Ok(None);
        };
        let guest = (src.width as u16, src.height as u16);
        let view = Viewport::new(guest, size);
        let (w, h) = (u32::from(size.0), u32::from(size.1));
        let frame = if !observer && guest == size {
            self.pool.clear();
            src.clone()
        } else if src.is_gpu() {
            let (canvas, _) = self.pool.acquire(size)?;
            src.with_gpu_source(|gpu, _| {
                if observer {
                    canvas.fit(gpu, None, cursor)
                } else {
                    canvas.preview(
                        gpu,
                        Rect {
                            x: 0,
                            y: 0,
                            width: w,
                            height: h,
                        },
                    )
                }
            })
            .unwrap()?;
            DmabufBuffer::from_fitted(canvas.frame().clone())
        } else {
            let pixels = src.with_read(|p| {
                fit_bitmap_view(
                    p.bytes(),
                    p.stride,
                    (guest.0.into(), guest.1.into()),
                    (size.0.into(), size.1.into()),
                    cursor,
                    observer,
                )
            })?;
            DmabufBuffer::from_bgrx(w, h, pixels)?
        };
        Ok(Some((frame, view)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Screen, ViewerSeat, start_view_updates};
    use std::{sync::Arc, time::Duration};
    use vvv_desktop::DisplayLayout;

    #[test]
    #[ignore = "requires CUDA"]
    fn observer_controls_stay_in_canvas_coordinates_across_handoff() -> Result<()> {
        let mut raw = cuda_scanout::Frame::allocate(320, 240)?;
        raw.upload_rgba(
            Rect {
                x: 0,
                y: 0,
                width: 320,
                height: 240,
            },
            &[200, 80, 10, 255].repeat(320 * 240),
        )?;
        let mut compositor = ViewerCompositor {
            active: true,
            source: Some(DmabufBuffer::from_fitted(Arc::new(std::sync::Mutex::new(
                raw,
            )))),
            ..Default::default()
        };
        let (primary, view) = compositor.compose((640, 360), false, None)?.unwrap();
        let (observer, _) = compositor.compose((640, 360), true, None)?.unwrap();
        let (promoted, _) = compositor.compose((640, 360), false, None)?.unwrap();
        assert!(!view.contains((15, 15)));
        assert!(vvv_desktop::take_control::hit(15, 15));
        let pixel = |f: &DmabufBuffer, x: usize, y: usize| {
            f.with_read(|p| {
                let at = p.stride * y + 4 * x;
                p.bytes()[at..at + 3].to_vec()
            })
        };
        assert_eq!(pixel(&primary, 15, 15)?, [24, 19, 16]);
        assert_eq!(pixel(&observer, 15, 15)?, [177, 94, 25]);
        assert_eq!(pixel(&promoted, 15, 15)?, [24, 19, 16]);
        assert_eq!(pixel(&observer, 320, 180)?, [10, 80, 200]);
        Ok(())
    }

    #[test]
    fn viewport_maps_pixel_edges_and_normalized_contacts() {
        let view = Viewport::new((1920, 1080), (1024, 768));
        assert!(!view.contains((0, 95)));
        assert!(view.contains((0, 96)));
        assert!(view.contains((1023, 671)));
        assert!(!view.contains((1023, 672)));
        assert_eq!(view.to_guest((0, 96)), (0, 0));
        assert_eq!(view.to_guest((1023, 671)), (1919, 1079));
        assert_eq!(view.to_canvas((1919, 1079)), (1023, 671));
        assert_eq!(view.touch(0, 0), None);
        assert_eq!(view.touch(65535, 32768), Some((65535, 32768)));
        let portrait = Viewport::new((1080, 1920), (1920, 1080));
        assert!(!portrait.contains((100, 100)));
        assert_eq!(portrait.touch(0, 32768), None);
        // The odd fitted width leaves one extra pixel on the right.
        let (x, y) = portrait.touch(32768, 65535).unwrap();
        assert!(x.abs_diff(32768) <= 65535 / portrait.rect.width as u16);
        assert_eq!(y, 65535);
    }

    #[tokio::test]
    async fn idle_guest_redraws_on_viewer_resize_then_native_frames_pass_through() -> Result<()> {
        let screen = Arc::new(Screen::for_viewer());
        let seat = Arc::new(ViewerSeat::default());
        let viewer = seat.join("RDP", || {}, |_| {});
        start_view_updates(&screen, &seat)?;
        let layout = |size| DisplayLayout::from_rdp(size, None);
        assert!(viewer.layout(layout((640, 480))));
        let source = DmabufBuffer::from_bgrx(640, 360, [10, 20, 100, 255].repeat(640 * 360))?;
        screen.commit(1, source.clone(), Duration::ZERO);
        assert_eq!(screen.size(), (0, 0));
        screen.show_guest()?;
        let fitted = screen.next_frame(0, Duration::ZERO).unwrap();
        assert_eq!(screen.size(), (640, 480));
        let pixel = |f: &DmabufBuffer, y: usize| {
            f.with_read(|p| p.bytes()[y * p.stride..y * p.stride + 3].to_vec())
        };
        assert_eq!(pixel(&fitted.buffer, 59)?, [24, 19, 16]);
        assert_eq!(pixel(&fitted.buffer, 60)?, [10, 20, 100]);
        assert!(viewer.layout(layout((640, 360))));
        tokio::time::timeout(Duration::from_secs(2), async {
            while screen.size() != (640, 360) {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let native = screen.next_frame(fitted.seq, Duration::ZERO).unwrap();
        let addr = |f: &DmabufBuffer| f.with_read(|p| p.bytes().as_ptr());
        assert_eq!(addr(&native.buffer)?, addr(&source)?);
        // A late guest resize does not undo the more recent viewer resize.
        screen.commit(
            1,
            DmabufBuffer::from_bgrx(640, 480, vec![0; 640 * 480 * 4])?,
            Duration::ZERO,
        );
        assert_eq!(screen.size(), (640, 360));
        assert_eq!(screen.viewport().unwrap().guest, (640, 480));
        assert_eq!(pixel(&fitted.buffer, 60)?, [10, 20, 100]);
        assert_eq!(pixel(&native.buffer, 0)?, [10, 20, 100]);
        Ok(())
    }
}
