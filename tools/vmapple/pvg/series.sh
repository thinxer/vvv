# Shared by rt and conformance. The worker replay must use exactly the
# production runtime, including the allocation tracking source.
patches="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/experiments"
shared=(
    "$patches/constant-tables.patch"
    "$patches/alpha-blit.patch"
)
worker=(
    "${shared[@]}"
    "$patches/texture-pages.patch"
    "$patches/host-sampling.patch"
    "$patches/early-restore.patch"
    "$patches/gpu-progress.patch"
    "$patches/renderer-memory.patch"
    "$patches/inline-submit.patch"
    "$patches/ordered-color.patch"
    "$patches/private-idle.patch"
    "$patches/heap-linear.patch"
)

series_key() {
    cat "${changes[@]}" "${extra[@]}" | sha256sum
}

apply_series() {
    local dest=$1 change
    for change in "${changes[@]}"; do
        patch -d "$dest" --batch --fuzz=0 --no-backup-if-mismatch -p1 < "$change"
    done
    if (( ${#extra[@]} )); then
        cp "${extra[@]}" "$dest/crates/metal2vulkan-runtime/src/"
    fi
}
