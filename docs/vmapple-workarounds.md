# VMApple compatibility and workarounds

This inventory covers the tested Darwin 27.2 guest on GB10. See the
[guest guide](../crates/vmapple/README.md) for launch commands and
[architecture](vmapple-architecture.md) for the normal device and frame paths.

## Changes to guest code

The standard launcher loads one kernel patch on every boot. The optional
`--gb10-clock` setting enables two more changes when audio is on. None of
these writes patched code back to the source image.

| Change | When active | Symptom and check |
| --- | --- | --- |
| [Reims KVM GIC patch](../tools/vmapple/pvg/README.md) | Every Ambrosia boot through the supplied launchers | An unsupported pre-indexed store during interrupt controller setup can panic XNU. The replacement uses plain stores. The pinned configuration expects exactly one match. Check the Ambrosia serial log on boot failure. |
| [Swift deadline conversion](../crates/vmapple/src/swift_clock.rs) | `--gb10-clock` on a 1 GHz timer | Swift assumes 24 MHz and background services can wake too often. The VMM checks resident memory at 18, 30, 60 and 120 seconds, then replaces two instructions only on a page digest and instruction match. A late load or page reload can leave the runtime uncorrected. |
| [CoreAudio scheduling](../tools/vmapple/ambrosia.py) | `--gb10-clock` **and** audio enabled | Ambrosia looks for a specific XNU instruction sequence to set the minimum real-time quantum to 1,200 ticks. This affects scheduling across the guest. Test sound playback and responsiveness together. |

The GB10 option defaults off. For saved sessions, inspect `gb10_clock` and
`audio` in `session.conf`. Setting `gb10_clock = false` while stopped
disables both timing changes on the next boot. The GIC patch stays enabled.
The firmware bundle's patch count describes what was requested. It cannot
confirm that the separate Swift memory change succeeded.

## Platform and device compatibility

| Area | Current implementation | Constraint |
| --- | --- | --- |
| [ARM64 KVM](../crates/vmapple/src/kvm.rs) | Advertise PSCI 1.1, forward Apple vendor calls and handle secondary CPU startup with inherited pointer authentication keys. | XNU rejected the host's default PSCI 1.3. Test multiple vCPUs after changes to KVM or crosvm. |
| [Ambrosia](../tools/vmapple/pvg/ambrosia.patch) | Report the actual CPU timer frequency, expose both graphics nodes and reserve 8 MiB for the boot framebuffer. | The 1920 × 1080 firmware console precedes the PVG display. |
| [Boot storage](../crates/vmapple/src/bdif.rs) | Read the chip ID from the installed disk's manifest and use matching auxiliary storage. Accept a raw 32 MiB payload or the Virtualization.framework format with a 16 KiB header. | Keep disk and auxiliary storage together. Named sessions retain private copies and check the original inputs on later launches. |
| [Apple block device](../crates/vmapple/src/block.rs) | Enforce an aggregate I/O bound because XNU can coalesce buffers beyond the advertised per-segment hint. | Flushes and barriers can stall other devices sharing the lock. |
| [S8000 AES](../crates/vmapple/src/apple_aes.rs) | Implement boot-time ECB and CBC with synthetic VM key slots. | A synthetic keychain survived reboot. AppleVPKeyStore still reports errors. FileVault and iCloud Keychain remain unverified. |
| [Networking](../crates/vmapple/src/net.rs) | Use an Ethernet socket with link identity exchange and reconnect after worker loss. | One RX and one TX queue, without checksum or segmentation offload. |

## Graphics and interaction

* **Reims.** The [PVG patch](../tools/vmapple/pvg/reims.patch) accounts for
  16 KiB guest pages, caches IOSurface views only for the current mapping
  and increases Linux Vulkan FIFO worker stacks to at least 8 MiB for
  shader compilation. Check repeated mode changes for stale surfaces.
* **metal2vulkan.** The [runtime patch](../tools/vmapple/pvg/metal2vulkan.patch)
  defers refresh of unused read-only mirrors. The desktop launcher enables
  a 384 MiB recycler limit for UHD workloads. Some blended color outputs
  still have reduced precision.
* **Display.** A 320 × 220 mm virtual panel encourages Retina scaling.
  macOS chooses the logical scale. Reims rows are aligned to 256 bytes,
  so test a width such as 2732 pixels to exercise stride padding.
* **Input.** The [pointer adapter](../crates/vmapple/src/input.rs) swaps
  secondary and middle buttons. [Two-finger translation](../crates/vmapple/src/touch.rs)
  sends wheel events and Command zoom shortcuts from Apple Screen Sharing.
  Native AppKit multitouch and RDP touch remain unsupported.
* **Optional guest integration.** The [clipboard agent](../tools/vmapple/install-clipboard)
  installs a persistent per-login helper for UTF-8 text. Installation uses
  the test guest's root serial shell. Audio supports 48 kHz stereo playback only.
* **Optional host tuning.** The [GB10 affinity helper](../tools/vmapple/gb10)
  pins selected existing threads for the current boot. The launcher does
  not run it automatically.

## After a guest update

Use a separate test session and keep a stopped backup of the private disk,
auxiliary storage and `sources.json`. Check the following before relying on
the updated image.

1. Confirm boot, secondary CPUs and the APFS Data mount with the
   [storage and KVM tests](../crates/vmapple/README.md#tests).
2. If the GB10 option is enabled, check the latest boot in `logs/vm.log`
   for `Swift clock: using 1 GHz task deadlines` or
   `Swift clock: no supported runtime found`. Compare idle CPU and playback.
3. Run the [remote checks](../crates/vmapple/README.md#run-a-vvv-session)
   for resize, button mapping and gesture translation. Disconnect viewers
   and close local display readers before checking the 30 Hz idle mode.
4. Shut down inside macOS, start the same test session again and verify
   persistence. A host stop or reboot can cut power to the guest.
