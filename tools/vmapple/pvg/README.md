# VMApple graphics sources

Run `tools/vmapple/build-pvg` from the repository root. The [bootstrap
script](bootstrap) exports these revisions, applies the corresponding patches
and runs the [build and tests](compile) in Podman.

| Source | Local changes |
| --- | --- |
| [Ambrosia](https://github.com/steelbrain/ambrosia/tree/1b924d95f077b6e84f300f40fe1dbd1788772f69) | Firmware and boot display setup |
| [Reims vGPU](https://github.com/steelbrain/reims-vgpu/tree/f3cbad7fa3203cce9ae4d66a3e9887ad3c52573c) | PVG display, IOSurface handling and Linux host integration |
| [metal2vulkan](https://github.com/steelbrain/metal2vulkan/tree/fa07d59e81580a8f1378077a1f2e38da0cc90b9a) | Translation runtime and resource reuse |

Each pinned Cargo workspace declares `GPL-2.0-or-later OR LGPL-3.0-or-later`.
Refer to the license files in each exported source tree. The build also
downloads the [Reims KVM configuration](https://github.com/steelbrain/reims-vgpu/blob/d06718de7bf23fa45668bd84c056a1ec6045c893/firmware/ambrosia/kvm.plist)
and verifies its SHA-256 before use.

Set `VVV_PVG_SOURCE` to an optional local directory of Git repositories
named `ambrosia`, `reims` and `metal2vulkan`. Only committed source at
the pinned revisions is exported. If a revision or patch changes, move
the corresponding exported directory under `.cache/pvg/` aside before
rebuilding. See the [guest guide](../../../crates/vmapple/README.md) for
prerequisites, launch instructions and limitations.

## Reusing GPU imports on Linux

For a writable IOSurface that maps multiple runs of guest pages, Reims counts
successful pointer-backed buffer creations at offset zero. On the 16th use it
tries once to keep the GPU import alive between guest buffers. This avoids
retaining imports for most short-lived surfaces created during resizes.

A private buffer outside the guest GPU address space holds the mapping.
It releases its reference when the surface dies, so a guest buffer can
outlive the surface and finish using the pages safely. There is no global
budget or eviction pass. Memory held by the driver can grow with the number
and size of live surfaces that cross the threshold. If retention fails,
guest buffers continue to import and release the pages as usual.

## Guest graphics checks

In a logged-in macOS development guest, run
`osascript -l JavaScript check-linear-textures.js` from this directory.
The [Metal check](check-linear-textures.js) expects the PVG device to
advertise 16-byte linear texture alignment and verifies texels and
padding for four formats at 16-, 64- and 256-byte row pitches.

Use Safari to open [the WebGL 2 check](check-webgl.html) and
[the WebGPU check](check-webgpu.html) from a secure origin such as
localhost in the guest. WebGL checks readback with antialiasing requested
and disabled, then exercises uniform buffers. WebGPU checks a 4× MSAA
pass with depth, color resolve and readback. Check the result on the page
and watch for GPU process restarts in the guest.

## Measuring surface churn

Run `osascript -l JavaScript bench-surfaces.js` inside a macOS test guest
with Metal enabled. The [benchmark](bench-surfaces.js) times a 2752 × 2064
BGRA blit through command completion. It first reuses the destination for
30 samples, then creates a new IOSurface and Metal texture for each of 60
samples. Each series skips five warmups and checks the last copy against
the source outside the timed section. Allow about 1.5 GiB for the fresh
destinations if the guest retains them all.

The difference includes guest allocation, mapping and texture setup.
Measure presentation separately. WebKit can issue more animation callbacks
than the renderer presents frames.

Open [bench-webgl.html](bench-webgl.html) in the guest and select
**Run fullscreen**. The test draws one 2752 × 2064 WebGL 2 canvas for
20 seconds. Launch the renderer with
`REIMS_VGPU_LOG=warn,reims_vgpu_core::iosurface::table=debug` and count
` made, IOSurface ` lines during the run, excluding the initial fullscreen
transition. This counts new mappings of all sizes across the desktop.
In `frames.log`, compare the changes in columns 2 and 5 (completed desktop
frames and guest presents) over the elapsed nanoseconds in column 1.

For pacing, set `REIMS_VGPU_TRACE` to a separate file for each run.
A display swap (`cmd` opcode 8) can name a graphics FIFO and stamp it
needs. Compare the time from `cmd` to `bar` (dependencies satisfied) with
the time from `presented` to frame export. On Linux the trace uses
`CLOCK_MONOTONIC_RAW` and `frames.log` uses `CLOCK_MONOTONIC`. Sample both
clocks throughout the run to align timestamps. An `imp 6` event records
a buffer over a surface's base address. Several such buffers can share
one Vulkan import while their lifetimes overlap.

Record the guest WebKit build with the results.
[WebKit change 323882](https://github.com/WebKit/WebKit/commit/33bdc3c5ad47961c02aeca80ca80a5029ef002e9)
keeps up to two retired WebGL surfaces and reuses them when the compositor
releases them. The browser controls that decision. Reims cannot substitute
an old surface for a fresh allocation backed by different guest pages.
