#!/bin/bash
# Boot one named session alongside its vvv-bridge daemon.
set -euo pipefail
cd "$(dirname "$0")/.."
state="${1:?usage: start-session.sh SESSION_DIR}"
mkdir -p -m 700 "$state"
state=$(realpath "$state")
exec 9<>"$state/guest.lock"
flock -n 9 || { echo "Guest already running in $state" >&2; exit 1; }
truncate -s 0 "$state/guest.lock"
printf '%d\n' "$$" >&9

BRIDGE_BIN="${VVV_BRIDGE_BIN:-$PWD/target/release/vvv-bridge}"
[[ -x "$BRIDGE_BIN" ]] || { echo "Missing vvv-bridge ($BRIDGE_BIN); run ./build.sh" >&2; exit 1; }

if [[ -z "${VK_DRIVER_FILES:-}" && -f /usr/share/vulkan/icd.d/nvidia_icd.json ]]; then
    export VK_DRIVER_FILES=/usr/share/vulkan/icd.d/nvidia_icd.json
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
timer_pid=""

stop_timer() {
    if [[ -n "$timer_pid" ]]; then
        if kill -0 "$timer_pid" 2>/dev/null; then
            kill "$timer_pid" 2>/dev/null || true
        fi
        set +e
        wait "$timer_pid" 2>/dev/null
        set -e
        timer_pid=""
    fi
}

cleanup() {
    stop_timer
    if [[ -n "$bridge_pid" ]] && kill -0 "$bridge_pid" 2>/dev/null; then
        kill "$bridge_pid" 2>/dev/null || true
        wait "$bridge_pid" 2>/dev/null || true
    fi
}
trap cleanup EXIT

graceful_timeout="${VVV_SHUTDOWN_TIMEOUT:-15}"
shutdown_stage=0
shutdown_deadline=0
kill_deadline=0
got_signal=0

start_timer() {
    local delay=$1
    stop_timer
    (( delay > 0 )) || delay=1
    (
        sleep "$delay" &
        sleep_pid=$!
        trap 'kill "$sleep_pid" 2>/dev/null || true; exit 0' TERM INT
        wait "$sleep_pid" 2>/dev/null || exit 0
        kill -USR2 "$$" 2>/dev/null || true
    ) 9>&- >/dev/null 2>&1 </dev/null &
    timer_pid=$!
}

handle_shutdown_signal() {
    local code=$1
    got_signal=1
    if [[ -z "$crosvm_pid" ]] || ! kill -0 "$crosvm_pid" 2>/dev/null; then
        exit "$code"
    fi
    if [[ "$shutdown_stage" -eq 0 ]]; then
        if [[ -n "$bridge_pid" ]] && kill -0 "$bridge_pid" 2>/dev/null; then
            shutdown_stage=1
            shutdown_deadline=$((SECONDS + graceful_timeout))
            kill -USR1 "$bridge_pid" 2>/dev/null || true
            return
        fi
        shutdown_stage=2
        kill_deadline=$((SECONDS + 5))
        kill -TERM "$crosvm_pid" 2>/dev/null || true
    elif [[ "$shutdown_stage" -eq 1 ]]; then
        shutdown_stage=2
        kill_deadline=$((SECONDS + 5))
        kill -TERM "$crosvm_pid" 2>/dev/null || true
    else
        shutdown_stage=3
        kill -KILL "$crosvm_pid" 2>/dev/null || true
    fi
}

handle_timer() {
    got_signal=1
}

trap 'handle_shutdown_signal 130' INT
trap 'handle_shutdown_signal 143' TERM
trap 'handle_timer' USR2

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
export CROSVM_VHOST_GPU_SOCK="$state/gpu.sock" CROSVM_MOUSE_SOCK="$state/mouse.sock" CROSVM_KEYBOARD_SOCK="$state/keyboard.sock"
export CROSVM_CPUS=4 CROSVM_MEM=4096

if [[ ! -w /dev/kvm ]]; then
    sg kvm -c 'exec guest/run-crosvm.sh' 9>&- &
else
    guest/run-crosvm.sh 9>&- &
fi
crosvm_pid=$!

rc=0
crosvm_done=0
while [[ "$crosvm_done" -eq 0 ]]; do
    if [[ "$shutdown_stage" -eq 1 ]]; then
        remaining=$((shutdown_deadline - SECONDS))
        if (( remaining <= 0 )); then
            shutdown_stage=2
            kill_deadline=$((SECONDS + 5))
            kill -TERM "$crosvm_pid" 2>/dev/null || true
            start_timer 5
        else
            start_timer "$remaining"
        fi
    elif [[ "$shutdown_stage" -eq 2 ]]; then
        remaining=$((kill_deadline - SECONDS))
        if (( remaining <= 0 )); then
            shutdown_stage=3
            kill -KILL "$crosvm_pid" 2>/dev/null || true
            start_timer 1
        else
            start_timer "$remaining"
        fi
    elif [[ "$shutdown_stage" -ge 3 ]]; then
        start_timer 1
    fi
    got_signal=0
    set +e
    wait "$crosvm_pid"
    rc=$?
    set -e
    if [[ "$got_signal" -eq 0 ]]; then
        crosvm_done=1
    fi
done
stop_timer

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
