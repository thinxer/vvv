# Apple Screen Sharing library

This directory contains the parts of WayShare used by vvv for Apple Screen Sharing, maintained as ordinary workspace source. The import is derived from [WayShare commit 257791a](https://github.com/wesleygrimes/wayshare/tree/257791a461fb1d30ab000a5ff6e5a64134216116). That revision records provenance. Cargo reads this directory directly.

- `rfb/` implements the session and control wire protocol, authentication negotiation, standard framebuffer updates, and cursor messages.
- `hp/` implements High Performance media negotiation, packetization, SRTP and RTCP.
- `server/` and `server.rs` connect protocol sessions to the host-provided display and the media pipeline.
- `encode/` defines the HEVC strip layout, encoded outputs and encoder factory interface. The host implements `FrameBuffer`, `ExternalScreen` and `EncoderFactory` for its own buffer type. The server and encoder share an owned reference to each frame, and coded frames are delivered through `VideoEncoder::set_stream_output`.

All module paths above are relative to `src/`. Run `cargo test --locked -p apple-screen-sharing` from the workspace. Protocol fixtures are under `tests/fixtures`.

WayShare-derived code retains the upstream Apache-2.0 license. The import incorporates vvv changes to external capture, Retina display and refresh-rate negotiation, cursor and input handling, viewer admission, media feedback, NVENC strip streaming, event-driven RFB delivery, adaptive framerate/refresh pacing, packet sizing, and dual-stack media. The upstream license and third-party notices are included alongside this file. See the repository’s [third-party notes](../../docs/third-party.md) for the silence reference asset.

## Video pacing

[RateController](src/hp/ratecontrol.rs) accepts timestamped receiver reports, frame acknowledgements and socket samples. The media loop publishes a single `RateDecision` for each feedback batch. Loss and queueing share a cooldown so reports about the same congestion event cannot repeatedly cut the rate within one round trip.

Standard sessions start at up to 8 Mbps. When a desktop uses less than 70% of its encoder target, the sender can still ramp toward 20 Mbps within the configured cap. This requires a current receiver bandwidth estimate, advancing loss-free reports spanning at least two seconds with RTT below 10 ms, and recent frame acknowledgements below 20 ms. Once the path qualifies, reports may lack a usable RTT sample as long as they keep advancing without loss and frame acknowledgements stay fast. A measured RTT of 20 ms or more ends qualification.

While `light_probe_eligible=true` in the five-second `HP stats` log, a low receiver estimate or rising one-way delay alone won't collapse this budget. The encoder and pacer get temporary headroom without generating extra traffic. Once demand rises, busy probes need timely delivery to renew that headroom. Stale feedback, stalls, loss and socket failures suspend the light-traffic probe. Low-bandwidth mode keeps its existing policy.

After the viewer acknowledges the latest video packet, the sender treats the quiet interval before the next update as idle time. Stall detection resumes with the first packet of the next update, even if the sender is still transmitting the rest of the frame.

When bandwidth repeatedly drops under load, the [estimator](src/hp/ratecontrol/bandwidth.rs) uses the 20th percentile of estimates from the last 10 seconds to limit video production. For example, a recurring 500 kbps trough gives the encoder 380 kbps after reserving 5% for pacing headroom and 20% of the remainder for overhead and frame size variation. The [packet sender](src/server/media.rs) can use brief peaks to finish a large frame. Original packets and repairs share one token bucket.

[FramePolicy](src/hp/stream.rs) allows another encode when the current frame has at most 20 ms of estimated transmission time left. Repeated slow inter frames temporarily lower the frame rate. The [NVENC backend](../vnc/src/nvenc/encoder/nvidia.rs) also limits inter-frame quality at low bitrates on single-picture streams to reduce bursts.

Run `cargo test --locked --release -p apple-screen-sharing --lib -- hp::ratecontrol hp::stream` for the deterministic controller and scheduling tests. On an NVIDIA host, `cargo test --locked --release -p vvv-vnc low_rate_window_motion -- --ignored --nocapture` reports encoded frame sizes at 30, 20 and 15 fps.
