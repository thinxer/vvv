# Build and verify the receiver

On a Linux checkout with rootless Podman, run:

```sh
tools/verify/run
```

The initial run downloads a Rust toolchain image, libclang and the locked Cargo dependencies. Container storage, the Cargo cache and build output stay inside the checkout. The check builds the launcher and combined receiver, runs the hardware-independent workspace tests, checks the Apple-only remote SDK, and builds an external Apple protocol consumer. GitHub Actions runs this command on pushes and pull requests. Building the full receiver via `./build.sh` is pure Cargo/Rust (zero C compiler needed), while `libclang-dev` in `tools/verify/Containerfile` is only used by the `cargo test` ABI parity checks (`vvv-nvenc-driver` and `venus-renderer`). The Apple protocol consumer has no NVENC, bindgen or RDP dependency.

`./build.sh` also works natively with only a Rust toolchain (zero C compiler and zero build-time `libclang`). It selects the existing workspace toolchain when available. The host GPU checks below require native binaries compatible with the host system libraries.

## CPU-only Venus verification

On a Linux runner with Podman and access to `/dev/kvm`, run:

```sh
tools/venus-ci/run smoke
tools/venus-ci/run cts
```

The Podman image pins Mesa for both the guest Venus driver and the host Lavapipe ICD. The container receives `/dev/kvm` and no graphics devices, including `/dev/udmabuf`. Rootless Podman needs permission to open KVM inside the container. For group-based host permissions, use the crun runtime with the KVM supplementary group. GitHub Actions assigns its KVM device to the runner user.

The smoke job runs on every PR. It boots a small initramfs in crosvm over the same vhost-user GPU transport as the launcher, with only the Rust backend selected. The guest verifies the Venus/Lavapipe device, dispatches a compute shader, waits for a fence, checks all 128 output words, and destroys its Vulkan objects. The runner requires the guest and bridge to shut down cleanly.

Before a Venus upstream sync, run the CTS job locally or dispatch **Compare Venus backends** from Actions. Protocol snapshot PRs also trigger it automatically. It boots the same guest and runs the checked-in Vulkan CTS case list twice, once per renderer. The reference build uses the virglrenderer revision recorded in `vendor/venus-protocol/UPSTREAM` and a small host-memory adaptation for the vvv vhost-user frontend, which maps shared files. The comparison fails for missing cases, divergent statuses, and failures on either backend. It reports extension and device-property differences for review. Logs and the per-case JSON report are saved in `.cache/venus-ci/results/`. The first CTS run builds the pinned Khronos executable from source.

## Host prerequisites for zero-copy DMA-BUF capture

`vvv-bridge` runs the embedded `vhost-user-gpu` device ([`crates/vhost-gpu`](../crates/vhost-gpu)) and pure-Rust Venus renderer ([`crates/venus-renderer`](../crates/venus-renderer)), delivering guest DMA-BUF scanouts directly over `streamer.sock` to the receiver. On NVIDIA Linux hosts (including DGX Spark / GB10), host DMA-BUF import requires:

- `nvidia-drm.modeset=1` (`/sys/module/nvidia_drm/parameters/modeset` must be `Y`). On DGX Spark images that ship `nvidia-drm-options-modeset0` (`/etc/modprobe.d/zz-nvidia-drm-override.conf` forcing `modeset=0`), purge that package, run `sudo update-initramfs -u`, and reboot.
- Read/write access to `/dev/dri/renderD128` (`render` group) and `/dev/kvm` (`kvm` group).
- Host Vulkan restricted to the NVIDIA ICD when multiple ICDs are installed (`VK_DRIVER_FILES=/usr/share/vulkan/icd.d/nvidia_icd.json`).

With these prerequisites active (see [Venus host workarounds](venus-host-workarounds.md) for driver/WSI details):

- Host NVIDIA Vulkan advertises `VK_EXT_external_memory_dma_buf`, guest KWin renders via Zink on `Virtio-GPU Venus (NVIDIA GB10)`, and `vvv-bridge` forwards scanout DMA-BUFs directly over `streamer.sock` (`vvv-remote` imports linear DMA-BUFs directly into CUDA via `cuImportExternalMemory` and feeds NVENC without `LD_PRELOAD` or CPU frame copies).

Both the bridge and receiver require GPU DMA-BUF capture by default and fail fast instead of silently falling back to CPU copies. Pass `--shm` on both `vvv serve` and `vvv guest` (or `vvv-bridge`) to explicitly select CPU SHM scanout capture via `vvv-bridge`.

## Dedicated NVIDIA guest smoke test

Use an unused session and a **dedicated writable guest disk** on a host with stock crosvm, host Vulkan, `nvidia-drm.modeset=1`, and the NVIDIA driver. The probe takes control, clicks the viewer control button and resizes the desktop. The display must have visible non-black content. Keep production listeners on their usual ports.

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

For SDR 4:4:4 (default), run the probe with `VVV_SMOKE_APPLE_FORMAT=yuv444p` (or launch the receiver with `--apple-420` and leave `VVV_SMOKE_APPLE_FORMAT` unset for 4:2:0). For the HDR variant, launch the dedicated receiver with `--apple-hdr` and run the probe with `VVV_SMOKE_APPLE_FORMAT=yuv444p10le` (or add `--apple-420` with `yuv420p10le`). The probe requests the HDR display mode, checks all four decoded strips, and verifies P3 primaries, PQ transfer, and the matrix coefficients.

Use `VVV_SMOKE_RDP_CODEC=AVC444` or `VVV_SMOKE_RDP_CODEC=AVC444v2` (with `--rdp-444` on the dedicated receiver; experimental and currently broken with `0x200d` on Windows App for macOS) to check a full-chroma RDP capability profile. The default exercises AVC420. The probe waits for the initial landscape EGFX frame before requesting portrait.
