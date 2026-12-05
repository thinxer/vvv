#!/usr/bin/env bash
# Reproducibly build the patched guest Mesa Venus Vulkan ICD (libvulkan_virtio.so)
# with Vulkan Video decode (VK_VVV_venus_video_decode) in a Podman container.
#
# Uses the pinned Mesa tarball, generates vn_protocol_driver_video{,_structs}.h
# directly from crates/venus-renderer/gen/gen_venus.py so host and guest wire
# layouts stay 100% in sync, applies patches/mesa/venus-26.2.7/series,
# and builds only the standalone virtio Vulkan ICD (zero coupling to distro libgallium).
#
# Usage:
#   tools/build-guest-venus-icd.sh [--out PATH] [--image IMAGE] [--check-patches]

set -euo pipefail

MESA_VERSION="26.2.7"
MESA_SHA256="04294f75d22e9f61cd1e050206bc48b3d39366e788f1803a3368e3d5a872ce18"
MESA_URL="https://archive.mesa3d.org/mesa-${MESA_VERSION}.tar.xz"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${ROOT}/.local/guest/libvulkan_virtio-debian13.so"
IMAGE="docker.io/library/debian:trixie-slim"
CHECK_PATCHES=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out)
            OUT="$2"
            shift 2
            ;;
        --image)
            IMAGE="$2"
            shift 2
            ;;
        --check-patches)
            CHECK_PATCHES=1
            shift
            ;;
        -h|--help)
            sed -n '2,15p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

TARBALL="${ROOT}/.local/src/mesa-${MESA_VERSION}.tar.xz"
PATCH_DIR="${ROOT}/patches/mesa/venus-26.2.7"
SERIES_FILE="${PATCH_DIR}/series"
GEN="${ROOT}/crates/venus-renderer/gen/gen_venus.py"

mkdir -p "$(dirname "$TARBALL")" "$(dirname "$OUT")"

if [[ ! -f "$TARBALL" ]]; then
    echo "Downloading ${MESA_URL}..."
    curl -fsSL -o "${TARBALL}.tmp" "$MESA_URL"
    mv "${TARBALL}.tmp" "$TARBALL"
fi

echo "${MESA_SHA256}  ${TARBALL}" | sha256sum -c -

WORKDIR="$(mktemp -d "${ROOT}/.local/build/guest-venus-icd.XXXXXX")"
trap 'rm -rf "$WORKDIR"' EXIT

echo "Extracting mesa-${MESA_VERSION}..."
tar -xf "$TARBALL" -C "$WORKDIR"
SRC="${WORKDIR}/mesa-${MESA_VERSION}"

echo "Generating Venus video protocol headers via gen_venus.py..."
python3 "$GEN" --emit-mesa-video-dir "${SRC}/src/virtio/venus-protocol"

while IFS= read -r rel || [[ -n "$rel" ]]; do
    rel="${rel%%#*}"
    rel="${rel#"${rel%%[![:space:]]*}"}"
    rel="${rel%"${rel##*[![:space:]]}"}"
    [[ -z "$rel" ]] && continue
    echo "Applying ${PATCH_DIR}/${rel}..."
    patch -d "$SRC" -p1 --no-backup-if-mismatch --fuzz=0 < "${PATCH_DIR}/${rel}"
done < "$SERIES_FILE"

if [[ "$CHECK_PATCHES" -eq 1 ]]; then
    echo "All Venus patches applied cleanly (--fuzz=0)."
    exit 0
fi

mkdir -p "${WORKDIR}/out"

echo "Building libvulkan_virtio.so in ${IMAGE}..."
podman run --rm \
    -v "${SRC}:/src/mesa:ro" \
    -v "${WORKDIR}/out:/out" \
    "$IMAGE" bash -euo pipefail -c '
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        apt-get install -y -qq --no-install-recommends \
            build-essential meson ninja-build pkg-config python3-mako python3-yaml \
            bison flex glslang-tools \
            libdrm-dev libexpat1-dev zlib1g-dev libzstd-dev \
            libwayland-dev wayland-protocols libwayland-egl-backend-dev \
            libx11-dev libx11-xcb-dev libxcb-dri3-dev libxcb-present-dev \
            libxcb-randr0-dev libxcb-shm0-dev libxcb-sync-dev libxcb-xfixes0-dev \
            libxcb-keysyms1-dev libxshmfence-dev libxrandr-dev \
            libdisplay-info-dev libudev-dev
        meson setup /tmp/obj /src/mesa \
            --buildtype=release \
            --prefix=/usr \
            --libdir=lib/aarch64-linux-gnu \
            -Dplatforms=x11,wayland \
            -Dvulkan-drivers=virtio \
            -Dgallium-drivers= \
            -Dglx=disabled \
            -Degl=disabled \
            -Dgles1=disabled \
            -Dgles2=disabled \
            -Dopengl=false \
            -Dllvm=disabled \
            -Dvalgrind=disabled \
            -Dlibunwind=disabled \
            -Dlmsensors=disabled \
            -Dzstd=enabled \
            -Dbuild-tests=false
        ninja -C /tmp/obj -j"$(nproc)" src/virtio/vulkan/libvulkan_virtio.so
        strip --strip-unneeded /tmp/obj/src/virtio/vulkan/libvulkan_virtio.so -o /out/libvulkan_virtio.so
    '

install -m 0644 "${WORKDIR}/out/libvulkan_virtio.so" "$OUT"
echo "Built ${OUT}:"
ls -lh "$OUT"
sha256sum "$OUT"
strings "$OUT" | grep -E '^VK_(VVV_venus_video_decode|KHR_video_decode_)' | sort -u
