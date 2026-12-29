# Third-party sources

The top-level MIT license covers original vvv contributions. Keep existing copyright and license notices with imported source, patch context and derived binaries. Cargo package license fields describe the first-party packages.

| Component | Where to find its terms |
| --- | --- |
| WayShare | See the [in-tree source and provenance](../crates/apple-screen-sharing/README.md), [Apache-2.0 license](../crates/apple-screen-sharing/LICENSE), and [upstream third-party notices](../crates/apple-screen-sharing/THIRD-PARTY-LICENSES). |
| smoltcp | See the [source revision](https://github.com/thinxer/smoltcp/commit/538ee4b8de3c6075ebe957e16c71702d5740789d) and [0BSD license](https://github.com/thinxer/smoltcp/blob/538ee4b8de3c6075ebe957e16c71702d5740789d/LICENSE-0BSD.txt). |
| IronRDP | The pinned upstream repository carries `LICENSE-MIT` and `LICENSE-APACHE`. Check individual crates and their dependencies when distributing binaries. |
| crosvm and virglrenderer | Their source distributions contain `LICENSE` and `COPYING` respectively. `virglrenderer` is optional (used only for the `VVV_VENUS_BACKEND=virgl` fallback and Venus CTS comparison; its pinned revision is recorded in `vendor/venus-protocol/UPSTREAM`). |
| Reims video core, codec and NVIDIA backend | The [pinned sources](https://github.com/steelbrain/reims-vgpu/tree/f3cbad7fa3203cce9ae4d66a3e9887ad3c52573c) declare `GPL-2.0-or-later OR LGPL-3.0-or-later`. The [C1 build](../tools/vmapple/pvg/rt) keeps the upstream `LICENSE` and `LICENSES` with the patched sources. |
| NVIDIA NVENC header | The copyright and permission notice is embedded in `vendor/nvenc/nvEncodeAPI.h`. NVIDIA supplies the host driver separately. |
| venus-protocol & Vulkan headers | Pinned in `vendor/venus-protocol/` (`UPSTREAM` records the upstream tag/commit and embedded `MIT` / `Apache-2.0 OR MIT` notices from Google LLC and Khronos Group Inc.). |
| AAC-ELD silence sample | `crates/apple-screen-sharing/src/audio/silent-48k-stereo.eld` is a 160-byte development reference asset. Its release provenance remains open. |
| Guest images and software | Integrators supply their own boot assets. The KDE example scripts reference external images with their own contents and terms. |

Review the full dependency inventory for each binary or container before distribution. See `Cargo.lock` and `vendor/venus-protocol/UPSTREAM` for pinned upstream revisions.
