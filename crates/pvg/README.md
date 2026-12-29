# Apple PVG unified-memory worker and replay

C1 boots a macOS desktop on the GB10. The [live worker](src/live.rs) owns
Apple PVG and IOSurface emulation, imports guest pages, and submits GPU
work through metal2vulkan with
[two-plane texture copies](../../tools/vmapple/pvg/experiments/alpha-blit.patch),
[GPU progress checks](#gb10-gpu-progress) and a [GB10 texture allocation fallback](#gb10-memory-compaction).
The [VMM](../vmapple) talks to a single PVG implementation. The
[standard build](../../tools/vmapple/build-pvg) installs C1 as
`.cache/vmapple/vvv-pvg` with the matching `crosvm-vmapple`.

## Boot a disposable desktop

Target macOS 27.3 or newer for current validation. Earlier measurements
are historical baselines.

Use a trusted, [prepared VMApple guest](../vmapple/README.md) on ARM64 Linux with KVM and Vulkan
host pointer import. The [launcher](../../tools/vmapple/pvg/desktop) looks
in this checkout for `.cache/vmapple/crosvm-vmapple` and the
[v2 bridge](../../docs/bridge.md) at `target/release/vvv-bridge`.
Override these with `--vmm` and `--bridge`.
The build prerequisites are listed below.

```sh
tools/vmapple/build-pvg
cargo build --locked --release -p vvv-bridge
tools/vmapple/pvg/desktop --strict /path/to/prepared-guest
```

The launcher reads the prepared firmware, bundle and ECID. It takes
shared locks on the disk and auxiliary storage, and runs the VMM in
disposable mode. To use an inactive copy of the storage with the same ECID
and OS build, add `--storage /path/to/copy`. Guest writes do not persist.
The launcher uses eight vCPUs, 8 GiB RAM, 60 Hz and offline networking.
Ctrl-C stops the VMM, worker and local bridge. It leaves private logs in
the printed session directory under `.cache/pvg-rt`. The serial log may
contain guest data.

While the guest runs, connect a local bridge client to the session's
`streamer.sock` for input, frames and cursor updates. The launcher opens
no network listener. In another shell, set `session` to the printed directory.
With FFmpeg available in the test environment, capture a frame with the
following command.

```sh
tools/vmapple/screen "$session" --png "$session/desktop.png"
```

The [output thread](src/live/output.rs) publishes the latest completed frame
to both the bridge over `scanout.sock` and one local reader on `display.sock`.
The local socket supplies packed BGRA without the separate cursor. The
worker offers 3840 × 2160 at boot. On macOS 27.2 this gives a 1920 × 1080
point desktop at 2× scale. The bridge accepts resize requests while idle.
C1 waits for the previous mode list to be acknowledged before posting
the latest request. It announces the actual frame size to the viewer.
The requested viewer rate can be lower than the guest refresh rate.
C1 uses leased frames for all remote output.

On display sleep (PVG command 9), C1 drops the current frame, sends
`ScanoutRemoved` and hides the cursor. It acknowledges swaps while asleep
without exporting them. The first present after wake restores the picture.
Opening the mux or requesting a resize leaves display power under macOS
control. A static desktop stays visible until macOS actually puts the
display to sleep.

For an existing test harness, set `root` to the checkout and run
`"$root/tools/vmapple/pvg/rt" serve pvg.sock` in a fresh private session
directory. Pass `--pvg-socket pvg.sock --pvg .` to the VMM. For input,
run the bridge in the same directory and add `--input-dir .`. The worker serves one VMM.
It keeps its pipeline cache in `.cache/pvg-rt/pipelines`. Set
`VVV_C1_TRACE=1` to log IOSurface layouts and individual texture copy
causes. The launcher flag `--strict` sets `VVV_C1_STRICT=1` to stop on any
rejected submission. Normally a rejected indirect submission faults its
FIFO and withholds the completion stamp until the guest resumes it. A
GPU execution error discovered after later work was queued ends the boot.
C1 cannot safely resume after that failure.

On client exit macOS can clear the entire object table while render
packets are still queued. On 27.3 a WebKit draw waited for resource
deletion stamp `0x885900` before reusing object 48. When that stamp
retired, the new descriptor was already gone. Separate captures showed
all 4,096 entries cleared and 34 or 35 pending resource deletions, some
blocked on the remaining draws. Faulting the execution queue in this
state triggered guest GPU restarts.

Outside strict mode, C1 treats a failed lookup as cancellation only for
an unsubmitted execution packet (67). A fresh table snapshot must show
that the missing entry is still empty. One resource FIFO must have
pending same-task deletes for every revoked declaration. When other
entries are still live, C1 also requires a delete for the missing binding.
If it is the only revoked ID, it must be a declared output with a
surviving input. A declared input may survive only when a declared
output has been revoked, the input buffer or texture is already
resident, its flags request no invalidation and the packet requires
no synchronization. A live declared output prevents cancellation.
The scan may pass another task's object list update. It stops at an
update to the current task because that update can recycle IDs.
Each delete must depend on this stamp or a later one on the same
execution slot. C1 logs the cancellation, drains prior GPU work
and retires the packet without rendering. It never recreates a missing
binding from an older allocation. Unreadable tables, incomplete evidence,
queries and GPU execution failures retain the normal error path.

Set `VVV_C1_PROFILE=1` to log cumulative timings and transfer counters
every 100 presents. Times are in microseconds and sizes in MiB. `exec`
covers indirect processing on the MMIO thread, `encode` includes commit,
and `wait` counts explicit completion waits. These intervals can overlap.
`gpu` sums the runtime's command-buffer timestamps, which omit some
backing transfers. `scan` covers display swaps. `over_mb` counts runtime
buffer/image copies and excludes explicit paging and socket traffic.

## Use C1 with a saved session

Build the VMM, worker and bridge from the same checkout. Use v2 streamers
and mux listeners. For a **stopped** session named `macos`, run

```sh
tools/vmapple/build-pvg
cargo build --locked --release --workspace
target/release/vvv up macos -d
```

This uses the saved writable disk and network settings. Shut down from
macOS before switching builds. A host-side `vvv restart` can cut guest
power. To try a different build, set `VVV_PVG_BIN` to an absolute worker
path. A detached session saves overrides for `vvv start`. Omit them on
`vvv up -d` to return to the installed binaries.

The [daemon](src/daemon.rs) binds `pvg.sock`, signals the readiness pipe
and starts a fresh worker for every boot. C1 always uses v2 leases.
By default C1 keeps the runtime's pipeline cache in
`renderer-home/pipelines` and the driver's cache in `renderer-home/.cache`
beside the executable. Rebuilding in place keeps both caches warm.
On disconnect or a supervisor stop, the dedicated worker gives
metal2vulkan up to two seconds to finish work and save the pipeline
cache. It then exits without running driver teardown on a live device.
The supervisor waits up to 2.5 seconds before terminating a stuck worker.
The offline replay runner shares one Vulkan instance across its checks
and waits for device teardown before returning, including on failure.

For builds in different directories, set `VVV_C1_CACHE` to the same
absolute directory in the workspace for compatible builds. The supervisor
keeps the pipeline cache there and sets the worker's `XDG_CACHE_HOME`
to its `driver` subdirectory. Temporary files still stay beside the
executable. The disposable launcher sets `VVV_C1_CACHE` to
`.cache/pvg-rt/pipelines` unless overridden. The detached CLI saves the
override alongside `VVV_PVG_BIN` on `vvv up -d` or `vvv restart`.
Use separate directories to compare cold starts or test changes to the
translator that could invalidate existing entries.

## Guest video codecs

The [video worker](src/live/video.rs) probes NVDEC and NVENC on the first
CUDA device at boot. The [VMM](../vmapple/README.md#video-in-the-guest)
automatically adds Apple's VideoToolbox PCI device if the worker offers
codecs. Remote streaming uses separate encoder sessions.

The IOSurface mapper publishes checked two-plane guest mappings to codec
sessions. The device holds a mapping while a frame uses it. An unmap
returns busy during the hold, and reuse of the same ID gets a fresh CUDA
registration identity. Vulkan state stays on the graphics thread.

NVDEC writes to the registered guest pages by DMA. For NVENC, CUDA copies
both planes from the registered guest pages into an encoder input slot.
The session keeps the slot until the corresponding output has drained.
Transfers require compatible NV12 or P010 layouts and matching bit depths.
The worker rejects failed imports and unsupported transfers without a CPU
pixel copy. JPEG and motion estimation are disabled.

On GB10 with macOS 27.3 (26C62), the [guest probes](../vmapple/README.md#video-in-the-guest)
verified H.264 and HEVC round trips at 1920 × 1080 with 60 NV12 frames
each. AVAssetReader decoded 20 frames per 640 × 360 clip in all seven
cases below. The worker reported 260 device writes across those clips
and the two round trips, zero declines and zero CPU copies.

| Decoder | NV12 (8-bit) | P010 (10-bit) |
| --- | --- | --- |
| H.264 | Passed | Untested |
| HEVC | Passed | Passed |
| VP9 | Passed | Passed |
| AV1 | Passed | Passed |

These checks cover video buffers and bitstreams. They leave 10-bit
encoding and HDR presentation untested.

## Live verification and limits

On the GB10 a clean build booted a disposable macOS 27.3 (26C62) guest
in strict mode with eight vCPUs, 8 GiB of RAM and touch enabled. During
boot, the [live mux tests](../mux/src/lib.rs) received NV12, NV12 for AVC,
YUV444 and BGRA at 3840 × 2160. Returning to the preview replayed a 4K
frame. The format test needs fresh guest presents for each change. An
idle desktop can replay the previous format until the next present.
This checks transport and frame lifetime. It does not measure sustained
rendering performance or validate every Metal operation.

A three-minute strict boot with the local bridge delivered 918 frames to a
test client. Mouse clicks and hover opened the Apple menu and highlighted
System Settings. Command-Space and Escape opened and dismissed Spotlight.
Command-N and Command-W opened and closed Finder windows. A second strict
run also verified dragging a Finder window and moving it back. All 8,294,400
bytes of a stationary frame matched between the two outputs. This checks
the bridge protocol up through its local client. Network viewers and
long-running sessions still need separate tests.

The device advertises compute imageblocks independently of tile shaders.
This lets WindowServer use the runtime's imageblock writes for blur.
Disabling imageblocks in this guest produced regular holes in translucent
menus and incorrect colors in Finder. Keep the two capability bits separate.

C1 maps the sealed guest RAM window once for FIFO metadata, page tables
and command records. It checks each address and snapshots records before
decoding them. Ordered mappings of scattered pages back the GPU imports.
The [import cache](#reusing-guest-memory-imports) can reuse a retired
mapping when the same task requests the exact same pages and length.
The runtime can allocate an image when the row pitch, offset or format
prevents in-place placement. Paged private render targets, mip chains
and volumes use [explicit transfers](src/gpu/staging.rs). Private results
stay on the GPU until a PVG synchronize. CPU-visible staged textures are
written back before completion. Read-only x420 wallpaper textures are
converted on the CPU.

For a newly declared private BGRA8 or RGBA16Float color target, C1
validates the page list and row layout immediately. A single full-size
render clear with a store can initialize the image without uploading
the old pixels. C1 follows the runtime's 32-pixel rounding for load and
store actions and clips the result to the smallest attachment. The draw
area retains the requested dimensions. When the GPU queue is idle, C1 can
read the untouched right and bottom edges through the existing RAM
window. A single reusable 1 MiB upload buffer serves the entire device.
This path applies to uncached allocations of at least 1 MiB when the
edges fit the buffer and occupy at most a quarter of the allocation.
Otherwise C1 loads the original level through a guest memory import.

The image becomes valid only after successful submission. A rejected
clear leaves the guest bytes authoritative. A surviving view can still
synchronize the image to the original pages after the guest reuses the
parent's object number.

The live GB10 worker asks the [runtime pool](../../tools/vmapple/pvg/experiments/private-idle.patch)
to keep idle private allocations available for reuse for 15 seconds
while at most 256 MiB of the class is idle. Crossing that limit restores
the ordinary 250 ms age. Both paths still check the runtime's event count.
Spills, memory pressure and the quiet-device sweep after one second
ignore the extension. Replay and the shared pool keep the default age.
An idle allocation still counts towards host GPU memory.
Each progress line reports cumulative pool releases in `pool_frees`.
`submits_during_frees` counts overlapping driver submissions, including
overlaps with frees outside the pool. `submit_us_during_frees` includes
the full time those submissions spent in the driver. Overlap alone
does not establish how much time they spent waiting for a free.

On 27.3, four instrumented 18-second Activity Monitor rounds per setting
averaged 316 MiB of private frees per round at the default age and 64 MiB
with the extension. Average idle private memory rose from 127 to 208 MiB.
Vulkan allocation and release calls overlapped all seven gaps above 50 ms
across the four policies tested, but only 33 of 850 gaps from 16.67 to
25 ms overlapped such a call lasting at least 5 ms. Reuse reduces one
source of long pauses. The common shorter gaps also depend on how quickly
the worker can start the next submission.

For a shared texture made from a buffer with shader-read usage alone,
C1 [defers uploads](../../tools/vmapple/pvg/experiments/host-sampling.patch)
when the pitched rows occupy at most 1 MiB. An in-place image over a
host pointer needs a blocking save and restore during creation. For
bursts of small glyphs, copying the rows on the GPU at use avoids a
separate wait per glyph. The runtime tracks later writes and restores
fresh contents after CPU edits. This choice leaves IOSurfaces alone.

The [scheduler](src/live.rs) keeps up to 32 guest packets in flight from
one task on one FIFO. It visits live FIFOs in order, including children
created by the root in the current sweep. While a burst can still run
ahead, the worker skips other FIFOs before copying their packets. It
resumes checking other queues when the outstanding jobs retire or
the burst reaches its limit. Every submission still waits for the
guest's required stamps. Completion callbacks wake the MMIO thread.
It publishes stamps in order and groups interrupts while more work
is pending.

When the runtime's submit thread is asleep, the recording thread can
[submit ready work](../../tools/vmapple/pvg/experiments/inline-submit.patch)
itself. A single owner drives the queue even when a Vulkan call or a
scheduled handler releases the queue lock. Blocked work, device loss and
shutdown remain with the submit thread. The completion thread still
observes GPU progress and calls the worker back.

On the GB10's A725 cores, short sleeps between packets can leave the
renderer running at a lower clock for the next batch. Once a burst reaches
three packets, C1 on GB10 polls for up to 0.9 ms while a completion is
outstanding and 5 ms while waiting for the next doorbell. The extra
polling expires 32 ms after the last qualifying submission. Every wait
is capped at the next interrupt retry. An arriving request or completion
is dispatched immediately. Display pacing is unchanged.

Reading register `0x1018` takes the pending FIFO mask. Until that read,
C1 retries the interrupt after 32 ms, then after 128 ms, 512 ms and
at one-second intervals. Later completions join the same mask without
postponing the deadline. The MMIO loop uses a timed futex wait only
while that mask is pending. Retrying leaves the stamp memory untouched.
A retry can also mean that the guest or worker was busy servicing
other requests. The log gives the attempt count and a cumulative total.

Display, resource destruction and mapping changes wait for earlier GPU
work. Submissions needing staged writeback finish synchronously.
For a single compute segment, C1 can [append shared texture
readbacks](src/gpu/staging.rs) to the same command buffer. Every image
still has its own blit encoder. The worker waits once for the whole
packet before marking guest memory current and publishing its stamp.
Private textures keep their existing synchronization rules.
By default C1 [groups ready submissions](#grouping-ready-guest-submissions)
from the same child FIFO. It publishes each original stamp in order
after the group completes. Set `VVV_C1_GROUP=0` to disable grouping.

For aligned RGBA16Float scanout, the default [compute shader](src/gpu/scanout.comp)
reads the guest's pages and writes a packed BGRA frame to a host memfd.
When all viewers request the same [video format](#native-rgba16float-video-on-273),
a [second shader](src/gpu/video.comp) replaces that pass and writes YUV directly.
WindowServer already supplies display-encoded half floats. The CPU and GPU
share a table that rounds these components to SDR bytes without a second
sRGB transfer. A neutral sRGB 128 patch stays at 128 on the output.
The worker waits for a Vulkan fence before releasing the guest image or
handing the output to the readers.
BGRA, RGBA and unaligned inputs use the CPU converter. Set
`VVV_C1_CPU_SCANOUT=1` to force CPU conversion for all inputs. To rebuild
the checked-in shader, use the command in the shader source inside the
project's Vulkan build container.

### Bridge protocol v2

Every C1 frame on `scanout.sock` and `streamer.sock` carries one
[read-only memfd](../bridge-proto/src/shm.rs). Its 20-byte payload holds
the display ID, dimensions and producer timestamp. The header flags give
the pixel layout. The bridge retains the latest frame for replay and
forwards the descriptor without copying the pixels. Guest RAM stays private.

C1 lends up to four shareable GPU targets directly after the fence signals.
For CPU and unshareable output it copies into a separate pool of up to four
sealed memfds. Readers keep their descriptors until their last read. The
final close releases the shared file lock. If every slot is busy, the
writer retries the newest frame every 4 ms, including on an idle desktop.
Conversion continues independently. The diagnostic `display.sock` retains
its raw BGRA stream and protects queued pages through socket drain.

Each streamer starts with `Subscribe`. Viewers select the native layout.
Grid and Observe previews request the latest frame, pause when hidden and
replay the current frame on return. They have no format preference. To
check a live C1 session, use a desktop with intermittent frame updates
and no competing viewer. The tests cover replay after browsing and format selection with a second reader.

```sh
VVV_BENCH_SCANOUT="$session/streamer.sock" cargo test --locked --release \
    -p vvv-mux --lib live_c1_preview -- --ignored --nocapture
```

## Comparing worker builds

Use a disposable **logged-in** test image with a shell on the serial console.
The benchmark mode opens a private input socket, uses 16 vCPUs and 8 GiB
RAM, requests 120 Hz and disables networking.
Run one worker at a time. Use the same guest, storage, VMM and bridge.
Stop each session with Ctrl-C after collecting its measurements.

```sh
tools/vmapple/pvg/desktop --benchmark --strict --storage "$copy" "$guest"
tools/vmapple/pvg/desktop --benchmark --worker "$baseline_worker" --storage "$copy" "$guest"
```

In a second terminal, use the session directory printed by the launcher.
Each invocation verifies Finder, Dock, WindowServer and an Apple
Paravirtual Metal buffer fill before timing. The launcher records the VM,
worker daemon and bridge PIDs in
`bench-pids.json`. The motion benchmark samples their process trees
through `/proc` at the first received frame at or after each timing
boundary. `cpu_percent` counts 100% per logical CPU. `vm` includes guest
execution. `total` sums all three trees, excluding the test reader and
other host processes. `cpu_ms_per_move` divides that CPU time by the
number of visible changes. Results are in `motion-*.json` and
`surfaces-*.json` under the session directory.
The motion command returns a failure status if any round misses 60 visible
FPS. It saves the measurements before checking the threshold.

```sh
tools/vmapple/bench "$session" --size 3840x2160 --rounds 7  # warmup
tools/vmapple/bench "$session" --size 3840x2160 --rounds 4
tools/vmapple/bench "$session" --surfaces --rounds 6
```

### Measuring a supervised guest

With a logged-in desktop reachable through a private SSH wrapper, pass
`--guest-shell` an executable accepting one command string. The guest
account must be able to open AppKit windows. The command runs under
`caffeinate` for the duration of the workload. The wrapper and credentials
stay outside version control. Set the desktop mode first. The benchmark
verifies the active size and leaves the mode unchanged.

```sh
tools/vmapple/bench "$session" --guest-shell "$session/dev-ssh/run" \
    --size 3840x2160 --rounds 4 --max-p95-ms 16.67
tools/vmapple/bench "$session" --guest-shell "$session/dev-ssh/run" \
    --bridge --size 3840x2160 --rounds 4 --max-p95-ms 16.67
tools/vmapple/bench "$session" --guest-shell "$session/dev-ssh/run" \
    --surfaces --rounds 6
```

By default a reader connects to the worker's `display.sock`. With
`--bridge`, it subscribes to `streamer.sock` and maps read-only BGRA
leases for the primary display. A bridge round fails if no lease
arrives. The JSON records the socket in `source` and the leased frame
count in `leased`. Both modes sample the same window edges and
exclude network encoding and playback.

Add `--trace-motion` to locate slow intervals along the window's path.
Each round's `trace` names a CSV beside the JSON result. The reader buffers
one row per scored frame and writes it after the round. Match `present_ns`
to the first column of `frames.log` on the host monotonic clock. The
`sequence` column belongs to the selected stream and may restart on
connection. Consecutive `received_ns` values with `moved=1` give visible
gaps inside the window. `left_px` and `top_px` locate the teal interior
in display pixels. Blank coordinates mean the reader could not locate
the window. The next detection compares with the last known position.

The optional p95 limit applies to each motion round in addition to the
60 FPS minimum. The visible gap includes the partial intervals at the
two boundaries as in the original motion test. `producer_p95_ms` uses
consecutive worker timestamps inside the same measurement window.
`delivery_p95_ms` measures from that timestamp until the local reader
has the complete BGRA frame available. For a lease this includes mapping
the file, before any pixel sampling. For `display.sock` it includes
reading every byte from the socket. Delivery can overlap the next present.
For a supervised session the harness finds the VM, worker and bridge
through the supervisor's direct children when no PID file is present.

### GB10 frame delivery after the Safari fixes

On 20 December 2026 we measured the rebased C1 path at `ba07e4e`
before and after the [shared frame relay](../bridge/src/core.rs).
These historical measurements used the v1 relay, which transferred
inline pixels on both sockets and shared storage across pending writes.
The v2 relay uses descriptors throughout.

Both guests used 16 vCPUs, 8 GiB, 3840 × 2160 at 2× and 120 Hz, stock
metal2vulkan `2868a1c`, the local display reader and no network viewer.
Each row covers four 18-second measurement windows. Gaps are medians of
the four p95 values. CPU percentages use one logical CPU as 100%.

| Guest and build | Completed FPS | Visible FPS | Producer p95 ms | Visible p95 ms | Worker CPU | Bridge CPU | VM CPU | Total CPU ms per visible change |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 27.2 disposable, baseline | 33.21 | 32.97 | 42.87 | 46.14 | 81.09% | 38.28% | 142.93% | 79.57 |
| 27.2 disposable, shared relay | 34.01 | 33.88 | 41.22 | 43.72 | 79.86% | 27.09% | 143.47% | 73.95 |
| 27.3 development, baseline | 81.97 | 75.10 | 24.58 | 24.80 | 195.05% | 79.23% | 187.21% | 61.41 |
| 27.3 development, shared relay and row fix | 90.32 | 78.74 | 22.53 | 22.67 | 205.85% | 70.72% | 201.93% | 60.71 |

On 27.2 the two strict boots used the same worker and seven warmups
each. On 27.3 build 26C62 the baseline used one warmup in an existing
session. We repeated the fourth round after the display slept. The new
boot used three warmups and also included the [row copy fix](src/gpu.rs).
Each texture now holds its original buffer. Overlap checks use the
runtime block and byte offsets so reusing a guest ID cannot redirect a
transfer. Both 27.2 boots and the updated 27.3 boot passed six rounds
of Metal surface checks.

These are single comparisons on a shared host. The guests have different
desktop workloads. Compare rows within each guest. On 27.3, bridge time
fell from 10.54 to 8.97 CPU ms per visible change. Total CPU rose from
461.49% to 478.49% as more frames were produced. The reader saw 5,670 of
6,503 completed frames. All four producer p95s exceeded 16.67 ms. Faster
delivery alone cannot meet that deadline under the measured schedule.

### 27.3 bridge subscriber at 4K

The direct reader bypasses the bridge. A passive subscriber exposed
another bottleneck. The bridge could read a full 33,177,600-byte image
while a previous frame waited for a partial write to resume. It now
services pending writes after each MiB of incoming SHM payload and
requests a matching socket send buffer on the first large SHM transfer.
The receiver can see only fully validated frames.

For each build we ran the motion workload without a test reader, twice
with one passive bridge reader, then once more without a test reader.
The C1 worker was identical across boots. These two-round subscriber
comparisons use the same 4K mode and timing rules as above.

| Bridge | Completed FPS | Visible FPS | Producer p95 ms | Visible p95 ms | Delivery p95 ms | Bridge CPU | Bridge CPU ms per change | Total CPU |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Shared relay (`eff5edf`) | 97.31 | 16.50 | 18.12 | 145.85 | 163.14 | 83.67% | 50.82 | 441.86% |
| Interleaved writes (`fd86ed2`) | 98.75 | 53.28 | 17.60 | 25.58 | 41.96 | 86.19% | 16.17 | 463.05% |

The producer p95 without a test reader ranged from 17.85 to 23.04 ms
over the four controls. There is no visible FPS score for those rounds.
The first control after restart included elevated VM CPU during startup.

A further four rounds with `--bridge` on the updated build received
3,868 of 6,981 completed frames and detected 3,866 visible changes.
That is 53.69 visible FPS with a median p95 gap of 25.19 ms. Median
producer p95 was 17.93 ms and delivery p95 was 42.43 ms. Combined CPU
averaged 412.39% or 76.75 CPU ms per visible change. A single direct
reader control on the same boot measured 78.94 FPS and a 24.12 ms
p95 gap. All five rounds missed 16.67 ms.

During login on the last boot, FIFO 1 rejected an opcode 67 submission
for task 13 because declared resource 68 had an empty object entry
(flags 194). The guest logged a channel 1 restart about 15 seconds
after boot. There were no more queue faults
during motion, six successful Metal surface rounds or the return to
2752 × 2064. This was a development boot with guest recovery enabled.

### Linear textures and login faults on 27.3

In a later reproduction, `iconservicesagent` aborted in Metal's stride
validator seven milliseconds before the guest reported a GPU restart.
Metal advertised 16-byte alignment for linear BGRA8 textures and rejected
a 64-byte pitch with a 256-byte requirement. C1 now sets the linear
texture property (13) to 16 and leaves the texture-buffer property (40)
at 256. A successful copy also checks the padding on both destination
rows, using a source offset of 16 bytes.

```sh
"$session/dev-ssh/run" 'ulimit -c 0; osascript -l JavaScript' \
    < tools/vmapple/pvg/check-linear-textures.js
```

On the updated boot all twelve cases passed across BGRA8, RGBA8, R8 and
RGBA16Float at pitches of 16, 64 and 256 bytes. Ten application icons
rendered and six Metal IOSurface rounds passed. No queue fault or GPU
restart was observed through login, motion tests and mode restoration.
The stride assertion is reproducible independently. Its timing does not
establish the cause of every earlier empty object entry.

### Leased 4K frames on 27.3

On 20 December 2026, one warmup and four measured lease rounds were
followed by four packed controls on the same GB10 boot at 3840 × 2160,
2× and 120 Hz. Both used the same release worker and bridge. Only
the local subscriber's transport changed. One-second socket samples
showed at most one subscriber. Each round scored 18 seconds. The p95
columns are medians of per-round percentiles.

| Subscriber | Received / completed | Visible FPS | Producer p95 ms | Visible p95 ms | Delivery p95 ms | Bridge CPU | Worker CPU | VM CPU | Total CPU | CPU ms per change |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Packed | 4,234 / 6,792 | 58.69 | 19.43 | 21.65 | 28.58 | 93.21% | 37.53% | 218.49% | 349.24% | 59.45 |
| Leased | 6,556 / 6,556 | 90.89 | 20.13 | 20.35 | 1.09 | 1.90% | 39.51% | 228.80% | 270.22% | 29.71 |

All 6,556 frames arrived as leases and 6,544 showed motion. Every round
still exceeded the 16.67 ms visible p95 limit. With leases the worker's
own p95 gap ranged from 19.60 to 20.78 ms. Guest frame numbers advanced
by one at each present, but 713 of 6,552 consecutive producer intervals
exceeded 16.67 ms, including 58 over 33.33 ms. Investigate guest submission
timing and worker waits before optimizing frame delivery further.

In a separate check at the development desktop's original 2752 × 2064,
the [mux](../../docs/mux-observe.md) rendered a 1280 × 720 grid and
opened the guest in Observe mode. A concurrent benchmark reader received
all 1,364 completed frames as leases. The mux released its final mapping
on exit. This exercised the local preview and compositor without a
network viewer. The packed control in this historical comparison was
removed in v2.

### Native RGBA16Float video on 27.3

The viewer requests a plane layout after subscribing. C1 reads
WindowServer's display-encoded RGBA16Float surface on the GPU while it
still owns the display fence. In the default SDR mode it clamps to SDR, applies the color matrix
and rounds once to 8-bit video. This avoids a full-frame BGRA intermediate,
a half-float staging copy and the streamer's CPU color conversion. Only the
resulting YUV planes cross the bridge. The encoder still copies these
planes into pitched NVENC inputs. HEVC submits all four strips using
separate inputs before collecting their output.

| Stream | Leased planes | Range and matrix |
| --- | --- | --- |
| Apple HEVC 4:4:4 | Y, U, V | Full BT.709 |
| Apple HEVC 4:2:0 | NV12 | Full BT.709 |
| RDP AVC420 | NV12 | Limited BT.601 |

The first frames can arrive as BGRA while the request propagates. Video
requires width divisible by four and even height. The bridge selects BGRA
for conflicting viewer requests. CPU scanout, local screenshots,
bitmap composition, scaled previews and RDP AVC444 retain their existing
paths. A bitmap reader joining an idle desktop may get a reconstruction of
the last YUV frame, including any loss from chroma subsampling. Use
`VVV_C1_BGRA=1` on the streamer to keep leased BGRA throughout.

On 20 December 2026 we compared both paths on the same GB10 boot of macOS
27.3 at 3840 × 2160, 2× and 120 Hz. One local VNC capture fed the four-strip
HEVC encoder at a 20 Mbps target. Each round scored the middle 18 seconds
of a 20-second AppKit window movement. We reversed the order of the two
paths on alternating pairs, with four pairs for 4:4:4 and two for 4:2:0.
Every scored frame used the requested lease format.

| HEVC | Input path | Encoded / presented | Encoded FPS | Producer gap p95 ms | Encoded gap p95 ms | Present to encoded p95 ms | Streamer CPU | Total CPU | CPU ms per encode |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4:4:4 | BGRA8 | 2,945 / 6,338 | 40.90 | 20.66 | 35.97 | 43.43 | 67.96% | 331.62% | 81.08 |
| 4:4:4 | Native | 5,722 / 6,216 | 79.47 | 20.54 | 22.53 | 19.02 | 52.42% | 329.39% | 41.45 |
| 4:2:0 | BGRA8 | 1,309 / 3,205 | 36.36 | 20.65 | 40.84 | 48.63 | 79.25% | 339.83% | 93.46 |
| 4:2:0 | Native | 3,098 / 3,098 | 86.06 | 20.66 | 22.07 | 11.13 | 32.64% | 305.25% | 35.47 |

FPS counts complete sets of encoded strips, excluding network transport
and viewer playback. Each p95 is the median of the round percentiles.
CPU totals cover the VM, worker, bridge and streamer, with 100% per core.
CPU ms per encode divides their combined CPU time by completed encodes.
Producer and output counts use independent timestamps in the same window.

| HEVC | Input path | Worker scanout mean ms | Streamer conversion mean ms | NVENC input to output mean ms |
| --- | --- | ---: | ---: | ---: |
| 4:4:4 | BGRA8 | 0.894 | 11.22 | 10.09 |
| 4:4:4 | Native | 0.797 | <0.01 | 8.47 |
| 4:2:0 | BGRA8 | 0.888 | 15.81 | 9.06 |
| 4:2:0 | Native | 0.706 | <0.01 | 5.80 |

The worker measurement includes the display fence. The native results
combine direct conversion and pipelined strip submission. Even before
encoding, the p95 gaps between producer completions exceed the 16.67 ms
budget for 60 FPS.

On the final 27.3 boot, seven AppKit patches covered black, two grays,
white and the RGB primaries. We switched from BGRA to each of the three
video formats and back on one connection. All YUV channels sampled at
the patch centers were within one code value of the corresponding matrix
applied to the BGRA reference. Mid-gray stayed at 128 in both full-range
formats. Separate FFmpeg tests decode HEVC strips, including the padded
final strip, and limited-range AVC420 from synthetic leased planes.

To repeat the comparison, set the desktop to 4K, disconnect other readers
and point `session` at the running guest's session directory. For the
optional worker timing columns, start C1 with `VVV_C1_SCAN_TIMES=1`.
The [benchmark](../../tools/vmapple/pvg/bench-video) builds the local
release probe and saves per-round JSON and per-frame logs in the session.

```sh
tools/vmapple/pvg/bench-video "$session" --guest-shell "$session/dev-ssh/run" --rounds 4
tools/vmapple/pvg/bench-video "$session" --guest-shell "$session/dev-ssh/run" --chroma 420 --rounds 2
```

### Extended dynamic range on macOS 27.3

C1 advertises [live HDR switching](../vmapple/README.md#hdr-on-macos)
and initially presents an sRGB screen. The [bridge](../../docs/bridge.md#subscriptions)
reports the controlling viewer's negotiated range independently of its
lease format. C1 publishes a new mode list even for a color-only change
and rechecks pending changes on the guest's acknowledgement.
For HDR, C1 writes BT.2020 primaries, D65 white and
minimum, peak and SDR luminance (0.005, 1,000 and 100 cd/m²) to the
display page. Each mode sets bits 0 and 1 of the flags byte for EDR
and 10 bits per component. On build 26C62 this changed
`SupportsPQEOTF` from No to Yes and both current and potential
`NSScreen` headroom from 1 to 5.

The 100-nit reference matches [Marionette's measurements of Mac Screen Sharing](https://github.com/TuringSoftware/Marionette/blob/main/Docs/protocol/apple-screen-sharing.md#hdr)
and the [HDR10 optical output scale Apple describes for iOS](https://developer.apple.com/videos/play/wwdc2022/10113/).
The [203-nit HDR television reference](https://www.itu.int/dms_pub/itu-r/opb/rep/R-REP-BT.2408-7-2023-PDF-E.pdf#page=8)
would put ordinary desktop white at 2.03× the viewer's SDR white.

The [Metal test pattern](../../tools/vmapple/pvg/check-edr.js) compares
linear Display P3 and sRGB patches with 10-bit Display P3 PQ and
BT.2020 PQ layers using HDR10 metadata. The guest's ICC profile
reported the advertised BT.2020 primaries. Comparing the same patches
with the previous display profile confirmed that WindowServer converts
tagged content into the display gamut. These are packed RGB PQ codes
before HEVC encoding.

| Metal input | Display P3 profile | BT.2020 profile |
| --- | --- | --- |
| BT.2020 PQ red (520, 0, 0) | 550, 0, 97 | 520, 0, 0 |
| Linear Display P3 red (1, 0, 0) | 520, 0, 1 | 491, 247, 0 |
| Linear sRGB red (1, 0, 0) | 500, 225, 183 | 473, 278, 181 |

WindowServer applies the extended sRGB transfer
curve to the half floats. C1 reverses it before encoding PQ, with a
ceiling of 1,000 cd/m². On a 3840 × 2160 desktop, the 100-nit video
patch matched linear white. The 10× patch survived capture even though
`NSScreen` reported 5× headroom.

The Apple streamer signals full-range 10-bit HEVC with BT.2020
primaries, PQ transfer and the BT.2020 non-constant luminance matrix.
Both 4:4:4 and 4:2:0 preserved these neutral codes in all four strips
on macOS 27.3.

| Metal patch | Guest PQ code | Decoded full-range luma |
| --- | --- | --- |
| Linear SDR white | 520 | 520 |
| PQ video, 100 nits | 520 | 520 |
| PQ video, 203 nits | 594 | 594 |
| Linear 2× white | 593 | 593 |
| Linear 5× white | 692 | 692 |
| Linear 10× white | 769 | 769 |

The streamer borrows packed [`Bt2020Pq10` pixels](../../docs/bridge.md#scanouts)
directly from the lease. When an HDR controller shares the screen with
an SDR reader, C1 compresses highlights above 75% of SDR white, converts
BT.2020 to sRGB and produces BGRA or 8-bit video. Native SDR bypasses that
conversion. The SDR desktop test measures gray and white patches at
sRGB 128 and 255. These decode to luma 128 and 255 in SDR and 372 and
520 in HDR.
With only previews attached, the bridge requests packed PQ. The mux
samples at preview resolution. It preserves the 10-bit BT.2020 values
for HDR viewers and applies the same highlight compression as C1 for SDR
viewers. The next controlling viewer can change the guest profile after
negotiating its mode.

To check SDR desktop levels and color conversion without a guest, run these tests with
FFmpeg, ffprobe and a GPU with 10-bit HEVC 4:4:4 and 4:2:0 support.

```sh
cargo test --locked -p vvv-vnc --lib sdr_desktop_levels_in_sdr_and_hdr_hevc -- --ignored --nocapture
cargo test --locked -p vvv-vnc --lib bt2020_hevc_color_bars -- --ignored --nocapture
```

To repeat the Metal test, log in to a 4K guest and disconnect other viewers.
Set `session` to its session directory. Run the reader
in the worktree, then run the second command in another terminal within
30 seconds. The guest shows a temporary full-screen Metal test pattern.
The reader checks the lease, verifies the HEVC color tags with ffprobe
and decodes the 4:4:4 and 4:2:0 streams with FFmpeg.

```sh
VVV_BENCH_SCANOUT="$session/streamer.sock" cargo test --release --locked \
    -p vvv-vnc --lib live_edr_hevc -- --ignored --nocapture

"$session/dev-ssh/run" 'caffeinate -du osascript -l JavaScript' < tools/vmapple/pvg/check-edr.js
```

### Renderer affinity on the GB10

On 20 December 2026 we measured the C1 worker during one 27.3 boot
with a local native HEVC 4:2:0 subscriber at 3840 × 2160, 2×, 120 Hz.
The guest ran the AppKit window motion above. Only the renderer's 14
threads changed affinity. The VM, worker supervisor, bridge and encoder
kept their original masks. No cores were reserved. Check the core types
with `lscpu -e=CPU,MODELNAME,MAXMHZ` on the machine under test.

The A725 mask was `0-4,10-14` and the X925 mask was `5-9,15-19`.
The control allowed all 20 cores. Each desktop condition started with
one unscored warmup. Three groups of three 18-second windows rotated
each mask through every position. Means and 60 Hz misses use complete
intervals within each window, pooled by mask. The benchmark reports
`producer_mean_ms` and `producer_60hz_miss_percent` for completed
scanouts and the corresponding `output_` fields for encoded frames.
Each p95 is the median of three round percentiles. The encoded p95
retains the partial intervals at the boundaries. CPU time per frame
covers the worker process tree.
Total CPU includes the VM, worker, bridge and encoder, with 100% per core.

| Safari | Renderer CPUs | Producer FPS | Mean gap ms | p95 gap ms | Gaps over 16.67 ms | Encoded p95 ms | Worker CPU ms/frame | Total CPU |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Visible | All | 58.94 | 16.96 | 28.81 | 46.38% | 29.41 | 11.61 | 339% |
| Visible | A725 | 44.50 | 22.48 | 36.87 | 75.83% | 37.19 | 22.72 | 316% |
| Visible | X925 | 66.31 | 15.08 | 25.42 | 35.72% | 26.30 | 7.80 | 351% |
| Hidden | All | 70.44 | 14.19 | 23.98 | 31.78% | 24.89 | 4.71 | 268% |
| Hidden | A725 | 69.17 | 14.46 | 24.30 | 32.98% | 25.43 | 8.78 | 270% |
| Hidden | X925 | 72.02 | 13.89 | 22.76 | 30.65% | 23.95 | 2.91 | 272% |

The X925 pool reduced the gap between the mean and p95 from 11.85
to 10.34 ms with Safari visible and from 9.79 to 8.87 ms with it hidden.
Compare rows within each condition. With unrestricted CPU placement,
300-frame samples fully inside the scored windows averaged 8.19 GPU
submissions per present with Safari visible and 4.02 with it hidden.
These runs used a different desktop workload from the earlier comparison.

With Safari visible, switching from all cores to the X925 pool reduced
the main render thread's CPU time from 7.30 to 4.58 ms per present.
The VM rose from 246% to 272% as throughput increased. Total CPU time
per encode fell from 57.54 to 53.06 ms. A final unpinned control after
the placement tests returned to a 16.82 ms mean and 28.44 ms p95.

We also rotated three X925 placements through nine further windows
with Safari visible. The single L3 group used CPUs 15–19. For fixed
placement we assigned the main thread to 19, `m2v-blocks` to 18,
`m2v-submit` to 17, `m2v-complete` to 16 and `m2v-reaper` to 15.
The other renderer threads could use all X925 cores.

| X925 placement | Mean gap ms | p95 gap ms | Migrations/frame | Runnable wait ms/frame |
| --- | ---: | ---: | ---: | ---: |
| All ten | 14.86 | 25.05 | 26.83 | 0.05 |
| Single L3 | 14.57 | 25.00 | 22.85 | 0.29 |
| Fixed | 15.55 | 26.40 | 2.25 | 5.32 |

Migrations and runnable wait sum the renderer threads' deltas from
`/proc/<pid>/task/<tid>/sched` and `schedstat`. Threads can wait
concurrently. Fewer migrations with fixed placement came with much
longer waits. The two pools had similar p95s. None met the 60 Hz goal.

To repeat, identify the renderer child of the supervised C1 worker.
Save each thread's affinity and use `sched_setaffinity` on each TID
before starting the [video benchmark](../../tools/vmapple/pvg/bench-video).
Verify the masks at both ends of the scored window and restore them on
exit. Compare only native 4:2:0 rounds (lease format 5) on the same boot.
Check which applications are drawing during the experiment. The guest
and host workload can change between comparisons.

### Reusing discarded color attachments

WindowServer creates about two 4K memoryless RGBA16Float targets per
completed scanout during AppKit motion. C1 can now reuse a retired image
and its descriptor within the same task. The first binding must discard
the attachment on load, with no store or resolve. Only a standalone
single-sample image with an identical descriptor qualifies. A live view
keeps the old image out of the pool. Each task retains at most 64 idle
images totaling at most 160 MiB of texels before driver overhead. This
leaves room for small layers beside two 4K images.

Private heap allocations share a separate limit of 32 retired RGBA16Float
placements per task. They reuse the existing heap storage. Only single-level,
single-sample textures with the same descriptor, heap allocation and offset
qualify. The runtime continues to track each placement so that a write
through an overlapping alias invalidates its previous layout. Releasing
the heap releases the cached placements, even if the guest then uses the
same number for another heap.

On 20 December 2026 we compared fresh allocation (A) with reuse (B)
on one instrumented 27.3 boot. The renderer ran on the A725 pool at
3840 × 2160, 2×, 120 Hz with a local BGRA lease reader and immediate
delivery. After an unscored warmup we ran ABBA twice. Each column shows
the median of four 18-second motion windows. Producer gaps measure
completed scanouts. Setup sums the time spent creating or retrieving
the 4K targets within each interval.

| Measurement | Fresh | Reuse |
| --- | ---: | ---: |
| 4K target setup p95 / p99 (ms) | 1.77 / 6.82 | 0.30 / 1.42 |
| Producer mean (ms) | 14.36 | 13.72 |
| Producer p95 (ms) | 26.26 | 24.91 |
| Producer p99 (ms) | 47.54 | 40.44 |
| Producer gaps over 16.67 ms | 23.25% | 20.39% |
| Visible movement p95 (ms) | 26.61 | 25.17 |
| Worker CPU (ms/frame) | 13.34 | 12.20 |

Reuse served 9,048 of 10,452 requests for those targets. All four
pairs improved producer p95 and p99. All 10,264 scored intervals had
consecutive guest frame numbers. The slowest 5% of intervals with reuse
still averaged 18.3 GPU submission packets versus 7.6 overall. Processing
those packets took 17.48 ms versus 4.47 ms overall. Guest-backed texture
creation (object kind 2) exceeded 5 ms in 45 of those 262 intervals.
These timings include work that can overlap GPU execution.

### Why slow frames include more submissions

We traced 27.3 with the renderer on the A725 pool, 4K AppKit motion,
BGRA leases and immediate delivery on 20 December 2026. An independent
thread sampled guest FIFO write cursors. The worker logged dispatch,
completion stamp publication and the stamp each swap waited on. Packet
counts here cover opcode 67 between consecutive scanouts. They include
other tasks. A longer interval can include more packets even if the
guest submits at the same rate.

On the first boot, all 3,981 ordinary swaps waited for a WindowServer
stamp on FIFO 1. The table gives means for all intervals and for the
79 intervals between the 94th and 96th percentiles. Arrival times use
the midpoint between cursor samples, capped at dispatch. Packets counted
by 8 ms were definitely visible by then. Each time column starts where
the preceding one ends, with the first starting at the previous scanout.

| Intervals | Packets by 8 ms / total | To first WindowServer packet (ms) | To required stamp (ms) | To scanout start (ms) | Scanout (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| All | 6.10 / 7.60 | 3.20 | 7.97 | 1.28 | 1.11 |
| Near p95 | 6.08 / 14.08 | 6.13 | 13.94 | 3.19 | 1.34 |

In 69 of those 79 intervals the required stamp itself came after
16.67 ms. The first packet could already be queued at the previous
scanout, in which case the first column of times is zero. The time to
the stamp includes subsequent guest submissions, host processing and
GPU completion. The trace cannot separate all three.

Two experiments in isolated builds tested causality. Each boot had an
unscored warmup followed by 18-second windows. The second boot had a
lighter desktop workload, so comparisons are within a boot.

* On every fourth frame in the stall test, we randomly assigned either
  a 6 ms sleep or no sleep immediately before processing the first
  WindowServer submission. Across 625 trials on the first boot the mean
  packet count rose from 7.20 to 9.73. Other tasks accounted for 2.23
  of the 2.53 additional packets. Across 738 trials on the second boot,
  counts rose from 5.73 to 7.12 with WindowServer unchanged within
  0.03 packets. Fewer packets arrived during the first 6 ms in both
  tests. The extra work came later in the longer interval.
* The [drain loop](src/live.rs) visits the render FIFO before the display
  FIFO. If both were ready and no GPU jobs were pending, we randomized
  which went first on every third frame when the next render packet
  belonged to another task. Across 771 such decisions on the second
  boot, serving the display first cut the mean time from the decision to
  scanout start from 3.00 to 0.02 ms. The next gap grew by 2.19 ms on
  average. Four full windows in reverse pairs gave a pooled p95 of
  17.99 ms with ordinary dispatch and 18.06 ms with display priority.
  The share over 16.67 ms was 8.04% and 7.29%, respectively.

### What delays the required stamp

A follow-up on 20 December split the interval at the first WindowServer
submission and its last required stamp. We used the same A725 pool, 4K
AppKit motion and local BGRA leases. An isolated build sampled FIFO
cursors and synchronous MMIO requests independently of dispatch. It
also recorded command timings and the runtime's GPU timestamps. The
guest recorded window moves against system uptime. We estimated the
guest clock offset with 45 SSH round trips at each end of a window and
interpolated between the two estimates.

On one boot we alternated Safari visible and hidden in two ABBA groups.
These are pooled producer gaps after warmup, four 18-second windows
per condition. Hiding Safari also changes how much of the desktop
WindowServer composites.

| Safari | Intervals | Other tasks' submissions per interval | Mean gap (ms) | p95 (ms) | p99 (ms) | Worker CPU (ms/frame) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Visible | 5,912 | 3.20 | 12.16 | 21.03 | 33.76 | 11.52 |
| Hidden | 6,329 | <0.01 | 11.37 | 20.55 | 35.41 | 9.99 |

With Safari visible, intervals around p95 (94th–96th percentiles)
averaged 21.05 ms. The following times are means in ms.

| Stage | All | Near p95 |
| --- | ---: | ---: |
| Previous scanout to first WindowServer packet | 3.00 | 7.29 |
| First packet to required stamp | 6.90 | 11.12 |
| Stamp to scanout start | 1.19 | 1.51 |
| Scanout | 1.07 | 1.13 |

During 5.63 of the first 7.29 ms, the worker was neither executing a
traced command nor waiting on a submitted GPU job. During 4.66 ms the
guest was inside the window move. These measurements overlap. In a
separate eight-second sample, 374 of 838 main-thread samples in the
motion app included `get_current_display_system_state` under AppKit.
In a separate ABBA test, replacing `setFrameOrigin:` with
`setFrame:display:` at the same size changed pooled p95 from 22.21
to 22.01 ms. The sample alone cannot attribute a particular slow
frame to a system call.

Between first packet and stamp, WindowServer command processing rose
from 2.65 to 4.72 ms and time with its jobs outstanding outside command
processing rose from 3.58 to 4.64 ms. Other tasks accounted for 0.49
and 1.40 ms respectively. The final required command's GPU timestamp
span stayed at 0.43 ms in both groups. That span excludes earlier
uploads, scheduling, and notification of completion.

WindowServer averaged 3.22 submission packets per interval overall and
5.53 near p95. The increase included 0.67 more 4K render passes, 1.26
more render passes at other sizes and 0.38 more compute passes. Time
spent encoding and submitting rose from 1.68 to 2.95 ms per interval,
or 0.52 to 0.53 ms per packet. This part of the increase tracks packet
count closely. It does not establish why the guest sent more work.

The slowest 1% had a different cost profile. C1 spent 18.38 ms per
interval creating resources for WindowServer, compared with 1.26 ms
near p95 and 0.64 ms overall. Mapping guest pages and importing memory
accounted for 9.85 ms in the slowest 1%. Those operations can be
nested inside resource creation and must not be added to its time.
Resource creation exceeded 5 ms in 41 of the slowest 60 intervals,
compared with 10 of 118 around p95.

### Reusing guest memory imports

In the 4K motion trace, a recurring 1920×1038 RGBA16Float texture
needed 974 separate mappings for its 974 guest pages. In the slowest
1% of intervals, the worker created this texture 11 times and spent
124 ms mapping and importing its memory. Ten page lists matched a
previous import.

The [import cache](src/gpu/imports.rs) keeps up to 128 retired Vulkan
memory blocks covering at most 64 MiB across the device. It tracks live
imports separately, under the same limits. Those mappings are already
required by live buffers. Keeping their page lists costs at most 32 KiB
of page numbers. A delayed private transfer has no separate buffer ID.
It enters the retired list directly, with a weak reference to the buffer
that prevents reuse while the texture or any of its views is live.

Each insertion can displace at most one mapping. The oldest mapping large
enough to make room goes first. If that would take multiple evictions,
C1 skips the new cache entry. This limits bursts of Vulkan frees that
can delay queue submission even when another thread releases the memory.

Single-plane IOSurface textures on the same live mapping share the
imported buffer, even when a second task samples the surface under a
different object number. Each task still creates its own texture and
tracks the physical pages for alias checks. The first binding leaves a
weak reference with the mapper. On GB10, a second binding of the same
mapping can keep its buffer live between guest object deletions.

WebKit can rotate through dozens of 1024 × 1024 BGRA tiles. Rebuilding
a 4 MiB import can require 256 separate page mappings and a Vulkan
allocation. For imports spanning 1–4 MiB, the device retains the 96
most recently rebound surfaces. These references can pin at most
384 MiB of existing guest RAM in addition to the retired block budget.
No extra pixel storage or CPU copy is required. The mapping owns its
reference, so unmapping releases it even if no other surface is bound.
Eviction releases only this reference. Existing users keep their buffer
and a new mapping with the same surface number starts a fresh binding.

A task can reuse a shader-read image over the same live IOSurface buffer
after deleting the old binding. The row offset, pitch and texture descriptor
must match. A surviving view prevents reuse. The device retains up to 16
idle images covering at most 128 MiB of live buffers. They share the
original pixels and avoid a blocking save and restore on creation.

For retired blocks, each lookup walks the guest page tables or uses the
current surface mapping. A hit requires the same live task, byte length
and exact ordered physical pages. The scheduler drains GPU work before
deleting a guest object. A texture, a staged mip level or a view can
still outlive the original buffer ID. These objects retain the same
buffer handle. The retired entry keeps a weak reference and stays
ineligible until every such handle is gone.

A hit creates a fresh buffer over the block. Texture construction,
uploads and synchronization are unchanged. Batched imports and YCbCr
images bypass reuse. Eviction drops only the cache's claim, so live
objects keep their backing. Destroying a task removes its entries
from both lists.

On macOS 27.3 build 26C62, we compared two disposable boots on GB10
with eight vCPUs, 8 GiB, split CPU placement and a 2752 × 2064 HDR
display at 120 Hz. Safari showed the video tiles on otty.sh. Each row
covers three eight-second gestures over the same section, counting
completed desktop frames before remote encoding. The trackpad replay
can drift. A second test dragged the scrollbar between fixed endpoints.

| Safari input | FPS before / after | p95 gap ms before / after | Gaps over 100 ms before / after |
| --- | ---: | ---: | ---: |
| Trackpad | 6.75 / 18.33 | 243 / 115 | 128 / 47 |
| Scrollbar | 11.42 / 21.87 | 273 / 108 | 87 / 38 |

The comparison isolated the mapping change on `dd8a418`. Over complete
100-frame profiling intervals within the scrollbar runs, new imports
fell from 7.95 to 4.22 per frame and their volume fell from 24.33 to
4.20 MiB per frame. The host was shared. The figures exclude the
initial scroll into position, which stalled for 2.79 seconds on the
revised worker. They measure repeated scrolling after page load.

On 20 December 2026 we ran two comparisons on 27.3 with the renderer
on the A725 pool, 4K AppKit motion, local BGRA leases and immediate
delivery. Each boot had an unscored warmup and four pairs of 18-second
windows in alternating order. Compare modes within each boot.

The first build traced individual objects with a per-task cache.
WindowServer reused 589 of 904 single-buffer imports. In the slowest
1% of intervals, mean mapping and import time fell from 8.46 to 3.93 ms.
Intervals spending over 5 ms creating WindowServer resources fell from
151 of 5,460 to 86 of 5,466. Producer p95 went from 23.28 to 23.11 ms
and p99 went from 38.00 to 35.66 ms.

The second build used one device-wide budget and reversed the order
of each pair. It removed the detailed trace and retained a mode switch
and aggregate counters. These are pooled frame gaps. The absolute
change compares adjacent gaps within each window.

| Measurement | Fresh imports | Reuse |
| --- | ---: | ---: |
| Intervals | 5,140 | 5,254 |
| Mean gap (ms) | 13.99 | 13.69 |
| p95 gap (ms) | 25.73 | 24.96 |
| p99 gap (ms) | 42.90 | 39.25 |
| p95 absolute gap change (ms) | 17.55 | 15.62 |
| Gaps over 16.67 ms | 22.22% | 20.19% |
| Gaps over 33.33 ms | 2.28% | 1.73% |
| Worker CPU (ms/frame) | 12.61 | 12.27 |

Reuse improved p99 and the share over 16.67 ms in all four pairs.
Three pairs improved p95. Both comparisons had consecutive guest frame
numbers and zero queue faults. In one reuse window the local reader
leased one fewer frame than the producer completed. The first release
excluded imports with separately named textures or views. These
comparisons predate those exclusions and the later lifetime tracking.
The largest gains were in the slowest frames.

On the release build, one 18-second window after warmup had 1,341
consecutive intervals, mean 13.40 ms, p95 24.84 ms and p99 39.30 ms.
The reader leased every completed frame. The desktop and Metal blit
checks passed with zero queue faults.

On 21 December we compared the previous exclusion policy with the
separate live and retired lists and shared buffer lifetimes described
above. OpenCode and Activity Monitor overlapped Safari playing video.
The same diagnostic worker alternated policies in ABBA BAAB order,
clearing its tracking lists on each switch. Each policy had four
18-second scoring windows. The import timer includes both mapping
the guest pages and creating the Vulkan objects. It covers individual
requests up to 64 MiB, including hits and first imports of video planes.

| Overlapping windows at 4K | Previous | Current |
| --- | ---: | ---: |
| Reused imports / requests | 5 / 1,280 | 556 / 1,303 |
| Total import time (ms) | 2,894 | 2,365 |
| Intervals spending ≥5 ms importing | 88 | 61 |
| Intervals spending ≥10 ms importing | 49 | 33 |
| Producer intervals | 5,751 | 5,906 |
| Producer p95 (ms) | 24.11 | 23.00 |
| Producer p99 (ms) | 33.20 | 30.40 |
| Median visible p95 (ms) | 25.07 | 23.94 |
| Worker CPU (ms/frame) | 9.88 | 9.60 |

The number of intervals spending at least 10 ms on imports fell in
all four pairs. Visible p95 improved in three pairs. The two longest
producer gaps were consecutive, 186 and 137 ms with the new policy.
Neither included a timed import. Both policies had consecutive guest
frame numbers and zero host compaction stalls. The reader missed one
frame on the previous policy and leased every frame on the current one.

The regular release then leased all 10,073 frames in six windows.
Visible p95 was 16.15, 16.29 and 16.05 ms with OpenCode over Safari
video. With Activity Monitor between them it rose to 27.38, 25.73 and
27.65 ms. Across five more overlap windows with timing probes, 47 of
57 producer gaps over 33 ms included a runtime import. The slowest
gap included nine imports totaling 60 of 95 ms. In the 433 gaps from
22 to under 28 ms, imports took only 0.43 ms on average. The worker
spent about 12.2 ms running on the main thread and another 6.0 ms
asleep outside queue processing before the completion thread woke it.
The latter includes any delay delivering the callback.

### Cost of WindowServer submissions

On 21 December we traced three 18-second windows on 27.3 with OpenCode
over Activity Monitor and Safari playing four videos. The eight vCPUs
ran on X925 and C1 ran on A725. We measured 4K motion at 120 Hz with
immediate local BGRA leases. Each row gives means for the indicated
producer intervals. A full-size pass has a 3840 × 2160 color target in
slot zero. Recording includes creation of the command buffer and the
work of the encoders. Recording and resource creation are both part of
packet time. All three include time descheduled and probe overhead.

| Gap (ms) | Intervals | Packets | Full-size passes | Draws | Packet time (ms) | Recording (ms) | Resource creation (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| All | 4,096 | 4.78 | 3.17 | 141 | 4.87 | 2.33 | 1.18 |
| Below 12 | 2,199 | 2.83 | 2.41 | 101 | 2.61 | 1.32 | 0.43 |
| 22 to below 28 | 243 | 11.21 | 5.19 | 233 | 10.56 | 4.98 | 2.66 |
| 40 or longer | 27 | 14.19 | 5.26 | 264 | 30.57 | 8.23 | 17.68 |

The 22–28 ms group averaged 4.37 smaller render passes and 1.65 compute
passes alongside the full-size work. The time spent decoding commands
averaged 0.39 ms. Across intervals of 40 ms or more, guest-backed textures
of type 2 alone accounted for 7.83 ms of resource creation. Some work
between scanouts can contribute to later frames.

A separate 28-second trace found 7,632 of 7,634 heap textures used the
same guest heap number. These are private placements in a live heap.
The standalone memoryless attachment cache described above cannot serve
them. A heap offset can name a different image at the next placement,
and two live images can overlap even when their offsets differ.

An isolated worker retained up to 64 placements on the device. It
required the same live heap, offset and single-level texture descriptor.
Only an idle image that had never overlapped another live placement
could be reused. A view kept its parent busy. The control skipped
both tracking and reuse. We ran four reverse pairs in ABBA BAAB order
on one boot, each window lasting 18 seconds.

| Measure | Ordinary placement | Checked reuse |
| --- | ---: | ---: |
| Images reused / requests | 0 / 24,894 | 4,294 / 24,111 |
| Median visible p95 (ms) | 28.68 | 31.16 |
| Median producer p95 (ms) | 26.87 | 28.55 |
| Median CPU ms per visible move | 39.30 | 40.26 |

Visible p95 was worse with reuse in all four pairs. All 10,773 frames
were leased, with consecutive guest frame numbers and no host
compaction stalls. This experiment predates the [per-task placement
cache](#reusing-discarded-color-attachments), which relies on runtime
alias tracking and only retains single-sample RGBA16Float images.

### Interrupt handling and adjacent frames

An isolated build let the worker answer pending synchronous interrupt
status reads between commands. Over four 18-second windows per mode,
the p95 duration of sampled reads fell from 3.81 to 1.65 ms. Producer
p95 moved from 24.02 to 23.64 ms, while p99 rose from 38.08 to 39.40 ms.
Short reads can escape sampling, so the read timings describe only
observed requests.

With early reads, 150 of 5,591 intervals included WindowServer work
for a later stamp before scanout of the current frame. In all 150,
the worker had already seen a ready swap with no jobs outstanding.
It yielded for a read and resumed the FIFO loop from the beginning,
where it encountered another render command before the swap. The
mean delay from starting that command to scanout start was 8.76 ms.
The mean gap was 24.10 ms, followed by 2.98 ms. In 140 cases the next
swap specified no wait. All guest frame numbers were consecutive.
With ordinary dispatch we saw no such overlap in 5,451 intervals.
The p95 absolute difference between adjacent gaps rose from 15.59
to 18.45 ms with early reads.

On another boot we also tested early reads with priority for a ready
swap. Before starting a render submission on FIFO 1 with no pending
jobs, the probe checked whether the head of FIFO 4 was a swap whose
waits had all been satisfied. If so it visited the display queue first.
The probe used the FIFO assignments observed on this guest.

After warmup we ran ordinary, early, combined, combined, early,
ordinary, then combined, ordinary, ordinary, combined. Each window
lasted 18 seconds. The figures below use producer timestamps on the
host. Adjacent gaps are compared only within a window.

| Dispatch | Intervals | Mean (ms) | p95 (ms) | p99 (ms) | Over 16.67 ms | p95 absolute gap change (ms) | Worker CPU (ms/frame) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Ordinary | 5,359 | 13.42 | 23.74 | 39.55 | 19.11% | 14.65 | 13.94 |
| Early reads | 2,718 | 13.24 | 25.31 | 38.82 | 20.24% | 20.03 | 14.04 |
| Early reads and ready swap first | 5,462 | 13.17 | 22.96 | 39.67 | 15.85% | 13.86 | 14.09 |

Early reads alone let later WindowServer work precede a ready swap
86 times. Neither of the other modes did so. All guest frame numbers
were consecutive. The reader leased one fewer frame than the producer
completed in the first combined window. The combined mode reduced the
share over budget in all four pairs against ordinary dispatch. The
p95 gain was small, p99 was essentially unchanged and worker CPU rose
slightly. Both scheduling changes remain confined to the probe.

### Frame spacing on the A725 pool

The [motion benchmark](../../tools/vmapple/bench) reports the mean, p95
and share of gaps over 16.67 ms for producer completions and visible
window movement. Run it with `--bridge` to measure a local bridge reader.
`delivery_p95_ms` measures the age of a frame when the reader maps it.
The video probe measures that age at the end of encoding. Neither
includes network transport or playback.

To try pacing, set `VVV_C1_PACE=1` on the C1 worker. Immediate delivery
remains the default. After a successful lease the bridge writer aims
for 15 ms between sends, waiting at most 12 ms for an early frame.
The next present wakes the writer early. The writer retains one frame,
reverts to the latest frame if it falls behind and wakes on a cursor
change, resize or disconnect. It never holds the output mutex while
asleep. The renderer, guest acknowledgements, scanout timestamps and
local capture socket keep their original timing.

On 20 December 2026 we tested both settings on a single instrumented
27.3 boot at 4K, 2×, 120 Hz with the renderer on CPUs 0–4 and 10–14.
Each row gives medians of two 18-second AppKit motion windows with
the second comparison in reverse order. The reader tracked actual
window movement for BGRA and complete encoded frames for native HEVC
4:2:0. All 4,773 scored HEVC frames used lease format 5.

| Output | Pacing | Producer mean / p95 ms | Output mean / p95 ms | Output over 16.67 ms | Frame age p95 ms |
| --- | --- | ---: | ---: | ---: | ---: |
| BGRA lease | Off | 14.31 / 26.97 | 14.46 / 27.95 | 23.77% | 1.33 |
| BGRA lease | On | 14.26 / 26.75 | 14.39 / 23.82 | 11.92% | 13.34 |
| HEVC | Off | 14.95 / 28.98 | 14.97 / 30.50 | 31.23% | 11.07 |
| HEVC | On | 15.17 / 30.71 | 15.19 / 29.07 | 21.00% | 21.59 |

Pacing reduced missed intervals but increased frame age. Renderer
variation remains. In the unpaced HEVC runs the frames around p95
(94th–96th percentiles) averaged 12.35 GPU submissions versus 7.23
overall. Submission processing took 14.52 ms versus 5.77 ms, and time
between worker callbacks with pending GPU work was 9.08 ms versus
5.29 ms. The latter includes time waiting for completion notification.
Scanout took 1.65 ms versus 1.13 ms. Prioritizing ready swaps and
coalescing more buffer imports in separate trials did not improve p95.

We also varied the guest refresh in an isolated build that allowed
rates below the launch setting. AppKit confirmed each rate. Without
delivery pacing, the two 120 Hz controls had producer mean / p95 gaps
of 13.68 / 25.36 and 14.31 / 26.33 ms. One window each at 60, 75 and
90 Hz gave 18.00 / 27.78, 15.89 / 27.80 and 14.82 / 25.50 ms.
Lowering the refresh saved some CPU but reduced the number of visible
updates. The release build retains the existing guest refresh policy.

On the release worker with immediate delivery, we kept the renderer on
A725 and compared two vCPU placements in reverse order over four more
4K motion windows. Restricting the 16 guest vCPU threads to the X925
pool reduced VM CPU from 265% to 193%. The median producer mean / p95
changed from 13.77 / 25.86 to 13.52 / 26.34 ms, and visible p95 from
26.49 to 27.55 ms. The CPU saving did not translate to tighter spacing.

### Eight-vCPU placement on GB10

With eight vCPUs we repeated the placement test on one macOS 27.3
boot. The C1 release worker stayed on the ten A725 cores. Only the
affinity of the eight vCPU threads varied. We measured four 18-second
windows per setting in ABBA then BAAB order after a warm-up for each
sequence. This used 3840 × 2160 at 2×, 120 Hz, AppKit foreground motion
and immediate local BGRA leases. It excludes encoding and network time.
Background app activity differs from the earlier 16-vCPU experiments.

| vCPU mask | Visible FPS | Producer mean / p95 ms | Visible mean / p95 / p99 ms | Visible gaps over 16.67 ms | VM / worker / combined CPU |
| --- | ---: | ---: | ---: | ---: | ---: |
| All 20 | 94.43 | 9.90 / 16.85 | 10.58 / 19.20 / 28.21 | 9.28% | 277 / 56 / 336% |
| X925 | 106.78 | 9.19 / 14.58 | 9.36 / 15.48 / 21.69 | 3.52% | 217 / 63 / 283% |

The table pools intervals within the scored windows, including the
edges for visible motion. Combined CPU includes the bridge and counts
one busy core as 100%. Every completed frame was leased (7,271 and
7,838 respectively), with no skipped guest sequence numbers. Of the
631 and 271 late visible intervals, 286 and 86 included a frame with
the same window position. The longest gaps were 94 and 83 ms. Each
X925 round met the visible p95 target, though individual long frames
remain. The median of the round p95s fell from 18.89 to 15.64 ms.
Use [gb10 --split](../vmapple/README.md#gb10-desktop-scheduling) to
try this placement on a running session.

### Where motion slows down

On 27.3 with the same split CPU placement, the windows behind the
AppKit test changed the result. We kept OpenCode in front of Safari
playing four videos, then brought Activity Monitor between them.
Each case ran twice for 18 seconds at 3840 × 2160, 2×, 120 Hz on the
same C1 release boot with a bridge reader and `--trace-motion`. All 6,814 frames
were leased with no skipped guest sequence numbers, direct compaction
stalls or OOM kills.

| App behind OpenCode | Visible FPS | Visible p95 by round (ms) | Producer p95 by round (ms) | CPU ms per move |
| --- | ---: | ---: | ---: | ---: |
| Safari | 105.39 | 16.19 / 16.03 | 14.66 / 14.84 | 28.94 |
| Activity Monitor | 78.06 | 24.94 / 24.97 | 23.60 / 22.56 | 37.08 |

OpenCode ended at x = 2,030 physical pixels. The moving window's
interior was 1,360 pixels wide. Grouping intervals by whether the
previous left edge exceeded x = 670 gave producer p95 of 14.58 ms
inside and 14.92 ms beyond that boundary with Safari behind OpenCode.
With Activity Monitor there, the same split gave 19.40 and 25.89 ms.
Moving left from beyond the boundary exposed more of the windows
underneath and yielded 27.18 ms producer p95 across 560 intervals.
This identifies a reproducible workload for tracing the extra passes.
It does not attribute a particular shader to Activity Monitor.

On another 27.3 boot, Safari showed a static start page. We repeated
the same motion with Activity Monitor visible for three rounds, behind
Safari for two rounds, then visible again for two. Visible p95 ranged
from 23.38–25.15 ms, fell to 9.87–13.55 ms and returned to
20.78–23.14 ms. All 11,706 frames reached the lease client in sequence.
There were no direct compaction stalls. Comparing complete 300-frame
counter intervals within each round gave 3.92–4.35 GPU submissions and
369–389 MiB of buffer/image transfers per present with Activity Monitor
visible, versus 1.72–1.81 and 245–251 MiB with Safari covering it.
These are logical copy sizes. The counters do not measure transfer
time or distinguish the cause of an individual slow frame.

### GB10 GPU progress

At 05:01 on 21 December a 27.3 development boot stopped presenting
at frame 110. The NVIDIA driver logged Xid 13 with an illegal instruction
encoding. The completion thread was asleep in the driver's semaphore wait.
The last four unretired recordings each began with one draw using
guest pipeline 58, alternating two 294×294 RG16Float targets with an
RG32Float memoryless attachment. That trace logged only the first
encoder in each recording. It cannot establish the total draw count
or identify which draw faulted. The last
`NV_ERR_NO_MEMORY` entry was over five hours earlier.

A validation boot completed the same sequence of targets and guest
pipeline IDs at frame 113. Five indexed draws read the previous
RG16Float target and wrote the other. Vulkan validation reported no
errors during the boot or two 4K motion runs. The successful boot
cannot establish that the shader binaries or guest inputs were identical.

Two subsequent boots with synchronization validation showed a five-pass
jump flood. On the second boot both stages of these draws addressed
64-byte parameter records at offsets 572, 636, 700, 764 and 828 within
a 64 KiB buffer. The linked shaders read bytes 0–27 in the vertex stage
and selected words from bytes 28–63 in the fragment stage. The six
distinct linked modules captured for this target pair passed SPIR-V
validation for Vulkan 1.3 with scalar block layout. The [isolated
replay](#private-windowserver-captures) matched both channels of all
86,436 output pixels with cold caches, with a copy of the failed boot's
cache, with synchronization validation and with GPU-assisted validation.
These runs used synthetic data and did not reproduce the fault.

A later capture included the preceding edge detector. It sampled an
RGB10A8_2P_XR10 texture and a 16×16 R16Float texture. Preparing a
synthetic square with a texture blit exposed a separate bug. The
runtime copied the packed color words and left the destination's
alpha plane untouched. The detector found zero seeds instead of
1,764 on an opaque square. The blit was part of the test setup.
There is no evidence it preceded the Xid.

On Linux GB10, [C1](src/gpu.rs) sets the runtime's `progress_interval`
to one second. The [completion thread](../../tools/vmapple/pvg/experiments/gpu-progress.patch)
checks the interval in the runtime's existing 100 ms progress poll. It
reports a stalled wait once. Upstream still checks for a loss after five
seconds without progress. The reporting interval changes neither the
Vulkan timeout nor the retirement rules.

The `PVG submitted` lines distinguish submitted commands from recent
commits. For up to 32 commands still awaiting retirement, C1 reads the
availability of the existing start and end timestamp queries without
waiting. When a copy ran before the first segment, the runtime includes
its timestamp in the start check. The flight lock keeps the queries from
being recycled during this read. For example, `Ok([true, false])` means only the start was
available. A driver can publish query results late. These bits cannot
identify a faulting instruction or authorize retirement. An explicit
`VK_ERROR_DEVICE_LOST` from this check enters the usual loss path
with `vkGetQueryPoolResults` as the failing call. Other errors leave
the command pending. No extra queries are recorded during rendering.

The high 32 bits of a live command buffer tag identify the PVG task.
The low 32 bits hold the first FIFO stamp of the group. Each pipeline
tag holds the task-local object ID in its low 32 bits. Render tags carry the
first four bytes of the translated state's content digest in the high
32 bits, in display order. For example, `render 0xd713f3300000003a`
identifies the replay's digest prefix and object 58. A prefix can
collide and does not identify a driver binary or a draw-time variant.
The worker logs command history on device loss, preferring the snapshot
from the fault report when available.
An error from a synchronous submission on a lost device is fatal to the
worker, just as a failed asynchronous completion is.

Two gated Vulkan tests require the submitted tag and an unavailable end
timestamp before opening the gate or injecting a wait error. A timeout
alone never advances a guest stamp, releases in-flight memory or declares
device loss. A driver that continues to return timeouts can still
leave the guest waiting.
The recheck does not prevent an illegal instruction.

The [scanout converter](src/gpu/scanout.rs) submits directly to Vulkan
and waits on its own fence. Once the submit succeeds, a transient wait
error, including an allocation failure, leaves the source and destination
in use. C1 retries the fence wait without resubmitting or recycling either
buffer. A confirmed device loss from submit or wait is reported to
metal2vulkan after releasing the queue lock.

### GB10 memory compaction

On 20 December 2026 several WebGPU tests on the eight-vCPU 27.3
guest stopped presenting for tens of seconds. The host kernel logged
`NV_ERR_NO_MEMORY` in `_memdescAllocInternal`. In one such interval
the Normal zone had over 64 GiB free, but no free block of 2 MiB or
larger. The driver can satisfy some requests from its own page pools.
The kernel log alone does not identify the requesting client or
the page size of a failed request.

The C1 thread was inside metal2vulkan's `make_allocation` and the
NVIDIA ioctl. Kernel samples in the same thread showed
`nv_alloc_system_pages`, direct compaction, page migration and KVM
stage-2 invalidation. Other GPU clients waited on the NVIDIA driver
lock. During the Spookyball run the host recorded 86 direct compaction
stalls, 49 failed attempts and 12 seconds of full memory pressure.
After a second guest stopped, over 21 GiB was free in blocks of at
least 2 MiB. The next eight samples, including Spookyball, ran on
the same C1 worker with no compaction stalls.

On Linux GB10 devices (`10de:2e12`), [C1](src/gpu/texture_pages.rs)
samples `/proc/buddyinfo` at most once per 100 ms while creating pooled
images. It tries system pages when Normal zones have at least 2 GiB free
but less than 256 MiB in blocks of 2 MiB or larger. It switches back at
512 MiB in large blocks. These are experimental thresholds for fragmentation.
Unknown readings and low total free memory select the normal driver path.

The [runtime](../../tools/vmapple/pvg/experiments/texture-pages.patch)
checks Vulkan support before honoring a request for system pages.
For eligible 16–64 MiB private texture blocks, it exports a fresh sealed
memfd through `/dev/udmabuf` and imports the dma-buf as Vulkan memory.
The image keeps its optimal tiling. The renderer charges the pages to
the runtime's host budget and releases the charge with the allocation.
The pool keeps a native 16 MiB reserve for ordinary private takes.
Only images created with compatible external memory can reuse an imported
block. Guest imports, heaps, dedicated images and shared buffers keep
their original allocation paths. Missing export support, incompatible
memory types and rejected handles leave allocation to the driver.

Use `VVV_C1_TEXTURE_MEMORY=driver` on the worker to disable the fallback
or `VVV_C1_TEXTURE_MEMORY=system` to exercise it on a healthy GB10.
For an isolated test, run
`VVV_C1_TEXTURE_MEMORY=system tools/vmapple/pvg/rt test retired_4k_float_target -- --ignored --nocapture`.
Look for a `C1 GB10 private DMA-BUF` line with `last_bytes=66846720` on
this driver. The test checks both corners across retirement and reuse.
The fallback can cost extra time on a healthy host. It cannot prevent
compaction by other clients or by driver allocations outside these blocks.

On 21 December 2026 we replayed the Normal-zone counts recorded at
23:42:49 and 23:47:00 on 20 December in an isolated GB10 build. Alternating
the samples twice while four textures stayed live produced one imported
and one native block. All four colors read back correctly. With the driver
override all four fit into one native block. This checked the switching
logic without recreating host-wide fragmentation.

For a cost comparison, we booted 27.3 with each policy on the same
healthy host, ran Metaballs, Spookyball and Marching Cubes in Safari,
then measured three 18 s AppKit motion rounds at 3840×2160. Both runs
used eight vCPUs, split affinity and immediate local BGRA leases. All
three samples rendered with one WebKit GPU process per boot. One
interrupted automatic run changed resolution and was discarded. The
automatic measurement was repeated after the desktop had warmed up.

| Texture policy | Visible FPS | Mean gap (ms) | Median round p95 (ms) | CPU ms per visible move | Host compaction stalls |
| --- | ---: | ---: | ---: | ---: | ---: |
| Automatic, native throughout | 114.76 | 8.71 | 10.12 | 20.16 | 0 |
| System pages forced from boot | 78.33 | 12.73 | 21.25 | 28.55 | 0 |

Forcing system pages from boot also affects long-lived surfaces.
These measurements do not predict the cost of a short fallback or
establish that it prevents a stall during real fragmentation.

On the healthy host a 96 MiB Safari download from guest localhost
completed during eight Spotlight open and close cycles at 2752×2064.
No gap between presents reached one second. In one 323 ms gap the
PVG request slot was occupied for about 219 ms. Both the renderer and
the block thread had samples waiting on locks. The direct compaction
counter stayed unchanged.

A temporary probe compared private pool retention policies on the same
boot without the download. The original pool freed 162 of 168 idle
allocations because of the 256 MiB limit on idle long allocations.
We tested a four-second grace period for active private pools with
up to 768 MiB idle. Shortage and quiet-device cleanup stayed unchanged.
Six groups of four Spotlight cycles ran in order A C B B C A. These
are means after excluding the first cycle of each group. Background
free time overlaps foreground work.

| Policy | Background free time per cycle | Longest sampled pending request interval per cycle |
| --- | ---: | ---: |
| A, original | 264.9 ms | 69.4 ms |
| B, extra time with the original limit | 234.6 ms | 89.3 ms |
| C, extra time and higher limit | 141.7 ms | 72.8 ms |

Keeping more idle memory reduced work on the block thread. The
longest waits showed no consistent improvement. C1 retains the
original limits.

For a repeat, record the host time and the affected worker PID.
Check `journalctl -k`, `/proc/buddyinfo`, the `compact_*` counters in
`/proc/vmstat` and `/proc/pressure/memory` while the desktop is stuck.
Column zero of a zone's block counts is one host page, and column
N represents blocks of 2^N pages. Compare the worker's user and kernel
stacks with the stalled interval in `frames.log`. A quiet desktop can
also have long gaps between presents. The motion benchmark records
[host counters](../vmapple/README.md#measurement) at round boundaries.

The worker reports pool sizes and allocation costs on the first present
and every 300 presents. `private_bytes` includes `private_idle_bytes`.
These and `shared_bytes` are current sizes of the runtime's block pools.
They exclude other clients and driver-internal caches. Difference
`alloc_calls` and `alloc_us` between two reports for the count and
duration of Vulkan allocations on consumer threads. `maker_alloc_us`
tracks background allocations. `alloc_max_us` is the longest consumer
allocation since startup. A change in that maximum after recovery
helps identify a long stall even with profiling disabled.

### First-use pipeline compilation

`pipeline_us` and `pipeline_max_us` report cumulative Vulkan pipeline
creation time and the slowest single creation call in microseconds.
`pipeline_hits` and `pipeline_misses` count valid driver feedback on
the supplied Vulkan cache. A miss can still benefit from the driver's
own disk cache. Creation times can overlap on different threads.

During a cold boot of 27.3 on 21 December, pipeline creation took
4.63 s in a 4.73 s WindowServer render pass and 2.09 s in an application
pass. The guest reported IOFence timeouts during both. The following
tests used eight vCPUs and a 3840 × 2160 desktop. Each row is one boot.

| Cache state | Longest FIFO command (ms) | IOFence timeouts |
| --- | ---: | ---: |
| Both empty | 4,738 | 4 |
| Same binary on next boot | 100 | 0 |
| New directory, copied pipeline cache only | 2,501 | 3 |
| New directory, copied both caches | 161 | 0 |

The driver cache helps even after the runtime has saved its pipelines.
Reuse cannot avoid first-time compilation of new shaders. A separate
cold build that requested disabled optimization for graphics pipeline
libraries still logged four timeouts. C1 leaves that flag unchanged.

### Safari activity during the motion test

On 21 December the eight-vCPU 27.3 desktop restored Safari with an
animated OpenCode tab. WebKit and the video decoder consumed CPU even
when the user was idle. We changed the selected tab between pairs of
4K AppKit rounds. Each pair had two 18-second measurement windows with
the split affinity above, immediate local leases and the same Vulkan
allocation trace. No round recorded a host compaction stall.

| Selected Safari tab | Visible FPS | Mean gap (ms) | Median visible p95 (ms) | Combined CPU | 1,425,408-byte allocations |
| --- | ---: | ---: | ---: | ---: | ---: |
| OpenCode | 100.75 | 9.92 | 17.19 | 294% | 617 |
| Static article | 114.89 | 8.70 | 9.95 | 233% | 0 |
| OpenCode again | 98.89 | 10.11 | 17.34 | 291% | 606 |

During the first pair, allocation calls overlapped 90 of 111 producer
gaps over 16.67 ms. The recurring size accounted for 1.13 seconds
of allocation time across 36 seconds. In a separate 18-second check
all 298 imports of that size had distinct guest page lists. Each
1,411,264-byte resource spanned 87 guest pages. Increasing the import
cache capacity cannot turn those requests into hits. The tab also
changes decoding, composition and the number of frames with identical
window positions. The comparison measures their combined effect.

### GB10 desktop comparison

The workload moves a 680 × 490 point AppKit window for 20 seconds on
a 3840 × 2160 desktop at 2× scale. It counts completed frames from
`frames.log` and detects visible motion from the window edge on
`display.sock`. Each round uses the middle 18 seconds. These results
include local SHM output but exclude network encoding and playback.
The host is shared, and background guest activity varies across boots.

For the CPU comparison, start each guest from the same disposable
storage. Begin warmup after 190 presents. Run the three commands above
on each boot, including all seven warmups so that startup services have
time to settle. Use all four rounds from the second invocation. Divide
total visible changes by 72 seconds, take the median of the four p95
frame gaps, and divide aggregate CPU time by the sampled wall time.

The paired run used macOS 27.2 build 26B123 on the GB10. C1 ran first
in strict mode against stock metal2vulkan `2868a1c`. The second boot used
Reims `f3cbad7` with the historical patches on metal2vulkan `fa07d59`.
Extra profiling was off for both workers. Each passed all six rounds
of the Metal IOSurface test after the motion test.

| Measured over four rounds | C1 | Reims |
| --- | ---: | ---: |
| Completed FPS | 32.65 | 28.53 |
| Received FPS | 32.62 | 28.51 |
| Visible FPS | 32.36 | 28.18 |
| p95 gap (ms) | 49.13 | 54.98 |
| Worker CPU | 81.76% | 149.74% |
| Bridge CPU | 37.49% | 34.64% |
| VM CPU | 142.11% | 125.13% |
| Combined CPU | 261.35% | 309.51% |
| CPU ms per visible change | 80.76 | 109.86 |

C1 delivered 14.8% more visible changes and used 15.6% less combined
CPU. Worker CPU fell by 45.4%, more than offsetting the increases in
VM and bridge CPU. Neither reached 60 visible FPS. Including all seven
warmup rounds gives 31.99 FPS at 341.1% combined CPU on C1 and
28.03 FPS at 373.0% on Reims.

The blit figures are medians of the per-round percentiles, in milliseconds.
Each round verifies the last copy byte for byte in both cases.

| Destination | C1 p50 | Reims p50 | C1 p90 | Reims p90 |
| --- | ---: | ---: | ---: | ---: |
| Reused | 2.225 | 2.495 | 4.390 | 3.690 |
| Fresh | 14.345 | 17.775 | 22.165 | 24.525 |

Reused destinations still had a slower p90 on C1. Another remaining
cost is restoring and storing full-size render targets. In a separate
profiled run during development, runtime backing copies totaled about
1.3 GiB per moving frame. Most were for missing linear image features.
The live path retains the runtime fallback for mixed render passes.

### Measuring backing copies during motion

`build-timing` creates a separate worker from a
[patched copy](../../tools/vmapple/pvg/experiments/copy-timing.patch)
of the pinned runtime. It leaves the default C1 worker and runtime checkout
alone. Use the same disposable storage and benchmark commands as above.

```sh
tools/vmapple/pvg/rt build-timing
worker="$PWD/.cache/pvg-rt/experiments/timing/release/vvv-pvg"
VVV_C1_PROFILE=1 tools/vmapple/pvg/desktop --benchmark --strict \
    --worker "$worker" --storage "$copy" "$guest"
```

After the seven warmups and four measured rounds, pass the **second**
motion file to [copy-times](../../tools/vmapple/pvg/copy-times).

```sh
tools/vmapple/pvg/copy-times "$session/motion-<timestamp>.json"
```

The backing probe inserts Vulkan timestamps at `ALL_COMMANDS` around each batch
of buffer-to-image restores and image-to-buffer writebacks in
`over::record_side`. Each interval includes both barriers and layout
changes. The probe covers uploads before a Metal command buffer starts.
It excludes explicit blits, scratch saves during import, scanout and SHM
output. The ordinary `gpu` counter overlaps these intervals.

C1 drains earlier work before display and reads the queries after
presentation without another queue wait. The default skips the first 800 presents
(`VVV_C1_COPY_SKIP`) and alternates 32 frames on and 32 off
(`VVV_C1_COPY_BLOCK`, zero for continuous timing). Both groups still log
counters. The analyzer matches each sequence to `frames.log`, keeping
only intervals entirely inside an 18-second measurement window. It checks
each timed frame's batches, transfer counts and bytes against independent
runtime totals, and rejects missing timestamps. GPU share divides summed
copy time by summed present intervals. Visible FPS comes from the window
edge detector across **both** groups.

Two strict GB10 runs used macOS 27.2 build 26B123 as above, with
`VVV_C1_PROFILE=1`. Each row covers the four measured rounds. The second
probe also tracked format, size and same-direction image handle reuse.
The difference between boots includes variation in host and guest load.

| Probe | Timed / control frames | Visible FPS | Timed / control gap (ms) | Restore (ms) | Writeback (ms) | Total mean / p95 (ms) | GPU share |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Direction | 1,310 / 1,309 | 36.40 | 27.40 / 27.48 | 6.44 | 3.52 | 9.96 / 13.98 | 36.35% |
| Direction and texture | 1,167 / 1,200 | 32.69 | 30.64 / 30.11 | 7.28 | 3.55 | 10.82 / 14.89 | 35.32% |

On the second boot, all 1,283 MiB per timed frame used shared backing.
Screen-sized RGBA16Float textures accounted for 98.13% of the payload,
with a median of 12 restores and 7 writebacks per frame. Batches of
only these textures took 9.11 ms per frame. Mixed batches took another
1.71 ms. The probe attributes no fraction of a mixed batch to an
individual texture. Of all bytes, 83.3% used a Vulkan image handle
already seen in the same direction since the preceding present.
This identifies reuse opportunities, subject to
[shared memory visibility](#visibility-of-shared-memory).

At 32.69 visible FPS, the average visible change took 30.59 ms. Reaching
45 FPS needs 22.22 ms, a saving of 8.36 ms using unrounded figures.
GPU time may overlap CPU work. Removing a batch can save less wall time
than its measured duration. Test changes against visible motion with
profiling disabled. Both measured boots passed all six byte-verified Metal
surface rounds and missed the benchmark's 60 FPS threshold. An earlier
trial with timestamps from startup stalled before the first motion
round for unknown reasons and supplied no measurements.

### Grouping ready guest submissions

C1 [groups ready submissions](src/live/batch.rs) by default.
Set `VVV_C1_GROUP=0` to submit each packet separately. In a temporary
trace of three 4K motion rounds, all 39,394 indirect submissions had one
segment. Each had its own stamp, and 22,684 already had more bytes waiting
in the same ring. Combining segments inside a single packet would miss
this workload.

C1 checks the first packet's waits and prepares its resources as usual.
For a single asynchronous encoder on a child FIFO without an explicit
synchronize, it can snapshot up to 15 more consecutive packets from
the same task. The 32 outstanding packet limit still applies. The worker
never waits for the queue to fill. A separate experiment waiting for an
earlier GPU completion to collect more packets dropped the first two
diagnostic rounds to about 28 FPS and was removed.

- End the group before a different task or opcode, an explicit
  synchronize, a transfer that needs host access or a wait for an
  unpublished stamp. Check waits against guest RAM using the same
  wrapping comparison as normal dispatch. A wait for a stamp in the
  proposed group still ends it.
- A flag marking new guest contents normally ends the group. On the
  first use of an already imported plain buffer there is no staged
  state to refresh. Allow that case only after checking its pages
  against all earlier uses, including views.
- Missing objects take the ordinary path with two exceptions. Create
  private textures on an existing heap before recording so the runtime
  sees the placements. A standalone memoryless color attachment can
  also be created when its first binding discards both incoming and
  outgoing contents and has no resolve target.
- [Track imported pages](src/live/imports.rs) across bindings and texture
  views. Two different imports over a common physical page end the group.
  The runtime handles ranges and hazards within each block. For large
  scattered mappings, remember up to 128 disjoint peers per mapping
  through weak references to immutable page lists. Reusing an object
  number cannot reuse the old comparison.
- Reuse residency checks only within a group on the same task and FIFO.
  Match the full object ID and access mode. A read cannot authorize a
  write. Always recheck refresh and synchronization requests.
- Keep every encoder and its original load/store actions. Record all
  passes in a single command buffer. Any later packet in the group was
  queued before the guest could observe the first completion. After GPU
  completion publish all original stamps in order. A guest that waits
  for a stamp, edits memory and submits again always starts a new group.
- A failed recording is discarded before commit. Undo speculative
  placements and retry the head alone so a bad later packet faults at
  its own cursor. Never replay committed work.

For a group with a large preserved color attachment, C1 can start a
[read-only upload](../../tools/vmapple/pvg/experiments/early-restore.patch)
before recording the draws. The runtime reserves two queue slots together
or falls back to ordinary recording. The second command buffer tracks
aliases as usual and can use the uploaded pixels without copying them
again. The worker waits for both completions before publishing stamps.
If recording fails, it drains the upload before rolling back. This is
limited to copied shared attachments of at least 4,194,304 pixels.
The worker selects each pass's image before starting the upload. It
skips direct writes and skips any upload that an earlier write to the
same primary color in the group could invalidate.
Single packets and two passes on the same color target do too little
independent work to justify the extra submission.

Run both variants using the same benchmark procedure above. Leave
`VVV_C1_PROFILE` unset for the comparison. When profiling is enabled,
`grouped` counts the extra encoders recorded alongside the first.
The periodic `present` lines report cumulative Vulkan submissions and
texture copies, including the runtime's plane copies.

On the GB10, two strict macOS 27.2 build 26B123 boots used the same
4K motion test with seven warmups and four measured rounds each.
Individual submissions ran first. Both used stock metal2vulkan
`2868a1c` with profiling off. Both passed all six byte-verified Metal
surface rounds and missed the benchmark's 60 FPS threshold.

| Metric | Individual | Grouped |
| --- | ---: | ---: |
| Visible changes in 72 seconds | 2,468 | 2,413 |
| Visible FPS | 34.28 | 33.51 |
| p95 gap (ms) | 43.31 | 47.70 |
| Worker CPU | 95.91% | 81.96% |
| Combined CPU | 277.39% | 262.13% |
| CPU ms per visible change | 80.87 | 78.23 |
| Sampled Vulkan submissions per present | 15.34 | 12.20 |
| Sampled runtime texture copies per present | 22.67 | 23.43 |

The last two rows use differences between consecutive counter reports
300 presents apart. Only blocks completely inside a measured motion
window qualify. Each boot contributed four blocks, or 1,200 presents.
The comparison preceded a fix to remove page tracking on typed resource
deletion and a guard against grouping without page tracking.

Grouping cut sampled submissions by 20% and worker CPU by 15% in this
pair. Texture copy counts stayed high. Visible FPS and the p95 gap both
got worse, with overlapping FPS ranges across rounds. Grouping remained
opt-in at that point. Individual submissions averaged 29.17 ms per
visible change.

A separate grouped boot with the page tracking fixes used the
[copy probe](#measuring-backing-copies-during-motion) with its default
32-frame blocks. Over the four measured rounds it delivered 33.90 visible
FPS and passed all six Metal surface checks. The mean present interval
was 29.26 ms across 1,244 timed frames and 29.27 ms across 1,213 controls.

| Timed frames | Earlier individual texture probe | Grouped texture probe |
| --- | ---: | ---: |
| Mean restore (ms) | 7.28 | 5.66 |
| Mean writeback (ms) | 3.55 | 3.24 |
| Mean / p95 total (ms) | 10.82 / 14.89 | 8.91 / 12.15 |
| Copy share of present interval | 35.32% | 30.44% |
| MiB restored / written per frame | 809 / 474 | 661 / 475 |
| Median full-screen restores / writebacks | 12 / 7 | 10 / 7 |

These probes ran on separate boots. The lower restore traffic did not
translate into a clear improvement in the unprofiled motion comparison.
Writeback volume barely changed. Full-screen RGBA16Float images still
accounted for 97.88% of grouped transfer bytes. This led to the
[direct rendering experiment](#direct-rgba16float-attachments), which
keeps fallback images for [mixed render passes](#private-windowserver-captures)
and preserves [shared memory visibility](#visibility-of-shared-memory).

### Direct RGBA16Float samples

The ordinary worker can [sample guest RAM](src/gpu/direct.rs) without
restoring a full image. It keeps the general image for fallback and
adds a shader-accessible image over the same imported rows if the runtime
accepts in-place placement. Only single-plane, single-level RGBA16Float
IOSurfaces with identity swizzle, shader read and render target usage,
and shared or managed storage qualify. There is no second pixel store.
The extra image uses one descriptor slot. Set `VVV_C1_DIRECT=0` on the
worker to use the general image for every access.

Reads of a color target inside its render pass use that pass's image.
Resolve targets stay on the general image. Creating a texture view or
exposing a persistent GPU handle pins later reads to the general image.
This keeps argument buffer references valid. The runtime tracks writes
to the shared rows, including draws before a read in the same command
buffer. `rt check` samples a scissored draw, a CPU edit on scattered
pages and a subsequent draw in the same batch as a compute read.

On 21 December 2026 a temporary worker switched only the sampling
decision, in ABBA order, with both images allocated. This probe also
allowed BGRA8 and RGBA8. It used 27.3, eight vCPUs on X925, C1 on A725,
4K AppKit motion, immediate local leases and an animated Safari tab
behind OpenCode. Each row shows two 18-second scoring windows. The
copy counter covers complete 300-present blocks within each window.

| Reads | Visible FPS | Visible p95 (ms) | Producer p95 (ms) | CPU ms/move | MiB copied/present |
| --- | ---: | ---: | ---: | ---: | ---: |
| General | 100.67 / 101.50 | 16.49 / 16.72 | 15.83 / 14.65 | 28.52 / 29.19 | 319 / 320 |
| Direct | 104.11 / 106.00 | 16.52 / 15.92 | 15.02 / 14.69 | 27.11 / 26.75 | 256 / 256 |

The reduction is close to one 63.28 MiB image per present. A separate
probe that switched only RGBA16Float sampling saw a similar reduction.
Both direct rounds used less CPU per visible change. The p95 ranges
overlap. With Activity Monitor between OpenCode and Safari, even direct
reads left visible p95 above 24 ms.

In a separate run with those overlapping windows, we logged every third
present interval. Of 464 sampled intervals, 192 had two 4K color passes
and averaged 8.35 ms. The 41 with six averaged 26.64 ms. All 1,471
passes preserved and stored the color. The enclosing rectangle of each
pass's draw scissors averaged 98% of the target area. This bounds the
area possible to change, without establishing how many pixels changed.

### Ordered color writes on GB10

On GB10, a small update to the desktop could require copying the whole
4K image into a render target and back. A single RGBA16Float round trip
costs 126.56 MiB. The [worker](src/gpu/ordered.rs) can now write the
affected pixels directly to the shared rows. This uses a storage image
and ordered pixel interlock. It requires no linear color attachment
support. Set `VVV_C1_ORDERED_COLOR=0` on the live worker to keep direct
sampling and turn off the writes. `VVV_C1_DIRECT=0` disables both.

The pass must preserve and store a single-sampled primary color at
least 256 pixels wide. The only other permitted attachment is a
discarded memoryless color with its pipeline write mask disabled.
Depth, stencil, resolves, visibility queries, indirect command buffers,
argument tables, persistent views and conflicting bindings keep the
ordinary pass. Every draw has to qualify. Clearing and storing the
surface still uses the ordinary path.

The [shader variant](../../tools/vmapple/pvg/experiments/ordered-color.patch)
reserves fragment texture slot 126 and addresses the invocation's own
pixel. The interlock covers framebuffer fetch, shader execution and
the final store. Discard suppresses the store. Draws can replace all
four channels or use premultiplied source-over. The blend emulation
uses the GB10's observed intermediate precision and rounding. Barriers
around pipelines writing other textures cover dependencies between
different pixels. A per-worker thread compiles variants on first use,
with up to 32 jobs queued. A pending or rejected variant selects the
original pipeline for the whole pass. Results belong to the original
pipeline object even after the guest recycles a numeric ID.

Slot 126 is a bound storage image in the compiled fragment interface.
The runtime uses that access to order copies between the shared rows
and the ordinary render target. A direct store makes the render target
stale, so its next preserving load must read the updated rows even in
the same command buffer. Direct passes alone still need no backing
copies. When changing this interface, version both the render record
and the cached fragment function with `ORDERED_COLOR_KEY`.

Within a group of ready packets, two ordinary passes can reuse the
same render target. If the first stores it and the second preserves
it, the worker uses the ordinary pipeline for intervening draws to
that color too. This avoids storing and restoring the entire image
around a small direct write. Draws to other surfaces keep their own
image choices. The worker preserves command order and never waits
for another packet to extend this optimization across groups.

`tools/vmapple/pvg/rt check` runs the ordinary attachment checks first.
On a supported GB10 it also exercises a zero-copy reload, changes
between shared and general images in one command buffer, CPU edits to
scattered pages, sampling and view fallback. A three-stripe test
alternates direct and ordinary passes in both orders, checks the
entire surface and counts the backing copies. A grouped test adds an
interleaved draw to a second surface and checks that only the first
surface needs a restore and store.

Overlapping translucent triangles must produce identical bytes with
the fixed-function and ordered versions of the supplied test shader.
A single-color pass exercises the no-attachment sample count, cold
compilation and reuse of a pipeline ID.
When the [conformance](#metal-runtime-conformance) checkout and
LLVM assembler are available, the check also uses two upstream fixtures.
`exf_fetch_blend` reads back the previous fragment's color and
`smw_unread` discards every fourth column. Other shaders can round
intermediate floating-point values differently when recompiled.

### Selecting the final color pass

On 27.3 the single-draw pass usually left the render area implicit.
A temporary linear build used this observation to test direct writes
only when the guest specified both dimensions as zero. Both modes
sampled eligible RGBA16Float images in place. They alternated in ABBA
order with Activity Monitor over Safari, then BAAB after bringing the
animated Safari tab above Activity Monitor. OpenCode stayed in front.
Each entry covers two 18-second 4K motion windows on the same boot.

| Workload | Color writes | Visible p95 (ms) | CPU ms/move | MiB copied/present |
| --- | --- | ---: | ---: | ---: |
| Overlap | General | 26.86 / 28.32 | 40.02 / 39.35 | 413 / 410 |
| Overlap | Selective | 25.54 / 26.47 | 36.91 / 37.66 | 291 / 299 |
| Video | General | 16.72 / 17.15 | 29.04 / 29.34 | 265 / 264 |
| Video | Selective | 16.99 / 16.67 | 28.05 / 27.86 | 145 / 145 |

The selective runs saved about 120 MiB per present with zero measured
framebuffer fetch traffic. The overlap workload still missed 16.67 ms
at the producer in every run. An implicit area does not guarantee a
single draw or exclude framebuffer reads. This selection rule was
confined to the probe.

The linear build now checks the compiled fragment pipelines for
`[[color(n)]]` reads. It keeps the general image for a whole pass when
any pipeline can fetch a color, a command binds an attachment as a
texture, a resource list includes an attachment, or the pass uses
argument tables or a pipeline with unknown feedback behavior. This
decision precedes allocation of linear scratch space. The regular
build continues to use general images for color writes.

We compared that check with general writes on one 27.3 boot using the
same two workloads and ordering. Both modes sampled eligible images in
place. Each row covers two 18-second windows. Copy counts use the
complete 300-present blocks inside each window.

| Workload | Color writes | Visible p95 (ms) | Producer p99 (ms) | CPU ms/move | MiB copied/present |
| --- | --- | ---: | ---: | ---: | ---: |
| Overlap | General | 24.57 / 29.52 | 36.49 / 37.32 | 43.26 / 40.42 | 404 / 401 |
| Overlap | Checked | 26.55 / 25.86 | 34.64 / 32.08 | 35.17 / 36.32 | 272 / 268 |
| Video | General | 17.78 / 15.32 | 21.88 / 20.27 | 30.32 / 26.46 | 257 / 256 |
| Video | Checked | 17.53 / 14.26 | 21.22 / 20.69 | 29.47 / 25.73 | 145 / 145 |

The runtime reported zero framebuffer fetch copies during scoring.
Checked writes saved 111–133 MiB per present. Visible p95 moved in
opposite directions in the overlap pairs. The first control also had
unusually high VM CPU usage. All guest frame numbers were consecutive.
The reader leased all 5,730 overlap frames and missed one video frame
per mode. No host compaction stalls occurred.

### Direct RGBA16Float attachments

Writing directly to linear color attachments remains experimental on
the GB10. Build a separate worker with the
[linear attachment patch](#linear-attachment-experiment) and set
`VVV_C1_DIRECT=1` when launching it. Without this opt-in the linear
build uses the general image for both sampling and rendering. Older
linear measurements below predate the check for attachment reads.

```sh
tools/vmapple/pvg/rt build-linear
worker="$PWD/.cache/pvg-rt/experiments/target/release/vvv-pvg"
VVV_C1_DIRECT=1 tools/vmapple/pvg/desktop --benchmark --strict \
    --worker "$worker" --storage "$copy" "$guest"
```

This variant asks for both shader read and render target usage on the
second image. The runtime checks the format, layout, pitch and offset.

[Linear color attachments on NVIDIA](https://docs.vulkan.org/refpages/latest/refpages/source/VK_NV_linear_color_attachment.html)
require every color attachment in the pass to be linear. C1 selects the
linear image for a lone color target or for a specific pair seen in
WindowServer. In that pair the second color is a matching memoryless
texture with discard on load and no store. C1 supplies linear scratch
storage for that slot. It is private to the surface, allocated on first
use and reused until the surface is released. At 3840 × 2160 with packed
rows this costs 63.28 MiB per surface that uses the pair. Depth, stencil,
persistent secondary targets and other combinations use the original
images. Fragment reads of a color target always bind the image selected
for that pass.

A zero backing count can hide copies the runtime makes to read a color
attachment during rendering. A GB10 Vulkan query for a linear
`R16G16B16A16_SFLOAT` image over imported host memory accepted sampling,
transfers and color output. Adding either input attachment or feedback
loop usage returned `VK_ERROR_FORMAT_NOT_SUPPORTED`. The runtime copies
the required regions into a shadow image for those reads. The periodic
`present` lines and offline replays report these bytes separately.

To measure the direct path with [grouping](#grouping-ready-guest-submissions)
and GPU timestamps, use the commands below. For an unprofiled comparison
without grouping, add `VVV_C1_GROUP=0` to the first launch above.

```sh
tools/vmapple/pvg/rt build-linear-timing
worker="$PWD/.cache/pvg-rt/experiments/linear-timing/release/vvv-pvg"
VVV_C1_DIRECT=1 VVV_C1_GROUP=1 VVV_C1_PROFILE=1 \
    tools/vmapple/pvg/desktop --benchmark --strict \
    --worker "$worker" --storage "$copy" "$guest"
```

See [copy timing](#measuring-backing-copies-during-motion) for the
sampling windows and analyzer. The probe also times each group
of attachment-to-shadow copies, including both barriers and any clears
in that group. It excludes groups that only clear a shadow. It checks
the region and byte counts against the runtime. `copy_ms` still covers
restores and writebacks. `fetch_ms` covers attachment reads, and
`combined_ms` sums both per frame before calculating percentiles.

### GB10 direct rendering results

Three strict boots used the same disposable macOS 27.2 build 26B123
image and the 4K comparison procedure above. The order was direct,
direct with grouping, then stock C1. Each ran seven warmups, four
measured rounds with profiling disabled and six byte-verified Metal
surface rounds. The direct-only boot also allowed the runtime to query
input attachment support on the linear images. The GB10 rejected that
usage. The grouped build omitted this query and used the original
linear attachment patch.

| Four rounds at 3840 × 2160 | Stock C1 | Direct | Direct + grouping |
| --- | ---: | ---: | ---: |
| Visible changes in 72 seconds | 2,388 | 2,579 | 2,579 |
| Visible FPS | 33.17 | 35.82 | 35.82 |
| p95 gap (ms) | 48.66 | 43.78 | 44.67 |
| Worker CPU | 81.87% | 84.68% | 79.85% |
| Combined CPU | 262.78% | 276.83% | 261.40% |
| CPU ms per visible change | 79.17 | 77.21 | 72.94 |
| Sampled Vulkan submissions per present | 17.73 | 17.89 | 12.16 |
| Sampled backing MiB per present | 1,327.91 | 24.15 | 24.19 |
| Sampled attachment read MiB per present | 0 | 521.17 | 520.52 |

The last three rows use complete 300-present blocks within motion
windows. There were four, four and five blocks respectively. Backing
traffic includes setup copies. Across the two counters, direct rendering
with grouping cut volume by 59% and used 7.9% less CPU time per visible
change than stock C1. The 8% FPS gain is a single comparison on a shared
host. Combined CPU was similar. All three passed the Metal checks, though
the median p90 for reused destinations rose from 2.92 ms on stock C1 to
4.57 ms with both experiments. All missed the 60 FPS benchmark threshold.

A fourth boot used the combined probe and both experiments. The four
rounds delivered 35.26 visible FPS. All six Metal surface checks passed.
The analyzer matched 1,236 timed intervals and 1,311 controls, with mean
present intervals of 28.05 and 28.36 ms respectively.

| GPU copies per timed interval | MiB | Mean ms | p95 ms |
| --- | ---: | ---: | ---: |
| Buffer and image backing | 23.95 | 0.26 | 0.34 |
| Attachment to shadow | 515.06 | 6.90 | 10.46 |
| Combined | 539.01 | 7.16 | 10.78 |

The measured copies occupied 25.52% of the timed intervals. Attachment
reads averaged 43.18 copied regions per frame. The unprofiled result of
35.82 FPS means 27.92 ms per visible change, still 5.70 ms above the
45 FPS budget. The next target is the area and frequency of attachment
reads. GPU copy time can overlap CPU work, so the 6.90 ms is not a
prediction of the wall time that can be recovered. Keep direct rendering
opt-in pending broader visual and memory testing.

### Earlier synchronous worker

Both workers used the same disposable macOS 27.2 build 26B123 storage,
with the historical pins and patches
(Reims `f3cbad7`, metal2vulkan `fa07d59`) and stock metal2vulkan
`2868a1c` for C1.
AppKit reported 1920 × 1080 points at 2× and 120 Hz. For this historical
comparison we discarded the first of four rounds as warmup and used the
remaining three rounds, a total of 54 seconds per row.

The first pair ran Reims then C1 on fresh boots. The second pair ran
C1 then Reims after six rounds of surface copies and a 4K → 1080p → 4K
resize via the bridge. Whole-level copies (blit 318) were added between
the two pairs after the surface test exposed the missing command.

| Sequence | Worker | Completed FPS | Received FPS | Visible FPS | p95 gap (ms) |
| --- | --- | ---: | ---: | ---: | ---: |
| Fresh boot | Reims | 28.48 | 28.43 | 28.09 | 54.68 |
| Fresh boot | C1 | 21.46 | 21.46 | 21.11 | 76.15 |
| After blits and resize | Reims | 29.30 | 29.30 | 29.06 | 50.33 |
| After blits and resize | C1 | 19.78 | 19.76 | 19.41 | 75.49 |

C1 delivered 25% fewer visible changes on fresh boots and 33% fewer
after blits and resize. Both workers missed 60 FPS. The reader saw nearly
every completed frame. Between presents 900 and 2100 of the second C1
run, runtime counters advanced by 30,784 submissions and 60,529 texture
backing copies across all tasks. These counters exclude CPU scanout.
They count operations, so determining where time goes requires timing
the relevant stages.

The [IOSurface test](../../tools/vmapple/pvg/bench-surfaces.js) copies
a 2752 × 2064 BGRA8 texture through Metal command completion. The fresh
case includes allocation and mapping. Each of six rounds discards five
warmups per case, times 30 reused and 60 fresh destinations, and compares
the last copy in each case byte for byte. The table uses each worker's first six
successful rounds and reports the median of each per-round percentile
in milliseconds.

| Destination | Reims p50 | C1 p50 | Reims p90 | C1 p90 |
| --- | ---: | ---: | ---: | ---: |
| Reused | 2.48 | 1.89 | 4.39 | 4.54 |
| Fresh | 18.26 | 15.10 | 24.30 | 25.34 |

C1 had lower median blit times and slightly higher p90s. A packed texture
copy can take one buffer blit. Compositing exercises many render passes,
image transfers, completion waits and display conversion per frame.
The two measurements alone cannot attribute the desktop gap to one stage.

## Running the checks

Run these commands from the repository root on Linux. The wrapper prefers
the main checkout's workspace-local stable Rust toolchain. Upstream requires
Rust 1.98 or newer. Tests and inspection work without a GPU. The GPU checks
need Vulkan with host pointer import. The wrapper selects the NVIDIA ICD
when present. Set `VK_DRIVER_FILES` to override it.

```sh
tools/vmapple/pvg/rt build
tools/vmapple/pvg/rt test
tools/vmapple/pvg/rt check
tools/vmapple/pvg/rt test -- --include-ignored
```

The last command includes [GPU readback tests](src/gpu/staging.rs) for
scattered mip chains, volumes, views, asynchronous completion and private
readback. The [grouping test](src/live/batch.rs) checks the effects of
adjacent fills on shared RAM, first-use buffer validity, alias rejection,
published and pending stamp waits, explicit synchronization and rollback
when a later encoder fails. The [scanout test](src/live/display.rs)
checks all 65,536 half-float bit patterns on scattered rows with padding.
There is also a [daemon test](tests/daemon.rs) without macOS or KVM.
A simulated VMM connects three times to one daemon. It checks graphics-only
negotiation, a fresh display socket, reset register state and a supervisor
shutdown with the last guest still connected.

The [wrapper](../../tools/vmapple/pvg/rt) fetches the three product crates
from an [unmodified metal2vulkan revision](https://github.com/steelbrain/metal2vulkan/tree/34f0d7c2c839b5e70de5c64ae2224ffb22ae036a)
into `.cache/pvg-rt/sources/<revision>`. It also accepts a clean existing
`.cache/pvg-rt/upstream` at the pinned commit. The wrapper copies that
checkout to a directory keyed by revision and patch contents and applies
the [worker patch series](../../tools/vmapple/pvg/series.sh) there.
Use `rt build`, `rt test` and `rt check`
for C1. Use the wrapper for this crate. The stock checkout lacks the
required runtime patches. The wrapper uses this crate’s own lockfile.
The upstream workspace declares `GPL-2.0-or-later OR LGPL-3.0-or-later`.
The GPU checks use five [Reims test shaders](https://github.com/steelbrain/reims-vgpu/tree/f3cbad7fa3203cce9ae4d66a3e9887ad3c52573c/tests/suite/fixtures/shaders),
`compute_add`, `compute_sample`, `compute_texwrite`, `render_vdesc` and `render_color`,
plus the [argument probe](https://github.com/steelbrain/reims-vgpu/blob/f3cbad7fa3203cce9ae4d66a3e9887ad3c52573c/crates/reims-vgpu-vulkan/src/gpu/argument_probe.metal).
The wrapper downloads
only missing metallibs and verifies each SHA-256 before use.
The texture write check compares the entire imported page after the
compute dispatch and readback, including mip one and row padding.
The output tests use local Unix
socket pairs, so the test environment must permit socket operations.

### Vertex bindings and resource teardown

The render decoder accepts vertex sampler ranges (0x7f and 0x80) and
texture ranges (0x81). Vertex and fragment slots are independent. A zero
object ID clears the binding in just the specified stage.

Run the [vertex test](../../tools/vmapple/pvg/check-vertex-textures.js)
in a logged-in development guest. The two stages sample different
textures at texture slot 3 and use different address modes at sampler
slot 2. Both draws must produce RGBA (66, 153, 0, 255) in all 16 pixels.
The second draw uses the LOD clamp setter. Its single mip level checks
that command's dispatch without testing mip selection.

```sh
"$session/dev-ssh/run" 'osascript -l JavaScript' \
    < tools/vmapple/pvg/check-vertex-textures.js
"$session/dev-ssh/run" 'osascript -l JavaScript - 32 32' \
    < tools/vmapple/pvg/check-resource-churn.js
```

The [resource test](../../tools/vmapple/pvg/check-resource-churn.js)
creates 32 command queues with 32 memoryless render targets per queue
and checks every command buffer's completion. Repeat it in short-lived
processes during desktop motion to exercise concurrent task destruction.
Check the worker log for FIFO faults and the guest log for GPU restarts.
This is a stress test. Passing it cannot rule out a rare missed wakeup
inside the guest scheduler.

To exercise WebKit client exit during rendering, copy
[check-webkit-teardown.js](../../tools/vmapple/pvg/check-webkit-teardown.js)
and [check-webgl.html](../../tools/vmapple/pvg/check-webgl.html) into one
directory on the guest. Run this in that directory on a logged-in desktop.
Each invocation opens a temporary WebKit window and exits after a varying
number of milliseconds of confirmed WebGL activity.

```sh
for i in {1..24}; do
    caffeinate -du osascript -l JavaScript check-webkit-teardown.js \
        "$PWD/check-webgl.html" "$((220 + i % 6 * 207))" || break
done
```

Check for new queue faults on the host and run the vertex readback again
after the loop. An exiting web view can report a valid frame even when
its final command fails after the window disappears.

On 27.3, the final render packet could arrive at a cleared task object
table while resource deletes on another FIFO waited for that packet's
stamp. Before the teardown fix, a 36-exit run caught two such faults.
Afterwards 60 exits plus 32 more during 131,072 memoryless render passes
retired ten cancelled packets. There were no new FIFO faults, guest GPU
restarts or IOFence timeouts. The vertex readback still passed. This
reproduces the WebKit teardown race.

Longer runs on 21 December showed that WebKit can revoke a draw's
resources while other entries remain live. With two WebKit clients
exiting concurrently, one draw referenced resources 16 and 37, then
failed on binding 51. All three entries were empty. All three queued
deletes waited for stamp 4161024, beyond the failed draw's stamp
4160512. The other 48 live entries still existed 11 ms later. Waiting
for the entire table to clear would have faulted this draw.

Two further captures showed an object-list update from a different
task ahead of the deletes and an IOSurface texture surviving as an
input to a revoked render target. After handling both, the eight-vCPU
27.3 guest ran four WebKit clients for 42 exits each and three clients
for 39 exits each. Safari video remained active and a separate Metal
client completed 86,016 memoryless passes. All 285 exits reported a
WebGL frame. C1 retired 62 cancelled packets. Both texture readbacks
passed after each run. There were no FIFO faults, GPU restarts or
IOFence timeouts through shutdown on that boot.

On 21 December we tested one way that completed work can still leave
the guest waiting. A temporary worker withheld the first interrupt on
the resource FIFO while publishing all stamps normally. Before the
retry change, macOS 27.3 left the mask unread until a separate test
timer raised the interrupt. In a 2752 × 2064 motion run, three of six
delays of 500–1200 ms coincided with frame gaps of 784, 1125 and 886 ms.
On the other three occasions the guest kept rendering.

With retries enabled, macOS read the mask within 31.6–33.6 ms in all
18 delayed trials across two motion runs and a private texture workload.
The test timer never had to intervene in these trials. The
[daemon regression test](tests/daemon.rs) consumes the first edge and
checks for a retry while idle, preservation of a reused stamp slot,
and cancellation on acknowledgement and root teardown. The earlier
WindowServer hang had no interrupt trace to confirm a missed edge.

### Maps and Safari on macOS 27.3

On build 26C62, open github.com in Safari in SDR, launch Maps, zoom the
map and return to Safari. Reload, scroll in both directions and resize
the window. Check the page body as well as the toolbar. Check the worker
for queue faults and the guest log for `kIOGPUCommandBufferCallbackErrorHang`.
When Maps faulted repeatedly, WebKit.GPU also began dropping commands.

Maps can set one viewport (`0x83`, 60 bytes) and one scissor rectangle
(`0x76`, 48 bytes) after the depth bias at byte 680. If both setters
are absent, a 16-byte cull command at byte 700 leads directly to the
triangle fill mode (`0x7c`) at byte 716. The 2332-byte pass ends with
a render fence update (`0x18`) at byte 2316.

Render, compute and blit encoders share task-local Metal fences. The
runtime orders whole encoders, covering all requested render stages.
The [Metal regression test](../../tools/vmapple/pvg/check-render-state.js)
checks both array indices and fill modes, then reads the pixels through
a blit that waits for the render fence.

At `34f0d7c`, an isolated macOS 27.3 (26C62) guest on GB10 passed the
Metal check and [linear texture checks](../../tools/vmapple/pvg/check-linear-textures.js).
Safari displayed GitHub before and after Maps and WebGPU. Reloading,
scrolling and switching between 2752×2064 and 1984×1344 in SDR produced
no PVG queue faults or WebKit Metal errors.

### WebGL in Safari

Open [check-webgl.html](../../tools/vmapple/pvg/check-webgl.html) in guest
Safari. It draws a procedural image into a texture, samples it in a
second pass and compares a pixel each frame against a CPU calculation.
The test runs 90 frames per format and antialiasing mode, first with
RGBA8 and then RGBA16F if the float color buffer extension is available.
A third run binds two uniform buffers for consecutive scissored draws
and verifies both sides of the image. On the GB10, Safari in both 27.2
and 27.3 verified 540 frames including 180 with those buffer changes.
Look for a green result and check the worker log for queue faults.

WebKit can declare resources before it sets the pipeline. [Live
submission](src/live/arguments.rs) tracks those declarations, the buffer
bound to each stage and slot, and subsequent offset changes. At draw or
dispatch time, [the C1 adapter](src/gpu/arguments.rs) obtains the argument
layout from metal2vulkan. The pinned AIR decoder supplies pointee sizes
and alignments even for libraries without complete Metal reflection.

Queries 461 and 462 return task-local buffer addresses and texture handles.
Discarding a mapping preserves these references. Deleting the guest object
retires them. For a CPU-authored argument table, the worker takes a private
snapshot, verifies each buffer and texture against the stage's declared
resources and each sampler against the task's live sampler states, then
substitutes current device addresses and descriptor indices. It preserves
inline constants. A buffer pointer with no known extent must point at the
base. A layout with nested tables or arrays is rejected. A new pipeline
can reinterpret an existing slot, so the worker resolves it again.

A task can bind an argument buffer before querying a handle or keep
the buffer after deleting the last referenced object. When the task
has no live handles or residency declarations, C1 checks the AIR
parameter roles of each bound pipeline and caches the result per stage.
An argument buffer in either render stage or in a compute kernel requires
per-slot resolution. Unavailable metadata takes the same path. FIFO
lookahead stops before those packets so it cannot skip the check.

Both `rt check` and `rt check-linear` switch from an ordinary kernel to
the nested argument probe without rebinding the buffer. They verify
that the guard runs before any address query and after the last handle
is deleted, and that the unsupported nested layout is rejected before
GPU submission. The two captured WindowServer jump-flood pipelines
use ordinary buffers. The capture does not implicate argument tables
in the boot fault.

Forwarding unvalidated addresses from [Day 584](https://www.shadertoy.com/view/sfSyWD)
on 27.3 caused an NVIDIA Xid 13 and a frozen display. Checking only the
current import rejected a pointer after 43 seconds of animation. With
the object lifetime fix the page ran for over 100 seconds and again
after a reload. After reboot on the GB10 the animation advanced past
1,200 seconds, including a successful wake from display sleep. Check
that both the image and timer advance and inspect the worker and kernel
logs for faults. The page's FPS counter measures the shader workload
and does not establish a desktop frame-time percentile.

### WebGPU in Safari

Open [check-webgpu.html](../../tools/vmapple/pvg/check-webgpu.html) in a
WebGPU-enabled guest. It creates 4× RGBA8 and Depth16 attachments, clears
and resolves to a single-sample image, then checks 32 pixels through a
mapped buffer with 256-byte row strides. Look for a green PASS. The host
`rt check` also draws through a multisample view and compares both
store-and-resolve and resolve-only output after a second, scissored draw.

The [gallery](https://webgpu.github.io/webgpu-samples/) can exercise
multisampling before a sample draws anything. In the December 2026
[Hello Triangle script](https://webgpu.github.io/webgpu-samples/sample/helloTriangle/main.js),
`supportsDirectTextureAttachments` requests a 4× color target and a 4×
depth target. The original 27.3 GPU process aborted in Metal descriptor
validation. In a disposable 27.2 guest we reproduced this both with the
sample script and with direct Metal calls. Device information key 1
limits the sample count. Key 12 allows shared depth/stencil textures.
Changing key 1 alone left the depth validation failure in place.

C1 advertises contiguous runtime sample counts through 4×. It keeps
multisample attachment contents on the GPU and resolves color into a
separate texture. Single-sample paged depth textures use staged transfers.
The 32-pixel check passed on the disposable 27.2 guest and the live
27.3 desktop. Both gallery triangles rendered on both guests. Check
the WebKit GPU crash reports as well as FIFO faults because Metal can
abort before PVG receives a draw.

The live decoder accepts nil slot setters, split encoder records, indexed
indirect draws, visibility queries, scoped barriers and blend colors.
WebKit uses a vertex-only pipeline to validate indirect draws inside the
application's render pass. C1 keeps rasterization disabled and compiles
that pipeline for the active attachment formats and sample count.
`rt check` verifies that this draw leaves a color target unchanged.
The paging tests cover a six-layer array, cube faces and the two planes
of a depth-stencil texture. The direct row-copy path requires a linear
2D layout. Volume transfers go through the runtime, which has the full
descriptor and validates depth, Z offsets and image stride. A GPU test
copies two slices into a volume at Z = 1 and checks the readback and
padding. Uploading zeros to a full multisample RGBA8 or BGRA8 target
uses a render clear when the source is CPU-visible at submission start.

The 27.3 Metal probe reports argument-buffer Tier 1 with device information
key 33 set to `0x43` and key 42 set to `1`. The second key enables indirect
command allocation. Leaving it at zero made Text Rendering fail allocation.
Setting bit 5 of key 33 advertised Tier 2 and caused WebKit to use shaders
that write commands into indirect command buffers. C1 cannot execute those
writes. With Tier 1, Safari can still use its GPU validation passes and
indirect draws. The [live decoder](src/live/bundles.rs) also handles
CPU-authored direct and indexed render command records, copies between
matching layouts, and restores the parent bindings after execution.

Video Uploading can reuse an argument table while the declared frame
changes. C1 accepts a different pair of handles only for two matching
IOSurface planes (R8 luma and half-resolution RG8 chroma). Each pair must
come from one surface. The snapshot uses the draw's declared resources
and still goes through the usual handle checks.

For submissions with at least eight resources C1 [groups new imports](src/live/submit/uploads.rs)
in batches of up to 256 declarations. A buffer group takes up to 4 MiB
of distinct pages, with at most 512 KiB per buffer. It needs four new
buffers, or two for submissions with at least 128 resources. A cached
mapping can still be reused separately. Each buffer keeps its own length,
object lifetime and page list. An alias uses the ordinary import path.

Sampled, read-only RGBA16Float mip chains use a separate group because
views can keep them alive. C1 uploads two or more such images in one
command buffer, up to 1 MiB per image and 8 MiB per group. All their
levels must fit in the individual buffers. A failed upload removes the
new bindings so a retry can materialize the images again.

Buffer grouping limits the number of Vulkan imports during Animometer's
20,000 draws. Its WebKit GPU process
previously terminated in the command-buffer watchdog.

For gallery checks, verify the title and actual canvas after loading
each page. Keep collecting FIFO faults through tab closure. Compare two
frames of animated samples and check the WebKit GPU process and crash
reports. A clean worker log alone misses page errors. Allow 40 seconds
for Render Bundles, 20 for Worker and at least 45 for Animometer at its
default 20,000 triangles. For the high-DPI resize sample, inspect a
native-resolution crop. Downsampling its red and cyan checker gives gray.

On 20 December 2026 the 27.3 guest ran all 52 gallery defaults on the
GB10 with stock metal2vulkan `2868a1c`. The same WebKit GPU process
survived the run. Fifty samples rendered normally. Timestamp Query
rendered its fallback cube and reported that queries were unavailable.
The first 51 samples, including that fallback and 48 seconds of
Animometer, ran without a FIFO fault. These are visual smoke tests
of the default settings.

[Marching Cubes](https://webgpu.github.io/webgpu-samples/?sample=marchingCubes)
exposed two independent failures after both 3D uploads succeeded.

1. At pipeline creation metal2vulkan refused the compute function with
   `PrivateMemory`. Its read-only tables used 21,744 bytes per thread,
   above the 16,384-byte limit. At `34f0d7c`, upstream stores large
   constants with the pipeline. C1 no longer needs its private packing
   scheme. The [compute regression](../../tools/vmapple/pvg/experiments/constant-tables.patch)
   reads signed entries at the end of a 5,123-word table on the GPU.
   The WebGPU sample also rendered and rotated in the isolated guest.
2. Once the pipeline compiled, C1 rejected compute opcode `0xc9`.
   C1 now validates the indirect buffer, offset, range and threadgroup
   dimensions. The GPU reads the three group counts at execution time.
   The [hardware check](src/check.rs) writes the counts with a blit
   into the last twelve bytes of the buffer and checks that exactly
   96 words change.

The sample displays a mesh and responds to the rotation speed control.
The default speed is zero. In a 20 s trace around a 13 s run on
21 December, C1 spent 2.16 s waiting for 2,294 synchronous packets and
2.48 s waiting for 3,393 separate texture readbacks. The host reported
zero direct compaction stalls during this run.

The [live decoder](src/live/submit.rs) now checks the declared resources
and actual bindings for aliases before combining a compute dispatch
and its readbacks. Every task tracks imported physical pages, including
views that survive deletion of their original object. Separate waits
remain for explicit synchronization, overlapping imports, multiple
output views of one image and other unsupported cases. To bound the
alias check, the combined path accepts at most 256 declarations, 1,024
binding references and 16 outputs per packet.

Repeating the trace on the same eight-vCPU 27.3 guest at 3840×2160
showed 4,416 readbacks in 2,944 compute submissions. Separate readbacks
fell to 134 and their waits took 0.11 s. Waiting for the combined work
took 2.59 s. Both traces cover the whole worker, including page startup
and closure. The longest continuous stretch of display gaps over 100 ms
had a median gap of 698 ms before the change and 520 ms after. Two
untraced repeats on the new worker gave 530 and 508 ms. These are short
samples of a very slow workload. The display still updates at roughly
2 FPS while the mesh is visible.

Some gallery runs also encountered
[host memory compaction](#gb10-memory-compaction) and WebKit GPU
process exits. Check the kernel log alongside the guest and worker logs.

With the compact tables and indirect dispatch enabled, a fresh,
uninterrupted run on 20–21 December 2026 covered the 52 defaults in
10 minutes 45 seconds. All 51 samples other than Timestamp Query
rendered, including Marching Cubes. Timestamp Query showed the same
fallback. One WebKit GPU process survived the entire run. No worker
fault, NVIDIA allocation error or direct compaction stall was recorded.
The 27.2 guest was off throughout this run.

### Metal runtime conformance

Run the [upstream replay](../../tools/vmapple/pvg/conformance) on the host
GPU against the Apple hardware recordings from the same revision as C1.

```sh
tools/vmapple/pvg/rt conformance
tools/vmapple/pvg/rt conformance --worker
tools/vmapple/pvg/rt conformance --worker --alias-tests
tools/vmapple/pvg/rt conformance depthstencil-faces buffer-depth-samples-s8-54-4
tools/vmapple/pvg/rt conformance --resource-tests
tools/vmapple/pvg/rt conformance --import-tests
tools/vmapple/pvg/rt conformance --candidate --resource-tests
tools/vmapple/pvg/rt conformance --candidate --import-tests
tools/vmapple/pvg/rt conformance --candidate --graphics-tests
tools/vmapple/pvg/rt conformance --candidate --runtime-tests
tools/vmapple/pvg/rt conformance --candidate --suite-tests
tools/vmapple/pvg/rt conformance --candidate
```

The first run downloads the full source archive and uses the workspace
Podman store to provision LLVM 21 under `.cache/pvg-rt/conformance`.
Set `METAL2VULKAN_LLVM_AS` to an existing workspace assembler to skip
that step. The archive omits Cargo.lock. The wrapper supplies the
[replay lockfile](../../tools/vmapple/pvg/conformance.lock). On a pin
change update the archive checksum in `tools/vmapple/pvg/conformance`
and verify that the locked build still succeeds.

The runtime tests use Vulkan validation and a fresh process per test.
They run from the source checkout so the upstream helper finds its fixtures.
Only these test builds apply a [closure type annotation](../../tools/vmapple/pvg/experiments/storage-alias-test.patch)
needed by Rust 1.100 in an upstream test.
The wrapper provisions the validation layer in the workspace unless
`VK_LAYER_PATH` is set. `--resource-tests` covers texture rows, samplers,
storage writes and argument buffers. `--import-tests` checks host and
DMA-BUF imports, visibility and release. `--alias-tests` checks mixed
heaps, overlapping buffer and texture placements and ordering after
attachment reads. `--graphics-tests` exercises draw, compute, blit,
two-plane targets and sampling. For the worker it also checks the idle
allocation policy and stalled GPU waits. `--runtime-tests` runs the complete
runtime library test binary built with `--cfg m2v_gpu`, including
the four smaller groups. It leaves `m2v_gpu_hazards` off. Libtest's
ignored subprocess helpers and timing reports are counted separately.
The runner stops on a signal or the upstream GPU hang exit code (86).
Use `--suite-tests` to run the conformance crate's own tests, including
its three device checks, serially.

By default the replay builds unmodified upstream. `--worker` applies the
[same patches](../../tools/vmapple/pvg/series.sh) and memory accounting
source as the production worker. It still runs the host replay adapter,
without the VM, PVG decoder or presentation path. The adapter keeps the
runtime defaults for texture allocation, progress checks and idle memory.
C1 selects the GB10 settings when it creates its device.

On GB10 with NVIDIA 620.73.04, a 64×64 RGBA32Float texture and a buffer
at offset zero in the same private heap can disagree after a shader
writes through a linear texture over the buffer. In 8 of 16 fresh
processes on stock `34f0d7c`, a subsequent blit read incorrect words
despite the barrier between the two writes. The buffer-only pool cannot
hold a heap that also needs optimal images.

For GB10 heap buffers flagged by the runtime for possible alias
compression, [C1](../../tools/vmapple/pvg/experiments/heap-linear.patch)
reports `OverCause::ImageMemory` and uses the runtime's separate image
and GPU copies. This can add transfers for those placements. Guest
imports and buffer-only allocations keep their existing paths. The
[worker alias test](../../tools/vmapple/pvg/experiments/heap-linear-test.patch)
checks both the placement query and the actual copy. It expects a
takeover barrier when the shader writes the heap bytes directly and
checks the resulting words in either case. The worker returned every
word correctly in all 16 fresh processes, each with four repetitions.

The worker and candidate include the signed-table test and XR alpha
blits. Texture-to-texture copies on RGB10A8_2P_XR10 also move the R8
alpha image across the same regions. Buffer blits transfer only the
packed color words. The Apple `two-plane-heap-blits` recording shows
writes to both planes, including 17-byte alpha rows for a 17-pixel
subregion. GB10 still refuses that recording's heap placement.

At `34f0d7c`, upstream handles out-of-range and unaligned dynamic vertex
strides through a shader variant. Stock matched all `vertex-stride-*`
recordings on GB10. The replay adapter now has its own whole-texture
and slice copies, resource declarations, reflection and stage function
lists. The local overrides for those operations have been retired.

`--candidate` applies the remaining [experimental patches](../../tools/vmapple/pvg/experiments)
to a separate checkout. The worker, the stock replay, the Metal recordings
and upstream's known gaps are independent of these experiments.

- Runtime getters expose texture usage, dispatch type, device ownership,
  function options, pipeline labels and drawing state properties.
- The replay adapter creates a pipeline on a worker thread and compares
  its result with synchronous creation using upstream's delivery logic.
- On integrated GPUs where the optimal image cannot bind to the shared
  heap, try linear tiling for a single-level, single-sample 2D color
  target. Check the usage, all view formats, allocation size, alignment
  and memory types before placement. Attachment reads use a shadow image
  on this path. The GB10 accepts linear RGBA8 here, but rejects a
  linear image with the attachment feedback loop usage bit.
- Where every memory type belongs to a single device-local heap, a
  single DMA-BUF import can use the first offered type if it is plain
  device memory, the buffer accepts it and the normal rule found a
  coherent type on the same heap. Keep the original Shared class for
  caller-mapped pages so the runtime cannot zero them. An fd offered
  only as device memory retains its Private class. The device-only
  binding does not guarantee host coherence. This experiment needs
  independent verification on other drivers. C1 uses host pointer imports.

On GB10 at `34f0d7c`, the worker and stock agreed on every one of
3,664 replay classifications. Both runs exited nonzero.

| Replay classification | Stock and worker, each | Candidate |
| --- | ---: | ---: |
| Exact | 820 | 893 |
| Announced differences | 1,783 | 1,796 |
| Divergent | 381 | 378 |
| Refused | 669 | 586 |
| Missing feature | 8 | 8 |
| Metal never returned | 3 | 3 |

The worker passed 158 graphics tests with Vulkan validation. Libtest
ignored one subprocess helper. These tests include copies of overlapping
XR alpha regions, writeback to a buffer-backed surface and a large signed
constant table. The candidate gained 86 exact or announced results over
stock and lost none. It also passed all 16 import tests, including the
checks that no zero fill changes the caller's DMA-BUF pages and that
each side reads the other's writes.

The two worker runs at `b266d42` and `34f0d7c` shared 1,559 recording
names. Of the 1,513 with identical JSON apart from `times`, 109 gained
an exact or announced result and 11 lost one. Ten `visible-tables-compute-*`
cases now refuse function-handle metadata that upstream leaves to the
consumer. In `render-then-sample-magnified-linear`, 30 unsigned byte
samples differed by one. Stock gave the same results at the new pin.

### Earlier conformance results

On the GB10 at `2868a1c`, stock passed 28 of 29 resource tests and 13 of 14 import
tests. Both failures were DMA-BUF allocations into type 3, including
a 64 KiB allocation. The candidate passed **29 of 29 and 14 of 14**.
The texture view test wrote through the imported allocation and the
64 KiB round trip on type 0 found no stale bytes in either direction.
The graphics suite including vertex strides and two-plane targets
reported 127 passed and one ignored subprocess helper. The new
regression read zero alpha instead of 255 at (1, 3) on the original
runtime. It covers partial, overlapping and whole-image blits and
both directions of a buffer-backed surface copy.

Before the lookup table and stride changes, the full candidate runtime
run passed **1,419 tests** with zero failures.
Upstream marked six subprocess helpers and three timing reports ignored.
This run includes the two shared-heap coherence tests, the managed
DMA-BUF test in both memory modes and the device policy check.
The GPU-enabled conformance crate passed all 1,143 tests (1,138 unit
tests and five integration tests). These check the framework and selected
device operations. The Apple recording verdicts are reported separately.
The host denied access to instruction counters and no lock counter was
configured. Those checks supplied no measurements.

On GB10 at `b266d42`, the worker and candidate each passed 135 graphics
tests with one ignored subprocess helper. The candidate checks shader
fetch for dynamic vertex strides with indirect command buffer support
both enabled and disabled, including a five-byte stride.

Replay compares the runtime against recordings of Metal, independently
of the guest. `announced` means the case accepts the reported differences.
The upstream checker also diagnoses gaps that have closed but are still
listed. At `b266d42` on GB10 the worker and stock agreed on all 1,574
recordings. The 1,572 recordings from `97e6de6` are unchanged. Of those,
nine former refusals now give exact or announced results and five now
diverge. Neither runtime lost an accepted case. Both new BGR10_XR blend
recordings (`modulate` and `screen`) diverge on GB10.

The candidate gained 146 exact or announced results over stock and lost
none. Two divergences reached a later refusal while reading the
texture cache, hazard tracking and optimization
properties (`texture-pairs-storage-crossings` and `texture-pairs-usage-crossings`).
All three runs exited nonzero. Two cases require separate CPU and GPU copies of
managed buffers. Metal itself never returned in three recordings. Remaining
refusals include private texture fills, sparse resources and tile pipelines.
Sampling and format conversion differences also remain on the GB10.

| Runtime | Exact | Announced | Divergent | Refused | Lacks feature | Never returned |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Stock | 194 | 475 | 268 | 632 | 2 | 3 |
| Worker | 194 | 475 | 268 | 632 | 2 | 3 |
| Candidate | 327 | 488 | 265 | 489 | 2 | 3 |

To see per-case changes, save the full output of the stock and candidate
replays separately. The [comparison script](../../tools/vmapple/pvg/compare-conformance.py)
requires matching case sets, a single device and complete verdict counts.
It exits nonzero on lost accepted cases. That comparison only checks for
regressions. Keep the replay exit codes alongside the results.

```sh
python3 tools/vmapple/pvg/compare-conformance.py stock.log candidate.log > results.tsv
```

## What the results mean

`check` builds a packed compute pass and a blit pass. It adds one to 65,536
words, copies the result through a second buffer to a 256 × 256 BGRA8
texture and reads the underlying RAM file after completion. It checks every
byte, including the input, intermediate results and guard pages, for eight
rounds on each layout. Reversing the order of 16 KiB pages exercises a
mapping with one run per page. A second task creates and drops 2,048
pipelines while the first stays live, exercising sampler index reuse
beyond the device's 3,999 slots.

[`blit.rs`](src/blit.rs) plans copies between buffers and buffer-backed 2D
textures in either direction, and between two such textures. It supports
matching RGBA8, BGRA8 (including sRGB) and RGBA16Float texels at slice and
level zero. A packed rectangle takes one buffer copy. Pitched rectangles
take one copy per row to preserve padding. Standalone images and unsupported
formats use the runtime image operations. For copies within one allocation
block, the planner checks actual row intervals before encoding. Disjoint
columns can share a texture. A copy onto the identical texture region
validates the bounds and issues no writes. Any write overlapping a source
row is rejected, even through another view with a different pitch.

`check` also clears an imported render target, first alone and then beside
a standalone target. It copies a 5 × 3 rectangle across a guest page
boundary, through an offset texture with a different pitch, and back to a
buffer. Reading that rectangle through a standalone image checks that
the runtime saw the buffer writes. Changing a pixel through the RAM file
after completion checks that the next GPU read sees a new CPU write.

[The drawing check](src/check/draw.rs) uses a serialized pipeline and two
packed Apple render segments. It clears to blue, draws a red triangle with
a scissor, changes a pixel from the CPU, then loads the attachment and draws
an overlapping green triangle with an index buffer. It compares every byte
after each completion. A separate run starts with poisoned RAM and records
both passes in one command buffer without the intervening edit. Both runs
cover contiguous and reversed guest pages.

A second test renders RGBA16Float stripes on reversed guest pages.
It checks every byte after a CPU edit, a switch to a persistent second
attachment and back inside a single command buffer, and creation of a
view. The linear build requires zero backing copies on the paired reload
and two when falling back to the general image.

### Linear attachment experiment

The GB10 advertises
[`VK_NV_linear_color_attachment`](https://docs.vulkan.org/refpages/latest/refpages/source/VK_NV_linear_color_attachment.html)
for linear BGRA8 and RGBA16Float. The pinned runtime supports it for exported
planes. The optional [experiment](../../tools/vmapple/pvg/experiments/linear-attachment.patch)
allows it for selected host memory imports when the feature is enabled and
every listed view format supports it. Each texture must opt in. A clear
can use the runtime's temporary attachment in a mixed pass. A fragment
shader that fetches the attachment cannot read that temporary image.
The wrapper builds this variant in a separate directory under
`.cache/pvg-rt/experiments`. The default build omits the linear patch.

```sh
tools/vmapple/pvg/rt check-linear
tools/vmapple/pvg/rt check --bench-clear
tools/vmapple/pvg/rt check-linear --bench-clear
tools/vmapple/pvg/rt check --bench-draw
tools/vmapple/pvg/rt check-linear --bench-draw
```

Observed extra GPU copies on the GB10, identical on both page layouts.
The counts include image backing and temporary attachment copies. They
exclude the blits requested by the guest. The original buffer-to-image
route took 16 extra copies for the eight render-target blits.

| 256 × 256 BGRA8 | Setup | Eight direct blits | Clear and store | Mixed clear and store |
| --- | ---: | ---: | ---: | ---: |
| Shader read, either build | 2 | 0 | — | — |
| Shader read and render target, default | 0 | 0 | 1 | 1 |
| Shader read and render target, experiment | 2 | 0 | 0 | 1 |

The two setup copies save and restore existing RAM around the initial
image layout transition. A full clear needs no previous pixels. Where a
temporary image is needed, only the copy back remains. `check-linear`
requires in-place placement for the main test surfaces. An incompatible
row pitch can still require a separate image.

The two draws with an intervening CPU edit took three backing copies on
the default build and zero with in-place placement. The batched version
needed one copy back on the default build and zero in place.

`--bench-clear` and `--bench-draw` each time 200 synchronous operations on
one reused 2752 × 2064 BGRA8 surface after ten warmups. They alternate red
and green, check the final pixels and padding, and exclude setup and
verification. The draw benchmark loads the target, draws a full-screen
triangle and stores it. It uses predecoded commands. On the GB10, two
runs per mode in default, linear, linear, default order gave the following
results, excluding initial placement.

| Full-screen draw | Copies per draw | Median times (ms) | p95 times (ms) |
| --- | ---: | ---: | ---: |
| Default | 2 | 0.924, 0.698 | 1.689, 1.438 |
| In place | 0 | 0.288, 0.323 | 0.759, 0.578 |

### Visibility of shared memory

The Apple PVG [IOSurface ring](https://github.com/steelbrain/reims-vgpu/blob/f3cbad7fa3203cce9ae4d66a3e9887ad3c52573c/crates/reims-vgpu-core/src/iosurface/ring.rs#L24-L56)
in the reference decoder has map, unmap and test commands. These commands
carry no CPU lock generation. Apple's [synchronize commands](https://github.com/steelbrain/reims-vgpu/blob/f3cbad7fa3203cce9ae4d66a3e9887ad3c52573c/crates/reims-vgpu-core/src/deserializer/blit.rs#L458-L490)
identify explicit visibility points. A guest can also read shared memory
after completion. The [guest RAM mapping](src/live/ram.rs)
supplies no dirty page source, and a write log alone would miss CPU reads.

Keep the GPU objects alive across submissions. For imported surfaces the
RAM bytes must be current when the host publishes completion. Report each
direct buffer access to the runtime so it can order transfers against
image accesses. After completion, treat CPU-visible contents as mutable.
Only private resources or a proven exclusive interval can keep newer
pixels solely in a GPU image. A live implementation must also honor
earlier guest synchronization events and distinguish [scheduling from
completion](https://github.com/steelbrain/reims-vgpu/blob/f3cbad7fa3203cce9ae4d66a3e9887ad3c52573c/crates/reims-vgpu-core/src/gpu_task/exec.rs#L150-L164).

### Private WindowServer captures

The [jump-flood check](src/check/jump.rs) uses a trusted 27.3 capture of
the five-pass RG16Float pipeline. Supply the original type-14 PVG
descriptor as `pipeline.state` and its single-function Metal libraries as
`vertex.state` and `fragment.state` in a private directory. Keep these
files outside version control. This check requires no frame manifest.

```sh
tools/vmapple/pvg/rt jump-flood "$PAIR"
```

The check builds a 294×294 grid of seeds at quarter-pixel offsets and
alternates two textures with step sizes 16, 8, 4, 2 and 1. It generates
the indices and constants locally and preserves the observed argument
offsets and masked attachments. It compares both half-float channels
against the nearest grid point at every pixel, first retiring each draw
and then queuing all five before retirement. Repeating step 2 in place
of step 1 in a test build produced a mismatch at (1, 0).

For the six-draw sequence use `tools/vmapple/pvg/rt jump-flood "$PAIR" --edges`.
Include `seed-pipeline.state`, `seed-fragment.state` and the original
PVG command segments `pass-0.segment` through `pass-5.segment`. This
capture shares the vertex library and uses buffers 1, 2 and 10 and
textures 36, 47, 50–54. The check generates indices, constants and
texture data locally. It blits a 222×222 square onto a transparent
background and runs the edge detector followed by steps 32, 16, 8,
4 and 2. It checks seed and coverage counts for opaque and half-alpha
squares, then compares every output pixel across RGBA8Unorm,
RGBA16Float and RGB10A8_2P_XR10. The two controls run at queue depths
one and six. The XR input exercises all 243 schedules. At each of five
boundaries the next encoder can share the current command buffer,
start a new one, or start after all earlier work retires. This covers
all 32 contiguous groupings, including some the live FIFO may exclude.
The replay checks the runtime's commit tags and pipeline counts for
each grouping. The pixel counts are specific to these shaders and geometry.

For the other replay commands, use a full capture directory containing
`frame.txt`, numbered `.state` files and `<stamp>-0.seg` files. The capture
data and extractor are separate from this crate.

```sh
tools/vmapple/pvg/rt inspect "$FRAME"
tools/vmapple/pvg/rt blur "$FRAME" 200
tools/vmapple/pvg/rt inspect "$FRAME" render
tools/vmapple/pvg/rt render "$FRAME" 200
tools/vmapple/pvg/rt render "$FRAME" 200 --batch
tools/vmapple/pvg/rt render-linear "$FRAME" 200
tools/vmapple/pvg/rt render-linear "$FRAME" 200 --batch
```

`inspect` checks the selected commands, descriptor records, references
and buffer ranges without opening a GPU device. It rejects unsupported
records in the selected subset. The development capture has 82 segments.

| Selection | Segments | Work | Pipeline states | Buffers | Textures |
| --- | ---: | --- | ---: | ---: | ---: |
| `blur` | 10 | 20 dispatches | 1 | 1 | 30 |
| `render` | 62 | 90 draws | 13 | 3 | 88 |

The render paths select scene, combine, init, jump1, jump2, outline, last
and copy. The remaining ten segments use tile shaders. The pinned runtime
has no tile dispatch API, so replay skips each entire tile pass.

The capture includes shader libraries, state and commands. It lacks vertex
data, indices, constants, pixels and IOSurface layouts. Replay uses zero
buffers and surrogate images. Indexed geometry can be degenerate. These
measurements cover command processing, attachment traffic and GPU completion.
They cannot establish visual fidelity, full-frame performance or guest FPS.

For this comparison both builds give the two managed RGBA16Float surfaces
synthetic packed backing in shared host RAM. The other textures are
standalone images with the recorded storage modes. In the development
capture, surface 273 is sampled and can stay in place. Surface 278 is
rendered beside a memoryless attachment. The final composite reads its
own color attachment. Allowing restricted linear placement on 278 led to
`FetchedAttachment` when the runtime needed a temporary image. Replay
therefore opts out of restricted linear placement for **any** target used
with a second color attachment, based on the selected commands.

To exercise the live selection rules instead, run
`VVV_C1_DIRECT=1 tools/vmapple/pvg/rt render-linear "$FRAME" 200`.
This keeps the general image for fallback and tests the attachment
prefix of each pass. Across 50 iterations of this replay, both separate
and batched recording used zero backing copies. The runtime still copied
49.1 MiB per iteration to read attachments. The same replay on stock
metal2vulkan used 21.78 backing copies per iteration with separate
recording and three with batching.

### Batching experiment

Each iteration decodes the selected bytes into reused storage, records all
passes and waits for completion. Resources are created once. Replay ignores
capture deletes. The default uses a command buffer per segment. The runtime
can group submissions, so copy counts vary. `--batch` preserves individual
encoders, load and store actions and command order inside one command buffer.
The runtime can keep an image current across passes and copy it back at
the end. The option also works with `blur`.

On the GB10 each build ran two blocks of 200 iterations per mode after ten
warmups per block, in separate, batched, batched, separate order. The copy
column gives the mean number of extra backing copies per iteration for each
block. All timings include decoding through completion.

| Render replay | Copies | Median times (ms) | p95 times (ms) |
| --- | ---: | ---: | ---: |
| Default, separate | 22.05, 21.96 | 6.771, 6.708 | 8.625, 8.817 |
| Default, batched | 3, 3 | 3.505, 2.544 | 4.465, 4.603 |
| Linear experiment, separate | 20.58, 20.93 | 6.302, 6.497 | 7.888, 7.992 |
| Linear experiment, batched | 2, 2 | 2.769, 2.942 | 4.128, 4.112 |

Batching had the largest effect in this replay. The extra benefit of linear
placement in the batched workload is inconclusive. Grouping a whole replay
is an offline experiment. [Live grouping](#grouping-ready-guest-submissions)
only considers a bounded sequence of already queued packets. It does
not defer completion until the end of a frame.

## The C1 and C2 boundary

- [`abi.rs`](src/abi.rs) decodes the Apple wire format into guest object IDs,
  offsets and typed commands. [Render decoding](src/abi/render.rs) covers
  color, depth and stencil attachments, color resolves, rasterizer state,
  triangle fill mode, scalar and array viewport and scissor setters, bindings,
  direct and indexed draws. [State decoding](src/abi/state.rs)
  handles the vertex layouts, color descriptors and samplers in this subset.
  The [legacy decoder](https://github.com/steelbrain/reims-vgpu/tree/f3cbad7fa3203cce9ae4d66a3e9887ad3c52573c/crates/reims-vgpu-core/src/deserializer)
  provides a reference for the record layouts.
- [`memory.rs`](src/memory.rs) owns the ordered page mapping, coalesces
  adjacent pages and validates disjoint buffer ranges. An import takes
  ownership of the mapping until the runtime's release callback runs.
- [`gpu.rs`](src/gpu.rs) and [its render module](src/gpu/render.rs) form the
  C1 adapter. They isolate metal2vulkan types, assign shader-visible
  texture and sampler indices and drain submissions before returning CPU
  access. The indices are shared across tasks and released with their owners.
  Guest IDs and runtime indices are separate.
- [`fixture.rs`](src/fixture.rs) and [`check.rs`](src/check.rs) keep the
  capture format and expected bytes independent of execution. A C2 Vulkan
  executor can use these same workloads and the upstream shader translator.
- [Live submission](src/live/submit.rs) resolves declared resources in
  order before decoding bindings. It retains views and their backing
  across guest ID reuse. The [FIFO scheduler](src/live/fifo.rs) observes
  cross-queue wait stamps. It publishes completion after the GPU finishes
  and any staged writeback has reached guest RAM.

A strict resize from 4K to 1080p and back previously exposed an empty
object slot. The worker now opens declared resources even if no draw
immediately binds them. Repeated strict resize tests passed after this
change, including after an IOSurface allocation workload. A final strict
boot with an empty pipeline cache passed both blit cases, the full resize
cycle and an Apple menu click followed by Escape. Keep testing rapid task
exits. Full placement writeback for argument
buffers, heap alias tracking, depth/stencil resolves, multisample arrays,
and tile dispatch remain outside this desktop profile. Avoid combining live
submissions across observable completion or synchronization points.
