# Host-Side Fixes and Workarounds for Venus-Only (`venus-renderer`)

## Context and Tested Stack

`vvv-gpu` ([`crates/gpu`](../crates/gpu)) hosts the `vhost-user-gpu` device ([`crates/vhost-gpu`](../crates/vhost-gpu)) backed by the pure-Rust Venus renderer ([`crates/venus-renderer`](../crates/venus-renderer)), which loads host `libvulkan.so.1` directly with zero `libGL`/`libEGL`/`libgbm`/`libepoxy`/`libvirglrenderer` dependencies on the VM GPU path and forwards guest DMA-BUF scanouts over `scanout.sock` to pure-Rust `vvv-bridge`, keeping the guest root filesystem untouched. `VVV_VENUS_BACKEND=virgl` remains available as an optional fallback against `virglrenderer` built without `vrend`, with all NVIDIA workarounds isolated in [`crates/venus-renderer/src/nvidia_quirks.rs`](../crates/venus-renderer/src/nvidia_quirks.rs).

The pipeline spans six boundaries:

```text
Vanilla Guest (KWin/Mutter + GBM -> Mesa Zink -> Mesa Venus)
  --virtio-gpu--> Host vhost-user-gpu -> Host Venus Renderer (venus-renderer)
    -> Host NVIDIA Vulkan --OPAQUE_FD (OPTIMAL) / DMA-BUF--> Direct CUDA External Memory -> NVENC
```

Tested reference stack:

- **Host:** AArch64 Linux, NVIDIA GB10, driver `620.73.04` (`nvidia-drm.modeset=1`).
- **Guests (unmodified kernels/compositors):** Arch Linux GNOME arm64 (`GNOME 51.2` / `Mutter 51.2`, `Mesa 26.3.1`), Arch Linux KDE arm64 (`Mesa 26.2.7`, `KWin 6.8.3`, `Qt 6.12.0`), and Debian 13 GNOME arm64 (`GNOME 48.7` / `Mutter`).

Every active host-side workaround sits at a contract mismatch between adjacent layers: **structurally necessary config**, **capability shims**, and **driver/upstream bug workarounds**.

---

## Active Workarounds

| # | Fix & Location | Category | Root Cause Owner | NVIDIA-only? |
| --- | --- | --- | --- | --- |
| 1 | `systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink` ([`crates/vmm/src/supervisor.rs`](../crates/vmm/src/supervisor.rs)) | **Necessary** (config) | Upstream Mesa loader | No (all GPUs) |
| 2 | Canonical `VK_IMAGE_TILING_OPTIMAL` + dedicated `OPAQUE_FD` redirect for guest `LINEAR` / `mod 0` `COLOR_ATTACHMENT` scanouts (`nvidia_quirks.rs`, `physical_device.rs`, `device.rs`, `memory.rs`, `cuda-scanout`) | **Capability shim** | `virtio-gpu` linear scanout + Venus + NVIDIA Vulkan | Yes |
| 3 | `systemd.setenv=LIBGL_KOPPER_DISABLE=1` ([`crates/vmm/src/supervisor.rs`](../crates/vmm/src/supervisor.rs)) | **Workaround** (upstream bug) | Upstream Mesa Zink Kopper Wayland WSI + Qt6/KWin | No (all GPUs) |
| 4 | Non-exportable internal timeline fences (`alloc_sync_fence` in [`device.rs`](../crates/venus-renderer/src/device.rs)) | **Workaround** (driver bug) | NVIDIA driver (`580.x`–`620.73.04`) | Yes (faster everywhere) |
| 5 | Explicit linear plane-0 offset shift (`find_explicit_linear_plane0_layout_mut` in `nvidia_quirks.rs`, `device.rs`, `memory.rs`) | **Workaround** (driver bug) | NVIDIA driver (`580.x`–`620.73.04`) | Yes |
| 6 | Linear YUV plane (`R8`/`R8G8`/`R16`/`R16G16`) `COLOR_ATTACHMENT` promotion + speculative usage strip (`nvidia_quirks.rs`, `physical_device.rs`, `device.rs`) | **Capability shim** | Mesa Zink DMA-BUF import + NVIDIA linear limits | Yes |
| 7 | Video command-buffer & session/parameter `TempSlab` retention (`retain_video_obj_slabs` in [`context.rs`](../crates/venus-renderer/src/context.rs), [`device.rs`](../crates/venus-renderer/src/device.rs)) | **Workaround** (driver lifetime) | NVIDIA Vulkan Video driver | Yes (safe everywhere) |

---

## Architectural Breakdown

### 1. Structurally Necessary Contracts

#### #1: Kernel-cmdline Zink Selection (`crates/vmm/src/supervisor.rs`)

Disabling `vrend` leaves only `CAPSET_VENUS` (Vulkan) without `CAPSET_VIRGL` (`virgl2`). Guest Wayland/GBM compositors (KWin, EGL/GBM) still open `/dev/dri/renderD128` expecting a Gallium/OpenGL driver. Upstream Mesa has no automatic fallback from `virgl` to `zink` when a DRM render node lacks `CAPSET_VIRGL`.

When building the `crosvm` command line, [`crates/vmm/src/supervisor.rs`](../crates/vmm/src/supervisor.rs) (`effective_cmdline`) appends `systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink` to the kernel command line (unless `MESA_LOADER_DRIVER_OVERRIDE=` is already specified). Using a standard kernel/systemd mechanism propagates the override cleanly into `user@*.service` and Wayland compositors while keeping the guest disk image unmodified, and is vendor-independent (required for NVIDIA, AMD, and Intel hosts alike). For subprocesses that scrub `environ` (such as GNOME 51's `/usr/lib/gnome-control-center-print-renderer`, `pkexec`, or `su -`), persisting `<device driver="loader"><application name="Default"><option name="dri_driver" value="zink" /></application></device>` in `/etc/drirc` configures Mesa's `loader_get_driver_for_fd()` directly without relying on environment inheritance.

---

### 2. Capability Shim Driven by Linear-Only Scanouts

Standard `virtio-gpu` KMS planes and `SET_SCANOUT_BLOB` do not negotiate host GPU-vendor tiled DRM modifiers (such as NVIDIA block-linear) from host to guest. Consequently, KWin/Mutter/GBM allocate KMS scanout buffers with `DRM_FORMAT_MOD_LINEAR` (`mod=0`), and guest Zink renders directly into those images.

AMD and Intel drivers expose `VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT` on `LINEAR` / `DRM_FORMAT_MOD_LINEAR` in core Vulkan. NVIDIA does not expose it in core Vulkan—and its vendor extension `VK_NV_linear_color_attachment` has severe hardware limitations on Blackwell (causing fatal `Xid 69` `Class Error 0x9c` whenever a pitch-linear color attachment is bound alongside a block-linear depth/stencil attachment, as GNOME Mutter does for stencil clipping; rejecting `INPUT_ATTACHMENT | ATTACHMENT_FEEDBACK_LOOP`; and mis-aligning `MOD_0` pitches).

#### #2: Canonical `VK_IMAGE_TILING_OPTIMAL` + Dedicated `OPAQUE_FD` Redirect (`nvidia_quirks.rs`, `physical_device.rs`, `device.rs`, `memory.rs`, `cuda-scanout`)

Instead of enabling `VK_NV_linear_color_attachment`, `venus-renderer` redirects guest `LINEAR` / `DRM_FORMAT_MOD_LINEAR`-only single-plane 2D `COLOR_ATTACHMENT` scanout images (excluding `R8_UNORM` / `R8G8_UNORM` and multi-plane video formats) to a single canonical host **`VK_IMAGE_TILING_OPTIMAL`** `VkImage` backed by dedicated **`VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT`** device-local memory:

- [`promote_linear_color_attachment()`](../crates/venus-renderer/src/nvidia_quirks.rs) advertises `COLOR_ATTACHMENT_BIT` (+ `COLOR_ATTACHMENT_BLEND_BIT`) on `linearTilingFeatures` and `mod=0` for eligible RGB(A) scanout formats; [`physical_device.rs`](../crates/venus-renderer/src/physical_device.rs) redirects `vkGetPhysicalDeviceImageFormatProperties(2)` queries to `OPTIMAL` + `OPAQUE_FD` and reports `DEDICATED_ONLY` for `DMA_BUF_BIT_EXT`.
- [`device.rs`](../crates/venus-renderer/src/device.rs) redirects `vkCreateImage` / `vkGetDeviceImageMemoryRequirements` to `VK_IMAGE_TILING_OPTIMAL` + `OPAQUE_FD_BIT`, sets `prefersDedicatedAllocation = requiresDedicatedAllocation = VK_TRUE` in `vkGetImageMemoryRequirements2`, and synthesizes `vkGetImageSubresourceLayout(2)` (256B-aligned row pitch) and `vkGetImageDrmFormatModifierPropertiesEXT` (`modifier = 0`).
- [`memory.rs`](../crates/venus-renderer/src/memory.rs) exports dedicated allocations bound to redirected images via `VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT`, blocks CPU `RESOURCE_MAP_BLOB` (`MAP_CACHE_NONE`), and supports cross-context `vkGetMemoryResourcePropertiesMESA` for `BlobFdType::Opaque`.
- [`vhost-gpu`](../crates/vhost-gpu/src/device/scanout.rs) forwards the `OPAQUE_FD` and exact `allocationSize` over `streamer.sock` (`IMPORT_FLAG_OPAQUE_OPTIMAL`). Before presenting, `VenusBackend::sync_blob` checks the allocating device’s queue completions and waits for outstanding submissions. See [scanout synchronization](scanout-sync.md).
- [`crates/cuda-scanout`](../crates/cuda-scanout/src/dmabuf.rs) imports the `OPAQUE_FD` directly via `cuImportExternalMemory(CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD, CUDA_EXTERNAL_MEMORY_DEDICATED)` -> `cuExternalMemoryGetMappedMipmappedArray` -> `CUarray` -> `CUtexObject`, feeding hardware-detiled `tex2D<uchar4>` directly into the 1-pass `to_nv12_tex` and `fit_tex` CUDA kernels (and `cuMemcpy2D_v2` from `CU_MEMORYTYPE_ARRAY` for `read_bgra()`) with **zero extra GPU copy** and **zero command-buffer interception**.

---

### 3. Upstream and Driver-Bug Workarounds

#### #3: Disabling Zink Kopper (`systemd.setenv=LIBGL_KOPPER_DISABLE=1` in [`crates/vmm/src/supervisor.rs`](../crates/vmm/src/supervisor.rs))

On Mesa `26.2.7` + Qt `6.12.0` + KWin `6.8.3`, Zink's default Kopper path routes OpenGL/EGL Wayland presentation through `libvulkan_virtio.so`'s Wayland `VkSwapchainKHR` (`wp_fifo_v1`). During initial window map of Qt/QML apps such as KDE `systemsettings`, KWin's configure/resize sequence (`640x480 -> 930x646`) races with Kopper's async swapchain recreation: `{mesa vk display queue}` destroys `wp_fifo_v1` and recreates the `930x646` swapchain without ever calling `wl_surface.attach` / `commit()`, so Qt's `wl_surface.frame` callback never fires, the window is marked inexposed, and it never maps (~50% of launches on both `virglrenderer` and `venus-renderer`, and with both `wl_shm` and `zwp_linux_dmabuf_v1` WSI).

Setting `systemd.setenv=LIBGL_KOPPER_DISABLE=1` on the guest kernel command line alongside `MESA_LOADER_DRIVER_OVERRIDE=zink` keeps OpenGL/EGL fully GPU-accelerated on Zink (`zink Vulkan 1.4(Virtio-GPU Venus (...))`), but routes Wayland/X11 EGL/GLX buffers through Mesa's `dri2` loader + zero-copy `zwp_linux_dmabuf_v1` / DRI3 rather than Kopper Vulkan swapchains, eliminating the `systemsettings` launch stall on stock guest `libvulkan_virtio.so` while also restoring vsynced GLX at the active display refresh rate. (In [`patches/mesa/venus-26.2.7/upstream/0001-venus-wsi-drain-async-present-before-retiring-old-swapchain.patch`](../patches/mesa/venus-26.2.7/upstream/0001-venus-wsi-drain-async-present-before-retiring-old-swapchain.patch), draining `old_chain->mutex` in `vn_CreateSwapchainKHR()` before retiring `oldSwapchain` fixes the underlying `vn_wsi` async-present race directly for Kopper as well.)

#### #4: Non-Exportable Internal Timeline Fences (`device.rs`)

Unlike `virglrenderer/src/venus/vkr_queue.c`, [`VenusDevice::alloc_sync_fence()`](../crates/venus-renderer/src/device.rs) intentionally creates internal queue-timeline sync fences with `pNext = NULL` instead of chaining `VkExportFenceCreateInfo` (`VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT`). `venus-renderer` never calls `vkGetFenceFdKHR` on these internal fences — [`VenusQueue::submit_sync()`](../crates/venus-renderer/src/queue.rs) only passes them to `vkQueueSubmit(q, 0, NULL, fence)` and `queue_wait_thread()` waits on them via `vkWaitForFences()`.

On NVIDIA drivers (`580.x` through `620.73.04`), calling `vkWaitForFences()` on an unsignaled `SYNC_FD`-exportable fence falls back to a 10 ms blind `ppoll` sleep instead of waiting on the NVIDIA sync fd with `POLLIN|POLLPRI`, stalling both compositors (`vkr-queue-4`) and 3D clients (`vkr-queue-*`) down to `~33–49 FPS` at `60 Hz`. Keeping internal sync fences non-exportable restores interrupt-driven fence waits while keeping `VK_KHR_external_fence_fd` enabled for guest `vkResetFenceResourceMESA`.

#### #5: Explicit Linear Plane-0 Offset Shift (`nvidia_quirks.rs`, `device.rs`, `memory.rs`)

When Mesa Zink imports the UV (`GR88`) plane of an NV12 video DMA-BUF, it creates a non-disjoint single-plane `DRM_FORMAT_MOD_LINEAR` image with a non-zero `VkImageDrmFormatModifierExplicitCreateInfoEXT::pPlaneLayouts[0].offset`. On NVIDIA drivers (`580.x` through `620.73.04`), `vkCreateImage` with `pPlaneLayouts[0].offset > 0` drops the offset from `vkGetImageMemoryRequirements(2)` and texture sampling, causing the sampler to read from offset `0` (severe green/magenta chroma corruption).

[`find_explicit_linear_plane0_layout_mut()`](../crates/venus-renderer/src/nvidia_quirks.rs) zeroes `pPlaneLayouts[0].offset` at `vkCreateImage` time and shifts the offset onto `vkBindImageMemory(2)::memoryOffset`, adjusts `vkGetImageMemoryRequirements(2)::size` via [`adjust_mem_reqs_for_omitted_offset()`](../crates/venus-renderer/src/nvidia_quirks.rs), sizes the host DMA-BUF import in [`memory.rs`](../crates/venus-renderer/src/memory.rs) to the full backing fd size, and drops `VkMemoryDedicatedAllocateInfo` so non-zero `memoryOffset` binding remains valid.

#### #6: Linear YUV Plane Speculative `COLOR_ATTACHMENT` Promotion & Usage Strip (`nvidia_quirks.rs`, `physical_device.rs`, `device.rs`)

Mesa Zink's `get_image_usage_for_feats()` requires `VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT` on `DRM_FORMAT_MOD_LINEAR` (`mod=0`) even for read-only `PIPE_BIND_SAMPLER_VIEW` DMA-BUF imports and speculatively adds `VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT` to `vkCreateImage`. Because NV12/P010 plane images (`R8_UNORM`, `R8G8_UNORM`, `R16_UNORM`, `R16G16_UNORM`) must stay genuinely linear (to preserve explicit pitch/offset into decoded video buffers) and cannot be redirected to `OPTIMAL` like `#2`, NVIDIA rejects them without `VK_NV_linear_color_attachment`, causing `eglCreateImageKHR(EGL_LINUX_DMA_BUF_EXT)` to fail with `EGL_BAD_ALLOC`.

[`promote_linear_color_attachment()`](../crates/venus-renderer/src/nvidia_quirks.rs) advertises `COLOR_ATTACHMENT_BIT` on linear / `mod=0` for `is_linear_yuv_plane_format()` while `should_redirect_linear_color_image()` keeps them linear; [`strip_speculative_linear_yuv_color_usage()`](../crates/venus-renderer/src/nvidia_quirks.rs) then strips `COLOR_ATTACHMENT_BIT | INPUT_ATTACHMENT_BIT | ATTACHMENT_FEEDBACK_LOOP_BIT_EXT` on host `vkGetPhysicalDeviceImageFormatProperties(2)`, `vkCreateImage`, and `vkGetDeviceImageMemoryRequirements` calls whenever non-attachment usage bits (`SAMPLED_BIT`, `TRANSFER_*`) remain.

#### #7: Video Command-Buffer & Session/Parameter `TempSlab` Retention (`context.rs`, `device.rs`)

Host NVIDIA Vulkan Video drivers may retain raw `pNext` and `StdVideo*` sequence-header pointers passed to `vkCreateVideoSessionKHR`, `vkCreateVideoSessionParametersKHR`, `vkUpdateVideoSessionParametersKHR`, and video command-buffer recording (`vkCmdDecodeVideoKHR` / `vkCmdBeginVideoCodingKHR` / `vkCmdControlVideoCodingKHR`) past the recording/creation call. [`context.rs`](../crates/venus-renderer/src/context.rs) and [`device.rs`](../crates/venus-renderer/src/device.rs) retain the decoded command-stream `TempSlab` allocations across command-buffer submission/reset and video-session/parameter lifetime to prevent use-after-free.

---

## Guest Mesa Patches (`patches/mesa/`)

Core desktop rendering runs on stock distro Mesa (with `#1` and `#3` on the kernel cmdline). Optional guest patches are tracked in [`patches/mesa/`](../patches/mesa/) (see [`patches/mesa/README.md`](../patches/mesa/README.md) for layout and upgrade rules), separated by **target Mesa** and **lifecycle** (`backport/`, `upstream/`, `private/`):

### Debian 13 `trixie-backports` Zink (`patches/mesa/zink-26.1.6-bpo13/`)

| Patch | Lifecycle | Drop-When | Purpose |
| --- | --- | --- | --- |
| [`backport/0001-zink-put-buffer-view-cache-key-first.patch`](../patches/mesa/zink-26.1.6-bpo13/backport/0001-zink-put-buffer-view-cache-key-first.patch) | Backport (`26.2.3`) | `mesa >= 26.2.3` | Places `zink_bufferview_key key` first in `struct zink_buffer_view`; without this, `equals_bufferview_key()` fails 100% of lookups and leaks `VkBufferView` handles until host NVIDIA OOM. |
| [`upstream/0001-zink-fix-vbo-batch-tracking-on-optimal-path.patch`](../patches/mesa/zink-26.1.6-bpo13/upstream/0001-zink-fix-vbo-batch-tracking-on-optimal-path.patch) | Upstream pending | Upstream merged | Fixes VBO batch-reference pinning and trailing-slot clearing on Zink's optimal bind path (eliminates Firefox WebGL/HiDPI `vkCmdBindVertexBuffers2` Venus CS errors). |
| [`upstream/0002-zink-fallback-to-total-video-mem-when-sysconf-blocked.patch`](../patches/mesa/zink-26.1.6-bpo13/upstream/0002-zink-fallback-to-total-video-mem-when-sysconf-blocked.patch) | Upstream pending | Upstream merged | Falls back to Vulkan heap `total_video_mem` when `os_get_total_physical_memory()` (`sysconf(_SC_PHYS_PAGES)` / `sysinfo()`) is blocked inside Firefox's RDD seccomp sandbox, preventing silent fallback to `llvmpipe`. |
| [`upstream/0003-zink-remove-padding-from-bufferview-key.patch`](../patches/mesa/zink-26.1.6-bpo13/upstream/0003-zink-remove-padding-from-bufferview-key.patch) | Upstream pending | Upstream merged | Removes `:12` bitfield padding from `zink_bufferview_key::format` so stack keys contain zero uninitialized bits when hashed/compared via `_mesa_hash_data` / `memcmp`. |
| [`upstream/0004-dri-synchronize-damage-rects-and-guard-zink-null.patch`](../patches/mesa/zink-26.1.6-bpo13/upstream/0004-dri-synchronize-damage-rects-and-guard-zink-null.patch) | Upstream pending | Upstream merged | Synchronizes `dri_drawable` `damage_rects`/`num_damage_rects` across `dri_set_damage_region()` and `dri_st_framebuffer_validate()` (`glthread` vs EGL), guards `resource`/OOM, and null-checks `rects` in `zink_set_damage_region()`, fixing Firefox ESR `SIGSEGV` at `0x0`. |

Use [`tools/build-guest-zink.sh`](../tools/build-guest-zink.sh) to reproducibly build `libgallium-26.1.6-1~bpo13+1.so` in Podman.

### Upstream `26.2.7` Standalone Venus ICD (`patches/mesa/venus-26.2.7/`)

| Patch | Lifecycle | Drop-When | Purpose |
| --- | --- | --- | --- |
| [`upstream/0001-venus-wsi-drain-async-present-before-retiring-old-swapchain.patch`](../patches/mesa/venus-26.2.7/upstream/0001-venus-wsi-drain-async-present-before-retiring-old-swapchain.patch) | Upstream pending | Upstream merged | Locks/unlocks `old_chain->mutex` in `vn_CreateSwapchainKHR()` so `vn_wsi` async presents finish committing before `wsi_CreateSwapchainKHR()` retires `oldSwapchain` and destroys `wp_fifo_v1` (fixes Wayland Zink Kopper initial-map resize stall). |
| [`private/0001-venus-vulkan-video-decode.patch`](../patches/mesa/venus-26.2.7/private/0001-venus-vulkan-video-decode.patch) | Private opt-in (`VK_VVV_venus_video_decode`) | Upstream Venus video decode | Adds guest Vulkan Video decode (H.264/H.265/AV1) and disables Venus query feedback on `VK_QUERY_TYPE_RESULT_STATUS_ONLY_KHR` pools (`vkCmdCopyQueryPoolResults` is invalid on video queues). Wire headers `vn_protocol_driver_video{,_structs}.h` are generated at build time by [`gen_venus.py`](../crates/venus-renderer/gen/gen_venus.py) `--emit-mesa-video-dir`. |
| [`private/0002-venus-vulkan-video-encode.patch`](../patches/mesa/venus-26.2.7/private/0002-venus-vulkan-video-encode.patch) | Private opt-in (`VK_VVV_venus_video_encode`) | Upstream Venus video encode | Adds H.264 and HEVC encode commands, quality queries, parameter retrieval and encoder feedback. The [Arch GNOME check](verification.md#arch-gnome-video-encoding) uses the paired Rust renderer and Mesa driver. |

Use [`tools/build-guest-venus-icd.sh`](../tools/build-guest-venus-icd.sh) to reproducibly build standalone `libvulkan_virtio.so` in Podman. On Debian 13, install it under `/usr/lib/aarch64-linux-gnu/vvv/libvulkan_virtio.so` (inside `/usr/lib/` so Firefox's RDD sandbox allows `dlopen()`) and divert `/usr/share/vulkan/icd.d/virtio_icd.json` via `dpkg-divert --local --rename --add` so `apt upgrade mesa-vulkan-drivers` does not overwrite it.
