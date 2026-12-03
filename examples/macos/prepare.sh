# Sourced by guest/start-session.sh under the per-session guest lock.

MACOS_HOST_IMG="${VVV_MACOS_HOST_IMG:-$PWD/.local/guest/macos-host-arm64.img}"
MACOS_KERNEL="${VVV_MACOS_KERNEL:-$PWD/.local/guest/vmlinuz-ubuntu-arm64.Image}"
MACOS_INITRD="${VVV_MACOS_INITRD:-$PWD/.local/guest/initrd-ubuntu-arm64.img}"
XNU_PRESENTER_BIN="${VVV_XNU_PRESENTER_BIN:-$PWD/target/release/vvv-xnu-presenter}"

for req_file in "$MACOS_HOST_IMG" "$MACOS_KERNEL" "$MACOS_INITRD"; do
    if [[ ! -f "$req_file" ]]; then
        echo "Missing macOS host artifact: $req_file" >&2
        echo "Run ./examples/macos/build-guest.sh first." >&2
        exit 1
    fi
done
if [[ ! -x "$XNU_PRESENTER_BIN" ]]; then
    echo "Missing vvv-xnu-presenter ($XNU_PRESENTER_BIN); run ./build.sh first." >&2
    exit 1
fi

if [[ ! -e "$state/macos-host.img" ]]; then
    staging=$(mktemp "$state/macos-host.img.XXXXXX")
    trap 'rm -f "$staging"' EXIT
    cp --reflink=auto --sparse=always "$MACOS_HOST_IMG" "$staging"
    mv "$staging" "$state/macos-host.img"
    trap - EXIT
fi

# Pin crosvm to homogeneous Cortex-X925 cores (MIDR part 0xd85) on heterogeneous
# hosts like NVIDIA GB10 so KVM vCPUs never straddle A725/X925 microarchitectures.
if [[ -z "${CROSVM_CPU_AFFINITY+x}" ]]; then
    x925_cpus=()
    other_cpus=0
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
        IFS=$'\n' read -r -d '' -a x925_sorted < <(printf '%s\n' "${x925_cpus[@]}" | sort -n && printf '\0') || true
        CROSVM_CPU_AFFINITY=$(IFS=,; printf '%s' "${x925_sorted[*]}")
        export CROSVM_CPU_AFFINITY
    fi
fi

# Attach optional user-supplied macOS 27 disk as /dev/vdb.
macos_disk="${MACOS_DISK:-}"
if [[ -z "$macos_disk" ]]; then
    for cand in "$state/mac.img" "$PWD/.local/macos/mac.img"; do
        if [[ -f "$cand" ]]; then
            macos_disk="$cand"
            break
        fi
    done
fi
if [[ -n "$macos_disk" ]]; then
    if [[ ! -f "$macos_disk" && ! -b "$macos_disk" ]]; then
        echo "MACOS_DISK does not exist: $macos_disk" >&2
        exit 1
    fi
    if [[ -n "${CROSVM_EXTRA_DISKS:-}" ]]; then
        export CROSVM_EXTRA_DISKS="${CROSVM_EXTRA_DISKS}:$macos_disk"
    else
        export CROSVM_EXTRA_DISKS="$macos_disk"
    fi
fi

# Inject host-built vvv-xnu-presenter, powerkey policy, and any optional macOS 27
# user artifacts (mac.conf, trustcache-mac.bin, kc-apple.bin) into /vvv-overlay
# inside an appended cpio archive unpacked by Ubuntu's init-bottom hook.
export CROSVM_INITRD="$state/macos-initramfs.img"
(
    staging=$(mktemp -d "$state/initrd.XXXXXX")
    trap 'rm -rf "$staging"' EXIT
    ov="$staging/vvv-overlay"
    mkdir -p "$ov/usr/local/bin" "$ov/etc/systemd/logind.conf.d" "$ov/etc/polkit-1/rules.d" \
             "$ov/opt/xnulinux" "$ov/lib/firmware/xnu" "$ov/var/lib/xnulinux"
    cp "$XNU_PRESENTER_BIN" "$ov/usr/local/bin/vvv-xnu-presenter"
    chmod 755 "$ov/usr/local/bin/vvv-xnu-presenter"
    cp examples/kde/vvv-powerkey.conf "$ov/etc/systemd/logind.conf.d/vvv-powerkey.conf"
    chmod 644 "$ov/etc/systemd/logind.conf.d/vvv-powerkey.conf"
    cp examples/kde/50-vvv-powerkey.rules "$ov/etc/polkit-1/rules.d/50-vvv-powerkey.rules"
    chmod 644 "$ov/etc/polkit-1/rules.d/50-vvv-powerkey.rules"

    for search_dir in "$PWD/.local/macos" "$state"; do
        if [[ -f "$search_dir/mac.conf" ]]; then
            cp "$search_dir/mac.conf" "$ov/opt/xnulinux/mac.conf"
        fi
        if [[ -f "$search_dir/trustcache-mac.bin" ]]; then
            cp "$search_dir/trustcache-mac.bin" "$ov/lib/firmware/xnu/trustcache-mac.bin"
        elif [[ -f "$search_dir/trustcache.bin" ]]; then
            cp "$search_dir/trustcache.bin" "$ov/lib/firmware/xnu/trustcache-mac.bin"
        fi
        if [[ -f "$search_dir/kc-apple.bin" ]]; then
            cp "$search_dir/kc-apple.bin" "$ov/lib/firmware/xnu/kc-apple.bin"
        fi
        if [[ -f "$search_dir/pd.conf" ]]; then
            cp "$search_dir/pd.conf" "$ov/var/lib/xnulinux/user-pd.conf"
        fi
        if [[ -f "$search_dir/pd.img" ]]; then
            cp "$search_dir/pd.img" "$ov/var/lib/xnulinux/user-pd.img"
        fi
    done

    cp --reflink=auto "$MACOS_INITRD" "$staging/image"
    (
        cd "$staging"
        truncate -s %4 image
        find vvv-overlay -print | LC_ALL=C sort | cpio --quiet -o -H newc -R 0:0 >> image
    )
    mv "$staging/image" "$CROSVM_INITRD"
)

export CROSVM_KERNEL="$MACOS_KERNEL"
export CROSVM_DISK="$state/macos-host.img"
export CROSVM_CPUS="${CROSVM_CPUS:-8}"
export CROSVM_MEM="${CROSVM_MEM:-24576}"
export CROSVM_SKIP_ZINK_ENV=1
export CROSVM_CMDLINE="${CROSVM_CMDLINE:-console=ttyS0 root=/dev/vda rw mem=8G nokaslr log_buf_len=64M}"
