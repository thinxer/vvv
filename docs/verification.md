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

For SDR 4:4:4 (default), run the probe with `VVV_SMOKE_APPLE_FORMAT=yuv444p` (or launch `vvv up` with `--apple-420` and leave `VVV_SMOKE_APPLE_FORMAT` unset for 4:2:0). On hardware with 10-bit HEVC support, request HDR with `VVV_SMOKE_APPLE_FORMAT=yuv444p10le` for 4:4:4 or `VVV_SMOKE_APPLE_FORMAT=yuv420p10le` for 4:2:0. Use `--apple-420` to force the latter on GPUs that support both.

## Arch GNOME video encoding

Build the Rust renderer and the paired standalone Mesa driver on the
AArch64 host. The Arch build omits the optional Debian `libdisplay-info`
dependency and writes a relocatable manifest alongside the library.

```sh
cargo build --locked --release -p vvv-gpu
tools/build-guest-venus-icd.sh --arch
```

Start an isolated Arch GNOME session using this build of `vvv-gpu` and a
private copy of the base disk. The custom `--disk` option writes directly
to its argument. For example, on a checkout with the Arch images and
the other release binaries built, use an unused session and loopback port.

```sh
test_dir=$(mktemp -d "$PWD/.local/encode-test.XXXXXX")
cp --reflink=auto --sparse=always guest/arch-gnome-arm64.img "$test_dir/disk"
target/release/vvv up encode-test --kernel guest/vmlinux-virt.elf \
    --initrd guest/arch-gnome-initramfs.img --disk "$test_dir/disk" \
    --cpus 6 --mem 6G --streamers none -p 127.0.0.1:45231:22
```

In another terminal, copy the bundle and [smoke test](../tools/smoke/guest-encode)
to the guest. This example assumes SSH access as `arch` and guest FFmpeg
with `h264_vulkan` and `hevc_vulkan`.

```sh
tar -C .local/guest/arch-gnome -cf - libvulkan_virtio.so virtio_icd.json \
    -C "$PWD/tools/smoke" guest-encode | \
    target/release/vvv ssh arch@encode-test -- 'mkdir -p ~/venus && tar -C ~/venus -xf -'
target/release/vvv ssh arch@encode-test -- '~/venus/guest-encode ~/venus/virtio_icd.json'
```

The probe uploads NV12 frames to Vulkan and encodes 60 frames per codec
at 1920×1080. It decodes both clips in software and checks the frame count
and changing content. For a single application, run inside the guest with
the manifest selected only for that process.

```sh
VK_DRIVER_FILES="$HOME/venus/virtio_icd.json" ffmpeg -init_hw_device vulkan=vk:0 \
    -i input.mp4 -vf format=nv12,hwupload -c:v hevc_vulkan -b:v 8M output.mkv
```

The stock GNOME driver stays installed. `vulkaninfo` under the same
environment should report `VK_KHR_video_encode_queue` and the supported
codec extensions. The ICD negotiates `VK_VVV_venus_video_encode` independently
of decode, so it can still use a decode-only renderer. The protocol supports
H.264 and HEVC encoding. Applications must use Vulkan Video.

On GB10 with Arch FFmpeg 9.1, isolated checks also decoded 30 frames of
3840×2160 H.264 and HEVC and 60 frames of 1080p HEVC Main 10. For the
[macOS hardware check](../crates/vmapple/README.md#hardware-encoding), use a
separate prepared copy of the macOS disk and auxiliary storage.
