//! One layout drives painting, keyboard navigation and pointer hit testing.
use crate::{Guest, memory::Memory};
use anyhow::{Result, ensure};
use cuda_scanout::{
    buffer::{DmabufBuffer, Format},
    hdr::{GridCompositor, from_bgrx},
    overlay::{glyph, viewport},
};
use fontdue::Font;
use std::{
    fs,
    sync::{Arc, OnceLock},
};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};
use vvv_desktop::{CursorImage, Rect};

pub const PAGE: usize = 9;
type Size = (u16, u16);

fn scale((w, h): Size) -> f32 {
    (w as f32 / 1200.).min(h as f32 / 760.).clamp(0.5, 3.)
}

/// Card indices are absolute, including on a later page or an expanded card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Card(usize),
    Outside,
    Previous,
    Next,
    Disconnect,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Hints {
    #[default]
    Initial,
    Mouse,
    Wheel,
    Trackpad,
    Touch,
    Keyboard,
}

impl Hints {
    pub fn uses_pointer(self) -> bool {
        matches!(self, Self::Mouse | Self::Wheel | Self::Trackpad)
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Grid {
    pub size: Size,
    pub first: usize,
    pub cols: usize,
    pub cards: Vec<Rect>,
    pub previews: Vec<Rect>,
    pub disconnect_focused: bool,
    pub expanded: bool,
    pub hovered: Option<Target>,
    pub pressed: Option<Target>,
    pub hints: Hints,
    pub progress: u8,
    count: usize,
    scale: f32,
    neighbor_fade: Option<u16>,
}

impl Grid {
    pub fn new(size: Size, count: usize, focus: usize) -> Self {
        let first = focus / PAGE * PAGE;
        let n = (count - first).min(PAGE);
        let (w, h) = (u32::from(size.0), u32::from(size.1));
        let scale = scale(size);
        let px = |value: f32| (value * scale).round() as u32;
        let (margin, gap, top, bottom) = (px(44.), px(22.), px(96.), px(72.));
        let pad = px(7.);
        let caption = if h < 320 { px(54.) } else { px(74.).max(49) };
        let mut grid = Self {
            size,
            first,
            count,
            scale,
            ..Default::default()
        };
        // Choose the arrangement with the largest 16:9 preview, even on portrait displays.
        let mut best = 0;
        for cols in 1..=n {
            let rows = n.div_ceil(cols) as u32;
            let cw = (w - 2 * margin + gap) / cols as u32 - gap;
            let ch = (h - top - bottom + gap) / rows - gap;
            let pw = cw
                .saturating_sub(2 * pad)
                .min(ch.saturating_sub(caption + pad) * 16 / 9);
            if pw > best {
                best = pw;
                grid.cols = cols;
            }
        }
        if n == 0 {
            return grid;
        }
        let cols = grid.cols.max(1);
        let rows = n.div_ceil(cols) as u32;
        let cw = ((w - 2 * margin + gap) / cols as u32 - gap).min(px(900.));
        let ch =
            ((h - top - bottom + gap) / rows - gap).min((cw - 2 * pad) * 10 / 16 + caption + pad);
        let y0 = top + (h - top - bottom + gap - rows * (ch + gap)) / 2;
        for i in 0..n {
            let row = i / cols;
            let row_count = (n - row * cols).min(cols) as u32;
            let x = (w + gap - (cw + gap) * row_count) / 2 + (i % cols) as u32 * (cw + gap);
            let y = y0 + row as u32 * (ch + gap);
            grid.cards.push(Rect {
                x,
                y,
                width: cw,
                height: ch,
            });
            grid.previews.push(Rect {
                x: x + pad,
                y: y + pad,
                width: cw - 2 * pad,
                height: ch - caption - pad,
            });
        }
        grid
    }

    pub fn hit(&self, x: i32, y: i32) -> Option<usize> {
        self.cards
            .iter()
            .position(|&r| contains(r, x, y))
            .map(|i| self.first + i)
    }

    pub fn in_preview(&self, x: i32, y: i32) -> bool {
        self.previews.iter().any(|&r| contains(r, x, y))
    }

    pub fn disconnect_rect(&self) -> Rect {
        let px = |v: f32| (v * self.scale).round() as u32;
        let width = px(164.).max(112);
        let height = px(46.).max(44);
        Rect {
            x: u32::from(self.size.0).saturating_sub(px(44.) + width),
            y: px(48.).saturating_sub(height / 2),
            width,
            height,
        }
    }

    pub fn hits_disconnect(&self, x: i32, y: i32) -> bool {
        self.size.0 != 0 && contains(self.disconnect_rect(), x, y)
    }

    pub fn expanded(size: Size, count: usize, focus: usize) -> Self {
        let mut grid = Self::new(size, 1, 0);
        grid.first = focus;
        grid.count = count;
        grid.expanded = true;
        let px = |n: f32| (n * grid.scale).round() as u32;
        let card = Rect {
            x: px(44.),
            y: px(96.),
            width: u32::from(size.0) - 2 * px(44.),
            height: u32::from(size.1) - px(96.) - px(72.),
        };
        let pad = px(7.);
        grid.cards[0] = card;
        grid.previews[0] = Rect {
            x: card.x + pad,
            y: card.y + pad,
            width: card.width - 2 * pad,
            height: card.height - pad - px(74.).max(49),
        };
        grid
    }

    /// Move the entire card, including its caption. Neighbours recede toward
    /// the outside of the grid, leaving the header and footer in place.
    pub fn expansion(&self, focus: usize, t: f32) -> Self {
        let mut grid = self.clone();
        grid.expanded = true;
        grid.pressed = None;
        grid.hovered = None;
        let selected = focus - self.first;
        let expanded = Self::expanded(self.size, self.count, focus);
        let area = expanded.cards[0];
        let origin = self.cards[selected];
        let t = t * t * (3. - 2. * t);
        // Fade the other cards from 3/8 to 1/8 of their starting size. A
        // single output pixel must never integrate a whole guest scanout.
        grid.neighbor_fade = Some(((t - 0.625) * 1024.).clamp(0., 256.).round() as u16);
        let mix = |a: u32, b: u32| (a as f32 + t * (b as f32 - a as f32)).round() as u32;
        let tween = |a: Rect, b: Rect| Rect {
            x: mix(a.x, b.x),
            y: mix(a.y, b.y),
            width: mix(a.width, b.width).max(1),
            height: mix(a.height, b.height).max(1),
        };
        for (i, (card, preview)) in grid.cards.iter_mut().zip(&mut grid.previews).enumerate() {
            if i == selected {
                *card = tween(*card, area);
                *preview = tween(*preview, expanded.previews[0]);
            } else {
                let point = Rect {
                    x: if card.x < origin.x {
                        area.x
                    } else {
                        area.x + area.width - 1
                    },
                    y: if card.y < origin.y {
                        area.y
                    } else {
                        area.y + area.height - 1
                    },
                    width: 1,
                    height: 1,
                };
                *card = tween(*card, point);
                *preview = tween(*preview, point);
            }
        }
        grid
    }

    fn arrows(&self) -> impl Iterator<Item = (Target, Rect)> {
        let margin = (44. * self.scale).round() as u32;
        let height = (68. * self.scale).round().max(44.) as u32;
        let (w, h) = (u32::from(self.size.0), u32::from(self.size.1));
        [
            (Target::Previous, 0, self.first > 0),
            (Target::Next, w - margin, self.first + 1 < self.count),
        ]
        .into_iter()
        .filter(move |(_, _, available)| self.expanded && self.hints.uses_pointer() && *available)
        .map(move |(target, x, _)| {
            (
                target,
                Rect {
                    x,
                    y: (h - height) / 2,
                    width: margin,
                    height,
                },
            )
        })
    }

    pub fn target(&self, x: i32, y: i32) -> Option<Target> {
        if self.hits_disconnect(x, y) {
            return Some(Target::Disconnect);
        }
        if let Some(index) = self.hit(x, y) {
            return Some(Target::Card(index));
        }
        if let Some((target, _)) = self.arrows().find(|(_, r)| contains(*r, x, y)) {
            return Some(target);
        }
        (self.expanded && x >= 0 && y >= 0 && x < self.size.0.into() && y < self.size.1.into())
            .then_some(Target::Outside)
    }

    // Keep the hit box stable while the pressed card moves inward.
    fn visual_rect(&self, i: usize, r: Rect) -> Rect {
        if self.pressed == Some(Target::Card(self.first + i)) {
            let d = (2. * self.scale).round() as u32;
            if r.width > 2 * d && r.height > 2 * d {
                return Rect {
                    x: r.x + d,
                    y: r.y + d,
                    width: r.width - 2 * d,
                    height: r.height - 2 * d,
                };
            }
        }
        r
    }

    fn memory_rect(&self, i: usize) -> Rect {
        let card = self.visual_rect(i, self.cards[i]);
        let preview = self.visual_rect(i, self.previews[i]);
        let bottom = card.y + card.height;
        let height = (bottom - preview.y - preview.height) / 2;
        let inset = (4. * self.scale).round() as u32;
        Rect {
            x: preview.x,
            y: bottom - height,
            width: preview.width,
            height: height.saturating_sub(inset),
        }
    }

    fn help(&self, empty: bool) -> &'static str {
        if self.disconnect_focused {
            return "Enter to disconnect     Tab to return";
        }
        if empty {
            return "Tab to focus Disconnect";
        }
        match (self.expanded, self.hints) {
            (false, Hints::Initial) => "Click or tap to open     Right-click or hold to observe",
            (false, Hints::Touch) if self.count > PAGE => {
                "Tap to open     Hold or pinch out to observe     Swipe to turn pages"
            }
            (false, Hints::Touch) => "Tap to open     Hold or pinch out to observe",
            (false, Hints::Wheel) if self.count > PAGE => {
                "Click to open     Right-click to observe     Scroll sideways to turn pages"
            }
            (false, Hints::Mouse | Hints::Wheel) => "Click to open     Right-click to observe",
            (false, Hints::Trackpad) if self.count > PAGE => {
                "Click to open     Pinch out to observe     Swipe to turn pages"
            }
            (false, Hints::Trackpad) => "Click to open     Pinch out to observe",
            (false, Hints::Keyboard) => {
                "Enter to open     Space to observe     Arrows to select     Tab for Disconnect"
            }
            (true, Hints::Touch) if self.count > 1 => {
                "Tap to open     Swipe to switch     Pinch in to return"
            }
            (true, Hints::Touch) => "Tap to open     Pinch in to return",
            (true, Hints::Trackpad) if self.count > 1 => {
                "Pinch out to open     Swipe to switch     Pinch in to return"
            }
            (true, Hints::Trackpad) => "Pinch out to open     Pinch in to return",
            (true, Hints::Wheel) if self.count > 1 => {
                "Click to open     Scroll sideways to switch     Right-click to return"
            }
            (true, Hints::Mouse | Hints::Wheel) => "Click to open     Right-click to return",
            (true, _) if self.count > 1 => {
                "Enter to open     Esc to return     Left / Right to switch"
            }
            (true, _) => "Enter to open     Esc to return",
        }
    }

    fn paint(
        &self,
        names: &[String],
        focus: usize,
        live: &[bool],
        previous: Option<Pixmap>,
    ) -> Pixmap {
        let (w, h) = (u32::from(self.size.0), u32::from(self.size.1));
        let mut image = previous
            .filter(|image| image.width() == w && image.height() == h)
            .unwrap_or_else(|| Pixmap::new(w, h).unwrap());
        image.fill(Color::from_rgba8(15, 19, 28, 255));
        let s = self.scale;
        let px = |n: f32| (n * s).round() as u32;
        let white = [240, 245, 255];
        let secondary = [167, 179, 200];
        let accent = [107, 192, 255];
        for i in 0..4 {
            panel(
                &mut image,
                Rect {
                    x: px(44.) + px(15.) * (i % 2),
                    y: px(36.) + px(15.) * (i / 2),
                    width: px(12.),
                    height: px(12.),
                },
                3. * s,
                accent,
            );
        }
        label(
            &mut image,
            "Sessions",
            px(86.),
            px(60.),
            32. * s,
            w / 2,
            white,
        );
        let button = self.disconnect_rect();
        let highlight = self.disconnect_focused
            || self.hovered == Some(Target::Disconnect)
            || self.pressed == Some(Target::Disconnect);
        let border = if self.disconnect_focused {
            px(3.)
        } else {
            px(1.)
        };
        let radius = 9. * s;
        panel(
            &mut image,
            button,
            radius,
            if highlight { accent } else { [82, 96, 118] },
        );
        panel(
            &mut image,
            Rect {
                x: button.x + border,
                y: button.y + border,
                width: button.width - 2 * border,
                height: button.height - 2 * border,
            },
            radius - border as f32,
            if self.pressed == Some(Target::Disconnect) {
                [14, 31, 51]
            } else if highlight {
                [36, 58, 81]
            } else {
                [32, 39, 53]
            },
        );
        let mid = button.y + button.height / 2;
        let unit = button.width as f32 / 164.;
        exit_icon(
            &mut image,
            button.x as f32 + 14. * unit,
            mid as f32,
            unit,
            white,
        );
        let inset = (44. * unit).round() as u32;
        label(
            &mut image,
            "Disconnect",
            button.x + inset,
            mid + (7. * unit).round() as u32,
            19. * unit,
            button.width - inset,
            white,
        );
        if (self.expanded && names.len() > 1) || names.len() > PAGE {
            let page = if self.expanded {
                format!("{} / {}", focus + 1, names.len())
            } else {
                format!("{} / {}", self.first / PAGE + 1, names.len().div_ceil(PAGE))
            };
            label(
                &mut image,
                &page,
                button.x.saturating_sub(px(108.)),
                px(56.),
                18. * s,
                px(92.),
                secondary,
            );
        }
        if names.is_empty() {
            let x = w.saturating_sub(px(260.)) / 2;
            label(
                &mut image,
                "No running sessions",
                x,
                h / 2,
                25. * s,
                w - x,
                secondary,
            );
        }
        for (i, (&card, &preview)) in self.cards.iter().zip(&self.previews).enumerate() {
            let index = i + self.first;
            if self.expanded && index != focus {
                let fade = self.neighbor_fade.unwrap_or_default();
                if fade < 256 {
                    let mix = |a: u16, b: u16| ((a * (256 - fade) + b * fade + 128) / 256) as u8;
                    panel(
                        &mut image,
                        card,
                        12. * s,
                        [mix(32, 15), mix(39, 19), mix(53, 28)],
                    );
                }
                continue;
            }
            let card = self.visual_rect(i, card);
            let preview = self.visual_rect(i, preview);
            let selected = !self.disconnect_focused && index == focus;
            let target = Target::Card(index);
            let hovered = self.hovered == Some(target);
            let pressed = self.pressed == Some(target);
            if selected || hovered || pressed {
                let t = px(3.);
                panel(
                    &mut image,
                    Rect {
                        x: card.x - t,
                        y: card.y - t,
                        width: card.width + t * 2,
                        height: card.height + t * 2,
                    },
                    15. * s,
                    if pressed {
                        [65, 142, 206]
                    } else if hovered {
                        [170, 222, 255]
                    } else {
                        accent
                    },
                );
            }
            panel(&mut image, card, 12. * s, self.card_color(i, focus));
            if pressed && self.progress > 0 {
                progress_ring(&mut image, card, s, self.progress);
            }
            panel(&mut image, preview, 0., [16, 19, 24]);
            if !live[i] {
                label(
                    &mut image,
                    "Waiting for display",
                    preview.x + px(10.),
                    preview.y + preview.height / 2,
                    15. * s,
                    preview.width.saturating_sub(px(20.)),
                    secondary,
                );
            }
            let number = (index % PAGE + 1).to_string();
            let left = preview.x + px(8.);
            let top = preview.y + preview.height;
            let caption = card.y + card.height - top;
            let baseline = top + (caption * 37 / 100);
            let size = (19. * s).min(caption as f32 * 0.36);
            label(
                &mut image,
                &number,
                left,
                baseline,
                size * 0.85,
                px(20.),
                accent,
            );
            let mut end = card.x + card.width - px(14.);
            if self.expanded && card.width > px(290.) {
                let viewing = "Viewing";
                let width = text_width(viewing, size * 0.85);
                label(
                    &mut image,
                    viewing,
                    end - width,
                    baseline,
                    size * 0.85,
                    width,
                    accent,
                );
                eye_icon(
                    &mut image,
                    (end - width - px(22.)) as f32,
                    (baseline - px(6.)) as f32,
                    s,
                    accent,
                );
                end -= width + px(48.);
            }
            let name = left + px(24.);
            label(
                &mut image,
                &names[index],
                name,
                baseline,
                size,
                end.saturating_sub(name),
                white,
            );
        }
        for (target, rect) in self.arrows() {
            let x = (rect.x + rect.width / 2) as f32;
            let y = (rect.y + rect.height / 2) as f32;
            let direction = if target == Target::Next { 1. } else { -1. };
            let mut path = PathBuilder::new();
            path.move_to(-4., -9.);
            path.line_to(5., 0.);
            path.line_to(-4., 9.);
            let mut paint = Paint::default();
            let rgb = if self.pressed == Some(target) {
                accent
            } else if self.hovered == Some(target) {
                white
            } else {
                secondary
            };
            paint.set_color_rgba8(rgb[0], rgb[1], rgb[2], 255);
            image.stroke_path(
                &path.finish().unwrap(),
                &paint,
                &tiny_skia::Stroke {
                    width: 3.,
                    line_cap: tiny_skia::LineCap::Round,
                    line_join: tiny_skia::LineJoin::Round,
                    ..Default::default()
                },
                Transform::from_row(direction * s, 0., 0., s, x, y),
                None,
            );
        }
        let help = self.help(names.is_empty());
        label(
            &mut image,
            help,
            px(44.),
            h - px(29.),
            16. * s,
            w - 2 * px(44.),
            secondary,
        );
        image
    }

    fn card_color(&self, i: usize, focus: usize) -> [u8; 3] {
        let target = Target::Card(self.first + i);
        if self.pressed == Some(target) {
            [13, 35, 57]
        } else if self.hovered == Some(target) {
            [46, 77, 107]
        } else if !self.disconnect_focused && self.first + i == focus {
            [36, 58, 81]
        } else {
            [32, 39, 53]
        }
    }
}

fn contains(r: Rect, x: i32, y: i32) -> bool {
    (r.x..r.x + r.width).contains(&(x as u32)) && (r.y..r.y + r.height).contains(&(y as u32))
}

fn eye_icon(image: &mut Pixmap, x: f32, y: f32, scale: f32, ink: [u8; 3]) {
    let mut path = PathBuilder::new();
    path.move_to(-13., 0.);
    path.quad_to(0., -17., 13., 0.);
    path.quad_to(0., 17., -13., 0.);
    path.close();
    path.push_circle(0., 0., 4.5);
    let mut paint = Paint::default();
    paint.set_color_rgba8(ink[0], ink[1], ink[2], 255);
    image.fill_path(
        &path.finish().unwrap(),
        &paint,
        FillRule::EvenOdd,
        Transform::from_row(scale, 0., 0., scale, x, y),
        None,
    );
}

fn exit_icon(image: &mut Pixmap, x: f32, y: f32, scale: f32, rgb: [u8; 3]) {
    let mut path = PathBuilder::new();
    path.move_to(9., -9.);
    path.line_to(1., -9.);
    path.line_to(1., 9.);
    path.line_to(9., 9.);
    path.move_to(7., 0.);
    path.line_to(21., 0.);
    path.move_to(15., -6.);
    path.line_to(21., 0.);
    path.line_to(15., 6.);
    let mut paint = Paint::default();
    paint.set_color_rgba8(rgb[0], rgb[1], rgb[2], 255);
    let stroke = tiny_skia::Stroke {
        width: 2.,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };
    image.stroke_path(
        &path.finish().unwrap(),
        &paint,
        &stroke,
        Transform::from_row(scale, 0., 0., scale, x, y),
        None,
    );
}

fn rounded_rect(r: Rect, radius: f32) -> tiny_skia::Path {
    let (x, y, w, h) = (r.x as f32, r.y as f32, r.width as f32, r.height as f32);
    let a = radius.min(w / 2.).min(h / 2.);
    let mut shape = PathBuilder::new();
    shape.move_to(x + w / 2., y);
    shape.line_to(x + w - a, y);
    shape.quad_to(x + w, y, x + w, y + a);
    shape.line_to(x + w, y + h - a);
    shape.quad_to(x + w, y + h, x + w - a, y + h);
    shape.line_to(x + a, y + h);
    shape.quad_to(x, y + h, x, y + h - a);
    shape.line_to(x, y + a);
    shape.quad_to(x, y, x + a, y);
    shape.close();
    shape.finish().unwrap()
}

fn progress_ring(image: &mut Pixmap, card: Rect, scale: f32, progress: u8) {
    let radius = 12. * scale;
    let mut paint = Paint::default();
    paint.set_color_rgba8(185, 237, 255, 255);
    let length = 2. * (card.width + card.height) as f32 - (8. - std::f32::consts::TAU) * radius;
    let stroke = tiny_skia::Stroke {
        width: 5. * scale,
        line_cap: tiny_skia::LineCap::Round,
        dash: tiny_skia::StrokeDash::new(vec![length * f32::from(progress) / 100., length], 0.),
        ..Default::default()
    };
    image.stroke_path(
        &rounded_rect(card, radius),
        &paint,
        &stroke,
        Transform::identity(),
        None,
    );
}

fn panel(image: &mut Pixmap, r: Rect, radius: f32, rgb: [u8; 3]) {
    let mut paint = Paint::default();
    paint.set_color_rgba8(rgb[0], rgb[1], rgb[2], 255);
    image.fill_path(
        &rounded_rect(r, radius),
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

fn font() -> Option<&'static Font> {
    static FONT: OnceLock<Option<Font>> = OnceLock::new();
    FONT.get_or_init(|| {
        [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/usr/share/fonts/google-noto-vf/NotoSans[wght].ttf",
        ]
        .iter()
        .find_map(|p| Font::from_bytes(fs::read(p).ok()?, Default::default()).ok())
    })
    .as_ref()
}

fn text_width(text: &str, size: f32) -> u32 {
    if let Some(font) = font() {
        text.chars()
            .map(|ch| font.metrics(ch, size).advance_width)
            .sum::<f32>()
            .ceil() as u32
    } else {
        text.chars().count() as u32 * 6 * (size / 10.).round().max(1.) as u32
    }
}

fn label(
    image: &mut Pixmap,
    text: &str,
    left: u32,
    baseline: u32,
    size: f32,
    width: u32,
    rgb: [u8; 3],
) {
    let font = font();
    let w = image.width();
    let h = image.height();
    let mut pixel = |x: i32, y: i32, alpha: u8| {
        if x < 0 || y < 0 || x as u32 >= w.min(left + width) || y as u32 >= h {
            return;
        }
        let offset = 4 * (y as usize * w as usize + x as usize);
        for (p, c) in image.data_mut()[offset..offset + 3].iter_mut().zip(rgb) {
            *p = ((u16::from(c) * u16::from(alpha) + u16::from(*p) * u16::from(255 - alpha) + 127)
                / 255) as u8;
        }
    };
    let mut x = left as f32;
    for ch in text.chars() {
        if x >= (left + width) as f32 {
            break;
        }
        if let Some(font) = font {
            let (m, mask) = font.rasterize(ch, size);
            for (idx, a) in mask.into_iter().enumerate() {
                let dx = idx % m.width;
                let dy = idx / m.width;
                pixel(
                    x.round() as i32 + m.xmin + dx as i32,
                    baseline as i32 - m.ymin - m.height as i32 + dy as i32,
                    a,
                );
            }
            x += m.advance_width;
        } else {
            // Keep the picker usable on headless systems without installed fonts.
            let scale = (size / 10.).round().max(1.) as i32;
            for (col, bits) in glyph(ch as u8).into_iter().enumerate() {
                for row in 0..7 {
                    if bits & (1 << row) == 0 {
                        continue;
                    }
                    for j in 0..scale {
                        for k in 0..scale {
                            pixel(
                                x as i32 + col as i32 * scale + k,
                                baseline as i32 + (row - 7) * scale + j,
                                255,
                            );
                        }
                    }
                }
            }
            x += (scale * 6) as f32;
        }
    }
}

// Caption text has its own rows so even the bottom of the desktop is visible.
fn paint_memory(
    image: &mut Pixmap,
    rect: Rect,
    scale: f32,
    memory: &Memory,
    expanded: bool,
) -> bool {
    let missing = if font().is_some() { "—" } else { "-" };
    let mut fields = vec![("RAM", memory.ram.as_deref().unwrap_or(missing).to_owned())];
    if !memory.unified {
        fields.push(("VRAM", memory.vram.as_deref().unwrap_or(missing).to_owned()));
    }
    fields.push((
        "Host GPU",
        memory.host_gpu.as_deref().unwrap_or(missing).to_owned(),
    ));
    if expanded && let Some(sum) = &memory.accounted {
        fields.push(("Accounted", sum.clone()));
    }
    let pad = (9. * scale).round() as u32;
    // Reserve space for typical values while waiting for a sample. Wrap
    // whole fields, never one half of a used/cap pair.
    for rows in 1..=fields.len() {
        let cols = fields.len().div_ceil(rows);
        for compact in [false, true] {
            let size = (14. * scale)
                .max(9.)
                .min((rect.height as f32 / (rows as f32 * 1.14)).floor());
            if size < 6. {
                continue;
            }
            let mut widths = [0; 4];
            let mut values = Vec::new();
            for (i, (name, value)) in fields.iter().enumerate() {
                let value = if compact {
                    value
                        .replace(" / ", "/")
                        .replace(" GiB", "G")
                        .replace(" MiB", "M")
                } else {
                    value.clone()
                };
                let reserve = match (*name, compact) {
                    ("RAM" | "VRAM", false) => "12.1 / 15.6 GiB",
                    ("RAM" | "VRAM", true) => "12.1G/15.6G",
                    (_, false) => "512 MiB",
                    (_, true) => "512M",
                };
                let width = text_width(name, size * 0.9)
                    + pad / 2
                    + text_width(&value, size).max(text_width(reserve, size));
                widths[i % cols] = widths[i % cols].max(width);
                values.push(value);
            }
            let available = rect.width.saturating_sub(widths.iter().sum());
            if available < (cols as u32 + 1) * pad {
                continue;
            }
            let gap = ((available - 2 * pad) / (cols as u32).saturating_sub(1).max(1)).min(4 * pad);
            let line = (size * 1.14).floor() as u32;
            let top = rect.y + (rect.height - line * rows as u32) / 2;
            for (i, ((name, _), value)) in fields.iter().zip(&values).enumerate() {
                let col = i % cols;
                let x = rect.x + pad + widths[..col].iter().sum::<u32>() + col as u32 * gap;
                let y = top + (i / cols) as u32 * line + (size * 0.89).round() as u32;
                let label_size = size * 0.9;
                let offset = text_width(name, label_size) + pad / 2;
                label(image, name, x, y, label_size, offset, [166, 186, 209]);
                label(
                    image,
                    value,
                    x + offset,
                    y,
                    size,
                    widths[col] - offset,
                    [212, 225, 240],
                );
            }
            return true;
        }
    }
    false
}

pub fn pointer() -> CursorImage {
    let mut pixels = vec![0; 20 * 24];
    for y in 0..20 {
        for x in 0..=y * 2 / 3 {
            if y < 15 || x <= 19 - y {
                pixels[y * 20 + x] =
                    if x == 0 || x == y * 2 / 3 || y == 19 || (y >= 14 && x >= 19 - y) {
                        0xff121622
                    } else {
                        0xffffffff
                    };
            }
        }
    }
    CursorImage {
        serial: u64::MAX,
        width: 20,
        height: 24,
        hotspot: (0, 0),
        pixels,
    }
}

struct Background {
    grid: Grid,
    guests: Vec<Guest>,
    focus: usize,
    live: Vec<bool>,
    image: Pixmap,
    pq: Option<Vec<u32>>,
}

#[derive(Default)]
pub struct Renderer {
    hdr: bool,
    background: Option<Background>,
    last: Vec<u64>,
    memory: Vec<Memory>,
    pool: GridCompositor,
}

type Preview = Option<(u64, Arc<DmabufBuffer>)>;

impl Renderer {
    /// The source can be idle when the encoder changes range.
    pub fn set_hdr(&mut self, hdr: bool) {
        if self.hdr != hdr {
            self.hdr = hdr;
            self.invalidate();
        }
    }

    /// Discard an unpublished composition while retaining the canvas pool.
    pub fn invalidate(&mut self) {
        self.background = None;
    }

    fn use_cuda(frames: &[Preview]) -> bool {
        frames.iter().flatten().any(|(_, f)| f.is_gpu())
            || (frames.iter().any(Option::is_some) && GridCompositor::available())
    }

    fn pq_grid(&self, frames: &[Preview]) -> bool {
        self.hdr
            && frames
                .iter()
                .flatten()
                .any(|(_, f)| f.lease_format() == Some(Format::Bt2020Pq10) || f.is_pq_canvas())
    }

    /// The focused preview grows, so retain its original resolution. Shrinking
    /// previews only need a grid-sized snapshot throughout either direction.
    pub fn prepare_expansion(
        &mut self,
        grid: &Grid,
        focus: usize,
        frames: &mut [Preview],
    ) -> Result<()> {
        ensure!(grid.previews.len() == frames.len(), "preview count changed");
        if !Self::use_cuda(frames) {
            return Ok(());
        }
        let pq = self.pq_grid(frames);
        for (i, frame) in frames.iter_mut().enumerate() {
            if i + grid.first != focus
                && let Some((_, buffer)) = frame
            {
                *buffer = Arc::new(self.pool.thumbnail(buffer, grid.previews[i], pq)?);
            }
        }
        Ok(())
    }

    pub fn render(
        &mut self,
        grid: &Grid,
        guests: &[Guest],
        focus: usize,
        frames: &[Preview],
        memory: &[Memory],
    ) -> Result<Option<DmabufBuffer>> {
        ensure!(grid.previews.len() == frames.len(), "preview count changed");
        ensure!(memory.len() == frames.len(), "memory sample count changed");
        let live: Vec<_> = frames.iter().map(Option::is_some).collect();
        let seq: Vec<_> = frames
            .iter()
            .map(|f| f.as_ref().map_or(0, |f| f.0))
            .collect();
        let memory_changed = self.memory != memory;
        let changed = self.background.as_ref().is_none_or(|bg| {
            bg.grid != *grid || bg.guests != guests || bg.focus != focus || bg.live != live
        });
        if !changed && !memory_changed && seq == self.last {
            return Ok(None);
        }
        if changed {
            let names: Vec<_> = guests.iter().map(|g| g.name.clone()).collect();
            let previous = self.background.take().map(|bg| bg.image);
            let image = grid.paint(&names, focus, &live, previous);
            self.background = Some(Background {
                grid: grid.clone(),
                guests: guests.to_vec(),
                focus,
                live,
                image,
                pq: None,
            });
        }
        let pq_grid = self.pq_grid(frames);
        let Background { image, pq, .. } = self.background.as_mut().unwrap();
        if changed || memory_changed {
            *pq = None;
            for (i, sample) in memory.iter().enumerate() {
                if (grid.expanded && i + grid.first != focus)
                    || (!changed && self.memory[i] == *sample)
                {
                    continue;
                }
                let rect = grid.memory_rect(i);
                panel(image, rect, 0., grid.card_color(i, focus));
                paint_memory(image, rect, grid.scale, sample, grid.expanded);
            }
            self.memory = memory.to_vec();
            if grid.neighbor_fade.is_none() {
                self.pool.clear();
            }
        }
        let (w, h) = (image.width(), image.height());
        let tiles = frames.iter().enumerate().filter_map(|(i, frame)| {
            let (_, buf) = frame.as_ref()?;
            let fade = if i + grid.first == focus {
                0
            } else {
                grid.neighbor_fade.unwrap_or_default()
            };
            (fade < 256).then(|| (buf, grid.visual_rect(i, grid.previews[i]), fade))
        });
        let buffer = if Self::use_cuda(frames) {
            if grid.neighbor_fade.is_some() {
                self.pool
                    .expansion(pq_grid, grid.size, image.data(), tiles)?
            } else {
                self.pool.grid(
                    pq_grid,
                    grid.size,
                    image.data(),
                    tiles.map(|(buf, rect, _)| (buf, rect)),
                )?
            }
        } else if pq_grid {
            // Convert static sRGB chrome once. Only scaled tile samples need
            // updating, and the result holds no references to guest surfaces.
            let mut pixels = pq.get_or_insert_with(|| pq_background(image)).clone();
            for (buf, rect, _) in tiles {
                draw_pq_tile(&mut pixels, w as usize, buf, rect)?;
            }
            DmabufBuffer::from_bt2020_pq10(w, h, pixels)?
        } else {
            let mut rgba = image.data().to_vec();
            for (buf, rect, _) in tiles {
                let tile = bitmap_tile(buf, rect)?;
                for (row, pixels) in tile.chunks_exact(4 * rect.width as usize).enumerate() {
                    let start = 4 * ((rect.y as usize + row) * w as usize + rect.x as usize);
                    rgba[start..start + pixels.len()].copy_from_slice(pixels);
                }
            }
            for p in rgba.as_chunks_mut::<4>().0 {
                p.swap(0, 2)
            }
            DmabufBuffer::from_bgrx(w, h, rgba)?
        };
        self.last = seq;
        Ok(Some(buffer))
    }
}

/// Both directions use the same two endpoints and the same cubic ease curve.
/// The backdrop stays immutable while the moving tile samples the full scanout.
pub struct Zoom {
    pub background: DmabufBuffer,
    pub desktop: Arc<DmabufBuffer>,
    pub tile: Rect,
}

impl Zoom {
    pub fn size(&self) -> Size {
        (self.background.width as u16, self.background.height as u16)
    }

    fn geometry(&self, t: f32) -> (Rect, u16) {
        let t = t.clamp(0., 1.);
        let ease = t * t * (3. - 2. * t);
        let (w, h) = self.size();
        let (sw, sh) = (self.desktop.width as usize, self.desktop.height as usize);
        let r = self.tile;
        let (x, y, tw, th) = viewport(sw, sh, r.width as usize, r.height as usize);
        let (left, top, fw, fh) = viewport(sw, sh, w.into(), h.into());
        let lerp = |a: usize, b: usize| (a as f32 + (b as f32 - a as f32) * ease).round() as u32;
        let x = r.x as usize + x;
        let y = r.y as usize + y;
        let (sx, sy) = (lerp(x, left), lerp(y, top));
        (
            Rect {
                x: sx,
                y: sy,
                width: (lerp(x + tw, left + fw) - sx).max(1),
                height: (lerp(y + th, top + fh) - sy).max(1),
            },
            (256. * ease).round() as u16,
        )
    }

    pub fn frame(&self, pool: &mut GridCompositor, t: f32) -> Result<DmabufBuffer> {
        let (rect, fade) = self.geometry(t);
        let (w, h) = (self.background.width, self.background.height);
        if self.background.is_gpu() {
            return pool.zoom(&self.background, &self.desktop, rect, fade);
        }
        if let Some(pq) = self.background.pq_canvas() {
            let bg = from_bgrx(&[24, 19, 16, 255]);
            let fade = u32::from(fade);
            let mut pixels = pq.to_vec();
            for pixel in &mut pixels {
                let channel = |shift: u32| -> u32 {
                    let src = (*pixel >> shift) & 1023u32;
                    let dst = (bg >> shift) & 1023u32;
                    (src * (256 - fade) + dst * fade + 128) >> 8
                };
                *pixel = channel(0) | channel(10) << 10 | channel(20) << 20;
            }
            draw_pq_tile(&mut pixels, w as usize, &self.desktop, rect)?;
            return DmabufBuffer::from_bt2020_pq10(w, h, pixels);
        }
        let mut pixels = self.background.with_read(|p| p.bytes().to_vec())?;
        for px in pixels.as_chunks_mut::<4>().0 {
            for (c, bg) in px.iter_mut().zip([24u16, 19, 16]) {
                *c = ((u16::from(*c) * (256 - fade) + bg * fade + 128) >> 8) as u8;
            }
        }
        let tile = bitmap_tile(&self.desktop, rect)?;
        for (row, src) in tile.chunks_exact(rect.width as usize * 4).enumerate() {
            let start = 4 * ((rect.y as usize + row) * w as usize + rect.x as usize);
            let dst = &mut pixels[start..start + src.len()];
            dst.copy_from_slice(src);
            for pixel in dst.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        DmabufBuffer::from_bgrx(w, h, pixels)
    }
}

fn pq_background(image: &Pixmap) -> Vec<u32> {
    // Most rows have long runs of the same panel or background color.
    let rgba = image.data().as_chunks::<4>().0;
    let mut pixels = Vec::with_capacity(rgba.len());
    for run in rgba.chunk_by(|a, b| a == b) {
        let [r, g, b, a] = run[0];
        pixels.resize(pixels.len() + run.len(), from_bgrx(&[b, g, r, a]));
    }
    pixels
}

/// Keep PQ samples intact. Sample previews without voting for a lease format.
fn draw_pq_tile(
    pixels: &mut [u32],
    stride: usize,
    buffer: &DmabufBuffer,
    rect: Rect,
) -> Result<()> {
    ensure!(!buffer.is_gpu(), "GPU tiles require a CUDA PQ canvas");
    let start = rect.y as usize * stride + rect.x as usize;
    let dst = &mut pixels[start..];
    let sw = buffer.width as usize;
    let n = sw * buffer.height as usize;
    let bar = from_bgrx(&[24, 19, 16, 255]);
    sample_tile(buffer, rect, dst, stride, bar, |format, bytes, i| {
        if format == Format::Bt2020Pq10 {
            u32::from_le_bytes(bytes.as_chunks::<4>().0[i])
        } else {
            let [b, g, r] = format.bgr(bytes, sw, n, i);
            from_bgrx(&[b, g, r, 255])
        }
    })
}

fn bitmap_tile(buffer: &DmabufBuffer, rect: Rect) -> Result<Vec<u8>> {
    let (w, h) = (rect.width as usize, rect.height as usize);
    let sw = buffer.width as usize;
    let n = sw * buffer.height as usize;
    let mut tile = vec![0; w * h * 4];
    sample_tile(
        buffer,
        rect,
        tile.as_chunks_mut::<4>().0,
        w,
        [16, 19, 24, 255],
        |format, bytes, i| {
            let [b, g, r] = format.bgr(bytes, sw, n, i);
            [r, g, b, 255]
        },
    )?;
    Ok(tile)
}

/// Aspect-fit in the source format and convert only the visible samples.
fn sample_tile<P: Copy>(
    buffer: &DmabufBuffer,
    rect: Rect,
    dst: &mut [P],
    pitch: usize,
    bar: P,
    sample: impl Fn(Format, &[u8], usize) -> P,
) -> Result<()> {
    let (w, h) = (rect.width as usize, rect.height as usize);
    let (sw, sh) = (buffer.width as usize, buffer.height as usize);
    let (left, top, fw, fh) = viewport(sw, sh, w, h);
    let columns: Vec<_> = (0..fw).map(|x| x * sw / fw).collect();
    let mut draw = |format: Format, bytes: &[u8], stride: usize| {
        for (y, row) in dst.chunks_mut(pitch).take(h).enumerate() {
            let row = &mut row[..w];
            if !(top..top + fh).contains(&y) {
                row.fill(bar);
                continue;
            }
            row[..left].fill(bar);
            row[left + fw..].fill(bar);
            let source = (y - top) * sh / fh * stride;
            for (pixel, x) in row[left..left + fw].iter_mut().zip(&columns) {
                *pixel = sample(format, bytes, source + x);
            }
        }
    };
    if let Some((format, bytes)) = buffer.preview_planes() {
        draw(format, bytes, sw);
        Ok(())
    } else {
        buffer.with_read(|guard| draw(Format::Bgra, guard.bytes(), guard.stride / 4))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbors_fade_before_the_last_expansion_steps() {
        let size = (2752, 2064);
        let focus = PAGE + 1;
        let grid = Grid::new(size, PAGE + 3, focus);
        let selected = focus - grid.first;
        let expanded = Grid::expanded(size, PAGE + 3, focus);
        assert_eq!(grid.expansion(focus, 0.).neighbor_fade, Some(0));
        let mut previous = 0;
        let mut partial = false;
        for step in 0..=120 {
            let current = grid.expansion(focus, step as f32 / 120.);
            let fade = current.neighbor_fade.unwrap();
            assert!((previous..=256).contains(&fade));
            partial |= (1..256).contains(&fade);
            previous = fade;
            for (i, r) in current.previews.iter().enumerate() {
                if i == selected {
                    assert!(r.width >= grid.previews[i].width);
                } else if fade < 256 {
                    assert!(8 * r.width >= grid.previews[i].width);
                    assert!(8 * r.height >= grid.previews[i].height);
                }
            }
        }
        assert!(partial);
        assert_eq!(previous, 256);
        assert_eq!(
            grid.expansion(focus, 1.).previews[selected],
            expanded.previews[0]
        );
    }

    #[test]
    #[ignore = "requires CUDA"]
    fn expansion_snapshots_only_neighbors_on_the_visible_page() -> Result<()> {
        let focus = PAGE + 1;
        let grid = Grid::new((800, 600), PAGE + 3, focus);
        let frame = || DmabufBuffer::from_bgrx(1024, 768, vec![42; 1024 * 768 * 4]).map(Arc::new);
        let neighbor = frame()?;
        let old = Arc::downgrade(&neighbor);
        let selected = frame()?;
        let mut frames = [Some((3, neighbor)), Some((4, selected.clone())), None];
        let mut renderer = Renderer::default();
        renderer.prepare_expansion(&grid, focus, &mut frames)?;
        assert!(old.upgrade().is_none());
        let (seq, thumb) = frames[0].as_ref().unwrap();
        assert_eq!(*seq, 3);
        assert!(thumb.is_gpu());
        let rect = grid.previews[0];
        assert_eq!((thumb.width, thumb.height), (rect.width, rect.height));
        assert!(Arc::ptr_eq(&frames[1].as_ref().unwrap().1, &selected));
        assert!(frames[2].is_none());
        Ok(())
    }

    #[test]
    fn scaled_native_tiles_match_full_conversion() -> Result<()> {
        use vvv_bridge_proto::shm::{Format, LeasePool, Mapping};
        let mut pool = LeasePool::default();
        let rect = Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 3,
        };
        for format in [Format::Bgra, Format::Nv12, Format::Nv12Avc, Format::Yuv444] {
            let bytes: Vec<u8> = (0..format.len(12, 8).unwrap())
                .map(|i| (37 * i) as u8)
                .collect();
            let fd = pool.publish(&bytes)?.unwrap();
            // SAFETY: the pool reuses this slot only after the mapping drops.
            let pixels = unsafe { Mapping::with_format(fd, 12, 8, format)? };
            let native = DmabufBuffer::from_lease(12, 8, pixels, format, None)?;
            let converted = DmabufBuffer::from_bgrx(12, 8, format.to_bgra(&bytes, 12, 8))?;
            assert_eq!(
                bitmap_tile(&native, rect)?,
                bitmap_tile(&converted, rect)?,
                "{format:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn sdr_preview_tone_maps_hdr_at_the_output_resolution() -> Result<()> {
        use vvv_bridge_proto::{
            hdr::{SDR_NITS, pq10},
            shm::{Format, LeasePool, Mapping},
        };
        let gray = |nits| pq10(nits) * 0x100401;
        let words = [
            gray(0.),
            gray(SDR_NITS),
            gray(2. * SDR_NITS),
            gray(1000.),
            pq10(0.5 * SDR_NITS),
        ];
        let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        let mut pool = LeasePool::default();
        let fd = pool.publish(&bytes)?.unwrap();
        // SAFETY: the backing stays leased while the preview is sampled.
        let pixels = unsafe { Mapping::with_format(fd, 5, 1, Format::Bt2020Pq10)? };
        let buffer = DmabufBuffer::from_lease(5, 1, pixels, Format::Bt2020Pq10, None)?;
        let tile = bitmap_tile(
            &buffer,
            Rect {
                x: 0,
                y: 0,
                width: 5,
                height: 1,
            },
        )?;
        assert_eq!(&tile[..4], &[0, 0, 0, 255]);
        assert!(tile[4] < tile[8] && tile[8] < tile[12]);
        // Half-intensity BT.2020 red gains intensity in sRGB.
        assert!(tile[16].abs_diff(235) <= 1);
        assert_eq!(&tile[17..], &[0, 0, 255]);
        assert_eq!(tile[4], Format::Bt2020Pq10.to_bgra(&bytes, 5, 1)[4]);
        Ok(())
    }

    #[test]
    fn pq_tiles_keep_highlights_and_letterboxing_through_zoom() -> Result<()> {
        use vvv_bridge_proto::shm::{LeasePool, Mapping, Preference};
        let codes = [520, 592, 769].map(|v| v * 0x100401u32);
        let bytes: Vec<_> = codes.into_iter().flat_map(u32::to_le_bytes).collect();
        let fd = LeasePool::default().publish(&bytes)?.unwrap();
        // SAFETY: the published descriptor keeps the immutable backing alive.
        let pixels = unsafe { Mapping::with_format(fd, 3, 1, Format::Bt2020Pq10)? };
        let pref = Arc::new(Preference::default());
        pref.set(Format::Nv12);
        let desktop =
            DmabufBuffer::from_lease(3, 1, pixels, Format::Bt2020Pq10, Some(pref.clone()))?;
        let zoom = Zoom {
            background: DmabufBuffer::from_bt2020_pq10(120, 80, vec![codes[0]; 120 * 80])?,
            desktop: Arc::new(desktop),
            tile: Rect {
                x: 8,
                y: 8,
                width: 60,
                height: 30,
            },
        };
        let mut pool = GridCompositor::default();
        for t in [0., 0.5, 1.] {
            let frame = zoom.frame(&mut pool, t)?;
            let pixels = frame.bt2020_pq10()?;
            let (r, _) = zoom.geometry(t);
            let row = (r.y + r.height / 2) * 120 + r.x;
            assert_eq!(
                [1, 3, 5].map(|x| pixels[(row + r.width * x / 6) as usize]),
                codes
            );
            if t == 1. {
                assert_eq!(pixels[0], from_bgrx(&[24, 19, 16, 255]));
                frame.with_read(|guard| {
                    let offset = 4 * row as usize;
                    assert_eq!(
                        guard.bytes()[offset],
                        vvv_bridge_proto::hdr::bgr(codes[0])[0]
                    );
                })?;
            }
        }
        assert_eq!(pref.get(), Format::Nv12);
        Ok(())
    }

    #[test]
    fn memory_only_updates_change_the_caption_and_keep_the_background() -> Result<()> {
        let grid = Grid::new((1280, 720), 10, 9);
        let guests: Vec<_> = (0..10)
            .map(|i| Guest {
                name: format!("guest{i}"),
                socket: Default::default(),
                shm: true,
                max_fps: 60,
                vmapple: Some(false),
                supervisor_pid: i,
            })
            .collect();
        let frames = [Some((
            7,
            Arc::new(DmabufBuffer::from_bgrx(
                16,
                9,
                [255, 255, 255, 255].repeat(16 * 9),
            )?),
        ))];
        let mut renderer = Renderer::default();
        let mut memory = [Memory::default()];
        let first = renderer
            .render(&grid, &guests, 9, &frames, &memory)?
            .unwrap();
        let bg = renderer.background.as_ref().unwrap().image.data().as_ptr();
        memory[0].ram = Some("1.1 / 3.8 GiB".into());
        memory[0].vram = Some("111 MiB / 2 GiB".into());
        let second = renderer
            .render(&grid, &guests, 9, &frames, &memory)?
            .unwrap();
        assert_eq!(
            renderer.background.as_ref().unwrap().image.data().as_ptr(),
            bg
        );
        assert!(
            renderer
                .render(&grid, &guests, 9, &frames, &memory)?
                .is_none()
        );
        let r = grid.memory_rect(0);
        let pixels = |frame: &DmabufBuffer| frame.with_read(|p| p.bytes().to_vec());
        let (a, b) = (pixels(&first)?, pixels(&second)?);
        let end = ((r.y + r.height) * 1280 * 4) as usize;
        let top = (r.y * 1280 * 4) as usize;
        assert!(a[..top] == b[..top] && a[end..] == b[end..]);
        assert!(a[top..end] != b[top..end]);
        Ok(())
    }

    #[test]
    fn strips_fit_nine_previews_including_narrow_and_portrait_views() {
        let memory = Memory {
            ram: Some("12.1 / 15.6 GiB".into()),
            vram: Some("550 MiB / 8 GiB".into()),
            host_gpu: Some("1023 MiB".into()),
            ..Default::default()
        };
        for size in [
            (640, 360),
            (1280, 720),
            (864, 1024),
            (1920, 1080),
            (3840, 2160),
        ] {
            let grid = Grid::new(size, PAGE, 0);
            let rect = grid.memory_rect(0);
            let preview = grid.previews[0];
            assert!(rect.y >= preview.y + preview.height);
            let mut image = Pixmap::new(size.0.into(), size.1.into()).unwrap();
            assert!(
                paint_memory(&mut image, rect, grid.scale, &memory, false),
                "{size:?}"
            );
            let expanded = Grid::expanded(size, PAGE, 0);
            let rect = expanded.memory_rect(0);
            for unified in [true, false] {
                let full = Memory {
                    unified,
                    accounted: Some("13.6 GiB".into()),
                    ..memory.clone()
                };
                assert!(
                    paint_memory(&mut image, rect, expanded.scale, &full, true),
                    "{size:?}"
                );
            }
        }
    }

    #[test]
    fn zoom_preserves_aspect_and_fades_to_the_letterbox_color() -> Result<()> {
        let zoom = Zoom {
            background: DmabufBuffer::from_bgrx(160, 120, [24, 39, 56, 255].repeat(160 * 120))?,
            desktop: Arc::new(DmabufBuffer::from_bgrx(
                32,
                18,
                [0, 0, 255, 255].repeat(32 * 18),
            )?),
            tile: Rect {
                x: 4,
                y: 4,
                width: 32,
                height: 32,
            },
        };
        assert_eq!(
            zoom.geometry(0.),
            (
                Rect {
                    x: 4,
                    y: 11,
                    width: 32,
                    height: 18
                },
                0
            )
        );
        assert_eq!(
            zoom.geometry(0.5),
            (
                Rect {
                    x: 2,
                    y: 13,
                    width: 96,
                    height: 54
                },
                128
            )
        );
        assert_eq!(
            zoom.geometry(1.),
            (
                Rect {
                    x: 0,
                    y: 15,
                    width: 160,
                    height: 90
                },
                256
            )
        );
        let mut pool = GridCompositor::default();
        for (t, color) in [(0., [24, 39, 56]), (0.5, [24, 29, 36]), (1., [24, 19, 16])] {
            let frame = zoom.frame(&mut pool, t)?;
            frame.with_read(|p| {
                assert_eq!(&p.bytes()[..3], &color);
                let at = p.stride * 18 + 4 * 12;
                assert_eq!(&p.bytes()[at..at + 3], &[0, 0, 255]);
            })?;
        }
        Ok(())
    }

    #[test]
    fn geometry_stays_inside_landscape_and_portrait_canvases() {
        for size in [
            (320, 200),
            (320, 4320),
            (7680, 200),
            (1024, 768),
            (864, 1024),
            (3840, 2160),
        ] {
            let mut expanded = Grid::expanded(size, 12, 10);
            assert_eq!(
                expanded.target(i32::from(size.0) / 2, i32::from(size.1) / 2),
                Some(Target::Card(10))
            );
            assert_eq!(expanded.target(5, 5), Some(Target::Outside));
            expanded.hints = Hints::Mouse;
            assert_eq!(
                expanded.target(5, i32::from(size.1) / 2),
                Some(Target::Previous)
            );
            assert_eq!(
                expanded.target(i32::from(size.0) - 5, i32::from(size.1) / 2),
                Some(Target::Next)
            );
            for count in 0..=20 {
                for focus in 0..count.max(1) {
                    let grid = Grid::new(size, count, focus);
                    let button = grid.disconnect_rect();
                    assert!(button.height >= 44 && button.x + button.width <= u32::from(size.0));
                    assert!(grid.hits_disconnect(button.x as i32, button.y as i32));
                    assert!(
                        !grid.hits_disconnect((button.x + button.width) as i32, button.y as i32)
                    );
                    assert!(grid.cards.iter().all(|r| r.y >= button.y + button.height));
                    assert_eq!(grid.cards.len(), (count - grid.first).min(PAGE));
                    for (i, r) in grid.previews.iter().enumerate() {
                        assert!(r.width > 0 && r.height > 0);
                        assert!(
                            r.x + r.width <= u32::from(size.0)
                                && r.y + r.height <= u32::from(size.1)
                        );
                        assert_eq!(grid.hit(r.x as i32, r.y as i32), Some(grid.first + i));
                        let caption = grid.memory_rect(i);
                        assert!(caption.y >= r.y + r.height);
                        assert_eq!(
                            grid.target(caption.x as i32, caption.y as i32),
                            Some(Target::Card(grid.first + i))
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "requires CUDA"]
    fn gpu_grid_keeps_tiles_separate_and_previous_frame_immutable() -> Result<()> {
        use std::sync::Mutex;
        let size = (640, 360);
        let grid = Grid::new(size, 2, 0);
        let guests: Vec<_> = ["a", "b"]
            .iter()
            .map(|s| Guest {
                name: s.to_string(),
                socket: Default::default(),
                shm: false,
                max_fps: 60,
                vmapple: Some(false),
                supervisor_pid: 5,
            })
            .collect();
        let gpu = |rgba: [u8; 4]| -> Result<Arc<DmabufBuffer>> {
            let mut frame = cuda_scanout::Frame::allocate(48, 48)?;
            frame.upload_rgba(
                Rect {
                    x: 0,
                    y: 0,
                    width: 48,
                    height: 48,
                },
                &rgba.repeat(48 * 48),
            )?;
            Ok(Arc::new(DmabufBuffer::from_fitted(Arc::new(Mutex::new(
                frame,
            )))))
        };
        let blue = Some((1, gpu([0, 0, 255, 255])?));
        let red = Some((2, gpu([255, 0, 0, 255])?));
        let mut renderer = Renderer::default();
        let memory = [Memory::default(), Memory::default()];
        let first = renderer
            .render(&grid, &guests, 0, &[blue.clone(), red.clone()], &memory)?
            .unwrap();
        let second = renderer
            .render(&grid, &guests, 0, &[red, blue], &memory)?
            .unwrap();
        let center = |frame: &DmabufBuffer, index: usize| {
            let r = grid.previews[index];
            frame.with_read(|g| {
                let start =
                    g.stride * (r.y + r.height / 2) as usize + 4 * (r.x + r.width / 2) as usize;
                g.bytes()[start..start + 3].to_vec()
            })
        };
        assert_eq!(center(&first, 0)?, [255, 0, 0]);
        assert_eq!(center(&first, 1)?, [0, 0, 255]);
        assert_eq!(center(&second, 0)?, [0, 0, 255]);
        assert_eq!(center(&second, 1)?, [255, 0, 0]);
        // A native HDR tile and an SDR DMA-BUF can share the same canvas.
        let word = 769u32 * 0x100401;
        let fd = vvv_bridge_proto::shm::LeasePool::default()
            .publish(&word.to_le_bytes())?
            .unwrap();
        // SAFETY: the descriptor retains the published immutable pixel.
        let pixels =
            unsafe { vvv_bridge_proto::shm::Mapping::with_format(fd, 1, 1, Format::Bt2020Pq10)? };
        let pq = DmabufBuffer::from_lease(1, 1, pixels, Format::Bt2020Pq10, None)?;
        renderer.set_hdr(true);
        let mixed = renderer
            .render(
                &grid,
                &guests,
                0,
                &[Some((3, Arc::new(pq))), Some((4, gpu([255, 0, 0, 255])?))],
                &memory,
            )?
            .unwrap();
        assert!(mixed.is_pq_canvas() && mixed.is_gpu());
        let bgr = vvv_bridge_proto::hdr::bgr;
        let red = bgr(from_bgrx(&[0, 0, 255, 255]));
        assert_eq!(center(&mixed, 0)?, bgr(word));
        assert_eq!(center(&mixed, 1)?, red);
        let hdr_zoom = Zoom {
            background: mixed.clone(),
            desktop: gpu([255, 0, 0, 255])?,
            tile: grid.previews[1],
        };
        let mut pool = GridCompositor::default();
        let start = hdr_zoom.frame(&mut pool, 0.)?;
        let end = hdr_zoom.frame(&mut pool, 1.)?;
        assert!(end.is_gpu() && end.is_pq_canvas());
        assert_eq!(center(&start, 0)?, bgr(word));
        assert_eq!(center(&start, 1)?, red);
        end.with_read(|p| {
            let offset = p.stride * 180 + 4 * 320;
            assert_eq!(p.bytes()[offset..offset + 3], red);
            assert_eq!(p.bytes()[..3], bgr(from_bgrx(&[24, 19, 16, 255])));
        })?;
        assert_eq!(center(&mixed, 0)?, bgr(word));
        renderer.set_hdr(false);
        let zoom = Zoom {
            background: first.clone(),
            desktop: gpu([255, 0, 0, 255])?,
            tile: grid.previews[0],
        };
        let mut pool = GridCompositor::default();
        let mid = zoom.frame(&mut pool, 0.5)?;
        let end = zoom.frame(&mut pool, 1.)?;
        let sample = |frame: &DmabufBuffer, x: usize, y: usize| {
            frame.with_read(|p| {
                let offset = p.stride * y + 4 * x;
                p.bytes()[offset..offset + 3].to_vec()
            })
        };
        let tile = grid.previews[0];
        let x = (tile.x + tile.width / 2) as usize;
        let y = (tile.y + tile.height - 1) as usize;
        // Caption text must never cover the last desktop row.
        assert_eq!(sample(&first, x, y)?, [255, 0, 0]);
        assert_eq!(sample(&second, x, y)?, [0, 0, 255]);
        assert_eq!(sample(&end, 320, 180)?, [0, 0, 255]);
        assert_eq!(sample(&end, 0, 0)?, [24, 19, 16]);
        assert_eq!(sample(&mid, 0, 0)?, [26, 19, 16]);
        assert_eq!(center(&first, 0)?, [255, 0, 0]);
        let expanded = Grid::expanded(size, 2, 0);
        let observed = renderer
            .render(
                &expanded,
                &guests,
                0,
                &[Some((5, zoom.desktop.clone()))],
                &memory[..1],
            )?
            .unwrap();
        assert!(observed.is_gpu());
        assert_eq!(sample(&observed, 320, 180)?, [0, 0, 255]);
        assert_eq!(sample(&observed, 0, 0)?, sample(&first, 0, 0)?);
        assert_eq!(sample(&observed, 0, 359)?, sample(&first, 0, 359)?);
        let strip_top = (expanded.previews[0].y + expanded.previews[0].height) as usize;
        assert_eq!(sample(&observed, 320, strip_top - 1)?, [0, 0, 255]);
        assert_eq!(sample(&observed, 320, strip_top)?, [81, 58, 36]);
        Ok(())
    }
}

#[cfg(test)]
mod bench;
