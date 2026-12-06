# vvv

vvv is a Rust integration demo for running Vulkan-capable guests under stock crosvm/KVM and serving their desktops from NVIDIA Linux hosts. Guest Vulkan uses virtio-gpu and Mesa Venus backed by an embedded `vhost-user-gpu` device (`vvv-bridge`) and pure-Rust Venus renderer (`venus-renderer`). On the remote-display path, `vvv-bridge` delivers guest DMA-BUF scanouts over `streamer.sock`; the host receiver imports each linear DMA-BUF directly into CUDA via `cuImportExternalMemory` on GB10 for NVENC Apple Screen Sharing High Performance (HEVC) and RDP (H.264) without `LD_PRELOAD` or CPU frame copies. Pass `--shm` on the receiver (and `vvv guest`) to explicitly select CPU SHM scanout capture instead.

The tested platform is AArch64 Linux with NVIDIA GB10 (`nvidia-drm.modeset=1` and DRM render-node access). An isolated guest enumerated **Virtio-GPU Venus (NVIDIA GB10)**, ran KWin/Zink and `vkcube`, and delivered DMA-BUF scanouts through `vvv-bridge` to the NVENC receiver.

## Bring your own guest

From a fresh Linux checkout with Podman, run `tools/verify/run` to build and test. See [verification](docs/verification.md) for the GPU smoke test, CPU-only Venus CI, and host DRM prerequisites, [Venus host workarounds](docs/venus-host-workarounds.md) for NVIDIA + Venus contract details, and [guest bugs and tuning](docs/guest-bugs-and-tuning.md) for guest workarounds and CPU/IRQ tuning. Run `./build.sh` to build the workspace launcher, bridge daemon, and combined receiver. `./build.sh` builds purely with Cargo and Rust (zero C compiler needed); `libclang` is only required when running `cargo test` ABI parity checks (`vvv-nvenc-driver` and `venus-renderer`), and the reusable Apple protocol crate builds with pure Cargo. VM launch requires a stock crosvm binary (built with `--no-default-features`; no `gpu`, `virgl_renderer`, or Wayland features are needed) and host Vulkan (`libvulkan.so.1`); `virglrenderer` (`VVV_VENUS_BACKEND=virgl`) is optional for fallback/CTS comparison. Applying the optional [crosvm RTC patch](patches/crosvm/0001-virtio-rtc-vhost-user-and-counter-offset.patch) adds `--vhost-user type=rtc` support for `vhost-user-rtc` host clock sync (`VVV_RTC=auto` in [guest/start-session.sh](guest/start-session.sh) detects support automatically and falls back cleanly on stock `crosvm`).

Start the receiver first, then boot a guest in a second terminal (`vvv-bridge` owns the guest's `vhost-user-gpu`, `vhost-user-snd`, `vhost-user-rtc`, and `virtio-input` sockets for the VM lifetime, so `vvv serve` can be restarted independently of `vvv guest`):

```sh
./target/debug/vvv serve --protocol both --session demo --dev-login
./target/debug/vvv guest --session demo \
  --kernel /path/to/kernel --disk /path/to/writable-session.img --initrd /path/to/initramfs
```

`vvv serve` accepts `--max-fps HZ` (`24–120`, default `120`) and `--shm` (paired with `--shm` on `vvv guest` for CPU SHM capture). Supply a dedicated writable disk for this VM. The custom launcher opens it directly. Omit `--initrd` for a kernel that can boot the disk directly. The demo launches crosvm with its process sandbox disabled. The current launcher defaults to a Linux guest with root on `/dev/vda`; set `CROSVM_CMDLINE` for a different kernel command line. The guest needs virtio GPU, input, block, and (for networking) `virtio_net` + `af_packet` support, plus a Venus Vulkan driver. When a `passt` binary with `--vhost-user` support is available (checked at `VVV_PASST_BIN`, `.local/bin/passt`, or `PATH`), `vvv guest` launches `passt --vhost-user` directly for `crosvm --vhost-user type=net` (unprivileged on host: no root, `CAP_NET_ADMIN`, TAP devices, or namespaces); pass `--no-net` to disable networking or `--tcp-ports SPEC` / `--udp-ports SPEC` (in `passt` syntax, e.g. `--tcp-ports 127.0.0.1/2222:22`) to forward host ports into the guest. Run `vulkaninfo --summary` inside the guest and check the reported device and driver. Desktop-specific provisioning and DPI automation live in the optional [KDE example](examples/kde/README.md) and [Debian GNOME example](examples/debian/README.md).

## Integrate as Rust components

| Cargo package | Integration point |
| --- | --- |
| `vvv` | `GuestConfig::command` constructs a process command for a caller-supplied kernel, disk, optional initramfs and session directory. The application owns the child and the asset lifecycle. |
| `vvv-remote` (`crates/combined`) | `serve(ServerConfig, shutdown)` embeds the remote desktop service. Use `ServerConfig::new(socket)` for CLI defaults. The caller supplies a multithreaded Tokio runtime and shutdown future. Service errors include listener and capture termination. The default feature enables both protocols. Disable default features for Apple alone. |
| `apple-screen-sharing` | `Config` and `serve` provide the RFB server. Attach `HpServer` with your own `ExternalScreen` and `EncoderFactory` for High Performance. |
| `vvv-apple` and `vvv-nvenc` | `configure_video_with_options` connects a host framebuffer to standard and NVENC High Performance video. |
| `vvv-nvenc-driver` | Shared NVENC API 13 bindings, codec/preset GUIDs, CUDA primary-context retention and safe encoder session helpers for HEVC and H.264. |
| `rdp-server` (`crates/rdp-server`) | Standalone pure-Rust TLS-only RDP server crate over IronRDP's sans-IO PDU/SVC/DVC/graphics crates with pluggable `SvcServerProcessor`/`DvcServerProcessor` channels. |
| `vvv-rdp` (`crates/ironrdp`) | `start_on` / `start_on_with_tls`, `Receiver`, and typed `RdpEvent` callbacks embed an RDP endpoint directly on the caller's Tokio runtime. |
| `vvv-desktop` | Shared frame, cursor, display layout, and takeover geometry types for producers and protocol adapters. |
| `vvv-session` | `ViewerSeat` coordinates control, resize preferences, observer views and ownership changes across protocol adapters. |
| `vvv-bridge-proto` | Dependency-free wire protocol, client, and shared `Dmabuf`/`VirtioInputEvent` types for `streamer.sock` (used by `vvv-remote` without pulling in GPU/Venus crates). |
| `vvv-bridge` | Session-lifetime `vhost-user-gpu`, `vhost-user-snd`, `vhost-user-rtc`, and `virtio-input` daemon multiplexing scanouts, audio, resizes, and input over `streamer.sock`. |
| `venus-backend` | Minimal `VenusBackend` trait, fence channel, and mapped-backing primitives decoupling `venus-renderer` from `vhost-gpu`. |
| `vhost-core` | Shared pure-Rust `vhost-user` transport, guest memory mapping, split virtqueues, and POD helpers. |
| `vhost-gpu` | Embedded `vhost-user-gpu` device server behind `VenusBackend` (plus feature-gated `virgl` fallback). |
| `vhost-snd` | Pure-Rust `vhost-user-snd` 48 kHz stereo PCM playback device server running on its own bridge worker thread. |
| `vhost-rtc` | Pure-Rust `vhost-user-rtc` device server exposing smeared UTC wall-clock reads and ARM64 `CNTVCT_EL0` cross-timestamps. |
| `venus-renderer` | Pure-Rust Venus Vulkan renderer implementing `VenusBackend` directly against host `libvulkan.so.1`. |
| `cuda-scanout` | Rust CUDA frame, NV12/fit kernels, and direct CUDA DMA-BUF importer for GB10. |

Use local Cargo path dependencies. These demo APIs may change. `vvv-nvenc-driver` ships checked-in NVENC API 13 bindings verified against the header by `cargo test -p vvv-nvenc-driver --test abi`. The receiver CLI and SDK use the same server implementation. A runnable [embedding example](crates/combined/examples/embed.rs) starts the service with caller-managed shutdown.

## Remote desktop behavior

One Apple viewer and multiple RDP viewers can share a guest. The primary controls guest input, display resolution, and refresh rate. The virtual display EDID refresh rate (`24–120 Hz`, capped by `--max-fps`) follows the active primary (Apple Display Configuration msg 29 mode refresh rate; RDP defaults to `60 Hz` capped by `--max-fps`) and replays on control handoff. Observers see an aspect-fitted desktop and the primary’s cursor, and can click **Take control**. Guest DPI requests reach the virtual display; applying those requests to desktop UI is guest policy.

Both NVENC encoders configure/reconfigure encoder frame rate (`frameRateNum`, VBV, GOP) from the active virtual display refresh rate. Apple HP runs adaptive HEVC (single-pass `P4` preset, `LOW_LATENCY` tuning, Spatial AQ, `minQP` floor, 1.5-frame VBV) starting at 20 Mbps (up to 60 Mbps) in standard HP mode and 6 Mbps (up to 20 Mbps) in low-bandwidth mode, following receiver RTCP/BWE feedback (with `RR`/`SLI`/`DON_ACK` fallback when `RCTL` is absent) and a continuous token-bucket UDP pacer with no server cap; it also defaults to GPU-pipelined HEVC 4:4:4 (automatically falling back to 4:2:0 when a GPU lacks HEVC 4:4:4 support, with `--apple-420` to force 4:2:0), supports viewer-selected 10-bit HDR (`--apple-hdr`), and adapts post-input playout cadence to the live refresh rate. On RDP, AVC420 is the default for capable EGFX clients (experimental two-picture AVC444/AVC444v2 via `--rdp-444` uses separate main and auxiliary H.264 encoder sessions, but currently still triggers `0x200d` disconnects on Windows App for macOS), with up to 2 EGFX frames pipelined in flight; RDP NVENC defaults to 20 Mbps, and sustained slow EGFX acknowledgements reduce RDP bitrate while fast acknowledgements allow recovery. Supported GPU surfaces go directly to the encoder after device-side conversion. Software and legacy bitmap paths can use CPU copies.

Apple Standard mode negotiates Adaptive DCT (RFB 1011), zlib, or raw framebuffer updates in client preference order. Frame delivery is event-driven on new scanouts (honoring `FramebufferUpdateRequest` pull cadence and `AutoFramebufferUpdate` msg 9 intervals/flags), falling back to polling only for synthetic sources. Adaptive DCT uses CPU encoding, scales MVS write slow/fast thresholds to the active frame budget, reduces high-frequency detail when sustained socket writes are slow, and recovers detail after sustained fast writes. Apple audio currently carries silence.

The combined receiver defaults to loopback. To test over a trusted LAN, pass `-- --listen HOST_IP:5990`. Apple uses TCP 5990 for control and UDP 5992/5994 for media. RDP defaults to TCP 3389. With `--dev-login`, Apple offers SRP (security type 36) with DH (30) fallback using fixed credentials `user` / `pass`. Configure a custom SRP verifier with `vvv set-password --session NAME -- --user USER`. RDP accepts development connections without credentials even when Apple uses SRP. The workspace launcher preserves the RDP-only mode’s all-IPv4 bind. Pass `-- --listen [::]:5990` for a dual-stack address. All three modes use the same receiver executable.

Protocol details are in the [RDP notes](crates/ironrdp/README.md) and [Apple notes](crates/apple/README.md).

## License

Original vvv code is available under the [MIT License](LICENSE). Upstream components, vendored files, and upstream portions of patches retain their respective terms. See the [third-party source notes](docs/third-party.md).
