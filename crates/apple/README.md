# Apple Screen Sharing receiver

This receiver sends the guest's active scanout through `apple-screen-sharing` using NVIDIA NVENC HEVC 4:2:0 video and silent AAC-ELD audio. The example guest starts at 1280×720@60 Hz. With Dynamic Resolution enabled in Screen Sharing, the primary viewer sets the virtual display resolution (rounded up to an even pixel size for HEVC), DPI, and refresh rate (`24–120 Hz`, capped by `--max-fps`). The optional KDE example applies that scale with `kscreen-doctor` on display changes, so a 2× Mac window gets 200% desktop scaling; when RDP takes control, it restores 100% and `60 Hz` (capped by `--max-fps`). The server reports logical points and backing pixels separately, including when the Mac is observing on an aspect-fitted canvas. `vvv-bridge` keeps the guest's `vhost-user-gpu` and virtio keyboard/tablet sockets open for the VM lifetime and multiplexes scanouts, resizes, and input with the receiver over `streamer.sock`, so `vvv serve` can be restarted without restarting the guest. Standard RFB updates are event-driven on new scanouts, and High Performance encoding/pacing adapts to the live refresh rate.

Build with `./build.sh`. Start the receiver and guest in separate terminals. Replace the example listener address with a trusted LAN address.

```sh
./target/debug/vvv serve --protocol apple --session mac --dev-login -- --listen 192.0.2.10:5990
./target/debug/vvv guest --session mac --example kde
```

Open `vnc://192.0.2.10:5990` in Screen Sharing and select **High Performance**. For password verification, run `vvv set-password --session mac -- --user vvv` and omit `--dev-login` when serving. TCP 5990 carries session control. UDP 5992 and 5994 carry video and audio. Session files live under `.local/sessions/mac`.

The Rust receiver connects to `vvv-bridge` (`streamer.sock`) to receive guest DMA-BUF scanouts (or SHM frames when `--shm` is passed explicitly), sends display resize and virtio-input requests back through the bridge, and encodes HEVC through the NVIDIA driver. Audio is a 48 kHz stereo AAC-ELD silence track. Each 10 ms packet carries the same 160-byte reference access unit with a fresh RTP sequence number, timestamp and authentication tag.

The protocol and transport live in `apple-screen-sharing`. The `vvv-nvenc` crate supplies the HEVC strip encoder. Both video encoders use `vvv-nvenc-driver` for the generated NVIDIA bindings and driver session lifetime. The `vvv-combined` process runs natively and loads the host driver libraries.

By default, the receiver imports each linear `AB24`/`XB24` (`AR24`/`XR24`) DMA-BUF scanout once directly into CUDA via `cuImportExternalMemory` (`CU_EXTERNAL_MEMORY_HANDLE_TYPE_DMABUF_FD` on GB10), blits it into a device-local frame after waiting on `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`, and converts each HEVC tile to BT.709 NV12 on the GPU for NVENC. Standard framebuffer requests can read back the GPU frame. There is no automatic fallback to CPU copies; pass `--shm` on `vvv serve` and `vvv guest` to explicitly select CPU SHM scanout capture via `vvv-bridge`.

Pass `-- --apple-444` to select NVENC HEVC 4:4:4 for a compatible HP viewer. This mode uses CPU conversion of the captured pixels and requires NVENC HEVC Range Extensions support. The default 4:2:0 path retains device-side conversion.

Pass `-- --apple-hdr` to offer HDR alongside SDR. An HP viewer selects HDR by requesting the HDR flag on its preferred virtual display mode and offering HDR media support. The receiver encodes 10-bit HEVC with Display P3 primaries, SMPTE ST 2084 transfer and limited-range BT.709 YCbCr. Use both `--apple-hdr` and `--apple-444` for 10-bit 4:4:4. Changing display mode renegotiates media.

For native HDR highlights, an embedded producer can supply `DmabufBuffer::from_p3_pq10` with packed A2B10G10R10 values. With crosvm, set `VVV_CUDA_P3_PQ=1` on the receiver **only when its compositor produces full-range Display P3 PQ**. The DMA-BUF importer accepts AB30, XB30, AR30 and XR30 scanouts under that explicit color contract. Format alone cannot identify a transfer function. SDR desktops are converted to PQ with reference white at 203 cd/m². Enabling the receiver option does not configure HDR inside the guest. The stock KDE fixture has been tested with SDR input.
