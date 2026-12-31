#!/usr/bin/env bash
# Native KVM boot smoke test through the `aemu` CLI.
#
# Boots the Alpine virt kernel with a tiny hand-built initramfs that mounts
# proc/sys/dev, prints "AEMU_BOOT_OK" to ttyS0, and powers off. Everything is
# CPU-only (no GPU) and headless.
#
# Usage: scripts/native-smoke.sh [--data-dir DIR] [--reuse-boot-cache]
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
CACHE_DIR="${AEMU_BOOT_CACHE:-/tmp/aemu-boot}"
export AEMU_DATA_DIR="${AEMU_DATA_DIR:-$REPO_ROOT/artifacts/smoke-data}"
ALPINE_BASE="${ALPINE_MIRROR:-https://dl-cdn.alpinelinux.org/alpine/v3.21/releases/x86_64/netboot}"

while [ $# -gt 0 ]; do
  case "$1" in
    --data-dir) export AEMU_DATA_DIR="$2"; shift 2 ;;
    --cache-dir) CACHE_DIR="$2"; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

mkdir -p "$CACHE_DIR" "$AEMU_DATA_DIR"

if [ ! -e /dev/kvm ] || [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then
  echo "SKIP: /dev/kvm is not accessible; native backend requires hardware virtualization" >&2
  exit 0
fi

if [ ! -f "$CACHE_DIR/vmlinuz-virt" ]; then
  echo "==> downloading Alpine virt kernel"
  curl -fsSL "$ALPINE_BASE/vmlinuz-virt" -o "$CACHE_DIR/vmlinuz-virt"
fi
if [ ! -f "$CACHE_DIR/initramfs-virt" ]; then
  echo "==> downloading Alpine virt initramfs"
  curl -fsSL "$ALPINE_BASE/initramfs-virt" -o "$CACHE_DIR/initramfs-virt"
fi

if [ ! -f "$CACHE_DIR/initramfs-aemu-smoke.gz" ]; then
  echo "==> building smoke initramfs"
  TMP=$(mktemp -d)
  trap 'rm -rf "$TMP"' EXIT
  mkdir -p "$TMP/etc" "$TMP/bin" "$TMP/dev" "$TMP/proc" "$TMP/sys" "$TMP/newroot"
  cat > "$TMP/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
echo "AEMU_BOOT_OK uptime=$(cut -d' ' -f1 /proc/uptime)"
sync
echo o > /proc/sysrq-trigger
INIT
  chmod +x "$TMP/init"
  cp "$CACHE_DIR/initramfs-virt" "$TMP/initramfs-virt"
  # Rebuild on top of Alpine's initramfs so busybox and modules are present.
  ISO=$(mktemp -d)
  trap 'rm -rf "$TMP" "$ISO"' EXIT
  (cd "$ISO" && zcat "$CACHE_DIR/initramfs-virt" | cpio -idmu --quiet)
  cp "$TMP/init" "$ISO/init"
  chmod +x "$ISO/init"
  (cd "$ISO" && find . -print0 | cpio --null -o -H newc --quiet | gzip -9) > "$CACHE_DIR/initramfs-aemu-smoke.gz"
fi

echo "==> building aemu CLI"
cd "$REPO_ROOT"
cargo build -q -p aemu-cli --bin aemu
TARGET="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
case "$TARGET" in /*) ;; *) TARGET="$REPO_ROOT/$TARGET" ;; esac
AEMU="$TARGET/debug/aemu"

echo "==> booting native microVM (kernel $CACHE_DIR/vmlinuz-virt)"
set +e
OUT=$("$AEMU" up native-smoke \
  --backend native \
  --kernel "$CACHE_DIR/vmlinuz-virt" \
  --initrd "$CACHE_DIR/initramfs-aemu-smoke.gz" \
  --memory 512 --cpus 1 --wait-ms 15000 2>&1)
RC=$?
set -e
echo "$OUT"
if [ $RC -ne 0 ]; then
  echo "FAIL: aemu exited with $RC" >&2
  exit 1
fi
if ! printf '%s' "$OUT" | grep -q "AEMU_BOOT_OK"; then
  echo "FAIL: guest serial console did not print AEMU_BOOT_OK" >&2
  exit 1
fi
"$AEMU" down native-smoke >/dev/null 2>&1 || true
"$AEMU" delete native-smoke >/dev/null 2>&1 || true
echo "PASS: native guest booted and printed AEMU_BOOT_OK (KVM, software/CPU-only)"
