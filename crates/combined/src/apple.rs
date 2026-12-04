use apple_screen_sharing::display::apple::DisplayRequest;
use apple_screen_sharing::rfb::{AppliedDisplay, DisplayControl, SessionId};
#[cfg(feature = "combined")]
mod view;
use crate::{Screen, ServerConfig, cursor, input, resize::GuestDisplay, virtio_input::VirtioInput};
use anyhow::{Context, Result, ensure};
use apple_screen_sharing::{
    auth::StaticPassword,
    rfb::{
        AuthConfig, Config,
        srp::{DEFAULT_ITERATIONS, VerifierRecord},
    },
    server::ExternalScreen,
};
use cuda_scanout::buffer::DmabufBuffer;
use std::sync::Arc;

const DEV_LOGIN_USER: &str = "user";
const DEV_LOGIN_PASS: &str = "pass";

pub(super) fn auth(args: &ServerConfig) -> Result<AuthConfig> {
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

pub(super) fn configure(
    args: &ServerConfig,
    auth: AuthConfig,
    screen: Arc<Screen>,
    display: Arc<GuestDisplay>,
    keyboard: Arc<VirtioInput>,
    tablet: Arc<VirtioInput>,
    #[cfg(feature = "combined")] seat: Arc<vvv_session::ViewerSeat>,
) -> Result<Config> {
    let (w, h) = screen.size();
    let mut cfg = Config::new("vvv", w, h, auth);
    #[cfg(feature = "combined")]
    let output: Arc<dyn ExternalScreen<DmabufBuffer>> =
        Arc::new(view::AppleView::new(screen.clone()));
    #[cfg(not(feature = "combined"))]
    let output: Arc<dyn ExternalScreen<DmabufBuffer>> = screen.clone();
    vvv_apple::configure_video_modes_with_audio(
        &mut cfg,
        output,
        args.listen,
        args.media_port,
        args.avg_bitrate,
        if args.apple_444 {
            vvv_apple::Chroma::Yuv444
        } else {
            vvv_apple::Chroma::Yuv420
        },
        args.apple_hdr,
        Some(screen.audio.clone()),
    )?;
    let cursors = screen.clone();
    let cursor_display = display.clone();
    cfg.cursor_source = Arc::new(move || {
        Box::new(cursor::GuestCursor::new(
            cursors.clone(),
            cursor_display.clone(),
        ))
    });
    let input_screen = screen.clone();
    let input_keyboard = keyboard.clone();
    let input_tablet = tablet.clone();
    cfg.input = Some(Arc::new(move |w, h| {
        Ok(Box::new(input::GuestInput::new(
            input_screen.clone(),
            input_keyboard.clone(),
            input_tablet.clone(),
            w,
            h,
        )))
    }));
    #[cfg(feature = "combined")]
    view::configure_apple_seat(&mut cfg, display.clone(), seat);
    cfg.display = Some(display);
    Ok(cfg)
}

impl Screen {
    pub(super) fn apple_display(
        &self,
        pixels: (u16, u16),
    ) -> apple_screen_sharing::rfb::AppliedDisplay {
        let layout = *self.preferred_layout.lock().unwrap();
        let points = layout
            .filter(|l| l.backing == pixels)
            .map_or(pixels, |l| l.logical);
        apple_screen_sharing::rfb::AppliedDisplay {
            pixels,
            points,
            scale: if points.0 == 0 {
                1.0
            } else {
                f64::from(pixels.0) / f64::from(points.0)
            },
        }
    }
}

#[cfg(not(feature = "combined"))]
impl ExternalScreen<DmabufBuffer> for Screen {
    fn display(&self) -> apple_screen_sharing::rfb::AppliedDisplay {
        self.apple_display(self.size())
    }
    fn size(&self) -> (u16, u16) {
        Screen::size(self)
    }
    fn refresh_hz(&self) -> u32 {
        Screen::refresh_hz(self)
    }
    fn frame_updates(&self) -> Option<apple_screen_sharing::source::FrameUpdates> {
        Some(Screen::frame_updates(self))
    }
    fn last_input_elapsed(&self) -> Option<std::time::Duration> {
        Screen::last_input_elapsed(self)
    }
    fn next_frame(
        &self,
        after: u64,
        timeout: std::time::Duration,
    ) -> Option<vvv_desktop::Frame<DmabufBuffer>> {
        Screen::next_frame(self, after, timeout)
    }
}

impl DisplayControl for GuestDisplay {
    fn configure(&self, id: SessionId, req: &DisplayRequest) -> Result<Option<AppliedDisplay>> {
        let mut owner = self.owner.lock().unwrap();
        if owner.is_some_and(|s| s != id) {
            return Ok(None);
        }
        let mode = req
            .displays
            .first()
            .and_then(|d| d.preferred())
            .context("missing preferred mode")?;
        let (w, h) = (mode.pixel_width, mode.pixel_height);
        ensure!(
            (320..=7680).contains(&w) && (200..=4320).contains(&h),
            "unsupported display size {w}x{h}"
        );
        let (w, h) = (w.next_multiple_of(2), h.next_multiple_of(2));
        let pixels = (w as u16, h as u16);
        let points = match (
            u16::try_from(mode.point_width),
            u16::try_from(mode.point_height),
        ) {
            (Ok(x), Ok(y)) if x > 0 && y > 0 => (x, y),
            _ => pixels,
        };
        let layout = vvv_desktop::DisplayLayout {
            backing: pixels,
            logical: points,
            refresh_hz: vvv_desktop::clamp_refresh_hz(mode.refresh_hz, self.max_fps()),
        };
        #[cfg(feature = "combined")]
        if let Some(viewer) = self.viewer.lock().unwrap().upgrade() {
            viewer.layout(layout);
        }
        #[cfg(not(feature = "combined"))]
        self.apply_layout(layout)?;
        *self.screen.preferred_layout.lock().unwrap() = Some(layout);
        *owner = Some(id);
        let size = self.screen.size();
        #[cfg(feature = "combined")]
        let size = self
            .screen
            .views
            .get()
            .and_then(|r| r.borrow().canvas_for("Apple", size))
            .unwrap_or(size);
        Ok(Some(self.screen.apple_display(size)))
    }
    fn restore(&self, id: SessionId) -> Result<()> {
        let mut owner = self.owner.lock().unwrap();
        if *owner == Some(id) {
            *owner = None;
            *self.screen.preferred_layout.lock().unwrap() = None;
        }
        Ok(())
    }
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
        let mut cfg = ServerConfig::new("unused.sock".into());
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
