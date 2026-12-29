# VMApple compatibility and workarounds

This inventory covers the 27.3 development guest and earlier GB10 measurements. See the
[guest guide](../crates/vmapple/README.md) for launch commands and
[architecture](vmapple-architecture.md) for the normal device and frame paths.

## Changes to guest code

`tools/vmapple/prepare` loads default kernel and disk-image patches.
Choose at most one timing option, `--gb10-clock` or `--mach-24mhz`.
The original source image stays unchanged.

| Change | When active | Symptom and check |
| --- | --- | --- |
| [KVM GIC configuration](../tools/vmapple/pvg/README.md) | Every Ambrosia boot through the supplied launchers | An unsupported pre-indexed store during interrupt controller setup can panic XNU. The replacement uses plain stores. The pinned configuration expects exactly one match. Check the Ambrosia serial log on boot failure. |
| [`copypv` / `AppleDiskImages2` pageable buffer fix](../tools/vmapple/prepare.py) | Every Ambrosia boot through the supplied launchers | `DISharedBuffer` maps pageable user memory into `kernel_map` without wiring `kernel_pmap` L3 PTEs, so mounting or reading compressed DMGs can trigger a fatal `Kernel data abort` (`ESR 0x96000007`) in `_memmove` via `bcopy_phys` / `AppleDiskImageDevice::readFromCache` while preemption or pager `vm_fault` is disabled. The patches verify Stage-1 `TTBR1_EL1` residency via `AT S1E1R`/`AT S1E1W` in `DISharedBuffer::isResident` and pre-fault pageable `cppvKmap` buffers before `copypv` increments `preemption_count`. Pinned configuration expects 1 match per patch. |
| [24 MHz Mach time](vmapple-timebase.md) | `--mach-24mhz` on a 1 GHz timer with the pinned 26C62 kernel collection | Ambrosia converts XNU counter reads and timer deadlines in memory. Verify `sysctl hw.tbfrequency` reports `24000000`. A different kernel collection blocks boot. |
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

* **C1 and metal2vulkan.** The [worker](../crates/pvg/README.md) preserves
  guest page order when importing IOSurfaces. The [runtime patches](../tools/vmapple/pvg/README.md)
  include a GB10 texture allocation fallback and GPU progress checks.
  Test repeated mode changes, mixed native video and BGRA readers, and
  a width such as 2732 pixels to exercise stride padding.
* **[Shared virtual HID device](vmapple-virtual-trackpad.md).**
  On macOS 27.3, `AppleVirtIOInputKeyboard` published an interface without
  `HIDDefaultBehavior` and no keyboard event service attached. The standard
  VirtIO mouse repeated motion on later reports and lost fine scrolling,
  horizontal clicks and side buttons. A multitouch VirtIO device moved the
  pointer instead of delivering trackpad gestures.
  VMApple uses the guest's AppleVirtualPlatformHIDBridge for the keyboard,
  both pointers, trackpad and optional touchscreen. Keep both queues at
  256 entries so each descriptor table fills a 4 KiB page. A 16-entry
  trial failed to start the service. After guest updates check all four
  or five services in `hidutil list`. If the bridge fails, all input stops.
* **[Experimental multitouch](../crates/vmapple/README.md#experimental-multitouch).**
  WindowServer needs the digitizer's `displayUUID` when it first discovers
  the service. Setting the property later on the former USB touchscreen
  sometimes left touch disabled even when the UUIDs matched. The VMM
  includes the UUID and built-in display properties in the HID attach
  message. This removes the login helper and the USB re-enumeration race.

  Without a fixed UUID, macOS 27.3 changed `IOMFBUUID` on all four
  tested resizes, leaving the HID service bound to the old panel. The
  [C1 worker](../crates/pvg/src/live.rs) supplies the same fixed UUID when
  the VMM sets the touchscreen flag. Check actual `PVG mode` dimensions,
  AppKit's `NSScreen.mainScreen.touchCapabilities`, taps and pinch zoom
  before and after resizing.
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
   for resize and button/keyboard mapping. Check that the guest display
   stays at the session's `max_fps` after the viewer disconnects.
4. Shut down inside macOS, start the same test session again and verify
   persistence. A host stop or reboot can cut power to the guest.
