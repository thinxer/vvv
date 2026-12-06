#!/bin/bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KERNEL="${CROSVM_KERNEL:-$ROOT/guest/vmlinux-virt.elf}"
DISK="${CROSVM_DISK:-$ROOT/guest/alpine-arm64.img}"
CPUS="${CROSVM_CPUS:-2}"
MEM="${CROSVM_MEM:-1024}"
CMDLINE="${CROSVM_CMDLINE:-console=ttyS0 root=/dev/vda rw}"
: "${CROSVM_MOUSE_SOCK:?set CROSVM_MOUSE_SOCK (launch via guest/start-session.sh)}"
MOUSE_ARGS=(--input "custom[path=$CROSVM_MOUSE_SOCK,config-path=$ROOT/guest/virtio-tablet.json]")
MOUSE_REL_ARGS=()
if [[ -n "${CROSVM_MOUSE_REL_SOCK:-}" ]]; then
    MOUSE_REL_ARGS=(--input "mouse[path=$CROSVM_MOUSE_REL_SOCK]")
fi
GAMEPAD_ARGS=()
if [[ -n "${CROSVM_GAMEPAD_SOCK:-}" ]]; then
    GAMEPAD_ARGS=(--input "custom[path=$CROSVM_GAMEPAD_SOCK,config-path=$ROOT/guest/virtio-gamepad.json]")
fi
: "${CROSVM_KEYBOARD_SOCK:?set CROSVM_KEYBOARD_SOCK (launch via guest/start-session.sh)}"
KEYBOARD_ARGS=(--input "keyboard[path=$CROSVM_KEYBOARD_SOCK]")
: "${CROSVM_VHOST_GPU_SOCK:?set CROSVM_VHOST_GPU_SOCK (launch via guest/start-session.sh)}"
GPU_ARGS=(--vhost-user "type=gpu,socket=$CROSVM_VHOST_GPU_SOCK,max-queue-size=256")
SND_ARGS=()
if [[ -n "${CROSVM_VHOST_SND_SOCK:-}" ]]; then
    SND_ARGS=(--vhost-user "type=sound,socket=$CROSVM_VHOST_SND_SOCK,max-queue-size=256")
fi
RTC_ARGS=()
if [[ -n "${CROSVM_VHOST_RTC_SOCK:-}" ]]; then
    RTC_ARGS=(--vhost-user "type=rtc,socket=$CROSVM_VHOST_RTC_SOCK,max-queue-size=64")
fi
NET_ARGS=()
if [[ -n "${CROSVM_VHOST_NET_SOCK:-}" ]]; then
    NET_ARGS=(--vhost-user "type=net,socket=$CROSVM_VHOST_NET_SOCK,max-queue-size=1024")
fi
if [[ "${CROSVM_SKIP_ZINK_ENV:-0}" != "1" ]]; then
    case "$CMDLINE" in
      *MESA_LOADER_DRIVER_OVERRIDE=*) ;;
      *) CMDLINE="$CMDLINE systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink" ;;
    esac
    case "$CMDLINE" in
      *LIBGL_KOPPER_DISABLE=*) ;;
      *) CMDLINE="$CMDLINE systemd.setenv=LIBGL_KOPPER_DISABLE=1" ;;
    esac
fi
EXTRA_DISK_ARGS=()
if [[ -n "${CROSVM_EXTRA_DISKS:-}" ]]; then
    IFS=':' read -r -a _extra_disks <<< "$CROSVM_EXTRA_DISKS"
    for _d in "${_extra_disks[@]}"; do
        [[ -z "$_d" ]] && continue
        if [[ "$_d" == "ro" ]]; then
            local_n=${#EXTRA_DISK_ARGS[@]}
            if (( local_n > 0 )); then
                case "${EXTRA_DISK_ARGS[$((local_n - 1))]}" in
                    *,ro=*|ro=*) ;;
                    *) EXTRA_DISK_ARGS[$((local_n - 1))]="${EXTRA_DISK_ARGS[$((local_n - 1))]},ro=true" ;;
                esac
            fi
        elif [[ "$_d" == "rw" ]]; then
            continue
        else
            EXTRA_DISK_ARGS+=(--block "$_d")
        fi
    done
fi
initrd_args=()
if [[ -n ${CROSVM_INITRD-"$ROOT/guest/initramfs-arm64.img"} ]]; then
    initrd_args+=(--initrd "${CROSVM_INITRD-"$ROOT/guest/initramfs-arm64.img"}")
fi
if [[ -z "${CROSVM_BIN:-}" ]]; then
    if [[ -x "$ROOT/crosvm/target/release/crosvm" ]]; then
        CROSVM_BIN="$ROOT/crosvm/target/release/crosvm"
    else
        CROSVM_BIN="$ROOT/crosvm/target/debug/crosvm"
    fi
fi
IRQCHIP_ARGS=()
if [[ "$(uname -m)" == "aarch64" ]] && [[ -z "${CROSVM_IRQCHIP+x}" ]]; then
    CROSVM_IRQCHIP="kernel[allow-vgic-its]"
fi
if [[ -n "${CROSVM_IRQCHIP:-}" ]]; then
    IRQCHIP_ARGS=(--irqchip "$CROSVM_IRQCHIP")
fi
TASKSET_PREFIX=()
if [[ -n "${CROSVM_CPU_AFFINITY:-}" ]] && command -v taskset >/dev/null 2>&1; then
    TASKSET_PREFIX=(taskset -c "$CROSVM_CPU_AFFINITY")
fi
exec "${TASKSET_PREFIX[@]}" "$CROSVM_BIN" run \
  --disable-sandbox \
  "${IRQCHIP_ARGS[@]}" \
  --cpus "$CPUS" \
  --mem "$MEM" \
  --block "$DISK" \
  "${EXTRA_DISK_ARGS[@]}" \
  "${initrd_args[@]}" \
  "${GPU_ARGS[@]}" \
  "${RTC_ARGS[@]}" \
  "${SND_ARGS[@]}" \
  "${NET_ARGS[@]}" \
  "${KEYBOARD_ARGS[@]}" \
  "${MOUSE_ARGS[@]}" \
  "${MOUSE_REL_ARGS[@]}" \
  "${GAMEPAD_ARGS[@]}" \
  -p "$CMDLINE" \
  "$KERNEL"
