# vvv-vmapple

This experimental Rust VMM boots an installed macOS guest on ARM64 Linux KVM.
It uses crosvm's `hypervisor`, `vm_memory`, `base` and `kvm_sys` libraries
with a VMApple board, Ambrosia and optional Apple paravirtual graphics.
Run it under the vvv supervisor for remote access or standalone for local measurements. No QEMU process is involved.

## Reproduce on GB10

Use trusted local images. The VMM and renderer run in the same host process.
The original disk and matching auxiliary storage are read-only inputs.
The serial socket can issue commands as guest root on the test installation.
Keep session directories, logs, and guest storage private.

The scripts use the primary vvv checkout's local Cargo home, toolchain and
crosvm repository. Set `CROSVM_SRC` to override the latter. The build exports
a clean copy of crosvm at `f4ef01fabd83f3c7ac8db34cace20d893a059347`
under `.cache/vmapple/`. If the primary checkout lacks this revision,
prepare a separate source repository in the workspace before building.

```sh
export CROSVM_SRC="$PWD/.cache/vmapple/crosvm-source"
git init -q "$CROSVM_SRC"
git -C "$CROSVM_SRC" fetch --depth 1 https://github.com/google/crosvm.git \
    f4ef01fabd83f3c7ac8db34cace20d893a059347
```

Run from the worktree root with access to KVM and NVIDIA Vulkan. The
workspace Podman build uses pinned Ambrosia, Reims and metal2vulkan sources
and patches in [tools/vmapple/pvg](../../tools/vmapple/pvg). The VMM links
Reims directly. Use the same Rust compiler for both builds (tested with
1.100.0). For a VMM-only rebuild, pass the existing artifacts directory
to `tools/vmapple/build-pvg`. Apple High Performance audio also requires
the workspace AAC library or `VVV_FDK_AAC_LIB`.

```sh
main=$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")
artifacts="$PWD/.cache/pvg"
tools/vmapple/build-pvg
tools/build-fdk-aac.sh
```

### Run a vvv session

Use the same shell and workspace Cargo toolchain. The following starts a
loopback-only session with development credentials. Keep these ports private.
The test RDP client connects with TLS, NLA off and no password.

```sh
export CARGO_HOME="$main/.local/cargo"
export PATH="$main/.local/rustup/toolchains/stable-$(uname -m)-unknown-linux-gnu/bin:$PATH"
cargo build --locked --release -p vvv -p vvv-net -p vvv-bridge -p vvv-vnc -p vvv-rdp
target/release/vvv up macos --vmapple "$artifacts" --gb10-clock \
    --disk "$main/.local/macos/mac.img" --aux "$main/.local/macos/nvram.bin" \
    --vnc-listen 127.0.0.1:6090 --media-port 6092 \
    --rdp-listen 127.0.0.1:3399 --dev-login -d
target/release/vvv status macos
```

* Apple Screen Sharing uses TCP 6090 with `user` / `pass`. High Performance
  mode also uses UDP 6092 and 6094. RDP uses TCP 3399. The second viewer
  can click **Take control** in the upper left.
* New sessions use [vvv-net](../../docs/networking.md) by default. To upgrade
  an older offline session, stop it, then run `target/release/vvv up macos --net -d`.
  `--no-net` keeps the NIC present with its link down. The standalone launcher
  stays offline unless given `--net-socket` with an Ethernet backend.
* The guest starts at 1920×1080 and initially offers 3840×2160. The primary
  viewer can request a new pixel size. The bridge forwards the request to
  the PVG display and waits for macOS to present the new mode. macOS chooses
  the logical point scale. A 320 × 220 mm virtual panel gives 2× scale at
  1984×1344 and 2752×2048 on this image. Smaller modes may use 1×.
  The last size stays active after disconnect.
  Startup waits for disk import and vCPU launch. Allow additional time
  for macOS login after the listeners come up. The session
  uses the transient user service `vvv-vmapple-macos.service`.
* Run `target/release/vvv reboot macos` to replace the VM and keep the
  streamers running. Use `target/release/vvv restart macos` to restart the
  whole service. Use `target/release/vvv stop macos` to stop it and
  `target/release/vvv up macos -d` to start again from the saved settings.
  Restart from the guest also respawns the VM with the streamers intact.
  Host stop and reboot can cut power to the guest. Shut down from the
  Apple menu first to let macOS flush its data.
* The first boot creates private, writable `disk` and `aux` files in
  `.local/vmapple/macos/`. Provisioning uses reflinks where available and
  otherwise needs time and space for sparse copies. Retain the source files
  unchanged. The launcher checks their paths, sizes and modification times.
  Flush and barrier requests synchronize writes to backing storage.
  Back up both files together with `sources.json` while stopped.
  **`vvv rm` retains this directory.** Reusing the same session name and
  sources reopens the saved state. Choose a fresh name for a clean import.
* The private directory `.local/sessions/macos/desktop` points to the current
  boot. Device diagnostics are in `.local/sessions/macos/logs/vm.log`.

After login, `tools/vmapple/remote-smoke` uses Podman to decode four Apple
HEVC strips and the RDP AVC420 stream. On the idle test image with a serial
shell, use `tools/vmapple/remote-smoke --input` to open a temporary AppKit
window. It checks 19 events including left, secondary and middle clicks
and keyboard input from both clients, plus two-finger zoom and scrolling
from Apple Screen Sharing. Run without other viewers. Set `VVV_SMOKE_DUMP=1` to save private
captures. The ARM FreeRDP 3.15 display buffer can show horizontally shifted
alternate rows at 4K. The check also decodes the H.264 payload with PyAV.

Run `tools/vmapple/remote-smoke --resize` without other viewers to test
two live mode changes. The Apple client switches from 2752×2048 to
1984×1344 on one connection. RDP switches from 1024×768 to 864×1024 on
another. This leaves the guest in portrait orientation. Only the
controlling viewer can resize the guest. Enable dynamic resolution in
the client, since local scaling alone sends no new display mode.

To verify a particular Retina mode on the running session, first request it
from the low-bandwidth Apple client and check the decoded HEVC size. Then
measure local motion at that same resolution with no viewer connected.

```sh
tools/vmapple/remote-smoke --size 2752x2048
tools/vmapple/bench .local/sessions/macos/desktop --size 2752x2048 --rounds 3
```

The VMM uses a 256-byte row alignment for Reims. It renders only the active
width and exports the padded stride to DMA-BUF consumers. The local and SHM
readers receive tightly packed pixels.

A supervised macOS guest starts at 30 Hz. The controlling viewer selects
the refresh rate with its layout (60 Hz by default, up to 120 Hz). When
the last viewer leaves, the display keeps its size and returns to 30 Hz.
The VNC and RDP listeners can remain running. A reader on the local
`display.sock` temporarily selects the standalone rate (144 Hz by
default) for local measurements. Closing it restores the remote or
unattended rate. These are guest display rates. The network encoder may
send fewer frames depending on content and bandwidth.

### Pointer and touch input

VMApple corrects Apple's reversed secondary and middle button mapping on
both the absolute tablet and the relative mouse. The controlling Apple
Screen Sharing viewer can send simultaneous contacts in HID report 9.
For these reports, two fingers moving vertically generate wheel events.
Spreading or pinching two fingers sends Command-= or Command-minus to
the focused app. Zoom works in apps that bind those shortcuts. It pauses
while a keyboard key is held. Lifting a finger ends the gesture.

The input path preserves the ordinary mouse and scroll events sent by
the client. It does not expose raw touches to AppKit, translate rotation
or three-finger gestures, or enable RDP multitouch. On the tested guest,
adding multitouch axes to the virtio tablet still produced a pointer HID
descriptor. A USB digitizer prototype attached to AppleMultitouchHIDService
but failed device property negotiation and produced no AppKit gestures.

### GB10 clock compatibility

The example enables `--gb10-clock` for the tested Darwin 27.2 installation.
This experimental option defaults off. On this 1 GHz KVM timer, Swift tasks
using [24 MHz deadlines](https://github.com/swiftlang/swift/blob/main/stdlib/public/Concurrency/DispatchGlobalExecutor.cpp#L256-L289)
can repeatedly wake early and keep background services busy.

The VMM checks resident guest RAM at 18, 30, 60 and 120 seconds after
startup. It changes two instructions in memory only on a match for the
known Swift page SHA-256 and instruction pair. Check `logs/vm.log` for
`Swift clock: using 1 GHz task deadlines`. No service is suspended.
With audio enabled, Ambrosia also matches a specific kernel instruction
sequence and lowers the guest-wide [minimum real-time quantum](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/sched_rt.c#L93-L105)
to 1,200 ticks for CoreAudio. Neither change edits the source image.
An OS update, late load or reloaded page can defeat the workaround.
To disable it on a saved session set `gb10_clock = false` in the stopped
session's `session.conf` and start it again.

### Audio and text clipboard

New sessions enable 48 kHz stereo playback. Set `audio = true` on older
stopped sessions to enable it. There is no microphone device.
The optional clipboard uses a separate virtio-console port and a user
LaunchAgent. Install it only with trusted viewers. It shares UTF-8 text
in both directions. These commands require a logged-in GUI and the
test image's private root serial shell.

```sh
tools/vmapple/install-clipboard .local/sessions/macos/desktop
# To uninstall later
tools/vmapple/install-clipboard --remove .local/sessions/macos/desktop
```

### GB10 desktop scheduling

After login on the 20-core GB10 test host, run `tools/vmapple/gb10` to
restrict the running macos session's first eight vCPU threads and existing
graphics workers to the ten 3.9 GHz cores. The remaining vCPUs can still
use all cores. Use this on the default, unrestricted session.
`tools/vmapple/gb10 --restore` allows all 20 cores again. These changes
last until the VM exits and make no system-wide scheduler changes.

### Run standalone

```sh
tools/vmapple/desktop --pvg "$artifacts" \
    --disk "$main/.local/macos/mac.img" --aux "$main/.local/macos/nvram.bin"
```

Standalone writes go to temporary sparse files and disappear on exit.
The foreground process prints a new session directory. Stop it with Ctrl-C.
Defaults are 16 vCPUs, 8 GiB RAM and a 3840×2160 mode advertised at 144 Hz.
The firmware starts at 1920×1080. After automatic login on the test image,
use a second terminal in this worktree. Set `session` to the printed directory.
Use one display reader at a time.

```sh
tools/vmapple/screen "$session" --png "$session/desktop.png"
tools/vmapple/bench "$session" --rounds 10
tools/vmapple/bench "$session" --rounds 1 --background
```

The PNG command needs ffmpeg. For a live local preview on a graphical host
with ffplay, match both sizes below to the active mode. The player clock is
independent of the performance counters.

```sh
tools/vmapple/screen "$session" --size 3840x2160 | ffplay -v error -f rawvideo \
    -pixel_format bgra -video_size 3840x2160 -framerate 60 -i -
```

### Measurement

The benchmark requires an idle shell on the test image's serial console and
a logged-in GUI session. It checks Finder, Dock and WindowServer and submits
a Metal blit to the Apple Paravirtual device. The blit must finish with status
4 and return eight bytes of 0x5a. A guest AppKit application then moves a
680×490 point teal window for 20 seconds per round. By default it takes
focus. With `--background` the app orders its window in front and leaves
focus with the previous app, as in the original QEMU workload.

In each middle 18-second interval the client receives full frames from the
display socket. It locates a solid teal area on two scanlines and measures
the left and upper edges to pixel precision. A frame counts as motion only
when that position changes. Each round must reach 1,080 changed frames.
The JSON results separate completed GPU frames, received frames and movement.
Gaps and slowest seconds use host monotonic time at the client. A round
average of 60 FPS can still include gaps longer than 16.67 ms.

### GB10 measurements

The 16-vCPU, 8 GiB run used a warm renderer cache and one local reader.
System Settings and Activity Monitor stayed open on the 3840×2160 desktop.
The moving app took focus. All ten rounds passed.

| Stage | Frames in 180 seconds | Mean FPS |
| --- | ---: | ---: |
| GPU completion | 14,673 | 81.52 |
| Full frames received | 13,136 | 72.98 |
| Changed window position | 13,112 | 72.84 |

The slowest round averaged 72.11 visibly moving FPS. The slowest measured
one-second bin had 62 such frames. The worst round's p95 gap was 23.79 ms
and the longest gap was 78.65 ms. This run establishes local throughput for
one desktop workload. It does not establish even frame pacing.

In a separate round on that boot, leaving System Settings focused while the
teal window moved in front produced **22.11 FPS**. Focus and the visible
windows matter. Keep the foreground and background measurements separate
when comparing with other VMMs. The original QEMU benchmark counted console
updates with a different set of visible windows.

### Data path

* Ambrosia reads disk metadata through BDIF. XNU boots up to 16 virtual CPUs
  using forwarded PSCI CPU_ON calls and inherited pointer authentication keys.
  Apple virtio-blk devices use MSI-X, split queues and indirect descriptors.
  A modern virtio-net device uses one RX and one TX queue with MSI-X.
  With networking enabled, it exchanges Ethernet frames with vvv-net over
  a private datagram socket. The backend supplies the MAC and MTU.
  Transmission uses a bounded queue so network congestion cannot block MMIO.
* The Rust host maps the crosvm RAM region and its shared file into Reims
  for the Apple GPU and IOSurface devices. The existing patches implement
  16 KiB guest pages, surface reuse, filtered buffer refreshes and a larger
  4K resource cache. Metal commands go through metal2vulkan to NVIDIA Vulkan.
* A display worker waits for GPU completion before publishing mapped BGRA
  targets. It allocates additional targets while readers hold frames.
  A slow receiver skips older frames.
* For remote access the VMM copies each selected frame once on the CPU
  into a ring of four coherent Vulkan DMA-BUFs. It passes descriptors to
  vvv-bridge over `scanout.sock`. The existing VNC and RDP streamers use
  CUDA and NVENC. Each present carries a pipe descriptor. The VMM can
  reuse a slot only when the bridge and all consumers have released it.
  When all four are busy, the sender waits for a release and retries
  the newest frame. The renderer can keep producing frames.
* The bridge sends evdev reports to a USB HID keyboard on an emulated
  xHCI controller, a virtio tablet and a relative virtio mouse.
* Each `display.sock` frame begins with ASCII
  `BGRA width height sequence monotonic_ns\n` and carries exactly
  `width * height * 4` bytes. The sequence increases on completed frames.
  `frames.log` records completion time, sequence, width, height and the
  sampled guest presentation counter. `uart.sock` accepts console input.
  Standalone console output and diagnostics go to `serial.log` and `host.log`.

### Limits

Private disk growth is limited by image capacity and free host space.
Back-end I/O errors are returned to the guest. A raw auxiliary disk must be 32 MiB. For Virtualization.framework
storage, the guest sees the 32 MiB payload following its 16 KiB header.
The S8000 AES device supports boot-time ECB and CBC with synthetic VM slots.
An encrypted test keychain survived reboot and returned its synthetic
password after unlocking. AppleVPKeyStore still logs failures. This does
not verify login keychain prompts, iCloud Keychain or FileVault.
The translator reports reduced precision for some blended color outputs.
macOS may show Keyboard Setup Assistant.

## Tests

```sh
tools/vmapple/build
tools/vmapple/build test --locked
tools/vmapple/build fmt --check
tools/vmapple/build clippy --locked --all-targets --no-deps -- -D warnings
python3 -m unittest discover -s tools/vmapple
tools/vmapple/build test --locked -- --ignored
tools/vmapple/smoke --pvg "$artifacts" \
    --disk "$main/.local/macos/mac.img" --aux "$main/.local/macos/nvram.bin"
```

The ignored test needs ARM64 KVM and verifies secondary CPU startup with
a synthetic guest. The single-vCPU storage smoke test checks Darwin startup,
PCI discovery, both disk roles, root hash verification and the launchd Data
mount. The non-graphics binary also accepts `--until darwin`, `root-probe`,
`root-mounted` or `userspace` with verbose serial boot enabled.


On an isolated test session with the clipboard agent installed, user `xnu`
(UID 501) logged in and no viewers, the following checks exercise the
bridge. The first plays a guest sound while retaining a frame for more
than a full ring rotation. The second replaces the guest clipboard.

```sh
python3 tools/vmapple/check_playback.py .local/sessions/macprobe
python3 tools/vmapple/check_clipboard.py .local/sessions/macprobe
```

To check basic Keychain persistence, run the following in Terminal as the
logged-in user of an isolated test VM. Use only synthetic values. Save the
printed path for the second step.

```sh
k="$HOME/Library/Keychains/vvv-probe-$(uuidgen).keychain-db"
security create-keychain -p test-only "$k" &&
    security unlock-keychain -p test-only "$k" &&
    security add-generic-password -a vvv-test -s org.vvv.macprobe \
        -w vvv-synthetic -T /usr/bin/security "$k" &&
    printf '%s\n' "$k"
```

Restart macOS from the Apple menu. In a new Terminal, set `k` to the printed
path and run the following. The last step removes only the synthetic keychain.

```sh
security unlock-keychain -p test-only "${k:?set the synthetic keychain path}" &&
    security find-generic-password -a vvv-test -s org.vvv.macprobe -w "$k" |
        grep -qx vvv-synthetic &&
    security delete-keychain "$k"
```
