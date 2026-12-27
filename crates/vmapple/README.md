# crosvm-vmapple

This experimental pure-Rust VMM boots an installed macOS guest on ARM64 Linux KVM.
It uses crosvm's unmodified `devices`, `resources`, `vm_control`, `vmm_vhost`,
`hypervisor`, `vm_memory`, `base` and `kvm_sys` libraries (`Bus`, `PciRoot`,
`VirtioPciDevice`, `VhostUserFrontend`, and `virtio::input`) with an Ambrosia /
VMApple board, forwarding Apple paravirtual graphics (`0x3020_0000..0x3022_0000`)
over `pvg.sock` to the standalone `vvv-pvg` daemon ([C1](../pvg) and `metal2vulkan`).
Run it under the vvv supervisor for remote access or standalone for local measurements. No QEMU process is involved.

See [VMApple architecture](../../docs/vmapple-architecture.md) for device
ownership and the Linux comparison. The [workaround inventory](../../docs/vmapple-workarounds.md)
covers boot patches, optional timing changes and checks after a guest update.

## Reproduce on GB10

Target macOS 27.3 and newer for PVG testing. Use trusted local images.
The VMM talks to an isolated graphics worker over `pvg.sock`. Only the
worker links metal2vulkan.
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
[firmware build](../../tools/vmapple/pvg) uses workspace Podman and
is only needed to prepare or update a guest. `tools/vmapple/build-pvg`
builds the VMM and C1 from their locked sources and installs both
under `.cache/vmapple/`. Rebuild them together before the next launch
when upgrading a checkout with existing binaries. Apple High Performance audio also requires
the workspace AAC library or `VVV_FDK_AAC_LIB`.

```sh
main=$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")
artifacts="$PWD/.cache/pvg"
tools/vmapple/pvg/bootstrap
tools/vmapple/build-pvg
tools/build-fdk-aac.sh
```

### Run a vvv session

For an existing [prepared session](../pvg/README.md#use-c1-with-a-saved-session),
keep its firmware, configuration bundle and disks. A renderer upgrade
only requires rebuilding the host programs.

For a fresh 26C62 import on a 1 GHz host, set `base` to the offline
directory containing `disk`, `aux` and the original restore `config.cpio`.
The restore provides boot settings specific to the guest. Use
`--restore-bundle PATH` if that file lives elsewhere. An already prepared
guest has a merged configuration and can be launched directly.
Use the same shell and workspace Cargo toolchain. The following starts a
loopback-only session with development credentials. Keep these ports private.
The test RDP client connects with TLS, NLA off and no password.

```sh
export CARGO_HOME="$main/.local/cargo"
export PATH="$main/.local/rustup/toolchains/stable-$(uname -m)-unknown-linux-gnu/bin:$PATH"
cargo build --locked --release -p vvv -p vvv-net -p vvv-bridge -p vvv-vnc -p vvv-rdp
tools/vmapple/prepare .local/guests/macos --pvg "$artifacts" \
    --disk "$base/disk" --aux "$base/aux" \
    --mach-24mhz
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

A supervised macOS guest starts at 30 Hz. The controlling viewer selects
the refresh rate with its layout (60 Hz by default, up to 120 Hz). When
the last viewer leaves, the display keeps its size and returns to 30 Hz.
The VNC and RDP listeners can remain running. A reader on the local
`display.sock` temporarily selects the standalone rate (144 Hz by
default) for local measurements. Closing it restores the remote or
unattended rate. These are guest display rates. The network encoder may
send fewer frames depending on content and bandwidth.

### Pointer input

The virtio tablet (`mouse.sock`) handles absolute motion and buttons.
`crosvm-vmapple` corrects the secondary and middle button mapping used
by `AppleVirtIOInput`. One [USB mouse](src/usb_hid/mouse.rs) on
`mouse-rel.sock` handles relative motion, five buttons and both wheel axes.

The USB mouse exposes two HID interfaces. The first carries relative motion,
buttons and wheel clicks. The second carries high-resolution wheel and pan
reports. On macOS 27.3, separate report IDs on a single interface caused
AppKit to classify clicks as precise. Separate interfaces preserve both
scroll resolutions while sharing one USB device and controller.

Rebuild the supervisor, bridge and VMM together and restart the guest.
For standalone runs, start `vvv-bridge SESSION_DIR --vmapple`. The
supervisor passes this flag automatically. No guest helper is required.

To verify, look for two `crosvm-vmapple USB Mouse` HID event services
with the same location ID in `hidutil list`. In a foreground AppKit
window, check vertical and horizontal wheel clicks with
`hasPreciseScrollingDeltas` false. Continuous scrolling on either axis
should set the flag. A 15-point continuous sample and a single click have
the same numerical wheel distance, so test both. The wheel does not
convey native touch phases. macOS can accelerate and coalesce events.

On Darwin 27.2 the 6400-counts-per-inch descriptor delivered 15 one-point
samples in each vertical direction and eight horizontally in a warmed-up
AppKit test window. A synthetic 482-point drag and momentum sequence of
53 samples yielded 448 points at 60 Hz and 509 at 120 Hz. These measurements
cover input delivery at the default guest settings. Display and network
timing can also affect perceived smoothness.

### Experimental virtual trackpad

To try Apple's paravirtual HID service, rebuild `vvv`, `crosvm-vmapple`,
`vvv-bridge` and `vvv-vnc` (including the mux when using it). Start a
stopped session with the virtual trackpad enabled.

```sh
VVV_VMAPPLE_TRACKPAD=0 VVV_VMAPPLE_VIRTUAL_TRACKPAD=1 target/release/vvv up macos -d
```

For a standalone launch, set `VVV_VMAPPLE_VIRTUAL_TRACKPAD=1` for both
`vvv-bridge --vmapple` and `crosvm-vmapple --input-dir DIR`. The virtual
and USB trackpads are mutually exclusive. Both work alongside the optional
touchscreen. Changing devices requires a guest restart.

Check `hidutil list` for **Virtual Trackpad** on the guest. Apple Screen
Sharing supplies scroll phases and momentum, incremental pinch and rotation.
No extra guest software is required. Wheel clicks and unphased motion still
use the USB mouse. Leave both trackpad options off for mouse-only scrolling.

The [device notes and measurements](../../docs/vmapple-virtual-trackpad.md)
cover the tested macOS build, the effect of timing on drag distance and
the behavior of clients that synthesize momentum.

### Experimental USB trackpad

Set `VVV_VMAPPLE_TRACKPAD=1` (or use `--trackpad --input-dir DIR` when
launching the VMM directly). Rebuild the VMM, bridge and VNC streamer,
including the mux if using it. Restart the guest with the matching bridge.
The USB device emulates two fingers on an indirect trackpad. The guest
uses its own multitouch driver and settings, including natural scrolling.
It works independently of the direct touchscreen and its login agent.

Phased VNC scroll, pinch and rotation use `trackpad.sock`. macOS generates
momentum, so the bridge drops client momentum deltas. The USB mouse
continues to handle wheel clicks and unphased scrolling. Leave both trackpad
options off to send all scrolling, including client momentum, through the mouse.

On macOS 27.3 (26C62) verify `AppleMultitouchTrackpadHIDEventDriver` in
`ioreg` and check a foreground AppKit window for nonzero `phase` during
a drag, `momentumPhase` after a flick, and magnify and rotate events.
The pointer should stay still. Verify precision wheel events separately
with an unphased input. The reconstructed contacts have finite travel,
and gesture recognition and acceleration affect the delivered distances.
See [input details](../../docs/bridge.md#experimental-linux-trackpad).

For an application check, open a writable copy of a non-square PNG in
Preview. Keep the pointer over the image, turn the trackpad gesture about
70° and save. Verify the pixel width and height swap, then turn the other
way and check that the dimensions return to their original values. A slow
spread past 2× should continue zooming until the fingers stop moving.

### Experimental multitouch

The optional USB touchscreen sends up to 11 contacts from `touch.sock`
to a single PVG display. The keyboard and both pointer devices remain
available. On macOS 27.3 (26C62) a tap opened menus and a two-finger
spread over the Screen Sharing protocol zoomed an image in Preview.

With `--touchscreen`, the VMM asks `vvv-pvg` to give the single PVG
panel a fixed UUID across mode changes and boots. A single per-user
[LaunchAgent](../../tools/vmapple/org.vvv.touch.plist) enables touch
after graphical login. It runs without root and exits when done. Use
the keyboard or pointer at the login screen.

WindowServer reads `displayUUID` when the digitizer appears. If the
property arrives too late, the UUIDs can match while touch stays off.
The agent waits for the touchscreen and panel UUID, then checks AppKit
in a fresh process. Two zero readings one second apart trigger a reset
of just the USB touchscreen. The agent writes the panel UUID to the new
HID service, verifies touch again and retries up to twice. A working
touchscreen stays connected. With touch disabled, the agent exits
after waiting up to ten seconds for the device.

1. Enable touch when starting the guest from the host. For standalone
   boots use `--input-dir DIR --touchscreen`.

   ```sh
   VVV_VMAPPLE_TOUCH=1 target/release/vvv up macos --vmapple .local/guests/macos
   ```

2. Sign in and copy [org.vvv.touch.plist](../../tools/vmapple/org.vvv.touch.plist)
   into the guest. For an upgrade, first unload and remove the old jobs
   that are present. Only the old system daemon requires administrator
   access. Keep the new plist in a separate directory during this step.

   ```sh
   launchctl bootout "gui/$(id -u)/org.vvv.touch-check"
   rm ~/Library/LaunchAgents/org.vvv.touch-check.plist
   sudo launchctl bootout system/org.vvv.touch
   sudo rm /Library/LaunchDaemons/org.vvv.touch.plist
   ```

3. In macOS Terminal, install the new agent from its directory and
   load it for the current session. No reboot is required.

   ```sh
   plutil -lint org.vvv.touch.plist
   mkdir -p ~/Library/LaunchAgents
   install -m 644 org.vvv.touch.plist ~/Library/LaunchAgents/
   launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/org.vvv.touch.plist
   ```

   For a one-time check without installing anything, run the embedded
   program directly from the reviewed plist instead.

   ```sh
   /bin/sh -eu -c "$(plutil -extract ProgramArguments.3 raw -o - org.vvv.touch.plist)"
   ```

4. Check the touchscreen and display UUIDs and read AppKit's touch
   capabilities in the guest.

   ```sh
   ioreg -lw0 | grep -Eo '"(IOMFBUUID|displayUUID)" *= *"[^"]+"' | sort -u
   osascript -l JavaScript -e 'ObjC.import("AppKit"); $.NSScreen.mainScreen.touchCapabilities'
   ```

   Expect matching UUIDs and a capability of `1` on macOS 27.3. Try a tap
   on the Apple menu and a two-finger spread in Preview. After changing
   the guest resolution, repeat these checks without rerunning the agent.

Inspect the last exit code with `launchctl print "gui/$(id -u)/org.vvv.touch"`.
To retry manually, run `launchctl kickstart "gui/$(id -u)/org.vvv.touch"`.

To uninstall, run `launchctl bootout "gui/$(id -u)/org.vvv.touch"` and
remove `~/Library/LaunchAgents/org.vvv.touch.plist`. Omit `VVV_VMAPPLE_TOUCH`
on the next guest start to disable the virtual touchscreen.

### Video in the guest

C1 provides Metal graphics. The VMM no longer exposes the guest
VideoToolbox device or the `--videotoolbox` option. Remove any
`VVV_VMAPPLE_VIDEO` setting and explicit `VVV_PVG_BIN` overrides that
point to older binaries when upgrading. [Remote streaming](#streaming-from-a-c1-worker)
can still use the host's NVENC encoder.

### GB10 clock compatibility

The optional `--mach-24mhz` mode targets **macOS 27.3 build 26C62**
on a 1 GHz counter. Use a new guest directory. Ambrosia checks the exact
unpacked kernel collection before translating the guest's Mach reads and deadlines in memory. Stock
Linux KVM and the hardware counter stay at 1 GHz. The Swift and scheduler
workarounds below remain off. See [setup, measurements and limitations](../../docs/vmapple-timebase.md).
An updated guest with a different collection will fail to boot in this
mode. Keep the original installation available.

The older `--gb10-clock` workaround was developed for Darwin 27.2.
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

New `vvv up --vmapple` sessions use eight vCPUs. Existing sessions keep
their saved count. To update a stopped session, run
`target/release/vvv up macos --cpus 8 -d`. Use `--cpus 16` when reproducing
the older benchmarks on a host with enough idle cores.

VMApple inherits the launcher's CPU mask. This lets two busy eight-vCPU
guests use both core types on the 20-core GB10. In `session.conf`,
`homogeneous_cpus = true` requests the ten X925 cores. An explicit
`cpu_affinity` list takes precedence. Allow headroom for other guests,
the renderer and the streamer when choosing a CPU pool.

On macOS 27.3 with C1 at 2752×2064, limiting 16 vCPUs to ten host cores
reproduced a 7.70 s gap during a local Safari download and Spotlight.
The guest logged an 8.1 s Safari input delay and a scheduler spin warning.
Each vCPU spent 2.8–3.0 s runnable but waiting for a core during the
gap. The C1 dispatch thread was asleep in all 303 samples. SSH timed out
before a five-second CPU load could start. With eight vCPUs on the same
ten cores, the load ran and the longest gaps in two 16 s test windows
were 203 ms and 108 ms. A moving window kept the desktop active during
the test. On an idle desktop long gaps between frames are normal.

After login on the 20-core GB10, an unrestricted eight-vCPU C1 session
can use separate CPU pools for guest execution and rendering.

```sh
tools/vmapple/gb10 --split macos-273
tools/vmapple/gb10 --restore macos-273
tools/vmapple/gb10 --split --save macos-273
tools/vmapple/gb10 --restore --save macos-273
```

`--split` puts the eight vCPU threads on the ten X925 cores and the
live C1 worker, including its driver threads, on the ten A725 cores.
The supervisor, bridge and mux retain their affinity. The command checks
the existing masks before changing them and refuses custom placements.
`--restore` allows all 20 cores again. Both commands affect the running
guest. Add `--save` to apply that choice to subsequent boots too.
The split is recorded by an empty `gb10-split` file in that session's
directory. Saving a restore removes it. Without `--save`, the helper
leaves the boot preference alone.

At boot the VMM checks for eight vCPUs, the expected GB10 CPU layout
and an unrestricted CPU mask. Only the boot vCPU and the secondaries
it starts are limited to X925. The VMM requests the renderer split in
the PVG handshake. Each live worker checks its own inherited mask
before selecting A725, so its Vulkan and runtime threads start there.
Rebuild both binaries with `tools/vmapple/build-pvg` for this behavior.
Sessions without a saved split keep their existing placement.
When testing worktree binaries, `vvv stop` followed by `vvv start` keeps
the saved executable paths. `vvv restart` takes the binary overrides
from the calling shell again.
See the [4K measurements](../pvg/README.md#eight-vcpu-placement-on-gb10).

### Streaming from a C1 worker

[The C1 worker](../pvg/README.md#use-c1-with-a-saved-session) is the
only PVG renderer. Use [bridge protocol v2](../../docs/bridge.md) for
the bridge, streamers and mux. A regular launch needs no binary overrides.
C1 always publishes leases. Leave `--shm` off for the default NVENC path.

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
layout after the other reader disconnects. AVC444 uses bitmap conversion.
Set `VVV_C1_BGRA=1` on a streamer to force BGRA leases.
Grid and Observe previews accept every native layout without changing
the format requested by other viewers.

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

### HDR on macOS

Rebuild the C1 worker, bridge, launcher and streamers together. Start the
guest normally and select HDR in an Apple High Performance viewer.
Both direct connections and the VNC mux negotiate HDR automatically.
The guest starts in sRGB. When the controlling viewer negotiates HDR, C1
advertises Display P3 with 1,000-nit peak brightness and 100-nit SDR white.
Switching to SDR or handing control to an SDR viewer restores sRGB.
The guest keeps the last profile when the viewer disconnects and while
a new viewer negotiates. Observers and previews cannot change it.

The streamer checks NVENC for 10-bit HEVC support and compatible input
formats. It prefers 10-bit 4:4:4 and can use 10-bit 4:2:0 even when SDR
uses 4:4:4. If the HDR query fails or neither format is available, the
streamer offers only SDR. SDR sessions use 8-bit HEVC. HDR sessions use
10-bit HEVC even for SDR content, with the same adaptive bitrate limits.

With a full-size HDR viewer, the capture log should show `format=P3Pq10`.
Both HEVC 4:4:4 and 4:2:0 preserve highlights. During an HDR session,
scaling, viewer badges, conflicting viewer requests and forced BGRA use a
tone-mapped SDR image. [Grid and Observe](../../docs/mux-observe.md) preserve
native HDR samples for HDR viewers and tone-map them for SDR viewers.
Neither changes the guest profile. With an SDR controller the guest
renders native SDR. See the [macOS 27.3 measurements and test](../pvg/README.md#extended-dynamic-range-on-macos-273).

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
receipt of the frame descriptor.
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
combined CPU time and the worker's CPU time are also reported per visible
change. Visible p99 and the count of gaps over 100 ms include partial
intervals at both ends, like visible p95. Producer statistics use complete
present intervals only.

Use `--desktop-budget` for the GB10 motion test. Each scored round needs
at least 60 visible changes per second, visible p95 at most 16.67 ms,
p99 at most 25 ms, and no gap over 100 ms. Worker CPU must stay at or
below 10 ms per visible change, with 30 ms for the VM, worker and bridge
combined. The check fails if CPU measurements are unavailable. It leaves
the existing default of 60 visible changes per second alone.

Run a warm-up separately before scoring each scene. On 27.3 use
3840 × 2160 at 2× and 120 Hz, eight vCPUs on X925 and the renderer on
A725. Keep the [local chart page](../../tools/vmapple/pvg/bench-desktop.html)
at the top in Safari. Put a Finder window showing a folder with six
subfolders in front. The second scene adds Activity Monitor in front of
Finder. Use the same guest snapshot, window positions, content and update
frequency across builds.

On an English test desktop, `--check-scene` checks the scale and visible
application order before the first round, at the end of motion and after
each round. It records window bounds without titles in the JSON and
fails if they change. When the motion app still has focus at the end,
it returns focus to the previous app before exiting. Use the same
recorded bounds for all comparisons. The HEVC benchmark
[`bench-video`](../../tools/vmapple/pvg/bench-video) accepts the same
scene check. Our 27.3 measurements used these rectangles in points
from the upper left.

| Window | X | Y | Width | Height |
| --- | ---: | ---: | ---: | ---: |
| Safari | 582 | 266 | 1157 | 536 |
| Finder | 500 | 162 | 920 | 436 |
| Activity Monitor | 702 | 463 | 891 | 530 |

```sh
tools/vmapple/bench "$session" --bridge --check-scene desktop --rounds 1
tools/vmapple/bench "$session" --bridge --check-scene desktop --trace-motion --desktop-budget
# Bring Activity Monitor to the front on the same test desktop.
tools/vmapple/bench "$session" --bridge --check-scene monitor --rounds 1
tools/vmapple/bench "$session" --bridge --check-scene monitor --trace-motion --desktop-budget
```

On Linux the optional `host_memory` object covers the entire round,
including setup and teardown. It reports changes in the host's
`compact_stall`, `compact_success` and `compact_fail` counters, pages
scanned for migration during compaction (`compact_migrate_scanned`),
Linux OOM kills (`oom_kill`) and full memory pressure time in microseconds.
NVIDIA can report `NV_ERR_NO_MEMORY` even when `oom_kill` stays at zero.
Check the kernel log for driver errors during the same interval. The two
free-byte counts are snapshots before and after the round, across all
Normal zones. `normal_free_ge_2m_bytes` counts bytes in free blocks
of at least 2 MiB. A shortage can be transient. For long stalls,
sample `/proc/buddyinfo` during the stall and correlate the counters
with [the renderer's stack](../pvg/README.md#gb10-memory-compaction).
Other processes on the host also contribute to these counters.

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
tools/vmapple/build-pvg
tools/vmapple/pvg/rt test -- --include-ignored --test-threads=1
tools/vmapple/pvg/rt check
tools/vmapple/build test --workspace --locked
tools/vmapple/build fmt --check
tools/vmapple/build clippy --locked --all-targets --no-deps -- -D warnings
python3 -m unittest discover -s tools/vmapple
tools/vmapple/build test --locked -- --ignored
tools/vmapple/smoke --mach-24mhz --pvg "$artifacts" \
    --disk "$base/disk" --aux "$base/aux"
```

The ignored VMM tests need ARM64 KVM and verify secondary CPU startup
and restart with a synthetic guest. The single-vCPU storage smoke test checks Darwin startup,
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
