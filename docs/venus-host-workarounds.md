# Host-Side Fixes and Workarounds for Venus-Only (`vrend=false`)

## Context and Tested Stack

In Phase 1, `vvv` ran an embedded `vhost-user-gpu` device ([`crates/vhost-gpu`](../crates/vhost-gpu)) inside `vvv-bridge` backed by `virglrenderer` built with `vrend` completely disabled (`-Dvrend=false`), removing host `libGL`/`libEGL`/`libgbm`/`libepoxy` dependencies from the VM GPU renderer while keeping the guest root filesystem untouched.

In Phase 2, the default Venus renderer is pure-Rust [`crates/venus-renderer`](../crates/venus-renderer) (`dlopen("libvulkan.so.1")` directly, zero `libvirglrenderer` dependency), with `#3`, `#4a`, `#4b`, `#5`, and `#7` isolated in [`crates/venus-renderer/src/nvidia_quirks.rs`](../crates/venus-renderer/src/nvidia_quirks.rs) (`VVV_VENUS_BACKEND=virgl` remains available as an explicit fallback).

The pipeline spans six boundaries:

```text
Vanilla Guest (KWin/GBM -> Mesa Zink -> Mesa Venus)
  --virtio-gpu--> Host vhost-user-gpu -> Host Venus Renderer (venus-renderer)
    -> Host NVIDIA Vulkan --DMA-BUF--> Host NVIDIA EGL -> CUDA / NVENC
```

Tested reference stack:

- **Host:** AArch64 Linux, NVIDIA GB10, driver `580.178.04` (`nvidia-drm.modeset=1`).
- **Guest (unmodified image):** Vanilla Arch Linux KDE arm64 (`Linux 7.3.4`, `Mesa 26.2.7`, `KWin 6.8.3`, `Qt 6.12.0`).
- **Phase 1 `virglrenderer` fallback:** Base commit `29a4b623a8a15416fa12ab21a1982f75bb6b67e4`, patched with [`patches/virglrenderer-venus-nvidia.patch`](../patches/virglrenderer-venus-nvidia.patch) and built with:
  `-Dbuildtype=release -Dvrend=false -Dplatforms=[] -Dvenus=true -Drender-server-mode=thread -Drender-server-worker=thread -Dtests=false`.

Every host-side change sits at a contract mismatch between adjacent layers. They divide into **structurally necessary adapters**, **capability shims**, and **pure policy/driver workarounds**.

---

## Classification Summary

| # | Fix & Location | Category | Root Cause Owner | NVIDIA-only? | Current Status (Phase 2) |
| --- | --- | --- | --- | --- | --- |
| 1 | `systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink` ([`guest/run-crosvm.sh`](../guest/run-crosvm.sh)) | **Necessary** (config) | Upstream Mesa loader | No (all GPUs) | Active (`venus-renderer` & `virgl` fallback) |
| 2 | `XR24`/`XB24` -> `AR24`/`AB24` in EGL import ([`crates/cuda-scanout/src/dmabuf.rs`](../crates/cuda-scanout/src/dmabuf.rs)) | **Necessary** (for EGL -> CUDA) | NVIDIA CUDA EGL interop | Yes | Active until Vulkan -> CUDA external memory |
| 3 | `vendorID` `0x10de` -> `0x1af4` (`nvidia_quirks.rs` / `vkr_physical_device.c`) | **Workaround** (upstream policy) | Upstream Mesa Venus | Yes | Active in [`crates/venus-renderer/src/nvidia_quirks.rs`](../crates/venus-renderer/src/nvidia_quirks.rs) |
| 4a | Enable & promote `VK_NV_linear_color_attachment` (`nvidia_quirks.rs` / `vkr_*.c`) | **Capability shim** | `virtio-gpu` linear scanout + Venus + NVIDIA Vulkan | Yes | Active in [`crates/venus-renderer/src/nvidia_quirks.rs`](../crates/venus-renderer/src/nvidia_quirks.rs) |
| 4b | Strip `INPUT_ATTACHMENT` / `ATTACHMENT_FEEDBACK_LOOP` on linear color attachments (`nvidia_quirks.rs` / `vkr_*.c`) | **Workaround** (lossy for feedback loops) | Mesa Zink usage flags + NVIDIA linear limits | Yes | Active in [`crates/venus-renderer/src/nvidia_quirks.rs`](../crates/venus-renderer/src/nvidia_quirks.rs) |
| 5 | Probe `LINEAR` pitch & splice 128B-aligned `MOD_0` explicit layout (`nvidia_quirks.rs` / `vkr_image.c`) | **Workaround** (driver bug) | NVIDIA driver `580.178.04` | Yes | Active in [`crates/venus-renderer/src/nvidia_quirks.rs`](../crates/venus-renderer/src/nvidia_quirks.rs) |
| 6 | `systemd.setenv=LIBGL_KOPPER_DISABLE=1` ([`guest/run-crosvm.sh`](../guest/run-crosvm.sh)) | **Workaround** (upstream bug) | Upstream Mesa Zink Kopper Wayland WSI + Qt6/KWin | No (all GPUs) | Active in [`guest/run-crosvm.sh`](../guest/run-crosvm.sh) |
| 7 | Floor NVIDIA `driverVersion` to `590.48.01` (`0x938c0040`) (`nvidia_quirks.rs` + `physical_device.rs`) | **Workaround** (upstream policy) | Upstream Mesa Venus `vn_wsi_init()` | Yes (`<= 590.48.0.63`) | Active in [`crates/venus-renderer`](../crates/venus-renderer/src/nvidia_quirks.rs) |

---

## Architectural Breakdown

### 1. Structurally Necessary Contracts

#### #1: Kernel-cmdline Zink Selection (`guest/run-crosvm.sh`)

Disabling `vrend` removes `CAPSET_VIRGL` (`virgl2`), leaving only `CAPSET_VENUS` (Vulkan). Guest Wayland/GBM compositors (KWin, EGL/GBM) still open `/dev/dri/renderD128` expecting a Gallium/OpenGL driver. Upstream Mesa `26.2.7` has no automatic fallback from `virgl` to `zink` when a DRM render node lacks `CAPSET_VIRGL`.

When `CROSVM_VHOST_GPU_SOCK` is set, [`guest/run-crosvm.sh`](../guest/run-crosvm.sh) appends `systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink` to the kernel command line (unless `MESA_LOADER_DRIVER_OVERRIDE=` is already specified). Using a standard kernel/systemd mechanism propagates the override cleanly into `user@*.service` and Plasma Wayland while keeping the guest disk image unmodified, and is vendor-independent (required for NVIDIA, AMD, and Intel hosts alike).

#### #2: CUDA EGL Fourcc Remap (`crates/cuda-scanout/src/dmabuf.rs`)

KWin scans out opaque `XR24` (`XRGB8888`) / `XB24` buffers via `SET_SCANOUT_BLOB`. NVIDIA's `cuGraphicsEGLRegisterImage()` rejects `XR24` and `XB24` with `CUDA_ERROR_INVALID_VALUE`, while accepting `AR24` and `AB24` which share the exact same 32-bit byte layout (ignoring the alpha byte).

[`egl_fourcc_for_cuda()`](../crates/cuda-scanout/src/dmabuf.rs) translates `XR24 -> AR24` and `XB24 -> AB24` strictly for `EGL_LINUX_DRM_FOURCC_EXT`, preserves the true guest `fourcc` on `ImportedDmabuf`, and `ImportedDmabuf::read_bgra()` forces `px[3] = 255` for opaque formats. This translation is lossless; it exists only because `cuda-scanout` crosses DMA-BUF via `libEGL` into CUDA.

---

### 2. Capability Shim Driven by Linear-Only Scanouts

Standard `virtio-gpu` KMS planes and `SET_SCANOUT_BLOB` do not negotiate host GPU-vendor tiled DRM modifiers (such as NVIDIA block-linear) from host to guest. Consequently, KWin/GBM allocates scanout buffers with `DRM_FORMAT_MOD_LINEAR` (`mod=0`), and guest Zink renders directly into those linear images.

AMD and Intel drivers expose `VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT` on `LINEAR` / `DRM_FORMAT_MOD_LINEAR` in core Vulkan. NVIDIA does not expose it in core Vulkan—instead hiding linear renderability behind the vendor extension `VK_NV_linear_color_attachment`, which the Venus protocol does not advertise or transport.

#### #4a: Enabling & Promoting `VK_NV_linear_color_attachment` (`vkr_physical_device.{h,c}`, `vkr_device.c`)

At physical device initialization, `vkr_physical_device_init_extensions()` checks for host `VK_NV_linear_color_attachment` (`linearColorAttachment == VK_TRUE`), and `vkr_dispatch_vkCreateDevice()` transparently adds `VK_NV_LINEAR_COLOR_ATTACHMENT_EXTENSION_NAME` and chains `VkPhysicalDeviceLinearColorAttachmentFeaturesNV` onto `vkCreateDevice`.

In `vkr_physical_device_promote_linear_color_attachment()`, whenever `VK_FORMAT_FEATURE_2_LINEAR_COLOR_ATTACHMENT_BIT_NV` is present in host `VkFormatProperties3::linearTilingFeatures`, the host renderer promotes `VK_FORMAT_FEATURE_COLOR_ATTACHMENT_BIT` (plus `COLOR_ATTACHMENT_BLEND_BIT` when optimal tiling supports blending) onto:

- `VkFormatProperties::linearTilingFeatures`
- `VkFormatProperties3::linearTilingFeatures`
- `DRM_FORMAT_MOD_LINEAR` (`0`) entries in `VkDrmFormatModifierPropertiesListEXT` / `VkDrmFormatModifierPropertiesList2EXT`

This gives guest Zink a clean, uniform contract matching AMD/Intel without altering guest Mesa.

#### #4b: Stripping Unsupported Usage Bits on Linear Color Attachments (`vkr_physical_device.{h,c}`, `vkr_image.{h,c}`)

Guest Zink eagerly requests every format-supported usage flag when creating or rebinding `VkImage`s so it does not have to reallocate if an application later reads the target via an input attachment or texture barrier. On NVIDIA, linear / `DRM_FORMAT_MOD_LINEAR` color attachments reject `VKR_NV_LINEAR_UNSUPPORTED_USAGE_MASK` (`VK_IMAGE_USAGE_INPUT_ATTACHMENT_BIT | VK_IMAGE_USAGE_ATTACHMENT_FEEDBACK_LOOP_BIT_EXT`) with `VK_ERROR_FORMAT_NOT_SUPPORTED`.

To unblock linear scanout creation:

- `vkr_dispatch_vkGetPhysicalDeviceImageFormatProperties` and `vkr_dispatch_vkGetPhysicalDeviceImageFormatProperties2` retry without `VKR_NV_LINEAR_UNSUPPORTED_USAGE_MASK` when a linear / `MOD_0` color-attachment query returns `VK_ERROR_FORMAT_NOT_SUPPORTED`.
- `vkr_dispatch_vkCreateImage` strips those two bits on `VK_IMAGE_TILING_LINEAR` or `DRM_FORMAT_MOD_LINEAR`-only color-attachment images (`stripped_nv_linear_usage`), and `vkr_dispatch_vkCreateImageView` mirrors that stripping on chained `VkImageViewUsageCreateInfo`.

**Limitation:** This is a pragmatic workaround that is safe for desktop compositing (KWin color rendering + sampling), but would fail if a guest OpenGL application actually issued framebuffer-fetch or `glTextureBarrier` feedback-loop draws directly into a linear scanout image.

---

### 3. Pure Upstream Policy and Driver-Bug Workarounds

#### #3: Vendor ID Remap `0x10de -> 0x1af4` (`vkr_physical_device.c`)

Upstream Mesa Venus `vn_wsi_init()` strips `VK_EXT_physical_device_drm` for non-`gamescope` processes whenever `vendorID == 0x10de` (NVIDIA), preventing guest Zink from matching the virtio-gpu DRM node.

`vkr_physical_device_init_properties()` (and `vkr_dispatch_vkGetPhysicalDeviceProperties2()`) remaps `props->vendorID` from `0x10de` (`VKR_PCI_VENDOR_ID_NVIDIA`) to `0x1af4` (`VKR_PCI_VENDOR_ID_VIRTIO`), while leaving `deviceName`, `driverID`, and `driverVersion` untouched.

**Side effect:** Any guest Vulkan code checking `vendorID == 0x10de` for NVIDIA-specific application workarounds sees `0x1af4` instead (though Venus continues to report `VK_DRIVER_ID_MESA_VENUS`).

#### #5: Explicit 128-Byte Row Pitch for `DRM_FORMAT_MOD_LINEAR` (`vkr_image.c`)

NVIDIA driver `580.178.04` requires 128-byte row pitch alignment for linear color-attachment rendering. It enforces this for `VK_IMAGE_TILING_LINEAR` (for example, `1360x900` allocates `rowPitch = 5504`), but fails to do so for `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` with `drmFormatModifier == 0`, allocating a 32-byte-aligned pitch (`5440`) and crashing command submission with `VK_ERROR_DEVICE_LOST` (`-4`) on non-128B-aligned display widths.

In `vkr_dispatch_vkCreateImage()`, for single-plane 2D `MOD_0` color-attachment images requested with `VkImageDrmFormatModifierListCreateInfoEXT([0])`, `vkr_nv_probe_linear_row_pitch()` probes a temporary `VK_IMAGE_TILING_LINEAR` image's `rowPitch`, rounds up to a 128-byte boundary, and temporarily splices `VkImageDrmFormatModifierExplicitCreateInfoEXT` (`mod=0`, 1 plane) in place of the modifier list around `vkr_image_create_and_add()`.

Because guest Mesa queries the actual stride back from `vkGetImageSubresourceLayout` and propagates that pitch (`5504`) into `SET_SCANOUT_BLOB`, guest and host stay consistent.

#### #6: Disabling Zink Kopper (`systemd.setenv=LIBGL_KOPPER_DISABLE=1` in [`guest/run-crosvm.sh`](../guest/run-crosvm.sh))

On Mesa `26.2.7` + Qt `6.12.0` + KWin `6.8.3`, Zink's default Kopper path routes OpenGL/EGL Wayland presentation through `libvulkan_virtio.so`'s Wayland `VkSwapchainKHR` (`wp_fifo_v1`). During initial window map of Qt/QML apps such as KDE `systemsettings`, KWin's configure/resize sequence (`640x480 -> 930x646`) races with Kopper's async swapchain recreation: `{mesa vk display queue}` destroys `wp_fifo_v1` and recreates the `930x646` swapchain without ever calling `wl_surface.attach` / `commit()`, so Qt's `wl_surface.frame` callback never fires, the window is marked inexposed, and it never maps (~50% of launches on both `virglrenderer` and `venus-renderer`, and with both `wl_shm` and `zwp_linux_dmabuf_v1` WSI).

Setting `systemd.setenv=LIBGL_KOPPER_DISABLE=1` on the guest kernel command line alongside `MESA_LOADER_DRIVER_OVERRIDE=zink` keeps OpenGL/EGL fully GPU-accelerated on Zink (`zink Vulkan 1.4(Virtio-GPU Venus (...))`), but routes Wayland/X11 EGL/GLX buffers through Mesa's `dri2` loader + zero-copy `zwp_linux_dmabuf_v1` / DRI3 rather than Kopper Vulkan swapchains, eliminating the `systemsettings` launch stall while also restoring vsynced GLX (`<= 60 Hz`).

#### #7: NVIDIA `driverVersion` Floor for Zero-Copy Vulkan WSI (`nvidia_quirks.rs`, `physical_device.rs`)

Mesa `26.2.7` `vn_wsi_init()` checks `renderer_driver_version <= 0x938c003f` (`590.48.0.63`) on NVIDIA physical devices (`VK_DRIVER_ID_NVIDIA_PROPRIETARY`) and forces `wsi_device_options.sw_device = true`. On host NVIDIA `580.178.04`, that forces native Vulkan apps onto CPU readback `wl_shm` (under Wayland) or unthrottled `MIT-SHM` / `XPutImage` (under XWayland): Wayland `VK_PRESENT_MODE_FIFO_KHR` (`vkgears`) misses the 60 Hz frame budget (`30–41 FPS`), while XWayland Vulkan/GLX skips DRI3 `PresentPixmap` vsync (`~80–89 FPS`).

When `is_nvidia` (`0x10de` prior to `#3` remap) and `nv_linear_color_attachment` quirks are active, [`floor_driver_version_for_dmabuf_wsi()`](../crates/venus-renderer/src/nvidia_quirks.rs) raises `VkPhysicalDeviceProperties::driverVersion` to `0x938c0040` (`590.48.01`) in both `GetPhysicalDeviceProperties` and `GetPhysicalDeviceProperties2`. This enables zero-copy `zwp_linux_dmabuf_v1` Wayland WSI and DRI3 `PresentPixmap` vsync (`~58–59 FPS` locked to the virtual monitor's 60 Hz EDID), while Mesa Venus continues overwriting the application-visible `driverVersion` with `26.2.7`.

---

## Reproducing the Patched `virglrenderer` Build

With the upstream `virglrenderer` checkout at commit `29a4b623a8a15416fa12ab21a1982f75bb6b67e4` and the [`localhost/vvv-crosvm-venus`](../containers/Dockerfile) Podman image:

```sh
git -C virglrenderer apply patches/virglrenderer-venus-nvidia.patch
./tools/podman run --rm --userns keep-id -v "$PWD:/workspace" -w /workspace/virglrenderer \
  localhost/vvv-crosvm-venus sh -c '
    rm -rf build-venus-only &&
    meson setup build-venus-only -Dbuildtype=release -Dvrend=false -Dplatforms=[] \
      -Dvenus=true -Drender-server-mode=thread -Drender-server-worker=thread -Dtests=false &&
    ninja -C build-venus-only
  '
cp virglrenderer/build-venus-only/src/libvirglrenderer.so.1.11.0 runtime/lib/
ln -sf libvirglrenderer.so.1.11.0 runtime/lib/libvirglrenderer.so.1
```

The resulting `runtime/lib/libvirglrenderer.so.1` links only against `linux-vdso.so.1`, `libc.so.6`, and `/lib/ld-linux-aarch64.so.1`.

---

## Phase 2 and Long-Term Elimination Paths

When replacing `virglrenderer` with a pure-Rust Venus renderer (Phase 2):

1. **Isolate #3, #4, and #5 into an explicit `nvidia_quirks` layer:** None of these three issues are `virglrenderer` bugs—they exist at the Mesa Venus <-> NVIDIA Vulkan contract boundary and will still be needed as long as a vanilla guest runs against linear `SET_SCANOUT_BLOB` scanouts on NVIDIA.
2. **Replace EGL -> CUDA with Vulkan -> CUDA external memory (`cuImportExternalMemory`):** Importing the host Vulkan memory object directly into CUDA eliminates fix `#2` (`XR24` -> `AR24`) and removes `libEGL.so.1` from `vvv-combined`.
3. **Eliminate linear scanouts (`#4a`, `#4b`, `#5`) completely:** Either negotiate host tiled DRM modifiers end-to-end across `virtio-gpu` (requires guest kernel and Mesa changes, breaking the unmodified-guest constraint today), or back non-CPU-mapped `MOD_0` scanout images in the Phase 2 host renderer with host-optimal (block-linear) `VkImage`s and resolve/share those directly with CUDA/NVENC.
