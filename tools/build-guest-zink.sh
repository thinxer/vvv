#!/usr/bin/env bash
# Reproducibly build the patched guest Mesa Zink driver library
# (libgallium-26.1.6-1~bpo13+1.so) for Debian 13 (trixie-backports) in Podman.
#
# Fetches/verifies the pinned Debian source package tarballs, applies Debian's
# quilt series and patches/mesa/zink-26.1.6-bpo13/series, sets VERSION to match
# the distro SONAME, and compiles libgallium inside docker.io/library/debian:trixie-slim.
#
# Usage:
#   tools/build-guest-zink.sh [--out PATH] [--image IMAGE] [--check-patches] [--keep-unstripped PATH]

set -euo pipefail

MESA_UPSTREAM_VERSION="26.1.6"
MESA_DEB_VERSION="26.1.6-1~bpo13+1"
ORIG_SHA256="5296b88a0f1e012e2cb9ada150a2bbadf728ca81e5a4fb2ab43c83a4d2158606"
DEBIAN_SHA256="6755cfa7c03f7589826f60f8ac323c10f1799412ae214dbea76a549ecca69ce4"

DEB_POOL_URL="https://deb.debian.org/debian/pool/main/m/mesa"
ORIG_FILENAME="mesa_${MESA_UPSTREAM_VERSION}.orig.tar.xz"
DEBIAN_FILENAME="mesa_${MESA_DEB_VERSION}.debian.tar.xz"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${ROOT}/.local/guest/libgallium-${MESA_DEB_VERSION}.so"
IMAGE="docker.io/library/debian:trixie-slim"
CHECK_PATCHES=0
KEEP_UNSTRIPPED=""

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
        --keep-unstripped)
            KEEP_UNSTRIPPED="$2"
            shift 2
            ;;
        -h|--help)
            sed -n '2,12p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

SRC_DIR="${ROOT}/.local/src"
LEGACY_DIR="${ROOT}/.local/build/mesa-bpo13"
ORIG_TARBALL="${SRC_DIR}/${ORIG_FILENAME}"
DEBIAN_TARBALL="${SRC_DIR}/${DEBIAN_FILENAME}"
PATCH_DIR="${ROOT}/patches/mesa/zink-26.1.6-bpo13"
SERIES_FILE="${PATCH_DIR}/series"
TARGET_SO="src/gallium/targets/dri/libgallium-${MESA_DEB_VERSION}.so"

fetch_verified_tarball() {
    local filename="$1" dst="$2" expected_sha="$3"
    local url="${DEB_POOL_URL}/${filename}"
    local legacy="${LEGACY_DIR}/${filename}"

    if [[ ! -f "$dst" ]]; then
        if [[ -f "$legacy" ]]; then
            echo "Reusing cached ${legacy} -> ${dst}"
            cp -p "$legacy" "${dst}.tmp"
            mv "${dst}.tmp" "$dst"
        else
            echo "Downloading ${url}..."
            curl -fsSL -o "${dst}.tmp" "$url"
            mv "${dst}.tmp" "$dst"
        fi
    fi

    echo "${expected_sha}  ${dst}" | sha256sum -c -
}

apply_series() {
    local src="$1" base_dir="$2" series_file="$3"
    while IFS= read -r rel || [[ -n "$rel" ]]; do
        rel="${rel%%#*}"
        rel="${rel#"${rel%%[![:space:]]*}"}"
        rel="${rel%"${rel##*[![:space:]]}"}"
        [[ -z "$rel" ]] && continue
        echo "Applying ${base_dir}/${rel}..."
        patch -d "$src" -p1 --no-backup-if-mismatch --fuzz=0 < "${base_dir}/${rel}"
    done < "$series_file"
}

mkdir -p "$SRC_DIR" "$(dirname "$OUT")"
fetch_verified_tarball "$ORIG_FILENAME" "$ORIG_TARBALL" "$ORIG_SHA256"
fetch_verified_tarball "$DEBIAN_FILENAME" "$DEBIAN_TARBALL" "$DEBIAN_SHA256"

mkdir -p "${ROOT}/.local/build"
WORKDIR="$(mktemp -d "${ROOT}/.local/build/guest-zink.XXXXXX")"
trap 'rm -rf "$WORKDIR"' EXIT

echo "Extracting ${ORIG_FILENAME}..."
tar -xf "$ORIG_TARBALL" -C "$WORKDIR"
SRC="${WORKDIR}/mesa-${MESA_UPSTREAM_VERSION}"

echo "Extracting ${DEBIAN_FILENAME}..."
tar -xf "$DEBIAN_TARBALL" -C "$SRC"

if [[ -f "${SRC}/debian/patches/series" ]]; then
    apply_series "$SRC" "${SRC}/debian/patches" "${SRC}/debian/patches/series"
fi
apply_series "$SRC" "$PATCH_DIR" "$SERIES_FILE"

printf '%s\n' "$MESA_DEB_VERSION" > "${SRC}/VERSION"

if [[ "$CHECK_PATCHES" -eq 1 ]]; then
    echo "All Debian and Zink patches applied cleanly (--fuzz=0)."
    exit 0
fi

mkdir -p "${WORKDIR}/out"

echo "Building libgallium-${MESA_DEB_VERSION}.so in ${IMAGE}..."
podman run --rm \
    -v "${SRC}:/src/mesa:ro" \
    -v "${WORKDIR}/out:/out" \
    -e "TARGET_SO=${TARGET_SO}" \
    -e "MESA_DEB_VERSION=${MESA_DEB_VERSION}" \
    "$IMAGE" bash -euo pipefail -c '
        export DEBIAN_FRONTEND=noninteractive
        cat > /etc/apt/sources.list.d/trixie-backports.list <<EOF
deb http://deb.debian.org/debian trixie-backports main
EOF
        apt-get update -qq
        apt-get install -y -qq --no-install-recommends \
            build-essential meson ninja-build pkg-config \
            python3 python3-mako python3-yaml python3-pycparser python3-setuptools \
            bison flex glslang-tools \
            llvm-19-dev spirv-tools libelf-dev libdrm-dev libexpat1-dev zlib1g-dev libzstd-dev \
            libsensors-dev libva-dev libvulkan-dev libglvnd-core-dev \
            libwayland-dev wayland-protocols libwayland-egl-backend-dev \
            libx11-dev libx11-xcb-dev libxcb-dri2-0-dev libxcb-dri3-dev libxcb-glx0-dev \
            libxcb-present-dev libxcb-randr0-dev libxcb-shm0-dev libxcb-sync-dev \
            libxext-dev libxrandr-dev libxshmfence-dev libxxf86vm-dev x11proto-dev

        export PATH="/usr/lib/llvm-19/bin:${PATH}"
        meson setup /tmp/obj /src/mesa \
            --buildtype=plain \
            --prefix=/usr \
            --libdir=lib/aarch64-linux-gnu \
            -Dc_args="-g -O2 -ffile-prefix-map=/src/mesa=. -Wall" \
            -Dcpp_args="-g -O2 -ffile-prefix-map=/src/mesa=. -Wall" \
            -Ddri-drivers-path=/usr/lib/aarch64-linux-gnu/dri \
            -Dplatforms=x11,wayland \
            -Dgallium-drivers=zink,llvmpipe,softpipe,virgl \
            -Dvulkan-drivers= \
            -Dvulkan-layers= \
            -Dglvnd=enabled \
            -Dgbm=enabled \
            -Dglx-direct=true \
            -Dgles1=disabled \
            -Dgles2=enabled \
            -Dgallium-extra-hud=true \
            -Dlmsensors=enabled \
            -Dgallium-va=enabled \
            -Dvideo-codecs=all \
            -Dllvm=enabled \
            -Dgallium-rusticl=false \
            -Dteflon=false \
            -Dvalgrind=disabled \
            -Dlibunwind=disabled \
            -Db_ndebug=true \
            -Dbuild-tests=false

        ninja -C /tmp/obj -j"$(nproc)" "$TARGET_SO"
        cp "/tmp/obj/${TARGET_SO}" "/out/libgallium-${MESA_DEB_VERSION}.unstripped.so"
        strip --strip-unneeded "/tmp/obj/${TARGET_SO}" -o "/out/libgallium-${MESA_DEB_VERSION}.so"
    '

install -m 0755 "${WORKDIR}/out/libgallium-${MESA_DEB_VERSION}.so" "$OUT"
if [[ -n "$KEEP_UNSTRIPPED" ]]; then
    mkdir -p "$(dirname "$KEEP_UNSTRIPPED")"
    install -m 0755 "${WORKDIR}/out/libgallium-${MESA_DEB_VERSION}.unstripped.so" "$KEEP_UNSTRIPPED"
fi

echo "Built ${OUT}:"
ls -lh "$OUT"
sha256sum "$OUT"
readelf -d "$OUT" | grep -E 'SONAME|NEEDED'
