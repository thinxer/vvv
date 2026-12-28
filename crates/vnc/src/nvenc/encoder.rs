// SPDX-License-Identifier: MIT
use super::convert::{Coeffs, Planes, bgrx_to_yuv};
use super::{
    Chroma, EncodeTimings, EncodedFrame, EncodedTile, EncoderConfig, Primaries, TileLayout,
    Transfer, VideoEncoder,
};
use crate::video::ScanoutBuffer;
use anyhow::{Result, bail, ensure};
use apple_screen_sharing::capture::Frame;
use std::sync::mpsc;
use std::time::{Duration, Instant};

mod nvidia;
use nvidia::Nvidia;

/// Longest gap between coded pictures. The viewer FIRs ("No video displayed timeout") after
/// ~5 s without video, which a static screen would otherwise trigger.
const HEARTBEAT: Duration = Duration::from_secs(1);

/// Refresh the inactive LTR slot after this many coded inter frames once the previous mark is ACKed.
const LTR_MARK_INTERVAL: u32 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PicKind {
    Idr,
    Intra,
    Inter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TilePic {
    pub(super) tile: usize,
    pub(super) kind: PicKind,
    pub(super) ltr_mark_slot: Option<u8>,
    pub(super) ltr_use_slot: Option<u8>,
}

/// 2-slot ping-pong LTR tracker for single-tile HEVC streams.
/// Never overwrites the viewer-acknowledged slot while a newer candidate is in flight.
#[derive(Debug, Default)]
struct LtrState {
    enabled: bool,
    acked: Option<u8>,
    in_flight: Option<u8>,
    refresh_pending: bool,
    /// Consecutive LTR refresh frames emitted without a confirming DonAck yet.
    /// Allows one retry from the still-valid `acked` slot before escalating a 3rd SLI to IDR.
    unconfirmed_refreshes: u8,
    frames_since_mark: u32,
}

impl LtrState {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Default::default()
        }
    }

    fn reset_for_idr(&mut self) {
        self.acked = None;
        self.in_flight = None;
        self.refresh_pending = false;
        self.unconfirmed_refreshes = 0;
        self.frames_since_mark = 0;
    }

    fn on_idr(&mut self) -> Option<u8> {
        self.reset_for_idr();
        if !self.enabled {
            return None;
        }
        self.in_flight = Some(0);
        Some(0)
    }

    fn confirm(&mut self, slot: u8) {
        if !self.enabled || slot >= 2 {
            return;
        }
        self.acked = Some(slot);
        self.unconfirmed_refreshes = 0;
        if self.in_flight == Some(slot) {
            self.in_flight = None;
        }
    }

    /// Returns `true` if an LTR refresh can be scheduled, or `false` if the caller must fall back to IDR.
    fn request_refresh(&mut self) -> bool {
        if self.enabled && self.acked.is_some() && self.unconfirmed_refreshes < 2 {
            self.refresh_pending = true;
            true
        } else {
            false
        }
    }

    fn plan_inter(&mut self) -> (Option<u8>, Option<u8>) {
        if !self.enabled {
            return (None, None);
        }
        if self.refresh_pending {
            self.refresh_pending = false;
            if let Some(use_slot) = self.acked {
                // Always mark the other slot on a refresh frame so its DonAck confirms recovery,
                // leaving `use_slot` untouched so one lost refresh can retry before IDR escalation.
                let next = 1 - use_slot;
                self.in_flight = Some(next);
                self.unconfirmed_refreshes = self.unconfirmed_refreshes.saturating_add(1);
                self.frames_since_mark = 0;
                return (Some(next), Some(use_slot));
            }
        }
        self.frames_since_mark = self.frames_since_mark.saturating_add(1);
        if self.in_flight.is_some() && self.frames_since_mark >= LTR_MARK_INTERVAL * 2 {
            // The in-flight LTR frame was likely lost; allow re-marking the unacked slot.
            self.in_flight = None;
        }
        if self.in_flight.is_none() && self.frames_since_mark >= LTR_MARK_INTERVAL {
            let next = match self.acked {
                Some(0) => 1,
                _ => 0,
            };
            self.in_flight = Some(next);
            self.frames_since_mark = 0;
            return (Some(next), None);
        }
        (None, None)
    }
}

struct RateState {
    current: Option<u64>,
    pending: Option<u64>,
    changed_at: Option<Instant>,
    min_interval: Duration,
}

impl RateState {
    fn take_due(&mut self) -> Option<u64> {
        let bps = self.pending?;
        if self.current == Some(bps) {
            self.pending = None;
            return None;
        }
        let decreasing = self.current.is_some_and(|cur| bps < cur);
        if !decreasing
            && self
                .changed_at
                .is_some_and(|t| t.elapsed() < self.min_interval)
        {
            return None;
        }
        self.pending = None;
        self.current = Some(bps);
        self.changed_at = Some(Instant::now());
        Some(bps)
    }
}

// The encoder owns the CUDA primary context reference. NVENC calls are serialized by &mut self.
unsafe impl Send for NvencEncoder {}

pub struct NvencEncoder {
    handle: Nvidia,
    layout: TileLayout,
    full_range: bool,
    chroma: Chroma,
    hdr: bool,
    coeffs: Coeffs,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    rate: RateState,
    refresh: bool,
    ltr: LtrState,
    seq: u64,
    coded_frames: u64,
    last_coded: Instant,
    output: Option<mpsc::Sender<Result<EncodedFrame>>>,
}

impl NvencEncoder {
    pub(crate) fn with_layout(layout: TileLayout, cfg: &EncoderConfig) -> Result<Self> {
        ensure!(
            layout.width % 2 == 0
                && layout.height % 2 == 0
                && layout.tile_rows(layout.tile_count - 1) >= 2,
            "NVENC requires even HEVC tiles"
        );
        ensure!(
            cfg.color.transfer != Transfer::Pq
                || (cfg.color.primaries == Primaries::Bt2020 && cfg.color.full_range),
            "PQ encoding requires BT.2020 primaries and full-range YCbCr"
        );
        let handle = Nvidia::open(layout, cfg)?;
        let ltr = LtrState::new(handle.ltr_enabled());
        Ok(Self {
            handle,
            layout,
            full_range: cfg.color.full_range,
            chroma: cfg.chroma,
            hdr: cfg.color.transfer == Transfer::Pq,
            coeffs: Coeffs::bt709(cfg.color.full_range),
            y: Vec::new(),
            u: Vec::new(),
            v: Vec::new(),
            rate: RateState {
                current: cfg.bitrate_bps,
                pending: None,
                changed_at: None,
                min_interval: Duration::from_secs(1),
            },
            refresh: true,
            ltr,
            seq: 0,
            coded_frames: 0,
            last_coded: Instant::now(),
            output: None,
        })
    }

    fn plan_pics(&mut self, changed: u8, heartbeat: bool) -> Vec<TilePic> {
        if self.refresh {
            self.refresh = false;
            let ltr_mark_slot = self.ltr.on_idr();
            return (0..self.layout.tile_count)
                .map(|tile| TilePic {
                    tile,
                    kind: if tile == 0 { PicKind::Idr } else { PicKind::Intra },
                    ltr_mark_slot: (tile == 0).then_some(ltr_mark_slot).flatten(),
                    ltr_use_slot: None,
                })
                .collect();
        }
        if changed == 0 && !heartbeat && !self.ltr.refresh_pending {
            return Vec::new();
        }
        let (ltr_mark_slot, ltr_use_slot) = self.ltr.plan_inter();
        (0..self.layout.tile_count)
            .map(|tile| TilePic {
                tile,
                kind: PicKind::Inter,
                ltr_mark_slot: (tile == 0).then_some(ltr_mark_slot).flatten(),
                ltr_use_slot: (tile == 0).then_some(ltr_use_slot).flatten(),
            })
            .collect()
    }

    fn encode_frame(
        &mut self,
        frame: &Frame<ScanoutBuffer>,
        pics: &[TilePic],
        mut meta: EncodedFrame,
    ) -> Result<()> {
        let start = Instant::now();
        let width = self.layout.width as usize;
        // HDR handles both SDR GPU sources and native PQ through PqFrame.
        let sdr_gpu = frame.buffer.is_gpu() && !self.hdr;
        let subsampling = if self.chroma == Chroma::Yuv420 { 2 } else { 1 };
        use cuda_scanout::buffer::Format;
        let wanted = if self.chroma == Chroma::Yuv444 {
            Format::Yuv444
        } else {
            Format::Nv12
        };
        let planes = if self.full_range && !self.hdr {
            frame.buffer.video_planes(wanted)
        } else {
            None
        };
        let mut pq = self
            .hdr
            .then(|| cuda_scanout::hdr::PqFrame::new(&frame.buffer));
        if !sdr_gpu && pq.is_none() && planes.is_none() {
            let pixels = width * self.layout.height as usize;
            let chroma_pixels = if self.chroma == Chroma::Yuv444 {
                pixels
            } else {
                pixels / 4
            };
            if self.y.len() != pixels {
                self.y.resize(pixels, 0);
                self.u.resize(chroma_pixels, 0);
                self.v.resize(chroma_pixels, 0);
            }
            frame.buffer.with_read(|pixels| {
                bgrx_to_yuv(
                    pixels.bytes(),
                    pixels.stride,
                    width,
                    self.layout.height as usize,
                    self.chroma,
                    &self.coeffs,
                    Planes {
                        y: &mut self.y,
                        u: &mut self.u,
                        v: &mut self.v,
                        y_stride: width,
                        c_stride: width / subsampling,
                    },
                )
            })?;
        }
        meta.timings.convert = start.elapsed();
        // Queue only this frame. NVENC sees one HEVC sequence in planner order,
        // and each strip owns its input and output until its bitstream is read.
        if sdr_gpu {
            for pic in pics {
                meta.timings.convert += self.handle.submit_tile(
                    &frame.buffer,
                    pic,
                    self.layout.tile_y(pic.tile),
                    self.full_range,
                )?;
            }
        } else if let Some(video) = planes {
            let n = width * self.layout.height as usize;
            let (luma, chroma) = video.split_at(n);
            for pic in pics {
                let start = self.layout.tile_y(pic.tile) as usize * width;
                let rows = self.layout.tile_rows(pic.tile) as usize;
                let (u, v) = if self.chroma == Chroma::Yuv444 {
                    let (u, v) = chroma.split_at(n);
                    (&u[start..], Some(&v[start..]))
                } else {
                    (&chroma[start / 2..], None)
                };
                self.handle
                    .submit_planes(&luma[start..], u, v, rows, pic, pic.tile)?;
            }
        }
        for pic in pics {
            let data = if sdr_gpu || planes.is_some() {
                self.handle.finish(pic.tile)?
            } else if let Some(source) = &mut pq {
                let (data, converted) = self.handle.encode_pq(
                    source,
                    self.layout.tile_y(pic.tile),
                    self.layout.tile_rows(pic.tile),
                    pic,
                )?;
                meta.timings.convert += converted;
                data
            } else {
                let offset = self.layout.tile_y(pic.tile) as usize * width;
                self.handle.encode(
                    &self.y[offset..],
                    &self.u[offset / (subsampling * subsampling)..],
                    &self.v[offset / (subsampling * subsampling)..],
                    self.layout.tile_rows(pic.tile) as usize,
                    pic,
                )?
            };
            meta.tiles.push(EncodedTile {
                index: pic.tile as u8,
                keyframe: pic.kind != PicKind::Inter,
                ltr_refresh: pic.ltr_use_slot.is_some(),
                ltr_mark_slot: pic.ltr_mark_slot,
                data,
            });
        }
        // Tile input conversion and submission can alternate within a frame.
        meta.timings.encode = start.elapsed() - meta.timings.convert;
        if let Some(tx) = &self.output {
            tx.send(Ok(meta))
                .map_err(|_| anyhow::anyhow!("HP sender stopped"))?;
        }
        Ok(())
    }
}

impl VideoEncoder for NvencEncoder {
    type Frame = Frame<ScanoutBuffer>;

    fn layout(&self) -> TileLayout {
        self.layout
    }

    fn request_keyframe(&mut self, _tile: Option<usize>) {
        self.refresh = true;
        self.ltr.reset_for_idr();
    }

    fn request_refresh(&mut self) {
        if self.refresh {
            return;
        }
        if self.ltr.request_refresh() {
            tracing::debug!(acked = ?self.ltr.acked, "scheduling NVENC LTR refresh");
        } else {
            tracing::debug!(
                enabled = self.ltr.enabled,
                acked = ?self.ltr.acked,
                unconfirmed = self.ltr.unconfirmed_refreshes,
                "escalating refresh to NVENC IDR"
            );
            self.request_keyframe(None);
        }
    }

    fn confirm_ltr(&mut self, slot: u8) {
        self.ltr.confirm(slot);
    }

    fn set_bitrate(&mut self, bps: u64) {
        self.rate.pending = Some(bps);
    }

    fn set_fps(&mut self, fps: u32) {
        if let Err(e) = self.handle.set_fps(fps) {
            tracing::warn!(fps, "NVENC frame rate change failed: {e:#}");
        }
    }

    fn submit(&mut self, frame: &Self::Frame) -> Result<()> {
        let b = &frame.buffer;
        if (b.width, b.height) != (self.layout.width, self.layout.height) {
            bail!(
                "frame {}x{} doesn't match encoder {:?}",
                b.width,
                b.height,
                self.layout
            );
        }
        let changed = self.layout.tiles_touched(&frame.damage);
        if let Some(bps) = self.rate.take_due()
            && let Err(e) = self.handle.rate(bps.min(u32::MAX as u64) as u32)
        {
            tracing::warn!(bps, "NVENC bitrate change failed: {e:#}");
        }
        let seq = self.seq;
        self.seq += 1;
        let changed_tiles = std::array::from_fn(|t| changed & (1 << t) != 0);
        let heartbeat = self.last_coded.elapsed() >= HEARTBEAT;
        let pics = self.plan_pics(changed, heartbeat);
        if pics.is_empty() {
            return Ok(());
        }
        let meta = EncodedFrame {
            seq,
            changed_tiles,
            tiles: Vec::new(),
            timings: EncodeTimings::default(),
            presented: frame.presented,
            frame_size: (self.layout.width as u16, self.layout.height as u16),
        };
        if let Err(e) = self.encode_frame(frame, &pics, meta) {
            self.refresh = true;
            return Err(e);
        }
        self.coded_frames += 1;
        self.last_coded = Instant::now();
        Ok(())
    }

    fn coded_frames(&self) -> u64 {
        self.coded_frames
    }

    fn wants_frame(&self) -> bool {
        self.refresh || self.ltr.refresh_pending || self.last_coded.elapsed() >= HEARTBEAT
    }

    fn wants_refinement(&self) -> bool {
        self.handle.needs_refinement()
    }

    fn set_stream_output(&mut self, tx: mpsc::Sender<Result<EncodedFrame>>) {
        self.output = Some(tx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_coalesces_increases_but_applies_decreases_immediately() {
        let mut r = RateState {
            current: Some(20_000_000),
            pending: Some(20_000_000),
            changed_at: None,
            min_interval: Duration::from_secs(10),
        };
        assert_eq!(r.take_due(), None);

        r.pending = Some(25_000_000);
        assert_eq!(r.take_due(), Some(25_000_000));

        // Increase within min_interval is deferred.
        r.pending = Some(30_000_000);
        assert_eq!(r.take_due(), None);

        // Decrease applies immediately.
        r.pending = Some(15_000_000);
        assert_eq!(r.take_due(), Some(15_000_000));
    }

    #[test]
    fn ltr_ping_pong_falls_back_before_ack_and_refreshes_after_ack() {
        let mut ltr = LtrState::new(true);
        // Before any ACK, refresh falls back to IDR.
        assert!(!ltr.request_refresh());
        assert_eq!(ltr.on_idr(), Some(0));
        assert!(!ltr.request_refresh());

        // Once slot 0 is ACKed, SLI schedules an LTR refresh using slot 0 and marking slot 1.
        ltr.confirm(0);
        assert!(ltr.request_refresh());
        assert_eq!(ltr.plan_inter(), (Some(1), Some(0)));

        // One lost LTR refresh retries compactly from intact slot 0; a 3rd unacked SLI escalates to IDR.
        assert!(ltr.request_refresh());
        assert_eq!(ltr.plan_inter(), (Some(1), Some(0)));
        assert!(!ltr.request_refresh());

        // Once slot 1 is ACKed, recovery is confirmed and the next SLI uses slot 1 and marks slot 0.
        ltr.confirm(1);
        assert!(ltr.request_refresh());
        assert_eq!(ltr.plan_inter(), (Some(0), Some(1)));
    }
}

#[cfg(test)]
mod bench;
