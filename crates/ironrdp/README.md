# RDP receiver

Build with `./build.sh`. Start the shared receiver with `vvv serve --protocol rdp --session demo --cuda -- --nvenc` and boot the guest with the same session name. Use `--protocol both` to include Apple Screen Sharing. The shared receiver derives the input and control socket paths from the frame socket directory.

The default RDP port is 3389. Additional viewers can observe the desktop and click **Take control**. This development endpoint uses TLS with a per-process self-signed certificate and accepts clients without credentials.

Clients with the RDP graphics channel receive changed rectangles encoded with lossless ClearCodec. All rectangles from one capture share one pair of EGFX frame markers. A new surface receives a full repaint. Other clients receive bitmap updates. The receiver forwards the initial client size and Display Control requests to crosvm, and sends a new desktop size when a frame arrives with the changed geometry. Pass `--nvenc` (alias `--h264`) to send H.264 when the negotiated EGFX capability set enables it. Full-chroma clients receive AVC444, with v2 packing when the client also offers the 10.1 capability. Each update carries two consecutive H.264 pictures in one EGFX frame. The full-chroma path reads GPU frames back for CPU packing. AVC420 retains its direct GPU path. The Rust `yuv` crate converts captured BGRA to limited-range BT.601 NV12 with its ARM NEON backend on AArch64. The encoder opens the CUDA and NVENC driver libraries at runtime and uses NVIDIA's native API. Its H.264 sequence header omits optional video-signal metadata for Windows App compatibility. Encoded dimensions are aligned to 16 and the RDP region mask selects the visible desktop. The receiver keeps one encoder per active session and surface, with zero-delay encoding and EGFX frame markers. With H.264 enabled, initial and subsequent guest size requests round each odd dimension up by one pixel. If the captured desktop still has an odd dimension, the receiver uses ClearCodec for that surface. The receiver selects the codec again on resize. Incompatible EGFX clients and encoder failures use ClearCodec. RDP-only mode defaults to ClearCodec. Dual-protocol mode defaults to NVENC. The receiver log records the negotiated mode for each surface.

The IronRDP crates are pinned together at upstream revision e0727394, which corrects the AVC region bounds used on the wire. The streamer uses the upstream source directly.

The native backend builds against the NVIDIA header from `nv-codec-headers` tag `n13.0.19.0` in `vendor/nvenc`. Encoding requires a driver supporting NVENC API 13.0.

### CUDA scanout on Linux

Supply `--cuda` on the workspace receiver and guest commands. The crosvm binary needs the presenter hook and the `gpu,virgl_renderer` features.

On each supported primary scanout the receiver allocates a pitched CUDA buffer. The presenter maps the virgl GL texture, copies it into that buffer, synchronizes and closes the IPC mapping. The receiver retains the frame through NVENC completion. Its log reports `IronRDP submitted CUDA IPC AVC420` when the first GPU frame enters a new H.264 surface. Cursor updates still use Wayland. Unsupported scanout formats use the existing Wayland pixel path, and legacy bitmap and ClearCodec clients can read back a GPU frame.
