// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
pub mod crypt;
pub mod dh;
pub mod encode;
pub mod handshake;
pub mod media;
pub mod messages;
pub mod pixel;
pub mod pseudo;
pub mod session;
pub mod srp;

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use tokio::net::TcpListener;
use tracing::{Instrument, info, info_span, warn};

pub use crate::clipboard::SessionClipboardFactory;
pub use crate::input::InputFactory;
pub use crate::source::{CursorSourceFactory, FrameSourceFactory};
pub use handshake::AuthConfig;

pub type SessionFrameSourceFactory =
    Arc<dyn Fn(SessionId) -> Result<Box<dyn crate::source::FrameSource>> + Send + Sync>;
pub type SessionCursorSourceFactory =
    Arc<dyn Fn(SessionId) -> Box<dyn crate::source::CursorSource> + Send + Sync>;
/// Receives the connection ID, authenticated username and initial framebuffer size.
pub type SessionInputFactory =
    Arc<dyn Fn(SessionId, &str, u32, u32) -> Result<Box<dyn crate::input::InputSink>> + Send + Sync>;

pub struct Config {
    pub viewer_slot: Option<Arc<tokio::sync::Mutex<()>>>,
    pub name: String,
    pub width: u16,
    pub height: u16,
    pub auth: AuthConfig,
    pub hp: Option<Arc<dyn media::HpBackend>>,
    /// Apple in-band stream encryption (msg 18 / encoding 1103). Enabled by default.
    pub stream_encryption: bool,
    /// Creates the framebuffer source for each session.
    pub frame_source: FrameSourceFactory,
    /// Optional per-session framebuffer source factory (overrides `frame_source`).
    pub session_frame_source: Option<SessionFrameSourceFactory>,
    pub cursor_source: CursorSourceFactory,
    /// Optional per-session cursor source factory (overrides `cursor_source`).
    pub session_cursor_source: Option<SessionCursorSourceFactory>,
    pub display: Option<Arc<dyn DisplayControl>>,
    /// Injects viewer input. `None` logs it only.
    pub input: Option<InputFactory>,
    /// Optional per-session input factory (overrides `input`).
    pub session_input: Option<SessionInputFactory>,
    /// Optional per-session Rich Pasteboard + `CutText` backend.
    pub session_clipboard: Option<SessionClipboardFactory>,
}

/// Identifies one viewer connection; backends use it to own and release shared resources.
pub type SessionId = u64;

/// Applied result of a client display request (msg 29).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppliedDisplay {
    pub pixels: (u16, u16),
    pub points: (u16, u16),
    pub scale: f64,
}

/// Manages display changes owned by authenticated sessions.
pub trait DisplayControl: Send + Sync {
    /// Called after authentication with session teardown already armed.
    fn session_started(&self, _session: SessionId) -> Result<()> {
        Ok(())
    }
    /// Returns `None` when another session already owns the output's mode.
    fn configure(
        &self,
        session: SessionId,
        request: &crate::display::apple::DisplayRequest,
    ) -> Result<Option<AppliedDisplay>>;
    /// Follows the negotiated encoder, including fallback to standard RFB.
    fn set_hdr(&self, _session: SessionId, _enabled: bool) {}
    /// Releases this session's display changes, even if session startup failed.
    fn restore(&self, session: SessionId) -> Result<()>;
}

impl Config {
    pub fn new(name: impl Into<String>, width: u16, height: u16, auth: AuthConfig) -> Self {
        Self {
            viewer_slot: None,
            name: name.into(),
            width,
            height,
            auth,
            hp: None,
            stream_encryption: true,
            display: None,
            input: None,
            session_input: None,
            session_clipboard: None,
            frame_source: Arc::new(move || {
                Ok(Box::new(crate::source::BlankFrame::new(width, height))
                    as Box<dyn crate::source::FrameSource>)
            }),
            session_frame_source: None,
            cursor_source: Arc::new(|| Box::new(crate::source::TestCursor::default())),
            session_cursor_source: None,
        }
    }

    /// Client message types for the ServerInit bitmap: only ones we parse and act on.
    /// HP (28/29) is left out when the backend is busy with another viewer.
    pub fn server_cmds(&self, peer: std::net::IpAddr) -> Vec<u8> {
        let mut cmds = handshake::BASE_CLIENT_MESSAGES.to_vec();
        if self.input.is_some() || self.session_input.is_some() {
            cmds.push(handshake::MSG_ENCRYPTED_EVENT);
            cmds.push(handshake::MSG_EVENT_MESSAGE2);
            cmds.push(handshake::MSG_HID_REPORT);
        }
        if self.stream_encryption {
            cmds.push(handshake::MSG_SET_ENCRYPTION);
        }
        if self.hp.as_ref().is_some_and(|hp| hp.available(peer)) {
            cmds.push(handshake::MSG_MEDIA_STREAM_CONFIG);
            cmds.push(handshake::MSG_SET_DISPLAY_CONFIG);
        }
        if self.session_clipboard.is_some() {
            cmds.push(handshake::MSG_CLIPBOARD_REQUEST);
            cmds.push(handshake::MSG_AUTO_PASTEBOARD);
            cmds.push(handshake::MSG_CLIPBOARD_SEND);
        }
        cmds.sort_unstable();
        cmds.dedup();
        cmds
    }
}

/// Accepts viewers until `shutdown` resolves, then ends every session (running each
/// session's teardown: input release, HP stop, output restore) before returning.
pub async fn serve(
    listen: SocketAddr,
    cfg: Arc<Config>,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    let listener = TcpListener::bind(listen).await?;
    info!(%listen, "listening");
    serve_on(listener, cfg, shutdown).await
}

pub async fn serve_on(
    listener: TcpListener,
    cfg: Arc<Config>,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    let mut sessions = tokio::task::JoinSet::new();
    let (stop, _) = tokio::sync::watch::channel(());
    let mut next_id: SessionId = 1;
    tokio::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            a = listener.accept() => a,
            _ = &mut shutdown => break,
            Some(_) = sessions.join_next(), if !sessions.is_empty() => continue,
        };
        let (stream, peer) = match accepted {
            Ok(c) => c,
            Err(e) => {
                warn!("accept failed: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let id = next_id;
        next_id += 1;
        let cfg = cfg.clone();
        let mut stopped = stop.subscribe();
        // A panic ends only this task; Session's Drop still restores shared state.
        sessions.spawn(
            async move {
                info!("connection accepted");
                match session::run_until(stream, cfg, id, stopped.changed()).await {
                    Ok(()) => info!("connection closed"),
                    Err(e) => warn!("connection ended: {e:#}"),
                }
            }
            .instrument(info_span!("conn", %peer, session = id)),
        );
    }
    info!(sessions = sessions.len(), "shutting down");
    drop(listener);
    let _ = stop.send(());
    // A stalled writer must not hold up streamer shutdown.
    if tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while sessions.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        sessions.shutdown().await;
    }
    info!("shutdown complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoHp;
    impl media::HpBackend for NoHp {
        fn ports(&self) -> media::MediaPorts {
            media::MediaPorts::default()
        }
        fn configure(
            &self,
            _: SessionId,
            _: SocketAddr,
            _: SocketAddr,
            _: media::MediaStreamConfig,
            _: bool,
        ) -> Result<Option<media::MediaAnswer>> {
            anyhow::bail!("stub")
        }
    }

    #[test]
    fn bitmap_only_advertises_configured_features() {
        let mut cfg = Config::new("t", 10, 10, AuthConfig::default());
        assert_eq!(
            cfg.server_cmds(std::net::Ipv4Addr::LOCALHOST.into()),
            [0, 2, 3, 4, 5, 6, 9, 18, 33]
        );
        cfg.stream_encryption = false;
        assert_eq!(
            cfg.server_cmds(std::net::Ipv4Addr::LOCALHOST.into()),
            [0, 2, 3, 4, 5, 6, 9, 33]
        );
        cfg.hp = Some(Arc::new(NoHp));
        cfg.input = Some(Arc::new(|_, _| anyhow::bail!("unused test input factory")));
        cfg.stream_encryption = true;
        assert_eq!(
            cfg.server_cmds(std::net::Ipv4Addr::LOCALHOST.into()),
            [0, 2, 3, 4, 5, 6, 9, 16, 18, 23, 28, 29, 33, 38]
        );
    }
}
