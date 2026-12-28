# Debian GNOME test guest

The Debian profile uses an AArch64 Debian 13 (`trixie`) disk with GNOME Wayland (`guest/debian-gnome-arm64.img`), `guest/vmlinux-virt.elf`, and `guest/initramfs-arm64.img`. On `vvv up`, `vvv-vmm` stages `debian.img` via `FICLONE` and appends a `newc` cpio initramfs overlay installing the shared Linux display helper, `virtio-rtc` udev/chrony rules, and power-key shutdown rules.

Start the VM alongside its supervised `vvv-vnc` and `vvv-rdp` streamers:

```sh
./build.sh
./target/debug/vvv up debian -P debian --dev-login -p 2222:22 -d
```

### Guest requirements & notes

- **Display control.** The [shared helper](../common/vvv-output-scale) applies EDID mode, scale and viewer range through Mutter DisplayConfig. It needs Python 3, python3-dbus and udev. A version of `wayland-info` that prints PQ reference luminance enables [HDR white calibration](../../docs/linux-hdr.md#desktop-white). Range switching also works without that utility.
- **Clipboard portal agent**: `vvv-vdagent` bridges `/dev/virtio-ports/com.redhat.spice.0` (`TAG+="uaccess"`) to `org.freedesktop.portal.RemoteDesktop` + `org.freedesktop.portal.Clipboard` (`persist_mode=2`, storing its single-use `restore_token` in `~/.local/state/vvv-vdagent/restore_token` after first-time consent).
- **Firefox ESR stability & HiDPI scale**: Build the patched `libgallium-26.1.6-1~bpo13+1.so` using [tools/build-guest-zink.sh](../../tools/build-guest-zink.sh) for the guest image.
