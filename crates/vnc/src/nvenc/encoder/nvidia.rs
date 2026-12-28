// SPDX-License-Identifier: MIT
//! Single, synchronous HEVC picture sequence. CUDA and NVENC are loaded only on use.
use anyhow::{Context, Result, ensure};
use cuda_scanout::hdr::{PqFrame, PqSurface, ScrollHints};
use std::time::{Duration, Instant};
use vvv_nvenc_driver::{
    BitstreamBuffer, EncodeInput, HevcLtrParams, InputBuffer, MappedResource, PictureParams,
    RegisteredResource, Session, guid, sys::*,
};

const HEVC_PRESET: GUID = guid::PRESET_P4;
const HEVC_TUNING: NV_ENC_TUNING_INFO = NV_ENC_TUNING_INFO_LOW_LATENCY;
const HIGH_RATE_PIXELS_PER_SEC: u64 = 3840 * 2160 * 60;
const MIN_QP_INTRA: u32 = 18;
const MIN_QP_INTER: u32 = 20;

fn select_preset(width: u32, height: u32, fps: u32) -> (GUID, NV_ENC_TUNING_INFO, &'static str) {
    let pps = u64::from(width) * u64::from(height) * u64::from(fps);
    if pps > HIGH_RATE_PIXELS_PER_SEC {
        (guid::PRESET_P1, NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY, "P1")
    } else {
        (HEVC_PRESET, HEVC_TUNING, "P4")
    }
}

/// At very low rates NVENC can spend several hundred milliseconds of
/// video on a single inter picture even with a one-frame VBV. Limit peak
/// inter quality progressively below 0.3 bits/pixel/s. Keep intra, tiled
/// streams and normal desktop rates unchanged.
fn inter_qp_floor(bitrate: u32, pixels: u64, tiles: u32) -> u32 {
    if tiles != 1 || pixels == 0 {
        return MIN_QP_INTER;
    }
    let per_pixel = u64::from(bitrate) * 100 / pixels;
    MIN_QP_INTER + 30_u64.saturating_sub(per_pixel).min(22) as u32
}

// Full-resolution analysis competes with the encode for the frame interval.
// At 2752x2064p60 on GB10 it takes about 12 ms combined. Leave headroom
// for capture and avoid the extra pass on high-throughput streams.
fn full_analysis(scroll: bool, pixels: u64, fps: u32, bitrate: u32) -> bool {
    scroll && bitrate <= 8_000_000 && pixels * u64::from(fps) <= 3200 * 1800 * 60
}

/// At 30 Hz and above allow 1.5 frames, or 3 for shared tile budgets and
/// full-resolution two-pass HDR. A smaller VBV leaves bandwidth unused on
/// scrolling text in two-pass mode. Bound the buffer to 100 ms.
/// NVENC's VBV is a rate-control hint, not a hard per-picture size cap.
fn vbv_buffer_bits(bitrate: u32, fps: u32, shared_or_two_pass: bool) -> u32 {
    let fps = u64::from(fps.max(1));
    let half_frames = if fps < 30 { 2 } else { 3 };
    let half_frames = if shared_or_two_pass {
        2 * half_frames
    } else {
        half_frames
    };
    let bits = u64::from(bitrate);
    (bits * half_frames)
        .div_ceil(fps * 2)
        .min(bits.div_ceil(10)) as u32
}

fn apply_budget(rc: &mut NV_ENC_RC_PARAMS, bitrate: u32, fps: u32, tiles: u32, two_pass: bool) {
    let vbv = vbv_buffer_bits(bitrate, fps, tiles > 1 || two_pass);
    rc.averageBitRate = bitrate;
    rc.vbvBufferSize = vbv;
    rc.vbvInitialDelay = vbv;
    rc.multiPass = if two_pass {
        NV_ENC_TWO_PASS_FULL_RESOLUTION
    } else {
        NV_ENC_MULTI_PASS_DISABLED
    };
}

enum GpuSurface {
    Nv12(cuda_scanout::Nv12Surface),
    Yuv444(cuda_scanout::Yuv444Surface),
}

impl GpuSurface {
    fn pitch(&self) -> u32 {
        match self {
            Self::Nv12(s) => s.pitch(),
            Self::Yuv444(s) => s.pitch(),
        }
    }

    fn convert(
        &mut self,
        src: cuda_scanout::GpuSource,
        top: u32,
        color: cuda_scanout::ColorSpace,
        badge: Option<&cuda_scanout::overlay::Stamp>,
    ) -> Result<()> {
        match self {
            Self::Nv12(s) => s.convert(src, top, color, badge),
            Self::Yuv444(s) => s.convert(src, top, color, badge),
        }
    }
}

struct Slot {
    output: BitstreamBuffer,
    // Declare `mapped` -> `registered` -> `surface` so Drop runs unmap -> unregister -> cuMemFree.
    mapped: Option<MappedResource>,
    registered: Option<RegisteredResource>,
    surface: Option<GpuSurface>,
    pending: bool,
}

// PQ strips are encoded synchronously, so one registered input suffices
// for the entire sequence. Unregister before freeing its device memory.
struct PqInput {
    registered: RegisteredResource,
    surface: PqSurface,
    scroll: Option<ScrollHints>,
}

impl PqInput {
    fn new(
        driver: &Session,
        width: u32,
        height: u32,
        format: NV_ENC_BUFFER_FORMAT,
    ) -> Result<Self> {
        let surface = PqSurface::new(width, height, format == NV_ENC_BUFFER_FORMAT_YUV444_10BIT)?;
        let registered = driver.register_cuda_surface(
            surface.device_ptr(),
            width,
            height,
            surface.pitch(),
            format,
        )?;
        Ok(Self {
            registered,
            surface,
            scroll: None,
        })
    }

    fn prepare(
        &mut self,
        driver: &Session,
        source: &mut PqFrame<'_>,
        top: u32,
        rows: u32,
        pic: &super::TilePic,
    ) -> Result<MappedResource> {
        self.surface.convert_frame(source, top, rows)?;
        if let Some(scroll) = &mut self.scroll {
            // LTR recovery references an older picture. Start a new history.
            scroll.update(
                &self.surface,
                pic.kind == super::PicKind::Inter && pic.ltr_use_slot.is_none(),
            )?;
        }
        driver.map_input_resource(&self.registered)
    }
}

pub(super) struct Nvidia {
    format: NV_ENC_BUFFER_FORMAT,
    inputs: [Option<InputBuffer>; apple_screen_sharing::encode::TILE_COUNT],
    slots: [Slot; apple_screen_sharing::encode::TILE_COUNT],
    pq_input: Option<PqInput>,
    inactive_hints: Vec<u32>,
    tile_count: u32,
    ltr_enabled: bool,
    ltr_pts: [Option<u64>; 2],
    fps: u32,
    params: NV_ENC_INITIALIZE_PARAMS,
    config: NV_ENC_CONFIG,
    pts: u64,
    driver: Session,
}

impl Nvidia {
    pub(super) fn open(layout: super::TileLayout, cfg: &super::EncoderConfig) -> Result<Self> {
        // External hints must be enabled at session creation, before the
        // network controller knows the eventual bitrate. They reference the
        // preceding picture, which in strip mode belongs to a different tile.
        let rate =
            u64::from(layout.width) * u64::from(layout.height) * u64::from(cfg.fps.clamp(1, 240));
        if cfg.color.transfer == super::Transfer::Pq
            && layout.tile_count == 1
            && rate <= HIGH_RATE_PIXELS_PER_SEC
        {
            match Self::open_session(layout, cfg, true) {
                Ok(session) => return Ok(session),
                Err(error) => tracing::warn!(%error, "retrying HDR without external motion hints"),
            }
        }
        Self::open_session(layout, cfg, false)
    }

    fn open_session(
        layout: super::TileLayout,
        cfg: &super::EncoderConfig,
        scroll: bool,
    ) -> Result<Self> {
        let full_chroma = cfg.chroma == super::Chroma::Yuv444;
        let tile_count = u32::try_from(layout.tile_count)?;
        let fps = cfg.fps.clamp(1, 240);
        let driver = Session::open()?;
        let picture_rate = fps.saturating_mul(tile_count);
        let bitrate = u32::try_from(cfg.bitrate_bps.context("missing average bitrate")?)?;
        ensure!(picture_rate > 0 && bitrate > 0, "invalid encoder rate");
        let pixels = u64::from(layout.width) * u64::from(layout.height);
        let two_pass = full_analysis(scroll, pixels, fps, bitrate);
        let min_qp = inter_qp_floor(bitrate, pixels, tile_count);
        let ltr_enabled = tile_count == 1
            && driver
                .get_encode_caps(guid::CODEC_HEVC, NV_ENC_CAPS_NUM_MAX_LTR_FRAMES)
                .unwrap_or(0)
                >= 2;
        let (preset, tuning, preset_name) = select_preset(layout.width, layout.height, fps);
        let mut c = driver.preset_config(guid::CODEC_HEVC, preset, tuning)?;
        apply_budget(&mut c.rcParams, bitrate, fps, tile_count, two_pass);
        tracing::info!(
            preset = preset_name,
            tuning = if tuning == NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY {
                "ULTRA_LOW_LATENCY"
            } else {
                "LOW_LATENCY"
            },
            multipass = if two_pass { "FULL" } else { "DISABLED" },
            scroll_hints = scroll,
            chroma = if full_chroma { "444" } else { "420" },
            min_qp_i = MIN_QP_INTRA,
            min_qp_p = min_qp,
            bitrate_bps = ?cfg.bitrate_bps,
            fps,
            picture_rate,
            vbv_bits = c.rcParams.vbvBufferSize,
            ltr = ltr_enabled,
            "Apple HEVC encoder configuration"
        );
        c.profileGUID = if full_chroma {
            guid::PROFILE_HEVC_FREXT
        } else if cfg.color.transfer == super::Transfer::Pq {
            guid::PROFILE_HEVC_MAIN10
        } else {
            guid::PROFILE_HEVC_MAIN
        };
        c.gopLength = u32::MAX;
        c.frameIntervalP = 1;
        c.rcParams.set_enableLookahead(0);
        c.rcParams.set_zeroReorderDelay(1);
        c.rcParams.set_enableAQ(u32::from(
            u64::from(layout.width) * u64::from(layout.height) * u64::from(fps)
                <= HIGH_RATE_PIXELS_PER_SEC,
        ));
        c.rcParams.set_enableMinQP(1);
        c.rcParams.minQP = NV_ENC_QP {
            qpInterP: min_qp,
            qpInterB: MIN_QP_INTER,
            qpIntra: MIN_QP_INTRA,
        };
        c.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
        let hevc = unsafe { &mut c.encodeCodecConfig.hevcConfig };
        if cfg.color.transfer == super::Transfer::Pq {
            hevc.inputBitDepth = NV_ENC_BIT_DEPTH_10;
            hevc.outputBitDepth = NV_ENC_BIT_DEPTH_10;
        }
        hevc.idrPeriod = u32::MAX;
        hevc.maxNumRefFramesInDPB = 4;
        hevc.numRefL0 = NV_ENC_NUM_REF_FRAMES_4;
        if ltr_enabled {
            hevc.set_enableLTR(1);
            hevc.ltrNumFrames = 2;
            // LTR Per Picture mode: client controls marking via ltrMarkFrame/ltrMarkFrameIdx.
            hevc.ltrTrustMode = 0;
        }
        hevc.set_repeatSPSPPS(1);
        hevc.set_chromaFormatIDC(if full_chroma { 3 } else { 1 });
        let vui = &mut hevc.hevcVUIParameters;
        vui.videoSignalTypePresentFlag = 1;
        vui.videoFullRangeFlag = cfg.color.full_range.into();
        vui.colourDescriptionPresentFlag = 1;
        vui.colourPrimaries = match cfg.color.primaries {
            super::Primaries::Bt709 => 1,
            super::Primaries::Bt2020 => NV_ENC_VUI_COLOR_PRIMARIES_BT2020,
        };
        vui.transferCharacteristics = match cfg.color.transfer {
            super::Transfer::Srgb => 13,
            super::Transfer::Pq => 16,
        };
        vui.colourMatrix = match cfg.color.primaries {
            super::Primaries::Bt709 => NV_ENC_VUI_MATRIX_COEFFS_BT709,
            super::Primaries::Bt2020 => NV_ENC_VUI_MATRIX_COEFFS_BT2020_NCL,
        };
        let mut params = NV_ENC_INITIALIZE_PARAMS {
            version: RUST_NV_ENC_INITIALIZE_PARAMS_VER,
            encodeGUID: guid::CODEC_HEVC,
            presetGUID: preset,
            tuningInfo: tuning,
            encodeWidth: layout.width,
            encodeHeight: layout.tile_height,
            darWidth: layout.width,
            darHeight: layout.tile_height,
            frameRateNum: picture_rate,
            frameRateDen: 1,
            enablePTD: 1,
            ..Default::default()
        };
        if scroll {
            params.set_enableExternalMEHints(1);
            params.maxMEHintCountsPerBlock[0].set_numCandsPerBlk16x16(1);
        }
        driver.initialize_encoder(&params, &mut c)?;
        let mut slots = Vec::with_capacity(apple_screen_sharing::encode::TILE_COUNT);
        for _ in 0..apple_screen_sharing::encode::TILE_COUNT {
            slots.push(Slot {
                output: driver.create_bitstream_buffer()?,
                mapped: None,
                registered: None,
                surface: None,
                pending: false,
            });
        }
        let slots: [Slot; apple_screen_sharing::encode::TILE_COUNT] = slots
            .try_into()
            .unwrap_or_else(|_| unreachable!("exact TILE_COUNT slots"));
        let hdr = cfg.color.transfer == super::Transfer::Pq;
        let format = match (hdr, full_chroma) {
            (true, true) => NV_ENC_BUFFER_FORMAT_YUV444_10BIT,
            (true, false) => NV_ENC_BUFFER_FORMAT_YUV420_10BIT,
            (false, true) => NV_ENC_BUFFER_FORMAT_YUV444,
            (false, false) => NV_ENC_BUFFER_FORMAT_NV12,
        };
        let pq_input = if hdr {
            match PqInput::new(&driver, layout.width, layout.tile_height, format) {
                Ok(mut input) => {
                    if scroll {
                        input.scroll = Some(ScrollHints::new(&input.surface)?);
                    }
                    tracing::info!(format, ?cfg.color.primaries, "Apple HEVC using CUDA HDR conversion");
                    Some(input)
                }
                Err(e) if scroll => return Err(e),
                Err(e) => {
                    tracing::warn!("CUDA HDR input unavailable, using CPU conversion: {e:#}");
                    None
                }
            }
        } else {
            None
        };
        Ok(Self {
            format,
            pq_input,
            inactive_hints: Vec::new(),
            driver,
            inputs: std::array::from_fn(|_| None),
            slots,
            tile_count,
            ltr_enabled,
            ltr_pts: [None; 2],
            fps,
            config: c,
            params,
            pts: 0,
        })
    }

    pub(super) fn ltr_enabled(&self) -> bool {
        self.ltr_enabled
    }

    fn ensure_cpu_input(&mut self, index: usize) -> Result<&mut InputBuffer> {
        if self.inputs[index].is_none() {
            self.inputs[index] = Some(self.driver.create_input_buffer(
                self.params.encodeWidth,
                self.params.encodeHeight,
                self.format,
            )?);
        }
        Ok(self.inputs[index].as_mut().unwrap())
    }

    pub(super) fn rate(&mut self, bitrate: u32) -> Result<()> {
        ensure!(bitrate > 0, "invalid average bitrate");
        self.reconfigure(bitrate, self.fps)
    }

    pub(super) fn set_fps(&mut self, fps: u32) -> Result<()> {
        let fps = fps.clamp(1, 240);
        if fps != self.fps {
            self.reconfigure(self.config.rcParams.averageBitRate, fps)?;
        }
        Ok(())
    }

    fn reconfigure(&mut self, bitrate: u32, fps: u32) -> Result<()> {
        let mut params = self.params;
        params.frameRateNum = fps.saturating_mul(self.tile_count);
        let pixels = u64::from(params.encodeWidth) * u64::from(params.encodeHeight);
        let mut config = self.config;
        config.rcParams.minQP.qpInterP = inter_qp_floor(bitrate, pixels, self.tile_count);
        let two_pass = full_analysis(params.enableExternalMEHints() != 0, pixels, fps, bitrate);
        let previous = self.config.rcParams.multiPass == NV_ENC_TWO_PASS_FULL_RESOLUTION;
        apply_budget(
            &mut config.rcParams,
            bitrate,
            fps,
            self.tile_count,
            two_pass,
        );
        if let Err(error) = self.driver.reconfigure_encoder(&params, &mut config) {
            if two_pass == previous {
                return Err(error);
            }
            tracing::warn!(%error, "retrying NVENC rate change without changing pass count");
            apply_budget(
                &mut config.rcParams,
                bitrate,
                fps,
                self.tile_count,
                previous,
            );
            self.driver.reconfigure_encoder(&params, &mut config)?;
        } else if two_pass != previous {
            tracing::debug!(bitrate, fps, two_pass, "NVENC pass count changed");
        }
        self.fps = fps;
        self.params = params;
        self.config = config;
        Ok(())
    }

    pub(super) fn needs_refinement(&self) -> bool {
        // On the scrolling text fixture most overshoot has cleared by
        // QP 23. Never target a quantizer below the rate-control floor.
        let rc = &self.config.rcParams;
        rc.multiPass == NV_ENC_TWO_PASS_FULL_RESOLUTION
            && self.slots[0].output.last_qp() > rc.minQP.qpInterP.max(23)
    }

    pub(super) fn encode(
        &mut self,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        rows: usize,
        pic: &super::TilePic,
    ) -> Result<Vec<u8>> {
        self.submit_planes(y, u, Some(v), rows, pic, 0)?;
        self.finish(0)
    }

    // With no separate V plane, UV is already interleaved for NV12.
    pub(super) fn submit_planes(
        &mut self,
        y: &[u8],
        u: &[u8],
        v: Option<&[u8]>,
        rows: usize,
        pic: &super::TilePic,
        index: usize,
    ) -> Result<()> {
        ensure!(!self.slots[index].pending, "NVENC input still in use");
        let w = self.params.encodeWidth as usize;
        let h = self.params.encodeHeight as usize;
        let full_chroma = self.format == NV_ENC_BUFFER_FORMAT_YUV444;
        let chroma_size = rows * w / if full_chroma { 1 } else { 4 };
        ensure!(
            rows >= 2
                && rows <= h
                && rows % 2 == 0
                && y.len() >= rows * w
                && u.len() >= chroma_size
                && v.map_or(!full_chroma && u.len() >= 2 * chroma_size, |v| v.len()
                    >= chroma_size),
            "invalid HEVC tile planes"
        );
        let input = self.ensure_cpu_input(index)?;
        input.with_locked(|lock| {
            let pitch = lock.pitch();
            let total_rows = if full_chroma { 3 * h } else { h + h / 2 };
            let rows_buf = lock.bytes_mut(w, total_rows)?;
            // Each NV12 allocation has h luma rows and h/2 UV rows at the driver-supplied pitch.
            for i in 0..h {
                let off = i.min(rows - 1) * w;
                let dst_off = i * pitch;
                rows_buf[dst_off..dst_off + w].copy_from_slice(&y[off..off + w]);
            }
            let Some(v) = v else {
                for i in 0..h / 2 {
                    let off = i.min(rows / 2 - 1) * w;
                    let dst = (h + i) * pitch;
                    rows_buf[dst..dst + w].copy_from_slice(&u[off..off + w]);
                }
                return Ok(());
            };
            if full_chroma {
                for (plane, src) in [u, v].into_iter().enumerate() {
                    for i in 0..h {
                        let off = i.min(rows - 1) * w;
                        let dst_off = ((plane + 1) * h + i) * pitch;
                        rows_buf[dst_off..dst_off + w].copy_from_slice(&src[off..off + w]);
                    }
                }
            } else {
                for i in 0..h / 2 {
                    let off = i.min(rows / 2 - 1) * (w / 2);
                    let dst_off = (h + i) * pitch;
                    for x in 0..w / 2 {
                        rows_buf[dst_off + 2 * x] = u[off + x];
                        rows_buf[dst_off + 2 * x + 1] = v[off + x];
                    }
                }
            }
            Ok(())
        })?;
        let input = self.inputs[index].as_ref().unwrap();
        Self::encode_slot(
            &self.driver,
            &self.params,
            self.format,
            &mut self.pts,
            &mut self.ltr_pts,
            &mut self.slots[index],
            EncodeInput::Cpu(input),
            0,
            &[],
            pic,
        )
    }

    /// Encode a PQ strip as 10-bit full-range YCbCr with the BT.2020 NCL matrix.
    pub(super) fn encode_pq(
        &mut self,
        source: &mut PqFrame<'_>,
        top: u32,
        rows: u32,
        pic: &super::TilePic,
    ) -> Result<(Vec<u8>, Duration)> {
        let start = Instant::now();
        ensure!(
            rows >= 2 && rows <= self.params.encodeHeight && rows.is_multiple_of(2),
            "invalid PQ tile"
        );
        ensure!(!self.slots[0].pending, "NVENC PQ input still in use");
        // Fall back only before submission. A submitted picture must be
        // drained exactly once, including when the bitstream read fails.
        let mapped = match &mut self.pq_input {
            Some(input) => match input.prepare(&self.driver, source, top, rows, pic) {
                Ok(mapped) => Some((mapped, input.surface.pitch())),
                Err(e) if source.requires_cuda() => return Err(e),
                Err(e) => {
                    tracing::warn!("CUDA HDR input failed, switching to CPU conversion: {e:#}");
                    // Even the existing fallback must supply a table on
                    // every P picture once hints are enabled. refidx 31
                    // denotes an invalid candidate, with both end bits set.
                    if input.scroll.is_some() {
                        let blocks = self.params.encodeWidth.div_ceil(16)
                            * self.params.encodeHeight.div_ceil(16);
                        self.inactive_hints
                            .resize(blocks as usize, (3 << 30) | (31 << 22));
                    }
                    self.pq_input = None;
                    None
                }
            },
            None => None,
        };
        let (input, pitch) = if let Some((ref mapped, pitch)) = mapped {
            (EncodeInput::Mapped(mapped), pitch)
        } else {
            self.convert_pq_cpu(source.packed_strip(top, rows)?, rows as usize)?;
            (EncodeInput::Cpu(self.inputs[0].as_ref().unwrap()), 0)
        };
        let converted = start.elapsed();
        let hints = if pic.kind == super::PicKind::Inter {
            self.pq_input
                .as_ref()
                .and_then(|input| input.scroll.as_ref())
                .map_or(self.inactive_hints.as_slice(), ScrollHints::words)
        } else {
            &[]
        };
        Self::encode_slot(
            &self.driver,
            &self.params,
            self.format,
            &mut self.pts,
            &mut self.ltr_pts,
            &mut self.slots[0],
            input,
            pitch,
            hints,
            pic,
        )?;
        self.slots[0].mapped = mapped.map(|(resource, _)| resource);
        Ok((self.finish(0)?, converted))
    }

    fn convert_pq_cpu(&mut self, rgb: &[u32], rows: usize) -> Result<()> {
        let w = self.params.encodeWidth as usize;
        let h = self.params.encodeHeight as usize;
        let full = self.format == NV_ENC_BUFFER_FORMAT_YUV444_10BIT;
        ensure!(rgb.len() == w * rows, "invalid packed PQ input length");
        let input = self.ensure_cpu_input(0)?;
        input.with_locked(|lock| {
            let pitch = lock.pitch();
            let stride = pitch / 2;
            let planes = if full { 3 * h } else { h + h / 2 };
            let dst = lock.words_mut(2 * w, planes)?;
            let convert = |pixel: u32| {
                let r = (pixel & 1023) as f32;
                let g = ((pixel >> 10) & 1023) as f32;
                let b = ((pixel >> 20) & 1023) as f32;
                let y = 0.2627 * r + 0.6780 * g + 0.0593 * b;
                [
                    y,
                    512. + (b - y) * (1. / 1.8814),
                    512. + (r - y) * (1. / 1.4746),
                ]
            };
            let word = |v: f32| (v.round().clamp(0., 1023.) as u16) << 6;
            for y in (0..h).step_by(2) {
                for x in (0..w).step_by(2) {
                    let mut chroma = [0.; 2];
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let [l, u, v] = convert(rgb[(y + dy).min(rows - 1) * w + x + dx]);
                            let pos = (y + dy) * stride + x + dx;
                            dst[pos] = word(l);
                            if full {
                                dst[h * stride + pos] = word(u);
                                dst[2 * h * stride + pos] = word(v);
                            } else {
                                chroma[0] += u;
                                chroma[1] += v;
                            }
                        }
                    }
                    if !full {
                        let pos = (h + y / 2) * stride + x;
                        dst[pos] = word(chroma[0] / 4.);
                        dst[pos + 1] = word(chroma[1] / 4.);
                    }
                }
            }
            Ok(())
        })
    }

    pub(super) fn submit_tile(
        &mut self,
        buffer: &cuda_scanout::buffer::DmabufBuffer,
        pic: &super::TilePic,
        y: u32,
        full_range: bool,
    ) -> Result<Duration> {
        let start = Instant::now();
        let slot = &mut self.slots[pic.tile];
        ensure!(
            !slot.pending && slot.mapped.is_none(),
            "NVENC tile still in use"
        );
        if slot.surface.is_none() {
            let (surface, registered, format_name) = if self.format == NV_ENC_BUFFER_FORMAT_YUV444 {
                let s = cuda_scanout::Yuv444Surface::new(
                    self.params.encodeWidth,
                    self.params.encodeHeight,
                )?;
                let reg = self.driver.register_cuda_yuv444(
                    s.device_ptr(),
                    self.params.encodeWidth,
                    self.params.encodeHeight,
                    s.pitch(),
                )?;
                (GpuSurface::Yuv444(s), reg, "YUV444")
            } else {
                let s = cuda_scanout::Nv12Surface::new(
                    self.params.encodeWidth,
                    self.params.encodeHeight,
                )?;
                let reg = self.driver.register_cuda_nv12(
                    s.device_ptr(),
                    self.params.encodeWidth,
                    self.params.encodeHeight,
                    s.pitch(),
                )?;
                (GpuSurface::Nv12(s), reg, "NV12")
            };
            slot.registered = Some(registered);
            slot.surface = Some(surface);
            if pic.tile == 0 {
                tracing::info!(
                    format = format_name,
                    width = self.params.encodeWidth,
                    tile_height = self.params.encodeHeight,
                    "Apple HEVC using pipelined CUDA tiles"
                );
            }
        }
        let surface = slot.surface.as_mut().unwrap();
        let color = if full_range {
            cuda_scanout::ColorSpace::Bt709Full
        } else {
            cuda_scanout::ColorSpace::Bt709Limited
        };
        buffer
            .with_gpu_source(|src, badge| surface.convert(src, y, color, badge))
            .context("Apple HEVC GPU frame missing CUDA source")??;
        let converted = start.elapsed();
        let pitch = surface.pitch();
        let mapped = self
            .driver
            .map_input_resource(slot.registered.as_ref().unwrap())?;
        Self::encode_slot(
            &self.driver,
            &self.params,
            self.format,
            &mut self.pts,
            &mut self.ltr_pts,
            slot,
            EncodeInput::Mapped(&mapped),
            pitch,
            &[],
            pic,
        )?;
        slot.mapped = Some(mapped);
        Ok(converted)
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_slot(
        driver: &Session,
        params: &NV_ENC_INITIALIZE_PARAMS,
        format: NV_ENC_BUFFER_FORMAT,
        pts: &mut u64,
        ltr_pts: &mut [Option<u64>; 2],
        slot: &mut Slot,
        input: EncodeInput<'_>,
        pitch: u32,
        hints: &[u32],
        pic: &super::TilePic,
    ) -> Result<()> {
        if pic.kind == super::PicKind::Idr {
            *ltr_pts = [None; 2];
        }
        if let Some(use_slot) = pic.ltr_use_slot
            && let Some(marked_ts) = ltr_pts.get(usize::from(use_slot)).copied().flatten()
            && *pts > marked_ts + 1
        {
            // Invalidate short-term frames encoded after the confirmed LTR slot so NVENC's
            // HEVC RPS drops them and references only the confirmed LTR frame.
            for invalid_ts in (marked_ts + 1)..*pts {
                let _ = driver.invalidate_ref_frames(invalid_ts);
            }
        }
        let ts = *pts;
        *pts += 1;
        let ltr = HevcLtrParams {
            mark_frame_idx: pic.ltr_mark_slot.map(u32::from),
            use_frame_bitmap: pic.ltr_use_slot.map(|s| 1u32 << s),
        };
        driver.encode_hevc_picture(
            input,
            &slot.output,
            PictureParams {
                width: params.encodeWidth,
                height: params.encodeHeight,
                pitch,
                format,
                flags: match pic.kind {
                    super::PicKind::Idr => NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS,
                    super::PicKind::Intra => NV_ENC_PIC_FLAG_FORCEINTRA,
                    super::PicKind::Inter => 0,
                },
                timestamp: ts,
            },
            ltr,
            hints,
        )?;
        if let Some(mark_slot) = pic.ltr_mark_slot
            && let Some(entry) = ltr_pts.get_mut(usize::from(mark_slot))
        {
            *entry = Some(ts);
        }
        slot.pending = true;
        Ok(())
    }

    pub(super) fn finish(&mut self, index: usize) -> Result<Vec<u8>> {
        let slot = &mut self.slots[index];
        ensure!(slot.pending, "NVENC tile has no pending output");
        let data = slot.output.with_locked(<[u8]>::to_vec);
        slot.pending = false;
        let unmap = slot.mapped.take().map(MappedResource::unmap).transpose();
        let data = data?;
        unmap?;
        Ok(data)
    }
}

impl Drop for Nvidia {
    fn drop(&mut self) {
        // A failure midway through a batch can leave earlier submissions outstanding.
        for index in 0..self.slots.len() {
            if self.slots[index].pending {
                let _ = self.finish(index);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Nvidia, vbv_buffer_bits};
    use crate::nvenc::EncoderConfig;
    use crate::nvenc::encoder::{PicKind, TilePic};
    use apple_screen_sharing::encode::TileLayout;

    #[test]
    fn hdr_analysis_respects_bandwidth_and_pixel_rate() {
        let pixels = 2752 * 2064;
        assert!(super::full_analysis(true, pixels, 60, 8_000_000));
        assert!(!super::full_analysis(true, pixels, 60, 20_000_000));
        assert!(!super::full_analysis(false, pixels, 60, 4_000_000));
        assert!(!super::full_analysis(true, pixels, 120, 4_000_000));
        assert!(!super::full_analysis(true, 3840 * 2160, 60, 4_000_000));
        assert!(super::full_analysis(true, 3840 * 2160, 30, 4_000_000));
    }

    #[test]
    #[ignore = "requires NVENC HEVC 10-bit and external motion hints"]
    fn pq_scroll_survives_rate_changes_refresh_and_fallback() -> anyhow::Result<()> {
        use super::{NV_ENC_MULTI_PASS_DISABLED, NV_ENC_TWO_PASS_FULL_RESOLUTION, PqFrame};
        use crate::nvenc::{Chroma, ColorTags, Primaries, Transfer};
        use cuda_scanout::buffer::DmabufBuffer;
        let (w, h) = (258, 258);
        for chroma in [Chroma::Yuv444, Chroma::Yuv420] {
            let cfg = EncoderConfig {
                chroma,
                color: ColorTags {
                    primaries: Primaries::Bt2020,
                    transfer: Transfer::Pq,
                    full_range: true,
                },
                ..Default::default()
            };
            let mut nv = Nvidia::open(TileLayout::single(w, h), &cfg)?;
            assert_eq!(nv.params.enableExternalMEHints(), 1);
            assert_eq!(nv.config.rcParams.multiPass, NV_ENC_MULTI_PASS_DISABLED);
            let ltr = nv.ltr_enabled();
            for i in 0..8 {
                match i {
                    1 => {
                        nv.rate(8_000_000)?;
                        assert_eq!(
                            nv.config.rcParams.multiPass,
                            NV_ENC_TWO_PASS_FULL_RESOLUTION
                        );
                        assert_eq!(nv.config.rcParams.vbvBufferSize, 400_000);
                    }
                    2 => {
                        nv.set_fps(30)?;
                        assert_eq!(nv.config.rcParams.vbvBufferSize, 800_000);
                    }
                    4 => {
                        nv.rate(20_000_000)?;
                        assert_eq!(nv.config.rcParams.multiPass, NV_ENC_MULTI_PASS_DISABLED);
                    }
                    6 => {
                        // An incompatible surface exercises the existing pre-submit fallback.
                        let mut incompatible =
                            super::PqInput::new(&nv.driver, w + 2, h, nv.format)?;
                        incompatible.scroll = nv.pq_input.as_mut().unwrap().scroll.take();
                        nv.pq_input = Some(incompatible);
                    }
                    _ => {}
                }
                let pixels = (0..w * h)
                    .map(|p| ((p / w + 23 * i) % 512) * 0x100401)
                    .collect();
                let buffer = DmabufBuffer::from_bt2020_pq10(w, h, pixels)?;
                let pic = TilePic {
                    tile: 0,
                    kind: if i == 0 || i == 5 {
                        PicKind::Idr
                    } else {
                        PicKind::Inter
                    },
                    ltr_mark_slot: (i == 0 && ltr).then_some(0),
                    ltr_use_slot: (i == 3 && ltr).then_some(0),
                };
                let (data, _) = nv.encode_pq(&mut PqFrame::new(&buffer), 0, h, &pic)?;
                assert!(!data.is_empty());
                assert_eq!(nv.pq_input.is_some(), i < 6);
                assert_eq!(nv.pts, u64::from(i + 1));
            }
        }
        Ok(())
    }

    #[test]
    fn constrained_inter_quality_is_limited_to_low_rate_single_picture_streams() {
        let pixels = 2752 * 2064;
        assert_eq!(super::inter_qp_floor(448_642, pixels, 1), 42);
        assert_eq!(super::inter_qp_floor(1_000_000, pixels, 1), 33);
        assert_eq!(super::inter_qp_floor(2_000_000, pixels, 1), 20);
        assert_eq!(super::inter_qp_floor(448_642, pixels, 4), 20);
    }

    #[test]
    fn vbv_buffer_scales_by_single_vs_multi_tile_layout() {
        assert_eq!(vbv_buffer_bits(20_000_000, 60, false), 500_000);
        assert_eq!(vbv_buffer_bits(20_000_000, 60, true), 1_000_000);
        assert_eq!(vbv_buffer_bits(6_000_000, 60, false), 150_000);
        assert_eq!(vbv_buffer_bits(6_000_000, 60, true), 300_000);
        assert_eq!(vbv_buffer_bits(20_000_000, 120, true), 500_000);
        assert_eq!(vbv_buffer_bits(400_000, 15, false), 26_667);
        assert_eq!(vbv_buffer_bits(800_000, 20, false), 40_000);
        assert_eq!(vbv_buffer_bits(400_000, 15, true), 40_000);
        assert_eq!(vbv_buffer_bits(20_000_000, 0, false), 2_000_000);
        assert_eq!(vbv_buffer_bits(u32::MAX, 1, true), u32::MAX.div_ceil(10));
    }

    #[test]
    fn selects_p1_above_4k60_and_p4_at_or_below() {
        assert_eq!(super::select_preset(1920, 1080, 120).2, "P4");
        assert_eq!(super::select_preset(3840, 2160, 60).2, "P4");
        assert_eq!(super::select_preset(3840, 2160, 120).2, "P1");
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU with 10-bit HEVC support"]
    fn pq_cuda_matches_cpu_and_falls_back_before_submission() -> anyhow::Result<()> {
        use crate::nvenc::{Chroma, ColorTags, Primaries, Transfer};
        use cuda_scanout::{Frame, buffer::DmabufBuffer, hdr::GridCompositor, overlay::Stamp};
        use std::sync::{Arc, Mutex};
        // Unaligned byte pitch, four strips and a padded final strip.
        let layout = TileLayout::new(258, 500);
        let mut seed = 9413u32;
        let pixels: Vec<_> = (0..layout.width * layout.height)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                seed
            })
            .collect();
        let (w, h) = (layout.width, layout.height);
        let rgba: Vec<_> = pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
        let native = Arc::new(DmabufBuffer::from_bt2020_pq10(w, h, pixels)?);
        let grid = GridCompositor::default().grid(
            true,
            (w as u16, h as u16),
            &rgba,
            [(
                &native,
                vvv_desktop::Rect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                },
            )],
        )?;
        let mut canvas = Frame::allocate(w, h)?;
        canvas.upload_rgba(
            vvv_desktop::Rect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            },
            &rgba,
        )?;
        let fitted = DmabufBuffer::from_fitted(Arc::new(Mutex::new(canvas)))
            .with_badge(Some(Arc::new(Stamp::status("Apple", 2))));
        let bitmap = DmabufBuffer::from_bgrx(w, h, rgba)?;
        for chroma in [Chroma::Yuv444, Chroma::Yuv420] {
            let cfg = EncoderConfig {
                chroma,
                color: ColorTags {
                    primaries: Primaries::Bt2020,
                    transfer: Transfer::Pq,
                    full_range: true,
                },
                ..Default::default()
            };
            let mut cpu = Nvidia::open(layout, &cfg)?;
            cpu.pq_input = None;
            let mut gpu = Nvidia::open(layout, &cfg)?;
            assert!(gpu.pq_input.is_some());
            let sequence = [native.as_ref(), &fitted, &bitmap, &grid, &fitted, &native];
            for (frame, buffer) in sequence.into_iter().enumerate() {
                if frame == 1 {
                    cpu.rate(8_000_000)?;
                    gpu.rate(8_000_000)?;
                }
                if frame == 4 {
                    // An incompatible input forces a preparation error. The same
                    // picture must still encode exactly once, via the fallback.
                    gpu.pq_input = Some(super::PqInput::new(
                        &gpu.driver,
                        layout.width + 2,
                        layout.tile_height,
                        gpu.format,
                    )?);
                }
                // Frame 3 reads the same pixels from a pitched CUDA canvas.
                let mut reference = super::PqFrame::new(if frame == 3 { &native } else { buffer });
                let mut source = super::PqFrame::new(buffer);
                for tile in 0..layout.tile_count {
                    let pic = TilePic {
                        tile,
                        kind: match (frame, tile) {
                            (0, 0) => PicKind::Idr,
                            (0, _) => PicKind::Intra,
                            _ => PicKind::Inter,
                        },
                        ltr_mark_slot: None,
                        ltr_use_slot: None,
                    };
                    let top = layout.tile_y(tile);
                    let rows = layout.tile_rows(tile);
                    let (expected, _) = cpu.encode_pq(&mut reference, top, rows, &pic)?;
                    let (data, converted) = gpu.encode_pq(&mut source, top, rows, &pic)?;
                    assert!(!converted.is_zero());
                    assert!(
                        !data.is_empty() && data == expected,
                        "{chroma:?} frame {frame} tile {tile}"
                    );
                    assert_eq!(gpu.pq_input.is_some(), frame < 4);
                    assert_eq!(gpu.inputs[0].is_some(), frame >= 4);
                    assert_eq!(gpu.pts, cpu.pts);
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU"]
    fn bench_4k_nvenc_p4_vs_p1() {
        const W: usize = 3840;
        const H: usize = 2160;
        let y = vec![100u8; W * H];
        let uv = vec![128u8; W * H];
        for (label, chroma, fps) in [
            ("4K YUV444 P4 (60Hz)", super::super::Chroma::Yuv444, 60),
            ("4K YUV444 P1 (120Hz)", super::super::Chroma::Yuv444, 120),
            ("4K NV12   P4 (60Hz)", super::super::Chroma::Yuv420, 60),
            ("4K NV12   P1 (120Hz)", super::super::Chroma::Yuv420, 120),
        ] {
            let cfg = EncoderConfig {
                chroma,
                fps,
                bitrate_bps: Some(30_000_000),
                ..EncoderConfig::default()
            };
            let mut nv = Nvidia::open(TileLayout::single(W as u32, H as u32), &cfg).unwrap();
            let mut times = Vec::new();
            for frame in 0..=40 {
                let pic = TilePic {
                    tile: 0,
                    kind: if frame == 0 {
                        PicKind::Idr
                    } else {
                        PicKind::Inter
                    },
                    ltr_mark_slot: None,
                    ltr_use_slot: None,
                };
                let t0 = std::time::Instant::now();
                let data = nv.encode(&y, &uv, &uv, H, &pic).unwrap();
                let ms = t0.elapsed().as_secs_f64() * 1e3;
                assert!(!data.is_empty());
                if frame >= 5 {
                    times.push(ms);
                }
            }
            times.sort_by(|a, b| a.total_cmp(b));
            let p50 = times[times.len() / 2];
            let p90 = times[times.len() * 9 / 10];
            eprintln!(
                "{label}: p50={p50:.2}ms p90={p90:.2}ms ({:.1} max FPS)",
                1000.0 / p50
            );
        }
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU"]
    fn low_rate_window_motion() {
        // Compare the old cadence floor with lower tiers on a Retina
        // desktop. Exercise live reconfiguration after a high-rate IDR.
        const W: usize = 2752;
        const H: usize = 2064;
        let uv = vec![128; W * H];
        for fps in [30, 20, 15] {
            let cfg = EncoderConfig {
                bitrate_bps: Some(8_000_000),
                ..EncoderConfig::default()
            };
            let mut nv = Nvidia::open(TileLayout::single(W as u32, H as u32), &cfg).unwrap();
            let mut y = vec![24; W * H];
            let mut sizes = Vec::new();
            for frame in 0..=60 {
                if frame == 1 {
                    nv.set_fps(fps).unwrap();
                    nv.rate(448_642).unwrap();
                }
                y.fill(24);
                let x = (frame * 53) % (W - 1200);
                for row in 0..900 {
                    let start = (row + 200) * W + x;
                    y[start..start + 1200].fill(220);
                    if row % 24 < 12 {
                        for col in (24..1152).step_by(24) {
                            y[start + col..start + col + 12].fill(48);
                        }
                    }
                }
                let pic = TilePic {
                    tile: 0,
                    kind: if frame == 0 {
                        PicKind::Idr
                    } else {
                        PicKind::Inter
                    },
                    ltr_mark_slot: None,
                    ltr_use_slot: None,
                };
                let data = nv.encode(&y, &uv, &uv, H, &pic).unwrap();
                assert!(!data.is_empty());
                if frame > 0 {
                    sizes.push(data.len());
                }
            }
            assert_eq!(nv.config.rcParams.minQP.qpInterP, 42);
            nv.rate(8_000_000).unwrap();
            assert_eq!(nv.config.rcParams.minQP.qpInterP, super::MIN_QP_INTER);
            sizes.sort_unstable();
            eprintln!(
                "fps={fps} median={} p95={} max={} bytes",
                sizes[30], sizes[56], sizes[59]
            );
        }
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and ffmpeg"]
    fn ltr_refresh_decodes_after_dropped_inter_frames() {
        let layout = TileLayout::single(256, 256);
        let cfg = EncoderConfig::default();
        let mut nv = Nvidia::open(layout, &cfg).expect("open NVENC");
        assert!(nv.ltr_enabled(), "GPU did not enable LTR");

        let y = vec![128u8; 256 * 256];
        let u = vec![128u8; 256 * 256];
        let v = vec![128u8; 256 * 256];

        // Frame 0: IDR marked as LTR slot 0.
        let f0 = nv
            .encode(
                &y,
                &u,
                &v,
                256,
                &TilePic {
                    tile: 0,
                    kind: PicKind::Idr,
                    ltr_mark_slot: Some(0),
                    ltr_use_slot: None,
                },
            )
            .expect("encode IDR");
        // Frames 1..4: inter frames that will be dropped before the decoder sees them.
        for _ in 0..4 {
            nv.encode(
                &y,
                &u,
                &v,
                256,
                &TilePic {
                    tile: 0,
                    kind: PicKind::Inter,
                    ltr_mark_slot: None,
                    ltr_use_slot: None,
                },
            )
            .expect("encode dropped inter");
        }
        // Frame 5: LTR refresh referencing slot 0 and marking slot 1.
        let f5 = nv
            .encode(
                &y,
                &u,
                &v,
                256,
                &TilePic {
                    tile: 0,
                    kind: PicKind::Inter,
                    ltr_mark_slot: Some(1),
                    ltr_use_slot: Some(0),
                },
            )
            .expect("encode LTR refresh");
        // Frame 6: normal inter frame after the refresh.
        let f6 = nv
            .encode(
                &y,
                &u,
                &v,
                256,
                &TilePic {
                    tile: 0,
                    kind: PicKind::Inter,
                    ltr_mark_slot: None,
                    ltr_use_slot: None,
                },
            )
            .expect("encode post-refresh inter");

        let mut bitstream = Vec::new();
        bitstream.extend_from_slice(&f0);
        bitstream.extend_from_slice(&f5);
        bitstream.extend_from_slice(&f6);

        let mut child = std::process::Command::new("ffmpeg")
            .args([
                "-v", "error", "-f", "hevc", "-i", "pipe:0", "-f", "null", "-",
            ])
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn ffmpeg");
        use std::io::Write;
        child.stdin.take().unwrap().write_all(&bitstream).unwrap();
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stderr.is_empty(),
            "ffmpeg reported HEVC LTR decode errors:\n{stderr}"
        );
    }
}
