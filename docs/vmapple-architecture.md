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
| Guest video codecs | Vulkan Video via Venus | Apple VideoToolbox PCI device in the VMM, NVDEC and NVENC in `vvv-pvg` |
| Network device | `vhost-user-net` (`vvv-net`) | `vhost-user-net` (`vvv-net`) via crosvm `VhostUserFrontend` |
| Playback | `vhost-user-snd` in `vvv-bridge` | `vhost-user-snd` in `vvv-bridge` via crosvm `VhostUserFrontend` |
| Input | Virtio keyboard, absolute tablet, relative mouse with both wheel resolutions, touchscreen and optional trackpad and gamepad | One Apple virtual HID device with keyboard, absolute pointer, relative mouse, trackpad and optional touchscreen |
| Clipboard / console | `crosvm device console` (`console-vu.sock` -> `vdagent.sock`) | `crosvm device console` (`console-vu.sock` -> `vdagent.sock`) |
| Wall clock | Optional `vhost-user-rtc` | Emulated Apple AVP RTC |
| Monotonic counter on Arm KVM | Arm generic timer | [Arm generic timer and Mach timebase](vmapple-timebase.md) |
| Detached service | User template `vvv@<name>.service` | User template `vvv@<name>.service` |

The VMM and `vvv-pvg-proto` share the VMApple Cargo workspace.
[The worker](../crates/pvg) has a separate lockfile for the pinned
metal2vulkan and Reims video crates. Only that worker links the Vulkan renderer.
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

The VMM requests guest video in bit 5 of the boot flags. A worker with
[hardware codecs](../crates/pvg/README.md#guest-video-codecs) acknowledges
with `VT01`. The original `OK` reply keeps the graphics-only configuration.
On each activation of the [Apple video device](../crates/vmapple/src/apple_video.rs)
(`106b:1a03`), the VMM passes two new socket endpoints over `pvg.sock`.
Queue 0 carries requests and synchronous statuses. Queue 1 carries
callbacks, including compressed samples. Frames reference C1 IOSurface
IDs. Reset closes both channels so late callbacks cannot reach a new session.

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
  `--vmapple`. A [shared HID device](../crates/vmapple/src/virtual_hid.rs)
  (`106b:1a04`) hosts the keyboard (`keyboard.sock`), absolute pointer
  (`mouse.sock`), relative mouse (`mouse-rel.sock`) and
  [virtual trackpad](vmapple-virtual-trackpad.md) (`virtual-trackpad.sock`).
  It dispatches wheel detents through the mouse and
  [continuous scrolling](bridge.md#precision-scrolling) through the trackpad.
  With `--touchscreen`, it converts protocol B frames from `touch.sock` into
  [digitizer events](../crates/vmapple/src/virtual_hid/touch.rs). The
  touchscreen and PVG worker share a [stable panel UUID](../crates/vmapple/pvg-proto/src/lib.rs).
  The guest's AppleVirtualPlatformHIDBridge handles all input.
  Audio (`snd.sock`), networking (`net.sock`) and
  the clipboard console port (`console-vu.sock`) run over `VhostUserFrontend`.
* **Storage.** Ambrosia reads the disks through [BDIF](../crates/vmapple/src/bdif.rs).
  XNU uses [AppleVirtioBlk](../crates/vmapple/src/apple_blk.rs), a thin
  `VirtioDevice` + `VirtioPciDevice` wrapper (`106b:1a00`, Apple vendor
  capability and root/aux role word) running on dedicated asynchronous
  `ioeventfd` / `irqfd` worker threads independent of MMIO and GPU execution.
