# Guest Mesa Patches

Patches in this directory are organized by **target component + Mesa version** and **lifecycle**, so upgrading a guest Mesa release cleanly separates patches to drop from patches to rebase.

## Layout

```text
patches/mesa/
  <component>-<target-mesa>/
    series          # Ordered list of patches to apply (relative paths)
    backport/       # Fixes already upstreamed in newer Mesa; drop when bumping
    upstream/       # Fixes for real upstream Mesa bugs; carry until merged
    private/        # VVV-specific features; rebase across Mesa updates
```

Every patch carries standardized trailers in its commit message:

- `Target-Mesa:` — exact Mesa version (and distro package, if applicable) the patch is diffed against.
- `Upstream-Status:` — `Backport (...)`, `Pending`, or `Private (...)`.
- `Drop-When:` — exact version or condition when the patch can be deleted.

## Active Patch Sets

### `zink-26.1.6-bpo13/` (Debian 13 `trixie-backports` `26.1.6-1~bpo13+1`)

Built reproducibly via [`tools/build-guest-zink.sh`](../../tools/build-guest-zink.sh).

| Patch | Lifecycle | `Drop-When` | Summary |
| --- | --- | --- | --- |
| `backport/0001-zink-put-buffer-view-cache-key-first.patch` | `Backport` | `mesa >= 26.2.3` | Places `zink_bufferview_key key` first in `struct zink_buffer_view`; without this, `equals_bufferview_key()` fails 100% of lookups and leaks `VkBufferView` handles until host OOM. |
| `upstream/0001-zink-fix-vbo-batch-tracking-on-optimal-path.patch` | `Pending` | upstream merged | Updates `vertex_buffers_enabled_mask` on the optimal VBO path, clears trailing slots, and pins bound VBOs in `ctx->bs` before `vkCmdBindVertexBuffers2`. |
| `upstream/0002-zink-fallback-to-total-video-mem-when-sysconf-blocked.patch` | `Pending` | upstream merged | Falls back to `total_video_mem` when `os_get_total_physical_memory()` fails inside Firefox's RDD seccomp sandbox. |
| `upstream/0003-zink-remove-padding-from-bufferview-key.patch` | `Pending` | upstream merged | Removes the `:12` bitfield from `zink_bufferview_key::format` so stack keys contain no uninitialized padding bits when hashed/compared with `_mesa_hash_data`/`memcmp`. |
| `upstream/0004-dri-synchronize-damage-rects-and-guard-zink-null.patch` | `Pending` | upstream merged | Synchronizes `dri_drawable` `damage_rects`/`num_damage_rects` across `dri_set_damage_region()` and `dri_st_framebuffer_validate()` under `damage_lock`, guards `resource`/OOM, and null-checks `rects` in `zink_set_damage_region()`. |

### `venus-26.2.7/` (Upstream Mesa `26.2.7` standalone Venus ICD)

Built reproducibly via [`tools/build-guest-venus-icd.sh`](../../tools/build-guest-venus-icd.sh).

| Patch | Lifecycle | `Drop-When` | Summary |
| --- | --- | --- | --- |
| `upstream/0001-venus-wsi-drain-async-present-before-retiring-old-swapchain.patch` | `Pending` | upstream merged | Locks/unlocks `old_chain->mutex` in `vn_CreateSwapchainKHR()` so `vn_wsi` async presents finish committing before `wsi_CreateSwapchainKHR()` retires `oldSwapchain` and destroys `wp_fifo_v1` (fixes Wayland Zink Kopper initial-map resize stall). |
| `private/0001-venus-vulkan-video-decode.patch` | `Private` | upstream Venus adds Vulkan Video decode | Opt-in Vulkan Video decode (`VK_VVV_venus_video_decode`) for H.264/H.265/AV1 over Venus, paired with generated protocol headers from [`crates/venus-renderer/gen/gen_venus.py`](../../crates/venus-renderer/gen/gen_venus.py). |

## Upgrade Checklist

1. Delete any `backport/` patch whose `Drop-When` condition is met by the new Mesa version.
2. Create or update `<component>-<new-version>/`, rebase remaining `upstream/` and `private/` patches, and update `series`.
3. Verify clean patch application (`--fuzz=0`) without waiting for a full compile:
   - `tools/build-guest-zink.sh --check-patches`
   - `tools/build-guest-venus-icd.sh --check-patches`
4. Rebuild the guest `.so` artifacts and update [`docs/venus-host-workarounds.md`](../../docs/venus-host-workarounds.md).
