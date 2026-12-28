# Observing a guest in the mux

Use **Observe** to check a running guest without changing its desktop.
For example, you can check a build from a phone without resizing the
guest to portrait, even when nobody else is connected.

Right-click a tile, hold one finger on it for 450 ms, pinch out on a tile,
or focus it with the arrow keys and press **Space**. On touch, the tile
depresses and a border starts filling after 150 ms. Moving away cancels
the hold.

The tile expands in place with a **Viewing** indicator. Lifting your
finger leaves the preview open. The Sessions header, guest name and
memory readings stay in place, and input stays local to the mux.

- Swipe left across the desktop or use the right arrow to see the next
  guest. Swipe right or use the left arrow to go back. With a mouse,
  click the arrows on either side. Browsing stops at the first and last
  guests.
- To return to the grid, pinch in, tap outside the tile, right-click
  again or press **Esc** or **Space**. Holding three fingers still for
  800 ms also works. The last guest you observed stays highlighted.
- To join the guest, tap or left-click the tile, pinch out, or press
  **Enter**. If someone else has control, they keep it until you choose
  **Take control**.
- **Disconnect** closes only your connection.

## Touchscreen grid pages

When there are more than nine guests, swipe left with one finger for the
next page or right for the previous page. Start on a tile or between
tiles. The grid turns one page on lift and stops at either end.

## Trackpad in Apple Screen Sharing

Point at a tile and spread two fingers to observe it. Lift both fingers
before spreading again to join. Pinch in to return to the grid. The mux
uses the tile under the pointer at the start of the pinch.

On a grid with multiple pages, swipe left with two fingers for the next
page or right for the previous one. In Observe, the same swipe switches
guests with the pointer anywhere in the viewer. Each swipe moves at most
one page or guest. Vertical scrolling, momentum and mouse wheel clicks leave
the selection alone. After joining, use three **Esc** taps to return to
the grid. New trackpad gestures go to the guest under the usual control rules.

## Trackpad in Windows App on iPadOS

Right-click a tile to observe it. Scroll horizontally with two fingers
to switch guests in Observe or turn grid pages. Click to join or
right-click again to return to the grid. For pinch navigation, select
**Direct Touch** and use the iPad screen. Pinching the physical trackpad
zooms the client locally.

RDP sends horizontal wheel movement without finger or momentum phases.
The mux groups events until a 140 ms pause and moves at most once per
group. A horizontal mouse wheel works the same way. Vertical scrolling
leaves the selection alone. Fresh scrolls after joining go to the guest.

## How it works

An ordinary secondary viewer can become the primary when the controller
leaves. Observe stays outside the guest's input seat, so it stays
read-only through that change. Anyone with the regular mux login can
still open the guest. Observe does not restrict account permissions.

The mux keeps one [preview connection](bridge.md) per guest on the
current page, shared by viewers in the same streamer. A hidden tile
keeps its GPU imports. Once the last viewer hides it, the capture
releases its frame and cancels any pending request. Hidden tiles do
no pixel reads, conversion or composition. The bridge still forwards
buffer lifecycle changes.

The grid requests updates at up to 10 Hz. Observe uses the lower of
the viewer refresh rate and the guest's frame rate limit. The first
request after a pause replays the latest frame even on an idle guest.
Subsequent requests wait for a change. The mux accepts native YUV
planes and leaves the encoder's format choice alone.

Grid and Observe follow each viewer's negotiated range. For an Apple
HDR viewer, the mux samples both macOS and Linux HDR desktops into a
BT.2020 PQ canvas. The grid, zooms and full-screen guests share the
same HEVC color tags. The mux converts controls and SDR tiles to BT.2020
PQ with 100-nit white.

On CUDA hosts, Grid, Observe and zooms use the same GPU filter. When
shrinking a desktop, each output pixel averages the source pixels it
covers, weighting partial pixels by area. Enlargements use bilinear
interpolation. Native HDR previews are filtered in linear light and
retain their exact 10-bit PQ codes at 1:1. Imported 8-bit CUDA arrays
use hardware bilinear sampling to combine up to four taps per lookup.
Without CUDA the existing bitmap renderer still uses point sampling.

For shared-memory previews on integrated GPUs with coherent pageable
access through the host page tables, the mux uploads each new mapping
once to avoid slow first-touch GPU faults. For later publications it
samples the current lease directly from that mapping. The kernel
finishes before the mux releases the lease. Other CUDA devices continue
to upload changed frames into a reusable device buffer.

During the 200 ms transition between Grid and Observe, the selected
desktop keeps its original resolution. On CUDA hosts the mux makes one
GPU thumbnail per neighboring preview at its starting grid size. The
neighbors fade away as they shrink from 3/8 to 1/8 of that size. This
keeps the filter from averaging a whole desktop into a single pixel.
Returning to Grid plays the same transition in reverse.

The mux uploads the painted controls when a canvas needs a new background.
It skips unchanged tiles already on that canvas without holding a guest
lease. GPU previews stay on the device through conversion to NVENC input.
The encoder can read one canvas while the mux draws on another.

SDR viewers get tone-mapped highlights from the same preview capture.
A range change repaints even a static preview before streaming resumes.
Previewing never switches the guest display to HDR. If the guest or
the shared capture is SDR, only SDR detail is available.

While browsing, the previous picture and caption stay together until
the new frame is ready. Arrows and swipes can change the target again.
Enter, clicks, taps and pinches started during the wait cannot open a
guest. Lift and spread again once the new picture appears. If the
selected capture closes or produces no frame within two seconds, the
mux returns to the grid.

The worker keeps the viewer's input sender and clipboard detached. The displayed
frame has no guest input coordinates. Both VNC and RDP save a selection
for reconnect through `Controls::current_guest()`, which returns no
guest while observing. Before joining, the mux checks the original guest's
identity, including the supervisor PID. If the guest has been replaced
under the same name, the mux returns to the grid.

## Verification

1. Observe an idle guest alone. Resize the viewer and try keyboard,
   mouse, touch and clipboard input. The picture should refit without
   any seat, display, input or clipboard commands reaching the bridge.
2. Keep another viewer on the grid. Both should share one preview capture
   in the same streamer. Attach a controller, then disconnect it. The
   observer should stay read-only throughout.
3. Try a quick tap, a drag and a long press on a tile. Check that a tap
   opens it, a drag cancels the action and a long press leaves the tile
   expanded after lift. Browse with swipes and arrow keys. Right-click
   to collapse, right-click to preview again and left-click to join.
   Verify the opening gesture never reaches the guest.
4. Drop the connection while observing, and separately restart a guest
   under the same name. Both cases should return to the grid.
5. Browse rapidly between idle guests. Check that pictures and names
   switch together, with no empty tile between them. Keep a full-size
   native video stream open and verify its format stays the same.
6. In Apple Screen Sharing, swipe between grid pages and verify that
   swiping past either end keeps focus in place. Spread two fingers over
   a tile and keep spreading through the expansion. Check that it stays
   read-only.
   Swipe across the preview, let it coast and check that only one guest
   changes. Pinch in to check the highlighted tile. Observe again, lift
   and spread to join. Verify that the opening pinch causes no guest
   zoom and that a fresh pinch works in the guest.
7. On a touchscreen with more than nine guests, swipe across a tile and
   lift. Verify that the grid turns one page without opening a guest.
   Swipe back from a gap between tiles and try a pinch on a tile.
8. In Windows App on iPadOS, right-click a tile and make two quick
   horizontal trackpad swipes. Check that each moves one guest and that
   vertical scrolling leaves the preview in place. Join a guest and
   verify that horizontal scrolling reaches it.
9. Show an idle HDR pattern with patches at 1×, 2× and 5× SDR white.
   Switch between HDR and SDR in both Grid and Observe. The first HDR
   frame should preserve the three PQ levels. In SDR the highlights
   should compress smoothly. Check that a second viewer keeps its own
   range and that neither preview switches the guest profile.
