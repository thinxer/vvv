#!/bin/bash
# Boot one named session alongside its vvv-bridge daemon.
set -euo pipefail
cd "$(dirname "$0")/.."
state="${1:?usage: start-session.sh SESSION_DIR}"
mkdir -p -m 700 "$state"
state=$(realpath "$state")
exec 9>"$state/guest.lock"
flock -n 9 || { echo "Guest already running in $state" >&2; exit 1; }
[[ ! -S "$state/crosvm.sock" ]] || { echo "Guest control socket already exists" >&2; exit 1; }

BRIDGE_BIN="${VVV_BRIDGE_BIN:-$PWD/target/release/vvv-bridge}"
[[ -x "$BRIDGE_BIN" ]] || { echo "Missing vvv-bridge ($BRIDGE_BIN); run ./build.sh" >&2; exit 1; }

if [[ -z "${VK_DRIVER_FILES:-}" && -f /usr/share/vulkan/icd.d/nvidia_icd.json ]]; then
    export VK_DRIVER_FILES=/usr/share/vulkan/icd.d/nvidia_icd.json
    if [[ -z "${__EGL_VENDOR_LIBRARY_FILENAMES:-}" && -f /usr/share/glvnd/egl_vendor.d/10_nvidia.json ]]; then
        export __EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/10_nvidia.json
    fi
fi
if [[ -z "${NODEVICE_SELECT:-}" && -z "${VK_LOADER_LAYERS_DISABLE:-}" ]]; then
    export NODEVICE_SELECT=1
fi

bridge_args=("$state")
if [[ "${VVV_BRIDGE_SHM:-}" == "1" ]]; then
    bridge_args+=(--shm)
fi
"$BRIDGE_BIN" "${bridge_args[@]}" 9>&- &
bridge_pid=$!
crosvm_pid=""

cleanup() {
    if [[ -n "$bridge_pid" ]] && kill -0 "$bridge_pid" 2>/dev/null; then
        kill "$bridge_pid" 2>/dev/null || true
        wait "$bridge_pid" 2>/dev/null || true
    fi
}
trap cleanup EXIT

forward_signal() {
    local sig=$1 code=$2
    if [[ -n "$crosvm_pid" ]] && kill -0 "$crosvm_pid" 2>/dev/null; then
        kill "-$sig" "$crosvm_pid" 2>/dev/null || true
    else
        exit "$code"
    fi
}
trap 'forward_signal INT 130' INT
trap 'forward_signal TERM 143' TERM

ready=0
for _ in $(seq 1 100); do
    if ! kill -0 "$bridge_pid" 2>/dev/null; then
        wait "$bridge_pid" || true
        echo "vvv-bridge exited before binding session sockets" >&2
        exit 1
    fi
    if [[ -S "$state/gpu.sock" && -S "$state/mouse.sock" && -S "$state/keyboard.sock" && -S "$state/streamer.sock" ]]; then
        ready=1
        break
    fi
    sleep 0.05
done
if [[ "$ready" -ne 1 ]]; then
    echo "Timed out waiting for vvv-bridge sockets in $state" >&2
    exit 1
fi

if [[ -n ${VVV_GUEST_DISK:-} || -n ${VVV_GUEST_KERNEL:-} ]]; then
    export CROSVM_DISK="${VVV_GUEST_DISK:?a writable guest disk is required}"
    export CROSVM_KERNEL="${VVV_GUEST_KERNEL:?a guest kernel is required}"
    export CROSVM_INITRD="${VVV_GUEST_INITRD:-}"
else
    source examples/kde/prepare.sh
fi
export CROSVM_CTRL_SOCK="$state/crosvm.sock"
export CROSVM_VHOST_GPU_SOCK="$state/gpu.sock" CROSVM_MOUSE_SOCK="$state/mouse.sock" CROSVM_KEYBOARD_SOCK="$state/keyboard.sock"
export CROSVM_CPUS=4 CROSVM_MEM=4096

if [[ ! -w /dev/kvm ]]; then
    sg kvm -c 'exec guest/run-crosvm.sh' 9>&- &
else
    guest/run-crosvm.sh 9>&- &
fi
crosvm_pid=$!

rc=0
while kill -0 "$crosvm_pid" 2>/dev/null; do
    wait "$crosvm_pid" && rc=$? || rc=$?
done

# Give vvv-bridge a brief window to exit on vhost-user EOF before cleanup sends SIGTERM.
for _ in $(seq 1 20); do
    if ! kill -0 "$bridge_pid" 2>/dev/null; then
        wait "$bridge_pid" 2>/dev/null || true
        bridge_pid=""
        break
    fi
    sleep 0.05
done
exit "$rc"
