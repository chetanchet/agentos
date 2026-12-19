#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CACHE="$ROOT/.cache"
DIST="$ROOT/dist"
mkdir -p "$CACHE" "$DIST"

KERNEL_URL="${KERNEL_URL:-}"
if [[ -z "$KERNEL_URL" ]]; then
  KERNEL_URL="$(python3 - <<'PY'
import json, urllib.request
data = json.load(urllib.request.urlopen("https://www.kernel.org/releases.json", timeout=15))
# Prefer 6.12 LTS or newest longterm release.
longterm = [r for r in data["releases"] if r.get("moniker") == "longterm" and r.get("source")]
chosen = next((r for r in longterm if r["version"].startswith("6.12.")), longterm[0])
print(chosen["source"])
PY
)"
fi

TARBALL="$CACHE/$(basename "$KERNEL_URL")"
if [[ ! -f "$TARBALL" ]]; then
  echo "[kernel] Downloading $KERNEL_URL ..."
  curl -fL --progress-bar "$KERNEL_URL" -o "$TARBALL.tmp"
  mv "$TARBALL.tmp" "$TARBALL"
fi

SRC_DIR="$CACHE/$(basename "$TARBALL" .tar.xz)"
if [[ ! -d "$SRC_DIR" ]]; then
  echo "[kernel] Extracting $(basename "$TARBALL") ..."
  tar -xf "$TARBALL" -C "$CACHE"
fi

BUILD_DIR="$CACHE/kernel-build"
mkdir -p "$BUILD_DIR"

echo "[kernel] Configuring minimal arm64 kernel ..."
make -C "$SRC_DIR" O="$BUILD_DIR" ARCH=arm64 allnoconfig >/dev/null
"$SRC_DIR/scripts/kconfig/merge_config.sh" -m -O "$BUILD_DIR" \
  "$BUILD_DIR/.config" \
  "$ROOT/kernel/agentos.config" >/dev/null
make -C "$SRC_DIR" O="$BUILD_DIR" ARCH=arm64 olddefconfig >/dev/null

JOBS="${JOBS:-4}"
echo "[kernel] Compiling Image with -j${JOBS} ..."
make -C "$SRC_DIR" O="$BUILD_DIR" ARCH=arm64 -j"${JOBS}" Image

cp "$BUILD_DIR/arch/arm64/boot/Image" "$DIST/Image"
KVER="$(make -s -C "$SRC_DIR" O="$BUILD_DIR" ARCH=arm64 kernelrelease)"
BYTES="$(stat -c %s "$DIST/Image")"
echo "[kernel] Version: $KVER"
echo "[kernel] Size: ${BYTES} bytes ($(ls -lh "$DIST/Image" | awk '{print $5}'))"
echo "[kernel] Ready: $DIST/Image"
