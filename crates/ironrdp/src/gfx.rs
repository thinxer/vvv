//! One EGFX surface and flow-control window per RDP connection.
use crate::h264::{Encoder, H264};
use anyhow::{Context, Result};
use ironrdp_core::{Encode, EncodeResult, WriteCursor, impl_as_any};
use ironrdp_dvc::{DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_egfx::pdu::{CapabilitiesAdvertisePdu, CapabilitySet};
use ironrdp_egfx::server::MixedTilePayload;
use ironrdp_egfx::server::{GraphicsPipelineHandler, GraphicsPipelineServer};
use ironrdp_graphics::clearcodec::ClearCodecEncoder;
use ironrdp_graphics::diff::{Rect, find_different_rects_sub};
use ironrdp_pdu::PduResult;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_svc::{ChannelFlags, SvcEncode, SvcMessage};
use rdp_server::{BitmapUpdate, ChannelSender};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::Notify;

// The server's event queue is unbounded. Keep at most one frame queued behind
// the writer even when a client suspends frame acknowledgements.
struct LastFragment {
    bytes: Vec<u8>,
    queued: Arc<AtomicBool>,
    wake: Arc<Notify>,
}
impl Encode for LastFragment {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        self.bytes.encode(dst)
    }
    fn name(&self) -> &'static str {
        "EGFX frame tail"
    }
    fn size(&self) -> usize {
        self.bytes.len()
    }
}
impl SvcEncode for LastFragment {}
impl Drop for LastFragment {
    fn drop(&mut self) {
        self.queued.store(false, Ordering::Release);
        self.wake.notify_one();
    }
}

pub(crate) struct GfxDvcBridge {
    inner: Arc<Mutex<GraphicsPipelineServer>>,
}

impl_as_any!(GfxDvcBridge);

impl DvcProcessor for GfxDvcBridge {
    fn channel_name(&self) -> &str {
        ironrdp_egfx::CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.inner.lock().unwrap().start(channel_id)
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        self.inner.lock().unwrap().process(channel_id, payload)
    }

    fn close(&mut self, channel_id: u32) {
        self.inner.lock().unwrap().close(channel_id);
    }
}

impl DvcServerProcessor for GfxDvcBridge {}

struct Handler(
    Arc<Notify>,
    Vec<CapabilitySet>,
    Arc<Mutex<crate::bitrate::Feedback>>,
);
impl GraphicsPipelineHandler for Handler {
    fn capabilities_advertise(&mut self, caps: &CapabilitiesAdvertisePdu) {
        // Preserve client restrictions, in particular the negative AVC_DISABLED
        // flag which would disappear if intersected with a default zero bit.
        self.1 = caps
            .0
            .iter()
            .filter_map(|raw| raw.parsed().ok().flatten())
            .collect();
    }
    fn preferred_capabilities(&self) -> Vec<CapabilitySet> {
        self.1.clone()
    }
    fn on_ready(&mut self, caps: &CapabilitySet) {
        eprintln!("IronRDP EGFX negotiated {caps:?}");
        self.0.notify_one();
    }
    fn on_close(&mut self) {
        self.0.notify_one();
    }
    fn on_frame_ack(&mut self, id: u32, queue: u32, _: u32) {
        self.2.lock().unwrap().ack(id, queue, Instant::now());
        self.0.notify_one();
    }
    fn max_frames_in_flight(&self) -> u32 {
        2
    }
}

#[derive(Clone)]
pub struct Graphics {
    pub wake: Arc<Notify>,
    pipeline: Arc<Mutex<GraphicsPipelineServer>>,
    channels: Arc<Mutex<Option<ChannelSender>>>,
    started: Instant,
    queued: Arc<AtomicBool>,
    codec: Arc<Mutex<ClearCodecEncoder>>,
    feedback: Arc<Mutex<crate::bitrate::Feedback>>,
    encoder: Encoder,
    fps: Arc<AtomicU32>,
    video: Arc<Mutex<Option<H264>>>,
}

fn supports_avc444v2(cap: &CapabilitySet) -> bool {
    matches!(
        cap,
        CapabilitySet::V10_1
            | CapabilitySet::V10_2 { .. }
            | CapabilitySet::V10_3 { .. }
            | CapabilitySet::V10_4 { .. }
            | CapabilitySet::V10_5 { .. }
            | CapabilitySet::V10_6 { .. }
            | CapabilitySet::V10_6Err { .. }
            | CapabilitySet::V10_7 { .. }
    )
}

pub enum Submission {
    Bitmap,
    Sent,
    Busy,
}

// Encode only pixels which differ from the last submitted frame. Keep all
// rectangles from a capture inside a single EGFX StartFrame/EndFrame pair.
fn encode_damage(
    frame: &BitmapUpdate,
    previous: Option<&BitmapUpdate>,
    codec: &mut ClearCodecEncoder,
) -> Vec<MixedTilePayload> {
    let (w, h) = (
        usize::from(frame.width.get()),
        usize::from(frame.height.get()),
    );
    let stride = frame.stride.get();
    let rects = match previous.filter(|p| p.width == frame.width && p.height == frame.height) {
        Some(p) => find_different_rects_sub::<4>(
            &p.data,
            p.stride.get(),
            w,
            h,
            &frame.data,
            stride,
            w,
            h,
            0,
            0,
        ),
        None => vec![Rect::new(0, 0, w, h)],
    };
    let mut tiles = Vec::new();
    let mut packed = Vec::new();
    for rect in rects {
        // Bound scratch memory and the work per ClearCodec bitmap on a full repaint.
        for y in (rect.y..rect.y + rect.height).step_by(256) {
            let bottom = (y + 256).min(rect.y + rect.height);
            for x in (rect.x..rect.x + rect.width).step_by(256) {
                let right = (x + 256).min(rect.x + rect.width);
                packed.clear();
                for row in y..bottom {
                    packed.extend_from_slice(
                        &frame.data[row * stride + x * 4..row * stride + right * 4],
                    );
                }
                tiles.push(MixedTilePayload::ClearCodec {
                    destination: ExclusiveRectangle {
                        left: x as u16,
                        top: y as u16,
                        right: right as u16,
                        bottom: bottom as u16,
                    },
                    bitmap_data: codec.encode(&packed, (right - x) as u16, (bottom - y) as u16),
                });
            }
        }
    }
    tiles
}

impl Graphics {
    pub fn new(encoder: Encoder, fps: Arc<AtomicU32>) -> Self {
        let wake = Arc::new(Notify::new());
        let ceiling = encoder.bitrate().map_or(0, std::num::NonZeroU32::get);
        let feedback = Arc::new(Mutex::new(crate::bitrate::Feedback::new(ceiling)));
        let server = GraphicsPipelineServer::new(Box::new(Handler(
            wake.clone(),
            Vec::new(),
            feedback.clone(),
        )));
        Self {
            wake,
            pipeline: Arc::new(Mutex::new(server)),
            channels: Default::default(),
            started: Instant::now(),
            queued: Default::default(),
            codec: Default::default(),
            feedback,
            encoder,
            fps,
            video: Default::default(),
        }
    }

    pub(crate) fn attach(&self, sender: ChannelSender) {
        *self.channels.lock().unwrap() = Some(sender);
    }

    pub(crate) fn dvc_bridge(&self) -> GfxDvcBridge {
        GfxDvcBridge {
            inner: self.pipeline.clone(),
        }
    }

    pub(crate) fn submit(
        &self,
        frame: &crate::SubmitFrame<'_>,
        previous: Option<&BitmapUpdate>,
    ) -> Result<(Submission, Option<BitmapUpdate>)> {
        let mut pipe = self.pipeline.lock().unwrap();
        let Some(channel) = pipe.channel_id().filter(|_| pipe.is_ready()) else {
            return Ok((Submission::Bitmap, None));
        };
        if self.queued.load(Ordering::Acquire) {
            return Ok((Submission::Busy, None));
        }
        let (w, h) = frame.dimensions();
        let existing = pipe.surface_ids().next();
        let mut video = self.video.lock().unwrap();
        let surface = match existing {
            Some(id) if pipe.output_dimensions() == (w, h) => id,
            _ => {
                pipe.resize_with_monitors(
                    w,
                    h,
                    vec![ironrdp_pdu::gcc::Monitor {
                        left: 0,
                        top: 0,
                        right: i32::from(w) - 1,
                        bottom: i32::from(h) - 1,
                        flags: ironrdp_pdu::gcc::MonitorFlags::PRIMARY,
                    }],
                );
                let id = pipe
                    .create_surface(w, h)
                    .context("EGFX surface creation failed")?;
                anyhow::ensure!(
                    pipe.map_surface_to_output(id, 0, 0),
                    "EGFX surface mapping failed"
                );
                *video = None;
                if let Some(avg_bitrate) = self.encoder.bitrate()
                    && pipe.supports_avc420()
                    && w % 2 == 0
                    && h % 2 == 0
                {
                    let full_chroma = (self.encoder.allows_avc444() && pipe.supports_avc444())
                        .then(|| {
                            pipe.negotiated_capabilities()
                                .is_some_and(supports_avc444v2)
                        });
                    *video = H264::new(
                        w,
                        h,
                        avg_bitrate,
                        self.fps.load(Ordering::Acquire),
                        full_chroma,
                    );
                    if video.is_none() {
                        eprintln!("IronRDP NVENC initialization failed; using ClearCodec");
                    }
                }
                let mode = if let Some(v2) = video.as_ref().and_then(H264::full_chroma) {
                    if v2 { "AVC444v2 NVENC" } else { "AVC444 NVENC" }
                } else if video.is_some() {
                    "AVC420 NVENC"
                } else {
                    "ClearCodec"
                };
                eprintln!("IronRDP EGFX {mode} surface {w}x{h}");
                id
            }
        };
        if pipe.should_backpressure() {
            return Ok((Submission::Busy, None));
        }
        let mut baseline = previous.filter(|_| existing == Some(surface));
        let timestamp = self.started.elapsed().as_millis() as u32;
        if let Some(encoder) = video.as_mut() {
            encoder.set_fps(self.fps.load(Ordering::Acquire));
            encoder.set_bitrate(self.feedback.lock().unwrap().target);
            let full_chroma = encoder.full_chroma();
            match encoder.encode_frame(frame) {
                Ok((packet, auxiliary)) => {
                    if full_chroma.is_none() && frame.is_gpu() && existing != Some(surface) {
                        eprintln!("IronRDP submitted CUDA AVC420 {w}x{h}");
                    }
                    let mut region = ironrdp_egfx::pdu::Avc420Region::full_frame(w, h, 24);
                    region.quality = 80;
                    let regions = [region];
                    let id = match full_chroma {
                        Some(true) => pipe.send_avc444v2_frame(
                            surface,
                            ironrdp_egfx::pdu::Encoding::LUMA_AND_CHROMA,
                            packet,
                            &regions,
                            auxiliary,
                            Some(&regions),
                            timestamp,
                        ),
                        Some(false) => pipe.send_avc444_frame(
                            surface,
                            packet,
                            &regions,
                            auxiliary,
                            Some(&regions),
                            timestamp,
                        ),
                        None => pipe.send_avc420_frame(surface, packet, &regions, timestamp),
                    }
                    .context("EGFX H.264 frame rejected")?;
                    self.feedback.lock().unwrap().sent(id, Instant::now());
                }
                Err(error) => {
                    eprintln!("IronRDP {error}; repainting with ClearCodec");
                    *video = None;
                    baseline = None;
                }
            }
        }
        let mut rendered_bitmap = None;
        if video.is_none() {
            let bitmap = frame.bitmap()?;
            let tiles = encode_damage(&bitmap, baseline, &mut self.codec.lock().unwrap());
            if tiles.is_empty() {
                return Ok((Submission::Sent, Some(bitmap)));
            }
            pipe.send_mixed_frame(surface, tiles, timestamp)
                .context("EGFX frame rejected")?;
            rendered_bitmap = Some(bitmap);
        }
        let mut messages = ironrdp_dvc::encode_dvc_messages(
            channel,
            pipe.drain_output(),
            ChannelFlags::SHOW_PROTOCOL,
        )?;
        let bytes = messages
            .pop()
            .context("missing EGFX end marker")?
            .encode_unframed_pdu()?;
        self.queued.store(true, Ordering::Release);
        messages.push(
            SvcMessage::from(LastFragment {
                bytes,
                queued: self.queued.clone(),
                wake: self.wake.clone(),
            })
            .with_flags(ChannelFlags::SHOW_PROTOCOL),
        );
        self.channels
            .lock()
            .unwrap()
            .as_ref()
            .context("missing RDP channel sender")?
            .send_dvc_raw(messages)
            .map_err(|_| anyhow::anyhow!("EGFX receiver stopped"))?;
        Ok((Submission::Sent, rendered_bitmap))
    }

    pub fn ready(&self) -> bool {
        self.pipeline.lock().unwrap().is_ready()
    }
}

#[cfg(test)]
mod tests {
    use super::supports_avc444v2;
    use ironrdp_egfx::pdu::{
        CapabilitiesV10Flags, CapabilitiesV81Flags, CapabilitiesV8Flags, CapabilitiesV103Flags,
        CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitySet,
    };

    #[test]
    fn avc444v2_requires_capability_10_1_or_later() {
        assert!(!supports_avc444v2(&CapabilitySet::V8 {
            flags: CapabilitiesV8Flags::empty(),
        }));
        assert!(!supports_avc444v2(&CapabilitySet::V8_1 {
            flags: CapabilitiesV81Flags::empty(),
        }));
        assert!(!supports_avc444v2(&CapabilitySet::V10 {
            flags: CapabilitiesV10Flags::empty(),
        }));

        assert!(supports_avc444v2(&CapabilitySet::V10_1));
        assert!(supports_avc444v2(&CapabilitySet::V10_2 {
            flags: CapabilitiesV10Flags::empty(),
        }));
        assert!(supports_avc444v2(&CapabilitySet::V10_3 {
            flags: CapabilitiesV103Flags::empty(),
        }));
        assert!(supports_avc444v2(&CapabilitySet::V10_4 {
            flags: CapabilitiesV104Flags::empty(),
        }));
        assert!(supports_avc444v2(&CapabilitySet::V10_5 {
            flags: CapabilitiesV104Flags::empty(),
        }));
        assert!(supports_avc444v2(&CapabilitySet::V10_6 {
            flags: CapabilitiesV104Flags::empty(),
        }));
        assert!(supports_avc444v2(&CapabilitySet::V10_6Err {
            flags: CapabilitiesV104Flags::empty(),
        }));
        assert!(supports_avc444v2(&CapabilitySet::V10_7 {
            flags: CapabilitiesV107Flags::empty(),
        }));
    }

    #[test]
    fn encoder_defaults_to_avc420_and_requires_opt_in_for_avc444() {
        let rate = std::num::NonZeroU32::new(8_000_000).unwrap();
        assert_eq!(super::Encoder::ClearCodec.bitrate(), None);
        assert!(!super::Encoder::ClearCodec.allows_avc444());

        assert_eq!(super::Encoder::Nvenc(rate).bitrate(), Some(rate));
        assert!(!super::Encoder::Nvenc(rate).allows_avc444());

        assert_eq!(super::Encoder::Nvenc444(rate).bitrate(), Some(rate));
        assert!(super::Encoder::Nvenc444(rate).allows_avc444());
    }
}
