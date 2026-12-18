//! Standalone VNC / Apple Screen Sharing streamer connected directly to `vvv-bridge`.
mod clipboard;
mod config;
mod cursor;
mod input;
mod nvenc;
pub mod password;
mod video;
mod view;

pub use config::{DEFAULT_MEDIA_PORT, DEFAULT_VNC_LISTEN, VncConfig};

use anyhow::{Context, Result, ensure};
use apple_screen_sharing::{
    auth::StaticPassword,
    rfb::{
        self, AuthConfig, Config,
        srp::{DEFAULT_ITERATIONS, VerifierRecord},
    },
    server::{ExternalScreen, ExternalScreenFactory},
};
use std::sync::Arc;
use vvv_bridge_client::{
    Capture, GuestDisplay, InputSender, Screen, ViewerSeat, start_view_updates,
};

use vvv_mux::{DEV_PASSWORD as DEV_LOGIN_PASS, DEV_USER as DEV_LOGIN_USER};

pub fn auth(args: &VncConfig) -> Result<AuthConfig> {
    ensure!(
        (args.mux || args.dev_login) != args.srp_file.is_some(),
        "choose an SRP verifier or explicit development login"
    );
    ensure!(
        args.media_port > 0 && args.media_port <= 65533,
        "invalid media port"
    );
    Ok(match &args.srp_file {
        Some(path) => AuthConfig {
            srp: Some(VerifierRecord::load(path)?),
            dh: None,
        },
        None => {
            tracing::info!(
                user = DEV_LOGIN_USER,
                "development login enabled (Apple SRP type 36 with DH type 30 fallback)"
            );
            AuthConfig {
                srp: Some(VerifierRecord::generate(
                    DEV_LOGIN_USER,
                    DEV_LOGIN_PASS.as_bytes(),
                    DEFAULT_ITERATIONS,
                )),
                dh: Some(Arc::new(StaticPassword::new(
                    DEV_LOGIN_USER,
                    DEV_LOGIN_PASS.as_bytes(),
                ))),
            }
        }
    })
}

#[derive(Clone)]
struct Target {
    screen: Arc<Screen>,
    bridge: InputSender,
    display: Arc<GuestDisplay>,
    seat: Arc<ViewerSeat>,
    mux: Option<Arc<vvv_mux::Desktop>>,
}

type Targets = Arc<dyn Fn(rfb::SessionId) -> Target + Send + Sync>;

fn configure(
    args: &VncConfig,
    auth_cfg: AuthConfig,
    size: (u16, u16),
    targets: Targets,
) -> Result<Config> {
    let mut cfg = Config::new("vvv", size.0, size.1, auth_cfg);
    let apple_state = Arc::new(view::AppleDisplayState::default());
    let view_targets = targets.clone();
    let view_state = apple_state.clone();
    let screens: ExternalScreenFactory<video::ScanoutBuffer> = Arc::new(move |session| {
        let target = view_targets(session);
        let mut view = view::AppleView::new(session, target.screen, view_state.clone());
        view.mux = target.mux;
        Arc::new(view) as Arc<dyn ExternalScreen<video::ScanoutBuffer>>
    });
    video::configure_video_modes(
        &mut cfg,
        screens,
        args.listen,
        args.media_port,
        if args.apple_420 {
            nvenc::Chroma::Yuv420
        } else {
            nvenc::Chroma::Yuv444
        },
        args.apple_hdr,
        args.mux,
    )?;
    let cursors = targets.clone();
    let cursor_state = apple_state.clone();
    cfg.session_cursor_source = Some(Arc::new(move |session| {
        let target = cursors(session);
        Box::new(cursor::GuestCursor::new(
            session,
            target.screen,
            target.display,
            cursor_state.clone(),
        ))
    }));
    view::configure_apple_seat(&mut cfg, apple_state.clone(), targets.clone());
    clipboard::configure_apple_clipboard(&mut cfg, apple_state.clone(), targets.clone());
    cfg.display = Some(Arc::new(view::AppleDisplayControl::new(
        targets,
        apple_state,
    )));
    Ok(cfg)
}

/// The RFB frame source exists before authentication. Seed it with a blank
/// frame and start the picker only when the authenticated input sink opens.
async fn serve_mux(args: VncConfig, shutdown: impl std::future::Future<Output = ()>) -> Result<()> {
    use std::{
        collections::HashMap,
        sync::{Mutex, Weak},
    };
    ensure!(
        args.socket.is_none() && !args.shm && args.srp_file.is_none(),
        "mux uses per-guest capture settings and development login"
    );
    let mux = vvv_mux::Mux::from_workspace(args.listen, args.dev_login, args.max_fps)?;
    let auth_cfg = auth(&args)?;
    let blank = cuda_scanout::buffer::DmabufBuffer::from_bgrx(1280, 720, vec![0; 1280 * 720 * 4])?;
    let sessions = Mutex::new(HashMap::<rfb::SessionId, Weak<vvv_mux::Desktop>>::new());
    let targets: Targets = Arc::new(move |id| {
        let mut sessions = sessions.lock().unwrap();
        sessions.retain(|_, d| d.strong_count() > 0);
        let desktop = sessions
            .get(&id)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let d = Arc::new(vvv_mux::Desktop::new(mux.clone()));
                d.screen
                    .publish(blank.clone(), vvv_desktop::monotonic_now());
                sessions.insert(id, Arc::downgrade(&d));
                d
            });
        Target {
            screen: desktop.screen.clone(),
            bridge: desktop.input.clone(),
            display: desktop.display.clone(),
            seat: desktop.seat.clone(),
            mux: Some(desktop),
        }
    });
    let cfg = configure(&args, auth_cfg, (1280, 720), targets)?;
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(listen=%args.listen, "VNC mux listening");
    vvv_mux::notify_listening(listener.local_addr()?);
    rfb::serve_on(listener, Arc::new(cfg), shutdown).await
}

pub async fn serve(args: VncConfig, shutdown: impl std::future::Future<Output = ()>) -> Result<()> {
    if args.mux {
        return serve_mux(args, shutdown).await;
    }
    let socket = args
        .socket
        .as_ref()
        .context("supply --socket PATH or --mux")?;
    let auth_cfg = auth(&args)?;
    let screen = Arc::new(Screen::default());
    let input = InputSender::new();
    let seat = Arc::new(ViewerSeat::default());
    start_view_updates(&screen, &seat)?;
    let (_capture, mut capture_end) = Capture::start(
        socket.clone(),
        args.shm,
        screen.clone(),
        input.clone(),
        seat.clone(),
    )?;
    let display = Arc::new(GuestDisplay::new(
        screen.clone(),
        input.clone(),
        args.max_fps,
    ));
    let (w, h) = screen.size_or_configured();
    let target = Target {
        screen,
        bridge: input,
        display,
        seat,
        mux: None,
    };
    let cfg = configure(&args, auth_cfg, (w, h), Arc::new(move |_| target.clone()))?;
    tracing::info!(
        listen = %args.listen,
        w,
        h,
        media_port = args.media_port,
        socket = %socket.display(),
        "Apple NVENC receiver ready"
    );
    let mut outcome = Ok(());
    let stop = async {
        outcome = tokio::select! {
            _ = shutdown => Ok(()),
            result = &mut capture_end => Err(anyhow::anyhow!("capture ended: {result:?}")),
        };
    };
    rfb::serve(args.listen, Arc::new(cfg), stop).await?;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use apple_screen_sharing::rfb::{
        handshake::{SECURITY_DH, SECURITY_SRP},
        srp,
    };

    fn pad_verifier(bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; srp::N_LEN];
        out[srp::N_LEN - bytes.len()..].copy_from_slice(bytes);
        out
    }

    #[test]
    fn dev_login_uses_srp_type_36_with_dh_fallback() {
        let mut cfg = VncConfig::new("unused.sock".into());
        cfg.dev_login = true;
        let auth_cfg = auth(&cfg).unwrap();

        assert_eq!(auth_cfg.security_types(), vec![SECURITY_SRP, SECURITY_DH]);

        let rec = auth_cfg.srp.as_ref().expect("SRP verifier record");
        assert_eq!(rec.username, "user");
        assert_eq!(rec.iterations, DEFAULT_ITERATIONS);

        let dk = srp::derive_dk(b"pass", &rec.salt, rec.iterations);
        assert_eq!(
            rec.verifier,
            pad_verifier(&srp::verifier(&rec.salt, &dk).to_bytes_be())
        );

        let bad_dk = srp::derive_dk(b"wrong", &rec.salt, rec.iterations);
        assert_ne!(
            rec.verifier,
            pad_verifier(&srp::verifier(&rec.salt, &bad_dk).to_bytes_be())
        );

        let dh = auth_cfg.dh.as_ref().expect("DH fallback authenticator");
        assert!(dh.verify("user", b"pass"));
        assert!(!dh.verify("user", b"wrong"));
        assert!(!dh.verify("other", b"pass"));
    }
}
