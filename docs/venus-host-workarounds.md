# Host-Side Fixes and Workarounds for Venus-Only (`venus-renderer`)

## Context and Tested Stack

`vvv-bridge` embeds the `vhost-user-gpu` device ([`crates/vhost-gpu`](../crates/vhost-gpu)) backed by the pure-Rust Venus renderer ([`crates/venus-renderer`](../crates/venus-renderer)), which loads host `libvulkan.so.1` directly with zero `libGL`/`libEGL`/`libgbm`/`libepoxy`/`libvirglrenderer` dependencies on the VM GPU path while keeping the guest root filesystem untouched. `VVV_VENUS_BACKEND=virgl` remains available as an optional fallback against `virglrenderer` built without `vrend`, with all NVIDIA workarounds isolated in [`crates/venus-renderer/src/nvidia_quirks.rs`](../crates/venus-renderer/src/nvidia_quirks.rs).

The pipeline spans six boundaries:

```text
Vanilla Guest (KWin/GBM -> Mesa Zink -> Mesa Venus)
  --virtio-gpu--> Host vhost-user-gpu -> Host Venus Renderer (venus-renderer)
    -> Host NVIDIA Vulkan --DMA-BUF--> Direct CUDA External Memory -> NVENC
```

Tested reference stack:

- **Host:** AArch64 Linux, NVIDIA GB10, driver `580.178.04` (`nvidia-drm.modeset=1`).
- **Guest (unmodified image):** Vanilla Arch Linux KDE arm64 (`Linux 7.3.4`, `Mesa 26.2.7`, `KWin 6.8.3`, `Qt 6.12.0`).

Every host-side change sits at a contract mismatch between adjacent layers. They divide into **structurally necessary adapters**, **capability shims**, and **pure policy/driver workarounds**.

---

## Classification Summary

| # | Fix & Location | Category | Root Cause Owner | NVIDIA-only? | Current Status |
| --- | --- | --- | --- | --- | --- |
| 1 | `systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink` ([`guest/run-crosvm.sh`](../guest/run-crosvm.sh)) | **Necessary** (config) | Upstream Mesa loader | No (all GPUs) | Active |
| 2 | `XR24`/`XB24` -> `AR24`/`AB24` in lazy EGL fallback ([`crates/cuda-scanout/src/dmabuf.rs`](../crates/cuda-scanout/src/dmabuf.rs)) | **Necessary** (fallback only) | NVIDIA CUDA EGL interop | Yes | Bypassed on GB10/Thor via `CU_EXTERNAL_MEMORY_HANDLE_TYPE_DMABUF_FD`; retained only for lazy EGL fallback on non-Tegra GPUs or tiled modifiers |
| 3 | `vendorID` `0x10de` -> `0x1af4` (`remap_vendor_id` in `nvidia_quirks.rs` / `physical_device.rs`) | **Workaround** (upstream policy) | Upstream Mesa Venus | Yes | Active |
| 4a | Enable & promote `VK_NV_linear_color_attachment` (`probe_nv_linear_color_attachment`, `promote_linear_color_attachment`) | **Capability shim** | `virtio-gpu` linear scanout + Venus + NVIDIA Vulkan | Yes | Active |
| 4b | Strip `INPUT_ATTACHMENT` / `ATTACHMENT_FEEDBACK_LOOP` on linear color attachments (`NV_LINEAR_UNSUPPORTED_USAGE_MASK`) | **Workaround** (lossy for feedback loops) | Mesa Zink usage flags + NVIDIA linear limits | Yes | Active |
| 5 | Probe `LINEAR` pitch & splice 128B-aligned `MOD_0` explicit layout (`probe_linear_row_pitch`) | **Workaround** (driver bug) | NVIDIA driver `580.178.04` | Yes | Active |
| 6 | `systemd.setenv=LIBGL_KOPPER_DISABLE=1` ([`guest/run-crosvm.sh`](../guest/run-crosvm.sh)) | **Workaround** (upstream bug) | Upstream Mesa Zink Kopper Wayland WSI + Qt6/KWin | No (all GPUs) | Active |
| 7 | Floor NVIDIA `driverVersion` to `590.48.01` (`0x938c0040`) (`floor_driver_version_for_dmabuf_wsi`) | **Workaround** (upstream policy) | Upstream Mesa Venus `vn_wsi_init()` | Yes (`<= 590.48.0.63`) | Active |
| 8 | Non-exportable internal timeline fences (`alloc_sync_fence` in [`device.rs`](../crates/venus-renderer/src/device.rs)) | **Workaround** (driver bug) | NVIDIA driver `580.178.04` | Yes (faster everywhere) | Active |

---

## Architectural Breakdown

### 1. Structurally Necessary Contracts

#### #1: Kernel-cmdline Zink Selection (`guest/run-crosvm.sh`)

Disabling `vrend` leaves only `CAPSET_VENUS` (Vulkan) without `CAPSET_VIRGL` (`virgl2`). Guest Wayland/GBM compositors (KWin, EGL/GBM) still open `/dev/dri/renderD128` expecting a Gallium/OpenGL driver. Upstream Mesa `26.2.7` has no automatic fallback from `virgl` to `zink` when a DRM render node lacks `CAPSET_VIRGL`.

When `CROSVM_VHOST_GPU_SOCK` is set, [`guest/run-crosvm.sh`](../guest/run-crosvm.sh) appends `systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink` to the kernel command line (unless `MESA_LOADER_DRIVER_OVERRIDE=` is already specified). Using a standard kernel/systemd mechanism propagates the override cleanly into `user@*.service` and Plasma Wayland while keeping the guest disk image unmodified, and is vendor-independent (required for NVIDIA, AMD, and Intel hosts alike).

#### #2: CUDA EGL Fourcc Remap (Fallback Only, `crates/cuda-scanout/src/dmabuf.rs`)

KWin scans out opaque `XR24` (`XRGB8888`) / `XB24` buffers via `SET_SCANOUT_BLOB`. On the primary linear path, `cuda-scanout` imports the DMA-BUF fd directly into CUDA via `cuImportExternalMemory(CU_EXTERNAL_MEMORY_HANDLE_TYPE_DMABUF_FD)`, avoiding `libEGL.so.1` and Mesa/LLVM completely. On non-Tegra GPUs or non-linear modifiers that fall back lazily to `libEGL`, NVIDIA's `cuGraphicsEGLRegisterImage()` rejects `XR24` and `XB24` with `CUDA_ERROR_INVALID_VALUE`, while accepting `AR24` and `AB24` which share the exact same 32-bit byte layout (ignoring the alpha byte).

In that lazy EGL fallback, [`egl_fourcc_for_cuda()`](../crates/cuda-scanout/src/dmabuf.rs) translates `XR24 -> AR24` and `XB24 -> AB24` strictly for `EGL_LINUX_DRM_FOURCC_EXT`, preserves the true guest `fourcc` on `ImportedDmabuf`, and `ImportedDmabuf::read_bgra()` forces `px[3] = 255` for opaque formats.

---

### 2. Capability Shim Driven by Linear-Only Scanouts

Standard `virtio-gpu` KMS planes and `SET_SCANOUT_BLOB` do not negotiate host GPU-vendor tiled DRM modifiers (such as NVIDIA block-linear) from host to guest. Consequently, KWin/GBM allocates scanout buffers with `DRM_FORMAT_MOD_LINEAR` (`mod=0`), and guest Zink renders directly into those linear images.

AMD and Intel drivers expose `VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT` on `LINEAR` / `DRM_FORMAT_MOD_LINEAR` in core Vulkan. NVIDIA does not expose it in core Vulkan—instead hiding linear renderability behind the vendor extension `VK_NV_linear_color_attachment`, which the Venus protocol does not advertise or transport.

#### #4a: Enabling & Promoting `VK_NV_linear_color_attachment` (`nvidia_quirks.rs`, `physical_device.rs`, `device.rs`)

At physical device initialization, [`probe_nv_linear_color_attachment()`](../crates/venus-renderer/src/nvidia_quirks.rs) checks host extension support for `VK_NV_linear_color_attachment` (`linearColorAttachment == VK_TRUE`), and [`device.rs`](../crates/venus-renderer/src/device.rs) transparently appends `VK_NV_LINEAR_COLOR_ATTACHMENT_EXTENSION_NAME` and chains `VkPhysicalDeviceLinearColorAttachmentFeaturesNV` onto `vkCreateDevice`.

In [`promote_linear_color_attachment()`](../crates/venus-renderer/src/nvidia_quirks.rs) (invoked from [`physical_device.rs`](../crates/venus-renderer/src/physical_device.rs)), whenever `VK_FORMAT_FEATURE_2_LINEAR_COLOR_ATTACHMENT_BIT_NV` is present in host `VkFormatProperties3::linearTilingFeatures`, the host renderer promotes `VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT` (plus `COLOR_ATTACHMENT_BLEND_BIT` when optimal tiling supports blending) onto:

- `VkFormatProperties::linearTilingFeatures`
- `VkFormatProperties3::linearTilingFeatures`
- `DRM_FORMAT_MOD_LINEAR` (`0`) entries in `VkDrmFormatModifierPropertiesListEXT` / `VkDrmFormatModifierPropertiesList2EXT`

This gives guest Zink a clean, uniform contract matching AMD/Intel without altering guest Mesa.

#### #4b: Stripping Unsupported Usage Bits on Linear Color Attachments (`nvidia_quirks.rs`, `physical_device.rs`, `device.rs`)

Guest Zink eagerly requests every format-supported usage flag when creating or rebinding `VkImage`s so it does not have to reallocate if an application later reads the target via an input attachment or texture barrier. On NVIDIA, linear / `DRM_FORMAT_MOD_LINEAR` color attachments reject `NV_LINEAR_UNSUPPORTED_USAGE_MASK` (`VK_IMAGE_USAGE_INPUT_ATTACHMENT_BIT | VK_IMAGE_USAGE_ATTACHMENT_FEEDBACK_LOOP_BIT_EXT`) with `VK_ERROR_FORMAT_NOT_SUPPORTED`.

To unblock linear scanout creation:

- In [`physical_device.rs`](../crates/venus-renderer/src/physical_device.rs), `vkGetPhysicalDeviceImageFormatProperties` and `vkGetPhysicalDeviceImageFormatProperties2` (gated by [`image_format_info_is_linear_mod()`](../crates/venus-renderer/src/nvidia_quirks.rs)) retry without `NV_LINEAR_UNSUPPORTED_USAGE_MASK` when a linear / `MOD_0` color-attachment query returns `VK_ERROR_FORMAT_NOT_SUPPORTED`.
- In [`device.rs`](../crates/venus-renderer/src/device.rs), `vkCreateImage` (gated by [`image_create_info_is_linear_mod_only()`](../crates/venus-renderer/src/nvidia_quirks.rs)) strips those two bits on `VK_IMAGE_TILING_LINEAR` or `DRM_FORMAT_MOD_LINEAR`-only color-attachment images, and `vkCreateImageView` mirrors that stripping on chained `VkImageViewUsageCreateInfo`.

**Limitation:** This is a pragmatic workaround that is safe for desktop compositing (KWin color rendering + sampling), but would fail if a guest OpenGL application actually issued framebuffer-fetch or `glTextureBarrier` feedback-loop draws directly into a linear scanout image.

---

### 3. Pure Upstream Policy and Driver-Bug Workarounds

#### #3: Vendor ID Remap `0x10de -> 0x1af4` (`nvidia_quirks.rs`, `physical_device.rs`)

Upstream Mesa Venus `vn_wsi_init()` strips `VK_EXT_physical_device_drm` for non-`gamescope` processes whenever `vendorID == 0x10de` (NVIDIA), preventing guest Zink from matching the virtio-gpu DRM node.

[`remap_vendor_id()`](../crates/venus-renderer/src/nvidia_quirks.rs) (called from [`physical_device.rs`](../crates/venus-renderer/src/physical_device.rs)) remaps `props.vendorID` from `0x10de` (`PCI_VENDOR_ID_NVIDIA`) to `0x1af4` (`PCI_VENDOR_ID_VIRTIO`), while leaving `deviceName`, `driverID`, and `driverVersion` untouched.

**Side effect:** Any guest Vulkan code checking `vendorID == 0x10de` for NVIDIA-specific application workarounds sees `0x1af4` instead (though Venus continues to report `VK_DRIVER_ID_MESA_VENUS`).

#### #5: Explicit 128-Byte Row Pitch for `DRM_FORMAT_MOD_LINEAR` (`nvidia_quirks.rs`, `device.rs`)

NVIDIA driver `580.178.04` requires 128-byte row pitch alignment for linear color-attachment rendering. It enforces this for `VK_IMAGE_TILING_LINEAR` (for example, `1360x900` allocates `rowPitch = 5504`), but fails to do so for `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` with `drmFormatModifier == 0`, allocating a 32-byte-aligned pitch (`5440`) and crashing command submission with `VK_ERROR_DEVICE_LOST` (`-4`) on non-128B-aligned display widths.

In [`device.rs`](../crates/venus-renderer/src/device.rs), for single-plane 2D `MOD_0` color-attachment images requested with `VkImageDrmFormatModifierListCreateInfoEXT([0])`, [`probe_linear_row_pitch()`](../crates/venus-renderer/src/nvidia_quirks.rs) probes a temporary `VK_IMAGE_TILING_LINEAR` image's `rowPitch`, rounds up to a 128-byte boundary, and temporarily splices `VkImageDrmFormatModifierExplicitCreateInfoEXT` (`mod=0`, 1 plane) in place of the modifier list around `vkCreateImage`.

Because guest Mesa queries the actual stride back from `vkGetImageSubresourceLayout` and propagates that pitch (`5504`) into `SET_SCANOUT_BLOB`, guest and host stay consistent.

#### #6: Disabling Zink Kopper (`systemd.setenv=LIBGL_KOPPER_DISABLE=1` in [`guest/run-crosvm.sh`](../guest/run-crosvm.sh))

On Mesa `26.2.7` + Qt `6.12.0` + KWin `6.8.3`, Zink's default Kopper path routes OpenGL/EGL Wayland presentation through `libvulkan_virtio.so`'s Wayland `VkSwapchainKHR` (`wp_fifo_v1`). During initial window map of Qt/QML apps such as KDE `systemsettings`, KWin's configure/resize sequence (`640x480 -> 930x646`) races with Kopper's async swapchain recreation: `{mesa vk display queue}` destroys `wp_fifo_v1` and recreates the `930x646` swapchain without ever calling `wl_surface.attach` / `commit()`, so Qt's `wl_surface.frame` callback never fires, the window is marked inexposed, and it never maps (~50% of launches on both `virglrenderer` and `venus-renderer`, and with both `wl_shm` and `zwp_linux_dmabuf_v1` WSI).

Setting `systemd.setenv=LIBGL_KOPPER_DISABLE=1` on the guest kernel command line alongside `MESA_LOADER_DRIVER_OVERRIDE=zink` keeps OpenGL/EGL fully GPU-accelerated on Zink (`zink Vulkan 1.4(Virtio-GPU Venus (...))`), but routes Wayland/X11 EGL/GLX buffers through Mesa's `dri2` loader + zero-copy `zwp_linux_dmabuf_v1` / DRI3 rather than Kopper Vulkan swapchains, eliminating the `systemsettings` launch stall while also restoring vsynced GLX at the active display refresh rate.

#### #7: NVIDIA `driverVersion` Floor for Zero-Copy Vulkan WSI (`nvidia_quirks.rs`, `physical_device.rs`)

Mesa `26.2.7` `vn_wsi_init()` checks `renderer_driver_version <= 0x938c003f` (`590.48.0.63`) on NVIDIA physical devices (`VK_DRIVER_ID_NVIDIA_PROPRIETARY`) and forces `wsi_device_options.sw_device = true`. On host NVIDIA `580.178.04`, that forces native Vulkan apps onto CPU readback `wl_shm` (under Wayland) or unthrottled `MIT-SHM` / `XPutImage` (under XWayland): Wayland `VK_PRESENT_MODE_FIFO_KHR` (`vkgears`) misses the frame budget (`30–41 FPS` at `60 Hz`), while XWayland Vulkan/GLX skips DRI3 `PresentPixmap` vsync (`~80–89 FPS` at `60 Hz`).

When `is_nvidia` (`0x10de` prior to `#3` remap) and `nv_linear_color_attachment` quirks are active, [`floor_driver_version_for_dmabuf_wsi()`](../crates/venus-renderer/src/nvidia_quirks.rs) raises `VkPhysicalDeviceProperties::driverVersion` to `0x938c0040` (`590.48.01`) in both `GetPhysicalDeviceProperties` and `GetPhysicalDeviceProperties2`. This enables zero-copy `zwp_linux_dmabuf_v1` Wayland WSI and DRI3 `PresentPixmap` vsync locked to the virtual monitor's active EDID refresh rate (`24–120 Hz`, capped by `--max-fps`), while Mesa Venus continues overwriting the application-visible `driverVersion` with `26.2.7`.

#### #8: Non-Exportable Internal Timeline Fences (`device.rs`)

Unlike `virglrenderer/src/venus/vkr_queue.c`, [`VenusDevice::alloc_sync_fence()`](../crates/venus-renderer/src/device.rs) intentionally creates internal queue-timeline sync fences with `pNext = NULL` instead of chaining `VkExportFenceCreateInfo` (`VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT`). `venus-renderer` never calls `vkGetFenceFdKHR` on these internal fences — [`VenusQueue::submit_sync()`](../crates/venus-renderer/src/queue.rs) only passes them to `vkQueueSubmit(q, 0, NULL, fence)` and `queue_wait_thread()` waits on them via `vkWaitForFences()`.

On NVIDIA driver `580.178.04`, calling `vkWaitForFences()` on an unsignaled `SYNC_FD`-exportable fence falls back to a 10 ms blind `ppoll` sleep instead of waiting on the NVIDIA sync fd with `POLLIN|POLLPRI`, stalling both KWin (`vkr-queue-4`) and 3D clients (`vkr-queue-*`) down to `~33–49 FPS` at `60 Hz`. Keeping internal sync fences non-exportable restores interrupt-driven fence waits while keeping `VK_KHR_external_fence_fd` enabled for guest `vkResetFenceResourceMESA`.

---

## Long-Term Elimination Paths

1. **Direct DMA-BUF -> CUDA external memory (`CU_EXTERNAL_MEMORY_HANDLE_TYPE_DMABUF_FD`):** Implemented for linear DMA-BUFs in [`crates/cuda-scanout/src/dmabuf.rs`](../crates/cuda-scanout/src/dmabuf.rs), removing `libEGL.so.1` from the runtime `.so` graph on GB10/Thor while retaining lazy EGL fallback for non-Tegra desktop GPUs and tiled modifiers.
2. **Eliminate linear scanouts (`#4a`, `#4b`, `#5`) completely:** Either negotiate host tiled DRM modifiers end-to-end across `virtio-gpu` (requiring guest kernel and Mesa changes, breaking the unmodified-guest constraint today), or back non-CPU-mapped `MOD_0` scanout images in `venus-renderer` with host-optimal (block-linear) `VkImage`s and resolve/share those directly with CUDA/NVENC.
