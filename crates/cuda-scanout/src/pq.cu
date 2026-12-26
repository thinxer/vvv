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
                                     int width, int rows, int height, int stride,
                                     int full_chroma) {
    int x = 2 * (blockIdx.x * blockDim.x + threadIdx.x);
    int y = 2 * (blockIdx.y * blockDim.y + threadIdx.y);
    if (x >= width || y >= height) return;
    int plane = height * stride;
    float sum_u = 0.f, sum_v = 0.f;
    #pragma unroll
    for (int dy = 0; dy < 2; ++dy) {
        // Repeat the last real row to pad the final strip.
        int src = min(y + dy, rows - 1) * width + x;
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
    double r = src.linear[r8], g = src.linear[g8], b = src.linear[b8];
    rgb[y * width + x] = src.code(0.822462 * r + 0.177538 * g)
                      | src.code(0.033194 * r + 0.966806 * g) << 10
                      | src.code(0.017083 * r + 0.072397 * g + 0.910520 * b) << 20;
}
