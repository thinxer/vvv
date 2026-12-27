#!/usr/bin/env bash
# Reproducibly build the custom aarch64 guest kernel (7.3.7-vvv-virt) in Podman
# with CONFIG_HZ=100, RCU_NOCB_CPU_DEFAULT_ALL, RCU_LAZY, and SCHED_CLASS_EXT,
# then install the kernel Image and modules into .local/guest/initramfs-arm64.img.
#
# Usage:
#   tools/build-guest-kernel.sh [--install | --no-install] [--image IMAGE]

set -euo pipefail

KERNEL_VERSION="7.3.7"
KERNEL_LOCALVERSION="-vvv-virt"
KERNEL_RELEASE="${KERNEL_VERSION}${KERNEL_LOCALVERSION}"
TARBALL_NAME="linux-${KERNEL_VERSION}.tar.xz"
TARBALL_URL="https://cdn.kernel.org/pub/linux/kernel/v${KERNEL_VERSION%%.*}.x/${TARBALL_NAME}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC_DIR="${ROOT}/.local/src"
GUEST_DIR="${ROOT}/.local/guest"
PATCH_DIR="${ROOT}/patches/kernel/${KERNEL_VERSION}"
BASE_CONFIG="${PATCH_DIR}/virt.aarch64.config"
FRAGMENT="${PATCH_DIR}/vvv-virt.fragment"
BTF_PATCH="${PATCH_DIR}/0001-resolve_btfids-preserve-tag-and-parameter-names.patch"
COLOR_PATCH="${PATCH_DIR}/0002-virtio-gpu-color-scanout.patch"
IMAGE="docker.io/library/debian:trixie-slim"
INSTALL=1

while [[ $# -gt 0 ]]; do
    case "$1" in
        --install)
            INSTALL=1
            shift
            ;;
        --no-install)
            INSTALL=0
            shift
            ;;
        --image)
            IMAGE="$2"
            shift 2
            ;;
        -h|--help)
            sed -n '2,9p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

for f in "$BASE_CONFIG" "$FRAGMENT" "$BTF_PATCH" "$COLOR_PATCH"; do
    [[ -f "$f" ]] || { echo "Missing required input file: $f" >&2; exit 1; }
done

mkdir -p "$SRC_DIR" "${ROOT}/.local/build" "$GUEST_DIR"
TARBALL="${SRC_DIR}/${TARBALL_NAME}"
if [[ ! -f "$TARBALL" ]]; then
    echo "Downloading ${TARBALL_URL}..."
    curl -fsSL -o "${TARBALL}.tmp" "$TARBALL_URL"
    mv "${TARBALL}.tmp" "$TARBALL"
fi

WORKDIR="$(mktemp -d "${ROOT}/.local/build/guest-kernel.XXXXXX")"
trap 'rm -rf "$WORKDIR"' EXIT

echo "Extracting ${TARBALL_NAME}..."
tar -xf "$TARBALL" -C "$WORKDIR"
SRC="${WORKDIR}/linux-${KERNEL_VERSION}"

echo "Applying ${BTF_PATCH}..."
patch -d "$SRC" -p1 --no-backup-if-mismatch --fuzz=0 < "$BTF_PATCH"
echo "Applying ${COLOR_PATCH}..."
patch -d "$SRC" -p1 --no-backup-if-mismatch --fuzz=0 < "$COLOR_PATCH"

mkdir -p "${WORKDIR}/patches" "${WORKDIR}/out"
cp "$BASE_CONFIG" "${WORKDIR}/patches/virt.aarch64.config"
cp "$FRAGMENT" "${WORKDIR}/patches/vvv-virt.fragment"

echo "Building Linux ${KERNEL_RELEASE} in ${IMAGE}..."
podman run --rm \
    -v "${SRC}:/src/linux" \
    -v "${WORKDIR}/patches:/patches:ro" \
    -v "${WORKDIR}/out:/out" \
    -e "KERNEL_RELEASE=${KERNEL_RELEASE}" \
    "$IMAGE" bash -euo pipefail -c '
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        apt-get install -y -qq --no-install-recommends \
            build-essential bc bison flex openssl libssl-dev libelf-dev libdw-dev \
            zlib1g-dev dwarves zstd kmod gzip cpio python3

        mkdir -p /tmp/obj
        cp /patches/virt.aarch64.config /tmp/obj/.config
        ARCH=arm64 /src/linux/scripts/kconfig/merge_config.sh \
            -O /tmp/obj -m /tmp/obj/.config /patches/vvv-virt.fragment
        make -C /src/linux O=/tmp/obj ARCH=arm64 olddefconfig

        assert_cfg() {
            local line="$1"
            if ! grep -qxF "$line" /tmp/obj/.config; then
                echo "Kconfig assertion failed: missing line: $line" >&2
                grep -E "$(echo "$line" | sed -E "s/^# (CONFIG_[^ ]+).*/\1/; s/=.*//")" /tmp/obj/.config >&2 || true
                exit 1
            fi
        }

        assert_cfg "CONFIG_LOCALVERSION=\"-vvv-virt\""
        assert_cfg "CONFIG_HZ_100=y"
        assert_cfg "CONFIG_HZ=100"
        assert_cfg "CONFIG_SCHED_CLASS_EXT=y"
        assert_cfg "CONFIG_FUNCTION_TRACER=y"
        assert_cfg "CONFIG_DYNAMIC_FTRACE=y"
        assert_cfg "CONFIG_PARAVIRT=y"
        assert_cfg "CONFIG_PARAVIRT_TIME_ACCOUNTING=y"
        assert_cfg "CONFIG_BPF_SYSCALL=y"
        assert_cfg "CONFIG_BPF_JIT=y"
        assert_cfg "CONFIG_BPF_JIT_ALWAYS_ON=y"
        assert_cfg "CONFIG_DEBUG_INFO_BTF=y"
        assert_cfg "CONFIG_IKCONFIG=y"
        assert_cfg "CONFIG_IKCONFIG_PROC=y"
        assert_cfg "CONFIG_RCU_NOCB_CPU=y"
        assert_cfg "CONFIG_RCU_NOCB_CPU_DEFAULT_ALL=y"
        assert_cfg "CONFIG_RCU_LAZY=y"
        assert_cfg "# CONFIG_RCU_LAZY_DEFAULT_OFF is not set"
        assert_cfg "# CONFIG_MODULE_COMPRESS is not set"
        assert_cfg "CONFIG_VIRTIO_RTC=m"
        assert_cfg "CONFIG_DRM_VIRTIO_GPU=m"
        assert_cfg "CONFIG_SND_VIRTIO=m"
        assert_cfg "CONFIG_VIRTIO_NET=m"
        assert_cfg "CONFIG_VIRTIO_BLK=m"
        assert_cfg "CONFIG_EXT4_FS=m"
        echo "All pre-compile Kconfig assertions passed."

        make -C /src/linux O=/tmp/obj ARCH=arm64 -j"$(nproc)" Image modules
        rm -rf /out/modroot
        mkdir -p /out/modroot
        make -C /src/linux O=/tmp/obj ARCH=arm64 \
            INSTALL_MOD_PATH=/out/modroot INSTALL_MOD_STRIP=1 modules_install

        mod_dir="/out/modroot/lib/modules/${KERNEL_RELEASE}"
        [[ -d "$mod_dir" ]] || { echo "Missing module dir $mod_dir" >&2; exit 1; }
        rm -f "${mod_dir}/build" "${mod_dir}/source"
        depmod -b /out/modroot "$KERNEL_RELEASE"

        cp /tmp/obj/arch/arm64/boot/Image /out/vmlinux-virt.Image
        cp /tmp/obj/.config "/out/config-${KERNEL_RELEASE}"
    '

MOD_SRC="${WORKDIR}/out/modroot/lib/modules/${KERNEL_RELEASE}"
for rel in \
    kernel/drivers/virtio/virtio_rtc.ko \
    kernel/drivers/ptp/ptp.ko \
    kernel/drivers/gpu/drm/virtio/virtio-gpu.ko \
    kernel/sound/virtio/virtio_snd.ko \
    kernel/drivers/net/virtio_net.ko \
    kernel/drivers/block/virtio_blk.ko \
    kernel/drivers/input/evdev.ko \
    kernel/drivers/virtio/virtio_input.ko \
    kernel/net/packet/af_packet.ko \
    kernel/fs/fuse/fuse.ko \
    kernel/fs/overlayfs/overlay.ko \
    kernel/fs/ext4/ext4.ko \
    modules.dep
do
    [[ -f "${MOD_SRC}/${rel}" ]] || { echo "Expected ${rel} in ${MOD_SRC}" >&2; exit 1; }
done
grep -q "virtio-gpu.ko" "${MOD_SRC}/modules.dep" || { echo "virtio-gpu.ko missing from modules.dep" >&2; exit 1; }
grep -q "crc32c" "${MOD_SRC}/modules.alias" || { echo "crc32c missing from modules.alias" >&2; exit 1; }
file "${WORKDIR}/out/vmlinux-virt.Image"

cp "${WORKDIR}/out/vmlinux-virt.Image" "${GUEST_DIR}/vmlinux-${KERNEL_RELEASE}.Image"
cp "${WORKDIR}/out/config-${KERNEL_RELEASE}" "${GUEST_DIR}/config-${KERNEL_RELEASE}"

if [[ "$INSTALL" -eq 1 ]]; then
    INITRAMFS_DIR="${GUEST_DIR}/initramfs"
    [[ -d "$INITRAMFS_DIR" ]] || { echo "Missing ${INITRAMFS_DIR}" >&2; exit 1; }

    if [[ -f "${GUEST_DIR}/vmlinux-virt.elf" && ! -f "${GUEST_DIR}/vmlinux-virt-7.3.7-alpine.elf.bak" ]]; then
        cp -a "${GUEST_DIR}/vmlinux-virt.elf" "${GUEST_DIR}/vmlinux-virt-7.3.7-alpine.elf.bak"
    fi
    if [[ -f "${GUEST_DIR}/initramfs-arm64.img" && ! -f "${GUEST_DIR}/initramfs-arm64-7.3.7-alpine.img.bak" ]]; then
        cp -a "${GUEST_DIR}/initramfs-arm64.img" "${GUEST_DIR}/initramfs-arm64-7.3.7-alpine.img.bak"
    fi

    # Replace any existing *-virt module dir while keeping non-virt (e.g. 7.3.4-0-stable) intact.
    mkdir -p "${INITRAMFS_DIR}/lib/modules"
    shopt -s nullglob
    for old in "${INITRAMFS_DIR}"/lib/modules/*-virt; do
        rm -rf "$old"
    done
    shopt -u nullglob
    cp -a "$MOD_SRC" "${INITRAMFS_DIR}/lib/modules/${KERNEL_RELEASE}"

    initrd_new="${WORKDIR}/initramfs-arm64.img"
    (
        cd "$INITRAMFS_DIR"
        find . -print0 | LC_ALL=C sort -z | cpio --null --quiet -o -H newc | gzip -9 > "$initrd_new"
    )

    install -m 644 "${WORKDIR}/out/vmlinux-virt.Image" "${GUEST_DIR}/vmlinux-virt.elf"
    install -m 644 "$initrd_new" "${GUEST_DIR}/initramfs-arm64.img"

    echo "Installed kernel (${KERNEL_RELEASE}):"
    ls -lh "${GUEST_DIR}/vmlinux-virt.elf" "${GUEST_DIR}/initramfs-arm64.img"
    sha256sum "${GUEST_DIR}/vmlinux-virt.elf" "${GUEST_DIR}/initramfs-arm64.img"
    ls -la "${INITRAMFS_DIR}/lib/modules/"
else
    echo "Built (not installed): ${GUEST_DIR}/vmlinux-${KERNEL_RELEASE}.Image"
fi
