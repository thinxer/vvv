# VMApple graphics and firmware

From the checkout root, run `tools/vmapple/build-pvg` to build and install
`.cache/vmapple/crosvm-vmapple` and `.cache/vmapple/vvv-pvg`. Rebuild both
after upgrading. C1 is the only PVG renderer. See the
[guest guide](../../../crates/vmapple/README.md) and
[worker and replay guide](../../../crates/pvg/README.md) for launch and verification.

## Renderer

The [runtime wrapper](rt) fetches the product crates at
[metal2vulkan 34f0d7c](https://github.com/steelbrain/metal2vulkan/tree/34f0d7c2c839b5e70de5c64ae2224ffb22ae036a).
Each new pin gets its own checkout in `.cache/pvg-rt/sources/<revision>`.
The wrapper can reuse a clean `.cache/pvg-rt/upstream` at the same commit.
It builds a separate copy keyed by revision and patch contents using
[the worker lockfile](../../../crates/pvg/Cargo.lock). The [standard series](series.sh) applies
a [large constant table test](experiments/constant-tables.patch) and patches for
[two-plane copies](experiments/alpha-blit.patch), [texture memory](experiments/texture-pages.patch),
[linear textures over GB10 heap buffers](experiments/heap-linear.patch),
[deferred sample uploads](experiments/host-sampling.patch),
[overlapping restores](experiments/early-restore.patch),
[caller-assisted submission](experiments/inline-submit.patch),
[ordered RGBA16Float writes on GB10](experiments/ordered-color.patch),
[reuse of idle private allocations](experiments/private-idle.patch),
[GPU progress](experiments/gpu-progress.patch) and
[memory reporting](experiments/renderer-memory.patch).
Linear attachments and copy timing require explicit experimental builds.
`tools/vmapple/pvg/rt check` downloads six pinned shader fixtures on demand
and verifies their SHA-256 hashes. With a local conformance checkout and
its LLVM assembler (or `METAL2VULKAN_LLVM_AS`), it also assembles the
public framebuffer fetch and fragment discard checks for GB10.
Building the worker requires no fixtures.

## VideoToolbox

The wrapper also fetches the video core, codec and NVIDIA crates from
[Reims f3cbad7](https://github.com/steelbrain/reims-vgpu/tree/f3cbad7fa3203cce9ae4d66a3e9887ad3c52573c).
The [device patch](video/device.patch) passes checked IOSurface mappings
through the codec interfaces and requires device transfers. The
[CUDA input implementation](video/device.rs) uses the workspace's NVENC
bindings. See [guest video verification](../../../crates/vmapple/README.md#video-in-the-guest).

## Firmware

Run `tools/vmapple/pvg/bootstrap` before preparing or refreshing firmware.
It applies [the firmware patch](ambrosia.patch) to
[Ambrosia 1b924d9](https://github.com/steelbrain/ambrosia/tree/1b924d95f077b6e84f300f40fe1dbd1788772f69)
and runs the [build and tests](compile) in workspace Podman. The
[KVM GIC configuration](https://github.com/steelbrain/reims-vgpu/blob/d06718de7bf23fa45668bd84c056a1ec6045c893/firmware/ambrosia/kvm.plist)
is a separate SHA-256-checked input to the firmware bundle.
Pass `--pvg "$PWD/.cache/pvg"` to `tools/vmapple/prepare`. For the
[26C62 clock profile](../../../docs/vmapple-timebase.md), supply the
original restore `config.cpio` alongside the disk or via `--restore-bundle`.

Set `VVV_PVG_SOURCE` to an optional directory containing an `ambrosia`
Git mirror. Only the pinned commit is exported. If the pin or patch
changes, move `.cache/pvg/ambrosia` aside before rebuilding it.
Both upstream Cargo workspaces declare `GPL-2.0-or-later OR LGPL-3.0-or-later`.
See the license files in the exported source trees.

## Guest graphics checks

In a logged-in macOS development guest, run
`osascript -l JavaScript check-linear-textures.js` from this directory.
The [Metal check](check-linear-textures.js) expects the PVG device to
advertise 16-byte linear texture alignment and verifies texels and
padding for four formats at 16-, 64- and 256-byte row pitches.

Run `osascript -l JavaScript check-render-state.js` to check triangle fill
and the viewport and scissor arrays. Two instances select different
viewport indices. A blit waits on the render encoder's fence before
copying the result. The check compares all 64 × 64 pixels after each
draw in fill, line and fill modes.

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
