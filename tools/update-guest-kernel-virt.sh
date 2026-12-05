#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GUEST_DIR="$ROOT/.local/guest"
INITRAMFS_DIR="$GUEST_DIR/initramfs"
APK_URL="${1:-https://dl-cdn.alpinelinux.org/alpine/edge/main/aarch64/linux-virt-7.3.7-r2.apk}"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

apk_path="$tmp/linux-virt.apk"
echo "Downloading $APK_URL ..."
curl -fsSL "$APK_URL" -o "$apk_path"

mkdir -p "$tmp/pkg"
# Suppress benign APK-TOOLS extended PAX header warnings on GNU tar.
tar -xzf "$apk_path" -C "$tmp/pkg" 2>/dev/null

vmlinuz="$tmp/pkg/boot/vmlinuz-virt"
[[ -f "$vmlinuz" ]] || { echo "Missing boot/vmlinuz-virt in $APK_URL" >&2; exit 1; }

kver=$(basename "$(find "$tmp/pkg/lib/modules" -mindepth 1 -maxdepth 1 -type d | head -n 1)")
[[ -n "$kver" ]] || { echo "Missing lib/modules/<ver> in $APK_URL" >&2; exit 1; }
mod_src="$tmp/pkg/lib/modules/$kver"

for mod in \
    kernel/drivers/virtio/virtio_rtc.ko.gz \
    kernel/drivers/ptp/ptp.ko.gz \
    kernel/drivers/gpu/drm/virtio/virtio-gpu.ko.gz \
    kernel/sound/virtio/virtio_snd.ko.gz \
    kernel/drivers/net/virtio_net.ko.gz \
    kernel/drivers/block/virtio_blk.ko.gz \
    kernel/fs/ext4/ext4.ko.gz \
    modules.dep
do
    [[ -f "$mod_src/$mod" ]] || { echo "Expected $mod in $mod_src" >&2; exit 1; }
done

img_out="$tmp/vmlinux-virt.Image"
python3 - "$vmlinuz" "$img_out" <<'PY'
import gzip, io, lzma, shutil, struct, subprocess, sys

src, dst = sys.argv[1], sys.argv[2]
with open(src, "rb") as f:
    data = f.read()

if data[0x38:0x3c] == b"ARMd":
    image = data
elif data[4:8] == b"zimg":
    payload_off, payload_size = struct.unpack_from("<II", data, 8)
    comp = data[24:28].rstrip(b"\x00").decode("ascii", errors="replace")
    payload = data[payload_off : payload_off + payload_size]
    if comp == "gzip":
        image = gzip.decompress(payload)
    elif comp == "zstd":
        res = subprocess.run(["zstd", "-dc"], input=payload, capture_output=True)
        if res.returncode != 0 or not res.stdout:
            raise SystemExit(f"zstd -dc failed ({res.returncode}): {res.stderr.decode()}")
        image = res.stdout
    elif comp in ("lzma", "xz"):
        image = lzma.decompress(payload)
    else:
        raise SystemExit(f"Unsupported EFI zboot compression: {comp!r}")
else:
    raise SystemExit("Unrecognized vmlinuz-virt format (neither ARM64 Image nor EFI zimg)")

if image[0x38:0x3c] != b"ARMd":
    raise SystemExit("Decompressed payload does not contain ARM64 Image magic")

with open(dst, "wb") as f:
    f.write(image)
print(f"Unpacked {comp if data[4:8] == b'zimg' else 'raw'} ARM64 Image ({len(image)} bytes)")
PY

file_desc=$(file "$img_out")
echo "Verified kernel: $file_desc"

if [[ -f "$GUEST_DIR/vmlinux-virt.elf" && ! -f "$GUEST_DIR/vmlinux-virt-6.12.117.elf.bak" ]]; then
    cp -a "$GUEST_DIR/vmlinux-virt.elf" "$GUEST_DIR/vmlinux-virt-6.12.117.elf.bak"
fi
if [[ -f "$GUEST_DIR/initramfs-arm64.img" && ! -f "$GUEST_DIR/initramfs-arm64.img.bak" ]]; then
    cp -a "$GUEST_DIR/initramfs-arm64.img" "$GUEST_DIR/initramfs-arm64.img.bak"
fi

rm -rf "$INITRAMFS_DIR/lib/modules/6.12.117-0-virt" "$INITRAMFS_DIR/lib/modules/$kver"
mkdir -p "$INITRAMFS_DIR/lib/modules"
cp -a "$mod_src" "$INITRAMFS_DIR/lib/modules/$kver"

initrd_new="$tmp/initramfs-arm64.img"
(
    cd "$INITRAMFS_DIR"
    find . -print0 | LC_ALL=C sort -z | cpio --null --quiet -o -H newc | gzip -9 > "$initrd_new"
)

install -m 644 "$img_out" "$GUEST_DIR/vmlinux-virt.elf"
install -m 644 "$initrd_new" "$GUEST_DIR/initramfs-arm64.img"

echo "Installed kernel ($kver) -> $GUEST_DIR/vmlinux-virt.elf"
echo "Rebuilt initramfs -> $GUEST_DIR/initramfs-arm64.img ($(stat -c%s "$GUEST_DIR/initramfs-arm64.img") bytes)"
ls -la "$INITRAMFS_DIR/lib/modules/"
