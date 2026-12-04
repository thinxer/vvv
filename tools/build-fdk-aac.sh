#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="2.0.3"
ARCHIVE="fdk-aac-${VERSION}.tar.gz"
URL="https://github.com/mstorsjo/fdk-aac/archive/refs/tags/v${VERSION}.tar.gz"

mkdir -p "$ROOT/.local/src" "$ROOT/.local/lib"
tarball="$ROOT/.local/src/$ARCHIVE"
if [[ ! -s "$tarball" ]]; then
    tmp="${tarball}.tmp"
    curl -fsSL "$URL" -o "$tmp"
    mv "$tmp" "$tarball"
fi

image="localhost/vvv-streamer-build:ubuntu24.04"
if ! "$ROOT/tools/podman" image exists "$image" 2>/dev/null; then
    image="docker.io/library/ubuntu:24.04"
fi

"$ROOT/tools/podman" run --rm \
    -v "$ROOT/.local/src:/src:ro" \
    -v "$ROOT/.local/lib:/out" \
    "$image" \
    bash -euo pipefail -c '
        work=$(mktemp -d)
        trap "rm -rf \"$work\"" EXIT
        tar -xzf "/src/'"$ARCHIVE"'" -C "$work"
        cmake -S "$work/fdk-aac-'"$VERSION"'" -B "$work/build" \
            -DCMAKE_BUILD_TYPE=Release \
            -DBUILD_SHARED_LIBS=ON
        cmake --build "$work/build" -j"$(nproc)"
        install -m 755 "$work/build/libfdk-aac.so.2.0.3" /out/libfdk-aac.so.2.0.3
        ln -sfn libfdk-aac.so.2.0.3 /out/libfdk-aac.so.2
        ln -sfn libfdk-aac.so.2 /out/libfdk-aac.so
    '
ls -la "$ROOT/.local/lib/libfdk-aac"*
