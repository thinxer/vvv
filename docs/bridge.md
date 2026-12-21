# Bridge protocol v2

Rebuild the GPU worker, bridge, streamers and socket readers together.
Restart sessions and mux listeners to upgrade. Both socket endpoints
reject other protocol versions. The separate diagnostic `display.sock`
is unchanged.

## Scanouts

The [wire definitions](../crates/bridge-proto/src/protocol.rs) apply
to `scanout.sock` and `streamer.sock`. The eight-byte header carries a
tag, flags, little-endian version and payload length. Send the descriptor
with the first byte using `SCM_RIGHTS`.

| Scanout | Producer sends | Lifetime |
| --- | --- | --- |
| GPU | Import the buffer once, then send `Present` with its ID and an optional release descriptor | Keep the import until destroy and any release descriptor through the last read |
| CPU or native video | `ShmFrame` with a read-only memfd and exactly 20 bytes for display ID, width, height and timestamp in ns | The last close of the shared file description releases the slot |

The frame flags identify BGRA, NV12, NV12 for AVC or planar YUV444.
The bridge validates the descriptor, forwards the same storage to
readers, and retains one current frame per display for replay. It never
maps, copies or converts scanout pixels. Cursor images and audio have
separate messages.

`ScanoutRemoved` discards the display's replay frame. When the last display
goes away, the bridge also sends its removal to viewers joining before the
next present. This lets them blank the viewer canvas while keeping input
connected. A preview with no frame shows **Waiting for display**. Pending
preview requests remain valid for the first fresh frame.

The [C1 worker](../crates/pvg/README.md#bridge-protocol-v2) lends completed
GPU targets directly, including native video planes. It uses the same
bounded pool as Linux for CPU output or unshareable targets.
The diagnostic bitmap stream has its own socket.

With `--shm`, Linux copies the completed CPU image into a
[pool](../crates/bridge-proto/src/shm.rs) of at most four sealed memfds.
If all slots are leased, the producer retries the latest image and skips
intermediate updates. A slow reader can delay new frames until a slot
is released. Disconnecting releases unread descriptors too.

## Subscriptions

The first command on `streamer.sock` must be `Subscribe`.

- A **viewer** receives pushed frames. It can join a seat and request a
  native format. Producers advertising `DISPLAY_FLAG_VIDEO` receive the
  common viewer preference, defaulting to BGRA when preferences differ.
- A **preview** receives display configuration and buffer lifecycle
  events. It can only request frames. It has no seat, audio, cursor,
  clipboard, input or format preference.

Each preview has at most one outstanding request. The bridge tracks
changed display IDs per connection, so a queued update always uses the
latest completed frame when sent. `Next` waits for a change since the
last delivery. `Replay` also accepts the current frame on an idle display.
`Pause` cancels a pending request. The bridge echoes it after any frame
already in transit, allowing a quick resume to discard stale replies.
See [Observe](mux-observe.md) for page and visibility rules.
