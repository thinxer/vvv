# Hosted macOS / PureDarwin via `xnulinux` on `vvv`

This example runs [AFK-surf/xnulinux](https://github.com/AFK-surf/xnulinux) (`v2026.12.3`) inside an arm64 Ubuntu 24.04 KVM guest under `vvv`'s stock `crosvm` + `vhost-gpu` + pure-Rust `venus-renderer` stack, without `virglrenderer`.

- **Default smoke target:** PureDarwin (`kc-free.bin`) boots out of the box with zero Apple proprietary files.
- **Display & Input (`vvv serve`):** `/dev/xnu-fb` (`FKI_FB_GET_INFO` + read-only `mmap`) and `/dev/xnu-input` in `fki.ko` are bridged by `vvv-xnu-presenter` to `virtio-gpu` KMS dumb buffers (`1440×900`) and `virtio-input`, streaming over `vvv`'s native NVENC HEVC Apple Screen Sharing and RDP H.264 pipelines.
- **GPU (`Virtio-GPU Venus (NVIDIA GB10)`):** `xnudrmd` talks directly to `/dev/dri/renderD128` (`virtio_gpu`), keeping XNU's 16 KiB VM page mode (`vm16k=1`) active, while `venus-renderer`'s shared `HostDevicePool` multiplexes concurrent Metal contexts onto a single host NVIDIA `VkDevice`.

## 1. Quickstart (PureDarwin smoke boot)

```bash
# Build host binaries (vvv, vvv-bridge, vvv-remote, vvv-xnu-presenter)
./build.sh

# Build Ubuntu 24.04 arm64 guest kernel, initrd, fki.ko, xnu.ko, xnudrmd inside Podman
./examples/macos/build-guest.sh

# Terminal 1: start vvv streaming server (Apple Screen Sharing + RDP)
./target/debug/vvv serve --protocol both --session my-macos --dev-login

# Terminal 2: start the xnulinux guest (optionally forward SSH port 2224)
./target/debug/vvv guest --session my-macos --example macos --tcp-ports 127.0.0.1/2224:22

# Clean shutdown
./target/debug/vvv stop --session my-macos
```

## 2. Running macOS 27 on a Mac-prepared disk

No Apple binaries or IPSWs are bundled or cached by `vvv`. To boot your own macOS 27 installation:

### On an Apple Silicon Mac (with Xcode + `tart`)

1. Install macOS 27 (e.g. 27.2 `26B123`) into a Virtualization.framework VM using `tart`:
   ```bash
   tart create macos27 --from-ipsw=/path/to/UniversalMac_27.2_26B123_Restore.ipsw
   ```
   Boot once or follow the upstream `xnulinux` disk steps to complete initial setup.

2. Fetch `AFK-surf/xnulinux` (`v2026.12.3`) and `XnuCpuMetal.bundle.tar.gz` on the Mac:
   ```bash
   git clone --depth 1 --branch v2026.12.3 https://github.com/AFK-surf/xnulinux.git
   cd xnulinux
   curl -LO https://github.com/AFK-surf/xnulinux/releases/download/v2026.12.3/XnuCpuMetal.bundle.tar.gz
   mkdir -p /tmp/metal-bundle
   tar -xzf XnuCpuMetal.bundle.tar.gz -C /tmp/metal-bundle
   ```

3. Generate `mac.img`, `mac.conf`, and `trustcache.bin` (`OUT_DIR` must not exist beforehand; `trustcache.bin` is overlaid on Linux as `trustcache-mac.bin`):
   ```bash
   sudo -v
   SRC=~/.tart/vms/macos27/disk.img \
   GPU=/tmp/metal-bundle/XnuCpuMetal.bundle \
   OUT_DIR=/tmp/macvm-out \
   bash scripts/mk-macvm-disk.sh
   ```
   This produces `/tmp/macvm-out/mac.img`, `mac.conf`, and `trustcache.bin`.

4. Link Apple's kexts into `kc-apple.bin` against the `apple-kc-kit`:
   Download `apple-kc-kit.tar.gz` from `v2026.12.3` (also cached inside `.local/cache/xnulinux/v2026.12.3/` on the Linux host) and run (`lzfse` is required to unpack the kernelcache):
   ```bash
   tar -xzf apple-kc-kit.tar.gz -C /tmp
   bash /tmp/apple-kc-kit/scripts/apple-kc/link.sh /tmp/apple-kc-kit "" /tmp/macvm-out/kc-apple.bin
   ```
   (Pass `""` as the second argument to fetch only `kernelcache.release.vma2` from Apple's IPSW CDN via HTTP range requests, or pass a local matching IPSW / kernelcache path instead.)

### On the Linux host (`vvv`)

Copy the four files from `/tmp/macvm-out/` into `.local/macos/` (or into `.local/sessions/<session>/`):

- `.local/macos/mac.img` (attached automatically as `/dev/vdb`)
- `.local/macos/mac.conf`
- `.local/macos/trustcache-mac.bin` (or `trustcache.bin`)
- `.local/macos/kc-apple.bin`

Then launch normally:
```bash
./target/debug/vvv serve --protocol both --session my-macos
./target/debug/vvv guest --session my-macos --example macos
```

`examples/macos/prepare.sh` automatically detects `mac.img`, overlays `mac.conf`, `trustcache-mac.bin`, and `kc-apple.bin`, and `xnulinux.service` boots `kc-apple.bin` off `/dev/vdb` at `1440×900` into `vvv serve`.
