use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use vvv_desktop::CursorImage;

pub fn image(
    w: u32,
    h: u32,
    bytes: &[u8],
    origin: (i32, i32),
    pointer: Option<(i32, i32)>,
    explicit_hotspot: Option<(u32, u32)>,
    hotspots: &mut HashMap<u64, (u16, u16)>,
) -> Option<CursorImage> {
    let (w, h) = (u16::try_from(w).ok()?, u16::try_from(h).ok()?);
    if w == 0 || h == 0 || bytes.len() != usize::from(w).checked_mul(h.into())?.checked_mul(4)? {
        return None;
    }
    let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
    for (i, pixel) in bytes.chunks_exact(4).enumerate() {
        if pixel[3] != 0 {
            let (x, y) = ((i % usize::from(w)) as u16, (i / usize::from(w)) as u16);
            left = left.min(x);
            right = right.max(x);
            top = top.min(y);
            bottom = bottom.max(y);
        }
    }
    if left > right {
        return Some(CursorImage {
            serial: 0,
            width: 1,
            height: 1,
            hotspot: (0, 0),
            pixels: vec![0],
        });
    }
    let valid_explicit = explicit_hotspot.and_then(|(hx, hy)| {
        let hx = u16::try_from(hx).ok().filter(|&hx| hx < w)?;
        let hy = u16::try_from(hy).ok().filter(|&hy| hy < h)?;
        Some((hx, hy))
    });
    let hotspot = if let Some((hx, hy)) = valid_explicit {
        left = left.min(hx);
        right = right.max(hx);
        top = top.min(hy);
        bottom = bottom.max(hy);
        (hx - left, hy - top)
    } else {
        let observed = pointer.and_then(|(x, y)| {
            [1, 2].into_iter().find_map(|scale| {
                let hx = i64::from(x) - scale * i64::from(origin.0);
                let hy = i64::from(y) - scale * i64::from(origin.1);
                ((i64::from(left)..=right.into()).contains(&hx)
                    && (i64::from(top)..=bottom.into()).contains(&hy))
                .then(|| (hx as u16 - left, hy as u16 - top))
            })
        });
        let mut plane = DefaultHasher::new();
        (w, h, bytes).hash(&mut plane);
        let key = plane.finish();
        hotspots
            .get(&key)
            .copied()
            .or_else(|| {
                let point = observed?;
                if hotspots.len() >= 256 {
                    hotspots.clear();
                }
                hotspots.insert(key, point);
                Some(point)
            })
            .unwrap_or_else(|| {
                if left >= 16 && top >= 16 {
                    ((right - left) / 2, (bottom - top) / 2)
                } else {
                    (0, 0)
                }
            })
    };
    let width = right - left + 1;
    let height = bottom - top + 1;
    let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height));
    for y in top..=bottom {
        let start = (usize::from(y) * usize::from(w) + usize::from(left)) * 4;
        for p in bytes[start..start + usize::from(width) * 4].chunks_exact(4) {
            let a = u32::from(p[3]);
            let straight = |c: u8| {
                (u32::from(c) * 255 + a / 2)
                    .checked_div(a)
                    .unwrap_or(0)
                    .min(255)
            };
            pixels.push(a << 24 | straight(p[2]) << 16 | straight(p[1]) << 8 | straight(p[0]));
        }
    }
    let mut hash = DefaultHasher::new();
    (width, height, hotspot, &pixels).hash(&mut hash);
    Some(CursorImage {
        serial: hash.finish(),
        width,
        height,
        hotspot,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_plane(w: usize, h: usize, rect: (usize, usize, usize, usize)) -> Vec<u8> {
        let mut bytes = vec![0u8; w * h * 4];
        for y in rect.1..rect.3 {
            for x in rect.0..rect.2 {
                let idx = (y * w + x) * 4;
                bytes[idx..idx + 4].copy_from_slice(&[0xff, 0x80, 0x40, 0xff]);
            }
        }
        bytes
    }

    #[test]
    fn explicit_hotspot_ignores_motion_lag_and_sets_cropped_offset() {
        let bytes = make_plane(64, 64, (8, 4, 48, 52));
        let mut hotspots = HashMap::new();
        let cursor = image(
            64,
            64,
            &bytes,
            (100, 200),
            Some((145, 240)),
            Some((24, 12)),
            &mut hotspots,
        )
        .unwrap();
        assert_eq!((cursor.width, cursor.height), (40, 48));
        assert_eq!(cursor.hotspot, (16, 8));
        assert!(hotspots.is_empty());
    }

    #[test]
    fn explicit_hotspot_outside_opaque_bounds_expands_crop() {
        let bytes = make_plane(32, 32, (10, 12, 20, 22));
        let mut hotspots = HashMap::new();
        let cursor = image(32, 32, &bytes, (0, 0), None, Some((6, 25)), &mut hotspots).unwrap();
        assert_eq!((cursor.width, cursor.height), (14, 14));
        assert_eq!(cursor.hotspot, (0, 13));
    }

    #[test]
    fn out_of_bounds_explicit_hotspot_falls_back_safely() {
        let bytes = make_plane(32, 32, (4, 6, 12, 14));
        let mut hotspots = HashMap::new();
        let cursor = image(
            32,
            32,
            &bytes,
            (50, 60),
            Some((56, 69)),
            Some((99, 99)),
            &mut hotspots,
        )
        .unwrap();
        assert_eq!(cursor.hotspot, (2, 3));
        assert_eq!(hotspots.len(), 1);
    }

    #[test]
    fn fallback_heuristic_derives_hotspot_when_explicit_is_absent() {
        let bytes = make_plane(32, 32, (4, 6, 12, 14));
        let mut hotspots = HashMap::new();
        let cursor = image(
            32,
            32,
            &bytes,
            (100, 100),
            Some((108, 111)),
            None,
            &mut hotspots,
        )
        .unwrap();
        assert_eq!(cursor.hotspot, (4, 5));
        assert_eq!(hotspots.len(), 1);
    }
}
