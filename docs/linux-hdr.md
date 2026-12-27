# Linux guest HDR prototype

The host automatically offers HDR on Linux GPU scanout. A guest with
the patched virtio-gpu driver can use a virtual HDR10 monitor. The
desktop chooses SDR or HDR. The host imports the guest image into
CUDA and feeds the existing Display P3 PQ path to NVENC.

## Try it

Start with the [KDE guest](../examples/kde/README.md) and its unpacked
initramfs. In a linked worktree, build the host binaries and the matching
guest kernel and modules. Make sure the profile's `guest/vmlinux-virt.elf`
and `guest/initramfs-arm64.img` point to the outputs under `.local/guest/`.

```sh
./build.sh
tools/build-guest-kernel.sh --install
./target/release/vvv up hdr -P kde --dev-login --net \
    --vnc-listen 127.0.0.1:45990 --media-port 45992 --rdp-listen 127.0.0.1:43989
```

This starts the guest with [direct networking](networking.md). Use
`--no-net` for an offline test. Connect an HDR-capable Apple Screen
Sharing viewer to port 45990 and select HDR. Use Plasma Display
Configuration or `kscreen-doctor -j` in the guest to check the active
range. For host diagnostics, add
`RUST_LOG=info,vvv_bridge_client=debug` to the launch command. Look for
`color=Bt2020Pq fourcc=AR30`. The same format with `color=Srgb` is SDR.
The stream's bit depth alone cannot distinguish HDR content from SDR
converted to PQ.

## Negotiation and desktop control

No host flag is required. The GPU advertises color scanout and waits
for the guest to acknowledge it along with EDID and resource blobs.
Until then the guest sees the original 256-byte SDR EDID. Stock
drivers stay on that path automatically. Shared-memory (`--shm`) and
headless (`--no-scanout`) modes omit the color feature.

The patched driver gets a 384-byte EDID with HDR capabilities. At
boot there is no viewer preference, so the guest can restore its own
display settings. A guest without a display helper can use its normal
desktop controls throughout the session.

The bundled helpers apply requests from the controlling viewer. Apple
High Performance can request SDR or HDR, and RDP requests SDR. KDE sets
desktop white to 100 nits in HDR. GNOME keeps its brightness setting.
A pending negotiation or disconnect preserves the last request. Switching
range does not change the EDID or require a hotplug. Rebuild the GPU
daemon, bridge and clients together.

## Arch GNOME

Custom Arch images need the matching patched kernel and modules.
For viewer control, run the [GNOME display helper](../examples/debian/vvv-output-scale)
in the logged-in user's session. The Debian profile bundles the same
helper. It uses Mutter's temporary `ApplyMonitorsConfig` method and
preserves the selected color mode across resizes when the viewer has
no preference.

Check `vulkaninfo --summary` and `eglinfo -B` in the desktop session.
The tested combination was GNOME 51.2, Mutter 51.2-2 and Mesa 26.3.3
with Zink on Virtio-GPU Venus. If the Vulkan loader cannot find the
Virtio ICD, Zink can fall back to llvmpipe. Check the active KMS state
even when `gdctl show --verbose` reports `color-mode ⇒ bt2100`.
On this setup HDR used `XR30`, `BT2020_RGB` and a GPU PQ canvas.
A 49% HDR brightness setting gave about 99 nits of desktop white.
The default 100% gave 203 nits.

On one first switch from HDR to SDR, the viewer showed incorrect
colors. Subsequent switches worked, and the cause is still unknown.
The switch test checks the GPU frame format. It cannot detect a
temporary color error in the viewer.

With no other viewer connected, this test requests HDR, SDR, then HDR.
It requires a running guest display helper and leaves the guest in HDR.

```sh
VVV_BENCH_SCANOUT="$PWD/.local/sessions/arch-gnome/streamer.sock" \
    cargo test --locked --release -p vvv-vnc --lib live_linux_hdr_switch -- --ignored --nocapture
```

For gain-map JPEGs, Chromium 159.0.8154.112-1 on Arch Linux ARM includes
the [primary-plane MaxCLL fix](https://chromium-review.googlesource.com/c/chromium/src/+/8641498).
With this version, Wayland metadata described the HDR peak separately
from desktop white. Mutter reported a 10,000-nit target even with the
virtual display's roughly 1,000-nit EDID peak. Check actual decoded
levels before drawing conclusions from the metadata.

## What changes

- **Standard guest interfaces.** The virtual display keeps its DisplayID
  timing and adds a CTA block advertising BT.2020 RGB and PQ with a peak
  near 1000 nits. KWin uses the standard DRM connector properties
  `Colorspace`, `HDR_OUTPUT_METADATA` and `max bpc`. The guest application
  can use a Vulkan HDR10 Wayland swapchain. The test required no changes
  to KWin, Mesa, Venus, crosvm or the host kernel.
- **Private virtio-gpu extension.** The [guest driver patch](../patches/kernel/7.3.7/0002-virtio-gpu-color-scanout.patch)
  and `vvv-gpu` negotiate feature bit 23. Command `0x10ff` uses the
  `SET_SCANOUT_BLOB` layout with a DRM fourcc and two color bits in the
  padding word. Bit 0 selects BT.2020 RGB and bit 1 adds ST 2084. The
  driver supports XR30 and AR30 primary planes on host 3D blobs. AR30
  is important for KWin on Zink. The host ignores the two alpha bits.
  XR24 can carry color state at reduced precision. The driver rejects
  unsupported HDR transfer functions. These identifiers are experimental.
- **Viewer preference.** The [bridge](bridge.md) sends the primary
  viewer's requested range. A private config word at byte 20 is exposed
  through `/sys/bus/virtio/devices/virtio*/vvv_hdr`. Both helpers wait
  for `POLLPRI`. They leave the desktop setting alone for 0 and apply
  1 (SDR) or 2 (HDR) through `kscreen-doctor` or Mutter's DisplayConfig
  API. Only the committed KMS state determines pixel decoding.
- **GPU processing.** A color change on the same allocation gets a new
  bridge buffer ID. CUDA samples the packed linear or optimal image,
  converts BT.2020 to Display P3 in linear light and packs PQ10 for the
  existing encoder. The prototype allocates a GPU frame and performs an
  extra GPU pass per presentation. Out-of-P3 colors clip. It does not
  transport per-title mastering metadata or dynamic metadata.

## Verify highlights

The [Vulkan pattern](../tools/smoke/linux-hdr.c) draws five neutral bars
at 0, 100, 200, 500 and 1000 nits. Build it for the guest on an AArch64
host in a disposable container.

```sh
mkdir -p .local/hdr-pattern
podman run --rm -v "$PWD/tools/smoke/linux-hdr.c:/src/pattern.c:ro" \
    -v "$PWD/.local/hdr-pattern:/out" -w /out docker.io/library/debian:trixie-slim \
    bash -ec '
      apt-get update -qq
      apt-get install -y --no-install-recommends gcc libc6-dev libwayland-dev wayland-protocols libvulkan-dev
      xml=/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml
      wayland-scanner client-header "$xml" xdg-shell.h
      wayland-scanner private-code "$xml" xdg-shell.c
      cc -I. /src/pattern.c xdg-shell.c -lwayland-client -lvulkan -o linux-hdr
    '
```

Copy `.local/hdr-pattern/linux-hdr` to the guest and run it from the
Wayland session at 1280×720 with desktop white near 100 nits. For SSH transfer use a networked
test session with a forwarded SSH port. Leave the pattern fullscreen
and disconnect other controllers. Run the following on the host with
CUDA, 10-bit NVENC and FFmpeg available.

```sh
VVV_BENCH_SCANOUT="$PWD/.local/sessions/hdr/streamer.sock" \
    cargo test --locked --release -p vvv-vnc live_linux_hdr_hevc -- --ignored --nocapture
```

The test requests HDR and checks decoded limited-range luma in every
HEVC strip for both 4:4:4 and 4:2:0. With Plasma 6.8.3 and a GB10 host,
the measured codes were `64, 448, 508, 590, 655`. GNOME 51.2 at 49%
gave `64, 448, 507, 590, 655`. The expected values account for mapping
the 203-nit HDR reference to the 100-nit desktop setting. This checks
luminance through encode and decode. Physical display calibration
remains unverified.
