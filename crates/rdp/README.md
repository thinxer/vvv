# RDP streamer (`vvv-rdp`)

`vvv-rdp` (`crates/rdp`, built over `crates/ironrdp` and `crates/rdp-server`) connects directly to `vvv-bridge` over `streamer.sock` for zero-copy DMA-BUF scanouts, audio, display resize/refresh-rate requests, seat arbitration, and virtio keyboard/tablet/mouse input. `vvv` supervises `vvv-rdp` alongside `vvv-vnc`, and `vvv streamer restart --rdp NAME` restarts `vvv-rdp` independently without rebooting the guest.

Build with `./build.sh` and start a session:

```sh
./target/debug/vvv up demo -P kde --dev-login
```

The default RDP address is `127.0.0.1:3389` (override with `--bind HOST_IP` or `--rdp-listen HOST_IP:3389` on `vvv up`, or invoke `./target/release/vvv-rdp --socket .local/sessions/demo/streamer.sock` directly). Additional viewers can observe the desktop and click **Take control**.

Run `./target/release/vvv-rdp --mux` to [choose a guest on one connection](../../README.md#choose-a-guest-on-one-connection). Mux checks `user` / `pass` in the RDP Client Info message over TLS. Disable NLA and send credentials at login. Tap **Esc** three times to return to the grid.

`vvv-rdp` defaults directly to NVENC AVC420 in GPU DMA-BUF mode (pass `--rdp-444` for experimental two-picture AVC444/AVC444v2, `--rdp-software` to force ClearCodec, or `--shm` on `vvv up` for CPU SHM capture). Incompatible EGFX clients and odd-sized fallback surfaces use ClearCodec automatically.
