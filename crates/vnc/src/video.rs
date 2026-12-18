//! Framebuffer adapter connecting `DmabufBuffer` screens to standard RFB and NVENC High Performance video.
use crate::nvenc::{Chroma, ColorTags, EncoderConfig, Primaries, Transfer};
use apple_screen_sharing::{
    audio::{AudioSource, AudioStream},
    capture::FrameBuffer,
    rfb::Config,
    server::{ExternalScreen, ExternalScreenFactory, HpServer},
    source::{self, FrameSource},
};
use cuda_scanout::buffer::DmabufBuffer;
use std::{net::SocketAddr, ops::Deref, sync::Arc, time::Duration};
use vvv_desktop::{AudioHub, AudioSubscriber};

/// Adapter wrapping [`DmabufBuffer`] to implement [`apple_screen_sharing::capture::FrameBuffer`].
pub struct ScanoutBuffer(pub Arc<DmabufBuffer>);

impl Deref for ScanoutBuffer {
    type Target = DmabufBuffer;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl FrameBuffer for ScanoutBuffer {
    fn size(&self) -> (u32, u32) {
        (self.0.width, self.0.height)
    }
}

pub(crate) struct DesktopAudioSource(pub AudioHub);
struct DesktopAudioStream(AudioSubscriber);

impl AudioStream for DesktopAudioStream {
    fn read_frame(&mut self, out: &mut [i16], timeout: Duration) {
        self.0.read_frame(out, timeout);
    }
}

impl AudioSource for DesktopAudioSource {
    fn subscribe(&self) -> Box<dyn AudioStream> {
        Box::new(DesktopAudioStream(self.0.subscribe()))
    }
}

/// Attach standard framebuffer reads, High Performance video, and an optional live [`AudioHub`].
#[allow(clippy::too_many_arguments)]
pub fn configure_video_modes(
    cfg: &mut Config,
    screens: ExternalScreenFactory<ScanoutBuffer>,
    listen: SocketAddr,
    media_port: u16,
    chroma: Chroma,
    hdr: bool,
    multiplexed: bool,
) -> anyhow::Result<()> {
    let mut encoder = EncoderConfig {
        chroma,
        ..Default::default()
    };

    let standard = screens.clone();
    cfg.session_frame_source = Some(Arc::new(move |session| {
        let screen = standard(session);
        let frame = screen
            .next_frame(0, Duration::from_secs(10))
            .ok_or_else(|| anyhow::anyhow!("guest scanout unavailable"))?;
        Ok(Box::new(Standard {
            screen,
            seq: frame.seq,
            buffer: frame.buffer,
            pixels: Default::default(),
        }))
    }));
    if let Err(e) = encoder.check_and_resolve() {
        if !multiplexed {
            return Err(e);
        }
        tracing::warn!("Apple High Performance unavailable, serving standard RFB only: {e:#}");
        return Ok(());
    }
    let hdr_encoder = hdr.then(|| EncoderConfig {
        color: ColorTags {
            primaries: Primaries::DisplayP3,
            transfer: Transfer::Pq,
            full_range: false,
        },
        ..encoder.clone()
    });
    let mut hp =
        HpServer::new_per_session(screens, listen, media_port, Arc::new(encoder), None, true);
    if let Some(cfg) = hdr_encoder {
        hp = hp.with_hdr_encoder(Arc::new(cfg));
    }
    cfg.hp = Some(Arc::new(hp));
    Ok(())
}

struct Standard {
    screen: Arc<dyn ExternalScreen<ScanoutBuffer>>,
    seq: u64,
    buffer: Arc<ScanoutBuffer>,
    pixels: std::cell::OnceCell<source::Frame>,
}

impl FrameSource for Standard {
    fn size(&self) -> (u16, u16) {
        (self.buffer.width as u16, self.buffer.height as u16)
    }
    fn frame(&self) -> &source::Frame {
        // The HP handshake also constructs a standard source. Read back pixels only when
        // the viewer actually requests a standard framebuffer update.
        self.pixels.get_or_init(|| {
            let (width, height) = self.size();
            let pixels = self
                .buffer
                .with_read(|guard| {
                    guard
                        .bytes()
                        .chunks_exact(4)
                        .map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0]))
                        .collect()
                })
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "standard framebuffer read failed");
                    vec![0; width as usize * height as usize]
                });
            source::Frame {
                width,
                height,
                pixels,
            }
        })
    }
    fn advance(&mut self) -> bool {
        let Some(frame) = self.screen.next_frame(self.seq, Duration::ZERO) else {
            return false;
        };
        self.buffer = frame.buffer;
        self.seq = frame.seq;
        self.pixels.take();
        true
    }
    fn frame_updates(&self) -> Option<source::FrameUpdates> {
        self.screen.frame_updates()
    }
}
