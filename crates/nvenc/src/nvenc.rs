// SPDX-License-Identifier: MIT
use super::convert::{Coeffs, Planes, bgrx_to_yuv};
use super::{
    Chroma, EncodeTimings, EncodedFrame, EncodedTile, EncoderConfig, Primaries, StripPart,
    TileLayout, Transfer, VideoEncoder,
};
use anyhow::{Result, bail, ensure};
use apple_screen_sharing::{capture::Frame, hp::packetizer};
use cuda_scanout::buffer::DmabufBuffer;
use std::sync::mpsc;
use std::time::{Duration, Instant};

mod nvidia;
use nvidia::Nvidia;

/// Longest gap between coded pictures. The viewer FIRs ("No video displayed timeout") after
/// ~5 s without video, which a static screen would otherwise trigger.
const HEARTBEAT: Duration = Duration::from_secs(1);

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
                || (cfg.color.primaries == Primaries::DisplayP3 && !cfg.color.full_range),
            "PQ encoding requires P3-D65 primaries and limited-range YCbCr"
        );
        let handle = Nvidia::open(layout, cfg)?;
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
            seq: 0,
            coded_frames: 0,
            last_coded: Instant::now(),
            output: None,
        })
    }

    fn plan_pics(&mut self, changed: u8, heartbeat: bool) -> Vec<TilePic> {
        if self.refresh {
            self.refresh = false;
            return (0..self.layout.tile_count)
                .map(|tile| TilePic {
                    tile,
                    kind: if tile == 0 { PicKind::Idr } else { PicKind::Intra },
                })
                .collect();
        }
        if changed == 0 && !heartbeat {
            return Vec::new();
        }
        (0..self.layout.tile_count)
            .map(|tile| TilePic {
                tile,
                kind: PicKind::Inter,
            })
            .collect()
    }

    fn encode_frame(
        &mut self,
        frame: &Frame<DmabufBuffer>,
        pics: &[TilePic],
        mut meta: EncodedFrame,
    ) -> Result<()> {
        let start = Instant::now();
        let width = self.layout.width as usize;
        let gpu = frame.buffer.is_gpu() && !self.hdr;
        let subsampling = if self.chroma == Chroma::Yuv420 { 2 } else { 1 };
        let pq = self.hdr.then(|| frame.buffer.p3_pq10()).transpose()?;
        if !gpu && pq.is_none() {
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
        let start = Instant::now();
        // Queue only this frame. NVENC sees one HEVC sequence in planner order,
        // and each strip owns its input and output until its bitstream is read.
        if gpu {
            for pic in pics {
                self.handle.submit_tile(
                    &frame.buffer,
                    pic,
                    self.layout.tile_y(pic.tile),
                    self.full_range,
                )?;
            }
        }
        let stream = self.output.as_ref().filter(|_| gpu);
        let mut refresh = false;
        for (i, pic) in pics.iter().enumerate() {
            let data = if gpu {
                self.handle.finish(pic.tile)?
            } else if let Some(rgb) = &pq {
                let offset = self.layout.tile_y(pic.tile) as usize * width;
                self.handle.encode_pq(
                    &rgb[offset..],
                    self.layout.tile_rows(pic.tile) as usize,
                    pic.kind,
                )?
            } else {
                let offset = self.layout.tile_y(pic.tile) as usize * width;
                self.handle.encode(
                    &self.y[offset..],
                    &self.u[offset / (subsampling * subsampling)..],
                    &self.v[offset / (subsampling * subsampling)..],
                    self.layout.tile_rows(pic.tile) as usize,
                    pic.kind,
                )?
            };
            let tile = EncodedTile {
                index: pic.tile as u8,
                keyframe: pic.kind != PicKind::Inter,
                data,
            };
            if let Some(tx) = stream {
                if i == 0 {
                    refresh = packetizer::split_annexb(&tile.data)
                        .into_iter()
                        .any(packetizer::is_irap);
                }
                let mut part = meta.clone();
                part.strip = Some(StripPart {
                    first: i == 0,
                    last: i + 1 == pics.len(),
                    refresh,
                });
                part.tiles.push(tile);
                part.timings.encode = start.elapsed();
                tx.send(Ok(part))
                    .map_err(|_| anyhow::anyhow!("HP sender stopped"))?;
            } else {
                meta.tiles.push(tile);
            }
        }
        meta.timings.encode = start.elapsed();
        if stream.is_none()
            && let Some(tx) = &self.output
        {
            let _ = tx.send(Ok(meta));
        }
        Ok(())
    }
}

impl VideoEncoder for NvencEncoder {
    type Frame = Frame<DmabufBuffer>;

    fn layout(&self) -> TileLayout {
        self.layout
    }

    fn request_keyframe(&mut self, _tile: Option<usize>) {
        self.refresh = true;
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
            strip: None,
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
        self.refresh || self.last_coded.elapsed() >= HEARTBEAT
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
}
