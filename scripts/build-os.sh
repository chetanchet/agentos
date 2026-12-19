#!/usr/bin/env bash
set -euo pipefail

export PATH="$HOME/.cargo/bin:$PATH"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST="$ROOT/dist"
STAGE="$ROOT/.cache/initramfs-root"
TARGET="aarch64-unknown-linux-musl"

mkdir -p "$DIST"

echo "[os] Building static Rust multicall binary ($TARGET) ..."
cd "$ROOT"
CC_aarch64_unknown_linux_musl=musl-gcc \
AR_aarch64_unknown_linux_musl=ar \
CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" \
cargo build --release --target "$TARGET" -p agentos

BIN="$ROOT/target/$TARGET/release/agentos"
ls -lh "$BIN"

echo "[os] Verifying static linking ..."
if command -v readelf >/dev/null 2>&1; then
  if readelf -d "$BIN" 2>/dev/null | grep -qE '\(NEEDED\)'; then
    echo "[os] ERROR: binary has dynamic library dependencies!" >&2
    readelf -d "$BIN" >&2
    exit 1
  fi
fi
if command -v file >/dev/null 2>&1; then
  file "$BIN"
fi

echo "[os] Assembling minimal initramfs ..."
rm -rf "$STAGE"
mkdir -p "$STAGE"/{bin,sbin,etc,proc,sys,dev,tmp,run,root,workspace,var/log}

cp "$BIN" "$STAGE/init"
chmod 0755 "$STAGE/init"

# Multicall symlinks (zero duplicate std/rustls/serde overhead!)
for name in sh ash agent ls cat echo pwd env mkdir rm cp mv touch stat head tail wc grep find tee chmod ps free df uname uptime id hostname date ip dmesg clear sleep kill which fetch sync help; do
  ln -sf /init "$STAGE/bin/$name"
done
for name in init poweroff reboot halt; do
  ln -sf /init "$STAGE/sbin/$name"
done

cat > "$STAGE/etc/passwd" <<'EOF'
root:x:0:0:root:/root:/bin/sh
EOF
cat > "$STAGE/etc/group" <<'EOF'
root:x:0:
EOF
cat > "$STAGE/etc/hosts" <<'EOF'
127.0.0.1 localhost agentos
::1 localhost
EOF
cat > "$STAGE/etc/hostname" <<'EOF'
agentos
EOF
cat > "$STAGE/etc/os-release" <<'EOF'
NAME="AgentOS"
VERSION="0.1.0"
ID=agentos
PRETTY_NAME="AgentOS 0.1.0 (Minimal Rust AI Agent OS)"
EOF

echo "[os] Packing initramfs (uncompressed for fastest boot + gzip for smallest size) ..."
(
  cd "$STAGE"
  find . -print0 | cpio --null -o -H newc --quiet > "$DIST/initramfs.cpio"
)
gzip -9 -c "$DIST/initramfs.cpio" > "$DIST/initramfs.cpio.gz"

# Create optional persistent workspace disk image (sparse 64 MiB ext4) if absent.
if [[ ! -f "$DIST/workspace.ext4" ]]; then
  echo "[os] Creating sparse 64 MiB workspace.ext4 ..."
  truncate -s 64M "$DIST/workspace.ext4"
  /sbin/mke2fs -q -t ext4 -L agentos-ws "$DIST/workspace.ext4"
fi

echo "[os] Artifacts:"
ls -lh "$BIN" "$DIST/initramfs.cpio" "$DIST/initramfs.cpio.gz" "$DIST/workspace.ext4"
