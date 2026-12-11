// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
//! Apple `NSPasteboard` UTIs <-> canonical MIME types.

use super::pack::{Flavor, Item};

pub const TEXT: &str = "text/plain;charset=utf-8";
pub const HTML: &str = "text/html";
pub const RTF: &str = "text/rtf";
pub const PNG: &str = "image/png";
pub const JPEG: &str = "image/jpeg";
pub const TIFF: &str = "image/tiff";

const UTI_MIME_TAG: &str = "public.mime-type";

/// `(UTI, canonical MIME, extra MIME aliases)`. Order matches macOS flavor preference.
const TABLE: &[(&str, &str, &[&str])] = &[
    ("public.rtf", RTF, &["application/rtf"]),
    ("public.html", HTML, &[]),
    ("public.png", PNG, &[]),
    ("public.jpeg", JPEG, &[]),
    ("public.tiff", TIFF, &[]),
    (
        "public.utf8-plain-text",
        TEXT,
        &["UTF8_STRING", "text/plain"],
    ),
];

/// Clipboard content as canonical MIME type -> bytes, in preference order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipContent(pub Vec<(String, Vec<u8>)>);

impl ClipContent {
    pub fn text(text: &str) -> Self {
        Self(vec![(TEXT.into(), text.as_bytes().to_vec())])
    }

    pub fn get(&self, mime: &str) -> Option<&[u8]> {
        self.0
            .iter()
            .find(|(m, _)| m == mime)
            .map(|(_, d)| d.as_slice())
    }

    pub fn as_text(&self) -> Option<String> {
        self.get(TEXT)
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Sizes per MIME type; safe to log (no payload bytes).
    pub fn summary(&self) -> Vec<(String, usize)> {
        self.0.iter().map(|(m, d)| (m.clone(), d.len())).collect()
    }

    /// Extract the first pasteboard item mapped to canonical MIME types.
    pub fn from_items(items: &[Item]) -> Self {
        let Some(item) = items.first() else {
            return Self::default();
        };
        let mut out = Vec::new();
        for &(uti, mime, _) in TABLE {
            if let Some(f) = item
                .iter()
                .find(|f| f.uti == uti || (f.uti.is_empty() && f.tag(UTI_MIME_TAG) == Some(mime)))
            {
                out.push((mime.to_string(), f.data.clone()));
            }
        }
        if !out.iter().any(|(m, _)| m == TEXT)
            && let Some(f) = item.iter().find(|f| f.uti == "public.utf16-plain-text")
        {
            out.push((TEXT.into(), utf16le_to_utf8(&f.data).into_bytes()));
        }
        Self(out)
    }

    pub fn to_items(&self) -> Vec<Item> {
        let item: Item = TABLE
            .iter()
            .filter_map(|&(uti, mime, _)| {
                self.get(mime).map(|d| Flavor {
                    uti: uti.into(),
                    flags: 0,
                    tags: vec![(UTI_MIME_TAG.into(), mime.into())],
                    data: d.to_vec(),
                })
            })
            .collect();
        if item.is_empty() { vec![] } else { vec![item] }
    }
}

pub fn mime_for_uti(uti: &str) -> Option<&'static str> {
    TABLE.iter().find(|(u, _, _)| *u == uti).map(|(_, m, _)| *m)
}

pub fn mime_for_flavor(f: &Flavor) -> Option<&'static str> {
    if !f.uti.is_empty() {
        if f.uti == "public.utf16-plain-text" {
            return Some(TEXT);
        }
        if let Some(m) = mime_for_uti(&f.uti) {
            return Some(m);
        }
    }
    f.tag(UTI_MIME_TAG).and_then(canonical)
}

pub fn canonical(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    TABLE
        .iter()
        .find(|(_, m, extra)| lower == *m || extra.iter().any(|e| e.eq_ignore_ascii_case(name)))
        .map(|(_, m, _)| *m)
        .or_else(|| (lower == "text/plain;charset=utf8").then_some(TEXT))
}

fn utf16le_to_utf8(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let s = String::from_utf16_lossy(&units);
    s.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_png_and_text_flavors() {
        let item = vec![
            Flavor {
                uti: "public.png".into(),
                data: vec![0x89, b'P', b'N', b'G'],
                ..Default::default()
            },
            Flavor {
                uti: "public.utf8-plain-text".into(),
                data: b"hello".to_vec(),
                ..Default::default()
            },
        ];
        let c = ClipContent::from_items(&[item]);
        assert_eq!(c.get(PNG), Some(&[0x89, b'P', b'N', b'G'][..]));
        assert_eq!(c.as_text().as_deref(), Some("hello"));
        let back = c.to_items();
        assert_eq!(back[0].len(), 2);
    }
}
