# How VMApple fits into vvv

A session has one supervisor, one guest process, one bridge and optional
network, console and streaming processes. Both Linux and macOS guests share
crosvm's Virtio PCI / `vhost-user` device stack and the same bridge protocol
for viewers. The macOS guest also has Apple-specific boot firmware, MMIO,
storage and graphics devices.

| Responsibility | Linux | macOS |
| --- | --- | --- |
| Guest process | Stock `crosvm` executable | Rust `crosvm-vmapple` linked with unmodified [crosvm crates](../crates/vmapple/Cargo.toml) |
| Boot | Kernel and optional initrd | Ambrosia, installed system disk and matching auxiliary storage |
| Graphics device | Virtio GPU (`gpu.sock`) in `vvv-gpu` | Apple GPU and IOSurface MMIO (`pvg.sock`) in `vvv-pvg` |
| Vulkan renderer | `venus-renderer` in `vvv-gpu` (`scanout.sock`) | C1 and `metal2vulkan` in `vvv-pvg` (bridge v2 leases on `scanout.sock`) |
| Network device | `vhost-user-net` (`vvv-net`) | `vhost-user-net` (`vvv-net`) via crosvm `VhostUserFrontend` |
| Playback | `vhost-user-snd` in `vvv-bridge` | `vhost-user-snd` in `vvv-bridge` via crosvm `VhostUserFrontend` |
| Input | Virtio keyboard, absolute tablet, relative mouse with both wheel resolutions, touchscreen and optional trackpad and gamepad | Virtio absolute tablet, USB boot keyboard, USB mouse with both wheel resolutions, optional USB or paravirtual trackpad and USB touchscreen |
| Clipboard / console | `crosvm device console` (`console-vu.sock` -> `vdagent.sock`) | `crosvm device console` (`console-vu.sock` -> `vdagent.sock`) |
| Wall clock | Optional `vhost-user-rtc` | Emulated Apple AVP RTC |
| Monotonic counter on Arm KVM | Arm generic timer | [Arm generic timer and Mach timebase](vmapple-timebase.md) |
| Detached service | User template `vvv@<name>.service` | User template `vvv@<name>.service` |

The VMM and `vvv-pvg-proto` share the VMApple Cargo workspace.
[The worker](../crates/pvg) has a separate lockfile for the pinned
metal2vulkan crates. Only that worker links the Vulkan renderer.
[Build both binaries](../tools/vmapple/pvg/README.md) from the same
checkout. Use trusted images and keep session sockets private.

## Startup and restart

1. [tools/vmapple/prepare](../tools/vmapple/prepare) is run once offline to
   assemble a self-contained guest directory (`disk`, `aux`, `ambrosia.bin`,
   `config.cpio` and `guest.json` with `ecid` / clock flags).
2. The [supervisor](../src/supervisor.rs) selects the backend from
   `SessionSpec.vmapple`. For macOS it starts unmodified `vvv-bridge --idle-refresh-hz 30`,
   `vvv-pvg --persistent` (`pvg.sock` -> `scanout.sock`, spawning an isolated
   `--worker` subprocess per guest boot), `vvv-net` (`vhost-user-net` on
   `net.sock` when networking is on) and `crosvm-vmapple device console`
   (`console-vu.sock` bridged to `vdagent.sock`), then spawns `crosvm-vmapple --guest-dir`
   directly with zero Python in the runtime path.
3. [crosvm-vmapple](../crates/vmapple/src/main.rs) locks the private images,
   creates the KVM machine, GICv3 + [GICv2m MSI bridge](../crates/vmapple/src/irqchip.rs)
   and crosvm `Bus` / `PciRoot` topology (including [PvgBus](../crates/vmapple/src/pvg_proxy.rs)),
   starts the boot vCPU and signals readiness.
   A successful start confirms this point. macOS login can take longer.
4. On guest reset (`ExitCode(32)`) or `vvv reboot`, `vvv-pvg`'s per-boot worker
   exits cleanly on `pvg.sock` EOF while the parent `vvv-pvg` daemon (`gpu_pid`)
   keeps `pvg.sock` bound, and the supervisor respawns `crosvm-vmapple`
   (together with fresh `vvv-net` and `crosvm-vmapple device console` backends).
   If `vvv-pvg` crashes, the supervisor respawns both `vvv-pvg` and
   `crosvm-vmapple`. In both cases `vvv-bridge` and the streamers keep viewer
   connections alive, and [ScanoutServer](../crates/bridge/src/scanout.rs)
   detaches stale buffers and replays the latest requested mode when the new
   `vvv-pvg` worker connects.

**Shut down from macOS before stopping a persistent session.** A host stop
or reboot can terminate the VMM without giving macOS time to flush writes.
`vvv rm <name>` removes `.local/sessions/<name>` without deleting the external
prepared guest directory.

## Mux memory reporting

The mux asks the supervisor for the VM process ID and configured RAM size.
It locates the `crosvm_guest` memfd under `/proc/<pid>/fd` and uses `fstat`
every 500 ms while the preview is visible. Each sample checks the file
identity and closes the descriptor so a viewer cannot keep a stopped VM’s
RAM alive. This works for existing Linux and macOS guests without a balloon
device, guest agent or firmware update.

The allocation is `st_blocks × 512` bytes. It can include guest caches, free
pages the guest has yet to return, and swapped pages. Linux virtio-balloon
free-page reporting can release backing storage. VMApple leaves freed pages
allocated for the guest to reuse, so RAM can stay near the configured size
even after apps quit. Small firmware and configuration regions share the
same file, so the grid caps the reading at the configured RAM size.

The bridged C1 worker publishes **Host GPU** through
`gmem.sock` beside `scanout.sock`. This covers renderer-owned allocations,
including retained pools and additional frame targets. Imported guest RAM
already contributes to RAM. The expanded Observe view adds the two values
when both are available. See [mux memory accounting](mux-memory.md).

The mux leaves Host GPU unavailable for older sessions with only
`vram.sock`. Restart those sessions with the new worker to enable it.

## Graphics and frame lifetime

```text
Linux      crosvm ─────────(gpu.sock)──► vvv-gpu (Venus) ─────────(scanout.sock)──┐
                                                                                  ▼
                                                                             vvv-bridge
                                                                                  ▲
macOS      crosvm-vmapple ─(pvg.sock)──► vvv-pvg (C1 + m2v) ──────(scanout.sock)──┘
```

Linux uses [Venus scanout synchronization](scanout-sync.md). On macOS,
the VMM sends the guest RAM file, shared MMIO page and interrupt eventfds
to a fresh [C1 worker](../crates/pvg/src/live.rs). The worker imports
guest pages and translates Metal commands through metal2vulkan.

The [output thread](../crates/pvg/src/live/output.rs) publishes a completed
target as a read-only [bridge v2 lease](bridge.md). The GPU can convert
RGBA16Float directly into the requested SDR video planes. BGRA is available
for bitmap clients, mixed preferences and CPU output. The worker waits for
the last reader to release a target before writing to it again. The bridge
can replay the current frame without retaining guest RAM. `display.sock`
is a separate local diagnostic interface.

## Other devices

* **IRQ and PCI bus.** [GicV2mIrqChip](../crates/vmapple/src/irqchip.rs)
  translates guest MSI-X writes targeting the GICv2m doorbell (`0x1fff_0040`,
  INTIDs `160..287`) into KVM VGICv3 SPI routes (`KVM_IRQ_ROUTING_IRQCHIP`),
  enabling kernel `KVM_IRQFD` and `KVM_IOEVENTFD` across all PCI virtio and
  `vhost-user` devices on crosvm's sharded `Bus` and [PciRoot](../crates/vmapple/src/pci_bus.rs).
* **Input, audio, network and clipboard.** The supervisor runs `vvv-bridge` with
  `--vmapple`. The bridge feeds a [UsbHidPci](../crates/vmapple/src/usb_hid.rs) controller for the
  boot keyboard (`keyboard.sock`). With `--touchscreen`, another controller
  converts protocol B frames from `touch.sock` into [USB digitizer reports](../crates/vmapple/src/usb_hid/touch.rs).
  The VMM also sets the touchscreen flag in the PVG startup message.
  The worker supplies a fixed display UUID. After graphical login, a
  [per-user agent](../crates/vmapple/README.md#experimental-multitouch)
  associates the digitizer with the panel and checks the result through
  AppKit. Touch is unavailable before login.
  The absolute tablet uses crosvm's virtio input device on `mouse.sock`
  with [button remapping](../crates/vmapple/src/pci_bus.rs) for Darwin.
  The [USB mouse](../crates/vmapple/src/usb_hid/mouse.rs) on `mouse-rel.sock`
  uses one interface for relative motion, buttons and wheel clicks, and
  one for [continuous scrolling](bridge.md#precision-scrolling).
  The [optional USB trackpad](../crates/vmapple/README.md#experimental-usb-trackpad)
  converts contact frames from `trackpad.sock` for phased scroll, pinch and rotation.
  The [paravirtual trackpad](vmapple-virtual-trackpad.md) uses the guest's
  AppleVirtualPlatformHIDBridge (`106b:1a04`) to deliver phased scroll,
  viewer momentum and incremental transforms. The bridge opens only the
  selected trackpad socket.
  Audio (`snd.sock`), networking (`net.sock`) and
  the clipboard console port (`console-vu.sock`) run over `VhostUserFrontend`.
* **Storage.** Ambrosia reads the disks through [BDIF](../crates/vmapple/src/bdif.rs).
  XNU uses [AppleVirtioBlk](../crates/vmapple/src/apple_blk.rs), a thin
  `VirtioDevice` + `VirtioPciDevice` wrapper (`106b:1a00`, Apple vendor
  capability and root/aux role word) running on dedicated asynchronous
  `ioeventfd` / `irqfd` worker threads independent of MMIO and GPU execution.
