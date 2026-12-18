// Build: nvcc -ptx -arch=compute_75 fit.cu -o fit.ptx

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
__device__ __forceinline__ uchar4 sample_guest_px(
    const Fetch &fetch,
    int sx,
    int sy,
    int src_bgra,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride) {
    uchar4 px = fetch.read(sx, sy);
    unsigned int r = src_bgra ? px.z : px.x;
    unsigned int g = px.y;
    unsigned int b = src_bgra ? px.x : px.z;
    if (badge && sx >= bx && sx < bx + bw && sy >= by && sy < by + bh) {
        uchar4 fg = badge[(sy - by) * badge_stride + (sx - bx)];
        unsigned int a = fg.w;
        r = (fg.x * a + r * (255u - a) + 127u) / 255u;
        g = (fg.y * a + g * (255u - a) + 127u) / 255u;
        b = (fg.z * a + b * (255u - a) + 127u) / 255u;
    }
    return make_uchar4((unsigned char)r, (unsigned char)g, (unsigned char)b, 255);
}

template <typename Fetch>
__device__ __forceinline__ void fit_impl(
    const Fetch &fetch,
    int sw,
    int sh,
    int src_bgra,
    uchar4 *dst,
    int dst_pitch_px,
    int w,
    int h,
    int left,
    int top,
    int fw,
    int fh,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride,
    const uchar4 *cursor,
    int cx,
    int cy,
    int cw,
    int ch,
    const uchar4 *button,
    int btn_x,
    int btn_y,
    int btn_w,
    int btn_h,
    int btn_stride) {
    int x = blockIdx.x * blockDim.x + threadIdx.x;
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= w || y >= h) return;

    uchar4 color = make_uchar4(16, 19, 24, 255);
    if (x >= left && x < left + fw && y >= top && y < top + fh) {
        float sx = fmaxf(0.0f, (x - left + 0.5f) * sw / fw - 0.5f);
        float sy = fmaxf(0.0f, (y - top + 0.5f) * sh / fh - 0.5f);
        int ix = int(sx), iy = int(sy);
        int ix1 = min(ix + 1, sw - 1);
        int iy1 = min(iy + 1, sh - 1);
        uchar4 a = sample_guest_px(fetch, ix, iy, src_bgra, badge, bx, by, bw, bh, badge_stride);
        uchar4 b = sample_guest_px(fetch, ix1, iy, src_bgra, badge, bx, by, bw, bh, badge_stride);
        uchar4 c = sample_guest_px(fetch, ix, iy1, src_bgra, badge, bx, by, bw, bh, badge_stride);
        uchar4 d = sample_guest_px(fetch, ix1, iy1, src_bgra, badge, bx, by, bw, bh, badge_stride);
        float u = sx - ix, v = sy - iy;
        color.x = __float2uint_rn((a.x * (1 - u) + b.x * u) * (1 - v) + (c.x * (1 - u) + d.x * u) * v);
        color.y = __float2uint_rn((a.y * (1 - u) + b.y * u) * (1 - v) + (c.y * (1 - u) + d.y * u) * v);
        color.z = __float2uint_rn((a.z * (1 - u) + b.z * u) * (1 - v) + (c.z * (1 - u) + d.z * u) * v);
        if (cursor) {
            int i = (x - left) * sw / fw - cx, j = (y - top) * sh / fh - cy;
            if (unsigned(i) < unsigned(cw) && unsigned(j) < unsigned(ch)) {
                uchar4 fg = cursor[j * cw + i]; // Host ARGB words are BGRA in memory.
                unsigned a = fg.w;
                color = make_uchar4(
                    (fg.z * a + color.x * (255 - a) + 127) / 255,
                    (fg.y * a + color.y * (255 - a) + 127) / 255,
                    (fg.x * a + color.z * (255 - a) + 127) / 255,
                    255);
            }
        }
    }
    if (button && x >= btn_x && x < btn_x + btn_w && y >= btn_y && y < btn_y + btn_h) {
        uchar4 fg = button[(y - btn_y) * btn_stride + (x - btn_x)];
        unsigned a = fg.w;
        color = make_uchar4(
            (fg.x * a + color.x * (255 - a) + 127) / 255,
            (fg.y * a + color.y * (255 - a) + 127) / 255,
            (fg.z * a + color.z * (255 - a) + 127) / 255,
            255);
    }
    dst[y * dst_pitch_px + x] = color;
}

extern "C" __global__ void fit_linear(
    const unsigned char *src,
    int src_stride,
    int sw,
    int sh,
    int src_bgra,
    uchar4 *dst,
    int dst_pitch_px,
    int w,
    int h,
    int left,
    int top,
    int fw,
    int fh,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride,
    const uchar4 *cursor,
    int cx,
    int cy,
    int cw,
    int ch,
    const uchar4 *button,
    int btn_x,
    int btn_y,
    int btn_w,
    int btn_h,
    int btn_stride) {
    LinearFetch fetch{src, src_stride};
    fit_impl(
        fetch, sw, sh, src_bgra, dst, dst_pitch_px, w, h, left, top, fw, fh,
        badge, bx, by, bw, bh, badge_stride,
        cursor, cx, cy, cw, ch,
        button, btn_x, btn_y, btn_w, btn_h, btn_stride);
}

extern "C" __global__ void fit_tex(
    cudaTextureObject_t tex,
    int sw,
    int sh,
    int src_bgra,
    uchar4 *dst,
    int dst_pitch_px,
    int w,
    int h,
    int left,
    int top,
    int fw,
    int fh,
    const uchar4 *badge,
    int bx,
    int by,
    int bw,
    int bh,
    int badge_stride,
    const uchar4 *cursor,
    int cx,
    int cy,
    int cw,
    int ch,
    const uchar4 *button,
    int btn_x,
    int btn_y,
    int btn_w,
    int btn_h,
    int btn_stride) {
    TexFetch fetch{tex};
    fit_impl(
        fetch, sw, sh, src_bgra, dst, dst_pitch_px, w, h, left, top, fw, fh,
        badge, bx, by, bw, bh, badge_stride,
        cursor, cx, cy, cw, ch,
        button, btn_x, btn_y, btn_w, btn_h, btn_stride);
}

// The picker background is already an RGBA canvas at the viewer resolution.
// Fade it to the letterbox color before drawing the moving desktop on top.
extern "C" __global__ void fade_grid(
    const uchar4 *src, int src_pitch_px, uchar4 *dst, int dst_pitch_px,
    int width, int height, unsigned fade) {
    int x = blockIdx.x * blockDim.x + threadIdx.x;
    int y = blockIdx.y * blockDim.y + threadIdx.y;
    if (x >= width || y >= height) return;
    uchar4 p = src[y * src_pitch_px + x];
    unsigned keep = 256u - fade;
    dst[y * dst_pitch_px + x] = make_uchar4(
        (p.x * keep + 16u * fade + 128u) >> 8,
        (p.y * keep + 19u * fade + 128u) >> 8,
        (p.z * keep + 24u * fade + 128u) >> 8, 255);
}
