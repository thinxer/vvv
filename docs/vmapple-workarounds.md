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
* **Absolute pointer.** [`AppleTablet`](../crates/vmapple/src/pci_bus.rs)
  advertises 256 event queue entries so the descriptor table occupies 4 KiB.
  With 64 entries, macOS 27.3 (26C62) sometimes placed the used ring just
  16 bytes into the available ring. Completions overwrote available slots
  and the guest stopped recycling its first eight buffers. Absolute motion
  and clicks stalled while the separate USB touchscreen kept working.
  To verify across boots, move the pointer repeatedly and check that
  `ReportAvailableCalls` keeps increasing in
  `ioreg -r -l -w0 -c AppleVirtIOInputTrackpad`. Check press and release
  in a foreground window.

  The adapter also supplies a placeholder `statusq` when macOS activates
  only `eventq` and pads crosvm's 16-byte `virtio_input_absinfo` to the
  20-byte Virtio 1.1 layout. `ApplePointerStream` swaps secondary and
  middle buttons for Darwin's `AppleVirtIOInput` driver.
* **USB input.** The [USB mouse](../crates/vmapple/src/usb_hid/mouse.rs)
  handles relative motion, buttons and wheel events. The keyboard uses
  [`UsbHidPci`](../crates/vmapple/src/usb_hid.rs) because Darwin 27.2's
  `AppleVirtIOInputKeyboard` omits `"HIDDefaultBehavior"`, preventing
  `AppleUserHIDDrivers.dext` from binding an event service.
* **[Experimental USB trackpad](../crates/vmapple/README.md#experimental-usb-trackpad).**
  On 27.3, Darwin's `AppleVirtIOInputTrackpad` exposed crosvm's multitouch
  device as a mouse. Moving two contacts moved the pointer. A generic USB
  touchpad registered but did not produce AppKit gestures. The opt-in
  [USB implementation](../crates/vmapple/src/usb_hid/trackpad.rs) uses the
  Magic Trackpad 2 identity and boot mouse interface with stationary axes.
  The driver reads the sensor description (feature report 0xdb) and selects
  multitouch mode. The bridge sends an empty frame on the first viewer
  input so pointer movement can start that exchange before the first drag.
  Each active frame has a 12-byte header plus nine bytes per finger. Use
  the upper 18 bits of bytes 9–11 for the millisecond timestamp and send
  both fingers in contact from the first frame. With the clock advancing
  eight times too slowly, AppKit cancelled short swipes before scrolling.
  Verify with a 12-sample drag at 8 ms per sample as well as a long drag.
  For wire conventions see the [Linux input driver](https://github.com/torvalds/linux/blob/master/drivers/hid/hid-magicmouse.c)
  and [VoodooInput's sensor report documentation and implementation](https://github.com/acidanthera/VoodooInput/blob/master/VoodooInput/VoodooInputSimulator/VoodooInputSimulatorDevice.cpp).
  This prototype implements two contacts on the host and needs no guest
  extension. Test again after macOS updates.
* **[Experimental multitouch](../crates/vmapple/README.md#experimental-multitouch).**
  The non-removable USB port makes macOS 27.3 treat the digitizer as built in.
  The [per-user LaunchAgent](../tools/vmapple/org.vvv.touch.plist) checks
  `NSScreen.mainScreen.touchCapabilities` after graphical login. If touch
  stays off it re-enumerates the touchscreen and sets `displayUUID` on the
  new HID event service using the PVG panel's `IOMFBUUID`. This follows the
  [HOUSI approach](https://github.com/chenye168/housi-native-touch).
  If WindowServer registers the service before the write, it logs
  `targetIDAtScreenLocation: null displayUUID` on touch even when the UUIDs
  now match. The agent checks AppKit again after each binding attempt
  and retries up to twice. Recheck taps and pinch zoom after guest updates.

  Without a fixed UUID, macOS 27.3 changed `IOMFBUUID` on all four
  tested resizes, leaving the HID service bound to the old panel. The
  [C1 worker](../crates/pvg/src/live.rs) supplies a fixed UUID when
  the VMM sets the touchscreen flag. Earlier tests used the same UUID.
  The HID service still needed the helper once each boot. At the default
  120 Hz panel setting, taps opened the Apple menu after all seven steps
  from 3840×2160 through 1920×1080, 2560×1440, 1984×1344, 864×1024,
  3840×2160, 1920×1080 and 2752×2048. At a 60 Hz panel setting, macOS
  sometimes kept a 3840×2160 backing frame for smaller 16:9 requests.
  Check the actual `PVG mode` or frame dimensions alongside `touchCapabilities`.

  On macOS 27.3 (26C62), a removable USB port with no `displayUUID` failed
  with both vvv's descriptor and the four-finger descriptor from
  [DroidVM's Sidecar experiment](https://github.com/Droid-VM/macOS-DroidVM/blob/b28ae8069b0543865560e662ff79ef89448a9774/overlay/kext/DroidVMInput/DroidVMInput.cpp#L87-L94).
  WindowServer logged `ignoring digitizer event for display <main> from unsupported service`.
  DroidVM's guest driver reports its transport as `Virtual`. Both of our
  tests used Apple's USB driver.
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
