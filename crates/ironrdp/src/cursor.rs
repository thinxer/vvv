//! Convert a canonical `vvv_desktop::CursorImage` into a 32x32 RDP `ColorPointer`.
use rdp_server::{ColorPointer, DisplayUpdate};
use vvv_desktop::CursorImage;

/// Converts a canonical cropped straight-alpha `CursorImage` (0xAARRGGBB) into a 32x32
/// bottom-up BGR `ColorPointer` (or `HidePointer` when empty/transparent).
pub(crate) fn to_display_update(image: Option<&CursorImage>) -> DisplayUpdate {
    let Some(img) = image else {
        return DisplayUpdate::HidePointer;
    };
    if img.serial == 0
        || img.width == 0
        || img.height == 0
        || img.pixels.len() != usize::from(img.width) * usize::from(img.height)
    {
        return DisplayUpdate::HidePointer;
    }

    let width = u32::from(img.width);
    let height = u32::from(img.height);
    let extent = width.max(height).max(32);
    let cw = (width * 32).div_ceil(extent);
    let ch = (height * 32).div_ceil(extent);
    let mut xor_mask = vec![0u8; 32 * 32 * 3];
    let mut and_mask = vec![0xffu8; 32 * 4];
    let mut opaque = false;

    for y in 0..ch {
        for x in 0..cw {
            let sx = x * width / cw;
            let sy = y * height / ch;
            let argb = img.pixels[sy as usize * width as usize + sx as usize];
            if (argb >> 24) < 64 {
                continue;
            }
            opaque = true;
            let pos = ((31 - y) * 32 + x) as usize;
            // RDP ColorPointer XOR mask is 24-bit BGR bottom-up.
            xor_mask[pos * 3] = (argb & 0xff) as u8;
            xor_mask[pos * 3 + 1] = ((argb >> 8) & 0xff) as u8;
            xor_mask[pos * 3 + 2] = ((argb >> 16) & 0xff) as u8;
            and_mask[pos / 8] &= !(0x80 >> (pos % 8));
        }
    }
    if !opaque {
        return DisplayUpdate::HidePointer;
    }
    let hot_x = ((u32::from(img.hotspot.0).min(width - 1) * cw) / width).min(31) as u16;
    let hot_y = ((u32::from(img.hotspot.1).min(height - 1) * ch) / height).min(31) as u16;
    DisplayUpdate::ColorPointer(ColorPointer {
        cache_index: 0,
        width: 32,
        height: 32,
        hot_x,
        hot_y,
        and_mask,
        xor_mask,
    })
}

pub(crate) fn same_pointer(a: &DisplayUpdate, b: &DisplayUpdate) -> bool {
    match (a, b) {
        (DisplayUpdate::HidePointer, DisplayUpdate::HidePointer) => true,
        (DisplayUpdate::ColorPointer(old), DisplayUpdate::ColorPointer(new)) => {
            old.hot_x == new.hot_x
                && old.hot_y == new.hot_y
                && old.xor_mask == new.xor_mask
                && old.and_mask == new.and_mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_empty_or_faint_cursor_and_scales_opaque_glyph_with_hotspot() {
        assert!(matches!(to_display_update(None), DisplayUpdate::HidePointer));

        let faint = CursorImage {
            serial: 1,
            width: 16,
            height: 16,
            hotspot: (0, 0),
            pixels: vec![0x3f_11_22_33; 16 * 16],
        };
        assert!(matches!(
            to_display_update(Some(&faint)),
            DisplayUpdate::HidePointer
        ));

        // 64x64 opaque glyph with hotspot (16, 32) -> scaled 2:1 to 32x32 with hotspot (8, 16).
        let glyph = CursorImage {
            serial: 2,
            width: 64,
            height: 64,
            hotspot: (16, 32),
            pixels: vec![0xff_33_22_11; 64 * 64],
        };
        let update = to_display_update(Some(&glyph));
        let DisplayUpdate::ColorPointer(cp) = &update else {
            panic!("expected ColorPointer, got {update:?}");
        };
        assert_eq!((cp.width, cp.height), (32, 32));
        assert_eq!((cp.hot_x, cp.hot_y), (8, 16));
        assert_eq!(cp.xor_mask[31 * 32 * 3..31 * 32 * 3 + 3], [0x11, 0x22, 0x33]);
        assert_eq!(cp.and_mask[31 * 4], 0x00);

        // Changing hotspot is NOT treated as identical.
        let mut shifted = glyph;
        shifted.hotspot = (20, 32);
        let update2 = to_display_update(Some(&shifted));
        assert!(!same_pointer(&update, &update2));
    }
}
