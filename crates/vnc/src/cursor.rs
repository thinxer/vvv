use crate::view::AppleDisplayState;
use apple_screen_sharing::rfb::SessionId;
use apple_screen_sharing::source::{CursorImage as AppleCursorImage, CursorSource};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use vvv_bridge_client::{GuestDisplay, Screen};
use vvv_desktop::CursorImage;

fn to_apple_cursor(c: &CursorImage) -> AppleCursorImage {
    AppleCursorImage {
        serial: c.serial,
        width: c.width,
        height: c.height,
        hotspot: c.hotspot,
        pixels: c.pixels.clone(),
    }
}

pub struct GuestCursor {
    session: SessionId,
    screen: Arc<Screen>,
    display: Arc<GuestDisplay>,
    state: Arc<AppleDisplayState>,
    last: Option<(u64, u16)>,
    current: Option<AppleCursorImage>,
}

impl GuestCursor {
    pub fn new(
        session: SessionId,
        screen: Arc<Screen>,
        display: Arc<GuestDisplay>,
        state: Arc<AppleDisplayState>,
    ) -> Self {
        Self {
            session,
            screen,
            display,
            state,
            last: None,
            current: None,
        }
    }
}

impl CursorSource for GuestCursor {
    fn refresh(&mut self) {
        if self
            .state
            .viewer(self.session)
            .is_some_and(|v| v.observing())
        {
            if self.last.take().is_some() || self.current.is_none() {
                self.current = apple_screen_sharing::source::TestCursor::default()
                    .image()
                    .cloned();
            }
            return;
        }
        let Some(scale) = self.display.cursor_scale_eighths() else {
            return;
        };
        let Some(source) = self.screen.cursor.lock().unwrap().clone() else {
            return;
        };
        let key = (source.serial, scale);
        if self.last != Some(key) {
            self.current = Some(if scale == 8 {
                to_apple_cursor(&source)
            } else {
                to_apple_cursor(&logical_cursor(&source, scale))
            });
            self.last = Some(key);
        }
    }

    fn image(&self) -> Option<&AppleCursorImage> {
        self.current.as_ref()
    }

    fn position(&self) -> Option<(u16, u16)> {
        None
    }
}

fn logical_cursor(source: &CursorImage, scale: u16) -> CursorImage {
    let logical = |v| (u32::from(v) * 8 + u32::from(scale / 2)) / u32::from(scale);
    let width = logical(source.width).max(1) as u16;
    let height = logical(source.height).max(1) as u16;
    let hotspot = (
        logical(source.hotspot.0).min(u32::from(width - 1)) as u16,
        logical(source.hotspot.1).min(u32::from(height - 1)) as u16,
    );
    let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height));
    let coverage = |index: u16, src: u16, dst: u16| {
        let dst = u32::from(dst);
        let start = u32::from(index) * u32::from(src);
        let end = start + u32::from(src);
        (start / dst..end.div_ceil(dst)).map(move |i| {
            (
                i as usize,
                u64::from(end.min((i + 1) * dst) - start.max(i * dst)),
            )
        })
    };
    let area = u64::from(source.width) * u64::from(source.height);
    for y in 0..height {
        for x in 0..width {
            let mut alpha = 0;
            let mut colors = [0u64; 3];
            for (sy, wy) in coverage(y, source.height, height) {
                for (sx, wx) in coverage(x, source.width, width) {
                    let pixel = source.pixels[sy * usize::from(source.width) + sx];
                    let weight = u64::from(pixel >> 24) * wx * wy;
                    alpha += weight;
                    for (i, sum) in colors.iter_mut().enumerate() {
                        *sum += u64::from((pixel >> (i * 8)) & 255) * weight;
                    }
                }
            }
            let mut pixel = (((alpha + area / 2) / area) as u32) << 24;
            if pixel != 0 {
                for (i, sum) in colors.into_iter().enumerate() {
                    pixel |= (((sum + alpha / 2) / alpha) as u32) << (i * 8);
                }
            }
            pixels.push(pixel);
        }
    }
    let mut hash = DefaultHasher::new();
    (source.serial, scale).hash(&mut hash);
    CursorImage {
        serial: hash.finish(),
        width,
        height,
        hotspot,
        pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retina_cursor_scales_shape_hotspot_and_alpha_together() {
        let source = CursorImage {
            serial: 17,
            width: 4,
            height: 2,
            hotspot: (3, 1),
            pixels: vec![
                0xffff0000, 0, 0xff00ff00, 0xff00ff00, 0xffff0000, 0, 0xff00ff00, 0xff00ff00,
            ],
        };
        let cursor = logical_cursor(&source, 16);
        assert_eq!(
            (cursor.width, cursor.height, cursor.hotspot),
            (2, 1, (1, 0))
        );
        assert_eq!(cursor.pixels, [0x80ff0000, 0xff00ff00]);
        assert_ne!(source.serial, cursor.serial);
    }
}
