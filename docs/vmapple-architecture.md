# How VMApple fits into vvv

A session has one supervisor, one guest process, one bridge and optional
network and streaming processes. The guest type determines where the virtual
devices and renderer run. Both paths use the same bridge protocol for viewers.

| Responsibility | Linux | macOS |
| --- | --- | --- |
| Guest process | Stock crosvm executable | Rust `vvv-vmapple` linked with [crosvm libraries](../crates/vmapple/Cargo.toml) |
| Boot | Kernel and optional initrd | Ambrosia, installed system disk and matching auxiliary storage |
| Graphics device | Virtio GPU in `vvv-bridge` | Apple GPU and IOSurface MMIO in the VMM |
| Vulkan renderer | Venus in the bridge by default | Reims and metal2vulkan in the VMM |
| Network device | vhost-user-net | In-process virtio-net with a private Ethernet datagram socket |
| Playback | vhost-user-snd in the bridge | Shared virtio-snd implementation in the VMM, PCM datagrams to the bridge |
| Time | Optional vhost-user RTC | Emulated Apple AVP RTC |
| Detached service | User template `vvv@<name>.service` | Transient user unit `vvv-vmapple-<name>.service` |

The VMApple crate has a separate Cargo workspace. The [PVG build](../tools/vmapple/pvg/README.md)
links the renderer into the VMM. It needs neither a modified crosvm executable
nor a QEMU process. A renderer failure can take down the guest. Use trusted
images and keep session sockets private.

## Startup and restart

1. The [supervisor](../src/supervisor.rs) selects the backend from
   `SessionSpec.vmapple`. For macOS it starts the bridge in VMApple mode
   and requests the Ethernet adapter from `vvv-net` when networking is on.
2. The [desktop launcher](../tools/vmapple/desktop) creates a boot directory,
   updates the session's `desktop` symlink, provisions the private disk pair,
   builds the firmware configuration and replaces itself with the Rust VMM.
3. The [VMM](../crates/vmapple/src/main.rs) locks the private images, creates
   the KVM machine and devices, starts the boot vCPU and signals readiness.
   A successful start confirms this point. macOS login can take longer.
4. On guest reset the supervisor replaces the VM. The bridge and streamers
   keep the viewer connections. The [display adapter](../crates/bridge/src/daemon/apple.rs)
   detaches stale buffers, clears held inputs and sends the latest requested
   mode when the new display connects.

**Shut down from macOS before stopping a persistent session.** A host stop
or reboot can terminate the VMM without giving macOS time to flush writes.
Named sessions retain their disk pair under `.local/vmapple/<name>/` even
after `vvv rm`. Standalone launches use disposable overlays.

## Graphics and frame lifetime

```text
Linux      Mesa Venus → virtio-gpu → bridge / Venus → Vulkan ─────────┐
                                                                      ▼
                                                                 bridge core
                                                                      ▲
macOS      Apple PVG → Reims → metal2vulkan → Vulkan → scanout.sock ──┘
```

The diagram shows where the two renderers feed the bridge. For Linux see
[Venus scanout synchronization](scanout-sync.md). The macOS path has two
distinct synchronization points.

* **Producer completion.** [PVG](../crates/vmapple/src/pvg.rs) maps guest
  RAM into Reims. The display worker waits for GPU completion before
  publishing a mapped BGRA target. A reader retains one completed target
  while the renderer can work on another.
* **Consumer release.** The [sender](../crates/vmapple/src/scanout.rs) copies
  each selected frame once on the CPU into one of four coherent Vulkan
  DMA-BUFs. At 3840 × 2160 and 60 full frames per second the copy moves
  about 2 GB/s of pixel data. Each presentation carries a pipe descriptor.
  The [lease](../crates/vmapple/src/lease.rs) ends when the bridge and
  every reader have closed their copies. If the ring fills, the sender
  waits and retries the newest frame, even if no further update arrives.

The bridge forwards frames over `streamer.sock` to the existing VNC and RDP
processes for CUDA conversion and NVENC encoding. With `--shm`, the VMM
sends packed pixels instead. The controlling viewer's layout travels back
through the bridge to the PVG display. macOS chooses the logical scale.

## Other devices

* The bridge retains seat ownership and routes input. The VMM exposes a
  USB HID keyboard on xHCI, a virtio tablet and a relative mouse. A dedicated
  virtio-console port carries clipboard messages separately from the UART.
* The [NIC](../crates/vmapple/src/net.rs) gets the MAC and MTU from
  [vvv-net](networking.md). A bounded transmit queue keeps network I/O off
  the vCPU path. The supervisor can restart a failed network worker and
  the NIC reconnects without a guest reboot.
* Ambrosia reads the disks through BDIF. XNU uses Apple virtio-blk with
  MSI-X, split queues and indirect descriptors. [Block requests](../crates/vmapple/src/block.rs)
  run synchronously under the shared device lock. Slow storage can delay
  other devices. GPU MMIO bypasses this lock.
