# vvv

vvv is a Rust integration demo for running Vulkan-capable guests under stock crosvm/KVM and serving their desktops from NVIDIA Linux hosts. Guest Vulkan uses virtio-gpu and Mesa Venus backed by an embedded `vhost-user-gpu` device (`vvv-bridge`) and pure-Rust Venus renderer (`venus-renderer`). On the remote-display path, `vvv-bridge` delivers guest DMA-BUF scanouts over `streamer.sock`; the host receiver imports each DMA-BUF through NVIDIA EGL into CUDA for NVENC Apple Screen Sharing High Performance (HEVC) and RDP (H.264) without `LD_PRELOAD` or CPU frame copies. Pass `--shm` on the receiver (and `vvv guest`) to explicitly select CPU SHM scanout capture instead.

The tested platform is AArch64 Linux with NVIDIA GB10 (`nvidia-drm.modeset=1` and DRM render-node access). An isolated guest enumerated **Virtio-GPU Venus (NVIDIA GB10)**, ran KWin/Zink and `vkcube`, and delivered NVIDIA block-linear `AB24` DMA-BUF scanouts through `vvv-bridge` to the NVENC receiver.

## Bring your own guest

From a fresh Linux checkout with Podman, run `tools/verify/run` to build and test. See [verification](docs/verification.md) for the GPU smoke test, CPU-only Venus CI, and host DRM prerequisites. Run `./build.sh` to build the workspace launcher, bridge daemon, and combined receiver. The full build needs libclang and a C compiler. The reusable Apple protocol crate builds separately with Cargo. VM launch requires a stock `gpu`-enabled crosvm binary and host Vulkan (`libvulkan.so.1`); `virglrenderer` (`VVV_VENUS_BACKEND=virgl`) is optional for fallback/CTS comparison. See [source release readiness](docs/release-readiness.md) for pins and clean-machine prerequisites.

Start the receiver first, then boot a guest in a second terminal:

```sh
./target/debug/vvv serve --protocol both --session demo --dev-login
./target/debug/vvv guest --session demo \
  --kernel /path/to/kernel --disk /path/to/writable-session.img --initrd /path/to/initramfs
```

Supply a dedicated writable disk for this VM. The custom launcher opens it directly. Omit `--initrd` for a kernel that can boot the disk directly. The demo launches crosvm with its process sandbox disabled. The current launcher defaults to a Linux guest with root on `/dev/vda`; set `CROSVM_CMDLINE` for a different kernel command line. The guest needs virtio GPU, input and block support, and a Venus Vulkan driver. Run `vulkaninfo --summary` inside the guest and check the reported device and driver. Plasma-specific provisioning and DPI automation live in the optional [KDE example](examples/kde/README.md).

## Integrate as Rust components

| Cargo package | Integration point |
| --- | --- |
| `vvv` | `GuestConfig::command` constructs a process command for a caller-supplied kernel, disk, optional initramfs and session directory. The application owns the child and the asset lifecycle. |
| `vvv-remote` (`crates/combined`) | `serve(ServerConfig, shutdown)` embeds the remote desktop service. Use `ServerConfig::new(socket)` for CLI defaults. The caller supplies a multithreaded Tokio runtime and shutdown future. Service errors include listener and capture termination. The default feature enables both protocols. Disable default features for Apple alone. |
| `apple-screen-sharing` | `Config` and `serve` provide the RFB server. Attach `HpServer` with your own `ExternalScreen` and `EncoderFactory` for High Performance. |
| `vvv-apple` and `vvv-nvenc` | `configure_video` connects a host framebuffer to standard and NVENC High Performance video. |
| `vvv-nvenc-driver` | Shared NVENC API 13 bindings, CUDA primary-context retention and encoder session lifetime for HEVC and H.264. |
| `vvv-rdp` (`crates/ironrdp`) | `start_on`, `Receiver` and the input callback embed an RDP endpoint directly. Supply captured frames, cursor updates and guest input handling. |
| `vvv-desktop` | Shared frame, cursor, display layout, and takeover geometry types for producers and protocol adapters. |
| `vvv-session` | `ViewerSeat` coordinates control, resize preferences, observer views and ownership changes across protocol adapters. |
| `vvv-bridge` | Session-lifetime `vhost-user-gpu` and `virtio-input` daemon multiplexing scanouts, resizes, and input over `streamer.sock`. |
| `vhost-gpu` | Embedded `vhost-user-gpu` device server behind the `VenusBackend` boundary (and optional `VirglVenusBackend` fallback). |
| `venus-renderer` | Pure-Rust Venus Vulkan renderer implementing `VenusBackend` directly against host `libvulkan.so.1`. |
| `cuda-scanout` | Rust CUDA frame, NV12/fit kernels, and NVIDIA EGL-to-CUDA DMA-BUF importer. |

Use local Cargo path dependencies. These demo APIs may change. Cargo generates NVENC bindings in its build directory when compiling the SDK. The receiver CLI and SDK use the same server implementation. A runnable [embedding example](crates/combined/examples/embed.rs) starts the service with caller-managed shutdown.

## Remote desktop behavior

One Apple viewer and multiple RDP viewers can share a guest. The primary controls guest input and resolution. Observers see an aspect-fitted desktop and the primary’s cursor, and can click **Take control**. Guest DPI requests reach the virtual display; applying those requests to desktop UI is guest policy.

Both NVENC encoders default to 8 Mbps per stream. Apple HP supports opt-in HEVC 4:4:4 and viewer-selected 10-bit HDR. RDP selects AVC444 or AVC444v2 for capable clients. On RDP, `--avg-bitrate BPS` sets the initial and maximum CBR target. Sustained slow EGFX frame acknowledgements reduce it, and sustained fast acknowledgements allow recovery. On Apple High Performance, it sets the initial and maximum CBR target. Receiver feedback can lower the target as network conditions change. Supported GPU surfaces go directly to the encoder after device-side conversion. Software and legacy bitmap paths can use CPU copies.

Apple Standard mode negotiates Adaptive DCT (RFB 1011), zlib, or raw framebuffer updates in client preference order. Adaptive DCT uses CPU encoding and reduces high-frequency detail when sustained socket writes are slow. Detail recovers after sustained fast writes. Apple audio currently carries silence.

The combined receiver defaults to loopback. To test over a trusted LAN, pass `-- --listen HOST_IP:5990`. Apple uses TCP 5990 for control and UDP 5992/5994 for media. RDP defaults to TCP 3389. Apple accepts arbitrary credentials only with `--dev-login`. Configure an SRP verifier with `vvv set-password --session NAME -- --user USER` for password verification. RDP accepts development connections without credentials even when Apple uses SRP. The workspace launcher preserves the RDP-only mode’s all-IPv4 bind. Pass `-- --listen [::]:5990` for a dual-stack address. All three modes use the same receiver executable.

Protocol details are in the [RDP notes](crates/ironrdp/README.md) and [Apple notes](crates/apple/README.md).

## License

Original vvv code is available under the [MIT License](LICENSE). Upstream components, vendored files, and upstream portions of patches retain their respective terms. See the [third-party source notes](docs/third-party.md).
