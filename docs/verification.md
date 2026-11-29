# Build and verify the receiver

On a Linux checkout with rootless Podman, run:

```sh
tools/verify/run
```

The initial run downloads a Rust toolchain image, libclang and the locked Cargo dependencies. Container storage, the Cargo cache and build output stay inside the checkout. The check builds the launcher and combined receiver, runs the hardware-independent workspace tests, checks the Apple-only remote SDK, and builds an external Apple protocol consumer. GitHub Actions runs this command on pushes and pull requests. The full receiver build requires libclang. The Apple protocol consumer has no NVENC, bindgen or RDP dependency.

`./build.sh` also works with a native Rust toolchain and libclang. It selects the existing workspace toolchain when available. The host GPU checks below require native binaries compatible with the host system libraries.

## Host prerequisites for zero-copy DMA-BUF capture

Stock crosvm and unmodified virglrenderer export guest scanouts as Linux DMA-BUFs over Wayland `zwp_linux_dmabuf_v1`. On NVIDIA Linux hosts (including DGX Spark / GB10), host DMA-BUF export requires:

- `nvidia-drm.modeset=1` (`/sys/module/nvidia_drm/parameters/modeset` must be `Y`). On DGX Spark images that ship `nvidia-drm-options-modeset0` (`/etc/modprobe.d/zz-nvidia-drm-override.conf` forcing `modeset=0`), purge that package, run `sudo update-initramfs -u`, and reboot.
- Read/write access to `/dev/dri/renderD128` (`render` group) and `/dev/kvm` (`kvm` group).
- Host Vulkan restricted to the NVIDIA ICD when multiple ICDs are installed (`VK_DRIVER_FILES=/usr/share/vulkan/icd.d/nvidia_icd.json`).

With `nvidia-drm.modeset=1` active on NVIDIA GB10 (driver 580.178.04, stock crosvm `f4ef01fabd83`, unmodified virglrenderer `29a4b623a8a1`, guest Mesa 26.2.7):

- Host NVIDIA Vulkan advertises `VK_EXT_external_memory_dma_buf` (import and export for both linear and optimal images/buffers) and host EGL exports `AB24` block-linear DMA-BUFs (`0x0300000000e08014`).
- Guest Venus advertises `VK_KHR_external_memory_fd` and `VK_EXT_external_memory_dma_buf`.
- With `context-types=virgl2:venus` (crosvm's default with `vulkan=true`), KWin renders via Zink on `Virtio-GPU Venus (NVIDIA GB10)`, `vkcube` completes 100 frames, and stock crosvm delivers `AB24` block-linear DMA-BUFs (`0x0300000000e08014`) directly to `vvv-remote`, which caches EGL-to-CUDA imports per `wl_buffer` and feeds NVENC without `LD_PRELOAD` or CPU frame copies.
- Pure `context-types=venus` still fails guest `ResourceCreate2d` with `EINVAL`.

The receiver requires GPU DMA-BUF capture by default and fails fast instead of falling back to CPU copies. Pass `--shm` on `vvv serve` (or `vvv-combined`) to explicitly select CPU Wayland SHM capture.

## Dedicated NVIDIA guest smoke test

Use an unused session and a **dedicated writable guest disk** on a host with stock crosvm, virglrenderer, `nvidia-drm.modeset=1`, and the NVIDIA driver. The probe takes control, clicks the viewer control button and resizes the desktop. The display must have visible non-black content. Keep production listeners on their usual ports.

Run these in three terminals from the workspace root:

```sh
./build.sh
./target/debug/vvv serve --session smoke --protocol both --dev-login -- \
  --listen 127.0.0.1:45990 --media-port 45992 --rdp-port 43989 > .local/smoke.log 2>&1
```

```sh
./target/debug/vvv guest --session smoke --kernel /path/to/kernel \
  --disk /path/to/dedicated.img --initrd /path/to/initrd
```

```sh
tools/smoke/run .local/smoke.log
```

The KDE test fixture can be booted with `vvv guest --session smoke --example kde` (set `CROSVM_BIN` to select a specific stock crosvm binary). Wait for the receiver log to report `imported GPU DMA-BUF scanout into CUDA` and both listeners ready before running the probe. The test decodes four Apple HEVC strips, keeps Apple connected, paints the RDP observer view, clicks Take Control, and receives an RDP frame after a portrait resize. The receiver log confirms the primary changed and the new H.264 surface uses NVENC. All client dependencies (FreeRDP, iShareScreen, PyAV and crypto libraries) live in the test image. After testing, shut down the dedicated guest and interrupt the receiver.

For the HDR variant, launch the dedicated receiver with `--apple-hdr` and run the probe with `VVV_SMOKE_APPLE_FORMAT=yuv420p10le`. Add `--apple-444` and select `yuv444p10le` to check both features together. The probe requests the HDR display mode, checks all four decoded strips, and verifies P3 primaries, PQ transfer, and the matrix coefficients. For SDR 4:4:4, use `--apple-444` and `VVV_SMOKE_APPLE_FORMAT=yuv444p`.

Use `VVV_SMOKE_RDP_CODEC=AVC444` or `VVV_SMOKE_RDP_CODEC=AVC444v2` (with `--rdp-444` on the dedicated receiver; experimental and currently broken with `0x200d` on Windows App for macOS) to check a full-chroma RDP capability profile. The default exercises AVC420. The probe waits for the initial landscape EGFX frame before requesting portrait.
