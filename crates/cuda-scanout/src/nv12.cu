// Build: nvcc -ptx -arch=compute_75 nv12.cu -o nv12.ptx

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

struct YuvCoeffs {
    int yr, yg, yb;
    int ur, ug, ub;
    int vr, vg, vb;
    int y_off;
};

__device__ __forceinline__ YuvCoeffs load_coeffs(int color_mode) {
    // Scaled by 65536.
    // color_mode: 0 = BT.709 limited, 1 = BT.709 full, 2 = BT.601 limited.
    if (color_mode == 1) {
        return YuvCoeffs{13933, 46871, 4732, -7509, -25259, 32768, 32768, -29763, -3005, 0};
    } else if (color_mode == 2) {
        return YuvCoeffs{16829, 33038, 6416, -9714, -19070, 28784, 28784, -24103, -4681, 16};
    }
    return YuvCoeffs{11966, 40254, 4064, -6596, -22189, 28784, 28784, -26145, -2639, 16};
}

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

__device__ __forceinline__ unsigned char clamp_u8(int v) {
    return (unsigned char)min(max(v, 0), 255);
}

template <typename Fetch>
__device__ __forceinline__ void to_nv12_impl(
    const Fetch &fetch,
    unsigned char *dst,
    int dst_pitch,
    int dst_width,
    int dst_height,
    int src_width,
    int src_top,
    int src_rows,
    int is_bgra,
    int color_mode,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride) {
    int x = (int)(blockIdx.x * blockDim.x + threadIdx.x) * 2;
    int y = (int)(blockIdx.y * blockDim.y + threadIdx.y) * 2;
    if (x >= dst_width || y >= dst_height) return;

    YuvCoeffs k = load_coeffs(color_mode);
    int max_x = src_width - 1;
    int max_y = src_rows - 1;
    bool visible = (x + 1 < src_width) && (y + 1 < src_rows);

    unsigned int rs = 0, gs = 0, bs = 0;

    if (visible) {
        for (int j = 0; j < 2; j++) {
            int sy = src_top + y + j;
            unsigned char *y_row = dst + (size_t)(y + j) * (size_t)dst_pitch;
            for (int i = 0; i < 2; i++) {
                int sx = x + i;
                unsigned int r, g, b;
                sample_rgb(fetch, sx, sy, is_bgra, badge, bx, by, bw, bh, badge_stride, r, g, b);
                rs += r;
                gs += g;
                bs += b;
                int luma = (((int)r * k.yr + (int)g * k.yg + (int)b * k.yb + 32768) >> 16) + k.y_off;
                y_row[sx] = clamp_u8(luma);
            }
        }
    } else {
        int cx0 = min(x, max(0, src_width - 2));
        int cy0 = min(y, max(0, src_rows - 2));
        for (int j = 0; j < 2; j++) {
            int ly = src_top + min(y + j, max_y);
            int cy = src_top + min(cy0 + j, max_y);
            int py = y + j;
            bool write_y_row = py < dst_height;
            unsigned char *y_row = dst + (size_t)py * (size_t)dst_pitch;
            for (int i = 0; i < 2; i++) {
                int lx = min(x + i, max_x);
                int px = x + i;
                unsigned int r, g, b;
                sample_rgb(fetch, lx, ly, is_bgra, badge, bx, by, bw, bh, badge_stride, r, g, b);
                if (write_y_row && px < dst_width) {
                    int luma = (((int)r * k.yr + (int)g * k.yg + (int)b * k.yb + 32768) >> 16) + k.y_off;
                    y_row[px] = clamp_u8(luma);
                }
                int cx = min(cx0 + i, max_x);
                if (cx == lx && cy == ly) {
                    rs += r;
                    gs += g;
                    bs += b;
                } else {
                    unsigned int cr, cg, cb;
                    sample_rgb(fetch, cx, cy, is_bgra, badge, bx, by, bw, bh, badge_stride, cr, cg, cb);
                    rs += cr;
                    gs += cg;
                    bs += cb;
                }
            }
        }
    }

    int rm = (int)((rs + 2u) >> 2);
    int gm = (int)((gs + 2u) >> 2);
    int bm = (int)((bs + 2u) >> 2);
    unsigned char u = clamp_u8((rm * k.ur + gm * k.ug + bm * k.ub + 8421376) >> 16);
    unsigned char v = clamp_u8((rm * k.vr + gm * k.vg + bm * k.vb + 8421376) >> 16);
    unsigned char *uv_dst = dst + (size_t)(dst_height + (y >> 1)) * (size_t)dst_pitch + x;
    *reinterpret_cast<uchar2 *>(uv_dst) = make_uchar2(u, v);
}

extern "C" __global__ void to_nv12_linear(
    const unsigned char *src,
    int src_stride,
    unsigned char *dst,
    int dst_pitch,
    int dst_width,
    int dst_height,
    int src_width,
    int src_top,
    int src_rows,
    int is_bgra,
    int color_mode,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride) {
    LinearFetch fetch{src, src_stride};
    to_nv12_impl(
        fetch, dst, dst_pitch, dst_width, dst_height, src_width, src_top, src_rows,
        is_bgra, color_mode, badge, bx, by, bw, bh, badge_stride);
}

extern "C" __global__ void to_nv12_tex(
    cudaTextureObject_t tex,
    unsigned char *dst,
    int dst_pitch,
    int dst_width,
    int dst_height,
    int src_width,
    int src_top,
    int src_rows,
    int is_bgra,
    int color_mode,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride) {
    TexFetch fetch{tex};
    to_nv12_impl(
        fetch, dst, dst_pitch, dst_width, dst_height, src_width, src_top, src_rows,
        is_bgra, color_mode, badge, bx, by, bw, bh, badge_stride);
}

template <typename Fetch>
__device__ __forceinline__ void to_yuv444_impl(
    const Fetch &fetch,
    unsigned char *dst,
    int dst_pitch,
    int dst_width,
    int dst_height,
    int src_width,
    int src_top,
    int src_rows,
    int is_bgra,
    int color_mode,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride) {
    int x = (int)(blockIdx.x * blockDim.x + threadIdx.x);
    int y = (int)(blockIdx.y * blockDim.y + threadIdx.y);
    if (x >= dst_width || y >= dst_height) return;

    YuvCoeffs k = load_coeffs(color_mode);
    int sx = min(x, src_width - 1);
    int sy = src_top + min(y, src_rows - 1);
    unsigned int r, g, b;
    sample_rgb(fetch, sx, sy, is_bgra, badge, bx, by, bw, bh, badge_stride, r, g, b);

    int luma = (((int)r * k.yr + (int)g * k.yg + (int)b * k.yb + 32768) >> 16) + k.y_off;
    unsigned char u = clamp_u8(((int)r * k.ur + (int)g * k.ug + (int)b * k.ub + 8421376) >> 16);
    unsigned char v = clamp_u8(((int)r * k.vr + (int)g * k.vg + (int)b * k.vb + 8421376) >> 16);

    size_t pitch = (size_t)dst_pitch;
    size_t h = (size_t)dst_height;
    size_t row = (size_t)y;
    dst[row * pitch + (size_t)x] = clamp_u8(luma);
    dst[(h + row) * pitch + (size_t)x] = u;
    dst[(2u * h + row) * pitch + (size_t)x] = v;
}

extern "C" __global__ void to_yuv444_linear(
    const unsigned char *src,
    int src_stride,
    unsigned char *dst,
    int dst_pitch,
    int dst_width,
    int dst_height,
    int src_width,
    int src_top,
    int src_rows,
    int is_bgra,
    int color_mode,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride) {
    LinearFetch fetch{src, src_stride};
    to_yuv444_impl(
        fetch, dst, dst_pitch, dst_width, dst_height, src_width, src_top, src_rows,
        is_bgra, color_mode, badge, bx, by, bw, bh, badge_stride);
}

extern "C" __global__ void to_yuv444_tex(
    cudaTextureObject_t tex,
    unsigned char *dst,
    int dst_pitch,
    int dst_width,
    int dst_height,
    int src_width,
    int src_top,
    int src_rows,
    int is_bgra,
    int color_mode,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride) {
    TexFetch fetch{tex};
    to_yuv444_impl(
        fetch, dst, dst_pitch, dst_width, dst_height, src_width, src_top, src_rows,
        is_bgra, color_mode, badge, bx, by, bw, bh, badge_stride);
}
