# Build and verify vvv

On a Linux checkout with rootless Podman, run:

```sh
tools/verify/run
```

The initial run downloads a Rust toolchain image, libclang and the locked Cargo dependencies. Container storage, the Cargo cache and build output stay inside the checkout. The check builds `vvv`, `vvv-bridge`, `vvv-gpu`, `vvv-vnc`, and `vvv-rdp`, runs the hardware-independent workspace tests, checks the `vvv-vnc` embed example, verifies that `vvv-bridge` pulls zero Venus/vhost-gpu crates, `vvv-vnc` pulls zero RDP crates, and `vvv-rdp` pulls zero Apple/VNC crates, and builds an external `apple-screen-sharing` consumer. GitHub Actions runs this command on pushes and pull requests. Building via `./build.sh` is pure Cargo/Rust (zero C compiler needed), while `libclang-dev` in `tools/verify/Containerfile` is only used by the `cargo test` ABI parity checks (`vvv-nvenc-driver` and `venus-renderer`).

`./build.sh` also works natively with only a Rust toolchain (zero C compiler and zero build-time `libclang`). It selects the existing workspace toolchain when available. The host GPU checks below require native binaries compatible with the host system libraries.

## CPU-only Venus verification

On a Linux runner with Podman and access to `/dev/kvm`, run:

```sh
tools/venus-ci/run smoke
tools/venus-ci/run cts
```

The Podman image pins Mesa for both the guest Venus driver and the host Lavapipe ICD. The container receives `/dev/kvm` and no graphics devices, including `/dev/udmabuf`. Rootless Podman needs permission to open KVM inside the container. For group-based host permissions, use the crun runtime with the KVM supplementary group. GitHub Actions assigns its KVM device to the runner user.

The smoke job runs on every PR. It boots a small initramfs in crosvm over the same vhost-user GPU transport as `vvv`, with only the Rust backend selected. The guest verifies the Venus/Lavapipe device, dispatches a compute shader, waits for a fence, checks all 128 output words, and destroys its Vulkan objects. The runner requires the guest and bridge to shut down cleanly.

## Host prerequisites for zero-copy DMA-BUF capture

`vvv-gpu` runs the standalone `vhost-user-gpu` device ([`crates/vhost-gpu`](../crates/vhost-gpu)) and pure-Rust Venus renderer ([`crates/venus-renderer`](../crates/venus-renderer)), exporting guest DMA-BUF scanouts over `scanout.sock` to pure-Rust `vvv-bridge`, which fans them out over `streamer.sock` to both `vvv-vnc` and `vvv-rdp`. On NVIDIA Linux hosts (including DGX Spark / GB10), host DMA-BUF import requires:

- `nvidia-drm.modeset=1` (`/sys/module/nvidia_drm/parameters/modeset` must be `Y`).
- Read/write access to `/dev/dri/renderD128` (`render` group) and `/dev/kvm` (`kvm` group).
- Host Vulkan restricted to the NVIDIA ICD when multiple ICDs are installed (`VK_DRIVER_FILES=/usr/share/vulkan/icd.d/nvidia_icd.json`).

Both `vvv-gpu` and the streamers require GPU DMA-BUF capture by default and fail fast instead of silently falling back to CPU copies. Pass `--shm` on `vvv up` to explicitly select CPU SHM scanout capture via `vvv-gpu` and `vvv-bridge`.

## Dedicated NVIDIA guest smoke test

Use an unused session on a host with stock crosvm, host Vulkan, `nvidia-drm.modeset=1`, and the NVIDIA driver. The probe connects to `vvv-vnc`, keeps Apple HP active, connects to `vvv-rdp` as an observer, clicks **Take control**, and resizes the desktop to portrait across the two separate streamer processes.

Run from the workspace root:

```sh
./build.sh
./target/debug/vvv up smoke -P kde --dev-login \
  --vnc-listen 127.0.0.1:45990 --media-port 45992 --rdp-listen 127.0.0.1:43989 -d
```

Wait for `vvv logs smoke` (`logs/vnc.log` and `logs/rdp.log`) to report `imported GPU DMA-BUF scanout into CUDA`, `Apple NVENC receiver ready`, and `shared desktop RDP listener ready`, then run:

```sh
tools/smoke/run .local/sessions/smoke/logs/session.log
./target/debug/vvv rm -f smoke
```

For SDR 4:4:4 (default), run the probe with `VVV_SMOKE_APPLE_FORMAT=yuv444p` (or launch `vvv up` with `--apple-420` and leave `VVV_SMOKE_APPLE_FORMAT` unset for 4:2:0). For the HDR variant, pass `--apple-hdr` to `vvv up` and run the probe with `VVV_SMOKE_APPLE_FORMAT=yuv444p10le`.
