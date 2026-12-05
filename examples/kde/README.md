# KDE Plasma test guest

The demo uses an AArch64 Arch Linux disk with Plasma, a virtio-capable kernel (`guest/vmlinux-virt.elf`, refreshed via [tools/update-guest-kernel-virt.sh](../../tools/update-guest-kernel-virt.sh)) and an initramfs. Supply the prepared files at `guest/arch-kde-arm64.img`, `guest/vmlinux-virt.elf` and `guest/initramfs-arm64.img`. Guest images and binaries are external build inputs. The scripts here prepare a per-session copy of the disk and install the example’s KScreen scaling helper at boot.

Start these in separate terminals from the workspace root after building vvv:

```sh
./target/debug/vvv serve --protocol both --session plasma --dev-login
./target/debug/vvv guest --session plasma --example kde
```

The example binds Apple and RDP to loopback by default. For trusted LAN testing, pass `-- --listen HOST_IP:5990` (or `[::]:5990` for dual-stack IPv4/IPv6) to the receiver. Apple uses TCP 5990 and UDP 5992/5994. RDP uses TCP 3389 and accepts development connections without credentials. Pass `--shm` on both `vvv serve` and `vvv guest` if you explicitly want CPU SHM scanout capture via `vvv-bridge` instead of GPU DMA-BUF capture. Unprivileged guest networking (`virtio_net` + `passt --vhost-user`, DHCPv4/DHCPv6/DNS) is enabled automatically when a `--vhost-user`-capable `passt` is found; pass `--no-net` to disable it or `--tcp-ports 127.0.0.1/2222:22` to forward SSH from the host. Existing KDE sessions with a per-session disk can still use `vvv guest --session NAME` as shorthand for this example.

With both clients connected, resize the primary, move its cursor over text, then click **Take control** in the observer. Check that guest resolution follows the new primary and that keyboard, buttons and scrolling reach the guest. Because `vvv-bridge` keeps the guest's GPU and virtio-input sockets open for the VM's lifetime, you can restart `vvv serve` without restarting the guest. The example’s disk persists under its session directory.
