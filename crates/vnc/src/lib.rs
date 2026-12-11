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

use anyhow::{Result, ensure};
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
    Capture, GuestDisplay, InputDevice, InputSender, Screen, ViewerSeat, VirtioInput,
    start_view_updates,
};

const DEV_LOGIN_USER: &str = "user";
const DEV_LOGIN_PASS: &str = "pass";

pub fn auth(args: &VncConfig) -> Result<AuthConfig> {
    ensure!(
        args.dev_login != args.srp_file.is_some(),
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
                password = DEV_LOGIN_PASS,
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

#[allow(clippy::too_many_arguments)]
fn configure(
    args: &VncConfig,
    auth_cfg: AuthConfig,
    screen: Arc<Screen>,
    bridge: InputSender,
    display: Arc<GuestDisplay>,
    keyboard: Arc<VirtioInput>,
    tablet: Arc<VirtioInput>,
    touch: Arc<VirtioInput>,
    seat: Arc<ViewerSeat>,
) -> Result<Config> {
    let (w, h) = screen.size_or_configured();
    let mut cfg = Config::new("vvv", w, h, auth_cfg);
    let apple_state = Arc::new(view::AppleDisplayState::default());
    let view_screen = screen.clone();
    let view_state = apple_state.clone();
    let screens: ExternalScreenFactory<video::ScanoutBuffer> = Arc::new(move |session| {
        Arc::new(view::AppleView::new(
            session,
            view_screen.clone(),
            view_state.clone(),
        )) as Arc<dyn ExternalScreen<video::ScanoutBuffer>>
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
        Some(screen.audio.clone()),
    )?;
    let cursors = screen.clone();
    let cursor_display = display.clone();
    let cursor_state = apple_state.clone();
    cfg.session_cursor_source = Some(Arc::new(move |session| {
        Box::new(cursor::GuestCursor::new(
            session,
            cursors.clone(),
            cursor_display.clone(),
            cursor_state.clone(),
        ))
    }));
    let input_screen = screen;
    let input_bridge = bridge;
    let input_keyboard = keyboard;
    let input_tablet = tablet;
    let input_touch = touch;
    cfg.input = Some(Arc::new(move |w, h| {
        Ok(Box::new(input::GuestInput::new(
            input_screen.clone(),
            input_bridge.clone(),
            input_keyboard.clone(),
            input_tablet.clone(),
            input_touch.clone(),
            w,
            h,
        )))
    }));
    view::configure_apple_seat(
        &mut cfg,
        display.clone(),
        apple_state.clone(),
        seat.clone(),
    );
    clipboard::configure_apple_clipboard(&mut cfg, apple_state.clone(), seat);
    cfg.display = Some(Arc::new(view::AppleDisplayControl::new(display, apple_state)));
    Ok(cfg)
}

pub async fn serve(
    args: VncConfig,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    let auth_cfg = auth(&args)?;
    let screen = Arc::new(Screen::default());
    let input = InputSender::new();
    let tablet = Arc::new(VirtioInput::new(input.clone(), InputDevice::Tablet));
    let touch = Arc::new(VirtioInput::new(input.clone(), InputDevice::Touch));
    let keyboard = Arc::new(VirtioInput::new(input.clone(), InputDevice::Keyboard));
    let seat = Arc::new(ViewerSeat::default());
    start_view_updates(&screen, &seat)?;
    let (_capture, mut capture_end) = Capture::start(
        args.socket.clone(),
        args.shm,
        screen.clone(),
        input.clone(),
        seat.clone(),
    )?;
    let display = Arc::new(GuestDisplay::new(screen.clone(), input.clone(), args.max_fps));
    let cfg = configure(
        &args,
        auth_cfg,
        screen.clone(),
        input,
        display,
        keyboard,
        tablet,
        touch,
        seat,
    )?;
    let (w, h) = screen.size_or_configured();
    tracing::info!(
        listen = %args.listen,
        w,
        h,
        media_port = args.media_port,
        socket = %args.socket.display(),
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
