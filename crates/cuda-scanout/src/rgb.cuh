// SPDX-License-Identifier: MIT
#pragma once

struct LinearFetch {
    const unsigned char *src;
    int src_stride;

    __device__ __forceinline__ uchar4 read(int x, int y) const {
        return reinterpret_cast<const uchar4 *>(src + (size_t)y * (size_t)src_stride)[x];
    }
};

struct TexFetch {
    cudaTextureObject_t tex;

    __device__ __forceinline__ uchar4 read(int x, int y) const {
        return tex2D<uchar4>(tex, (float)x, (float)y);
    }
};

template <typename Fetch>
__device__ __forceinline__ void sample_rgb(
    const Fetch &fetch,
    int sx,
    int sy,
    int is_bgra,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride,
    unsigned int &r,
    unsigned int &g,
    unsigned int &b) {
    uchar4 px = fetch.read(sx, sy);
    r = is_bgra ? px.z : px.x;
    g = px.y;
    b = is_bgra ? px.x : px.z;
    if (badge && sx >= bx && sx < bx + bw && sy >= by && sy < by + bh) {
        uchar4 fg = badge[(sy - by) * badge_stride + (sx - bx)];
        unsigned int a = fg.w;
        r = (fg.x * a + r * (255u - a) + 127u) / 255u;
        g = (fg.y * a + g * (255u - a) + 127u) / 255u;
        b = (fg.z * a + b * (255u - a) + 127u) / 255u;
    }
}
