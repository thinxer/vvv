//! One EGFX surface and flow-control window per RDP connection.
use crate::h264::{Encoder, NvencFactory, VideoEncoder, VideoEncoderFactory};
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

struct Handler {
    wake: Arc<Notify>,
    caps: Vec<CapabilitySet>,
    feedback: Arc<Mutex<crate::bitrate::Feedback>>,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}
impl GraphicsPipelineHandler for Handler {
    fn capabilities_advertise(&mut self, caps: &CapabilitiesAdvertisePdu) {
        // Preserve client restrictions, in particular the negative AVC_DISABLED
        // flag which would disappear if intersected with a default zero bit.
        self.caps = caps
            .0
            .iter()
            .filter_map(|raw| raw.parsed().ok().flatten())
            .collect();
    }
    fn preferred_capabilities(&self) -> Vec<CapabilitySet> {
        self.caps.clone()
    }
    fn on_ready(&mut self, caps: &CapabilitySet) {
        eprintln!("IronRDP EGFX negotiated {caps:?}");
        self.wake.notify_one();
    }
    fn on_close(&mut self) {
        self.wake.notify_one();
    }
    fn on_frame_ack(&mut self, id: u32, queue: u32, _: u32) {
        self.feedback.lock().unwrap().ack(id, queue, (self.clock)());
        self.wake.notify_one();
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
    video: Arc<Mutex<Option<Box<dyn VideoEncoder>>>>,
    factory: Arc<dyn VideoEncoderFactory>,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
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
        Self::new_with_factory(
            encoder,
            fps,
            Arc::new(NvencFactory),
            Arc::new(Instant::now),
        )
    }

    pub(crate) fn new_with_factory(
        encoder: Encoder,
        fps: Arc<AtomicU32>,
        factory: Arc<dyn VideoEncoderFactory>,
        clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    ) -> Self {
        let wake = Arc::new(Notify::new());
        let ceiling = encoder.bitrate().map_or(0, std::num::NonZeroU32::get);
        let now = clock();
        let feedback = Arc::new(Mutex::new(crate::bitrate::Feedback::new_at(ceiling, now)));
        let server = GraphicsPipelineServer::new(Box::new(Handler {
            wake: wake.clone(),
            caps: Vec::new(),
            feedback: feedback.clone(),
            clock: clock.clone(),
        }));
        Self {
            wake,
            pipeline: Arc::new(Mutex::new(server)),
            channels: Default::default(),
            started: now,
            queued: Default::default(),
            codec: Default::default(),
            feedback,
            encoder,
            fps,
            video: Default::default(),
            factory,
            clock,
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

    pub(crate) fn prepare_frame_at(
        &self,
        frame: &crate::SubmitFrame<'_>,
        previous: Option<&BitmapUpdate>,
        now: Instant,
    ) -> Result<(Submission, Option<BitmapUpdate>, Vec<SvcMessage>)> {
        let mut pipe = self.pipeline.lock().unwrap();
        let Some(channel) = pipe.channel_id().filter(|_| pipe.is_ready()) else {
            return Ok((Submission::Bitmap, None, Vec::new()));
        };
        if self.queued.load(Ordering::Acquire) {
            return Ok((Submission::Busy, None, Vec::new()));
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
                    *video = self.factory.create(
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
                let mode = if let Some(v2) = video.as_deref().and_then(VideoEncoder::full_chroma) {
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
            return Ok((Submission::Busy, None, Vec::new()));
        }
        let mut baseline = previous.filter(|_| existing == Some(surface));
        let timestamp = now.saturating_duration_since(self.started).as_millis() as u32;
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
                    self.feedback.lock().unwrap().sent(id, now);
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
                return Ok((Submission::Sent, Some(bitmap), Vec::new()));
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
        Ok((Submission::Sent, rendered_bitmap, messages))
    }

    pub(crate) fn submit(
        &self,
        frame: &crate::SubmitFrame<'_>,
        previous: Option<&BitmapUpdate>,
    ) -> Result<(Submission, Option<BitmapUpdate>)> {
        let (status, rendered_bitmap, messages) =
            self.prepare_frame_at(frame, previous, (self.clock)())?;
        if !messages.is_empty() {
            self.channels
                .lock()
                .unwrap()
                .as_ref()
                .context("missing RDP channel sender")?
                .send_dvc_raw(messages)
                .map_err(|_| anyhow::anyhow!("EGFX receiver stopped"))?;
        }
        Ok((status, rendered_bitmap))
    }

    pub fn ready(&self) -> bool {
        self.pipeline.lock().unwrap().is_ready()
    }
}

#[cfg(test)]
mod tests {
    use super::{Graphics, Submission, supports_avc444v2};
    use crate::h264::{Encoder, VideoEncoder, VideoEncoderFactory};
    use anyhow::Result;
    use bytes::Bytes;
    use ironrdp_core::{ReadCursor, decode, decode_cursor, encode_vec};
    use ironrdp_dvc::DvcProcessor as _;
    use ironrdp_dvc::pdu::{DrdynvcDataPdu, DrdynvcServerPdu};
    use ironrdp_egfx::pdu::{
        Avc444BitmapStream, CapabilitiesAdvertisePdu, CapabilitiesV8Flags, CapabilitiesV10Flags,
        CapabilitiesV81Flags, CapabilitiesV103Flags, CapabilitiesV104Flags, CapabilitiesV107Flags,
        CapabilitySet, Codec1Type, Encoding, FrameAcknowledgePdu, GfxPdu, QueueDepth,
    };
    use ironrdp_graphics::zgfx::Decompressor;
    use ironrdp_svc::SvcMessage;
    use rdp_server::{BitmapUpdate, PixelFormat};
    use std::num::{NonZeroU16, NonZeroU32, NonZeroUsize};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct MockLog {
        created: Vec<(u16, u16, u32, u32, Option<bool>)>,
        bitrates: Vec<u32>,
    }

    struct MockVideoEncoder {
        full_chroma: Option<bool>,
        fail: bool,
        luma: Vec<u8>,
        chroma: Option<Vec<u8>>,
        log: Arc<Mutex<MockLog>>,
    }

    impl VideoEncoder for MockVideoEncoder {
        fn full_chroma(&self) -> Option<bool> {
            self.full_chroma
        }

        fn set_fps(&mut self, _fps: u32) {}

        fn set_bitrate(&mut self, target: u32) {
            self.log.lock().unwrap().bitrates.push(target);
        }

        fn encode_frame(&mut self, _frame: &crate::SubmitFrame<'_>) -> Result<(&[u8], Option<&[u8]>)> {
            anyhow::ensure!(!self.fail, "simulated NVENC encode error");
            Ok((&self.luma, self.chroma.as_deref()))
        }
    }

    struct MockFactory {
        fail_encode: bool,
        log: Arc<Mutex<MockLog>>,
    }

    impl VideoEncoderFactory for MockFactory {
        fn create(
            &self,
            width: u16,
            height: u16,
            avg_bitrate: NonZeroU32,
            fps: u32,
            full_chroma: Option<bool>,
        ) -> Option<Box<dyn VideoEncoder>> {
            self.log.lock().unwrap().created.push((
                width,
                height,
                avg_bitrate.get(),
                fps,
                full_chroma,
            ));
            Some(Box::new(MockVideoEncoder {
                full_chroma,
                fail: self.fail_encode,
                luma: vec![0, 0, 0, 1, 0x65, 0x88],
                chroma: full_chroma.map(|_| vec![0, 0, 0, 1, 0x41, 0x9a]),
                log: self.log.clone(),
            }))
        }
    }

    fn test_bitmap(w: u16, h: u16, fill: u8) -> BitmapUpdate {
        let stride = usize::from(w) * 4;
        BitmapUpdate {
            x: 0,
            y: 0,
            width: NonZeroU16::new(w).unwrap(),
            height: NonZeroU16::new(h).unwrap(),
            stride: NonZeroUsize::new(stride).unwrap(),
            format: PixelFormat::BgrX32,
            data: Bytes::from(vec![fill; stride * usize::from(h)]),
        }
    }

    fn negotiate(gfx: &Graphics, caps: Vec<CapabilitySet>) {
        let mut bridge = gfx.dvc_bridge();
        assert!(bridge.start(1).unwrap().is_empty());
        let adv = encode_vec(&GfxPdu::CapabilitiesAdvertise(
            CapabilitiesAdvertisePdu::from_typed(&caps),
        ))
        .unwrap();
        let out = bridge.process(1, &adv).unwrap();
        assert_eq!(out.len(), 1);
        assert!(gfx.ready());
    }

    fn decode_svc_gfx(messages: Vec<SvcMessage>) -> Vec<GfxPdu> {
        let mut decompressor = Decompressor::new();
        let mut partial: Option<(usize, Vec<u8>)> = None;
        let mut segments = Vec::new();
        for msg in messages {
            let raw = msg.encode_unframed_pdu().unwrap();
            match decode::<DrdynvcServerPdu>(&raw).unwrap() {
                DrdynvcServerPdu::Data(DrdynvcDataPdu::DataFirst(first)) => {
                    assert!(partial.is_none());
                    let total = first.length() as usize;
                    partial = Some((total, first.into_data()));
                }
                DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(data)) => {
                    if let Some((total, mut buf)) = partial.take() {
                        buf.extend_from_slice(data.data());
                        if buf.len() >= total {
                            assert_eq!(buf.len(), total);
                            segments.push(buf);
                        } else {
                            partial = Some((total, buf));
                        }
                    } else {
                        segments.push(data.into_data());
                    }
                }
                other => panic!("unexpected DVC PDU: {other:?}"),
            }
        }
        assert!(partial.is_none());
        let mut pdus = Vec::new();
        for seg in segments {
            let mut plain = Vec::new();
            decompressor.decompress(&seg, &mut plain).unwrap();
            let mut cursor = ReadCursor::new(&plain);
            while !cursor.is_empty() {
                pdus.push(decode_cursor::<GfxPdu>(&mut cursor).unwrap());
            }
        }
        pdus
    }

    #[test]
    fn sans_io_egfx_clearcodec_damage_diff_and_identical_frame_skip() {
        let now = Arc::new(Mutex::new(Instant::now()));
        let clk_now = now.clone();
        let log = Arc::new(Mutex::new(MockLog::default()));
        let rate = NonZeroU32::new(8_000_000).unwrap();
        let gfx = Graphics::new_with_factory(
            Encoder::Nvenc(rate),
            Arc::new(AtomicU32::new(60)),
            Arc::new(MockFactory {
                fail_encode: false,
                log: log.clone(),
            }),
            Arc::new(move || *clk_now.lock().unwrap()),
        );

        let f1 = test_bitmap(128, 128, 0x10);
        // Before EGFX capability negotiation, falls back to core RDP Bitmap mode.
        let (sub, _, msgs) = gfx
            .prepare_frame_at(&crate::SubmitFrame::Bitmap(&f1), None, *now.lock().unwrap())
            .unwrap();
        assert!(matches!(sub, Submission::Bitmap));
        assert!(msgs.is_empty());

        // Client advertises AVC_DISABLED -> server chooses ClearCodec even for Encoder::Nvenc.
        negotiate(
            &gfx,
            vec![CapabilitySet::V10 {
                flags: CapabilitiesV10Flags::AVC_DISABLED,
            }],
        );
        let (sub, rendered1, msgs) = gfx
            .prepare_frame_at(&crate::SubmitFrame::Bitmap(&f1), None, *now.lock().unwrap())
            .unwrap();
        assert!(matches!(sub, Submission::Sent));
        assert!(rendered1.is_some());
        assert!(log.lock().unwrap().created.is_empty());
        let pdus = decode_svc_gfx(msgs);
        assert!(pdus.iter().any(|p| matches!(p, GfxPdu::CreateSurface(_))));
        let full_w2s: Vec<_> = pdus
            .iter()
            .filter_map(|p| match p {
                GfxPdu::WireToSurface1(w) => Some(w),
                _ => None,
            })
            .collect();
        assert_eq!(full_w2s.len(), 1);
        assert_eq!(full_w2s[0].codec_id, Codec1Type::ClearCodec);
        assert_eq!(
            (
                full_w2s[0].destination_rectangle.right,
                full_w2s[0].destination_rectangle.bottom
            ),
            (128, 128)
        );

        // Identical second frame produces zero diff tiles and skips sending DVC PDUs.
        let (sub, rendered2, msgs) = gfx
            .prepare_frame_at(
                &crate::SubmitFrame::Bitmap(&f1),
                rendered1.as_ref(),
                *now.lock().unwrap(),
            )
            .unwrap();
        assert!(matches!(sub, Submission::Sent));
        assert!(rendered2.is_some());
        assert!(msgs.is_empty());

        // Single dirty pixel in 128x128 produces a smaller 64x64 subrect ClearCodec tile.
        let mut raw = f1.data.to_vec();
        raw[10 * 128 * 4 + 12 * 4] = 0xfe;
        let f2 = BitmapUpdate {
            data: Bytes::from(raw),
            ..f1.clone()
        };
        let (sub, _, msgs) = gfx
            .prepare_frame_at(
                &crate::SubmitFrame::Bitmap(&f2),
                rendered2.as_ref(),
                *now.lock().unwrap(),
            )
            .unwrap();
        assert!(matches!(sub, Submission::Sent));
        let pdus = decode_svc_gfx(msgs);
        let w2s = pdus
            .iter()
            .find_map(|p| match p {
                GfxPdu::WireToSurface1(w) => Some(w),
                _ => None,
            })
            .expect("expected WireToSurface1 tile");
        assert_eq!(w2s.codec_id, Codec1Type::ClearCodec);
        let area = usize::from(w2s.destination_rectangle.right - w2s.destination_rectangle.left)
            * usize::from(w2s.destination_rectangle.bottom - w2s.destination_rectangle.top);
        assert!(area < 128 * 128);
    }

    #[test]
    fn sans_io_egfx_selects_avc420_or_odd_dimension_clearcodec() {
        let now = Arc::new(Mutex::new(Instant::now()));
        let clk_now = now.clone();
        let log = Arc::new(Mutex::new(MockLog::default()));
        let rate = NonZeroU32::new(6_000_000).unwrap();
        let gfx = Graphics::new_with_factory(
            Encoder::Nvenc(rate),
            Arc::new(AtomicU32::new(60)),
            Arc::new(MockFactory {
                fail_encode: false,
                log: log.clone(),
            }),
            Arc::new(move || *clk_now.lock().unwrap()),
        );
        negotiate(
            &gfx,
            vec![CapabilitySet::V10 {
                flags: CapabilitiesV10Flags::empty(),
            }],
        );

        let even = test_bitmap(64, 64, 0x20);
        let (sub, _, msgs) = gfx
            .prepare_frame_at(
                &crate::SubmitFrame::Bitmap(&even),
                None,
                *now.lock().unwrap(),
            )
            .unwrap();
        assert!(matches!(sub, Submission::Sent));
        assert_eq!(log.lock().unwrap().created, vec![(64, 64, 6_000_000, 60, None)]);
        let pdus = decode_svc_gfx(msgs);
        assert!(pdus.iter().any(|p| matches!(
            p,
            GfxPdu::WireToSurface1(w) if w.codec_id == Codec1Type::Avc420
        )));

        // Odd width forces ClearCodec without calling the video factory.
        let odd = test_bitmap(63, 64, 0x20);
        let (sub, rendered, msgs) = gfx
            .prepare_frame_at(
                &crate::SubmitFrame::Bitmap(&odd),
                None,
                *now.lock().unwrap(),
            )
            .unwrap();
        assert!(matches!(sub, Submission::Sent));
        assert!(rendered.is_some());
        assert_eq!(log.lock().unwrap().created.len(), 1);
        let pdus = decode_svc_gfx(msgs);
        assert!(pdus.iter().any(|p| matches!(
            p,
            GfxPdu::WireToSurface1(w) if w.codec_id == Codec1Type::ClearCodec
        )));
    }

    #[test]
    fn sans_io_egfx_selects_avc444_v1_and_v2_by_capability_version() {
        for (cap, expected_v2, expected_codec) in [
            (
                CapabilitySet::V10 {
                    flags: CapabilitiesV10Flags::empty(),
                },
                false,
                Codec1Type::Avc444,
            ),
            (
                CapabilitySet::V10_4 {
                    flags: CapabilitiesV104Flags::empty(),
                },
                true,
                Codec1Type::Avc444v2,
            ),
        ] {
            let now = Arc::new(Mutex::new(Instant::now()));
            let clk_now = now.clone();
            let log = Arc::new(Mutex::new(MockLog::default()));
            let rate = NonZeroU32::new(8_000_000).unwrap();
            let gfx = Graphics::new_with_factory(
                Encoder::Nvenc444(rate),
                Arc::new(AtomicU32::new(60)),
                Arc::new(MockFactory {
                    fail_encode: false,
                    log: log.clone(),
                }),
                Arc::new(move || *clk_now.lock().unwrap()),
            );
            negotiate(&gfx, vec![cap]);
            let frame = test_bitmap(64, 64, 0x33);
            let (sub, _, msgs) = gfx
                .prepare_frame_at(
                    &crate::SubmitFrame::Bitmap(&frame),
                    None,
                    *now.lock().unwrap(),
                )
                .unwrap();
            assert!(matches!(sub, Submission::Sent));
            assert_eq!(
                log.lock().unwrap().created,
                vec![(64, 64, 8_000_000, 60, Some(expected_v2))]
            );
            let pdus = decode_svc_gfx(msgs);
            let w2s = pdus
                .iter()
                .find_map(|p| match p {
                    GfxPdu::WireToSurface1(w) => Some(w),
                    _ => None,
                })
                .unwrap();
            assert_eq!(w2s.codec_id, expected_codec);
            let stream = decode::<Avc444BitmapStream<'_>>(&w2s.bitmap_data).unwrap();
            assert_eq!(stream.encoding, Encoding::LUMA_AND_CHROMA);
            assert!(stream.stream2.is_some());
        }
    }

    #[test]
    fn sans_io_egfx_video_encode_error_falls_back_to_clearcodec() {
        let now = Arc::new(Mutex::new(Instant::now()));
        let clk_now = now.clone();
        let log = Arc::new(Mutex::new(MockLog::default()));
        let rate = NonZeroU32::new(4_000_000).unwrap();
        let gfx = Graphics::new_with_factory(
            Encoder::Nvenc(rate),
            Arc::new(AtomicU32::new(60)),
            Arc::new(MockFactory {
                fail_encode: true,
                log,
            }),
            Arc::new(move || *clk_now.lock().unwrap()),
        );
        negotiate(
            &gfx,
            vec![CapabilitySet::V10 {
                flags: CapabilitiesV10Flags::empty(),
            }],
        );
        let frame = test_bitmap(64, 64, 0x44);
        let (sub, rendered, msgs) = gfx
            .prepare_frame_at(
                &crate::SubmitFrame::Bitmap(&frame),
                None,
                *now.lock().unwrap(),
            )
            .unwrap();
        assert!(matches!(sub, Submission::Sent));
        assert!(rendered.is_some());
        let pdus = decode_svc_gfx(msgs);
        assert!(pdus.iter().any(|p| matches!(
            p,
            GfxPdu::WireToSurface1(w) if w.codec_id == Codec1Type::ClearCodec
        )));
    }

    #[test]
    fn sans_io_egfx_last_fragment_backpressure_and_bitrate_feedback() {
        let t0 = Instant::now();
        let now = Arc::new(Mutex::new(t0));
        let clk_now = now.clone();
        let log = Arc::new(Mutex::new(MockLog::default()));
        let rate = NonZeroU32::new(8_000_000).unwrap();
        let gfx = Graphics::new_with_factory(
            Encoder::Nvenc(rate),
            Arc::new(AtomicU32::new(60)),
            Arc::new(MockFactory {
                fail_encode: false,
                log: log.clone(),
            }),
            Arc::new(move || *clk_now.lock().unwrap()),
        );
        negotiate(
            &gfx,
            vec![CapabilitySet::V10 {
                flags: CapabilitiesV10Flags::empty(),
            }],
        );
        let mut bridge = gfx.dvc_bridge();
        let frame = test_bitmap(64, 64, 0x55);

        // 1. Holding returned messages (LastFragment alive) keeps `queued` set -> Busy.
        *now.lock().unwrap() = t0 + Duration::from_secs(2);
        let (sub, _, held_msgs) = gfx
            .prepare_frame_at(
                &crate::SubmitFrame::Bitmap(&frame),
                None,
                *now.lock().unwrap(),
            )
            .unwrap();
        assert!(matches!(sub, Submission::Sent));
        assert!(gfx.queued.load(Ordering::Acquire));
        let (sub_while_queued, _, empty) = gfx
            .prepare_frame_at(
                &crate::SubmitFrame::Bitmap(&frame),
                None,
                *now.lock().unwrap(),
            )
            .unwrap();
        assert!(matches!(sub_while_queued, Submission::Busy));
        assert!(empty.is_empty());

        // Dropping held_msgs drops LastFragment, clears queued, and wakes Notify.
        let woken = gfx.wake.notified();
        drop(held_msgs);
        assert!(!gfx.queued.load(Ordering::Acquire));
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(woken);

        // 2. Send frame 1 while frame 0 is unacked (in_flight reaches max_frames_in_flight = 2).
        let (sub1, _, msgs1) = gfx
            .prepare_frame_at(
                &crate::SubmitFrame::Bitmap(&frame),
                None,
                *now.lock().unwrap(),
            )
            .unwrap();
        assert!(matches!(sub1, Submission::Sent));
        drop(msgs1);
        let (sub_bp, _, _) = gfx
            .prepare_frame_at(
                &crate::SubmitFrame::Bitmap(&frame),
                None,
                *now.lock().unwrap(),
            )
            .unwrap();
        assert!(matches!(sub_bp, Submission::Busy));

        // Acknowledge frame 0 and frame 1 with slow (>100ms) delays.
        // Wait: Feedback::sent stored frame 1 most recently, so test 3 sequential slow acks!
        let ack = |bridge: &mut super::GfxDvcBridge, frame_id: u32, total: u32| {
            let pdu = encode_vec(&GfxPdu::FrameAcknowledge(FrameAcknowledgePdu {
                queue_depth: QueueDepth::AvailableBytes(0),
                frame_id,
                total_frames_decoded: total,
            }))
            .unwrap();
            bridge.process(1, &pdu).unwrap();
        };
        ack(&mut bridge, 0, 1);
        *now.lock().unwrap() += Duration::from_millis(200);
        ack(&mut bridge, 1, 2);

        // Two more slow send->ack cycles after frame 1's slow ack (3 slow acks total).
        for id in 2..4 {
            let (sub, _, msgs) = gfx
                .prepare_frame_at(
                    &crate::SubmitFrame::Bitmap(&frame),
                    None,
                    *now.lock().unwrap(),
                )
                .unwrap();
            assert!(matches!(sub, Submission::Sent));
            drop(msgs);
            *now.lock().unwrap() += Duration::from_millis(200);
            ack(&mut bridge, id, id + 1);
        }

        // Next frame must configure mock encoder with reduced 6_000_000 bps target.
        let (sub, _, msgs) = gfx
            .prepare_frame_at(
                &crate::SubmitFrame::Bitmap(&frame),
                None,
                *now.lock().unwrap(),
            )
            .unwrap();
        assert!(matches!(sub, Submission::Sent));
        drop(msgs);
        assert_eq!(log.lock().unwrap().bitrates.last().copied(), Some(6_000_000));
    }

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
