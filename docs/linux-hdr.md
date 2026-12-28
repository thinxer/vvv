# Linux guest HDR prototype

The host automatically offers HDR on Linux GPU scanout. A guest with
the patched virtio-gpu driver can use a virtual HDR10 monitor. The
desktop chooses SDR or HDR. The host imports the guest image into
CUDA and sends BT.2020 PQ to NVENC for HDR viewers.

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

The KDE and Debian profiles install one [display helper](../examples/common/vvv-output-scale)
and start it in the desktop session. It selects Plasma or GNOME from
`XDG_CURRENT_DESKTOP`. It watches DRM hotplug events for EDID changes
and reads viewer requests from `/dev/virtio-ports/org.vvv.display.0`.
Apple High Performance can request SDR or HDR, and RDP requests SDR.
Only the controlling viewer sets the preference. A pending negotiation
or disconnect leaves the current range alone. Range switches keep the
same EDID and require no hotplug. Without the port, EDID scaling still works.
The helper manages a single connected virtual output. It pauses when
another output appears so that a modeset cannot remove other monitors.

Rebuild the supervisor, bridge, GPU worker and all streamers together,
including the mux. Restart the guest with the updated initramfs. The
display port is independent of the clipboard agent and its portal grants.

## Arch GNOME

Custom Arch images need the patched kernel and modules for HDR.
Install the same three files as the bundled profiles. From
[`examples/common`](../examples/common), run these commands as root
inside the guest before starting the desktop session.

```sh
install -Dm755 vvv-output-scale /usr/local/bin/vvv-output-scale
install -Dm644 vvv-output-scale.desktop /etc/xdg/autostart/vvv-output-scale.desktop
install -Dm644 70-vvv-display.rules /etc/udev/rules.d/70-vvv-display.rules
```

The udev rule grants the active desktop user access to the display port.
GNOME requires Python 3 with D-Bus bindings. The helper uses Mutter's
temporary `ApplyMonitorsConfig` method and preserves manual HDR across
resizes when the viewer has no preference.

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

## Desktop white

Each Linux session reports its own nominal SDR white to the bridge.
The standalone streamer, mux and previews use the same value. Missing
or expired reports preserve the native signal. No SSH pipe or extra
streamer option is needed.

- Plasma reports `sdr-brightness` from `kscreen-doctor -j` while HDR is
  active. The helper leaves that setting and the brightness slider alone.
- GNOME needs a version of `wayland-info` that shows `tf_named: st2084_pq`
  and `luminances` with a reference value. The helper divides this
  reference by the user's brightness fraction. It uses the active
  virtual output's Backlight value, falling back to the per-mode
  [Luminance percentage](https://github.com/GNOME/mutter/blob/gnome-48/data/dbus-interfaces/org.gnome.Mutter.DisplayConfig.xml)
  on older Mutter. These percentages alone cannot establish a nit value.
  The Debian 13 template used for testing lacked the utility. It could
  still switch ranges and preserved native PQ until the utility was present.

The helper requires two matching samples. GNOME samples only within
eight seconds of input. An idle or SDR interval interrupts sampling and
retains the confirmed nominal white for that output. This lets the first
PQ frame after a range switch use the same calibration, even without
fresh input. SDR frames never carry the calibration. Losing the virtual
output or reopening the port clears it.

Idle dimming and manual brightness adjustments remain visible.
For example, a 203-nit desktop at 49% brightness reports a rounded
reference of 99 nits. Its calibrated white is about 49 nits. The
[display protocol](bridge.md) expires stale reports after 12 seconds
and refreshes a static HDR frame when calibration changes.

CUDA uses the existing scanout pass and a 1,024-entry lookup table.
It decodes PQ, multiplies linear RGB by `100 / nominal_nits` and
encodes PQ. Unknown or 100-nit white bypasses the lookup. SDR is
unaffected. This linear gain also scales highlights. A 1,000-nit
highlight becomes about 493 nits for a 203-nit reference. Physical
display brightness still depends on the viewer.

Run `python3 examples/common/test_output_scale.py` to check both
desktop backends, EDID parsing, idle behavior and port handling.
Run `cargo test --locked --release -p cuda-scanout linux_white_scales_in_linear_light -- --ignored`
to check the GPU conversion.

On an isolated, unlocked desktop with white reporting and no other
controller, the following test moves the pointer, enters SDR for ten
seconds and checks the very first HDR frame after switching back without
input. It leaves the guest in HDR.

```sh
VVV_BENCH_SCANOUT="$PWD/.local/sessions/arch-gnome/streamer.sock" \
    cargo test --locked --release -p vvv-bridge-client --lib live_linux_hdr_white_after_idle_sdr -- --ignored --nocapture
```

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
- **Viewer preference.** The [bridge](bridge.md) sends the controlling
  viewer's range over a named virtio-console port. The desktop helper
  uses `kscreen-doctor` or Mutter's DisplayConfig API. Only the committed
  KMS state determines pixel decoding.
- **GPU processing.** A color change on the same allocation gets a new
  bridge buffer ID. CUDA samples the packed linear or optimal image,
  applies any white calibration and repacks the BT.2020 PQ channels for
  the mux and encoder. HEVC uses full-range BT.2020 non-constant luminance
  YCbCr. The prototype does not transport per-title mastering metadata
  or dynamic metadata.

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
Wayland session at 1280×720 and 100% brightness. Wake the desktop and
allow a few seconds for calibration. The test expects 100 nits after
calibration. For SSH transfer use a networked test session with a
forwarded SSH port. Leave the pattern fullscreen
and disconnect other controllers. Run the following on the host with
CUDA, 10-bit NVENC and FFmpeg available.

```sh
VVV_BENCH_SCANOUT="$PWD/.local/sessions/hdr/streamer.sock" \
    cargo test --locked --release -p vvv-vnc live_linux_hdr_hevc -- --ignored --nocapture
```

The test requests HDR and checks the HEVC color tags with ffprobe and
decoded full-range luma in every strip for both 4:4:4 and 4:2:0.
Mapping the 203-nit HDR reference to the 100-nit desktop setting gives
expected 10-bit PQ codes of `0, 449, 518, 615, 691`. This checks
luminance through encode and decode. Physical display calibration
remains unverified.
