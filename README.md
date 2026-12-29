# vvv

vvv is a rootless Rust VMM and remote-desktop stack for running Vulkan-capable guests under stock crosvm/KVM and serving their desktops from NVIDIA Linux hosts. Guest Vulkan uses virtio-gpu and Mesa Venus backed by a standalone `vhost-user-gpu` daemon (`vvv-gpu`) and pure-Rust Venus renderer (`venus-renderer`), exporting guest DMA-BUF scanouts over `scanout.sock` to a pure-Rust session bridge (`vvv-bridge`). On the remote-display path, `vvv-bridge` fans out scanouts and coordinates viewer seat ownership over `streamer.sock` to standalone `vvv-vnc` (Apple Screen Sharing / RFB + NVENC HEVC) and `vvv-rdp` (RDP + NVENC H.264) streamers, all supervised directly by `vvv`. Each streamer imports linear DMA-BUFs directly into CUDA via `cuImportExternalMemory` on GB10 without `LD_PRELOAD` or CPU frame copies. Pass `--shm` on `vvv up` to explicitly select CPU SHM scanout capture instead.

The [bridge protocol](docs/bridge.md) is now v2. Rebuild the producer, bridge and streamers together and restart existing sessions and mux listeners. Older binaries cannot exchange scanouts with v2.

The tested platform is AArch64 Linux with NVIDIA GB10 (`nvidia-drm.modeset=1` and DRM render-node access). An isolated guest enumerated **Virtio-GPU Venus (NVIDIA GB10)**, ran KWin/Zink and `vkcube`, and delivered DMA-BUF scanouts through `vvv-bridge` to the supervised `vvv-vnc` and `vvv-rdp` streamers.

For experimental macOS guests on GB10, see [crosvm-vmapple](crates/vmapple/README.md). Prepare a private guest directory once with `tools/vmapple/prepare`, then run it with `vvv up --vmapple` for Apple Screen Sharing, RDP, or local display capture.

## Bring your own guest

From a fresh Linux checkout with Podman, run `tools/verify/run` to build and test. See [verification](docs/verification.md) for the GPU smoke test, CPU-only Venus CI, and host DRM prerequisites, [Venus host workarounds](docs/venus-host-workarounds.md) for NVIDIA + Venus contract details, and [guest bugs and tuning](docs/guest-bugs-and-tuning.md) for guest workarounds and CPU/IRQ tuning. Run `./build.sh` to build the `vvv` supervisor CLI, `vvv-net`, `vvv-bridge`, `vvv-gpu`, `vvv-vnc`, and `vvv-rdp`. `./build.sh` builds purely with Cargo and Rust (zero C compiler needed); `libclang` is only required when running `cargo test` ABI parity checks (`vvv-nvenc-driver` and `venus-renderer`), and the reusable Apple protocol crate builds with pure Cargo. VM launch requires a stock crosvm binary (built with `--no-default-features`; no `gpu`, `virgl_renderer`, or Wayland features are needed) and host Vulkan (`libvulkan.so.1`); `virglrenderer` (`VVV_VENUS_BACKEND=virgl`) is optional for fallback/CTS comparison. Applying the optional [crosvm RTC patch](patches/crosvm/0001-virtio-rtc-vhost-user-and-counter-offset.patch) adds `--vhost-user type=rtc` support for `vhost-user-rtc` host clock sync (`vvv` detects support automatically and falls back cleanly on stock `crosvm`).

Launch a complete session (guest VM, `vvv-bridge`, `vvv-net` network backend, `vvv-vnc`, and `vvv-rdp`) either in the foreground or via `systemd --user` (`-d`, managed as `vvv@<session>.service` with `Type=notify` and `KillMode=mixed`):

```sh
./target/debug/vvv up demo -P kde --dev-login -p 2222:22 -d
# Or with a custom kernel and writable disk:
./target/debug/vvv up custom \
  --kernel /path/to/kernel --disk /path/to/writable-session.img --initrd /path/to/initramfs \
  --dev-login -d
```

## Manage sessions

`vvv ps` shows each guest's state, profile, vCPUs, memory, uptime and SSH endpoint. Add `--running` to hide stopped guests. The SSH column shows the local address that `vvv ssh` uses. Use `vvv status demo` for all configured port forwards and running process details, or `vvv streamer` for VNC and RDP listeners.

```sh
./target/debug/vvv ps
./target/debug/vvv status demo
./target/debug/vvv streamer restart --rdp demo
./target/debug/vvv reboot demo
./target/debug/vvv logs -f demo vnc
./target/debug/vvv console -f demo
./target/debug/vvv ssh demo
./target/debug/vvv stop demo
./target/debug/vvv start demo
```

`vvv start` launches one or more saved sessions in the background via `systemd --user`. It reuses the settings and environment saved by `vvv up -d` and leaves running sessions alone. Use `vvv up` to provision a new guest or change settings. Use `vvv reboot` to reboot the guest while keeping viewers connected, or `vvv restart` to restart the whole session.

`vvv enable` and `vvv disable` change autostart at login. With user lingering, enabled sessions start at boot. Add `--now` to start stopped guests or gracefully shut down running guests in the same command.

```sh
./target/debug/vvv enable --now demo
./target/debug/vvv disable --now demo
```

Use `vvv rm demo` to delete the session directory and any guest disks stored inside it. Pass `-f` to stop the session first.

## Configure guests

`vvv up` accepts `-c`/`--cpus`, `-m`/`--mem` (e.g. `-m 16G` or `-m 8192M`), `--streamers both|vnc|rdp|none`, `--max-fps HZ` (`24–120`, default `60` for macOS and `120` for Linux), and `--shm` (CPU SHM capture). Omit `--initrd` for a kernel that can boot the disk directly, and pass `--cmdline` to override the default `console=ttyS0 root=/dev/vda rw` command line. Desktop-specific provisioning and DPI automation live in the built-in [KDE profile](examples/kde/README.md) and [Debian GNOME profile](examples/debian/README.md).

[Guest networking](docs/networking.md) uses `vvv-net` to provide an isolated dual-stack Ethernet link over vhost-user. Networking is enabled by default and requires the `vvv-net` binary. Use `--no-net` to boot offline and `--net` to re-enable it. Use `-p 127.0.0.1:2222:22` for local SSH access or `--net-proxy socks5://127.0.0.1:1080` for proxied TCP and UDP. Guest access to host loopback through the gateway requires `--net-host-loopback`. [Full-cone UDP mappings](docs/networking.md#udp-reachability) allow unsolicited packets to active guest endpoints. Use the guest firewall to restrict them.

For Linux and VMApple guests, `vvv up demo --hugepages` requests transparent huge pages for guest RAM. The setting defaults to off and is saved per session. Use `vvv up demo --hugepages=false` to disable the request. See [host configuration and verification](docs/guest-bugs-and-tuning.md#transparent-huge-pages-for-guest-ram).

## Manage streamers

Run `vvv streamer` to list mux services and all saved sessions. Each row shows the current state, PID, listen address and autostart setting. Put the action first. Omit session names to manage the workspace mux, or supply one or more names for direct streamers. Omit the protocol for both, or choose `--vnc` or `--rdp`.

```sh
./target/release/vvv streamer
./target/release/vvv streamer status
./target/release/vvv streamer enable --now
./target/release/vvv streamer restart --rdp
./target/release/vvv streamer logs --vnc -f
./target/release/vvv streamer restart --rdp arch-gnome
./target/release/vvv streamer disable --now demo arch-gnome
```

| Action | Mux | Direct streamers |
| --- | --- | --- |
| `start`, `stop`, `restart` | Control the user services | Ask each running guest's supervisor |
| `enable`, `disable` | Set autostart at user login | Set `vnc.enabled` or `rdp.enabled` in each saved `session.conf` for the next session start |
| `logs` | Read the user journal | Read each session's VNC or RDP log files |

Runtime actions leave autostart unchanged. Add `--now` to `enable` or `disable` to also start or stop the selected streamers immediately. For a stopped guest, only the saved settings change. These commands never start or stop the VM. Use `logs -n 20` for recent lines or `logs -f` to follow.

Mux `start`, `restart` and `enable` install or refresh the selected systemd user units (`vvv-mux-vnc.service` and `vvv-mux-rdp.service`). They use one workspace per user and create `.local/mux.conf` on first use. With user lingering, services can start at boot before login. Run `vvv streamer restart` after editing the file. New workspaces start with these settings.

```ini
vnc.listen = "127.0.0.1:5900"
vnc.media_port = 5902
rdp.listen = "127.0.0.1:3389"
dev_login = false
```

For a trusted network, setting `dev_login = true` permits non-loopback addresses such as `[::]:5900` and `[::]:3389`. **The fixed development credentials grant access to every running guest in this workspace.** Use `--streamers none` when launching guests that only need mux access.

## Choose a guest on one connection

The mux shows a live grid of running guests. Connect to the managed services above, or run standalone listeners in separate terminals with `--mux` and the ports of your choice.

```sh
./target/release/vvv-vnc --mux
./target/release/vvv-rdp --mux
```

Each streamer discovers the workspace automatically or uses `VVV_ROOT`. It reads each guest’s capture settings and shares visible preview captures across its viewers. Previews never join a guest’s input seat. Each viewer can switch independently, and the selected guest keeps its usual seat and clipboard rules.

- Connect Apple Screen Sharing to the VNC listener (managed default `127.0.0.1:5900`, standalone default `127.0.0.1:5990`) or an RDP client to `127.0.0.1:3389`. Use `user` / `pass`. For RDP use TLS with credentials sent at login and NLA disabled.
- To open a guest, **tap or left-click** its tile, press **Enter** on the highlighted tile or press **1** through **9** on the grid. If someone else has control, they keep it until you choose **Take control**.
- To watch without joining, **right-click** a tile, hold one finger still on it for **450 ms**, pinch out on a tile, or press **Space**. The tile expands in place and stays read-only when you lift your finger.
- Swipe horizontally, click the side arrows or use the left and right arrow keys to watch adjacent guests. Pinch out to open the observed guest. To return to the grid, pinch in, tap outside the tile, right-click again or press **Esc** or **Space**. **Page Up** and **Page Down** move between grid pages.
- Once connected to a guest, tap **Esc** three times to return to the grid without reconnecting. Keep each press and each gap under 350 ms. Esc presses go straight to the guest, so they can also dismiss dialogs. Press **Enter** to reopen the highlighted guest. The grid returns automatically if a guest disconnects.
- To close just your connection, click or tap **Disconnect** in the upper right of the grid, or press **Tab** then **Enter**. This works even on an empty grid. Guests keep running and other viewers stay connected. Mux signals an intentional disconnect to supported viewers before closing the connection. Automatic retry behavior depends on the client.

[Observe](docs/mux-observe.md) is video-only. It sends no input, clipboard or display changes to the guest and omits audio and the separate guest cursor. You stay read-only even when the last controller leaves. Reconnecting after observing starts on the grid.

In **Apple Screen Sharing**, point at a tile and spread two fingers on the trackpad to observe it. Lift and spread again to join, or pinch in to return to the grid. Swipe horizontally with two fingers to turn grid pages or switch guests in Observe. Once you join, new gestures go to the guest as usual.

In **Windows App on iPadOS**, scroll sideways with two fingers on the trackpad to turn grid pages or switch guests in Observe. Right-click to observe or return to the grid. For pinch navigation, use **Direct Touch** on the iPad screen.

On a **touchscreen** with Apple Screen Sharing or a touch-enabled RDP client, swipe horizontally with one finger to turn grid pages or switch guests in Observe. The tile highlights on contact. A border fills as you hold to observe. Drag before the hold completes to cancel. The guest never receives the opening tap. To return to the grid from either view, **hold three or more fingers still for 800 ms**, then lift them all. This works only if the client forwards individual touches. Mux forwards the primary viewer’s touches immediately, so an open guest may react before the hold completes.

Opening a live tile or returning to the grid takes about 200 ms of zoom animation. Each connection keeps its own resolution across switches. Only a viewer resize changes that resolution. The primary viewer requests a matching guest display in the background. While the guest resizes, or if it ignores the request, mux fits the desktop without stretching it and maps pointer and touch input to the visible area. Once the dimensions match, the primary viewer receives the guest frame directly.

For a single guest, keep using `--socket PATH` or the streamers started by `vvv up`. To leave the default ports free for mux, add `--streamers none` to `vvv up`. If existing guests already use those ports, start mux on different ones.

```sh
./target/release/vvv-vnc --mux --listen 127.0.0.1:15990 --media-port 15992
./target/release/vvv-rdp --mux --listen 127.0.0.1:13389
```

Apple media uses UDP on the media port and that port plus two. Binding a standalone mux outside loopback requires `--dev-login`.

### Reconnecting to a guest

**Apple Screen Sharing and VNC** reopen the last guest for the next successful login with the same username within 30 seconds of the mux detecting a disconnect. This includes manual reconnects and changes of IP address. Anyone using the shared `user` login can resume your guest. Return to the grid before closing if you want the next login to start there.

**RDP** clients that use [automatic reconnection](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/e729948a-3f4e-4568-9aef-d355e30b5389) can return directly to their guest after a network drop. A valid reconnect cookie authenticates the retry. The mux keeps cookies and guest selections for up to 128 disconnected RDP sessions in memory for two minutes. Fresh RDP logins start on the grid.

If the guest stopped or restarted, the mux opens the grid. Choosing **Disconnect** or restarting the mux clears the saved selection.

### Memory on the grid

Mux samples visible sessions every 500 ms and shares the readings across viewers of the same streamer. A dash means the reading is unavailable.

- **RAM** shows the host’s allocation for guest memory alongside the configured size. Both Linux and macOS work without guest changes. Linux free-page reporting lets the host reclaim unused pages, so this number can drop as the guest frees memory.
- **VRAM** appears on Linux. It shows the Rust Venus renderer’s guest Vulkan reservations and the `--vram` cap when set. macOS uses unified guest memory and has no separate VRAM budget.
- **Host GPU** shows additional graphics storage owned by the renderer on either platform. Importing the same guest pages again adds nothing.

Expanded Observe shows **Accounted** when all applicable readings are available. The sum estimates attributable backing allocations. Driver overhead, streamer buffers and physical residency can differ. See [mux memory accounting](docs/mux-memory.md) for scope and compatibility.

## Hardware encoding inside a guest

Arch GNOME applications can use the host GPU through Vulkan Video. Build the
[guest Venus driver and run the FFmpeg checks](docs/verification.md#arch-gnome-video-encoding)
for H.264 and HEVC. The driver can be selected per process.

On GB10, macOS applications can use [VideoToolbox](crates/vmapple/README.md#video-in-the-guest)
through the C1 worker. It supports H.264 and HEVC encoding and decoding,
plus VP9 and AV1 decoding. [VNC and RDP streaming](crates/vmapple/README.md#streaming-from-a-c1-worker)
uses a separate encoder session.

## Integrate as Rust components

| Cargo package | Integration point |
| --- | --- |
| `vvv` (`src/`) | `SessionSpec`, pure-Rust `FICLONE` / `copy_file_range` + `cpio` guest provisioner, `systemd --user` (`vvv@.service` + `sd_notify`) unit manager, `run_supervisor`, and `control.sock` client/server managing `crosvm`, `vvv-bridge`, `vvv-gpu`, `vvv-net`, `vvv-vnc`, and `vvv-rdp`. |
| `vvv-net-config`, `vvv-net-core`, `vvv-net-upstream`, `vhost-net` | Shared forwarding rules, guest Ethernet protocols and TCP endpoints, direct and SOCKS5 transports, and the Linux virtio-net adapter used by `vvv-net`. |
| `vvv-vnc` (`crates/vnc`) | Standalone VNC / Apple Screen Sharing binary and embeddable `serve(VncConfig, shutdown)` service connected directly to `vvv-bridge` (`streamer.sock`). |
| `vvv-rdp` (`crates/rdp`, bin `vvv-rdp`) | Standalone RDP binary, embeddable `serve(RdpConfig, shutdown)` service connected to `vvv-bridge`, and `start_on` / `start_on_with_tls` / `Receiver` / `RdpEvent` runtime API. |
| `vvv-mux` (`crates/mux`) | Shared preview capture, grid rendering, selection, and per-viewer switching for the VNC and RDP streamers. |
| `vvv-bridge-client` (`crates/bridge-client`) | Shared protocol-agnostic `streamer.sock` client, auto-reconnecting capture loop, cursor decoder, `VirtioInput`, `GuestDisplay`, and `ViewerSeat` cross-process seat arbitration. |
| `apple-screen-sharing` | `Config` and `serve` provide the RFB server. Attach `HpServer` with your own `ExternalScreen` and `EncoderFactory` for High Performance. |
| `vvv-nvenc-driver` | Shared NVENC API 13 bindings, codec/preset GUIDs, CUDA primary-context retention and safe encoder session helpers for HEVC and H.264. |
| `rdp-server` (`crates/rdp-server`) | Standalone pure-Rust TLS-only RDP server crate over IronRDP's sans-IO PDU/SVC/DVC/graphics crates with pluggable `SvcServerProcessor`/`DvcServerProcessor` channels. |
| `vvv-desktop` | Shared frame, cursor, display layout, and takeover geometry types for producers and protocol adapters. |
| `vvv-bridge-proto` | Dependency-free wire protocol, seat arbitration and clipboard messages, SPICE `vdagent` framing, and shared `Dmabuf`/`VirtioInputEvent` types for `scanout.sock` and `streamer.sock`. |
| `vvv-bridge` | Pure-Rust session-lifetime `scanout.sock` display hub, `vhost-user-snd`, `vhost-user-rtc`, `virtio-input`, `com.redhat.spice.0` `vdagent` endpoint, and multi-streamer seat daemon over `streamer.sock`. |
| `vvv-gpu` (`crates/gpu`) | Crash-isolated `vhost-user-gpu` + `venus-renderer` daemon connecting guest `virtio-gpu` (`gpu.sock`) to `vvv-bridge` (`scanout.sock`). |
| `vvv-vdagent` (`crates/vdagent`) | Pure-Rust guest SPICE `vdagent` daemon bridging `/dev/virtio-ports/com.redhat.spice.0` to XDG Desktop Portal (`org.freedesktop.portal.RemoteDesktop` + `org.freedesktop.portal.Clipboard`). |
| `venus-backend` | Minimal `VenusBackend` trait and fence channel decoupling `venus-renderer` from `vhost-gpu`. |
| `vhost-core` | Shared pure-Rust `vhost-user` transport, server lifecycle, guest memory mapping, split virtqueues, and POD helpers. |
| `vhost-gpu` | Embedded `vhost-user-gpu` device server behind `VenusBackend` (plus feature-gated `virgl` fallback). |
| `vhost-snd` | Pure-Rust `vhost-user-snd` 48 kHz stereo PCM playback device server running on its own bridge worker thread. |
| `vhost-rtc` | Pure-Rust `vhost-user-rtc` device server exposing smeared UTC wall-clock reads and ARM64 `CNTVCT_EL0` cross-timestamps. |
| `venus-renderer` | Pure-Rust Venus Vulkan renderer implementing `VenusBackend` directly against host `libvulkan.so.1`. |
| `cuda-scanout` | Rust CUDA frame, NV12/fit kernels, and direct CUDA DMA-BUF importer for GB10. |

Use local Cargo path dependencies. These demo APIs may change. `vvv-nvenc-driver` ships checked-in NVENC API 13 bindings verified against the header by `cargo test -p vvv-nvenc-driver --test abi`. A runnable [VNC embedding example](crates/vnc/examples/embed.rs) starts `vvv-vnc` with caller-managed shutdown.

## Remote desktop behavior

One Apple viewer (`vvv-vnc`) and multiple RDP viewers (`vvv-rdp`) can share a guest simultaneously across separate streamer processes. `vvv-bridge` arbitrates seat ownership so only the primary controls guest input, clipboard (`UTF-8` text and `PNG` images over SPICE `vdagent`, Apple Rich Pasteboard / `CutText`, and RDP `CLIPRDR`), display resolution, and refresh rate. On Linux, the virtual display EDID follows the primary viewer’s requested refresh rate (`24–120 Hz`, capped by `--max-fps`) and replays it on control handoff. Apple viewers request a rate in Display Configuration message 29. RDP defaults to 60 Hz. On [macOS](crates/vmapple/README.md#run-a-vvv-session), `--max-fps` sets the guest display rate and caps viewer requests. Observers see an aspect-fitted desktop and the primary’s cursor, and can click **Take control**. Guest DPI requests reach the virtual display. Guest policy determines how they affect the desktop UI.

Apple High Performance sessions start at up to 8 Mbps in standard mode and 6 Mbps in low-bandwidth mode. The default ceilings are 60 and 20 Mbps respectively. In standard mode, sustained low latency and clean delivery let even a lightly changing desktop ramp to a 20 Mbps encoder target. Actual traffic depends on screen content. The sender can reduce encoding cadence to 30, 20 or 15 fps when frames take too long to send. The virtual display keeps its negotiated refresh rate. See [video pacing](crates/apple-screen-sharing/README.md#video-pacing) for how the encoder and UDP pacer share the link.

Apple HP uses GPU-pipelined HEVC with the NVENC `P4` preset, `LOW_LATENCY` tuning and spatial adaptive quantization up to the pixel rate of 4K at 60 Hz. Higher pixel rates use `P1` and `ULTRA_LOW_LATENCY`. The encoder adjusts its buffer size with frame rate and tile count. It prefers 4:4:4 and falls back to 4:2:0 when necessary. Use `--apple-420` to force 4:2:0.

Apple HP automatically uses 10-bit HDR when the viewer requests it and NVENC supports a compatible 10-bit HEVC input. Otherwise it uses 8-bit SDR. The mux keeps the negotiated bit depth when switching guests. A viewer can switch between 8-bit SDR and 10-bit HDR by negotiating a new display mode.

For single-picture HDR sessions opened at up to the 4K60 pixel rate, CUDA compares 64×16 strips of luma against the preceding picture. Unique vertical matches within 511 rows supply motion hints to NVENC. Only the hint table needs a host address. Unchanged areas, ambiguous matches and long-term reference recovery leave motion search to NVENC. If initialization with hints fails, the streamer retries without them.

With hints enabled, targets up to 8 Mbps and 345.6 million pixels/s use full-resolution two-pass rate control. Other streams use a single pass. After a pause, the streamer sends one cleanup picture. If a two-pass picture remains heavily quantized, it can send up to 23 more at half cadence capped at 20 Hz. Fresh captures and repair requests take priority and use the interactive rate.

Apple HDR streams use BT.2020 primaries, PQ and full-range 10-bit YCbCr with the BT.2020 non-constant luminance matrix. The grid, zooms and guest desktops share this color space. [macOS desktop white](crates/pvg/README.md#extended-dynamic-range-on-macos-273) and SDR content promoted to HDR use 100 nits. [Linux HDR](docs/linux-hdr.md) also targets 100 nits when the desktop reports its nominal white. Without a report, the streamer passes through native PQ levels.

CUDA converts SDR textures and linear GPU frames to BT.2020 PQ without a host readback. Host BGRA and native packed PQ strips are uploaded directly. CUDA writes 10-bit 4:4:4 or 4:2:0 into a reusable NVENC input surface. HDR grids and zooms on CUDA hosts feed the same conversion directly from a packed GPU canvas. These canvases require CUDA input preparation. Other sources retain their existing CPU fallback. The media log reports the median and 95th percentile for input preparation (`convert_p50_ms`, `convert_p95_ms`) separately from NVENC submission and readback (`encode_p50_ms`, `encode_p95_ms`).

[Linux guest HDR](docs/linux-hdr.md) is available automatically on GPU scanout. The patched virtio-gpu driver negotiates an HDR-capable monitor, and the guest desktop chooses the active range. The KDE and GNOME helpers can follow the controlling viewer. Stock guest drivers and `--shm` sessions keep the SDR display.

[macOS guests](crates/vmapple/README.md#hdr-on-macos) start in SDR, follow the controlling viewer’s negotiated mode and keep the last profile across disconnects.

On RDP, `vvv-rdp` defaults directly to NVENC AVC420 for capable EGFX clients (experimental two-picture AVC444/AVC444v2 via `--rdp-444`), with up to 2 EGFX frames pipelined in flight and adaptive bitrate control on EGFX acknowledgements.

`vvv-vnc` and `vvv-rdp` default to loopback (`127.0.0.1:5990` with UDP `5992`/`5994` for Apple, and `127.0.0.1:3389` for RDP). To test over a trusted LAN, pass `--bind HOST_IP` (e.g. `--bind ::` or `--bind 0.0.0.0`), or override individual listeners with `--vnc-listen HOST_IP:5990` and `--rdp-listen HOST_IP:3389` on `vvv up`. With `--dev-login`, `vvv-vnc` offers SRP (security type 36) with DH (30) fallback using fixed credentials `user` / `pass`. Configure a custom SRP verifier with `vvv set-password NAME --user USER`.

Protocol details are in the [RDP notes](crates/rdp/README.md).

## License

Original vvv code is available under the [MIT License](LICENSE). Upstream components, vendored files, and upstream portions of patches retain their respective terms. See the [third-party source notes](docs/third-party.md).
