#!/usr/bin/env bash
# Reproducibly build the Ubuntu 24.04 arm64 guest kernel, initrd, and ext4 host rootfs
# with patched xnulinux (fki.ko, xnu.ko, xnudrmd, v2026.12.3 apple-kc-kit + kc-free.bin)
# completely inside ./tools/podman without installing any packages on the host.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PODMAN="$ROOT/tools/podman"
XNULINUX_TAG="v2026.12.3"
IMAGE="${VVV_MACOS_BASE_IMAGE:-docker.io/library/ubuntu:24.04}"
DISK_SIZE="${VVV_MACOS_DISK_SIZE:-4G}"

PATCH_DIR="$ROOT/patches/xnulinux"
for req in 0001-fki-fb-and-input-devs.patch 0002-fki-alloc-top-window-l1.patch 0003-fki-net-xmit-fix-csum.patch; do
    [[ -f "$PATCH_DIR/$req" ]] || { echo "Missing patch: $PATCH_DIR/$req" >&2; exit 1; }
done
mapfile -t PATCHES < <(LC_ALL=C printf '%s\n' "$PATCH_DIR"/*.patch | sort)

OUT_DIR="$ROOT/.local/guest"
SRC_DIR="$ROOT/.local/src/xnulinux"
CACHE_DIR="$ROOT/.local/cache/xnulinux/$XNULINUX_TAG"
APT_CACHE="$ROOT/.local/cache/ubuntu24-apt"
mkdir -p "$OUT_DIR" "$CACHE_DIR" "$APT_CACHE" "$ROOT/.local/build"

if [[ ! -d "$SRC_DIR/.git" ]]; then
    echo "Cloning AFK-surf/xnulinux ($XNULINUX_TAG)..."
    git clone --depth 1 --branch "$XNULINUX_TAG" https://github.com/AFK-surf/xnulinux.git "$SRC_DIR"
fi

KIT_TAR="$CACHE_DIR/apple-kc-kit.tar.gz"
SHA_FILE="$CACHE_DIR/SHA256SUMS"
RELEASE_BASE="https://github.com/AFK-surf/xnulinux/releases/download/$XNULINUX_TAG"
if [[ ! -f "$SHA_FILE" ]]; then
    echo "Downloading $XNULINUX_TAG SHA256SUMS..."
    curl --retry 5 --retry-delay 2 -fsSL -o "${SHA_FILE}.tmp" "$RELEASE_BASE/SHA256SUMS"
    mv "${SHA_FILE}.tmp" "$SHA_FILE"
fi
if [[ ! -f "$KIT_TAR" ]]; then
    echo "Downloading $XNULINUX_TAG apple-kc-kit.tar.gz..."
    curl --retry 5 --retry-delay 2 -fsSL -o "${KIT_TAR}.tmp" "$RELEASE_BASE/apple-kc-kit.tar.gz"
    mv "${KIT_TAR}.tmp" "$KIT_TAR"
fi
(
    cd "$CACHE_DIR"
    grep '  apple-kc-kit\.tar\.gz$' SHA256SUMS | sha256sum -c -
)

WORKDIR="$(mktemp -d "$ROOT/.local/build/macos-guest.XXXXXX")"
trap 'rm -rf "$WORKDIR"' EXIT

cp -a "$SRC_DIR" "$WORKDIR/xnulinux-src"
rm -rf "$WORKDIR/xnulinux-src/.git"
git -C "$WORKDIR/xnulinux-src" init -q 2>/dev/null || true
for p in "${PATCHES[@]}"; do
    echo "Applying $(basename "$p")..."
    patch -d "$WORKDIR/xnulinux-src" -p1 --no-backup-if-mismatch < "$p"
done
cp "$KIT_TAR" "$WORKDIR/apple-kc-kit.tar.gz"
mkdir -p "$WORKDIR/out"

SSH_KEY="$OUT_DIR/macos-ssh.key"
if [[ -f "$SSH_KEY.pub" ]]; then
    cp "$SSH_KEY.pub" "$WORKDIR/ssh_pubkey"
else
    touch "$WORKDIR/ssh_pubkey"
fi

cat > "$WORKDIR/in-container.sh" <<'CONTAINER_EOF'
#!/usr/bin/env bash
set -euo pipefail
DISK_SIZE="${1:-4G}"
export DEBIAN_FRONTEND=noninteractive
rm -f /etc/apt/apt.conf.d/docker-clean

apt-get update -qq
apt-get install -y -qq --no-install-recommends \
    ca-certificates curl gpg \
    linux-image-generic linux-headers-generic initramfs-tools \
    build-essential bc flex bison libelf-dev libssl-dev \
    libdrm-dev libvulkan1 libvulkan-dev vulkan-tools mesa-vulkan-drivers \
    systemd systemd-sysv systemd-resolved udev dbus polkitd sudo \
    openssh-client openssh-server iproute2 iptables dnsmasq-base \
    kmod e2fsprogs gdisk hfsprogs cpio gzip xz-utils zstd \
    util-linux procps python3 pciutils

# Optional lzfse for on-guest kc-apple.bin linking when available in apt.
apt-get install -y -qq --no-install-recommends lzfse || true

if [[ ! -s /work/ssh_pubkey ]]; then
    ssh-keygen -q -t ed25519 -N "" -f /work/out/macos-ssh.key
    cp /work/out/macos-ssh.key.pub /work/ssh_pubkey
fi

KVER=$(ls -1 /lib/modules | sort -V | tail -n 1)
echo "Detected guest kernel: $KVER"
[[ -d "/lib/modules/$KVER/build" ]] || { echo "Missing kernel headers for $KVER" >&2; exit 1; }
find "/lib/modules/$KVER" -regextype posix-extended -regex '.*/virtio[-_]gpu\.ko.*' | grep -q . || { echo "Missing virtio_gpu module" >&2; exit 1; }
find "/lib/modules/$KVER" -name "hfsplus.ko*" | grep -q . || { echo "Missing hfsplus module" >&2; exit 1; }

# Ensure essential virtio drivers are built into initramfs before update-initramfs
# generates /scripts/init-bottom/ORDER.
cat >> /etc/initramfs-tools/modules <<EOF
virtio_pci
virtio_blk
virtio_gpu
virtio_input
virtio_net
evdev
ext4
EOF

mkdir -p /etc/initramfs-tools/scripts/init-bottom
cat > /etc/initramfs-tools/scripts/init-bottom/vvv-macos-overlay <<'EOF'
#!/bin/sh
PREREQ=""
prereqs() { echo "$PREREQ"; }
case $1 in
    prereqs) prereqs; exit 0 ;;
esac
if [ -d /vvv-overlay ]; then
    (cd /vvv-overlay && find . -type d | while read -r d; do mkdir -p "${rootmnt}/$d"; done)
    (cd /vvv-overlay && find . -type f | while read -r f; do cp -f "$f" "${rootmnt}/$f"; done)
    [ ! -f "${rootmnt}/usr/local/bin/vvv-xnu-presenter" ] || chmod 755 "${rootmnt}/usr/local/bin/vvv-xnu-presenter"
fi
exit 0
EOF
chmod 755 /etc/initramfs-tools/scripts/init-bottom/vvv-macos-overlay
update-initramfs -u -k "$KVER"

VMLINUZ="/boot/vmlinuz-$KVER"
[[ -f "$VMLINUZ" ]] || { echo "Missing $VMLINUZ" >&2; exit 1; }
MAGIC2=$(od -An -tx1 -N2 "$VMLINUZ" | tr -d " \n")
if [[ "$MAGIC2" == "1f8b" ]]; then
    gzip -dc "$VMLINUZ" > /work/out/vmlinuz-ubuntu-arm64.Image
else
    cp "$VMLINUZ" /work/out/vmlinuz-ubuntu-arm64.Image
fi
ARM_MAGIC=$(dd if=/work/out/vmlinuz-ubuntu-arm64.Image bs=1 skip=56 count=4 2>/dev/null || true)
[[ "$ARM_MAGIC" == "ARMd" ]] || { echo "Unexpected arm64 Image header magic: $ARM_MAGIC" >&2; exit 1; }
cp "/boot/initrd.img-$KVER" /work/out/initrd-ubuntu-arm64.img

# Build patched fki.ko, xnu.ko, and xnudrmd into /opt/xnulinux.
rm -rf /opt/xnulinux
cp -a /work/xnulinux-src /opt/xnulinux
rm -rf /opt/xnulinux/.git
make -C "/lib/modules/$KVER/build" M=/opt/xnulinux/fki-ko -j"$(nproc)" modules
make -C "/lib/modules/$KVER/build" M=/opt/xnulinux/xnu-ko \
    KBUILD_EXTRA_SYMBOLS=/opt/xnulinux/fki-ko/Module.symvers -j"$(nproc)" modules
make -C /opt/xnulinux/gpu/xnu-drm -j"$(nproc)"

mkdir -p /opt/xnulinux/kit /lib/firmware/xnu
tar -xzf /work/apple-kc-kit.tar.gz -C /opt/xnulinux/kit --strip-components=1 2>/dev/null || \
    tar -xzf /work/apple-kc-kit.tar.gz -C /opt/xnulinux/kit
KC_FREE=$(find /opt/xnulinux/kit -name "kc-free.bin" | head -n 1)
[[ -s "$KC_FREE" ]] || { echo "kc-free.bin not found in apple-kc-kit.tar.gz" >&2; exit 1; }
cp "$KC_FREE" /lib/firmware/xnu/kc-free.bin
chmod 644 /lib/firmware/xnu/kc-free.bin

# Build minimal static arm64 Mach-O /sbin/launchd for PureDarwin smoke disk.
cat > /tmp/pd-init.s <<'EOF'
.text
.global _start
.p2align 2
_start:
    mov x9, sp
    and sp, x9, #~15
    mov x22, #3
Lopen:
    adr x0, Lconsole
    mov x1, #2              // O_RDWR
    mov x2, #0
    mov x16, #5             // SYS_open
    svc #0x80
    subs x22, x22, #1
    b.ne Lopen

    mov x0, #1
    adr x1, Lbanner
    mov x2, #(Lbanner_end - Lbanner)
    mov x16, #4             // SYS_write
    svc #0x80

    sub sp, sp, #16
Lloop:
    mov x9, #1
    stp x9, xzr, [sp]
    mov x0, #0
    mov x1, #0
    mov x2, #0
    mov x3, #0
    mov x4, sp
    mov x16, #93            // SYS_select
    svc #0x80
    b Lloop

Lconsole:
    .asciz "/dev/console"
Lbanner:
    .ascii "xnulinux PureDarwin smoke init active (pid 1)\n"
Lbanner_end:
EOF
as /tmp/pd-init.s -o /tmp/pd-init.o
objcopy -O binary -j .text /tmp/pd-init.o /tmp/pd-init.bin
python3 - /tmp/pd-init.bin /opt/xnulinux/pd-init-launchd <<'PY'
import struct, sys

code = open(sys.argv[1], "rb").read()
assert len(code) <= 0x3000

def seg_cmd(name, vmaddr, vmsize, fileoff, filesize, maxprot, initprot, nsects=0, flags=0):
    return struct.pack(
        "<II16sQQQQIIII",
        0x19,               # LC_SEGMENT_64
        72 + nsects * 80,   # cmdsize
        name.encode("ascii"),
        vmaddr, vmsize, fileoff, filesize, maxprot, initprot, nsects, flags,
    )

def sect64(sectname, segname, addr, size, offset, align=2, flags=0x80000400):
    return struct.pack(
        "<16s16sQQIIIIIIII",
        sectname.encode("ascii"),
        segname.encode("ascii"),
        addr, size, offset, align, 0, 0, flags, 0, 0, 0,
    )

ts = bytearray(272)
struct.pack_into("<Q", ts, 32 * 8, 0x100001000)  # pc = _start
unixthread = struct.pack("<IIII", 0x5, 16 + 272, 6, 68) + bytes(ts)

cmds = (
    seg_cmd("__PAGEZERO", 0, 0x100000000, 0, 0, 0, 0, 0, 0)
    + seg_cmd("__TEXT", 0x100000000, 0x4000, 0, 0x4000, 7, 5, 1, 0)
    + sect64("__text", "__TEXT", 0x100001000, len(code), 0x1000)
    + unixthread
)
hdr = struct.pack(
    "<IIIIIIII",
    0xFEEDFACF,     # MH_MAGIC_64
    0x0100000C,     # CPU_TYPE_ARM64
    0,              # CPU_SUBTYPE_ARM64_ALL
    2,              # MH_EXECUTE
    3,              # ncmds
    len(cmds),      # sizeofcmds
    1,              # MH_NOUNDEFS
    0,
)
assert len(hdr) + len(cmds) <= 0x1000
img = bytearray(0x4000)
img[:len(hdr)] = hdr
img[len(hdr):len(hdr) + len(cmds)] = cmds
img[0x1000:0x1000 + len(code)] = code
open(sys.argv[2], "wb").write(img)
PY
chmod 755 /opt/xnulinux/pd-init-launchd
rm -f /tmp/pd-init.s /tmp/pd-init.o /tmp/pd-init.bin

# Keep xnudrmd and vvv-xnu-presenter off XNU CPUs cleanly even if CROSVM_CPUS changes.
cat > /opt/xnulinux/vvv-host-exec.sh <<'EOF'
#!/bin/bash
set -euo pipefail
ncpu=$(nproc --all)
if (( ncpu >= 6 )); then
    cpus="$((ncpu - 2))-$((ncpu - 1))"
    exec taskset -c "$cpus" "$@"
elif (( ncpu >= 2 )); then
    cpus="$((ncpu - 1))"
    exec taskset -c "$cpus" "$@"
fi
exec "$@"
EOF
chmod 755 /opt/xnulinux/vvv-host-exec.sh

# Build minimal journaled HFS+ PureDarwin smoke disk on first guest boot when
# neither mac.img nor user pd.img is provided so kc-free.bin runs to PID 1.
cat > /opt/xnulinux/vvv-make-pd-init.sh <<'EOF'
#!/bin/bash
set -euo pipefail
OUT_IMG="${1:?usage: vvv-make-pd-init.sh IMG CONF}"
OUT_CONF="${2:?usage: vvv-make-pd-init.sh IMG CONF}"
mkdir -p "$(dirname "$OUT_IMG")" "$(dirname "$OUT_CONF")"
tmp_img="${OUT_IMG}.tmp"
mnt=$(mktemp -d)
loop_dev=""
cleanup() {
    umount "$mnt" 2>/dev/null || true
    [[ -z "$loop_dev" ]] || losetup -d "$loop_dev" 2>/dev/null || true
    rmdir "$mnt" 2>/dev/null || true
    rm -f "$tmp_img"
}
trap cleanup EXIT

uuid=$(tr a-z A-Z < /proc/sys/kernel/random/uuid)
truncate -s 64M "$tmp_img"
sgdisk -o -n 1:2048:0 -t 1:af00 -c 1:PureDarwin -u 1:"$uuid" "$tmp_img" >/dev/null
modprobe hfsplus
loop_dev=$(losetup --show -fP "$tmp_img")
mkfs.hfsplus -J -v PureDarwin "${loop_dev}p1" >/dev/null
mount -t hfsplus -o rw,force "${loop_dev}p1" "$mnt"

mkdir -p "$mnt/sbin" "$mnt/dev" "$mnt/tmp" "$mnt/var" "$mnt/private/tmp"
install -m 755 -o 0 -g 0 /opt/xnulinux/pd-init-launchd "$mnt/sbin/launchd"
cat > "$mnt/sbin/fsck" <<'FSCK'
#!/bin/sh
exit 0
FSCK
chmod 755 "$mnt/sbin/fsck"
sync
umount "$mnt"
losetup -d "$loop_dev"
loop_dev=""
mv "$tmp_img" "$OUT_IMG"
printf 'ROOT_UUID=%s\nBOOT_UUID=%s\n' "$uuid" "$uuid" > "$OUT_CONF"
trap - EXIT
rmdir "$mnt" 2>/dev/null || true
EOF
chmod 755 /opt/xnulinux/vvv-make-pd-init.sh

# Main systemd launcher for XNU inside crosvm guest.
cat > /opt/xnulinux/vvv-xnu-run.sh <<'EOF'
#!/bin/bash
set -euo pipefail
cd /opt/xnulinux

irqs_back() {
    local f v
    [ -s /run/xnu-irq-affinity ] || return 0
    while read -r f v; do
        [ -n "$v" ] && [ -e "$f" ] && printf '%s\n' "$v" > "$f" 2>/dev/null || true
    done < /run/xnu-irq-affinity
    rm -f /run/xnu-irq-affinity
}

if [[ "${1:-}" == "stop" ]]; then
    if [[ ! -d /sys/module/xnu ]]; then
        irqs_back
        exit 0
    fi
    if [[ -e /dev/xnu-chan0 ]]; then
        timeout 3 sh -c 'printf "sync\n" > /dev/xnu-chan0' 2>/dev/null || true
        sleep 1
    fi
    if [[ -w /sys/module/xnu/parameters/stop_run ]]; then
        printf '1\n' > /sys/module/xnu/parameters/stop_run
    fi
    for _ in $(seq 1 100); do
        [[ -d /sys/module/xnu ]] || break
        pgrep -f "insmod /opt/xnulinux/xnu-ko/xnu.ko" >/dev/null || break
        sleep 0.2
    done
    if [[ -d /sys/module/xnu ]]; then
        rmmod xnu 2>/dev/null || true
    fi
    for f in /sys/devices/system/cpu/cpu*/cpuidle/state[1-9]*/disable; do
        [ -e "$f" ] && printf '0\n' > "$f" 2>/dev/null || true
    done
    irqs_back
    exit 0
fi

if [[ -e /dev/dri/renderD128 ]]; then
    for _ in $(seq 1 50); do
        if journalctl -u xnudrmd -n 20 --no-pager 2>/dev/null | grep -q "xnudrmd: serving"; then
            break
        fi
        sleep 0.1
    done
fi

K="/lib/modules/$(uname -r)/build"
if [[ ! -f /opt/xnulinux/xnu-ko/xnu.ko ]]; then
    make -s -C "$K" M=/opt/xnulinux/fki-ko modules
    make -s -C "$K" M=/opt/xnulinux/xnu-ko KBUILD_EXTRA_SYMBOLS=/opt/xnulinux/fki-ko/Module.symvers modules
fi

dmesg -n 2 || true
bash /opt/xnulinux/scripts/vm-net-up.sh || true

ncpu=$(nproc --all)
if (( ncpu >= 6 )); then
    CPUS="${XNU_CPUS:-$((ncpu - 2))}"
elif (( ncpu >= 2 )); then
    CPUS="${XNU_CPUS:-$((ncpu - 1))}"
else
    CPUS="${XNU_CPUS:-1}"
fi
RAM_MB="${XNU_RAM_MB:-14800}"
FB_W="${XNU_FB_WIDTH:-1440}"
FB_H="${XNU_FB_HEIGHT:-900}"

if [[ -b /dev/vdb && -f /opt/xnulinux/mac.conf && -f /lib/firmware/xnu/kc-apple.bin ]]; then
    . /opt/xnulinux/mac.conf
    DISK="/dev/vdb"
    IMAGE="xnu/kc-apple.bin"
    TRUSTCACHE=""
    if [[ -f /lib/firmware/xnu/trustcache-mac.bin ]]; then
        TRUSTCACHE="xnu/trustcache-mac.bin"
    fi
elif [[ -f /var/lib/xnulinux/user-pd.img && -f /var/lib/xnulinux/user-pd.conf ]]; then
    . /var/lib/xnulinux/user-pd.conf
    DISK="/var/lib/xnulinux/user-pd.img"
    IMAGE="xnu/kc-free.bin"
    TRUSTCACHE=""
else
    if [[ ! -f /var/lib/xnulinux/pd.img || ! -f /var/lib/xnulinux/pd.conf ]]; then
        /opt/xnulinux/vvv-make-pd-init.sh /var/lib/xnulinux/pd.img /var/lib/xnulinux/pd.conf
    fi
    . /var/lib/xnulinux/pd.conf
    DISK="/var/lib/xnulinux/pd.img"
    IMAGE="xnu/kc-free.bin"
    TRUSTCACHE=""
fi

BOOTARGS="${XNU_BOOTARGS:-amfi_get_out_of_my_way=1 lp-sip0=2050 bt-transport-override=10}"
KEYSTORE="/var/tmp/xnu-keystore.bin"
rm -f "$KEYSTORE"
truncate -s 1M "$KEYSTORE"

if (( ncpu > CPUS )); then
    MASK=$(python3 -c "
n = $ncpu; x = $CPUS
m = ((1 << n) - 1) & ~((1 << x) - 1)
h = format(m, 'x')
print(','.join(reversed([h[max(i - 8, 0):i] for i in range(len(h), 0, -8)])))
")
    [ -s /run/xnu-irq-affinity ] || for f in /proc/irq/default_smp_affinity /proc/irq/*/smp_affinity; do
        printf '%s %s\n' "$f" "$(cat "$f" 2>/dev/null || true)"
    done > /run/xnu-irq-affinity 2>/dev/null || true
    printf '%s\n' "$MASK" > /proc/irq/default_smp_affinity 2>/dev/null || true
    for f in /proc/irq/*/smp_affinity; do
        printf '%s\n' "$MASK" > "$f" 2>/dev/null || true
    done
fi
for (( c = 0; c < CPUS; c++ )); do
    for f in /sys/devices/system/cpu/cpu${c}/cpuidle/state[1-9]*/disable; do
        [ -e "$f" ] && printf '1\n' > "$f" 2>/dev/null || true
    done
done

ID=$(printf '%s' "${BOOT_UUID:-00000000-0000-0000-0000-000000000000}" | sha256sum | tr a-f A-F)
SERIAL="XN${ID:0:10}"
ECID="0x${ID:10:12}"

[ ! -d /sys/module/xnu ] || { rmmod xnu 2>/dev/null || true; }

sync
echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
echo 1 > /proc/sys/vm/compact_memory 2>/dev/null || true

set +e
insmod /opt/xnulinux/xnu-ko/xnu.ko \
    mode=3 cpus="$CPUS" ram_mb="$RAM_MB" image="$IMAGE" \
    ${TRUSTCACHE:+trustcache="$TRUSTCACHE"} \
    disk="$DISK" \
    ${ROOT_UUID:+root_uuid="$ROOT_UUID"} \
    ${BOOT_UUID:+boot_uuid="$BOOT_UUID"} \
    ${BOOT_UUID:+preboot_uuid="$BOOT_UUID"} \
    keystore="$KEYSTORE" \
    fb_width="$FB_W" fb_height="$FB_H" \
    serial="$SERIAL" ecid="$ECID" \
    bootargs="\"$BOOTARGS\"" \
    > /var/tmp/xnu-insmod.log 2>&1
rc=$?
set -e

if [[ -d /sys/module/xnu ]]; then
    rmmod xnu 2>/dev/null || true
fi
for f in /sys/devices/system/cpu/cpu*/cpuidle/state[1-9]*/disable; do
    [ -e "$f" ] && printf '0\n' > "$f" 2>/dev/null || true
done
irqs_back
exit "$rc"
EOF
chmod 755 /opt/xnulinux/vvv-xnu-run.sh

mkdir -p /etc/systemd/network
cat > /etc/systemd/network/10-virtio-net.network <<'EOF'
[Match]
Name=en* eth*

[Network]
DHCP=yes
EOF

mkdir -p /etc/ssh/sshd_config.d /root/.ssh
chmod 700 /root/.ssh
cat > /etc/ssh/sshd_config.d/60-vvv.conf <<'EOF'
PermitRootLogin prohibit-password
PubkeyAuthentication yes
EOF
install -m 600 /work/ssh_pubkey /root/.ssh/authorized_keys
ssh-keygen -A >/dev/null 2>&1 || true

cat > /etc/systemd/system/xnulinux-fki.service <<'EOF'
[Unit]
Description=xnulinux: load fki.ko with carve-out RAM
DefaultDependencies=no
After=local-fs.target
Before=sysinit.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/sbin/insmod /opt/xnulinux/fki-ko/fki.ko carve_base=0x280000000 carve_mb=15360

[Install]
WantedBy=sysinit.target
EOF

cat > /etc/systemd/system/xnudrmd.service <<'EOF'
[Unit]
Description=xnulinux: XnuDrm Venus GPU hostcall daemon
After=xnulinux-fki.service
Wants=xnulinux-fki.service

[Service]
Type=simple
ExecStart=/opt/xnulinux/vvv-host-exec.sh /opt/xnulinux/gpu/xnu-drm/xnudrmd /dev/dri/renderD128
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF

cat > /etc/systemd/system/vvv-xnu-presenter.service <<'EOF'
[Unit]
Description=vvv: present /dev/xnu-fb to virtio-gpu and forward evdev to /dev/xnu-input
After=xnulinux-fki.service systemd-udevd.service
Wants=xnulinux-fki.service

[Service]
Type=simple
ExecStart=/opt/xnulinux/vvv-host-exec.sh /usr/local/bin/vvv-xnu-presenter --fps 60
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF

cat > /etc/systemd/system/xnulinux.service <<'EOF'
[Unit]
Description=xnulinux: hosted XNU / macOS guest
After=xnulinux-fki.service xnudrmd.service network-online.target
Wants=xnulinux-fki.service xnudrmd.service network-online.target

[Service]
Type=simple
ExecStart=/opt/xnulinux/vvv-xnu-run.sh start
ExecStop=/opt/xnulinux/vvv-xnu-run.sh stop
TimeoutStartSec=infinity
TimeoutStopSec=30
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF

systemctl enable \
    systemd-networkd.service \
    systemd-resolved.service \
    serial-getty@ttyS0.service \
    xnulinux-fki.service \
    xnudrmd.service \
    vvv-xnu-presenter.service \
    xnulinux.service
systemctl enable ssh.service || systemctl enable ssh.socket

rm -rf /var/lib/apt/lists/*
STAGE=/tmp/stage
rm -rf "$STAGE"
mkdir -p "$STAGE"
tar --one-file-system \
    --exclude=./proc \
    --exclude=./sys \
    --exclude=./dev \
    --exclude=./run \
    --exclude=./tmp \
    --exclude=./work \
    --exclude=./.dockerenv \
    --exclude=./var/cache/apt/archives \
    -cf - -C / . | tar -xf - -C "$STAGE"

mkdir -p "$STAGE/proc" "$STAGE/sys" "$STAGE/dev" "$STAGE/run" "$STAGE/tmp" "$STAGE/var/tmp" "$STAGE/var/log/xnulinux" "$STAGE/var/lib/xnulinux" "$STAGE/var/cache/apt/archives/partial"
chmod 1777 "$STAGE/tmp" "$STAGE/var/tmp"
rm -f "$STAGE/usr/sbin/policy-rc.d"
rm -f "$STAGE/etc/resolv.conf"
ln -sf /run/systemd/resolve/stub-resolv.conf "$STAGE/etc/resolv.conf"
echo "xnulinux-vvv" > "$STAGE/etc/hostname"
cat > "$STAGE/etc/hosts" <<'EOF'
127.0.0.1 localhost
127.0.1.1 xnulinux-vvv
EOF
printf "" > "$STAGE/etc/machine-id"
cat > "$STAGE/etc/fstab" <<'EOF'
/dev/vda / ext4 defaults,noatime,errors=remount-ro 0 1
EOF

mke2fs -t ext4 -q -F -L vvv-macos-host -d "$STAGE" /work/out/macos-host-arm64.img "$DISK_SIZE"
rm -rf "$STAGE"
CONTAINER_EOF
chmod +x "$WORKDIR/in-container.sh"

echo "Building Ubuntu 24.04 arm64 guest image in $IMAGE via ./tools/podman..."
"$PODMAN" run --rm \
    -v "$WORKDIR:/work" \
    -v "$APT_CACHE:/var/cache/apt/archives" \
    "$IMAGE" bash /work/in-container.sh "$DISK_SIZE"

install -m 0644 "$WORKDIR/out/vmlinuz-ubuntu-arm64.Image" "$OUT_DIR/vmlinuz-ubuntu-arm64.Image"
install -m 0644 "$WORKDIR/out/initrd-ubuntu-arm64.img" "$OUT_DIR/initrd-ubuntu-arm64.img"
install -m 0644 "$WORKDIR/out/macos-host-arm64.img" "$OUT_DIR/macos-host-arm64.img"
if [[ -f "$WORKDIR/out/macos-ssh.key" && ! -f "$SSH_KEY" ]]; then
    install -m 0600 "$WORKDIR/out/macos-ssh.key" "$SSH_KEY"
    install -m 0644 "$WORKDIR/out/macos-ssh.key.pub" "$SSH_KEY.pub"
fi

echo "Built macOS host artifacts in $OUT_DIR:"
ls -lh "$OUT_DIR/vmlinuz-ubuntu-arm64.Image" "$OUT_DIR/initrd-ubuntu-arm64.img" "$OUT_DIR/macos-host-arm64.img"
