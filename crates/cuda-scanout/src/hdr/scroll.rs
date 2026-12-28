// SPDX-License-Identifier: MIT
use super::{PqSurface, driver, ok};
use anyhow::{Result, ensure};

/// Double-buffered GPU row signatures and a CUDA-mapped NVENC hint table.
/// Only the motion vectors need a host address. Luma stays on the GPU.
pub struct ScrollHints {
    width: u32,
    height: u32,
    rows: [u64; 2],
    ready: bool,
    host: usize,
    device: u64,
    count: usize,
}

impl ScrollHints {
    pub fn new(surface: &PqSurface) -> Result<Self> {
        let (width, height) = (surface.width, surface.height);
        let count = (width.div_ceil(16) * height.div_ceil(16)) as usize;
        let mut hints = Self {
            width,
            height,
            count,
            rows: [0; 2],
            ready: false,
            host: 0,
            device: 0,
        };
        let d = driver()?;
        let _ctx = d.enter()?;
        for rows in &mut hints.rows {
            *rows = d.alloc_mem((width.div_ceil(64) * height) as usize * size_of::<u32>())?;
        }
        const CU_MEMHOSTALLOC_DEVICEMAP: u32 = 2;
        unsafe {
            ok(
                (d.host_alloc)(
                    &mut hints.host,
                    count * size_of::<u32>(),
                    CU_MEMHOSTALLOC_DEVICEMAP,
                ),
                "allocate scroll hints",
            )?;
            ok(
                (d.host_alias)(&mut hints.device, hints.host, 0),
                "map scroll hints",
            )?;
        }
        Ok(hints)
    }

    /// Set compare only when the reference is the preceding picture. An
    /// intra picture still supplies the signatures for the next comparison.
    pub fn update(&mut self, surface: &PqSurface, compare: bool) -> Result<()> {
        ensure!(
            (self.width, self.height) == (surface.width, surface.height),
            "scroll surface changed size"
        );
        let d = driver()?;
        let _ctx = d.enter()?;
        let mut src = surface.yuv;
        let mut stride = surface.pitch / 2;
        let mut cur = self.rows[0];
        let mut prev = if compare && self.ready {
            self.rows[1]
        } else {
            0
        };
        self.ready = false;
        let mut rows = [
            (&raw mut src).cast(),
            (&raw mut stride).cast(),
            (&raw mut self.width).cast(),
            (&raw mut self.height).cast(),
            (&raw mut cur).cast(),
        ];
        let mut hints = [
            (&raw mut cur).cast(),
            (&raw mut prev).cast(),
            (&raw mut self.width).cast(),
            (&raw mut self.height).cast(),
            (&raw mut self.device).cast(),
        ];
        let stripes = self.width.div_ceil(64);
        unsafe {
            for (kernel, height, args) in [
                (surface.kernels.scroll_rows, self.height, &mut rows),
                (
                    surface.kernels.scroll_hints,
                    self.height.div_ceil(16),
                    &mut hints,
                ),
            ] {
                ok(
                    (d.launch)(
                        kernel,
                        stripes,
                        height.div_ceil(8),
                        1,
                        32,
                        8,
                        1,
                        0,
                        0,
                        args.as_mut_ptr(),
                        std::ptr::null_mut(),
                    ),
                    "detect vertical scrolling",
                )?;
            }
            ok((d.sync)(), "synchronize scroll hints")?;
        }
        self.rows.swap(0, 1);
        self.ready = true;
        Ok(())
    }

    pub fn words(&self) -> &[u32] {
        if !self.ready {
            return &[];
        }
        // SAFETY: the synchronized kernel initialized one word per 16x16
        // block. The next write and deallocation require exclusive access.
        unsafe { std::slice::from_raw_parts(self.host as *const u32, self.count) }
    }
}

impl Drop for ScrollHints {
    fn drop(&mut self) {
        if let Ok(d) = driver()
            && let Ok(_ctx) = d.enter()
        {
            for p in self.rows {
                d.free_mem(p);
            }
            if self.host != 0 {
                unsafe {
                    (d.host_free)(self.host);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn pq_scroll_matches_only_unique_vertical_motion() -> Result<()> {
        const W: u32 = 210;
        const H: u32 = 578;
        const INVALID: u32 = (3 << 30) | (31 << 22);
        let mut surface = PqSurface::new(W, H, false)?;
        let mut scroll = ScrollHints::new(&surface)?;
        assert!(scroll.words().is_empty());

        // Static sidebar, moving text, ambiguous stripes, partial right edge.
        for (offset, compare, dy) in [
            (0, false, 0),
            (164, true, 164),
            (164, true, 0),
            (0, true, -164),
            (512, true, 0),
            (500, false, 0),
            (501, true, 1),
        ] {
            let pixels: Vec<_> = (0..W * H)
                .map(|i| {
                    let (x, y) = (i % W, i / W);
                    let row = match x / 64 {
                        0 => y,
                        2 => (y + offset) % 7,
                        _ => y + offset,
                    };
                    ((row * 17 + x * 3) & 1023) * 0x100401
                })
                .collect();
            surface.convert(&pixels, H)?;
            scroll.update(&surface, compare)?;
            let words = scroll.words();
            assert_eq!(words.len(), (W.div_ceil(16) * H.div_ceil(16)) as usize);
            for (i, &hint) in words.iter().enumerate() {
                let x = i as u32 % W.div_ceil(16) * 16;
                let y = (i as u32 / W.div_ceil(16) * 16) as i32;
                let expected = if dy != 0
                    && matches!(x / 64, 1 | 3)
                    && y + 16 <= H as i32
                    && (0..=H as i32 - 16).contains(&(y + dy))
                {
                    (3 << 30) | (((dy as u32) & 1023) << 12)
                } else {
                    INVALID
                };
                assert_eq!(hint, expected, "at {x},{y} with offset {offset}");
            }
        }
        Ok(())
    }
}
