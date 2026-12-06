# Host-Side Fixes and Workarounds for Venus-Only (`venus-renderer`)

## Context and Tested Stack

`vvv-bridge` embeds the `vhost-user-gpu` device ([`crates/vhost-gpu`](../crates/vhost-gpu)) backed by the pure-Rust Venus renderer ([`crates/venus-renderer`](../crates/venus-renderer)), which loads host `libvulkan.so.1` directly with zero `libGL`/`libEGL`/`libgbm`/`libepoxy`/`libvirglrenderer` dependencies on the VM GPU path while keeping the guest root filesystem untouched. `VVV_VENUS_BACKEND=virgl` remains available as an optional fallback against `virglrenderer` built without `vrend`, with all NVIDIA workarounds isolated in [`crates/venus-renderer/src/nvidia_quirks.rs`](../crates/venus-renderer/src/nvidia_quirks.rs).

The pipeline spans six boundaries:

```text
Vanilla Guest (KWin/Mutter + GBM -> Mesa Zink -> Mesa Venus)
  --virtio-gpu--> Host vhost-user-gpu -> Host Venus Renderer (venus-renderer)
    -> Host NVIDIA Vulkan --OPAQUE_FD (OPTIMAL) / DMA-BUF--> Direct CUDA External Memory -> NVENC
```

Tested reference stack:

- **Host:** AArch64 Linux, NVIDIA GB10, driver `580.178.04` (`nvidia-drm.modeset=1`).
- **Guests (unmodified kernels/compositors):** Arch Linux KDE arm64 (`Linux 7.3.4`, `Mesa 26.2.7`, `KWin 6.8.3`, `Qt 6.12.0`) and Debian 13 GNOME arm64 (`GNOME 48.7` / `Mutter`).

Every host-side change sits at a contract mismatch between adjacent layers. They divide into **structurally necessary adapters**, **capability shims**, and **pure policy/driver workarounds**.

---

## Classification Summary

| # | Fix & Location | Category | Root Cause Owner | NVIDIA-only? | Current Status |
| --- | --- | --- | --- | --- | --- |
| 1 | `systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink` ([`crates/vmm/src/supervisor.rs`](../crates/vmm/src/supervisor.rs)) | **Necessary** (config) | Upstream Mesa loader | No (all GPUs) | Active |
| 2 | `XR24`/`XB24` -> `AR24`/`AB24` in CUDA EGL interop | **Eliminated** | NVIDIA CUDA EGL interop | Yes | Direct CUDA external memory import (`DMABUF_FD` + `OPAQUE_FD`) replaced `libEGL` completely |
| 3 | `vendorID` `0x10de` -> `0x1af4` (`remap_vendor_id` in `nvidia_quirks.rs` / `physical_device.rs`) | **Workaround** (upstream policy) | Upstream Mesa Venus | Yes | Active |
| 4 | Canonical `VK_IMAGE_TILING_OPTIMAL` + dedicated `OPAQUE_FD` redirect for guest `LINEAR` / `mod 0` `COLOR_ATTACHMENT` scanouts (`nvidia_quirks.rs`, `physical_device.rs`, `device.rs`, `memory.rs`, `cuda-scanout`) | **Capability shim** | `virtio-gpu` linear scanout + Venus + NVIDIA Vulkan | Yes | Active (replaces `#4a`, `#4b`, `#5` and eliminates Blackwell `Xid 69`) |
| 4a | Enable & promote `VK_NV_linear_color_attachment` | **Eliminated** | NVIDIA linear color attachment + Blackwell `Xid 69` | Yes | Removed — replaced by `#4` |
| 4b | Strip `INPUT_ATTACHMENT` / `ATTACHMENT_FEEDBACK_LOOP` on linear color attachments | **Eliminated** | NVIDIA linear usage limits | Yes | Removed — `OPTIMAL` supports all usages natively |
| 5 | Probe `LINEAR` pitch & splice 128B-aligned `MOD_0` explicit layout | **Eliminated** | NVIDIA driver `580.178.04` | Yes | Removed — `OPTIMAL` has no linear pitch bug |
| 6 | `systemd.setenv=LIBGL_KOPPER_DISABLE=1` ([`crates/vmm/src/supervisor.rs`](../crates/vmm/src/supervisor.rs)) | **Workaround** (upstream bug) | Upstream Mesa Zink Kopper Wayland WSI + Qt6/KWin | No (all GPUs) | Active |
| 7 | Floor NVIDIA `driverVersion` to `590.48.01` (`0x938c0040`) (`floor_driver_version_for_dmabuf_wsi`) | **Workaround** (upstream policy) | Upstream Mesa Venus `vn_wsi_init()` | Yes (`<= 590.48.0.63`) | Active |
| 8 | Non-exportable internal timeline fences (`alloc_sync_fence` in [`device.rs`](../crates/venus-renderer/src/device.rs)) | **Workaround** (driver bug) | NVIDIA driver `580.178.04` | Yes (faster everywhere) | Active |
| 9 | Explicit linear plane-0 offset shift (`find_explicit_linear_plane0_layout_mut` in `nvidia_quirks.rs`, `device.rs`, `memory.rs`) | **Workaround** (driver bug) | NVIDIA driver `580.178.04` | Yes | Active |
| 10 | Linear YUV plane (`R8`/`R8G8`/`R16`/`R16G16`) `COLOR_ATTACHMENT` promotion + speculative usage strip (`nvidia_quirks.rs`, `physical_device.rs`, `device.rs`) | **Capability shim** | Mesa Zink DMA-BUF import + NVIDIA linear limits | Yes | Active |
| 11 | Video command-buffer & session/parameter `TempSlab` retention (`retain_video_obj_slabs` in [`context.rs`](../crates/venus-renderer/src/context.rs), [`device.rs`](../crates/venus-renderer/src/device.rs)) | **Workaround** (driver lifetime) | NVIDIA Vulkan Video driver | Yes (safe everywhere) | Active |

---

## Architectural Breakdown

### 1. Structurally Necessary Contracts

#### #1: Kernel-cmdline Zink Selection (`crates/vmm/src/supervisor.rs`)

Disabling `vrend` leaves only `CAPSET_VENUS` (Vulkan) without `CAPSET_VIRGL` (`virgl2`). Guest Wayland/GBM compositors (KWin, EGL/GBM) still open `/dev/dri/renderD128` expecting a Gallium/OpenGL driver. Upstream Mesa `26.2.7` has no automatic fallback from `virgl` to `zink` when a DRM render node lacks `CAPSET_VIRGL`.

When building the `crosvm` command line, [`crates/vmm/src/supervisor.rs`](../crates/vmm/src/supervisor.rs) (`effective_cmdline`) appends `systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink` to the kernel command line (unless `MESA_LOADER_DRIVER_OVERRIDE=` is already specified). Using a standard kernel/systemd mechanism propagates the override cleanly into `user@*.service` and Plasma Wayland while keeping the guest disk image unmodified, and is vendor-independent (required for NVIDIA, AMD, and Intel hosts alike).

#### #2: CUDA EGL Fourcc Remap (Eliminated)

KWin scans out opaque `XR24` (`XRGB8888`) / `XB24` buffers via `SET_SCANOUT_BLOB`. Previously, importing them through `libEGL` + `cuGraphicsEGLRegisterImage()` rejected `XR24`/`XB24` with `CUDA_ERROR_INVALID_VALUE`, requiring remapping to `AR24`/`AB24`. Targeting GB10 directly with `cuImportExternalMemory(CU_EXTERNAL_MEMORY_HANDLE_TYPE_DMABUF_FD)` in [`crates/cuda-scanout/src/dmabuf.rs`](../crates/cuda-scanout/src/dmabuf.rs) removed the `libEGL.so.1` path and texture fallback completely; `ImportedDmabuf::read_bgra()` preserves opaque alpha (`px[3] = 255`) for `XR24`/`XB24`.

---

### 2. Capability Shim Driven by Linear-Only Scanouts

Standard `virtio-gpu` KMS planes and `SET_SCANOUT_BLOB` do not negotiate host GPU-vendor tiled DRM modifiers (such as NVIDIA block-linear) from host to guest. Consequently, KWin/Mutter/GBM allocate KMS scanout buffers with `DRM_FORMAT_MOD_LINEAR` (`mod=0`), and guest Zink renders directly into those images.

AMD and Intel drivers expose `VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT` on `LINEAR` / `DRM_FORMAT_MOD_LINEAR` in core Vulkan. NVIDIA does not expose it in core Vulkan—and its vendor extension `VK_NV_linear_color_attachment` has severe hardware limitations on Blackwell (causing fatal `Xid 69` `Class Error 0x9c` whenever a pitch-linear color attachment is bound alongside a block-linear depth/stencil attachment, as GNOME Mutter does for stencil clipping; rejecting `INPUT_ATTACHMENT | ATTACHMENT_FEEDBACK_LOOP`; and mis-aligning `MOD_0` pitches).

#### #4: Canonical `VK_IMAGE_TILING_OPTIMAL` + Dedicated `OPAQUE_FD` Redirect (`nvidia_quirks.rs`, `physical_device.rs`, `device.rs`, `memory.rs`, `cuda-scanout`)

Instead of enabling `VK_NV_linear_color_attachment`, `venus-renderer` redirects guest `LINEAR` / `DRM_FORMAT_MOD_LINEAR`-only single-plane 2D `COLOR_ATTACHMENT` scanout images (excluding `R8_UNORM` / `R8G8_UNORM` and multi-plane video formats) to a single canonical host **`VK_IMAGE_TILING_OPTIMAL`** `VkImage` backed by dedicated **`VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT`** device-local memory:

- [`promote_linear_color_attachment()`](../crates/venus-renderer/src/nvidia_quirks.rs) advertises `COLOR_ATTACHMENT_BIT` (+ `COLOR_ATTACHMENT_BLEND_BIT`) on `linearTilingFeatures` and `mod=0` for eligible RGB(A) scanout formats; [`physical_device.rs`](../crates/venus-renderer/src/physical_device.rs) redirects `vkGetPhysicalDeviceImageFormatProperties(2)` queries to `OPTIMAL` + `OPAQUE_FD` and reports `DEDICATED_ONLY` for `DMA_BUF_BIT_EXT`.
- [`device.rs`](../crates/venus-renderer/src/device.rs) redirects `vkCreateImage` / `vkGetDeviceImageMemoryRequirements` to `VK_IMAGE_TILING_OPTIMAL` + `OPAQUE_FD_BIT`, sets `prefersDedicatedAllocation = requiresDedicatedAllocation = VK_TRUE` in `vkGetImageMemoryRequirements2`, and synthesizes `vkGetImageSubresourceLayout(2)` (256B-aligned row pitch) and `vkGetImageDrmFormatModifierPropertiesEXT` (`modifier = 0`).
- [`memory.rs`](../crates/venus-renderer/src/memory.rs) exports dedicated allocations bound to redirected images via `VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT`, blocks CPU `RESOURCE_MAP_BLOB` (`MAP_CACHE_NONE`), and supports cross-context `vkGetMemoryResourcePropertiesMESA` for `BlobFdType::Opaque`.
- [`vhost-gpu`](../crates/vhost-gpu/src/device.rs) syncs the owning Vulkan device queues (`VenusBackend::sync_blob`) before present and forwards the `OPAQUE_FD` + exact `allocationSize` over `streamer.sock` (`IMPORT_FLAG_OPAQUE_OPTIMAL`).
- [`crates/cuda-scanout`](../crates/cuda-scanout/src/dmabuf.rs) imports the `OPAQUE_FD` directly via `cuImportExternalMemory(CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD, CUDA_EXTERNAL_MEMORY_DEDICATED)` -> `cuExternalMemoryGetMappedMipmappedArray` -> `CUarray` -> `CUtexObject`, feeding hardware-detiled `tex2D<uchar4>` directly into the 1-pass `to_nv12_tex` and `fit_tex` CUDA kernels (and `cuMemcpy2D_v2` from `CU_MEMORYTYPE_ARRAY` for `read_bgra()`) with **zero extra GPU copy** and **zero command-buffer interception**.

This eliminates `#4a`, `#4b`, and `#5` completely while keeping guest OSes unmodified.

---

### 3. Pure Upstream Policy and Driver-Bug Workarounds

#### #3: Vendor ID Remap `0x10de -> 0x1af4` (`nvidia_quirks.rs`, `physical_device.rs`)

Upstream Mesa Venus `vn_wsi_init()` strips `VK_EXT_physical_device_drm` for non-`gamescope` processes whenever `vendorID == 0x10de` (NVIDIA), preventing guest Zink from matching the virtio-gpu DRM node.

[`remap_vendor_id()`](../crates/venus-renderer/src/nvidia_quirks.rs) (called from [`physical_device.rs`](../crates/venus-renderer/src/physical_device.rs)) remaps `props.vendorID` from `0x10de` (`PCI_VENDOR_ID_NVIDIA`) to `0x1af4` (`PCI_VENDOR_ID_VIRTIO`), while leaving `deviceName`, `driverID`, and `driverVersion` untouched.

**Side effect:** Any guest Vulkan code checking `vendorID == 0x10de` for NVIDIA-specific application workarounds sees `0x1af4` instead (though Venus continues to report `VK_DRIVER_ID_MESA_VENUS`).

#### #6: Disabling Zink Kopper (`systemd.setenv=LIBGL_KOPPER_DISABLE=1` in [`crates/vmm/src/supervisor.rs`](../crates/vmm/src/supervisor.rs))

On Mesa `26.2.7` + Qt `6.12.0` + KWin `6.8.3`, Zink's default Kopper path routes OpenGL/EGL Wayland presentation through `libvulkan_virtio.so`'s Wayland `VkSwapchainKHR` (`wp_fifo_v1`). During initial window map of Qt/QML apps such as KDE `systemsettings`, KWin's configure/resize sequence (`640x480 -> 930x646`) races with Kopper's async swapchain recreation: `{mesa vk display queue}` destroys `wp_fifo_v1` and recreates the `930x646` swapchain without ever calling `wl_surface.attach` / `commit()`, so Qt's `wl_surface.frame` callback never fires, the window is marked inexposed, and it never maps (~50% of launches on both `virglrenderer` and `venus-renderer`, and with both `wl_shm` and `zwp_linux_dmabuf_v1` WSI).

Setting `systemd.setenv=LIBGL_KOPPER_DISABLE=1` on the guest kernel command line alongside `MESA_LOADER_DRIVER_OVERRIDE=zink` keeps OpenGL/EGL fully GPU-accelerated on Zink (`zink Vulkan 1.4(Virtio-GPU Venus (...))`), but routes Wayland/X11 EGL/GLX buffers through Mesa's `dri2` loader + zero-copy `zwp_linux_dmabuf_v1` / DRI3 rather than Kopper Vulkan swapchains, eliminating the `systemsettings` launch stall while also restoring vsynced GLX at the active display refresh rate.

#### #7: NVIDIA `driverVersion` Floor for Zero-Copy Vulkan WSI (`nvidia_quirks.rs`, `physical_device.rs`)

Mesa `26.2.7` `vn_wsi_init()` checks `renderer_driver_version <= 0x938c003f` (`590.48.0.63`) on NVIDIA physical devices (`VK_DRIVER_ID_NVIDIA_PROPRIETARY`) and forces `wsi_device_options.sw_device = true`. On host NVIDIA `580.178.04`, that forces native Vulkan apps onto CPU readback `wl_shm` (under Wayland) or unthrottled `MIT-SHM` / `XPutImage` (under XWayland): Wayland `VK_PRESENT_MODE_FIFO_KHR` (`vkgears`) misses the frame budget (`30–41 FPS` at `60 Hz`), while XWayland Vulkan/GLX skips DRI3 `PresentPixmap` vsync (`~80–89 FPS` at `60 Hz`).

When `is_nvidia` (`0x10de` prior to `#3` remap), [`floor_driver_version_for_dmabuf_wsi()`](../crates/venus-renderer/src/nvidia_quirks.rs) raises `VkPhysicalDeviceProperties::driverVersion` to `0x938c0040` (`590.48.01`) in both `GetPhysicalDeviceProperties` and `GetPhysicalDeviceProperties2`. This enables zero-copy `zwp_linux_dmabuf_v1` Wayland WSI and DRI3 `PresentPixmap` vsync locked to the virtual monitor's active EDID refresh rate (`24–120 Hz`, capped by `--max-fps`), while Mesa Venus continues overwriting the application-visible `driverVersion` with `26.2.7`.

#### #8: Non-Exportable Internal Timeline Fences (`device.rs`)

Unlike `virglrenderer/src/venus/vkr_queue.c`, [`VenusDevice::alloc_sync_fence()`](../crates/venus-renderer/src/device.rs) intentionally creates internal queue-timeline sync fences with `pNext = NULL` instead of chaining `VkExportFenceCreateInfo` (`VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT`). `venus-renderer` never calls `vkGetFenceFdKHR` on these internal fences — [`VenusQueue::submit_sync()`](../crates/venus-renderer/src/queue.rs) only passes them to `vkQueueSubmit(q, 0, NULL, fence)` and `queue_wait_thread()` waits on them via `vkWaitForFences()`.

On NVIDIA driver `580.178.04`, calling `vkWaitForFences()` on an unsignaled `SYNC_FD`-exportable fence falls back to a 10 ms blind `ppoll` sleep instead of waiting on the NVIDIA sync fd with `POLLIN|POLLPRI`, stalling both KWin (`vkr-queue-4`) and 3D clients (`vkr-queue-*`) down to `~33–49 FPS` at `60 Hz`. Keeping internal sync fences non-exportable restores interrupt-driven fence waits while keeping `VK_KHR_external_fence_fd` enabled for guest `vkResetFenceResourceMESA`.

#### #9: Explicit Linear Plane-0 Offset Shift (`nvidia_quirks.rs`, `device.rs`, `memory.rs`)

When Mesa Zink imports the UV (`GR88`) plane of an NV12 video DMA-BUF, it creates a non-disjoint single-plane `DRM_FORMAT_MOD_LINEAR` image with a non-zero `VkImageDrmFormatModifierExplicitCreateInfoEXT::pPlaneLayouts[0].offset`. On NVIDIA driver `580.178.04`, `vkCreateImage` with `pPlaneLayouts[0].offset > 0` drops the offset from `vkGetImageMemoryRequirements(2)` and texture sampling, causing the sampler to read from offset `0` (severe green/magenta chroma corruption).

[`find_explicit_linear_plane0_layout_mut()`](../crates/venus-renderer/src/nvidia_quirks.rs) zeroes `pPlaneLayouts[0].offset` at `vkCreateImage` time and shifts the offset onto `vkBindImageMemory(2)::memoryOffset`, adjusts `vkGetImageMemoryRequirements(2)::size` via [`adjust_mem_reqs_for_omitted_offset()`](../crates/venus-renderer/src/nvidia_quirks.rs), sizes the host DMA-BUF import in [`memory.rs`](../crates/venus-renderer/src/memory.rs) to the full backing fd size, and drops `VkMemoryDedicatedAllocateInfo` so non-zero `memoryOffset` binding remains valid.

#### #10: Linear YUV Plane Speculative `COLOR_ATTACHMENT` Promotion & Usage Strip (`nvidia_quirks.rs`, `physical_device.rs`, `device.rs`)

Mesa Zink's `get_image_usage_for_feats()` requires `VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT` on `DRM_FORMAT_MOD_LINEAR` (`mod=0`) even for read-only `PIPE_BIND_SAMPLER_VIEW` DMA-BUF imports and speculatively adds `VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT` to `vkCreateImage`. Because NV12/P010 plane images (`R8_UNORM`, `R8G8_UNORM`, `R16_UNORM`, `R16G16_UNORM`) must stay genuinely linear (to preserve explicit pitch/offset into decoded video buffers) and cannot be redirected to `OPTIMAL` like `#4`, NVIDIA rejects them without `VK_NV_linear_color_attachment`, causing `eglCreateImageKHR(EGL_LINUX_DMA_BUF_EXT)` to fail with `EGL_BAD_ALLOC`.

[`promote_linear_color_attachment()`](../crates/venus-renderer/src/nvidia_quirks.rs) advertises `COLOR_ATTACHMENT_BIT` on linear / `mod=0` for `is_linear_yuv_plane_format()` while `should_redirect_linear_color_image()` keeps them linear; [`strip_speculative_linear_yuv_color_usage()`](../crates/venus-renderer/src/nvidia_quirks.rs) then strips `COLOR_ATTACHMENT_BIT | INPUT_ATTACHMENT_BIT | ATTACHMENT_FEEDBACK_LOOP_BIT_EXT` on host `vkGetPhysicalDeviceImageFormatProperties(2)`, `vkCreateImage`, and `vkGetDeviceImageMemoryRequirements` calls whenever non-attachment usage bits (`SAMPLED_BIT`, `TRANSFER_*`) remain.

#### #11: Video Command-Buffer & Session/Parameter `TempSlab` Retention (`context.rs`, `device.rs`)

Host NVIDIA Vulkan Video drivers may retain raw `pNext` and `StdVideo*` sequence-header pointers passed to `vkCreateVideoSessionKHR`, `vkCreateVideoSessionParametersKHR`, `vkUpdateVideoSessionParametersKHR`, and video command-buffer recording (`vkCmdDecodeVideoKHR` / `vkCmdBeginVideoCodingKHR` / `vkCmdControlVideoCodingKHR`) past the recording/creation call. [`context.rs`](../crates/venus-renderer/src/context.rs) and [`device.rs`](../crates/venus-renderer/src/device.rs) retain the decoded command-stream `TempSlab` allocations across command-buffer submission/reset and video-session/parameter lifetime to prevent use-after-free.

#### Resolved in NVIDIA `620.73.04`: Dedicated `NVIDIA_BLOCK_LINEAR_2D` DMA-BUF Import Failure (`580.x`)

On NVIDIA `580.x` (`580.178.04`, `580.196.07`) with Arch GNOME 51.2 / Mutter 51.2 / Mesa 26.3.1, launching any GTK 4 Vulkan app (`kgx`, `gnome-control-center`, `nautilus`) caused `gnome-shell` to abort with `SIGABRT`. Mesa Vulkan WSI (`wsi_create_native_image`) exports `NVIDIA_BLOCK_LINEAR_2D` Wayland swapchain images (`usage=0x10`, `flags=0x400`) with `VkMemoryDedicatedAllocateInfo`, producing a dedicated 4 KiB DMA-BUF that `gnome-shell` (Mesa Zink, importing non-dedicated with `usage=0x80097`, `flags=0x8`) could not import on `580.x` (`vkAllocateMemory` failed with `VK_ERROR_OUT_OF_DEVICE_MEMORY`, triggering a fatal Venus CS error on the subsequent `vkBindImageMemory2`). Upgrading the host NVIDIA driver to **`620.73.04`** resolves this natively with no host or guest workaround required.

---

## Guest Mesa Patches (`patches/mesa/`)

Core desktop rendering runs on stock distro Mesa (with `#1` and `#6` on the kernel cmdline). Optional guest patches are tracked in [`patches/mesa/`](../patches/mesa/) (see [`patches/mesa/README.md`](../patches/mesa/README.md) for layout and upgrade rules), separated by **target Mesa** and **lifecycle** (`backport/`, `upstream/`, `private/`):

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
| [`private/0001-venus-vulkan-video-decode.patch`](../patches/mesa/venus-26.2.7/private/0001-venus-vulkan-video-decode.patch) | Private opt-in (`VK_VVV_venus_video_decode`) | Upstream Venus video decode | Adds guest Vulkan Video decode (H.264/H.265/AV1) and disables Venus query feedback on `VK_QUERY_TYPE_RESULT_STATUS_ONLY_KHR` pools (`vkCmdCopyQueryPoolResults` is invalid on video queues). Wire headers `vn_protocol_driver_video{,_structs}.h` are generated at build time by [`gen_venus.py`](../crates/venus-renderer/gen/gen_venus.py) `--emit-mesa-video-dir`. |

Use [`tools/build-guest-venus-icd.sh`](../tools/build-guest-venus-icd.sh) to reproducibly build standalone `libvulkan_virtio.so` in Podman. On Debian 13, install it under `/usr/lib/aarch64-linux-gnu/vvv/libvulkan_virtio.so` (inside `/usr/lib/` so Firefox's RDD sandbox allows `dlopen()`) and divert `/usr/share/vulkan/icd.d/virtio_icd.json` via `dpkg-divert --local --rename --add` so `apt upgrade mesa-vulkan-drivers` does not overwrite it.

---

## Long-Term Elimination Paths

1. **Direct DMA-BUF -> CUDA external memory (`CU_EXTERNAL_MEMORY_HANDLE_TYPE_DMABUF_FD`):** Completed for linear DMA-BUFs on GB10 in [`crates/cuda-scanout/src/dmabuf.rs`](../crates/cuda-scanout/src/dmabuf.rs), removing `libEGL.so.1` and Mesa/LLVM from the receiver runtime completely.
2. **Eliminate linear color-attachment scanouts (`#4a`, `#4b`, `#5`) on NVIDIA:** Completed via `#4` — `venus-renderer` backs `LINEAR` / `mod 0` `COLOR_ATTACHMENT` scanouts with canonical `VK_IMAGE_TILING_OPTIMAL` + dedicated `OPAQUE_FD` images, imported directly into CUDA `CUarray` / `CUtexObject` for fused 1-pass `to_nv12_tex` / `fit_tex` with zero extra GPU copy and zero `Xid 69`.
