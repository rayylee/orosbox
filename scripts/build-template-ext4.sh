#!/usr/bin/env bash
set -euo pipefail

# Builds templates/<id>/rootfs.ext4 from templates/<id>/rootfs plus the envd
# binary. Firecracker boots this image as the root device; every sandbox gets
# a qcow2 overlay on top of it, so the template itself is never written to.
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

TEMPLATE="${1:-alpine}"
ENVD_BIN="${ENVD_BIN:-envd/target/x86_64-unknown-linux-musl/release/envd}"
DIR="templates/$TEMPLATE"

if [ ! -x "$DIR/rootfs/bin/sh" ]; then
  case "$TEMPLATE" in
    alpine) ./scripts/fetch-template.sh ;;
    *) echo "template rootfs missing: $DIR/rootfs" >&2; exit 1 ;;
  esac
fi

if [ ! -x "$ENVD_BIN" ]; then
  echo "envd binary missing: $ENVD_BIN" >&2
  echo "build it with: (cd envd && cargo build --release --target x86_64-unknown-linux-musl)" >&2
  exit 1
fi

install -d "$DIR/rootfs/usr/local/bin"
install -m 0755 "$ENVD_BIN" "$DIR/rootfs/usr/local/bin/envd"

# Image size: contents plus headroom for in-sandbox package installs, with a
# 512 MB floor. mkfs.ext4 -d populates the image without a loop mount.
USED_MB="$(du -sm "$DIR/rootfs" | cut -f1)"
SIZE_MB=$(( USED_MB + 256 ))
[ "$SIZE_MB" -ge 512 ] || SIZE_MB=512

rm -f "$DIR/rootfs.ext4"
mkfs.ext4 -q -F -d "$DIR/rootfs" "$DIR/rootfs.ext4" "${SIZE_MB}M"
echo "template image ready: $DIR/rootfs.ext4 (${SIZE_MB} MB, envd $(stat -c %s "$ENVD_BIN") bytes)"
