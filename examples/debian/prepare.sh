# Sourced by guest/start-session.sh under the per-session guest lock.
if [[ ! -e "$state/debian.img" ]]; then
    staging=$(mktemp "$state/debian.img.XXXXXX")
    trap 'rm -f "$staging"' EXIT
    cp --reflink=auto --sparse=always guest/debian-gnome-arm64.img "$staging"
    mv "$staging" "$state/debian.img"
    trap - EXIT
fi
# Append a small initramfs archive so existing guest disks also receive the GNOME helpers.
export CROSVM_INITRD="$state/debian-initramfs.img"
(
    staging=$(mktemp -d "$state/initrd.XXXXXX")
    trap 'rm -rf "$staging"' EXIT
    cp examples/debian/initramfs-init "$staging/init"
    chmod 755 "$staging/init"
    cp examples/debian/vvv-output-scale{,.desktop} "$staging/"
    cp examples/debian/vvv-powerkey.conf "$staging/"
    cp examples/debian/50-vvv-powerkey.rules "$staging/"
    cp examples/debian/99-vvv-virtio-rtc.rules "$staging/"
    cp examples/debian/vvv-virtio-rtc.conf "$staging/"
    cp --reflink=auto guest/initramfs-arm64.img "$staging/image"
    cd "$staging"
    truncate -s %4 image
    printf '%s\n' init vvv-output-scale vvv-output-scale.desktop vvv-powerkey.conf 50-vvv-powerkey.rules 99-vvv-virtio-rtc.rules vvv-virtio-rtc.conf | cpio --quiet -o -H newc >> image
    mv image "$CROSVM_INITRD"
)
export CROSVM_DISK="$state/debian.img"
