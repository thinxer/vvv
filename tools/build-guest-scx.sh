#!/usr/bin/env bash
# Reproducibly build sched-ext's scx_lavd (v1.1.5) for the Debian 13 arm64 guest
# inside docker.io/library/rust:1.100.0-trixie.
#
# Usage:
#   tools/build-guest-scx.sh [--out PATH] [--image IMAGE]

set -euo pipefail

SCX_VERSION="v1.1.5"
TARBALL_NAME="scx-${SCX_VERSION}.tar.gz"
TARBALL_URL="https://github.com/sched-ext/scx/archive/refs/tags/${SCX_VERSION}.tar.gz"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC_DIR="${ROOT}/.local/src"
CARGO_CACHE="${ROOT}/.local/build/scx-cargo-home"
OUT="${ROOT}/.local/guest/scx_lavd"
IMAGE="docker.io/library/rust:1.100.0-trixie"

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
        -h|--help)
            sed -n '2,7p' "$0"
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

mkdir -p "$SRC_DIR" "$CARGO_CACHE" "$(dirname "$OUT")" "${ROOT}/.local/build"
TARBALL="${SRC_DIR}/${TARBALL_NAME}"
if [[ ! -f "$TARBALL" ]]; then
    echo "Downloading ${TARBALL_URL}..."
    curl -fsSL -o "${TARBALL}.tmp" "$TARBALL_URL"
    mv "${TARBALL}.tmp" "$TARBALL"
fi

WORKDIR="$(mktemp -d "${ROOT}/.local/build/guest-scx.XXXXXX")"
trap 'rm -rf "$WORKDIR"' EXIT

echo "Extracting ${TARBALL_NAME}..."
tar -xzf "$TARBALL" -C "$WORKDIR"
SRC="${WORKDIR}/scx-${SCX_VERSION#v}"
mkdir -p "${WORKDIR}/out"

echo "Building scx_lavd (${SCX_VERSION}) in ${IMAGE}..."
podman run --rm \
    -v "${SRC}:/src/scx" \
    -v "${CARGO_CACHE}:/usr/local/cargo/registry" \
    -v "${WORKDIR}/out:/out" \
    "$IMAGE" bash -euo pipefail -c '
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        apt-get install -y -qq --no-install-recommends \
            clang llvm libclang-dev libelf-dev zlib1g-dev libzstd-dev pkg-config
        cd /src/scx
        cargo build --release -p scx_lavd
        strip --strip-unneeded /src/scx/target/release/scx_lavd -o /out/scx_lavd
    '

install -m 0755 "${WORKDIR}/out/scx_lavd" "$OUT"
echo "Built ${OUT}:"
ls -lh "$OUT"
sha256sum "$OUT"
file "$OUT"
readelf -d "$OUT" | grep -E 'NEEDED|RPATH|RUNPATH' || true
