// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
//! Backend-independent plumbing for the tiled sequence: picture planning,
//! keyframe requests, bitrate coalescing and in-order delivery of submitted frames.

use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use super::plan::{Planner, TilePic};
use super::{EncodeTimings, EncodedFrame, EncoderConfig, TileLayout};
use crate::capture::Frame;

pub(super) trait Backend {
    /// Starts coding `pics` (in order) from `frame`. `meta` is the result to complete: the
    /// backend fills in `tiles`, `timings.convert` and `timings.encode`.
    fn submit(&mut self, frame: &Frame, pics: &[TilePic], meta: EncodedFrame) -> Result<()>;
    /// The oldest finished submission.
    fn receive(&mut self, timeout: Option<Duration>) -> Result<Option<EncodedFrame>>;
    /// Applies a new total bitrate.
    fn set_bitrate(&mut self, bps: u64);
    /// Updates the encoder frame rate hint without forcing a keyframe.
    fn set_fps(&mut self, _fps: u32) {}
}

/// Longest gap between coded pictures. The viewer FIRs ("No video displayed timeout") after
/// ~5 s without video, which a static screen would otherwise trigger.
const HEARTBEAT: Duration = Duration::from_secs(1);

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

pub(super) struct Tiles<B> {
    pub(super) backend: B,
    layout: TileLayout,
    planner: Planner,
    rate: RateState,
    seq: u64,
    coded_frames: u64,
    /// In submission order: `Some` for frames with nothing to code, `None` while the backend
    /// works on a frame. Unused once an output channel is set.
    pending: VecDeque<Option<EncodedFrame>>,
    output: Option<mpsc::Sender<Result<EncodedFrame>>>,
    last_coded: Instant,
}

impl<B: Backend> Tiles<B> {
    /// `rate_interval`: minimum spacing of bitrate changes.
    pub(super) fn new(
        backend: B,
        layout: TileLayout,
        cfg: &EncoderConfig,
        per_tile_skip: bool,
        rate_interval: Duration,
    ) -> Result<Self> {
        Ok(Self {
            backend,
            layout,
            planner: Planner::with_count(per_tile_skip, layout.tile_count),
            rate: RateState {
                current: cfg.bitrate_bps,
                pending: None,
                changed_at: None,
                min_interval: rate_interval,
            },
            seq: 0,
            coded_frames: 0,
            pending: VecDeque::new(),
            output: None,
            last_coded: Instant::now(),
        })
    }

    pub(super) fn layout(&self) -> TileLayout {
        self.layout
    }

    pub(super) fn request_keyframe(&mut self, tile: Option<usize>) {
        self.planner.request_keyframe(tile);
    }

    pub(super) fn set_bitrate(&mut self, bps: u64) {
        self.rate.pending = Some(bps);
    }

    pub(super) fn set_fps(&mut self, fps: u32) {
        self.backend.set_fps(fps);
    }

    pub(super) fn wants_frame(&self) -> bool {
        self.planner.keyframe_pending() || self.last_coded.elapsed() >= HEARTBEAT
    }

    pub(super) fn pending(&self) -> usize {
        self.pending.len()
    }

    pub(super) fn coded_frames(&self) -> u64 {
        self.coded_frames
    }

    /// Sends coded frames to `tx` as soon as they finish; frames with nothing coded are
    /// dropped. `receive` then returns nothing.
    pub(super) fn set_output(&mut self, tx: mpsc::Sender<Result<EncodedFrame>>) {
        self.output = Some(tx);
    }

    pub(super) fn submit(&mut self, frame: &Frame) -> Result<()> {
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
        if let Some(bps) = self.rate.take_due() {
            self.backend.set_bitrate(bps);
        }
        let seq = self.seq;
        self.seq += 1;
        let changed_tiles = std::array::from_fn(|t| changed & (1 << t) != 0);
        if self.last_coded.elapsed() >= HEARTBEAT {
            self.planner.request_heartbeat();
        }
        let pics = self.planner.plan(changed);
        let frame_size = (self.layout.width as u16, self.layout.height as u16);
        let meta = EncodedFrame {
            strip: None,
            seq,
            changed_tiles,
            tiles: Vec::new(),
            timings: EncodeTimings::default(),
            presented: frame.presented,
            frame_size,
        };
        if pics.is_empty() {
            if self.output.is_none() {
                self.pending.push_back(Some(meta));
            }
            return Ok(());
        }
        if let Err(e) = self.backend.submit(frame, &pics, meta) {
            self.planner.request_keyframe(None);
            return Err(e);
        }
        self.coded_frames += 1;
        self.last_coded = Instant::now();
        if let Some(tx) = &self.output {
            while let Some(f) = self.backend.receive(Some(Duration::ZERO))? {
                let _ = tx.send(Ok(f));
            }
        } else {
            self.pending.push_back(None);
        }
        Ok(())
    }

    pub(super) fn receive(&mut self, timeout: Option<Duration>) -> Result<Option<EncodedFrame>> {
        let Some(front) = self.pending.front_mut() else {
            return Ok(None);
        };
        if let Some(f) = front.take() {
            self.pending.pop_front();
            return Ok(Some(f));
        }
        match self.backend.receive(timeout) {
            Ok(Some(f)) => {
                self.pending.pop_front();
                Ok(Some(f))
            }
            Ok(None) => Ok(None),
            Err(e) => {
                self.pending.pop_front();
                self.planner.request_keyframe(None);
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_state_applies_decreases_immediately_and_throttles_increases() {
        let mut r = RateState {
            current: Some(20_000_000),
            pending: Some(25_000_000),
            changed_at: Some(Instant::now()),
            min_interval: Duration::from_secs(1),
        };
        // Increases within min_interval are deferred.
        assert_eq!(r.take_due(), None);

        // Decreases apply immediately without waiting for min_interval.
        r.pending = Some(14_000_000);
        assert_eq!(r.take_due(), Some(14_000_000));
        assert_eq!(r.current, Some(14_000_000));

        // Subsequent increases are still throttled.
        r.pending = Some(18_000_000);
        assert_eq!(r.take_due(), None);
    }

    struct MockBackend {
        submitted: VecDeque<EncodedFrame>,
    }

    impl Backend for MockBackend {
        fn submit(
            &mut self,
            _frame: &Frame,
            _pics: &[TilePic],
            meta: EncodedFrame,
        ) -> Result<()> {
            self.submitted.push_back(meta);
            Ok(())
        }

        fn receive(&mut self, _timeout: Option<Duration>) -> Result<Option<EncodedFrame>> {
            Ok(self.submitted.pop_front())
        }

        fn set_bitrate(&mut self, _bps: u64) {}
    }

    #[test]
    fn coded_frames_counts_only_non_skipped_submissions() {
        let layout = TileLayout::single(64, 64);
        let mut tiles = Tiles::new(
            MockBackend {
                submitted: VecDeque::new(),
            },
            layout,
            &EncoderConfig::default(),
            false,
            Duration::from_secs(1),
        )
        .unwrap();
        let (tx, rx) = mpsc::channel();
        tiles.set_output(tx);

        let now = Instant::now();
        let make_frame = |seq, damage| Frame {
            seq,
            buffer: std::sync::Arc::new(
                crate::capture::DmabufBuffer::from_bgrx(64, 64, vec![0; 64 * 64 * 4]).unwrap(),
            ),
            damage,
            presented: None,
            requested_at: now,
            ready_at: now,
        };

        // First frame forces a keyframe refresh even with empty damage -> coded_frames == 1.
        tiles.submit(&make_frame(1, Vec::new())).unwrap();
        assert_eq!(tiles.coded_frames(), 1);
        assert!(rx.try_recv().is_ok());

        // Second frame with no damage is skipped -> coded_frames remains 1.
        tiles.submit(&make_frame(2, Vec::new())).unwrap();
        assert_eq!(tiles.coded_frames(), 1);
        assert!(rx.try_recv().is_err());

        // Third frame with damage codes -> coded_frames == 2.
        tiles
            .submit(&make_frame(
                3,
                vec![super::super::Rect {
                    x: 0,
                    y: 0,
                    width: 16,
                    height: 16,
                }],
            ))
            .unwrap();
        assert_eq!(tiles.coded_frames(), 2);
        assert!(rx.try_recv().is_ok());
    }
}
