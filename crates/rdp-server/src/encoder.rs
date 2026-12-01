use core::cmp;
use core::num::{NonZeroU16, NonZeroUsize};

use bytes::BytesMut;
use ironrdp_core::{Encode as _, WriteCursor, encode_vec};
use ironrdp_graphics::diff::{Rect, find_different_rects_sub};
use ironrdp_graphics::rdp6::{
    ABgrChannels, ARgbChannels, BgrAChannels, BitmapEncodeError, BitmapStreamEncoder, RgbAChannels,
};
use ironrdp_pdu::bitmap::{self, BitmapData, BitmapUpdateData, Compression};
use ironrdp_pdu::fast_path::{EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp_pdu::geometry::{ExclusiveRectangle, InclusiveRectangle};
use ironrdp_pdu::pointer::{
    CachedPointerAttribute, ColorPointerAttribute, LargePointerAttribute, Point16, PointerAttribute,
    PointerPositionAttribute,
};
use ironrdp_pdu::rdp::capability_sets::{CmdFlags, LargePointerSupportFlags};
use ironrdp_pdu::surface_commands::{ExtendedBitmapDataPdu, SurfaceBitsPdu, SurfaceCommand};
use tracing::{debug, warn};

use crate::acceptor::DesktopSize;
use crate::display::{
    BitmapUpdate, ColorPointer, DisplayUpdate, LargePointer, PixelFormat, RgbaPointer,
};
use crate::error::{Error, Result};

const MAX_FASTPATH_UPDATE_SIZE: usize = 16_374;
const FASTPATH_HEADER_SIZE: usize = 6;

/// Splits a serialized Fast-Path output update into spec-compliant fragments (`<= 16,374` bytes).
pub(crate) struct UpdateFragmenter {
    code: UpdateCode,
    index: usize,
    data: Vec<u8>,
    position: usize,
}

impl UpdateFragmenter {
    pub(crate) fn new(code: UpdateCode, data: Vec<u8>) -> Self {
        Self {
            code,
            index: 0,
            data,
            position: 0,
        }
    }

    pub(crate) fn size_hint(&self) -> usize {
        FASTPATH_HEADER_SIZE + cmp::min(self.data.len(), MAX_FASTPATH_UPDATE_SIZE)
    }

    pub(crate) fn next(&mut self, dst: &mut [u8]) -> Option<usize> {
        let (consumed, written) = self.encode_next(dst)?;
        self.position += consumed;
        self.index = self.index.checked_add(1)?;
        Some(written)
    }

    fn encode_next(&mut self, dst: &mut [u8]) -> Option<(usize, usize)> {
        let remaining = self.data.len() - self.position;
        match remaining {
            0 => None,
            1..=MAX_FASTPATH_UPDATE_SIZE => {
                let frag = if self.index > 0 {
                    Fragmentation::Last
                } else {
                    Fragmentation::Single
                };
                self.encode_fastpath(frag, &self.data[self.position..], dst)
                    .map(|written| (remaining, written))
            }
            _ => {
                let frag = if self.index > 0 {
                    Fragmentation::Next
                } else {
                    Fragmentation::First
                };
                self.encode_fastpath(
                    frag,
                    &self.data[self.position..self.position + MAX_FASTPATH_UPDATE_SIZE],
                    dst,
                )
                .map(|written| (MAX_FASTPATH_UPDATE_SIZE, written))
            }
        }
    }

    fn encode_fastpath(&self, frag: Fragmentation, data: &[u8], dst: &mut [u8]) -> Option<usize> {
        let mut cursor = WriteCursor::new(dst);
        let update = FastPathUpdatePdu {
            fragmentation: frag,
            update_code: self.code,
            compression_flags: None,
            compression_type: None,
            data,
        };
        let header = FastPathHeader::new(EncryptionFlags::empty(), update.size());
        header.encode(&mut cursor).ok()?;
        update.encode(&mut cursor).ok()?;
        Some(cursor.pos())
    }
}

struct CachedFramebuffer {
    width: NonZeroU16,
    height: NonZeroU16,
    format: PixelFormat,
    data: BytesMut,
    stride: usize,
}

impl CachedFramebuffer {
    fn from_full(bitmap: &BitmapUpdate) -> Self {
        Self {
            width: bitmap.width,
            height: bitmap.height,
            format: bitmap.format,
            data: BytesMut::from(bitmap.data.as_ref()),
            stride: bitmap.stride.get(),
        }
    }

    fn apply(&mut self, bitmap: &BitmapUpdate) {
        if self.format != bitmap.format {
            warn!("Bitmap format mismatch in cached framebuffer");
            return;
        }
        let bpp = usize::from(self.format.bytes_per_pixel());
        let x = usize::from(bitmap.x);
        let y = usize::from(bitmap.y);
        let width = usize::from(bitmap.width.get());
        let height = usize::from(bitmap.height.get());
        let start = y * self.stride + x * bpp;
        let end = start + (height - 1) * self.stride + width * bpp;
        let dst = &mut self.data[start..end];
        for row in 0..height {
            let s0 = row * bitmap.stride.get();
            let d0 = row * self.stride;
            dst[d0..d0 + width * bpp].copy_from_slice(&bitmap.data[s0..s0 + width * bpp]);
        }
    }

    fn apply_diffs(&mut self, bitmap: &BitmapUpdate, diffs: &[Rect]) {
        for rect in diffs {
            let (Some(x), Some(y)) = (u16::try_from(rect.x).ok(), u16::try_from(rect.y).ok()) else {
                continue;
            };
            let Some(w) = u16::try_from(rect.width).ok().and_then(NonZeroU16::new) else {
                continue;
            };
            let Some(h) = u16::try_from(rect.height).ok().and_then(NonZeroU16::new) else {
                continue;
            };
            if let Some(sub) = bitmap.sub(x, y, w, h) {
                self.apply(&sub);
            }
        }
    }
}

/// Fast-Path output encoder for pointer sprites and uncompressed/RLE legacy bitmaps.
pub(crate) struct UpdateEncoder {
    desktop_size: DesktopSize,
    framebuffer: Option<CachedFramebuffer>,
    surface_bits: bool,
    max_request_size: usize,
    color_pointer_cache_size: u16,
    pointer_cache_size: u16,
    large_pointer_flags: LargePointerSupportFlags,
    rle_scratch: Vec<u8>,
}

impl UpdateEncoder {
    pub(crate) fn new(
        desktop_size: DesktopSize,
        surface_flags: CmdFlags,
        max_request_size: u32,
        color_pointer_cache_size: u16,
        pointer_cache_size: u16,
        large_pointer_flags: LargePointerSupportFlags,
    ) -> Self {
        Self {
            desktop_size,
            framebuffer: None,
            surface_bits: surface_flags.contains(CmdFlags::SET_SURFACE_BITS),
            max_request_size: usize::try_from(max_request_size).unwrap_or(usize::MAX),
            color_pointer_cache_size,
            pointer_cache_size,
            large_pointer_flags,
            rle_scratch: Vec::new(),
        }
    }

    pub(crate) fn encode_update(&mut self, update: DisplayUpdate) -> Result<Vec<UpdateFragmenter>> {
        let mut out = Vec::new();
        match update {
            DisplayUpdate::Bitmap(bitmap) => {
                let ds = self.desktop_size;
                if bitmap.x + bitmap.width.get() > ds.width
                    || bitmap.y + bitmap.height.get() > ds.height
                {
                    debug!(
                        "Dropping out-of-bounds bitmap ({}, {}) {}x{} vs {}x{}",
                        bitmap.x, bitmap.y, bitmap.width, bitmap.height, ds.width, ds.height
                    );
                    return Ok(out);
                }
                let diffs = self.bitmap_diffs(&bitmap);
                for rect in &diffs {
                    let x = u16::try_from(rect.x).map_err(|_| Error::protocol("bitmap x overflow"))?;
                    let y = u16::try_from(rect.y).map_err(|_| Error::protocol("bitmap y overflow"))?;
                    let width = u16::try_from(rect.width)
                        .ok()
                        .and_then(NonZeroU16::new)
                        .ok_or_else(|| Error::protocol("invalid diff width"))?;
                    let height = u16::try_from(rect.height)
                        .ok()
                        .and_then(NonZeroU16::new)
                        .ok_or_else(|| Error::protocol("invalid diff height"))?;
                    if let Some(sub) = bitmap.sub(x, y, width, height) {
                        out.push(self.encode_bitmap_rect(&sub)?);
                    }
                }
                if bitmap.x == 0
                    && bitmap.y == 0
                    && bitmap.width.get() == ds.width
                    && bitmap.height.get() == ds.height
                {
                    self.framebuffer = Some(CachedFramebuffer::from_full(&bitmap));
                } else if let Some(fb) = self.framebuffer.as_mut() {
                    fb.apply_diffs(&bitmap, &diffs);
                }
            }
            DisplayUpdate::PointerPosition(pos) => out.push(encode_pointer_position(pos)?),
            DisplayUpdate::ColorPointer(ptr) => {
                if self.color_pointer_cache_size > 0
                    && self.color_or_new_pointer_size_ok(ptr.width, ptr.height)
                {
                    out.push(encode_color_pointer(ptr)?);
                }
            }
            DisplayUpdate::RgbaPointer(ptr) => {
                if self.pointer_cache_size > 0
                    && self.color_or_new_pointer_size_ok(ptr.width, ptr.height)
                {
                    out.push(encode_rgba_pointer(ptr)?);
                }
            }
            DisplayUpdate::LargePointer(ptr) => {
                if self.pointer_cache_size > 0
                    && self
                        .large_pointer_flags
                        .contains(LargePointerSupportFlags::UP_TO_384X384_PIXELS)
                    && ptr.width <= 384
                    && ptr.height <= 384
                {
                    out.push(encode_large_pointer(ptr)?);
                }
            }
            DisplayUpdate::CachedPointer(idx) => {
                if self.color_pointer_cache_size > 0 || self.pointer_cache_size > 0 {
                    out.push(encode_cached_pointer(idx)?);
                }
            }
            DisplayUpdate::DefaultPointer => {
                out.push(UpdateFragmenter::new(UpdateCode::DefaultPointer, Vec::new()));
            }
            DisplayUpdate::HidePointer => {
                out.push(UpdateFragmenter::new(UpdateCode::HiddenPointer, Vec::new()));
            }
            DisplayUpdate::Resize(_) => {}
        }
        Ok(out)
    }

    fn color_or_new_pointer_size_ok(&self, width: u16, height: u16) -> bool {
        let max = if self
            .large_pointer_flags
            .contains(LargePointerSupportFlags::UP_TO_96X96_PIXELS)
        {
            96
        } else {
            32
        };
        width <= max && height <= max
    }

    fn bitmap_diffs(&self, bitmap: &BitmapUpdate) -> Vec<Rect> {
        let diffs = if let Some(fb) = self.framebuffer.as_ref() {
            find_different_rects_sub::<4>(
                &fb.data,
                fb.stride,
                fb.width.get().into(),
                fb.height.get().into(),
                &bitmap.data,
                bitmap.stride.get(),
                bitmap.width.get().into(),
                bitmap.height.get().into(),
                bitmap.x.into(),
                bitmap.y.into(),
            )
        } else {
            vec![Rect {
                x: 0,
                y: 0,
                width: bitmap.width.get().into(),
                height: bitmap.height.get().into(),
            }]
        };

        let tile_budget = if self.surface_bits {
            self.max_request_size
        } else {
            self.max_request_size.min(usize::from(u16::MAX))
        };
        let mut tiled = Vec::with_capacity(diffs.len());
        for rect in diffs {
            if rect.width * rect.height * 4 <= tile_budget {
                tiled.push(rect);
            } else {
                tiled.extend(split_rect(rect, tile_budget));
            }
        }
        tiled
    }

    fn encode_bitmap_rect(&mut self, bitmap: &BitmapUpdate) -> Result<UpdateFragmenter> {
        if self.surface_bits {
            let bottom_up = copy_bottom_up(bitmap);
            let cmd = SurfaceCommand::SetSurfaceBits(SurfaceBitsPdu {
                destination: ExclusiveRectangle {
                    left: bitmap.x,
                    top: bitmap.y,
                    right: bitmap.x + bitmap.width.get(),
                    bottom: bitmap.y + bitmap.height.get(),
                },
                extended_bitmap_data: ExtendedBitmapDataPdu {
                    bpp: bitmap.format.bytes_per_pixel() * 8,
                    width: bitmap.width.get(),
                    height: bitmap.height.get(),
                    codec_id: 0,
                    header: None,
                    data: &bottom_up,
                },
            });
            return Ok(UpdateFragmenter::new(
                UpdateCode::SurfaceCommands,
                encode_vec(&cmd)?,
            ));
        }

        if bitmap.width.get().is_multiple_of(4) {
            return self.encode_rle_bitmap(bitmap);
        }

        // Uncompressed TS_UPDATE_BITMAP_DATA fallback for widths not divisible by 4.
        let bottom_up = copy_bottom_up(bitmap);
        let update = BitmapUpdateData {
            rectangles: vec![BitmapData {
                rectangle: InclusiveRectangle {
                    left: bitmap.x,
                    top: bitmap.y,
                    right: bitmap.x + bitmap.width.get() - 1,
                    bottom: bitmap.y + bitmap.height.get() - 1,
                },
                width: bitmap.width.get(),
                height: bitmap.height.get(),
                bits_per_pixel: u16::from(bitmap.format.bytes_per_pixel()) * 8,
                compression_flags: Compression::empty(),
                compressed_data_header: None,
                bitmap_data: &bottom_up,
            }],
        };
        Ok(UpdateFragmenter::new(UpdateCode::Bitmap, encode_vec(&update)?))
    }

    fn encode_rle_bitmap(&mut self, bitmap: &BitmapUpdate) -> Result<UpdateFragmenter> {
        if self.rle_scratch.is_empty() {
            self.rle_scratch.resize(usize::from(u16::MAX), 0);
        }
        let bytes_per_pixel = u16::from(bitmap.format.bytes_per_pixel());
        let row_len = bitmap.width.get() * bytes_per_pixel;
        let chunk_height = (u16::MAX / row_len).max(1);
        let stride = bitmap.stride.get();
        let total_height = usize::from(bitmap.height.get());
        let strip_count = total_height.div_ceil(usize::from(chunk_height));
        let total = u16::try_from(strip_count).map_err(|_| Error::protocol("too many RLE strips"))?;

        let mut output = vec![0u8; row_len as usize * total_height + 1024];
        loop {
            let mut cursor = WriteCursor::new(&mut output);
            if BitmapUpdateData::encode_header(total, &mut cursor).is_err() {
                output.resize(output.len() * 2, 0);
                continue;
            }
            let mut too_small = false;
            for strip_idx in 0..strip_count {
                let y0 = strip_idx * usize::from(chunk_height);
                let strip_h = (total_height - y0).min(usize::from(chunk_height));
                let height = u16::try_from(strip_h)
                    .map_err(|_| Error::protocol("bitmap strip height overflow"))?;
                let top = bitmap.y
                    + u16::try_from(y0).map_err(|_| Error::protocol("bitmap strip y overflow"))?;
                let stream_encoder =
                    BitmapStreamEncoder::new(NonZeroUsize::from(bitmap.width).get(), strip_h);
                let pixels = (y0..y0 + strip_h)
                    .rev()
                    .map(|r| &bitmap.data[r * stride..r * stride + usize::from(row_len)])
                    .flat_map(|row| row.chunks(usize::from(bytes_per_pixel)));
                let len = encode_rle_pixels(stream_encoder, bitmap.format, pixels, &mut self.rle_scratch)
                    .map_err(|e| Error::protocol(format!("bitmap RLE encode failed: {e:?}")))?;
                let data = BitmapData {
                    rectangle: InclusiveRectangle {
                        left: bitmap.x,
                        top,
                        right: bitmap.x + bitmap.width.get() - 1,
                        bottom: top + height - 1,
                    },
                    width: bitmap.width.get(),
                    height,
                    bits_per_pixel: bytes_per_pixel * 8,
                    compression_flags: Compression::BITMAP_COMPRESSION,
                    compressed_data_header: Some(bitmap::CompressedDataHeader {
                        main_body_size: u16::try_from(len)
                            .map_err(|_| Error::protocol("RLE body exceeds u16"))?,
                        scan_width: bitmap.width.get(),
                        uncompressed_size: height * row_len,
                    }),
                    bitmap_data: &self.rle_scratch[..len],
                };
                if let Err(err) = data.encode(&mut cursor) {
                    if matches!(err.kind(), ironrdp_core::EncodeErrorKind::NotEnoughBytes { .. }) {
                        too_small = true;
                        break;
                    }
                    return Err(err.into());
                }
            }
            if too_small {
                output.resize(output.len() * 2, 0);
                continue;
            }
            let written = cursor.pos();
            output.truncate(written);
            return Ok(UpdateFragmenter::new(UpdateCode::Bitmap, output));
        }
    }
}

fn copy_bottom_up(bitmap: &BitmapUpdate) -> Vec<u8> {
    let bpp = usize::from(bitmap.format.bytes_per_pixel());
    let row_bytes = bpp * usize::from(bitmap.width.get());
    let stride = bitmap.stride.get();
    let mut bottom_up = Vec::with_capacity(row_bytes * usize::from(bitmap.height.get()));
    for row in (0..usize::from(bitmap.height.get())).rev() {
        let start = row * stride;
        bottom_up.extend_from_slice(&bitmap.data[start..start + row_bytes]);
    }
    bottom_up
}

fn split_rect(rect: Rect, max_bytes: usize) -> Vec<Rect> {
    let mut rects = Vec::new();
    let max_height = (max_bytes / (rect.width * 4).max(1)).max(1);
    let mut y = rect.y;
    let y_end = rect.y + rect.height;
    while y < y_end {
        let h = (y_end - y).min(max_height);
        let max_width = (max_bytes / (h * 4).max(1)).max(1);
        let mut x = rect.x;
        let x_end = rect.x + rect.width;
        while x < x_end {
            let w = (x_end - x).min(max_width);
            rects.push(Rect {
                x,
                y,
                width: w,
                height: h,
            });
            x += max_width;
        }
        y += max_height;
    }
    rects
}

fn encode_rle_pixels<'a, P>(
    mut encoder: BitmapStreamEncoder,
    format: PixelFormat,
    src: P,
    dst: &mut [u8],
) -> std::result::Result<usize, BitmapEncodeError>
where
    P: Iterator<Item = &'a [u8]> + Clone,
{
    match format {
        PixelFormat::ARgb32 | PixelFormat::XRgb32 => {
            encoder.encode_pixels_stream::<_, ARgbChannels>(src, dst, true)
        }
        PixelFormat::RgbA32 | PixelFormat::RgbX32 => {
            encoder.encode_pixels_stream::<_, RgbAChannels>(src, dst, true)
        }
        PixelFormat::ABgr32 | PixelFormat::XBgr32 => {
            encoder.encode_pixels_stream::<_, ABgrChannels>(src, dst, true)
        }
        PixelFormat::BgrA32 | PixelFormat::BgrX32 => {
            encoder.encode_pixels_stream::<_, BgrAChannels>(src, dst, true)
        }
    }
}

fn encode_rgba_pointer(ptr: RgbaPointer) -> Result<UpdateFragmenter> {
    let pdu = PointerAttribute {
        xor_bpp: 32,
        color_pointer: ColorPointerAttribute {
            cache_index: ptr.cache_index,
            hot_spot: Point16 {
                x: ptr.hot_x,
                y: ptr.hot_y,
            },
            width: ptr.width,
            height: ptr.height,
            xor_mask: &ptr.data,
            and_mask: &[],
        },
    };
    Ok(UpdateFragmenter::new(UpdateCode::NewPointer, encode_vec(&pdu)?))
}

fn encode_large_pointer(ptr: LargePointer) -> Result<UpdateFragmenter> {
    let pdu = LargePointerAttribute {
        xor_bpp: 32,
        cache_index: ptr.cache_index,
        hot_spot: Point16 {
            x: ptr.hot_x,
            y: ptr.hot_y,
        },
        width: ptr.width,
        height: ptr.height,
        xor_mask: &ptr.data,
        and_mask: &[],
    };
    Ok(UpdateFragmenter::new(
        UpdateCode::LargePointer,
        encode_vec(&pdu)?,
    ))
}

fn encode_color_pointer(ptr: ColorPointer) -> Result<UpdateFragmenter> {
    let pdu = ColorPointerAttribute {
        cache_index: ptr.cache_index,
        hot_spot: Point16 {
            x: ptr.hot_x,
            y: ptr.hot_y,
        },
        width: ptr.width,
        height: ptr.height,
        xor_mask: &ptr.xor_mask,
        and_mask: &ptr.and_mask,
    };
    Ok(UpdateFragmenter::new(
        UpdateCode::ColorPointer,
        encode_vec(&pdu)?,
    ))
}

fn encode_cached_pointer(cache_index: u16) -> Result<UpdateFragmenter> {
    let pdu = CachedPointerAttribute { cache_index };
    Ok(UpdateFragmenter::new(
        UpdateCode::CachedPointer,
        encode_vec(&pdu)?,
    ))
}

fn encode_pointer_position(pos: PointerPositionAttribute) -> Result<UpdateFragmenter> {
    Ok(UpdateFragmenter::new(
        UpdateCode::PositionPointer,
        encode_vec(&pos)?,
    ))
}
