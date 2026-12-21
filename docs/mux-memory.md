# Three memory readings in the mux

Linux Venus and macOS C1 share a reporting protocol.
Linux keeps its current allocation, mapping, scanout and VRAM limit behavior.

## What a viewer sees

Show the cost of running a session, with each backing allocation charged
once. Use the same caption in the picker and [Observe](mux-observe.md)
across VNC, RDP and Apple Screen Sharing. These are example values.

```text
Fedora KDE
RAM  6 / 16 GiB     VRAM  1 / 8 GiB     Host GPU  128 MiB

macOS 27.3
RAM  7.5 / 8 GiB    Host GPU  512 MiB
```

| Field | What counts | Linux | macOS |
| --- | --- | --- | --- |
| RAM | Allocated bytes in the VM's system RAM backing | Used / configured | Used / configured |
| VRAM | Live guest Vulkan reservations against the separate Venus budget | Used / cap, or used alone if uncapped | Omit |
| Host GPU | Extra graphics backing owned by the renderer, outside the first two categories | Used | Used |

The distinction follows the guest memory model. Both guests can run on
the same unified-memory GPU. The Linux BAR maps a host allocation into the
guest without making it guest system RAM. macOS has no separate Venus-style
budget. A private Metal image that requires extra host storage belongs in
Host GPU even if the guest requested it.

**Accounted bytes** are RAM + VRAM + Host GPU for Linux and RAM + Host GPU
for macOS. For the examples the sums are 7,296 MiB and 8,192 MiB. Compute
the sum from unrounded byte counts with checked addition. Show it as
`Accounted` in the expanded view only when every applicable field is
available in the same sampling interval. Keep the grid to three fields.

This measures backing allocated for the VM and its graphics worker. RAM
can include swapped pages, free guest pages and caches. Vulkan reservations
can exceed resident bytes. Opaque driver allocations, general process
memory, downstream bridge copies, streamer and encoder pools are outside
the scope. The sum is an estimate of attributable allocations. It cannot
predict free physical memory or whether a large allocation will succeed.

## Counting rules

Classify storage where it originates. A second mapping, texture view,
exported descriptor or lease adds zero. A separate copy with its own
backing adds its allocation size. Count pools at the allocation boundary,
including idle capacity, without adding their suballocations again.

| Event | RAM | VRAM | Host GPU |
| --- | --- | --- | --- |
| Linux allocates a 64 MiB Vulkan block and maps it through the BAR | Unchanged | +64 MiB | Unchanged |
| A second Linux context imports that block for scanout | Unchanged | Unchanged | Unchanged |
| C1 imports a 64 MiB IOSurface already in RAM twice | Unchanged | Omitted | Unchanged |
| C1 allocates a fresh 64 MiB block for a tiled copy | Unchanged | Omitted | +64 MiB |
| C1 retires the image but retains the block for reuse | Unchanged | Omitted | Unchanged |
| C1 frees that block's underlying Vulkan memory | Unchanged | Omitted | −64 MiB |

For storage the renderer owns, attach a byte charge to the backing owner.
Acquire it on successful allocation. Move it with ownership and release
it on the final free, including error cleanup and deferred destruction.
For a resizable pixel buffer charge capacity changes. A measurement failure
invalidates its field without changing allocation success or the guest cap.

### RAM on both platforms

Keep the [existing sampler](../crates/mux/src/memory.rs). Locate the VM's
`crosvm_guest` memfd through supervisor status, verify device and inode,
and use `min(st_blocks × 512, configured_bytes)`. Close the descriptor
after sampling. Imported regions remain part of this figure. A new GPU
mapping of an existing page never increments RAM manually.

### Linux Venus

- Read `VramBudget::total_used()` and `limit_bytes()` directly from the
  [existing cross-process budget](../crates/venus-renderer/src/vram_budget.rs).
  Keep [reservation and import rules](../crates/venus-renderer/src/memory.rs)
  unchanged. A renderer-created `vkr-host-mem` file for a charged Vulkan
  allocation already belongs to VRAM. Count neither its export nor its
  import again. VRAM follows the reservation lifetime. An external reference
  that survives its release can keep storage alive outside this estimate.
- Use a separate session counter for Host GPU. In both Rust backends,
  charge a successful blob-ID-zero `vkr-shmem` allocation once at global
  resource insertion, using the page-rounded length. Match the mappable
  shared-memory branch in [resource creation](../crates/venus-renderer/src/context.rs).
  Store the charge on `GlobalResource` or `MpGlobalResource`, alongside
  the owning descriptor. Both backends use the same page rounding as the allocator. Attaching
  the same resource to workers adds nothing. Drop the charge on global
  resource release or reset. A worker exit alone does not free a resource
  still owned by the parent.
- Include the [2D pixel backing](../crates/vhost-gpu/src/device/scanout.rs)
  and renderer-owned SHM frame or cursor buffers while retained. Count
  every allocated slot in the [v2 pool](bridge.md), including idle slots,
  once. Forwarding a read-only descriptor adds no new storage. Exclude
  guest iovecs, BAR address space, and references to existing DMA-BUF or
  opaque Vulkan allocations. The ordinary zero-copy scanout adds no charge.
- Keep the 4 KiB budget layout and `--vram` enforcement intact. The
  optional virgl backend has no equivalent counters. Report unavailable
  graphics fields until it has a provider.

The transport counter is local to the parent, outside the shared budget
page. The stats listener adds the device's 2D backing and outstanding
pixel buffers in the display sink. This requires no worker RPC or
additional worker mapping.

### macOS PVG

Use a single counter per boot and share it across all tasks. Classify
each backing as guest RAM, newly renderer-owned, or a reference to storage
already counted. A Vulkan import can represent any of these. Carry the
origin from the creator, independent of heap flags and import API.

| Path | Exclude as shared or already charged | Charge to Host GPU |
| --- | --- | --- |
| [C1](../crates/pvg/src/gpu.rs) | Ordered RAM views, IOSurface imports, aliases and cached guest mappings | Runtime pools, dedicated images, private heaps, staging and parameter buffers, renderer-owned scanout backing |


For C1 the [runtime patch](../tools/vmapple/pvg/experiments/renderer-memory.patch)
records new allocations at `memory::allocate` and removes their charge
on free. Existing imports bypass that counter. This counts
the [GB10 fallback](../tools/vmapple/pvg/experiments/texture-pages.patch)
once even though it imports a fresh renderer-owned DMA-BUF. Count a
[scanout target](../crates/pvg/src/gpu/scanout.rs) at its backing file
or host pixel buffer. Its Vulkan import and every reader lease add zero.
Keep the charge while a target is spare or leased. A draw that takes
space from an existing pool should perform no accounting work.

The [allocation tracker](../tools/vmapple/pvg/renderer_bytes.rs) keys charges by device
and memory handle. The [PVG reporter](../crates/pvg/src/report.rs)
adds separately owned scanout storage to its snapshot with checked addition.

Keep pool gauges, imported byte counts and `VK_EXT_memory_budget` usage
as diagnostics. Adding them together or subtracting guest mapping lengths
from driver usage can count the same bytes twice. Until a provider covers
the listed backing classes, return Host GPU as unavailable.

## Renderer to mux protocol

Add `gmem.sock` alongside [legacy `vram.sock`](vmapple-architecture.md#mux-memory-reporting)
in the session directory. The new socket has the same pathname length.
Existing clients require exactly two JSON numbers on the old socket.
Leave that reply unchanged on Venus. C1 only needs the new
socket. No change to `streamer.sock`, VMM handshakes or guest drivers.

Use Unix `SOCK_SEQPACKET`. On connection send one 32-byte snapshot and
close, with no request body. All integers use little-endian encoding.
Implement a shared codec in `vvv-bridge-proto` and make it a regular
dependency of `vvv-mux`. Serialize fields explicitly.

| Byte offsets, inclusive | Type | Field |
| --- | --- | --- |
| 0–3 | ASCII | `VGM1`, including the version |
| 4 | u8 | Backend, 1 for Venus, 2 reserved, 3 for C1 |
| 5 | u8 | Bit 0 means VRAM and limit valid, bit 1 means Host GPU valid |
| 6–7 | u16 | Reserved, zero |
| 8–15 | u64 | VRAM bytes |
| 16–23 | u64 | VRAM limit in bytes, zero means uncapped when bit 0 is set |
| 24–31 | u64 | Host GPU bytes |

Unavailable fields contain zero with their valid bit clear. A valid zero
means the renderer measured zero. Only Venus may set bit 0. Reject wrong
lengths, unknown versions, backends, flags, nonzero reserved bytes,
inconsistent fields and a backend inconsistent with the session type.
Do not clamp an over-limit sample or use a dynamic Vulkan heap budget as
a limit. RAM stays in the mux and never travels over this socket.

Use these test vectors for the example captions, in hexadecimal with
spaces every eight bytes.

```text
Venus  56474d3101030000 0000004000000000 0000000002000000 0000000800000000
C1     56474d3103020000 0000000000000000 0000000000000000 0000002000000000
```

In [vvv-gpu](../crates/gpu/src/main.rs) add the listener to the existing
stats poll loop. In [vvv-pvg](../crates/vmapple/pvg/src/lib.rs) share a
reporter between the two bridged workers, scoped to the per-boot worker.
Bind in the mux's session directory even when the boot working directory
differs. Recover a stale listener on startup and remove only the socket
owned by that instance on exit. Use nonblocking sends. A bind failure
disables reporting for that socket and leaves rendering available.
Reply from counters without a driver query, queue wait, per-task scan or
per-frame logging.

## Sampling and compatibility

1. Carry the known session type from [discovery](../crates/mux/src/discovery.rs)
   using `SessionSpec.vmapple`. If the config is unavailable, accept the
   model in a valid new packet. Keep unknown distinct from Linux. Reset
   readings and pending requests when the supervisor or VM identity changes.
2. Retain the existing 500 ms cadence per visible preview, shared by
   viewers in one streamer. Start RAM and graphics sampling independently.
   Use one nonblocking graphics request at a time. Expire it at the next
   tick. Clear missing fields on timeout, malformed data or disconnect.
   A graphics failure leaves RAM visible and vice versa.
3. If the new endpoint is absent or refuses the connection, a known Linux
   session may use `vram.sock` for VRAM and its cap. Retry `gmem.sock`
   every five seconds while using this fallback. Leave Host GPU unknown.
   Never infer the model from a zero cap. Discard both graphics readings
   on a malformed new packet instead of mixing protocols.
4. Keep byte values and availability until formatting. Render a dash for
   a missing reading, `0 MiB` for measured zero and no VRAM field for
   macOS. Suppress the sum for an unknown model or any missing applicable
   value. Round only the final displayed amounts. Compare formatted labels
   when deciding whether to repaint a still preview.
5. In [the grid](../crates/mux/src/grid.rs) try one line, then compact
   units, then wrap Host GPU onto a second line. Reserve the caption
   height during layout, before computing preview rectangles. At the
   minimum width stack the fields and preserve the preview aspect ratio.
   Keep label positions stable while readings arrive or disappear.

## Validation

1. Exercise mixed old and new workers on one isolated grid. Old muxes
   keep their existing behavior.
2. For Linux, verify identical VRAM and
   cap values on both sockets at rest. Repeated exports, imports, mappings
   and context attachments must leave the allocation charge unchanged.
   Check cap refusal, worker death, release and restart.
3. Run the C1 reporter. Check a
   guest import, copied texture, private heap, failed allocation, idle
   block reuse, explicit free and resize while another viewer holds a
   lease. Repeat with forced system pages. Verify each backing returns
   its charge exactly once.
4. Test valid zero, uncapped Linux, absent counters, invalid packets,
   stale sockets, worker replacement, RAM-only updates and overflow.
   Exercise narrow and wide grids, Observe and multiple viewers. Verify
   the example sums above and a sum that differs if rounded first.
5. Compare the same 4K motion workload with the grid open and closed,
   then with reporting disabled on the same build. Keep preview traffic
   identical when isolating reporting cost. Record renderer CPU and p95
   producer gaps. With no visible preview, require zero sampler traffic.
