#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

# Firecracker's CI publishes guest kernels built from resources/guest_configs
# (microvm-kernel-ci-x86_64-6.1.config): virtio-blk/vsock/net, ext4 and
# 8250 serial are built in, which is exactly what a sandbox needs.
VERSION="${FC_KERNEL_VERSION:-6.1.188}"
PREFIX="${FC_KERNEL_PREFIX:-firecracker-ci/20261223-b7cee793f541-0}"
S3="https://s3.amazonaws.com/spec.ccfc.min"

ARCH="$(uname -m)"
case "$ARCH" in
  x86_64) KERNEL_ARCH=x86_64; SHA256="${FC_KERNEL_SHA256:-9cb9fd35172f639bbdf0ccde6274e0a13175efb8278117fc5d1b0db1f039afef}" ;;
  aarch64) KERNEL_ARCH=aarch64; SHA256="${FC_KERNEL_SHA256:-}" ;;
  *) echo "unsupported architecture: $ARCH" >&2; exit 1 ;;
esac

# major.minor only, so patch bumps do not change the default --kernel-path.
OUT="bin/vmlinux-$(echo "$VERSION" | cut -d. -f1-2)"

if [ -f "$OUT" ] && [ -f "$OUT.sha256" ] && sha256sum -c "$OUT.sha256" --quiet >/dev/null 2>&1; then
  echo "kernel already installed: $OUT"
  exit 0
fi

mkdir -p bin
URL="$S3/$PREFIX/$KERNEL_ARCH/vmlinux-$VERSION"
echo "Downloading Firecracker guest kernel vmlinux-$VERSION ($KERNEL_ARCH)..."
curl -fsSL -o "$OUT.tmp" "$URL"

if [ -n "$SHA256" ]; then
  echo "$SHA256  $OUT.tmp" | sha256sum -c --quiet -
else
  echo "warning: no pinned sha256 for $KERNEL_ARCH; recording downloaded hash" >&2
  SHA256="$(sha256sum "$OUT.tmp" | cut -d' ' -f1)"
fi

mv "$OUT.tmp" "$OUT"
echo "$SHA256  $OUT" > "$OUT.sha256"
echo "kernel ready: $OUT (sha256 $SHA256)"
