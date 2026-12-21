#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="${RUNSC_VERSION:-release-20261207.4}"
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64) RUNSC_ARCH=x86_64 ;;
  aarch64) RUNSC_ARCH=aarch64 ;;
  *) echo "unsupported architecture: $ARCH" >&2; exit 1 ;;
esac

mkdir -p bin
if [ -x bin/runsc ] && [ -x bin/gvisor-bin/gvisor_sentry ]; then
  echo "runsc already installed: $(bin/runsc --version 2>&1 | head -1)"
  exit 0
fi

echo "Downloading gVisor runsc ${VERSION} (${RUNSC_ARCH})..."
curl -sSL -o /tmp/orosbox-gvisor.tar.bz2 \
  "https://github.com/gvisor/gvisor/releases/download/${VERSION}/gvisor-${RUNSC_ARCH}.tar.bz2"
tar -xjf /tmp/orosbox-gvisor.tar.bz2 -C bin
chmod +x bin/runsc
rm -f /tmp/orosbox-gvisor.tar.bz2

bin/runsc --version
