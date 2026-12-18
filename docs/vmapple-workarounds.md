# VMApple compatibility and workarounds

This inventory covers the tested Darwin 27.2 guest on GB10. See the
[guest guide](../crates/vmapple/README.md) for launch commands and
[architecture](vmapple-architecture.md) for the normal device and frame paths.

## Changes to guest code

`tools/vmapple/prepare` loads default kernel and disk-image patches.
Choose at most one timing option, `--gb10-clock` or `--mach-24mhz`.
The original source image stays unchanged.

| Change | When active | Symptom and check |
| --- | --- | --- |
| [Reims KVM GIC patch](../tools/vmapple/pvg/README.md) | Every Ambrosia boot through the supplied launchers | An unsupported pre-indexed store during interrupt controller setup can panic XNU. The replacement uses plain stores. The pinned configuration expects exactly one match. Check the Ambrosia serial log on boot failure. |
| [`copypv` / `AppleDiskImages2` pageable buffer fix](../tools/vmapple/prepare.py) | Every Ambrosia boot through the supplied launchers | `DISharedBuffer` maps pageable user memory into `kernel_map` without wiring `kernel_pmap` L3 PTEs, so mounting or reading compressed DMGs can trigger a fatal `Kernel data abort` (`ESR 0x96000007`) in `_memmove` via `bcopy_phys` / `AppleDiskImageDevice::readFromCache` while preemption or pager `vm_fault` is disabled. The patches verify Stage-1 `TTBR1_EL1` residency via `AT S1E1R`/`AT S1E1W` in `DISharedBuffer::isResident` and pre-fault pageable `cppvKmap` buffers before `copypv` increments `preemption_count`. Pinned configuration expects 1 match per patch. |
| [24 MHz Mach time](vmapple-timebase.md) | `--mach-24mhz` on a 1 GHz timer with the pinned 26B123 kernel collection | Ambrosia converts XNU counter reads and timer deadlines in memory. Verify `sysctl hw.tbfrequency` reports `24000000`. A different kernel collection blocks boot. |
| [Swift deadline conversion](../crates/vmapple/src/swift_clock.rs) | `--gb10-clock` on a 1 GHz timer | Swift assumes 24 MHz and background services can wake too often. The VMM checks resident memory at 18, 30, 60 and 120 seconds, then replaces two instructions only on a page digest and instruction match. A late load or page reload can leave the runtime uncorrected. |
| [CoreAudio scheduling](../tools/vmapple/prepare.py) | `tools/vmapple/prepare --gb10-clock` | Ambrosia looks for a specific XNU instruction sequence to set the minimum real-time quantum to 1,200 ticks. This affects scheduling across the guest. Test sound playback and responsiveness together. |

Both options default off. Inspect `swift_clock` and `mach24` in `guest.json`. The GIC patch stays enabled.
The firmware bundle's patch count describes what was requested. It cannot
confirm that the separate Swift memory change succeeded.

## Platform and device compatibility

| Area | Current implementation | Constraint |
| --- | --- | --- |
| [ARM64 KVM](../crates/vmapple/src/kvm.rs) | Advertise PSCI 1.1, forward Apple vendor calls and handle secondary CPU startup with inherited pointer authentication keys. | XNU rejected the host's default PSCI 1.3. Test multiple vCPUs after changes to KVM or crosvm. |
| [Ambrosia](../tools/vmapple/pvg/ambrosia.patch) | Report the actual CPU timer frequency by default, expose both graphics nodes and reserve 8 MiB for the boot framebuffer. | The 1920 × 1080 firmware console precedes the PVG display. |
| [Boot storage](../crates/vmapple/src/bdif.rs) | Read the chip ID from the installed disk's manifest and use matching auxiliary storage. Accept a raw 32 MiB payload or the Virtualization.framework format with a 16 KiB header. | Keep disk and auxiliary storage together. Named sessions retain private copies and check the original inputs on later launches. |
| [Apple block device](../crates/vmapple/src/apple_blk.rs) | Wrap crosvm's `VirtioPciDevice` (`106b:1a00`, ordered Apple vendor capability, role word and `0x10000` Apple barrier flush) with dedicated `ioeventfd` / `irqfd` worker threads. | Enforce an aggregate I/O bound because XNU can coalesce buffers beyond the advertised per-segment hint. |
| [S8000 AES](../crates/vmapple/src/apple_aes.rs) | Implement boot-time ECB and CBC with synthetic VM key slots. | A synthetic keychain survived reboot. AppleVPKeyStore still reports errors. FileVault and iCloud Keychain remain unverified. |
| [Networking](../crates/vmapple/src/pci_bus.rs) | Connect crosvm's `VhostUserFrontend` (`DeviceType::Net`) to `vvv-net`'s `vhost-user-net` socket, or expose an offline link-down virtio NIC when `--no-net` is selected so WindowServer starts cleanly. | `vhost-user-net` backend lifecycle is tied to each VM boot (`vvv` respawns `vvv-net` across guest reboots). |

## Graphics and interaction

* **Reims.** The [PVG patch](../tools/vmapple/pvg/reims.patch) accounts for
  16 KiB guest pages, caches IOSurface views only for the current mapping,
  increases Linux Vulkan FIFO worker stacks to at least 8 MiB for shader
  compilation and exports zero-copy `DMA_BUF_EXT` BGRA8 scanout targets
  directly from Reims's `VkDevice`. Check repeated mode changes for stale surfaces.
* **metal2vulkan.** The [runtime patch](../tools/vmapple/pvg/metal2vulkan.patch)
  defers refresh of unused read-only mirrors. `vvv-pvg` enables
  a 384 MiB recycler limit for UHD workloads. Some blended color outputs
  still have reduced precision.
* **Display.** A 320 × 220 mm virtual panel encourages Retina scaling.
  macOS chooses the logical scale. Reims rows are aligned to 256 bytes,
  so test a width such as 2732 pixels to exercise stride padding.
* **Input.** `ApplePointerStream` in [`pci_bus.rs`](../crates/vmapple/src/pci_bus.rs)
  swaps secondary and middle buttons for Darwin's `AppleVirtIOInput` driver. Pointer
  streams feed crosvm's `virtio-input` devices (`AppleVirtIOInputTrackpad`
  and `AppleVirtIOInputMouse`) through [`AppleInput`](../crates/vmapple/src/pci_bus.rs),
  which supplies a placeholder `statusq` when macOS activates only `eventq`
  and pads crosvm's 16-byte `virtio_input_absinfo` to the 20-byte Virtio 1.1
  layout. Keyboard streams feed [`UsbKeyboardPci`](../crates/vmapple/src/usb_kbd.rs)
  (`PciDevice` on crosvm's `PciRoot` with `MsixConfig` `irqfd`s) because
  Darwin 27.2's `AppleVirtIOInputKeyboard` omits `"HIDDefaultBehavior"`,
  preventing `AppleUserHIDDrivers.dext` from binding an event service.
  Native AppKit multitouch remains unsupported. The RDP mux accepts taps on
  the session grid and forwards contacts to guests with a virtual touchscreen.
* **Optional guest integration.** The [clipboard agent](../tools/vmapple/install-clipboard)
  installs a persistent per-login helper for UTF-8 text. Installation uses
  the test guest's root serial shell. Audio supports 48 kHz stereo playback only.
* **Optional host tuning.** The [GB10 affinity helper](../tools/vmapple/gb10)
  pins selected existing threads for the current boot. The launcher does
  not run it automatically.

## After a guest update

Use a separate test session and keep a stopped backup of the private disk,
auxiliary storage and `guest.json`. For a scaled guest, repeat the
[offline kernel handoff check](vmapple-timebase.md) before starting the
updated image.

1. Confirm boot, secondary CPUs and the APFS Data mount with the
   [storage and KVM tests](../crates/vmapple/README.md#tests).
2. If `--gb10-clock` is enabled, check the latest boot in `logs/vm.log`
   for `Swift clock: using 1 GHz task deadlines` or
   `Swift clock: no supported runtime found`. Compare idle CPU and playback.
3. Run the [remote checks](../crates/vmapple/README.md#run-a-vvv-session)
   for resize and button/keyboard mapping. Disconnect viewers
   and close local display readers before checking the 30 Hz idle mode.
4. Shut down inside macOS, start the same test session again and verify
   persistence. A host stop or reboot can cut power to the guest.
