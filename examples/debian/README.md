# Debian GNOME test guest

The demo uses an AArch64 Debian 13 (`trixie`) disk with GNOME Wayland (Mutter), Mesa from `trixie-backports` (Zink + Virtio-GPU Venus), a virtio-capable kernel and an initramfs. Supply the prepared files at `guest/debian-gnome-arm64.img`, `guest/vmlinux-stable.elf` and `guest/initramfs-arm64.img`. Guest images and binaries are external build inputs. The scripts here prepare a per-session copy of the disk and install the example’s GNOME/Mutter `DisplayConfig` scaling helper and power-key shutdown rules at boot.

Start these in separate terminals from the workspace root after building vvv:

```sh
./target/release/vvv serve --protocol both --session debian --dev-login
./target/release/vvv guest --session debian --example debian
```

The example binds Apple and RDP to loopback by default. For trusted LAN testing, pass `-- --listen HOST_IP:5990` (or `[::]:5990` for dual-stack IPv4/IPv6) to the receiver. Apple uses TCP 5990 and UDP 5992/5994. RDP uses TCP 3389 and accepts development connections without credentials. Pass `--shm` on both `vvv serve` and `vvv guest` if you explicitly want CPU SHM scanout capture via `vvv-bridge` instead of GPU DMA-BUF capture. Unprivileged guest networking (`virtio_net` + `passt --vhost-user`, DHCPv4/DHCPv6/DNS) is enabled automatically when a `--vhost-user`-capable `passt` is found; pass `--no-net` to disable it or `--tcp-ports 127.0.0.1/2222:22` to forward SSH from the host. Existing Debian sessions with a per-session `debian.img` can also use `vvv guest --session NAME` as shorthand for this example.

### Guest requirements & notes

- **Scaling helper**: `vvv-output-scale` watches DRM hotplug events (`udevadm monitor --subsystem-match=drm`) and applies the EDID mode and scale via `org.gnome.Mutter.DisplayConfig` (`python3-dbus` is required in the guest; enable `scale-monitor-framebuffer` in GNOME experimental features for fractional scaling).
- **Firefox ESR at HiDPI scale**: Mesa 26.1.6 (`trixie-backports`) and 26.2.7 have a Zink VBO batch-tracking bug on the `VK_EXT_vertex_input_dynamic_state` path that causes Firefox WebRender to crash at scale `2.0` over Venus. Apply [0001-zink-update-vertex_buffers_enabled_mask-on-optimal-path.patch](../../patches/mesa/0001-zink-update-vertex_buffers_enabled_mask-on-optimal-path.patch) when building `mesa-libgallium` for the guest image.
