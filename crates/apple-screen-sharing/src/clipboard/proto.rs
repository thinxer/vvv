// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
//! Apple Rich Pasteboard RFB messages: client 11/21/31, server 3/20/31.

use anyhow::{Result, ensure};

use super::mime::{ClipContent, mime_for_flavor};
use super::pack::{compress, decompress, pack, unpack};

/// Apple's client limit for uncompressed pasteboard payloads (`HandleServerClipboardData`).
pub const MAX_UNCOMPRESSED: usize = 0x100_0000;

pub const STATE_PASTEBOARD_UPDATED: u16 = 2;
pub const STATE_PASTEBOARD_NEEDS_DATA: u16 = 3;

pub const AUTO_PASTEBOARD_ON: u16 = 1;
pub const AUTO_PASTEBOARD_OFF: u16 = 2;

#[derive(Debug, PartialEq, Eq)]
pub enum ViewerPasteboard {
    /// Full pasteboard data mapped to canonical MIME types.
    Data(ClipContent),
    /// Promised MIME types the viewer can supply when asked via `MiscStateChange(3)`.
    Promises(Vec<&'static str>),
}

/// Decode client msg 31 (`ClipboardSend`, `flags` = `msg[2]`).
pub fn decode_viewer_send(
    flags: u8,
    uncompressed_len: u32,
    data: &[u8],
) -> Result<ViewerPasteboard> {
    let len = uncompressed_len as usize;
    ensure!(
        len <= MAX_UNCOMPRESSED,
        "pasteboard of {len} bytes too large"
    );
    let items = unpack(&decompress(data, len)?)?;
    Ok(if flags & 1 != 0 {
        let mut types: Vec<_> = items.iter().flatten().filter_map(mime_for_flavor).collect();
        types.dedup();
        ViewerPasteboard::Promises(types)
    } else {
        ViewerPasteboard::Data(ClipContent::from_items(&items))
    })
}

/// Server msg 31 answering client msg 11 (`session` echoed from `ClipboardRequest::opaque`).
pub fn server_clipboard_data(session: u32, content: &ClipContent) -> Vec<u8> {
    let packed = pack(&content.to_items());
    let z = compress(&packed);
    let mut out = Vec::with_capacity(16 + z.len());
    out.extend_from_slice(&[31, 0, 0, 0]);
    out.extend_from_slice(&session.to_be_bytes());
    out.extend_from_slice(&(packed.len() as u32).to_be_bytes());
    out.extend_from_slice(&(z.len() as u32).to_be_bytes());
    out.extend_from_slice(&z);
    out
}

/// Server msg 20 (`MiscStateChange`).
pub fn misc_state_change(state: u16) -> Vec<u8> {
    let mut out = vec![20, 0, 0, 4, 0, 1];
    out.extend_from_slice(&state.to_be_bytes());
    out
}

/// Classic RFB msg 3 (`ServerCutText`).
pub fn server_cut_text(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + text.len());
    out.extend_from_slice(&[3, 0, 0, 0]);
    out.extend_from_slice(&(text.len() as u32).to_be_bytes());
    out.extend_from_slice(text);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::mime::{PNG, TEXT};
    use crate::clipboard::pack::Flavor;

    #[test]
    fn server_message_and_promises_round_trip() {
        let content = ClipContent(vec![
            (PNG.into(), vec![0x89, b'P', b'N', b'G']),
            (TEXT.into(), b"hello".to_vec()),
        ]);
        let m = server_clipboard_data(0x01020304, &content);
        assert_eq!(&m[..8], &[31, 0, 0, 0, 1, 2, 3, 4]);
        let ulen = u32::from_be_bytes(m[8..12].try_into().unwrap());
        let zlen = u32::from_be_bytes(m[12..16].try_into().unwrap()) as usize;
        assert_eq!(m.len(), 16 + zlen);
        assert_eq!(
            decode_viewer_send(0, ulen, &m[16..]).unwrap(),
            ViewerPasteboard::Data(content)
        );

        let promised = pack(&[vec![
            Flavor {
                uti: "public.png".into(),
                ..Default::default()
            },
            Flavor {
                uti: "public.utf8-plain-text".into(),
                ..Default::default()
            },
        ]]);
        let zp = compress(&promised);
        assert_eq!(
            decode_viewer_send(1, promised.len() as u32, &zp).unwrap(),
            ViewerPasteboard::Promises(vec![PNG, TEXT])
        );
        assert_eq!(
            misc_state_change(STATE_PASTEBOARD_UPDATED),
            [20, 0, 0, 4, 0, 1, 0, 2]
        );
        assert_eq!(
            misc_state_change(STATE_PASTEBOARD_NEEDS_DATA),
            [20, 0, 0, 4, 0, 1, 0, 3]
        );
        assert_eq!(server_cut_text(b"ab"), [3, 0, 0, 0, 0, 0, 0, 2, b'a', b'b']);
    }
}
