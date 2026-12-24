#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

# v1.16.1 and older suppress virtio-vsock RX after a bare pause/resume, so
# host-initiated exec connections hang forever (firecracker#6100, fixed in
# v1.16.2). Pin a release that contains the fix.
VERSION="${FIRECRACKER_VERSION:-v1.16.2}"
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64) FC_ARCH=x86_64 ;;
  aarch64) FC_ARCH=aarch64 ;;
  *) echo "unsupported architecture: $ARCH" >&2; exit 1 ;;
esac
TARBALL="firecracker-${VERSION}-${FC_ARCH}.tgz"
SHA256="${FIRECRACKER_SHA256:-32e3cdcd4081f91fe2b024a266f57dcb3b4e5fec5033e0cb22467ad7f7820bda}"

mkdir -p bin
if [ -x bin/firecracker ] && [ "$(cat bin/firecracker.version 2>/dev/null)" = "$VERSION" ]; then
  echo "firecracker already installed: $(bin/firecracker --version 2>&1 | head -1)"
  exit 0
fi

echo "Downloading Firecracker ${VERSION} (${FC_ARCH})..."
curl -sSL -o "/tmp/orosbox-${TARBALL}" \
  "https://github.com/firecracker-microvm/firecracker/releases/download/${VERSION}/${TARBALL}"
echo "$SHA256  /tmp/orosbox-${TARBALL}" | sha256sum -c --quiet -

TMP="$(mktemp -d /tmp/orosbox-firecracker-XXXXXX)"
tar -xzf "/tmp/orosbox-${TARBALL}" -C "$TMP"
SRC="$(find "$TMP" -type f -name "firecracker-${VERSION}-${FC_ARCH}" | head -1)"
[ -n "$SRC" ] || { echo "firecracker binary missing in tarball" >&2; exit 1; }
cp "$SRC" bin/firecracker
for tool in jailer snapshot-editor; do
  if [ -f "$TMP/release-${VERSION}-${FC_ARCH}/${tool}-${VERSION}-${FC_ARCH}" ]; then
    cp "$TMP/release-${VERSION}-${FC_ARCH}/${tool}-${VERSION}-${FC_ARCH}" "bin/${tool}"
  fi
done
chmod +x bin/firecracker bin/jailer bin/snapshot-editor 2>/dev/null || true
echo "$VERSION" > bin/firecracker.version
rm -rf "$TMP" "/tmp/orosbox-${TARBALL}"

bin/firecracker --version
