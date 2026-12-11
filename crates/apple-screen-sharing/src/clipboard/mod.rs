// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
//! Async per-session clipboard contract for Apple Rich Pasteboard (`11/20/21/31`) and RFB `CutText` (`3/6`).

pub mod mime;
pub mod pack;
pub mod proto;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub use mime::ClipContent;

use crate::rfb::SessionId;

/// Events pushed asynchronously from the host/guest clipboard backend into an active RFB session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerClipboardEvent {
    /// Server/guest clipboard formats changed (empty slice = clipboard cleared).
    Updated { offered_mimes: Vec<&'static str> },
    /// Guest application pasted a promised format; session must send `MiscStateChange(3)` so the
    /// macOS viewer uploads full `ClipboardSend` data.
    NeedsViewerData,
    /// Server/guest clipboard payload answering a viewer `ClipboardRequest(opaque)` (`Some(opaque)`)
    /// or a classic `ServerCutText` prefetch (`None`).
    Reply {
        opaque: Option<u32>,
        content: ClipContent,
    },
}

/// Non-blocking per-viewer clipboard session driven inside `rfb::session`.
pub trait ClipboardSession: Send {
    /// Drain the next queued event, if any.
    fn poll_event(&mut self) -> Option<ServerClipboardEvent>;

    /// Resolve `true` when at least one event is ready for [`Self::poll_event`], or `false` if closed.
    fn wait_ready(&mut self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>>;

    /// Viewer sent `ClipboardSend` with promised MIME types (`flags & 1 != 0`).
    fn set_viewer_promises(&mut self, mimes: Vec<&'static str>);

    /// Viewer sent full pasteboard data (`ClipboardSend` with `flags & 1 == 0`, or `ClientCutText`).
    fn set_viewer_data(&mut self, content: ClipContent);

    /// Request current server/guest clipboard payloads for `mimes`, tagged with `opaque`.
    fn request_server_data(&mut self, opaque: Option<u32>, mimes: &[&'static str]);
}

pub type SessionClipboardFactory =
    Arc<dyn Fn(SessionId) -> Box<dyn ClipboardSession> + Send + Sync>;
