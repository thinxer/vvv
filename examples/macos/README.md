# Hosted macOS / PureDarwin via `xnulinux` on `vvv`

This profile runs [AFK-surf/xnulinux](https://github.com/AFK-surf/xnulinux) (`v2026.12.3`) inside an arm64 Ubuntu 24.04 KVM guest under `vvv`'s stock `crosvm` + `vhost-gpu` + pure-Rust `venus-renderer` stack, without `virglrenderer`.

- **Default smoke target:** PureDarwin (`kc-free.bin`) boots out of the box with zero Apple proprietary files.
- **Display & Input:** `/dev/xnu-fb` and `/dev/xnu-input` in `fki.ko` are bridged by `vvv-xnu-presenter` to `virtio-gpu` KMS dumb buffers (`1440×900`) and `virtio-input`, streaming over `vvv-vnc` (NVENC HEVC) and `vvv-rdp` (NVENC H.264).
- **GPU (`Virtio-GPU Venus (NVIDIA GB10)`):** `xnudrmd` talks directly to `/dev/dri/renderD128` (`virtio_gpu`), keeping XNU's 16 KiB VM page mode (`vm16k=1`) active.

## 1. Quickstart (PureDarwin smoke boot)

```bash
# Build host binaries (vvv, vvv-bridge, vvv-vnc, vvv-rdp, vvv-xnu-presenter)
./build.sh

# Build Ubuntu 24.04 arm64 guest kernel, initrd, fki.ko, xnu.ko, xnudrmd inside Podman
./examples/macos/build-guest.sh

# Start the xnulinux guest alongside supervised vvv-vnc and vvv-rdp
./target/debug/vvv up my-macos -P macos --dev-login -p 2224:22 -d

# Clean shutdown
./target/debug/vvv stop my-macos
```

## 2. Running macOS 27 on a Mac-prepared disk

Copy `mac.img`, `mac.conf`, `trustcache-mac.bin` (or `trustcache.bin`), and `kc-apple.bin` prepared on your Mac into `.local/macos/` (or `.local/sessions/<session>/`), then run:

```bash
./target/debug/vvv up my-macos -P macos --dev-login
```

`vvv-vmm`'s built-in `macos` provisioner automatically attaches `mac.img` as `/dev/vdb` and overlays `vvv-xnu-presenter`, `mac.conf`, `trustcache-mac.bin`, and `kc-apple.bin` into the session initramfs.
