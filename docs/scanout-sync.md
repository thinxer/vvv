# Opaque scanout synchronization

The original audit used `ee25487` on the NVIDIA host with the KDE profile and multiprocess Rust renderer.

**Keep the standard guest interfaces.** Existing Venus queue fences can prove completion of most sampled submissions. Keep a fallback for uncovered work. The samples do not establish a universal ordering guarantee for `RESOURCE_FLUSH`.

## Where completion comes from

The source trace uses the workspace copies of Mesa 26.2.7 and Linux 7.3.7. The exact package versions in the running guest were not independently verified.

1. For exportable DMA-BUFs in its export list, Zink signals semaphores with the rendering batch and attempts to install the resulting sync files into the **guest** DMA-BUF reservation object. See `zink_batch.c` and `zink_screen_import_dmabuf_semaphore` in `zink_screen.c`. This path can work even when the **host** allocation is an opaque FD.
2. Venus associates external signals with a queue ring in `vn_queue_submission_signal_syncs` in `vn_queue.c`. When a ring sequence number is available, `vkWaitRingSeqnoMESA` orders command processing before the fence request. [Ring progress](../crates/venus-renderer/src/transport.rs#L288) alone does not prove GPU completion. The [queue waiter](../crates/venus-renderer/src/queue.rs#L249) waits on a host Vulkan fence. [vhost-gpu](../crates/vhost-gpu/src/device/venus.rs#L35) retires the guest request.
3. For atomic display commits, `virtio_gpu_plane_prepare_fb` calls `drm_gem_plane_helper_prepare_fb`. The DRM helper considers explicit plane fences or reservation write dependencies. The atomic helpers wait before programming the plane. This only covers dependencies actually supplied and successfully installed.
4. [RESOURCE_FLUSH](../crates/vhost-gpu/src/device/scanout.rs#L231) selects a resource. Its request fence does not identify the last Vulkan writer. A flush can also reach the host outside the atomic plane update path. The bridge has no general resource-to-submission mapping.

## Why the original wait disappeared

Linux `virtgpu_gem.c` sends context detach on GEM handle close. The blob can remain live and be attached again. On KDE the observed sequence was allocation, detach, import, then presentation.

The parent retained the allocating context ID, but the worker removed the weak device reference at detach. Import restored the FD without restoring that reference. `OP_SYNC_BLOB` then replied successfully without waiting. The [in-process backend](../crates/venus-renderer/src/backend.rs#L315) kept the reference on the global resource.

## Measurements

Temporary instrumentation ran in an isolated bridge build. Each sample is a sync request, which can include repeated presentations of the same resource. The runs used different probes and are not latency comparisons.

| Probe | Observations |
| --- | --- |
| Original detach behavior, logging device lookup | All 126 opaque requests missed the worker lookup. |
| Preserve lookup across detach and submit a diagnostic fence after each graphics submission | All 119 latest graphics markers were signaled at the pre-wait poll. Existing ring completions covered 117 of 119. The additional submissions can change timing. |
| Preserve lookup for observation, no extra GPU markers or presentation waits | Existing ring completions covered 182 of 186 graphics samples. Queue 4.0 had zero tracked guest submissions. The [viewer smoke test](verification.md#dedicated-nvidia-guest-smoke-test) passed HEVC decode, RDP paint, takeover and portrait resize. |

For the coverage check, increment a queue counter under the queue lock for submit, submit2 and sparse bind. Capture it under the same lock when submitting a ring fence. Advance the completed counter only on a successful host wait. Compare both under the queue lock at presentation. A gap can mean a later unrelated submission or delayed retirement. It does not prove a frame was read early. Equality only covers the observed queue.

## Current host behavior

The [multiprocess backend](../crates/venus-renderer/src/multiprocess.rs#L802) keeps the allocating device lookup across detach and reattach. Final blob unref sends a private cleanup request to the worker. A missing owner or failed synchronization returns an error to [vhost-gpu](../crates/vhost-gpu/src/device/scanout.rs#L356), which skips that presentation.

Each [queue](../crates/venus-renderer/src/queue.rs#L103) records successful guest submissions under the queue lock. A ring fence covers the generation sampled under that same lock. The waiter advances completion only after a successful Vulkan wait. A scanout reuses an existing marker when it covers the target generation. Only uncovered work requires a new marker.

[`sync_scanout`](../crates/venus-renderer/src/device.rs#L165) requests all markers before waiting with a shared 100 ms deadline. On timeout, the queue waiter retains the pending fence. The next presentation can reuse that marker or its confirmed completion. Internal markers never retire a guest fence. No guest Mesa or virtio-gpu wire changes are required.

The release build passed the KDE viewer smoke test with opaque CUDA import, Apple HEVC decode, RDP takeover and portrait resize. Mock tests cover pending and completed fence reuse, timeout, device loss, and retry after skipped presentation.

## Limits

Generation tracking covers submissions on the allocating device. It cannot identify a different context writing an imported image. Producer completion also cannot establish when CUDA has finished reading a buffer. Test cross-context writes, direct scanout and buffer reuse separately before removing further synchronization.
