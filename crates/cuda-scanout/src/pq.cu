// SPDX-License-Identifier: MIT
// Build: nvcc -ptx -arch=compute_75 --fmad=false pq.cu -o pq.ptx
// Keep the operation order and rounding of the CPU fallback in Nvidia::convert_pq_cpu.
// The limited-range matrix yields positive codes in [64, 960].
__device__ __forceinline__ unsigned short word(float code) {
    return (unsigned short)(code + 0.5f) << 6;
}

// Each thread converts a 2x2 block of packed Display P3 PQ pixels. The NVENC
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
            float l = 0.2126f * r + 0.7152f * g + 0.0722f * b;
            float u = 512.f + (b - l) * (896.f / (1023.f * 1.8556f));
            float v = 512.f + (r - l) * (896.f / (1023.f * 1.5748f));
            int pos = (y + dy) * stride + x + dx;
            dst[pos] = word(64.f + l * (876.f / 1023.f));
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
        return code(0.822462 * r + 0.177538 * g)
             | code(0.033194 * r + 0.966806 * g) << 10
             | code(0.017083 * r + 0.072397 * g + 0.910520 * b) << 20;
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
    unsigned bar;
};

// Keep the sample positions and integer matrix of Format::bgr for leases.
__device__ __forceinline__ unsigned preview_sample(const CanvasParams &p, int x, int y) {
    int i = y * p.src_stride + x;
    if (p.format == 9) return reinterpret_cast<const unsigned *>(p.src)[i];
    SdrSource lut = {};
    lut.linear = p.linear;
    lut.pq = p.pq;
    if (p.format == 0 || p.format == 1) {
        uchar4 c = reinterpret_cast<const uchar4 *>(p.src)[i];
        return p.format == 0 ? lut.pack(c.x, c.y, c.z) : lut.pack(c.z, c.y, c.x);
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
    return lut.pack(min(255, max(0, (r + 128) >> 8)),
                    min(255, max(0, (g + 128) >> 8)),
                    min(255, max(0, (b + 128) >> 8)));
}

extern "C" __global__ void pq_tile(CanvasParams p) {
    int x = blockIdx.x * blockDim.x + threadIdx.x;
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= p.w || y >= p.h) return;
    unsigned pixel = p.bar;
    if (x >= p.left && x < p.left + p.fw && y >= p.top && y < p.top + p.fh)
        pixel = preview_sample(p, (x - p.left) * p.sw / p.fw, (y - p.top) * p.sh / p.fh);
    p.dst[y * p.dst_stride + x] = pixel;
}

extern "C" __global__ void pq_fade(CanvasParams p) {
    int x = blockIdx.x * blockDim.x + threadIdx.x;
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= p.w || y >= p.h) return;
    unsigned src = reinterpret_cast<const unsigned *>(p.src)[y * p.src_stride + x];
    unsigned pixel = 0;
    #pragma unroll
    for (int shift = 0; shift <= 20; shift += 10) {
        unsigned a = (src >> shift) & 1023;
        unsigned b = (p.bar >> shift) & 1023;
        pixel |= ((a * (256 - p.fade) + b * p.fade + 128) >> 8) << shift;
    }
    p.dst[y * p.dst_stride + x] = pixel;
}

// Only used by an SDR reader during a range change or standard RFB replay.
// Keep in sync with bridge-proto::hdr::sdr_bgr.
__device__ __forceinline__ unsigned char srgb(const unsigned char *table, float v) {
    return table[(unsigned)(fminf(1.f, fmaxf(0.f, v)) * 4095.f + 0.5f)];
}

extern "C" __global__ void pq_display(CanvasParams p) {
    int x = blockIdx.x * blockDim.x + threadIdx.x;
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= p.w || y >= p.h) return;
    unsigned pix = reinterpret_cast<const unsigned *>(p.src)[y * p.src_stride + x];
    const float *decode = reinterpret_cast<const float *>(p.linear);
    const unsigned char *encode = reinterpret_cast<const unsigned char *>(p.pq);
    float r = decode[pix & 1023], g = decode[(pix >> 10) & 1023], b = decode[(pix >> 20) & 1023];
    float peak = fmaxf(r, fmaxf(g, b));
    float scale = peak > 0.75f ? (1.f - 0.0625f / (peak - 0.5f)) / peak : 1.f;
    r *= scale;
    g *= scale;
    b *= scale;
    reinterpret_cast<uchar4 *>(p.dst)[y * p.dst_stride + x] = make_uchar4(
        srgb(encode, 1.22494f * r - 0.22494f * g),
        srgb(encode, -0.042057f * r + 1.042057f * g),
        srgb(encode, -0.019642f * r - 0.078655f * g + 1.098297f * b), 255);
}
