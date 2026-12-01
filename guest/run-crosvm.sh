#!/bin/bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KERNEL="${CROSVM_KERNEL:-$ROOT/guest/vmlinux-stable.elf}"
DISK="${CROSVM_DISK:-$ROOT/guest/alpine-arm64.img}"
CPUS="${CROSVM_CPUS:-2}"
MEM="${CROSVM_MEM:-1024}"
CMDLINE="${CROSVM_CMDLINE:-console=ttyS0 root=/dev/vda rw}"
: "${CROSVM_MOUSE_SOCK:?set CROSVM_MOUSE_SOCK (launch via guest/start-session.sh)}"
MOUSE_ARGS=(--input "custom[path=$CROSVM_MOUSE_SOCK,config-path=$ROOT/guest/virtio-tablet.json]")
: "${CROSVM_KEYBOARD_SOCK:?set CROSVM_KEYBOARD_SOCK (launch via guest/start-session.sh)}"
KEYBOARD_ARGS=(--input "keyboard[path=$CROSVM_KEYBOARD_SOCK]")
: "${CROSVM_VHOST_GPU_SOCK:?set CROSVM_VHOST_GPU_SOCK (launch via guest/start-session.sh)}"
GPU_ARGS=(--vhost-user "type=gpu,socket=$CROSVM_VHOST_GPU_SOCK,max-queue-size=256")
NET_ARGS=()
if [[ -n "${CROSVM_VHOST_NET_SOCK:-}" ]]; then
    NET_ARGS=(--vhost-user "type=net,socket=$CROSVM_VHOST_NET_SOCK,max-queue-size=256")
fi
case "$CMDLINE" in
  *MESA_LOADER_DRIVER_OVERRIDE=*) ;;
  *) CMDLINE="$CMDLINE systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink" ;;
esac
case "$CMDLINE" in
  *LIBGL_KOPPER_DISABLE=*) ;;
  *) CMDLINE="$CMDLINE systemd.setenv=LIBGL_KOPPER_DISABLE=1" ;;
esac
initrd_args=()
if [[ -n ${CROSVM_INITRD-"$ROOT/guest/initramfs-arm64.img"} ]]; then
    initrd_args+=(--initrd "${CROSVM_INITRD-"$ROOT/guest/initramfs-arm64.img"}")
fi
exec "${CROSVM_BIN:-$ROOT/crosvm/target/debug/crosvm}" run \
  --disable-sandbox \
  --cpus "$CPUS" \
  --mem "$MEM" \
  --block "$DISK" \
  "${initrd_args[@]}" \
  "${GPU_ARGS[@]}" \
  "${NET_ARGS[@]}" \
  "${KEYBOARD_ARGS[@]}" \
  "${MOUSE_ARGS[@]}" \
  -p "$CMDLINE" \
  "$KERNEL"
