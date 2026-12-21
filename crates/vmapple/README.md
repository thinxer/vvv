# crosvm-vmapple

This experimental pure-Rust VMM boots an installed macOS guest on ARM64 Linux KVM.
It uses crosvm's unmodified `devices`, `resources`, `vm_control`, `vmm_vhost`,
`hypervisor`, `vm_memory`, `base` and `kvm_sys` libraries (`Bus`, `PciRoot`,
`VirtioPciDevice`, `VhostUserFrontend`, and `virtio::input`) with an Ambrosia /
VMApple board, forwarding Apple paravirtual graphics (`0x3020_0000..0x3022_0000`)
over `pvg.sock` to the standalone `vvv-pvg` daemon (Reims + `metal2vulkan`).
Run it under the vvv supervisor for remote access or standalone for local measurements. No QEMU process is involved.

See [VMApple architecture](../../docs/vmapple-architecture.md) for device
ownership and the Linux comparison. The [workaround inventory](../../docs/vmapple-workarounds.md)
covers boot patches, optional timing changes and checks after a guest update.

## Reproduce on GB10

Use trusted local images. `crosvm-vmapple` runs pure Rust without linking Reims
or Vulkan; the standalone `vvv-pvg` daemon runs Reims + `metal2vulkan` in an
isolated worker process connected over `pvg.sock`.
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
and patches in [tools/vmapple/pvg](../../tools/vmapple/pvg). `tools/vmapple/build-pvg`
builds pure-Rust `crosvm-vmapple` and links Reims solely into the standalone
`vvv-pvg` daemon. Use the same Rust compiler for both builds (tested with
1.100.0). For a binary-only rebuild, pass the existing artifacts directory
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
tools/vmapple/prepare .local/guests/macos --pvg "$artifacts" \
    --disk "$main/.local/macos/mac.img" --aux "$main/.local/macos/nvram.bin" \
    --gb10-clock
target/release/vvv up macos --vmapple .local/guests/macos \
    --vnc-listen 127.0.0.1:6090 --media-port 6092 \
    --rdp-listen 127.0.0.1:3399 --dev-login -d
target/release/vvv status macos
```

* Apple Screen Sharing uses TCP 6090 with `user` / `pass`. High Performance
  mode also uses UDP 6092 and 6094. RDP uses TCP 3399. The second viewer
  can click **Take control** in the upper left.
* New sessions use [vvv-net](../../docs/networking.md) over `vhost-user-net`
  by default. To upgrade an older offline session, stop it, then run
  `target/release/vvv up macos --net -d`. `--no-net` keeps an offline virtio
  NIC present with its link down. The standalone launcher stays offline unless
  given `--net-socket` with a `vhost-user-net` backend.
* For a stopped session, `target/release/vvv up macos --hugepages -d` requests
  host transparent huge pages. Rebuild both `vvv` and `crosvm-vmapple` before
  using this option. The standalone VMM also accepts `--hugepages`. Only
  the RAM mapping gets the hint. The VMM aligns its host address and
  moves its memfd offset from `0x110000` to `0x200000`, leaving a sparse
  960 KiB gap outside the guest address space. Firmware, configuration and
  RAM keep their guest addresses. See [host policy and coverage](../../docs/guest-bugs-and-tuning.md#transparent-huge-pages-for-guest-ram).
* The guest starts at 1920×1080 and initially offers 3840×2160. The primary
  viewer can request a new pixel size. The bridge forwards the request to
  the PVG display and waits for macOS to present the new mode. macOS chooses
  the logical point scale. A 320 × 220 mm virtual panel gives 2× scale at
  1984×1344 and 2752×2048 on this image. Smaller modes may use 1×.
  The last size stays active after disconnect.
  Startup waits for disk import and vCPU launch. Allow additional time
  for macOS login after the listeners come up. Detached sessions use the
  standard `vvv@<session>.service` user template.
* Run `target/release/vvv reboot macos` to replace the VM and keep the
  streamers running. Use `target/release/vvv restart macos` to restart the
  whole service. Use `target/release/vvv stop macos` to stop it and
  `target/release/vvv up macos -d` to start again from the saved settings.
  Restart from the guest also respawns the VM with the streamers intact.
  Host stop and reboot can cut power to the guest. Shut down from the
  Apple menu first to let macOS flush its data.
* `tools/vmapple/prepare` creates a self-contained guest directory containing
  private, writable `disk` and `aux` files, `ambrosia.bin`, `config.cpio` and
  `guest.json`. Provisioning uses reflinks where available and otherwise needs
  time and space for sparse copies. Retain the source files unchanged.
  Flush and barrier requests synchronize writes to backing storage.
  Back up the prepared guest directory while the session is stopped.
  `vvv rm macos` removes the session runtime directory (`.local/sessions/macos`)
  while keeping the external prepared guest directory intact.
* Guest serial console output and device diagnostics are in
  `.local/sessions/macos/logs/vm.log` (`vvv console macos`).

After login, `tools/vmapple/remote-smoke` uses Podman to decode four Apple
HEVC strips and the RDP AVC420 stream. On the idle test image with a serial
shell, use `tools/vmapple/remote-smoke --input` to open a temporary AppKit
window. It checks 16 events including left, secondary and middle clicks
and keyboard input from both clients. Run without other viewers. Set `VVV_SMOKE_DUMP=1` to save private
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
tools/vmapple/bench .local/sessions/macos --size 2752x2048 --rounds 3
```

The VMM uses a 256-byte row alignment for Reims. It renders only the active
width and exports the padded stride to DMA-BUF consumers. Reims omits row
padding in both the local bitmap and the read-only SHM lease.

A supervised macOS guest starts at 30 Hz. The controlling viewer selects
the refresh rate with its layout (60 Hz by default, up to 120 Hz). When
the last viewer leaves, the display keeps its size and returns to 30 Hz.
The VNC and RDP listeners can remain running. A reader on the local
`display.sock` temporarily selects the standalone rate (144 Hz by
default) for local measurements. Closing it restores the remote or
unattended rate. These are guest display rates. The network encoder may
send fewer frames depending on content and bandwidth.

### Pointer input

`crosvm-vmapple` corrects `AppleVirtIOInput`'s swapped secondary and middle
button mapping on both the absolute tablet (`mouse.sock`) and the relative
mouse (`mouse-rel.sock`), preserving standard mouse and wheel events from
`vvv-bridge` without guest-specific bridge code.

### Experimental multitouch

The optional USB touchscreen sends up to 11 contacts from `touch.sock`
to a single PVG display. The keyboard and both pointer devices remain
available. On macOS 27.3 (26C62) a tap opened menus and a two-finger
spread over the Screen Sharing protocol zoomed an image in Preview.

With `--touchscreen`, the VMM asks `vvv-pvg` to give the single Reims
panel a fixed UUID across mode changes and boots. Rebuild both binaries
with `tools/vmapple/build-pvg` using the updated Reims patch. An older
worker ignores the new flag and macOS can assign a new UUID on resize.

WindowServer reads `displayUUID` when the digitizer appears. Each boot
creates a new HID service, so the guest helper still runs once per boot.
It asks macOS to re-enumerate only the USB touchscreen, assigns the
panel's UUID to the new HID event service and exits. WindowServer and
the desktop session stay running.

1. Copy [org.vvv.touch.plist](../../tools/vmapple/org.vvv.touch.plist) into
   the test guest. Install it from its directory in macOS Terminal, then
   shut down the guest. This optional root LaunchDaemon runs once per
   boot and enables touch at the login screen. For a one-time test,
   skip installation and run the manual command below after signing in.

   ```sh
   plutil -lint org.vvv.touch.plist
   sudo install -o root -g wheel -m 644 org.vvv.touch.plist /Library/LaunchDaemons/
   ```

2. Start the guest from the host with the rebuilt supervisor and VMM.
   For standalone boots use `--input-dir DIR --touchscreen`.

   ```sh
   VVV_VMAPPLE_TOUCH=1 target/release/vvv up macos --vmapple .local/guests/macos
   ```

3. In the guest, check for a display UUID on the touchscreen and read
   the screen's touch capabilities.

   ```sh
   ioreg -lw0 | grep -Eo '"(IOMFBUUID|displayUUID)" *= *"[^"]+"' | sort -u
   osascript -l JavaScript -e 'ObjC.import("AppKit"); $.NSScreen.mainScreen.touchCapabilities'
   ```

   Expect matching UUIDs and a capability of `1` on macOS 27.3. Try a tap
   on the Apple menu and a two-finger spread in Preview. After changing
   the guest resolution, repeat these checks without rerunning the helper.

The timing of service registration can vary. If the capability stays
at `0`, retry the installed helper in the guest with
`sudo launchctl kickstart system/org.vvv.touch`. To bind once without
installing the LaunchDaemon, run this as the signed-in user from the
directory containing the reviewed plist in the guest. On macOS 27.3
(26C62), the USB reset and UUID assignment both worked without root.
The reset briefly disconnects the virtual touchscreen.

```sh
/usr/bin/osascript -l JavaScript -e "$(plutil -extract ProgramArguments.4 raw -o - org.vvv.touch.plist)"
```

To remove the helper, delete `/Library/LaunchDaemons/org.vvv.touch.plist`
in the guest and shut it down. Omit `VVV_VMAPPLE_TOUCH` on the next start.

### VideoToolbox acceleration

PVG-backed macOS guests get the VideoToolbox device by default. This
includes `vvv up` sessions and standalone boots with `--pvg-socket`.
If an older `vvv-pvg` worker only supports graphics, the VMM logs a
warning and boots without the video device. Rebuild both binaries with
`tools/vmapple/build-pvg` to enable acceleration.

To disable the device for a session, start the stopped guest with

```sh
VVV_VMAPPLE_VIDEO=0 target/release/vvv up macos --vmapple .local/guests/macos
```

The supervisor forwards the setting to detached sessions. It does
not affect viewer stream encoding.

The device exposes the Reims VideoToolbox backend. Use it with trusted
guests. On GB10 it uses NVDEC for decoding and NVENC for encoding.
Driver capabilities and application choices determine which streams use
hardware. Software decoding remains possible. Hardware decoding
alone did not resolve the Safari timeline jumps observed on macOS 27.2.

#### Hardware encoding

Applications can request a hardware compression session for H.264 or HEVC
with the default PVG worker. To verify both codecs, copy
[`check-encode.c`](../../tools/vmapple/check-encode.c) into an isolated
macOS test guest with Command Line Tools. Compile and run it there.

```sh
xcrun clang -Wall -O2 check-encode.c -framework VideoToolbox -framework CoreVideo \
    -framework CoreMedia -framework CoreFoundation -o check-encode
./check-encode
```

The probe requires hardware, checks the selected encoder, and submits
60 textured 1080p NV12 IOSurfaces per codec. It decodes each sample and
checks the timestamp and position of a moving stripe. Expect 60 encoded
and 60 verified for each codec. In the host session's `logs/gpu.log`,
look for `NVIDIA encoder closed: 60 frames encoded, 0 failed` twice.
This passed on an isolated macOS 27.2 guest on GB10.

#### Hardware decoding

To check capabilities in the guest, copy
[`check-videotoolbox.js`](../../tools/vmapple/check-videotoolbox.js) there
and run it with `osascript -l JavaScript check-videotoolbox.js`. The probe
registers the supplemental VP9 decoder for its own process. Pass absolute
paths to short SDR clips to also require a hardware session for each format
and read up to 120 frames through AVFoundation.

```sh
osascript -l JavaScript check-videotoolbox.js "$PWD/avc.mp4" "$PWD/av1.mp4"
```

Check `grep videotoolbox: .local/sessions/macos/logs/gpu.log` on the host.
The hardware-only probe opens a session without submitting frames. The
separate AVAssetReader pass should produce a decoder close entry with a
positive frame count, zero failures and matching output count. For browser
tests, close the tab to flush the session statistics. Chrome also reports
`VideoToolboxVideoDecoder` in `chrome://media-internals` when selected.

### GB10 clock compatibility

For a private **26B123** VMApple guest with a 1 GHz counter, try
`--mach-24mhz` in place of `--gb10-clock` in the preparation example. Use a
new guest directory. Ambrosia checks the exact unpacked kernel collection
before translating the guest's Mach reads and deadlines in memory. Stock
Linux KVM and the hardware counter stay at 1 GHz. The Swift and scheduler
workarounds below remain off. See [setup, measurements and limitations](../../docs/vmapple-timebase.md).
An updated guest with a different collection will fail to boot in this
mode. Keep the original installation available.

The `tools/vmapple/prepare` example enables `--gb10-clock` for the tested Darwin 27.2 installation.
This experimental option defaults off. On this 1 GHz KVM timer, Swift tasks
using [24 MHz deadlines](https://github.com/swiftlang/swift/blob/main/stdlib/public/Concurrency/DispatchGlobalExecutor.cpp#L256-L289)
can repeatedly wake early and keep background services busy.

The VMM checks resident guest RAM at 18, 30, 60 and 120 seconds after
startup. It changes two instructions in memory only on a match for the
known Swift page SHA-256 and instruction pair. Check `logs/vm.log` for
`Swift clock: using 1 GHz task deadlines`. No service is suspended.
`tools/vmapple/prepare --gb10-clock` also embeds an Ambrosia kernel patch matching a specific instruction
sequence to lower the guest-wide [minimum real-time quantum](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/sched_rt.c#L93-L105)
to 1,200 ticks for CoreAudio. Neither change edits the source image.
An OS update, late load or reloaded page can defeat the workaround.

### Audio and text clipboard

New sessions enable 48 kHz stereo playback. Set `audio = true` on older
stopped sessions to enable it. There is no microphone device.
The optional clipboard uses a separate virtio-console port and a user
LaunchAgent. Install it only with trusted viewers. It shares UTF-8 text
in both directions. These commands require a logged-in GUI and the
test image's private root serial shell.

```sh
tools/vmapple/install-clipboard .local/sessions/macos
# To uninstall later
tools/vmapple/install-clipboard --remove .local/sessions/macos
```

### GB10 desktop scheduling

After login on the 20-core GB10 test host, run `tools/vmapple/gb10` to
restrict the running macos session's first eight vCPU threads and existing
graphics workers to the ten 3.9 GHz cores. The remaining vCPUs can still
use all cores. Use this on the default, unrestricted session.
`tools/vmapple/gb10 --restore` allows all 20 cores again. These changes
last until the VM exits and make no system-wide scheduler changes.

### Streaming from a C1 worker

Reims remains the default. Both Reims and C1 need the same
[bridge protocol v2](../../docs/bridge.md) as the bridge and streamers.
The experimental C1 worker is available separately on `codex/pvg-arch`.
Revision `d57f988` implements v2. Build it in that checkout with
`tools/vmapple/pvg/rt build`. Set `VVV_PVG_BIN` to the absolute path of
`crates/pvg/target/release/vvv-pvg-c1` when starting a stopped session
from this checkout. Keep this checkout's v2 bridge and streamers.

The streamer requests a video layout through the bridge. C1 reads the
guest's RGBA16Float surface on the GPU and lends the finished SDR planes
through a read-only file descriptor. Guest RAM stays inside the worker.
The encoder copies the planes into its pitched NVENC inputs. The capture
log reports the received format when it changes.

| Full-size SDR stream | Lease format | Matrix and range |
| --- | --- | --- |
| Apple HEVC 4:4:4 | `Yuv444` | BT.709 full |
| Apple HEVC 4:2:0 | `Nv12` | BT.709 full |
| RDP AVC420 | `Nv12Avc` | BT.601 limited |

The initial lease can be `Bgra` while the request propagates. A scaled
view, viewer badge, bitmap reader, or a second reader requesting different
planes selects BGRA. The remaining video client can resume its preferred
layout after the other reader disconnects. HDR and AVC444 use their existing
conversion paths. Set `VVV_C1_BGRA=1` on a streamer to force BGRA leases.
Grid and Observe previews accept every native layout without changing
the format requested by other viewers.

To check a live preview, point `VVV_BENCH_SCANOUT` at the guest's
`streamer.sock`. The replay test browses away and back without joining a
seat. The format test adds a viewer and cycles through all four layouts.
Run that test on a desktop with frame updates and no other viewers.

```sh
export VVV_BENCH_SCANOUT="$PWD/.local/sessions/macos/streamer.sock"
cargo test --locked --release -p vvv-mux --lib live_c1_preview_replays -- --ignored --nocapture
cargo test --locked --release -p vvv-mux --lib live_c1_preview_never_votes -- --ignored --nocapture
```

For a local comparison, leave one reader on a C1 guest with NVENC available.
The following commands each start their own reader, so disconnect other
viewers first. Match `--size` to the current mode.

```sh
tools/vmapple/bench "$session" --bridge --guest-shell "$session/dev-ssh/run" --size 3840x2160
tools/vmapple/pvg/bench-video "$session" --guest-shell "$session/dev-ssh/run" --size 3840x2160
```

The first command measures visible window motion through BGRA leases.
The second alternates BGRA and native input for HEVC and checks the
received format on every scored frame. Add `--chroma 420` to test NV12.
Encoded FPS excludes network delivery and client playback.

### Local display capture & benchmark

For local headless frame capture or motion benchmarking without network
streamers, start a session with `--streamers none` (or disconnect viewers on an
existing session) and read directly from `<session_dir>/display.sock`:

```sh
session=.local/sessions/macos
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

The benchmark requires a logged-in GUI session. It uses the test image's
idle serial shell by default. Alternatively, pass `--guest-shell PATH` to
run each workload through an executable that takes one shell command as
its argument and returns the guest's output and exit status. Run it as
the logged-in desktop user.

For a guest producing BGRA leases, `--bridge` reads `streamer.sock`
without joining the input seat. It measures the relay overhead through
receipt of the frame descriptor. DMA-BUF sessions require the direct display reader.
Use `--surfaces` separately to time and verify Metal IOSurface blits.

```sh
tools/vmapple/bench "$session" --bridge --max-p95-ms 16.67
tools/vmapple/bench "$session" --surfaces --rounds 1
```

The benchmark checks Finder, Dock and WindowServer and submits
a Metal blit to the Apple Paravirtual device. The blit must finish with status
4 and return eight bytes of 0x5a. A guest AppKit application then moves a
680×490 point teal window for 20 seconds per round. By default it takes
focus. With `--background` the app orders its window in front and leaves
focus with the previous app, as in the original QEMU workload.

In each middle 18-second interval the client receives full frames from the
selected socket. It locates a solid teal area on two scanlines and measures
the left and upper edges to pixel precision. A frame counts as motion only
when that position changes. Each round must reach 1,080 changed frames.
The JSON results separate completed GPU frames, received frames and movement.
Gaps and slowest seconds use host monotonic time at the client. A round
average of 60 FPS can still include gaps longer than 16.67 ms.
With `--max-p95-ms`, each round must also meet the specified p95 gap
between visible changes, including the interval edges. The JSON reports
producer gaps and time from presentation to receipt separately. When the
supervisor's VM, worker and bridge processes are identifiable, their
combined CPU time is also reported per visible change.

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

### Local display and serial interfaces

Each `display.sock` frame begins with ASCII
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
