// SPDX-License-Identifier: MIT
// Build: nvcc -ptx -arch=compute_75 --fmad=false pq.cu -o pq.ptx
// Keep the operation order and rounding of the CPU fallback in Nvidia::convert_pq_cpu.
// Full-range chroma can reach 1023.5. Saturate after averaging and rounding.
__device__ __forceinline__ unsigned short word(float code) {
    return (unsigned short)min(1023, max(0, (int)(code + 0.5f))) << 6;
}

// Each thread converts a 2x2 block of packed BT.2020 PQ pixels. The NVENC
// destination is either planar 4:4:4 or P010 with interleaved, averaged CbCr.
extern "C" __global__ void pq_to_yuv(const unsigned *rgb, unsigned short *dst,
                                     int width, int rows, int height, int src_stride, int stride,
                                     int full_chroma) {
    int x = 2 * (blockIdx.x * blockDim.x + threadIdx.x);
    int y = 2 * (blockIdx.y * blockDim.y + threadIdx.y);
    if (x >= width || y >= height) return;
    int plane = height * stride;
    float sum_u = 0.f, sum_v = 0.f;
    #pragma unroll
    for (int dy = 0; dy < 2; ++dy) {
        // Repeat the last real row to pad the final strip.
        int src = min(y + dy, rows - 1) * src_stride + x;
        #pragma unroll
        for (int dx = 0; dx < 2; ++dx) {
            unsigned pixel = rgb[src + dx];
            float r = pixel & 1023;
            float g = (pixel >> 10) & 1023;
            float b = (pixel >> 20) & 1023;
            float l = 0.2627f * r + 0.6780f * g + 0.0593f * b;
            float u = 512.f + (b - l) * (1.f / 1.8814f);
            float v = 512.f + (r - l) * (1.f / 1.4746f);
            int pos = (y + dy) * stride + x + dx;
            dst[pos] = word(l);
            if (full_chroma) {
                dst[plane + pos] = word(u);
                dst[2 * plane + pos] = word(v);
            } else {
                sum_u += u;
                sum_v += v;
            }
        }
    }
    if (!full_chroma) {
        int pos = (height + y / 2) * stride + x;
        dst[pos] = word(sum_u / 4.f);
        dst[pos + 1] = word(sum_v / 4.f);
    }
}

#include "rgb.cuh"

// Matches SdrSource in hdr.rs. A zero pitch selects a CUDA texture.
struct SdrSource {
    unsigned long long source;
    const double *linear;
    const unsigned *pq;
    const uchar4 *badge;
    int pitch, top, bgra;
    int bx, by, bw, bh, badge_stride;

    __device__ __forceinline__ uchar4 read(int x, int y) const {
        if (pitch == 0) return TexFetch{source}.read(x, top + y);
        return LinearFetch{reinterpret_cast<const unsigned char *>(source), pitch}.read(x, top + y);
    }

    __device__ __forceinline__ unsigned code(double v) const {
        // The matrix has nonnegative weights summing to one per channel.
        return pq[(unsigned)(v * 4095.0 + 0.5)];
    }

    __device__ __forceinline__ unsigned pack(unsigned r8, unsigned g8, unsigned b8) const {
        double r = linear[r8], g = linear[g8], b = linear[b8];
        return code(0.627404 * r + 0.329283 * g + 0.043313 * b)
             | code(0.069097 * r + 0.919540 * g + 0.011363 * b) << 10
             | code(0.016391 * r + 0.088013 * g + 0.895596 * b) << 20;
    }
};

// Match hdr::from_bgrx exactly, including double precision, lookup tables
// and rounding. The following pq_to_yuv launch consumes this strip on device.
extern "C" __global__ void sdr_to_pq(SdrSource src, unsigned *rgb, int width, int rows) {
    int x = blockIdx.x * blockDim.x + threadIdx.x;
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= width || y >= rows) return;
    unsigned r8, g8, b8;
    sample_rgb(src, x, y, src.bgra, src.badge, src.bx, src.by, src.bw, src.bh,
               src.badge_stride, r8, g8, b8);
    rgb[y * width + x] = src.pack(r8, g8, b8);
}

// Matches CanvasParams in hdr/canvas.rs. The input is a pitched device
// canvas or an uploaded lease with its original bridge pixel format.
struct CanvasParams {
    const unsigned char *src;
    unsigned *dst;
    const double *linear;
    const unsigned *pq;
    int sw, sh, src_stride, dst_stride;
    int w, h, left, top, fw, fh;
    int format, fade;
    unsigned bar, output_pq;
};

// Read leases using the same channel order, chroma positions and integer
// matrix as Format::bgr. Only RGB and packed PQ can be pitched.
__device__ __forceinline__ float3 preview_sample(const CanvasParams &p, int x, int y) {
    int i = y * p.src_stride + x;
    if (p.format == 11) {
        unsigned pix = reinterpret_cast<const unsigned *>(p.src)[i];
        const float *decode = reinterpret_cast<const float *>(p.linear);
        return make_float3(decode[pix & 1023], decode[(pix >> 10) & 1023], decode[(pix >> 20) & 1023]);
    }
    if (p.format == 0 || p.format == 1) {
        uchar4 c = reinterpret_cast<const uchar4 *>(p.src)[i];
        return p.format == 0 ? make_float3(c.x, c.y, c.z) : make_float3(c.z, c.y, c.x);
    }
    int n = p.sw * p.sh;
    int uv = n + (y / 2) * p.sw + (x & ~1);
    int u = p.src[p.format == 3 ? n + i : uv] - 128;
    int v = p.src[p.format == 3 ? 2 * n + i : uv + 1] - 128;
    bool avc = p.format == 7;
    int l = avc ? 298 * (int(p.src[i]) - 16) : 256 * int(p.src[i]);
    int r = l + (avc ? 409 : 403) * v;
    int g = l - (avc ? 100 : 48) * u - (avc ? 208 : 120) * v;
    int b = l + (avc ? 516 : 475) * u;
    return make_float3(min(255, max(0, (r + 128) >> 8)),
                       min(255, max(0, (g + 128) >> 8)),
                       min(255, max(0, (b + 128) >> 8)));
}

// A unit-width box at the pixel center gives bilinear interpolation. For
// reductions, integrate the entire source footprint, including partial edges.
struct Footprint {
    float lo, hi;

    __device__ Footprint(int i, int src, int dst) {
        float scale = float(src) / dst;
        if (scale <= 1.f) {
            lo = fminf(src - 1.f, fmaxf(0.f, (i + 0.5f) * scale - 0.5f));
            hi = lo + 1.f;
        } else {
            lo = i * scale;
            hi = fminf(float(src), (i + 1) * scale);
        }
    }

    __device__ float weight(int i) const {
        return fminf(hi, i + 1.f) - fmaxf(lo, float(i));
    }
};

// For CUDA arrays one hardware bilinear fetch combines up to four
// neighboring taps. Move its center according to the two overlap weights.
template<bool texture>
__device__ __forceinline__ float2 tap(const Footprint &f, int i) {
    float a = f.weight(i);
    if (!texture) return make_float2(0.f, a);
    float b = fmaxf(0.f, f.weight(i + 1));
    return make_float2(i + 0.5f + b / (a + b), a + b);
}

template<bool texture>
__device__ __forceinline__ float3 filtered(const CanvasParams &p, int x, int y) {
    if (!texture && p.fw == p.sw && p.fh == p.sh) return preview_sample(p, x, y);
    Footprint u(x, p.sw, p.fw), v(y, p.sh, p.fh);
    float3 sum = {};
    constexpr int step = texture ? 2 : 1;
    for (int j = int(v.lo); j < v.hi; j += step) {
        float2 ty = tap<texture>(v, j);
        for (int i = int(u.lo); i < u.hi; i += step) {
            float2 tx = tap<texture>(u, i);
            float weight = tx.y * ty.y;
            float3 c;
            if (texture) {
                float4 t = tex2D<float4>(reinterpret_cast<cudaTextureObject_t>(p.src), tx.x, ty.x);
                c = p.format == 0 ? make_float3(t.x, t.y, t.z) : make_float3(t.z, t.y, t.x);
            } else {
                c = preview_sample(p, i, j);
            }
            sum.x += weight * c.x;
            sum.y += weight * c.y;
            sum.z += weight * c.z;
        }
    }
    float inv = (texture ? 255.f : 1.f) / ((u.hi - u.lo) * (v.hi - v.lo));
    return make_float3(sum.x * inv, sum.y * inv, sum.z * inv);
}

// Invert the PQ decode table after averaging in linear light (100-nit units).
__device__ __forceinline__ unsigned pq10(float linear) {
    float v = __powf(linear * 0.01f, 2610.f / 16384.f);
    float code = __powf((3424.f + 2413.f * 32.f * v) / (4096.f + 2392.f * 32.f * v), 2523.f / 32.f);
    return min(1023u, __float2uint_rn(code * 1023.f));
}

__device__ __forceinline__ uchar4 display_rgb(const unsigned char *encode, float r, float g, float b);

template<int bits>
__device__ __forceinline__ unsigned blend(unsigned src, unsigned bg, int fade) {
    constexpr unsigned mask = (1u << bits) - 1;
    unsigned pixel = bits == 8 ? 0xff000000u : 0;
    #pragma unroll
    for (int shift = 0; shift < 3 * bits; shift += bits) {
        unsigned a = (src >> shift) & mask;
        unsigned b = (bg >> shift) & mask;
        pixel |= ((a * (256 - fade) + b * fade + 128) >> 8) << shift;
    }
    return pixel;
}

__device__ __forceinline__ unsigned tile_pixel(const CanvasParams &p, int x, int y) {
    if (unsigned(x) >= unsigned(p.fw) || unsigned(y) >= unsigned(p.fh)) return p.bar;
    if (p.format == 11 && p.output_pq && p.fw == p.sw && p.fh == p.sh)
        return reinterpret_cast<const unsigned *>(p.src)[y * p.src_stride + x];

    float3 c = p.src_stride ? filtered<false>(p, x, y) : filtered<true>(p, x, y);
    if (p.format == 11) {
        if (p.output_pq) return pq10(c.x) | pq10(c.y) << 10 | pq10(c.z) << 20;
        uchar4 rgb = display_rgb(reinterpret_cast<const unsigned char *>(p.pq), c.x, c.y, c.z);
        return rgb.x | rgb.y << 8 | rgb.z << 16 | 0xff000000u;
    }
    unsigned r = min(255u, __float2uint_rn(c.x));
    unsigned g = min(255u, __float2uint_rn(c.y));
    unsigned b = min(255u, __float2uint_rn(c.z));
    if (p.output_pq) {
        SdrSource lut = {};
        lut.linear = p.linear;
        lut.pq = p.pq;
        return lut.pack(r, g, b);
    }
    return r | g << 8 | b << 16 | 0xff000000u;
}

extern "C" __global__ void grid_tile(CanvasParams p) {
    int x = blockIdx.x * blockDim.x + threadIdx.x;
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= p.w || y >= p.h) return;
    int pos = y * p.dst_stride + x;
    unsigned pixel = tile_pixel(p, x - p.left, y - p.top);
    if (p.fade) {
        pixel = p.output_pq ? blend<10>(pixel, p.dst[pos], p.fade)
                            : blend<8>(pixel, p.dst[pos], p.fade);
    }
    p.dst[pos] = pixel;
}

extern "C" __global__ void pq_fade(CanvasParams p) {
    int x = blockIdx.x * blockDim.x + threadIdx.x;
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= p.w || y >= p.h) return;
    unsigned src = reinterpret_cast<const unsigned *>(p.src)[y * p.src_stride + x];
    p.dst[y * p.dst_stride + x] = blend<10>(src, p.bar, p.fade);
}

// Keep in sync with bridge-proto::hdr::sdr_bgr.
__device__ __forceinline__ unsigned char srgb(const unsigned char *table, float v) {
    return table[(unsigned)(fminf(1.f, fmaxf(0.f, v)) * 4095.f + 0.5f)];
}

__device__ __forceinline__ uchar4 display_rgb(const unsigned char *encode, float r, float g, float b) {
    float peak = fmaxf(r, fmaxf(g, b));
    float scale = peak > 0.75f ? (1.f - 0.0625f / (peak - 0.5f)) / peak : 1.f;
    r *= scale;
    g *= scale;
    b *= scale;
    return make_uchar4(
        srgb(encode, 1.660491f * r - 0.587641f * g - 0.072850f * b),
        srgb(encode, -0.124550f * r + 1.132900f * g - 0.008350f * b),
        srgb(encode, -0.018151f * r - 0.100579f * g + 1.118730f * b), 255);
}

extern "C" __global__ void pq_display(CanvasParams p) {
    int x = blockIdx.x * blockDim.x + threadIdx.x;
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= p.w || y >= p.h) return;
    unsigned pix = reinterpret_cast<const unsigned *>(p.src)[y * p.src_stride + x];
    const float *decode = reinterpret_cast<const float *>(p.linear);
    const unsigned char *encode = reinterpret_cast<const unsigned char *>(p.pq);
    float r = decode[pix & 1023], g = decode[(pix >> 10) & 1023], b = decode[(pix >> 20) & 1023];
    reinterpret_cast<uchar4 *>(p.dst)[y * p.dst_stride + x] = display_rgb(encode, r, g, b);
}

// format = ScanoutColor in bits 0..1, RGB10 in bit 2. A zero stride
// denotes a CUDA texture. All three formats store blue in the low bits.
extern "C" __global__ void linux_scanout(CanvasParams p) {
    int x = blockIdx.x * blockDim.x + threadIdx.x;
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= p.w || y >= p.h) return;
    float r, g, b;
    auto tex = reinterpret_cast<cudaTextureObject_t>(p.src);
    if ((p.format & 4) && !p.src_stride) {
        float4 c = tex2D<float4>(tex, x, y);
        r = c.z; g = c.y; b = c.x;
    } else if (p.format & 4) {
        unsigned c = reinterpret_cast<const unsigned *>(p.src)[y * p.src_stride + x];
        r = ((c >> 20) & 1023) / 1023.f;
        g = ((c >> 10) & 1023) / 1023.f;
        b = (c & 1023) / 1023.f;
    } else {
        uchar4 c = p.src_stride ? reinterpret_cast<const uchar4 *>(p.src)[y * p.src_stride + x]
                                : tex2D<uchar4>(tex, x, y);
        r = c.z / 255.f; g = c.y / 255.f; b = c.x / 255.f;
    }
    int pos = y * p.dst_stride + x;
    if (p.format & 2) {
        // Both scanout and encoder use BT.2020 PQ. Repack to red in the low bits.
        unsigned cr = __float2uint_rn(r * 1023.f);
        unsigned cg = __float2uint_rn(g * 1023.f);
        unsigned cb = __float2uint_rn(b * 1023.f);
        // Optional lookup implements PQ(EOTF(code) * 100 / reference_white).
        if (p.pq) {
            cr = p.pq[cr];
            cg = p.pq[cg];
            cb = p.pq[cb];
        }
        p.dst[pos] = cr | cg << 10 | cb << 20;
        return;
    }
    if (p.format & 1) {
        // KWin also permits wide gamut with the SDR gamma 2.2 transfer.
        float lr = __powf(r, 2.2f), lg = __powf(g, 2.2f), lb = __powf(b, 2.2f);
        r = __powf(__saturatef(1.660491f*lr - 0.587641f*lg - 0.072850f*lb), 1.f/2.2f);
        g = __powf(__saturatef(-0.124550f*lr + 1.132900f*lg - 0.008350f*lb), 1.f/2.2f);
        b = __powf(__saturatef(-0.018151f*lr - 0.100579f*lg + 1.118730f*lb), 1.f/2.2f);
    }
    reinterpret_cast<uchar4 *>(p.dst)[pos] = make_uchar4(
        __float2uint_rn(r*255.f), __float2uint_rn(g*255.f), __float2uint_rn(b*255.f), 255);
}

// One warp fingerprints a 64-pixel row. Store rows of the same stripe
// consecutively so neighboring lanes can search neighboring displacements.
extern "C" __global__ void scroll_rows(const unsigned short *luma, int stride,
                                       int width, int height, unsigned *rows) {
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (y >= height) return;
    int lane = threadIdx.x;
    int x = 64 * blockIdx.x + 2 * lane;
    unsigned v = 0;
    if (x < width) {
        // PQ surfaces have even widths and 10 significant bits per sample.
        v = (luma[y * stride + x] >> 6) | (luma[y * stride + x + 1] << 4);
    }
    v = (v ^ (lane * 0x9e3779b9u)) * 0x85ebca6bu;
    v = (v ^ (v >> 16)) * 0xc2b2ae35u;
    for (int i = 16; i; i >>= 1)
        v ^= __shfl_xor_sync(0xffffffff, v, i);
    if (!lane) rows[blockIdx.x * height + y] = v;
}

// A warp matches a 64x16 strip against the last submitted picture. Require
// a unique match and leave static UI, repeated patterns and newly exposed
// regions to the encoder's own motion search.
extern "C" __global__ void scroll_hints(const unsigned *cur, const unsigned *prev,
                                        int width, int height, unsigned *out) {
    int lane = threadIdx.x;
    int y = 16 * (blockIdx.y * blockDim.y + threadIdx.y);
    if (y >= height) return;
    cur += blockIdx.x * height + y;
    // NVENC_EXTERNAL_ME_HINT: one L0 16x16 candidate, last of part and MB.
    // refidx=31 marks an invalid candidate. mvy is signed integer pixels.
    unsigned hint = (3u << 30) | (31u << 22);
    if (prev && y + 16 <= height) {
        prev += blockIdx.x * height + y;
        unsigned changed = __ballot_sync(0xffffffff, lane < 16 && cur[lane] != prev[lane]);
        if (changed) {
            int anchor = __ffs(changed) - 1;
            int found = 0, dy = 0;
            for (int d = max(-511, -y) + lane; d <= min(511, height - 16 - y); d += 32) {
                if (prev[d + anchor] != cur[anchor]) continue;
                int i = 0;
                while (i < 16 && prev[d + i] == cur[i]) ++i;
                if (i == 16) {
                    dy = d;
                    ++found;
                }
            }
            for (int i = 16; i; i >>= 1) {
                found += __shfl_xor_sync(0xffffffff, found, i);
                dy += __shfl_xor_sync(0xffffffff, dy, i);
            }
            if (found == 1) hint = (3u << 30) | ((dy & 1023u) << 12);
        }
    }
    int mb = blockIdx.x * 4 + lane;
    int cols = (width + 15) / 16;
    if (lane < 4 && mb < cols) out[y / 16 * cols + mb] = hint;
}
