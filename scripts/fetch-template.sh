#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="${ALPINE_VERSION:-3.21.10}"
DIR="templates/alpine/rootfs"

if [ ! -x "$DIR/bin/sh" ]; then
  URL="https://dl-cdn.alpinelinux.org/alpine/v3.21/releases/x86_64/alpine-minirootfs-${VERSION}-x86_64.tar.gz"
  echo "Downloading Alpine minirootfs ${VERSION}..."
  mkdir -p "$DIR"
  curl -sSL -o /tmp/orosbox-alpine.tar.gz "$URL"
  tar -xzf /tmp/orosbox-alpine.tar.gz -C "$DIR"
  rm -f /tmp/orosbox-alpine.tar.gz
fi

if [ ! -x "$DIR/usr/bin/curl" ]; then
  echo "Installing curl in the Alpine template..."
  cp /etc/resolv.conf "$DIR/etc/resolv.conf"
  chroot "$DIR" /bin/sh -c 'apk add --no-cache curl ca-certificates'
  rm -f "$DIR/etc/resolv.conf"
fi

echo "template ready: $DIR"
