#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST="$ROOT/dist"

MEM="${AGENTOS_MEM:-64M}"
CPUS="${AGENTOS_CPUS:-2}"
USE_GZ="${AGENTOS_USE_GZ:-0}"
RPC_PORT="${AGENTOS_RPC_PORT:-8080}"
EXTRA_CMDLINE="${AGENTOS_CMDLINE:-}"

if ! command -v qemu-system-aarch64 >/dev/null 2>&1; then
  echo "ERROR: qemu-system-aarch64 not found in PATH" >&2
  exit 1
fi

KERNEL="$DIST/Image"
if [[ ! -f "$KERNEL" ]]; then
  echo "ERROR: missing kernel image $KERNEL (run scripts/build-kernel.sh)" >&2
  exit 1
fi

INITRD="$DIST/initramfs.cpio"
if [[ "$USE_GZ" == "1" ]]; then
  INITRD="$DIST/initramfs.cpio.gz"
fi
if [[ ! -f "$INITRD" ]]; then
  echo "ERROR: missing initramfs $INITRD (run scripts/build-os.sh)" >&2
  exit 1
fi

CMDLINE="console=ttyAMA0 quiet loglevel=3 rdinit=/init"
if [[ -n "${AGENT_PROVIDER:-}" ]]; then CMDLINE+=" agentos.provider=${AGENT_PROVIDER}"; fi
if [[ -n "${AGENT_API_URL:-}" ]]; then CMDLINE+=" agentos.api_url=${AGENT_API_URL}"; fi
if [[ -n "${AGENT_API_KEY:-}" ]]; then CMDLINE+=" agentos.api_key=${AGENT_API_KEY}"; fi
if [[ -n "${AGENT_MODEL:-}" ]]; then CMDLINE+=" agentos.model=${AGENT_MODEL}"; fi
if [[ -n "${AGENT_MAX_STEPS:-}" ]]; then CMDLINE+=" agentos.max_steps=${AGENT_MAX_STEPS}"; fi
if [[ -n "$EXTRA_CMDLINE" ]]; then CMDLINE+=" $EXTRA_CMDLINE"; fi

ARGS=(
  -M virt
  -cpu cortex-a53
  -smp "$CPUS"
  -m "$MEM"
  -nographic
  -no-reboot
  -kernel "$KERNEL"
  -initrd "$INITRD"
  -append "$CMDLINE"
  -device virtio-rng-device
  -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:${RPC_PORT}-:8080"
  -device virtio-net-device,netdev=n0
)

if [[ -f "$DIST/workspace.ext4" ]]; then
  ARGS+=(
    -drive "file=$DIST/workspace.ext4,format=raw,if=none,id=ws"
    -device virtio-blk-device,drive=ws
  )
fi

exec qemu-system-aarch64 "${ARGS[@]}"
