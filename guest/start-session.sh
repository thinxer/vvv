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

bridge_pid=""
passt_pid=""
crosvm_pid=""
timer_pid=""
net_enabled=0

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
    if [[ -n "$passt_pid" ]] && kill -0 "$passt_pid" 2>/dev/null; then
        kill "$passt_pid" 2>/dev/null || true
        wait "$passt_pid" 2>/dev/null || true
    fi
    rm -f "$state/net.sock" "$state/net.sock.repair"
}
trap cleanup EXIT

find_vhost_passt() {
    local cand
    for cand in "${VVV_PASST_BIN:-}" "$PWD/.local/bin/passt" "$(command -v passt 2>/dev/null || true)"; do
        if [[ -n "$cand" && -x "$cand" ]] && "$cand" --help 2>&1 | grep -q -- '--vhost-user'; then
            printf '%s\n' "$cand"
            return 0
        fi
    done
    return 1
}

PASST_BIN=""
net_mode="${VVV_NET:-auto}"
case "$net_mode" in
    0|false|off|no)
        net_enabled=0
        ;;
    1|true|on|yes)
        if ! PASST_BIN=$(find_vhost_passt); then
            echo "Guest networking requested (VVV_NET=$net_mode) but no passt with --vhost-user was found (check .local/bin/passt or VVV_PASST_BIN)" >&2
            exit 1
        fi
        net_enabled=1
        ;;
    auto)
        if PASST_BIN=$(find_vhost_passt); then
            net_enabled=1
        else
            echo "vvv: no passt with --vhost-user found; booting guest without networking" >&2
            net_enabled=0
        fi
        ;;
    *)
        echo "Unsupported VVV_NET=$net_mode (expected auto, 1, or 0)" >&2
        exit 1
        ;;
esac

if [[ "$net_enabled" -eq 1 ]]; then
    rm -f "$state/net.sock" "$state/net.sock.repair"
    passt_args=(
        --vhost-user
        -f -q -e
        -s "$state/net.sock"
        -P /dev/null
        -t "${VVV_NET_TCP_PORTS:-none}"
        -u "${VVV_NET_UDP_PORTS:-none}"
    )
    "$PASST_BIN" "${passt_args[@]}" 9>&- &
    passt_pid=$!

    passt_ready=0
    for _ in $(seq 1 100); do
        if ! kill -0 "$passt_pid" 2>/dev/null; then
            wait "$passt_pid" || true
            echo "passt exited before binding $state/net.sock" >&2
            exit 1
        fi
        if [[ -S "$state/net.sock" ]]; then
            passt_ready=1
            break
        fi
        sleep 0.05
    done
    if [[ "$passt_ready" -ne 1 ]]; then
        echo "Timed out waiting for passt vhost-user socket in $state" >&2
        exit 1
    fi
fi

bridge_args=("$state")
if [[ "${VVV_BRIDGE_SHM:-}" == "1" ]]; then
    bridge_args+=(--shm)
fi

"$BRIDGE_BIN" "${bridge_args[@]}" 9>&- &
bridge_pid=$!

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
    if [[ -S "$state/gpu.sock" && -S "$state/rtc.sock" && -S "$state/snd.sock" && -S "$state/mouse.sock" && -S "$state/mouse-rel.sock" && -S "$state/gamepad.sock" && -S "$state/keyboard.sock" && -S "$state/streamer.sock" ]]; then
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
    example="${VVV_EXAMPLE:-kde}"
    case "$example" in
        kde|debian|macos)
            source "examples/$example/prepare.sh"
            ;;
        *)
            echo "Unsupported VVV_EXAMPLE=$example (expected kde, debian, or macos)" >&2
            exit 1
            ;;
    esac
fi
export CROSVM_VHOST_GPU_SOCK="$state/gpu.sock" CROSVM_MOUSE_SOCK="$state/mouse.sock" CROSVM_MOUSE_REL_SOCK="$state/mouse-rel.sock" CROSVM_KEYBOARD_SOCK="$state/keyboard.sock"
if [[ "${VVV_AUDIO:-1}" != "0" ]]; then
    export CROSVM_VHOST_SND_SOCK="$state/snd.sock"
else
    unset CROSVM_VHOST_SND_SOCK
fi
crosvm_has_rtc() {
    local bin="${CROSVM_BIN:-}"
    if [[ -z "$bin" ]]; then
        if [[ -x "$PWD/crosvm/target/release/crosvm" ]]; then
            bin="$PWD/crosvm/target/release/crosvm"
        else
            bin="$PWD/crosvm/target/debug/crosvm"
        fi
    fi
    command -v "$bin" >/dev/null 2>&1 || return 1
    ! "$bin" run --vhost-user type=rtc,socket=/dev/null 2>&1 | grep -q "unknown variant"
}
rtc_mode="${VVV_RTC:-auto}"
case "$rtc_mode" in
    0|false|off|no)
        unset CROSVM_VHOST_RTC_SOCK
        ;;
    1|true|on|yes)
        export CROSVM_VHOST_RTC_SOCK="$state/rtc.sock"
        ;;
    auto)
        if crosvm_has_rtc; then
            export CROSVM_VHOST_RTC_SOCK="$state/rtc.sock"
        else
            echo "vvv: crosvm lacks vhost-user rtc support; booting guest without virtio-rtc" >&2
            unset CROSVM_VHOST_RTC_SOCK
        fi
        ;;
    *)
        echo "Unsupported VVV_RTC=$rtc_mode (expected auto, 1, or 0)" >&2
        exit 1
        ;;
esac
if [[ "${VVV_GAMEPAD:-1}" != "0" ]]; then
    export CROSVM_GAMEPAD_SOCK="$state/gamepad.sock"
else
    unset CROSVM_GAMEPAD_SOCK
fi
if [[ "$net_enabled" -eq 1 ]]; then
    export CROSVM_VHOST_NET_SOCK="$state/net.sock"
else
    unset CROSVM_VHOST_NET_SOCK
fi
export CROSVM_CPUS="${CROSVM_CPUS:-8}" CROSVM_MEM="${CROSVM_MEM:-16384}"

# Pin crosvm to homogeneous Cortex-X925 cores (MIDR part 0xd85) on heterogeneous
# hosts like NVIDIA GB10 when homogeneous pinning is requested or vCPUs fit on X925s.
vvv_auto_cpu_affinity() {
    if [[ -n "${CROSVM_CPU_AFFINITY+x}" ]]; then
        return 0
    fi
    local x925_cpus=()
    local other_cpus=0
    local midr_path cpu_dir cpu_idx midr_val part_num x925_sorted
    for midr_path in /sys/devices/system/cpu/cpu[0-9]*/regs/identification/midr_el1; do
        [[ -r "$midr_path" ]] || continue
        cpu_dir=${midr_path%/regs/identification/midr_el1}
        cpu_idx=${cpu_dir##*/cpu}
        midr_val=$(<"$midr_path")
        part_num=$(( (midr_val >> 4) & 0xfff ))
        if (( part_num == 0xd85 )); then
            x925_cpus+=("$cpu_idx")
        else
            other_cpus=$((other_cpus + 1))
        fi
    done
    if (( ${#x925_cpus[@]} > 0 && other_cpus > 0 )); then
        if [[ "${VVV_HOMOGENEOUS_CPUS:-0}" == "1" ]] || (( CROSVM_CPUS <= ${#x925_cpus[@]} )); then
            IFS=$'\n' read -r -d '' -a x925_sorted < <(printf '%s\n' "${x925_cpus[@]}" | sort -n && printf '\0') || true
            CROSVM_CPU_AFFINITY=$(IFS=,; printf '%s' "${x925_sorted[*]}")
            export CROSVM_CPU_AFFINITY
        fi
    fi
}
vvv_auto_cpu_affinity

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
