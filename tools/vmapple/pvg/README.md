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
