#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PASST_REPO="${PASST_REPO:-https://passt.top/passt}"
PASST_COMMIT="${PASST_COMMIT:-a39d958da8eb1ca6b582648f328408623f0a04e4}"

src="$ROOT/.local/src/passt"
mkdir -p "$ROOT/.local/src" "$ROOT/.local/bin"

if [[ ! -e "$src/.git" ]]; then
    git clone --depth 1 "$PASST_REPO" "$src"
fi

if ! git -C "$src" cat-file -e "${PASST_COMMIT}^{commit}" 2>/dev/null; then
    if ! git -C "$src" fetch --depth 1 origin "$PASST_COMMIT" 2>/dev/null; then
        git -C "$src" fetch --depth 50 origin master
    fi
fi

git -C "$src" checkout --force --detach "$PASST_COMMIT"
head_rev="$(git -C "$src" rev-parse HEAD)"
if [[ "$head_rev" != "$PASST_COMMIT" ]]; then
    echo "Expected passt HEAD $PASST_COMMIT, got $head_rev" >&2
    exit 1
fi

patch_dir="$ROOT/patches/passt"
if [[ -d "$patch_dir" ]]; then
    shopt -s nullglob
    for p in "$patch_dir"/*.patch; do
        git -C "$src" apply "$p"
    done
    shopt -u nullglob
fi

make -C "$src" clean
make -C "$src" -j"$(nproc)" passt

install -m 755 "$src/passt" "$ROOT/.local/bin/passt.tmp"
mv -f "$ROOT/.local/bin/passt.tmp" "$ROOT/.local/bin/passt"
ls -la "$ROOT/.local/bin/passt"
