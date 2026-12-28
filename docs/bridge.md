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

The frame flags identify BGRA, NV12, NV12 for AVC, planar YUV444 or
`Bt2020Pq10` (11). Each `Bt2020Pq10` pixel occupies one little-endian 32-bit word
with red in bits 0–9, green in 10–19 and blue in 20–29. The top two bits
are zero. The channels use BT.2020 primaries, D65 and full-range PQ.
C1 desktop white (EDR 1.0) is 100 cd/m², or code 520 in each channel.
Bitmap readers tone-map these pixels to SDR on replay. [Grid and
Observe](mux-observe.md) preserve the original PQ codes at native size.
CUDA filters scaled HDR previews in linear light. Only SDR previews
tone-map these samples to sRGB.

Format 9 previously carried Display P3 PQ. Readers reject that code to
avoid misinterpreting the primaries. Update C1, the macOS bridge and
all its readers together, including muxes that only show SDR previews.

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

While a preview is visible, its capture can reuse up to four read-only
mappings of sealed buffers. The mux validates each incoming descriptor
and matches the device, inode and visible byte length. A cached mapping
uses a separately opened file description so it holds no reader lock.
Only a live frame lease allows access to its pixels. Hiding the last
view of that preview discards the cache. A frame already in use retains
its mapping and lease until the last reader finishes.

## Precision scrolling

A streamer marks a continuous scroll by prefixing a tablet input report
with [`SCROLL_GESTURE`](../crates/bridge-proto/src/input.rs) (`EV_MSC`,
`MSC_GESTURE`, value 1). The rest is a normal high-resolution wheel report
with one or both axes, any accumulated whole steps and a trailing `SYN_REPORT`.
A 15-point scroll and a physical click can both be 120 units. The prefix
lets the bridge distinguish them without guessing from speed.

After seat arbitration the bridge routes ordinary wheel input to the relative
mouse on `mouse-rel.sock`. The pointer on `mouse.sock` handles absolute
coordinates and buttons. When a VNC pointer report includes both pointer
and wheel events, each device receives its part with its own `SYN_REPORT`.
Older streamers can keep using the same tablet messages.

Apple Screen Sharing can send both a raw pan (EventMessage2 subtype 8) and
a point scroll (subtype 11) for one swipe. The [macOS virtual trackpad](#macos-virtual-trackpad)
uses the phased point stream alone. On Linux, VNC forwards the first
begin and prefers raw finger travel for a connected trackpad so the guest
can apply its own acceleration. The picker and Linux wheel fallback use
points. Sending both begins to a trackpad can cancel the swipe.

VNC uses eight wheel units per point for the mouse and reconstructed
Linux contacts. For phased Linux gestures it adds a second `MSC_GESTURE`
after `SCROLL_GESTURE`, encoding [`ScrollPhase`](../crates/bridge-proto/src/input.rs).
The Linux bridge sends these gestures to the trackpad if connected.
Otherwise it strips the markers and sends the client's scroll and
momentum deltas to the [virtio mouse](../guest/virtio-mouse.json).
For VMApple the supervisor passes `--vmapple` to the bridge. This preserves
the continuous marker on unphased wheel input. The [shared HID device](../crates/vmapple/src/virtual_hid.rs)
sends these precise deltas to the trackpad and discrete clicks to the mouse.
The distinction survives even when a sample equals a full detent.

RDP has no finger phases. The streamer marks the report as continuous
when either axis includes a fraction of a detent (120 units per detent).
Whole detents leave the fractional remainder intact. Both report types
use `mouse-rel.sock` regardless of the last pointer movement mode.

Linux exposes these reports as high-resolution wheel motion. In the Arch KDE
test image, libinput combined the first two one-point samples after idle and
preserved the total distance. Apps that consume only whole clicks can still
scroll in steps.

### macOS virtual trackpad

VNC drops phased scrolling and guest gestures until the first display
config identifies the input route. The VMApple bridge always sets
`DISPLAY_FLAG_MAC_GESTURES` (16) and leaves `DISPLAY_FLAG_TRACKPAD` clear.
This selects the [virtual trackpad](../crates/vmapple/README.md#virtual-trackpad) protocol
throughout the session, including while the guest HID service is offline.
Only the VMApple bridge binds `virtual-trackpad.sock`.

The primary viewer sends one 16-byte [MacGesture](../crates/bridge-proto/src/mac_gesture.rs)
per `TAG_INPUT` with device 6. Scroll carries signed point deltas and
separate finger and momentum phases. Magnification carries a fractional
change and rotation carries degrees, both incremental. The bridge validates
and forwards samples in order without reconstructing contacts or delaying
lift. The VMM encodes HID records. Losing control cancels open gestures
and ends active momentum. A streamer disconnect also releases held inputs.

The bridge drops gesture packets while the guest HID service is absent
and discards phased tablet reports from older streamers. It never replays
missed input on reconnect. Unsupported gestures, including Smart Zoom and
swipe, produce no guest key or button events. The mux handles its own
navigation before forwarding input.

The same PCI function handles the keyboard, absolute pointer, relative
mouse and optional [touchscreen](../crates/vmapple/README.md#experimental-multitouch).
The VMM connects the input sockets after the guest opens the HID service.
All input depends on that service. Each socket retains its own framing.

### Experimental Linux trackpad

Set `VVV_LINUX_TRACKPAD=1` when starting a Linux guest to attach a separate
crosvm `multi-touch-trackpad` on `trackpad.sock`. Use the matching supervisor,
bridge and VNC streamer (including the VNC mux if connecting through it).
Adding or removing the device requires a guest restart. The guest needs
two-finger scrolling enabled. A guest agent is unnecessary.

The Linux bridge converts wheel motion into finger motion on both axes.
With natural scrolling enabled on the client and the guest touchpad,
dragging down or right moves the content down or right. Turning off
natural scrolling on the guest touchpad reverses both directions.
The mouse wheel has its own setting. In GNOME, check **Settings →
Mouse & Touchpad → Touchpad → Natural Scrolling**.

The bridge translates phased VNC scrolling into two contacts moving
together. It ends a drag on lift, cancellation, loss of control, disconnect,
or 500 ms of inactivity. The first momentum sample also ends a drag
if needed. While the trackpad is connected, the bridge drops client
momentum deltas so the guest application can provide its own inertia. Physical
wheel clicks, unphased motion, RDP, cursor buttons and direct touch
keep their original paths. Older VNC streamers send unphased motion.

A zero-motion begin (including `MayBegin`) puts two fingers down at rest
so applications can stop a fling. After a raw pan lifts, VNC ignores
the accompanying point stream's momentum on a connected trackpad. Apple
can report a new contact directly. For a point-only client like the tested
Marionette build, the end of momentum after a drag also puts two fingers
down. Marionette sends the same momentum end for a retouch and for
natural decay, so either can stop guest inertia.
The bridge keeps the contacts down for at least 260 ms to avoid a two-finger
tap. A new swipe during that interval reuses the contacts.

When the trackpad connects, the bridge sets `DISPLAY_FLAG_TRACKPAD` on
the streamer display config. Only then does VNC send `InputDevice::Trackpad`
with a single eight-byte `TrackpadTransform` (little-endian f32 scale and
counterclockwise degrees relative to gesture start). Apple Screen Sharing
sends incremental magnification (mask 0). VNC multiplies successive
`1 + delta` factors, including the last increment on lift. For compatibility
with the tested iPadOS Marionette client, VNC treats mask 4 as a total
since touchdown. This assumption comes from the observed values on the
wire. Incremental senders should use mask 0. Both the picker and guest
receive the cumulative value. VNC adds incremental rotation
deltas, including consecutive identical increments. Zero scale ends
the gesture. Pinch and rotation share the same two contacts, centered on the
pad. Finger spacing is proportional to the requested scale.

The bridge combines near-simultaneous updates and lifts on cancellation,
lost input or disconnect. Without the flag, VNC keeps Ctrl+wheel for pinch
and ignores rotation. Mux gestures that begin in the picker stay local.

The contacts are reconstructed from deltas. The device has finite travel
and libinput can ignore very short flicks. To verify, record a vertical
and horizontal drag with `libinput debug-events` in the guest. Expect
`POINTER_SCROLL_FINGER` and a stop on lift, without wheel or button events.
After the client ends momentum, look for a two-finger `GESTURE_HOLD_BEGIN`
and `GESTURE_HOLD_END` if the fingers stay still.
Check fling behavior separately in a native Wayland browser. For pinch,
rotation or both together, expect two-finger `GESTURE_PINCH_UPDATE` events
with changes in scale or angle, without cursor motion or wheel clicks.
The compositor and app decide which gestures to act on.

## Subscriptions

The first command on `streamer.sock` must be `Subscribe`.

- A **viewer** receives pushed frames. It can join a seat and request a
  native format. Producers advertising `DISPLAY_FLAG_VIDEO` receive the
  common viewer preference, defaulting to BGRA when preferences differ.
- A **preview** receives display configuration and buffer lifecycle
  events. It can only request frames. It has no seat, audio, cursor,
  clipboard, input or format preference.

C1 advertises live range switching with `DISPLAY_FLAG_EDR` in the
display configuration. On capable connections an Apple viewer sends
`SeatHdr` (tag 29) with its viewer ID and negotiated HDR bit. The bridge
remembers each viewer's preference. Its format requests to C1 carry
`SCANOUT_FLAG_EDR` (bit 7) or `SCANOUT_FLAG_SDR` (bit 6) for the primary
viewer's negotiated mode. With no primary or while negotiation is pending,
both bits are clear and C1 keeps its current profile. A new boot starts in SDR.

The [Linux HDR prototype](linux-hdr.md) also advertises
`DISPLAY_FLAG_EDR` once the guest driver negotiates color scanout.
It leaves `DISPLAY_FLAG_VIDEO` clear. Range requests go to the desktop
helper over a separate Linux virtio-console port. The guest can choose
its own range. The committed scanout determines how to interpret pixels.
For Linux `ImportDmabuf`, flag bit 0 still selects optimal storage.
Bit 1 denotes BT.2020 RGB and bit 2 adds PQ. A change of color
interpretation requires a new buffer ID.

For C1 the low bits select the shared lease format independently. With only
previews attached the bridge requests packed PQ on capable displays.
An sRGB display substitutes BGRA. A mixed group of viewers can still
require BGRA without changing the guest display profile.

On the Linux producer link, `Present` always has the original 20-byte
payload. On the streamer link only, the bridge can append a little-endian
`u16` nominal SDR white in nits (1–10,000) to a BT.2020 PQ DMA-BUF
present. A 20-byte present means passthrough. A calibration change makes
the current PQ frame available again, including for pull previews. It
keeps the original presentation time and release descriptor. Upgrade
all readers together before using this 22-byte form.

The Linux console backend connects `org.vvv.display.0` to
`display-control.sock` in the session directory. The desktop sends
one to five ASCII decimal digits followed by LF. Zero requests native
levels. The helper reports on open, on change and every three seconds.
The bridge drops malformed reports and clears calibration on disconnect
or after 12 seconds without a report. This also covers logout while
the console backend stays connected.

The bridge replies to each report and sends changes immediately.
Each ASCII byte is an independent command. `0` leaves the current
range alone, `1` requests SDR and `2` requests HDR. The bridge sends
`0` while color scanout is unavailable, a viewer is negotiating or
the seat has no controller. The clipboard port is independent.

Each preview has at most one outstanding request. The bridge tracks
changed display IDs per connection, so a queued update always uses the
latest completed frame when sent. `Next` waits for a change since the
last delivery. `Replay` also accepts the current frame on an idle display.
`Pause` cancels a pending request. The bridge echoes it after any frame
already in transit, allowing a quick resume to discard stale replies.
See [Observe](mux-observe.md) for page and visibility rules.
