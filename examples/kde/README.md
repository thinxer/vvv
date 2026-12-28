# KDE Plasma test guest

The KDE profile uses an AArch64 Arch Linux disk with Plasma (`guest/arch-kde-arm64.img`), a virtio-capable kernel (`guest/vmlinux-virt.elf`, refreshed via [tools/update-guest-kernel-virt.sh](../../tools/update-guest-kernel-virt.sh)), and `guest/initramfs-arm64.img`. On `vvv up`, `vvv-vmm` clones a per-session CoW disk (`kde.img`) via `FICLONE` and appends a `newc` cpio initramfs overlay installing `vvv-output-scale` and power-key shutdown rules.

The [shared display helper](../common/vvv-output-scale) uses Python 3, udev and `kscreen-doctor`. It applies the EDID scale and viewer range, and reports KWin's SDR white setting in nits while HDR is active for [desktop white calibration](../../docs/linux-hdr.md#desktop-white). It leaves that setting unchanged.

Start the VM alongside its supervised `vvv-vnc` and `vvv-rdp` streamers:

```sh
./build.sh
./target/debug/vvv up plasma -P kde --dev-login
```

Pass `-d` to run as a `systemd --user` unit (`vvv@plasma.service`: `vvv ps`, `vvv logs -f plasma`, `vvv enable plasma`, `vvv stop plasma`), `--bind ::` (or `--vnc-listen` / `--rdp-listen`) for trusted LAN testing, `--shm` for CPU SHM capture, or `-p 2222:22` to forward SSH via `vvv-net` (`vvv ssh plasma`).
