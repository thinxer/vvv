//! Apple Rich Pasteboard (`11/20/21/31`) and `CutText` (`3/6`) adapter backed by `vvv-bridge`.
use crate::view::AppleDisplayState;
use apple_screen_sharing::{
    clipboard::{
        ClipContent, ClipboardSession, ServerClipboardEvent,
        mime::{JPEG, PNG, TEXT, TIFF},
    },
    rfb::Config,
};
use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::Arc,
};
use tokio::sync::mpsc;
use vvv_bridge_client::{ClipboardEvent, ClipboardFormat, ViewerSeat};

fn format_for_mime(mime: &str) -> Option<ClipboardFormat> {
    match mime {
        TEXT => Some(ClipboardFormat::Utf8Text),
        PNG => Some(ClipboardFormat::ImagePng),
        TIFF => Some(ClipboardFormat::ImageTiff),
        JPEG => Some(ClipboardFormat::ImageJpeg),
        _ => None,
    }
}

fn mime_for_format(format: ClipboardFormat) -> Option<&'static str> {
    match format {
        ClipboardFormat::Utf8Text => Some(TEXT),
        ClipboardFormat::ImagePng => Some(PNG),
        ClipboardFormat::ImageTiff => Some(TIFF),
        ClipboardFormat::ImageJpeg => Some(JPEG),
        ClipboardFormat::ImageBmp => None,
    }
}

fn mimes_from_mask(mask: u8) -> Vec<&'static str> {
    let mut out = Vec::new();
    for fmt in [
        ClipboardFormat::ImagePng,
        ClipboardFormat::ImageJpeg,
        ClipboardFormat::ImageTiff,
        ClipboardFormat::Utf8Text,
    ] {
        if (mask & fmt.bit()) != 0
            && let Some(m) = mime_for_format(fmt)
        {
            out.push(m);
        }
    }
    out
}

struct PendingFetchBatch {
    opaque: Option<u32>,
    pending_reqs: Vec<(u32, ClipboardFormat)>,
    collected: Vec<(String, Vec<u8>)>,
}

struct AppleClipboardSession {
    seat: Arc<ViewerSeat>,
    viewer_id: Option<u64>,
    bridge_rx: Option<mpsc::UnboundedReceiver<ClipboardEvent>>,
    ready_queue: VecDeque<ServerClipboardEvent>,
    viewer_promised_mask: u8,
    viewer_cached: ClipContent,
    needs_data_sent: bool,
    waiting_guest_reqs: Vec<(u32, ClipboardFormat)>,
    next_req_id: u32,
    pending_batches: VecDeque<PendingFetchBatch>,
}

impl AppleClipboardSession {
    fn new(seat: Arc<ViewerSeat>, viewer_id: Option<u64>) -> Self {
        let bridge_rx = viewer_id.map(|id| seat.clipboard.subscribe(id));
        let mut s = Self {
            seat,
            viewer_id,
            bridge_rx,
            ready_queue: VecDeque::new(),
            viewer_promised_mask: 0,
            viewer_cached: ClipContent::default(),
            needs_data_sent: false,
            waiting_guest_reqs: Vec::new(),
            next_req_id: 0,
            pending_batches: VecDeque::new(),
        };
        s.drain_bridge_nonblocking();
        s
    }

    fn cancel_waiting_guest_reqs(&mut self) {
        let Some(vid) = self.viewer_id else {
            self.waiting_guest_reqs.clear();
            return;
        };
        for (req_id, _) in std::mem::take(&mut self.waiting_guest_reqs) {
            self.seat.clipboard.send_data(vid, req_id, None, &[]);
        }
    }

    fn process_bridge_event(&mut self, ev: ClipboardEvent) {
        let Some(vid) = self.viewer_id else {
            return;
        };
        match ev {
            ClipboardEvent::Detached => {
                self.waiting_guest_reqs.clear();
                for batch in self.pending_batches.drain(..) {
                    self.ready_queue.push_back(ServerClipboardEvent::Reply {
                        opaque: batch.opaque,
                        content: ClipContent::default(),
                    });
                }
                self.process_bridge_event(ClipboardEvent::Grab { formats_mask: 0 });
            }
            ClipboardEvent::Grab { formats_mask } => {
                self.viewer_promised_mask = 0;
                self.viewer_cached = ClipContent::default();
                self.needs_data_sent = false;
                self.cancel_waiting_guest_reqs();
                self.ready_queue.push_back(ServerClipboardEvent::Updated {
                    offered_mimes: mimes_from_mask(formats_mask),
                });
            }
            ClipboardEvent::Request { request_id, format } => {
                if let Some(mime) = mime_for_format(format)
                    && let Some(bytes) = self.viewer_cached.get(mime)
                {
                    self.seat
                        .clipboard
                        .send_data(vid, request_id, Some(format), bytes);
                    return;
                }
                if (self.viewer_promised_mask & format.bit()) != 0 {
                    self.waiting_guest_reqs.push((request_id, format));
                    if !self.needs_data_sent {
                        self.needs_data_sent = true;
                        self.ready_queue
                            .push_back(ServerClipboardEvent::NeedsViewerData);
                    }
                } else {
                    self.seat.clipboard.send_data(vid, request_id, None, &[]);
                }
            }
            ClipboardEvent::Data {
                request_id,
                format,
                data,
            } => {
                let Some(b_idx) = self.pending_batches.iter().position(|b| {
                    b.pending_reqs
                        .iter()
                        .any(|(rid, _)| *rid == request_id)
                }) else {
                    return;
                };
                let batch = &mut self.pending_batches[b_idx];
                batch.pending_reqs.retain(|(rid, _)| *rid != request_id);
                if let Some(fmt) = format
                    && let Some(mime) = mime_for_format(fmt)
                {
                    batch.collected.push((mime.to_owned(), data));
                }
                if batch.pending_reqs.is_empty() {
                    let done = self.pending_batches.remove(b_idx).unwrap();
                    self.ready_queue.push_back(ServerClipboardEvent::Reply {
                        opaque: done.opaque,
                        content: ClipContent(done.collected),
                    });
                }
            }
        }
    }

    fn drain_bridge_nonblocking(&mut self) {
        loop {
            let next = match self.bridge_rx.as_mut() {
                Some(rx) => rx.try_recv().ok(),
                None => None,
            };
            match next {
                Some(ev) => self.process_bridge_event(ev),
                None => break,
            }
        }
    }
}

impl ClipboardSession for AppleClipboardSession {
    fn poll_event(&mut self) -> Option<ServerClipboardEvent> {
        self.drain_bridge_nonblocking();
        self.ready_queue.pop_front()
    }

    fn wait_ready(&mut self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            self.drain_bridge_nonblocking();
            if !self.ready_queue.is_empty() {
                return true;
            }
            loop {
                let Some(rx) = self.bridge_rx.as_mut() else {
                    return false;
                };
                match rx.recv().await {
                    Some(ev) => {
                        self.process_bridge_event(ev);
                        if !self.ready_queue.is_empty() {
                            return true;
                        }
                    }
                    None => {
                        self.bridge_rx = None;
                        return false;
                    }
                }
            }
        })
    }

    fn set_viewer_promises(&mut self, mimes: Vec<&'static str>) {
        let Some(vid) = self.viewer_id else {
            return;
        };
        self.cancel_waiting_guest_reqs();
        self.viewer_cached = ClipContent::default();
        self.needs_data_sent = false;
        let mask = mimes
            .into_iter()
            .filter_map(format_for_mime)
            .fold(0u8, |acc, f| acc | f.bit());
        self.viewer_promised_mask = mask;
        self.seat.clipboard.grab(vid, mask);
    }

    fn set_viewer_data(&mut self, content: ClipContent) {
        let Some(vid) = self.viewer_id else {
            return;
        };
        let mask = content
            .0
            .iter()
            .filter_map(|(m, _)| format_for_mime(m))
            .fold(0u8, |acc, f| acc | f.bit());

        // Fulfill any pending guest paste requests that triggered `NeedsViewerData`.
        let waiting = std::mem::take(&mut self.waiting_guest_reqs);
        let had_waiting = !waiting.is_empty();
        for (req_id, fmt) in waiting {
            if let Some(mime) = mime_for_format(fmt)
                && let Some(bytes) = content.get(mime)
            {
                self.seat
                    .clipboard
                    .send_data(vid, req_id, Some(fmt), bytes);
            } else {
                self.seat.clipboard.send_data(vid, req_id, None, &[]);
            }
        }

        self.viewer_cached = content;
        self.needs_data_sent = false;
        // Only send a fresh grab if this wasn't simply fulfilling an already-grabbed promise set.
        if !had_waiting || mask != self.viewer_promised_mask {
            self.viewer_promised_mask = mask;
            self.seat.clipboard.grab(vid, mask);
        }
    }

    fn request_server_data(&mut self, opaque: Option<u32>, mimes: &[&'static str]) {
        let Some(vid) = self.viewer_id else {
            self.ready_queue.push_back(ServerClipboardEvent::Reply {
                opaque,
                content: ClipContent::default(),
            });
            return;
        };
        let mut formats = Vec::new();
        for &m in mimes {
            if let Some(fmt) = format_for_mime(m)
                && !formats.contains(&fmt)
            {
                formats.push(fmt);
            }
        }
        let mut pending_reqs = Vec::new();
        for fmt in formats {
            self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
            let rid = self.next_req_id;
            if self.seat.clipboard.request(vid, rid, fmt) {
                pending_reqs.push((rid, fmt));
            }
        }
        if pending_reqs.is_empty() {
            self.ready_queue.push_back(ServerClipboardEvent::Reply {
                opaque,
                content: ClipContent::default(),
            });
        } else {
            self.pending_batches.push_back(PendingFetchBatch {
                opaque,
                pending_reqs,
                collected: Vec::new(),
            });
        }
    }
}

pub fn configure_apple_clipboard(
    cfg: &mut Config,
    state: Arc<AppleDisplayState>,
    targets: crate::Targets,
) {
    cfg.session_clipboard = Some(Arc::new(move |session| {
        let viewer_id = state.viewer(session).map(|v| v.id());
        Box::new(AppleClipboardSession::new(targets(session).seat, viewer_id))
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use vvv_bridge_client::InputSender;
    use vvv_bridge_proto::protocol::{
        TAG_VIEWER_CLIPBOARD_DATA, TAG_VIEWER_CLIPBOARD_GRAB, TAG_VIEWER_CLIPBOARD_REQUEST,
        decode_u32, decode_u64, read_frame,
    };

    #[tokio::test]
    async fn rich_pasteboard_promises_and_multiformat_guest_reply() {
        let seat = Arc::new(ViewerSeat::default());
        let (tx_sock, rx_sock) = UnixStream::pair().unwrap();
        let sender = InputSender::new();
        sender.attach(tx_sock);
        seat.clipboard.attach(sender);
        let viewer = seat.join("Apple", || {}, |_| {});
        let vid = viewer.id();

        let mut clip = AppleClipboardSession::new(seat.clone(), Some(vid));

        // 1. Viewer sends promises -> bridge sees Grab(UTF8 | PNG).
        clip.set_viewer_promises(vec![PNG, TEXT]);
        let (tag, _, p, _) = read_frame(rx_sock.as_fd()).unwrap().unwrap();
        assert_eq!(tag, TAG_VIEWER_CLIPBOARD_GRAB);
        assert_eq!(decode_u64(&p[0..8]), vid);
        assert_eq!(
            p[8],
            ClipboardFormat::Utf8Text.bit() | ClipboardFormat::ImagePng.bit()
        );

        // Guest requests PNG -> session emits NeedsViewerData -> viewer pushes full Data -> bridge gets PNG!
        seat.clipboard.dispatch(
            vid,
            ClipboardEvent::Request {
                request_id: 55,
                format: ClipboardFormat::ImagePng,
            },
        );
        assert_eq!(clip.poll_event(), Some(ServerClipboardEvent::NeedsViewerData));

        let png_bytes = vec![0x89, b'P', b'N', b'G', 1, 2];
        clip.set_viewer_data(ClipContent(vec![
            (PNG.into(), png_bytes.clone()),
            (TEXT.into(), b"caption".to_vec()),
        ]));
        let (tag, _, p, _) = read_frame(rx_sock.as_fd()).unwrap().unwrap();
        assert_eq!(tag, TAG_VIEWER_CLIPBOARD_DATA);
        assert_eq!(decode_u64(&p[0..8]), vid);
        assert_eq!(decode_u32(&p[8..12]), 55);
        assert_eq!(p[12], ClipboardFormat::ImagePng as u8);
        assert_eq!(&p[13..], png_bytes.as_slice());

        // 2. Guest grabs UTF8 | PNG -> viewer requests server data (opaque=99) -> collects both flavors!
        seat.clipboard.dispatch(
            vid,
            ClipboardEvent::Grab {
                formats_mask: ClipboardFormat::Utf8Text.bit() | ClipboardFormat::ImagePng.bit(),
            },
        );
        assert_eq!(
            clip.poll_event(),
            Some(ServerClipboardEvent::Updated {
                offered_mimes: vec![PNG, TEXT],
            })
        );

        clip.request_server_data(Some(99), &[PNG, TEXT]);
        let (tag1, _, p1, _) = read_frame(rx_sock.as_fd()).unwrap().unwrap();
        let (tag2, _, p2, _) = read_frame(rx_sock.as_fd()).unwrap().unwrap();
        assert_eq!((tag1, tag2), (TAG_VIEWER_CLIPBOARD_REQUEST, TAG_VIEWER_CLIPBOARD_REQUEST));
        let req1 = decode_u32(&p1[8..12]);
        let req2 = decode_u32(&p2[8..12]);
        assert_eq!(p1[12], ClipboardFormat::ImagePng as u8);
        assert_eq!(p2[12], ClipboardFormat::Utf8Text as u8);

        seat.clipboard.dispatch(
            vid,
            ClipboardEvent::Data {
                request_id: req1,
                format: Some(ClipboardFormat::ImagePng),
                data: vec![0x89, b'P', b'N', b'G'],
            },
        );
        assert_eq!(clip.poll_event(), None);
        seat.clipboard.dispatch(
            vid,
            ClipboardEvent::Data {
                request_id: req2,
                format: Some(ClipboardFormat::Utf8Text),
                data: b"guest text".to_vec(),
            },
        );
        let Some(ServerClipboardEvent::Reply {
            opaque: Some(99),
            content,
        }) = clip.poll_event()
        else {
            panic!("expected multi-format Reply");
        };
        assert_eq!(content.get(PNG), Some(&[0x89, b'P', b'N', b'G'][..]));
        assert_eq!(content.as_text().as_deref(), Some("guest text"));
    }
}

