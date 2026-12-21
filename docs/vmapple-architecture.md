# How VMApple fits into vvv

A session has one supervisor, one guest process, one bridge and optional
network, console and streaming processes. Both Linux and macOS guests share
crosvm's Virtio PCI / `vhost-user` device stack and the same bridge protocol
for viewers. The macOS guest also has Apple-specific boot firmware, MMIO,
storage, graphics and VideoToolbox devices.

| Responsibility | Linux | macOS |
| --- | --- | --- |
| Guest process | Stock `crosvm` executable | Rust `crosvm-vmapple` linked with unmodified [crosvm crates](../crates/vmapple/Cargo.toml) |
| Boot | Kernel and optional initrd | Ambrosia, installed system disk and matching auxiliary storage |
| Graphics device | Virtio GPU (`gpu.sock`) in `vvv-gpu` | Apple GPU and IOSurface MMIO (`pvg.sock`) in `vvv-pvg` |
| Vulkan renderer | `venus-renderer` in `vvv-gpu` (`scanout.sock`) | Reims and `metal2vulkan` in standalone `vvv-pvg` (`scanout.sock` direct `DMA_BUF_EXT` export) |
| Network device | `vhost-user-net` (`vvv-net`) | `vhost-user-net` (`vvv-net`) via crosvm `VhostUserFrontend` |
| Playback | `vhost-user-snd` in `vvv-bridge` | `vhost-user-snd` in `vvv-bridge` via crosvm `VhostUserFrontend` |
| Input | crosvm `virtio-input` (`keyboard.sock`, `mouse.sock`, `mouse-rel.sock`, `touch.sock`) | crosvm `virtio-input` (`mouse.sock`, `mouse-rel.sock`, with Darwin button swap) + USB boot keyboard (`keyboard.sock`) and optional USB touchscreen (`touch.sock`) |
| Clipboard / console | `crosvm device console` (`console-vu.sock` -> `vdagent.sock`) | `crosvm device console` (`console-vu.sock` -> `vdagent.sock`) |
| Wall clock | Optional `vhost-user-rtc` | Emulated Apple AVP RTC |
| Monotonic counter on Arm KVM | Arm generic timer | [Arm generic timer and Mach timebase](vmapple-timebase.md) |
| Detached service | User template `vvv@<name>.service` | User template `vvv@<name>.service` |

The VMApple crates have a separate Cargo workspace (`crosvm-vmapple`,
`vvv-pvg`, and `vvv-pvg-proto`). `crosvm-vmapple` is pure Rust with zero Reims
or Vulkan linkage; the [PVG build](../tools/vmapple/pvg/README.md) links Reims
only into the standalone `vvv-pvg` daemon. It needs neither a modified `crosvm`
executable nor a QEMU process. Use trusted images and keep session sockets
private.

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

For VRAM the per-boot `vvv-pvg` worker replies to each Unix seqpacket
connection on `vram.sock` with `[used_bytes,0]`. It sums estimated process
usage across device-local heaps using `VK_EXT_memory_budget`. The driver’s
budget varies with host activity, so the mux leaves the cap blank. On
systems with unified memory the two readings can overlap. Avoid adding
them together.

To enable VRAM reporting, rebuild the worker with `tools/vmapple/build-pvg`
and the updated [Reims patch](../tools/vmapple/pvg/README.md), then restart
the session to pick up the new graphics daemon.

## Graphics and frame lifetime

```text
Linux      crosvm ─────────(gpu.sock)──► vvv-gpu (Venus) ─────────(scanout.sock)──┐
                                                                                  ▼
                                                                             vvv-bridge
                                                                                  ▲
macOS      crosvm-vmapple ─(pvg.sock)──► vvv-pvg (Reims + m2v) ───(scanout.sock)──┘
```

The diagram shows the symmetric host graphics boundary. For Linux see
[Venus scanout synchronization](scanout-sync.md). The macOS path exports
DMA-BUFs directly from Reims's Vulkan device inside `vvv-pvg` with zero CPU
frame copies:

* **Direct Reims `DMA_BUF_EXT` target ring.** [vvv-pvg](../crates/vmapple/pvg/src/main.rs)
  maps the guest RAM `memfd` received over `pvg.sock` into Reims and allocates an 8-slot ring of BGRA8
  `FrameTarget`s backed directly by host-coherent `DMA_BUF_EXT` buffers on
  Reims's `VkDevice` (with up to 4 concurrent downstream bridge leases so local
  rendering and `display.sock` always retain free slots).
* **Producer completion and consumer lease.** Before encoding a frame, the
  display worker acquires a slot with no active local readers and whose
  previous consumer [pipe lease](../crates/vmapple/pvg/src/lease.rs) has hit
  `POLLHUP`. After `frame.commit()` and `frame.wait()`, `bridge-out` imports
  any new slot `fd` once per mode change and sends `Present` carrying a fresh
  pipe writer `fd`. The [bridge](bridge.md) retains the latest presentation
  for replay and forwards the descriptors. Streamers import the DMA-BUFs
  into CUDA and keep the pipe open through the final read.

With `--shm`, the Reims worker copies visible rows from its mapped target
into a reusable memfd. The bridge forwards a read-only lease. The separate
diagnostic `display.sock` serves raw BGRA. The controlling viewer's layout
travels back through the bridge to the PVG display. macOS chooses the
logical scale.

## Other devices

* **IRQ and PCI bus.** [GicV2mIrqChip](../crates/vmapple/src/irqchip.rs)
  translates guest MSI-X writes targeting the GICv2m doorbell (`0x1fff_0040`,
  INTIDs `160..287`) into KVM VGICv3 SPI routes (`KVM_IRQ_ROUTING_IRQCHIP`),
  enabling kernel `KVM_IRQFD` and `KVM_IOEVENTFD` across all PCI virtio and
  `vhost-user` devices on crosvm's sharded `Bus` and [PciRoot](../crates/vmapple/src/pci_bus.rs).
* **Input, audio, network and clipboard.** `vvv-bridge` runs unmodified and
  feeds a [UsbHidPci](../crates/vmapple/src/usb_hid.rs) controller for the
  boot keyboard (`keyboard.sock`). With `--touchscreen`, a second controller
  converts protocol B frames from `touch.sock` into [USB digitizer reports](../crates/vmapple/src/usb_hid/touch.rs).
  The VMM also sets the touchscreen flag in the PVG startup message.
  The worker supplies a fixed display UUID to Reims so the
  [guest helper](../crates/vmapple/README.md#experimental-multitouch)
  can associate the digitizer with the panel once per boot.
  The bridge also feeds crosvm's `virtio::input` tablet (`INPUT_PROP_DIRECT`, `mouse.sock`) and
  relative mouse (`mouse-rel.sock`) devices, with `ApplePointerStream` in
  [pci_bus.rs](../crates/vmapple/src/pci_bus.rs) adapting Darwin's secondary/middle
  button numbering. Audio (`snd.sock`), networking (`net.sock`) and
  the clipboard console port (`console-vu.sock`) run over `VhostUserFrontend`.
* **[VideoToolbox](../crates/vmapple/README.md#videotoolbox-acceleration).**
  The VMM requests video by default at PVG startup. When the worker
  confirms support, [AppleVideo](../crates/vmapple/src/apple_video.rs)
  presents virtio PCI `106b:1a03`. The VMM passes two new
  socket endpoints over `pvg.sock` on each DRIVER_OK. Queue 0 carries requests
  and synchronous status words. Queue 1 receives callbacks independently,
  including callbacks issued before a request returns. Reset closes the pair
  to isolate late replies. The [PVG video worker](../crates/vmapple/pvg/src/video.rs)
  uses the graphics device's IOSurface mapper so decoded frames stay in
  mapped guest memory. Only protocol messages cross the video sockets.
* **Storage.** Ambrosia reads the disks through [BDIF](../crates/vmapple/src/bdif.rs).
  XNU uses [AppleVirtioBlk](../crates/vmapple/src/apple_blk.rs), a thin
  `VirtioDevice` + `VirtioPciDevice` wrapper (`106b:1a00`, Apple vendor
  capability and root/aux role word) running on dedicated asynchronous
  `ioeventfd` / `irqfd` worker threads independent of MMIO and GPU execution.
