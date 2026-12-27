# macOS virtual trackpad investigation

A host on Linux can deliver phased scroll, momentum, pinch and rotation to
macOS through Apple's paravirtual HID bridge. A disposable macOS 27.3
(26C62) guest accepted all four through its built-in services. No custom
guest agent or USB trackpad was present. The initial replay exercised
the VMM-to-guest interface. Later tests used live viewers and a separate
disposable Mac for controlled replays through the bridge.

## Which device

[Apple's Mac trackpad configuration](https://developer.apple.com/documentation/virtualization/vzmactrackpadconfiguration)
targets macOS 13 and later. [Apple's WWDC22 demonstration](https://developer.apple.com/videos/play/wwdc2022/10002/?time=683)
specifically mentions pinch and rotation. [UTM](https://github.com/utmapp/UTM/blob/main/Configuration/UTMAppleConfigurationVirtualization.swift)
uses that API on Mac hosts. The API leaves the guest transport private.
The [vphone hardware survey](https://lakr233.github.io/vphone-cli/research/Host/hypervisor_paravirt_accelerators_and_usb.html)
independently identifies the PCI function and its HID roles.

| Device observed on 26C62 | Role |
| --- | --- |
| AppleVirtIOInputTrackpad | The former virtio tablet exposed mouse buttons and absolute X/Y. |
| AppleVirtualPlatformHIDBridge | Apple's dedicated VirtIO PCI device, vendor `106b`, device `1a04`. The guest creates an AppleVirtualPlatformHIDInterface and starts its own /usr/libexec/AppleVirtualPlatformHIDBridge. The system service delivers serialized HID events. |

The guest's AppleVirtualPlatform.kext personalities, the VM service's
AvpHidTrackpad and AvpHidBridgeDevice types, and a successful test boot
agree on the bridge. The probe advertised the same vendor and device as
its PCI subsystem ID. Both VirtIO queues activated with VERSION_1.
The initial probe kept the existing USB mouse and keyboard alongside the tablet.

## Observed interface

These are build-specific observations and working test values. Apple's
public API does not specify this wire format.

* Queue 0 carries device-to-guest events. The guest posted four receive
  buffers of 2048 bytes. Queue 1 carries guest commands, including property
  updates. Each event begins with a one-byte service index and one-byte kind.
* Kind 1 attaches a service. Following the header, send little-endian u16
  vendor and product, u32 usage page and usage, and a null-terminated IOKit
  XML dictionary. Service 0 with vendor `05ac`, product `8106`, page 1 and
  usage 2 worked. These are the test IDs. The probe set Product to
  "Virtual Trackpad", HIDScrollResolution to `400 << 16`,
  HIDSupportsScrollAcceleration to false and DeviceUsagePairs to mouse
  and pointer. The built-in service appeared in `hidutil list`.
* Kind 2 carries an IOHIDEvent data record. The test used a 28-byte
  queue header with timestamp and sender zero, followed by flattened
  event records. Scroll, scale and rotation each used a 28-byte record with
  signed 16.16 coordinates. The phase occupies the top byte of the record
  options. The guest's own serializer supplied reference layouts.
  [Apple's HID event service source](https://github.com/apple-oss-distributions/IOHIDFamily/blob/main/IOHIDFamily/IOHIDEventService.cpp)
  also illustrates packing phase and momentum and passing zero-delta boundaries.

| Source | Observed mapping |
| --- | --- |
| Screen Sharing subtype 11 | Scroll type 6, with a second accelerated scroll record as its child (option bit 16). Phase values 128, 1, 2, 4, 8 match the HID phase field. Wire momentum 1, 2, 3 mapped to 0x20, 0x10, 0x40 respectively in that field. |
| Subtype 3 | Scale type 7. Send each incremental magnification on Z. Use the wire value before the existing cumulative transform. |
| Subtype 5 | Rotation type 5. Convert incremental degrees to radians on Z. |
| Subtype 8 | The direct path ignores raw pan. Sending it as a second wheel would double the motion. |

With natural scrolling enabled on the test guest and inverted-from-device
set in the recording, the probe used the opposite sign of the received
point values on both axes. For a received point delta `p`, the parent used
`-p * 65536` and the child truncated `-p * 65536 / 10` toward zero. Rounding instead could turn
a one-point movement into two. This is an empirical mapping for this
configuration. Validate the raw parent, client inversion flag, natural
scrolling off, and iPadOS separately before generalizing it.

## Measurements

An AppKit window on the disposable Mac reported its own events. The
replay used captured Apple Screen Sharing values and interarrival times.
The test used a separate local page in Safari and a synthetic turn.

| Check | Result |
| --- | --- |
| Gentle input | Three consecutive one-point movements arrived on each axis in both directions. A drag without a momentum tail produced no extra inertia. |
| Eight recorded flicks, scroll records only | All eight delivered begin, change and end of momentum. Summed momentum deltas matched the capture on both axes for all eight. |
| Drag distance | At capture timing, one of eight drags matched exactly. With a minimum 12 ms gap between last motion and lift, seven matched. The other differed by two vertical points. A 6 ms gap at both boundaries gave one exact match. |
| Move the pointer to a second window on momentum begin | All 44 momentum events stayed in the first window. The next swipe went to the second. Both windows belonged to one AppKit process. |
| Recorded pinch out and in | All 51 incremental values matched in AppKit. Safari's visual viewport went from 1× to about 3× and back to 1×. |
| Synthetic turn | 12.5°, 6.25°, −3.125° and lift arrived in order, each within 0.001°. |

The drag mismatch is concentrated where a movement and lift arrive
together. AppKit can combine samples. The test does not isolate the exact
stage that changes the sum. Treat the 12 ms interval as an experiment.
An early probe with an extra digitizer wrapper ran out of receive buffers
once and lost a momentum begin. The live device omits that wrapper and
waits for a complete receive buffer before consuming the next sample.

## Guest integration

The [standard input devices](../crates/vmapple/README.md#keyboard-and-pointer-input)
share one Apple virtual HID bridge. The VMM announces the following
services on the event queue.

| Index | Service | Event |
| --- | --- | --- |
| 0 | Virtual Trackpad | Scroll, momentum, magnify, rotate |
| 1 | VVV Keyboard | Key press and release |
| 2 | VVV Mouse | Relative pointer, buttons, wheel detents |
| 3 | VVV Absolute Pointer | Absolute pointer and buttons |
| 4 | VVV Touchscreen (optional) | Direct multitouch digitizer |

The two pointer services share a button encoding. The absolute pointer sets
the absolute flag on both the queue element and the pointer record. It maps
each axis from 0…32767 to normalized 16.16 coordinates and retains the last
position for button changes. Secondary and middle buttons use evdev order.

The [touchscreen](../crates/vmapple/src/virtual_hid/touch.rs) attaches with
usage page 13, usage 4 and the panel's `displayUUID`. Each protocol B frame
with contact changes produces a hand record and finger children. Slot numbers
map to one-based identities. A reused slot first sends a lift at its last
position. With all 11 contacts the complete message uses 1278 bytes of the
guest's 2048-byte buffer. The guest initially posts four buffers. The VMM
keeps the fifth attach message queued until a buffer returns.

One trial with 16-entry queues enumerated the PCI device but failed to
start the HID service. With 256 entries per queue, the descriptor tables
occupied full pages and two cold boots of the release build passed the
AppKit checks. We did not capture ring addresses on the failed boot.

The [VMM](../crates/vmapple/src/virtual_hid.rs) connects the input
sockets after the first guest property command. It acknowledges subsequent
commands without applying property changes. When guest buffers run out,
it keeps complete pending records and stops reading the sockets. Each
socket has independent framing. The VMM introduces no deliberate gap
between motion, lift and momentum.

The bridge selects the gesture protocol with `DISPLAY_FLAG_MAC_GESTURES`
from startup and drops samples while the service is unavailable. The
VNC streamer forwards phased point scrolls and momentum and keeps pinch
and rotation incremental. It ignores the paired raw pan.

On a disposable 26C62 desktop, AppKit received typing, modifier changes,
key repeat, dragging and all five buttons without the USB keyboard or
mouse. Both axes preserved discrete clicks and unphased precision input.
The latter uses the same two scroll records as phased input, with phase
zero and eight evdev high-resolution units per point. A 15-point sample
and a single click remained distinguishable in AppKit. See the
[encoder](../crates/vmapple/src/virtual_hid/event.rs) for the record layouts.

With touch enabled, macOS 27.3 reported matching panel and digitizer UUIDs
and AppKit reported touch capability 1. Touch taps opened the Apple menu at
3840×2160, 2752×2048, 1984×1344 and again at 3840×2160. Absolute pointer
error stayed under 0.04 logical points per axis at four interior targets per mode.
Safari registered button taps, one-finger scrolling and a two-finger spread
from 1× to 3×. With touch disabled, AppKit reported capability 0 and the
other four services still worked.

In the eight scroll-only replays at captured timing, vertical finger
travel totaled 239 points in absolute values. AppKit reported 188.
All 1,380 vertical points of momentum were preserved. The shortfall was
2–12 points for the seven affected swipes, or 0–4.2% of the full travel
across all eight individual flicks. Drags without inertia need a separate
test. These are measurements of the disposable Mac on this build.

## Live viewer comparison

Apple Screen Sharing worked in the live Safari test without any added
delay. All eight replayed Apple flicks carried movement on the first
momentum packet. The iPadOS hardware trackpad capture also included
momentum, but its first packet carried zero points on both axes.

On replay, AppKit received all 342 and 175 vertical points of momentum
from two iPad flicks. Safari stopped near lift for both. Delaying the
empty momentum begin by 9 ms did not restore coasting. Marking the first
moving sample as begin instead restored coasting on both flicks,
including when it was sent immediately after lift. These are observations
on this guest build.

For a viewer synthesizing momentum, emit subtype 11 with scroll phase 0
and momentum phase 1 on the first nonzero **point** delta. Send subsequent
updates with momentum phase 2 and finish with 3. If the sequence ends
before the first moving sample, omit the whole sequence. The direct path
forwards the supplied phases and deltas unchanged. It also forwards
incremental pinch amounts independently of the gesture mask.

## Limits and follow-up checks

* The interface is private. Verify device discovery and gesture delivery
  on other guest builds and across login, sleep and wake.
* The test used natural scrolling on the guest. Check both preference
  settings and cross-application momentum routing. The current message
  carries points and phases, omitting fixed-line values and inversion flags.
* Measure slow drags without inertia and test retouch during
  momentum. The live implementation keeps adjacent motion and lift together.
* The VMM waits for guest buffers. A prolonged stall can still fill the
  bridge's bounded socket queue and cause it to discard new packets.
