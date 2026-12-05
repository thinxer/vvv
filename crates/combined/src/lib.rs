//! Remote desktop service lifecycle and listener selection.
mod apple;
mod config;
pub use config::{Protocol, ServerConfig};
mod cursor;
mod desktop;
mod input;
#[cfg(feature = "combined")]
mod rdp;
mod resize;
mod virtio_input;
use anyhow::Result;
use apple_screen_sharing::rfb;
use desktop::Screen;
use std::sync::Arc;
/// Serve the protocols enabled in this SDK build.
pub async fn serve(
    args: ServerConfig,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    #[cfg(feature = "combined")]
    let protocol = Protocol::Both;
    #[cfg(not(feature = "combined"))]
    let protocol = Protocol::Apple;
    serve_protocol(args, protocol, shutdown).await
}

/// Select the RDP NVENC profile configured by `--rdp-444`.
#[cfg(feature = "combined")]
pub fn rdp_nvenc_encoder(config: &ServerConfig) -> vvv_rdp::Encoder {
    if config.rdp_444 {
        vvv_rdp::Encoder::Nvenc444(vvv_desktop::DEFAULT_AVG_BITRATE)
    } else {
        vvv_rdp::Encoder::Nvenc(vvv_desktop::DEFAULT_AVG_BITRATE)
    }
}

/// Serve only the selected listeners on the shared guest.
pub async fn serve_protocol(
    args: ServerConfig,
    protocol: Protocol,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    #[cfg(feature = "combined")]
    let encoder = if protocol == Protocol::Rdp {
        vvv_rdp::Encoder::ClearCodec
    } else {
        rdp_nvenc_encoder(&args)
    };
    serve_inner(
        args,
        protocol,
        #[cfg(feature = "combined")]
        encoder,
        shutdown,
    )
    .await
}

#[cfg(feature = "combined")]
pub async fn serve_with_rdp_encoder(
    args: ServerConfig,
    protocol: Protocol,
    encoder: vvv_rdp::Encoder,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    serve_inner(args, protocol, encoder, shutdown).await
}

async fn serve_inner(
    args: ServerConfig,
    protocol: Protocol,
    #[cfg(feature = "combined")] rdp_encoder: vvv_rdp::Encoder,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<()> {
    #[cfg(feature = "combined")]
    let apple = protocol != Protocol::Rdp;
    #[cfg(not(feature = "combined"))]
    let apple = protocol == Protocol::Apple;
    let auth = apple.then(|| apple::auth(&args)).transpose()?;
    let screen = Arc::new(Screen::default());
    let input = vvv_bridge_proto::InputSender::new();
    let tablet = Arc::new(virtio_input::VirtioInput::new(
        input.clone(),
        vvv_bridge_proto::InputDevice::Tablet,
    ));
    let keyboard = Arc::new(virtio_input::VirtioInput::new(
        input.clone(),
        vvv_bridge_proto::InputDevice::Keyboard,
    ));
    #[cfg(feature = "combined")]
    let mouse = Arc::new(virtio_input::VirtioInput::new(
        input.clone(),
        vvv_bridge_proto::InputDevice::Mouse,
    ));
    let (_capture, mut capture_end) = desktop::Capture::start(
        args.socket.clone(),
        args.shm,
        screen.clone(),
        input.clone(),
    )?;
    tracing::info!(socket = %args.socket.display(), "waiting for guest scanout");
    let mut updates = screen.frame_updates();
    tokio::pin!(shutdown);
    while screen.size() == (0, 0) {
        tokio::select! {
            _ = &mut shutdown => return Ok(()),
            e = &mut capture_end => anyhow::bail!("capture ended: {e:?}"),
            changed = updates.changed() => {
                if changed.is_err() {
                    anyhow::bail!("scanout update channel closed");
                }
            }
        }
    }
    let (w, h) = screen.size();
    let display = Arc::new(resize::GuestDisplay::new(
        screen.clone(),
        input,
        args.max_fps,
    ));
    #[cfg(feature = "combined")]
    let seat = Arc::new(vvv_session::ViewerSeat::default());
    #[cfg(feature = "combined")]
    desktop::start_view_updates(&screen, &seat)?;
    #[cfg(feature = "combined")]
    let rdp = if protocol != Protocol::Apple {
        Some(rdp::start(
            &args,
            &screen,
            display.clone(),
            keyboard.clone(),
            tablet.clone(),
            mouse,
            seat.clone(),
            rdp_encoder,
        )?)
    } else {
        None
    };
    #[cfg(feature = "combined")]
    let listener_end = async {
        match &rdp {
            Some(receiver) => receiver.finished().await,
            None => std::future::pending().await,
        }
    };
    #[cfg(not(feature = "combined"))]
    let listener_end = std::future::pending::<Result<()>>();

    // Allow the Apple listener to drain its sessions on sibling failure, then
    // return the original failure to the embedding application.
    let mut outcome = Ok(());
    let stop = async {
        outcome = tokio::select! {
            _ = shutdown => Ok(()),
            result = &mut capture_end => Err(anyhow::anyhow!("capture ended: {result:?}")),
            result = listener_end => result.and_then(|()| anyhow::bail!("RDP listener stopped unexpectedly")),
        };
    };
    if let Some(auth) = auth {
        let cfg = apple::configure(
            &args,
            auth,
            screen,
            display,
            keyboard,
            tablet,
            #[cfg(feature = "combined")]
            seat,
        )?;
        tracing::info!(listen = %args.listen, w, h, media_port = args.media_port, "Apple NVENC receiver ready");
        rfb::serve(args.listen, Arc::new(cfg), stop).await?;
    } else {
        stop.await;
    }
    outcome
}
