# Apple Screen Sharing streamer (`vvv-vnc`)

`vvv-vnc` (`crates/vnc`) sends the guest's active scanout through `apple-screen-sharing` using NVIDIA NVENC HEVC video (4:4:4 by default with automatic GPU fallback to 4:2:0) and live/silent AAC-ELD audio. With Dynamic Resolution enabled in Screen Sharing, the primary viewer sets the virtual display resolution (rounded up to an even pixel size for HEVC), DPI, and refresh rate (`24–120 Hz`, capped by `--max-fps`). `vvv-bridge` keeps the guest's `vhost-user-gpu` and virtio input sockets open for the VM lifetime and multiplexes scanouts, resizes, seat ownership, and input over `streamer.sock`, so `vvv streamer NAME restart vnc` restarts `vvv-vnc` without restarting the guest or disturbing `vvv-rdp`.

Build with `./build.sh` and launch a session supervised by `vvv`:

```sh
./target/debug/vvv up mac -P kde --streamers vnc --dev-login --bind 192.0.2.10
```

Open `vnc://192.0.2.10:5990` in Screen Sharing and select **High Performance**. With `--dev-login`, `vvv-vnc` offers SRP (`36`) with DH (`30`) fallback using `user` / `pass`; for custom credentials, run `vvv set-password mac --user vvv` and omit `--dev-login`. TCP 5990 carries session control; UDP 5992 and 5994 carry video and audio. You can also run `./target/release/vvv-vnc --socket .local/sessions/mac/streamer.sock --dev-login` directly for standalone debugging.

By default, `vvv-vnc` imports each linear `AB24`/`XB24` (`AR24`/`XR24`) DMA-BUF scanout directly into CUDA via `cuImportExternalMemory` and converts each HEVC tile on the GPU for NVENC. Pass `--shm` on `vvv up` to explicitly select CPU SHM scanout capture, `--apple-420` to force HEVC 4:2:0, or `--apple-hdr` to offer 10-bit Display P3 / PQ HDR alongside SDR.
