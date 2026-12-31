#!/usr/bin/env bash
# Real Android AVD flow through the `aemu` CLI.
#
# Requires the Android SDK command-line tools (adb, emulator, avdmanager) and a
# system image installed, e.g.
#   sdkmanager "platform-tools" "emulator" "system-images;android-34;google_apis;x86_64"
#
# Usage: scripts/android-smoke.sh [--image PACKAGE] [--name NAME] [--avd-home DIR]
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
IMAGE="${AEMU_SYSTEM_IMAGE:-system-images;android-34;google_apis;x86_64}"
NAME="${AEMU_AVD_NAME:-aemu-smoke}"
export AEMU_DATA_DIR="${AEMU_DATA_DIR:-$REPO_ROOT/artifacts/android-smoke-data}"
AVD_ARGS=()

while [ $# -gt 0 ]; do
  case "$1" in
    --image) IMAGE="$2"; shift 2 ;;
    --name) NAME="$2"; shift 2 ;;
    --avd-home)
      AVD_ARGS=(--avd-home "$2")
      export ANDROID_AVD_HOME="$2"
      shift 2
      ;;
    --data-dir) export AEMU_DATA_DIR="$2"; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

cd "$REPO_ROOT"
cargo build -q -p aemu-cli --bin aemu
TARGET="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
case "$TARGET" in /*) ;; *) TARGET="$REPO_ROOT/$TARGET" ;; esac
AEMU="$TARGET/debug/aemu"

echo "==> doctor"
if ! "$AEMU" doctor --json >/tmp/aemu-doctor.json 2>&1; then
  cat /tmp/aemu-doctor.json
  echo "FAIL: doctor failed" >&2
  exit 1
fi
cat /tmp/aemu-doctor.json
if ! grep -q '"adb_available": true' /tmp/aemu-doctor.json || \
   ! grep -q '"sdk_emulator_available": true' /tmp/aemu-doctor.json; then
  echo "SKIP: Android SDK tools (adb, emulator, avdmanager) are not installed on this host." >&2
  echo "      Install cmdline-tools + platform-tools + emulator and a system image, then rerun." >&2
  exit 0
fi

echo "==> up $NAME ($IMAGE) — software GPU only (swiftshader_indirect)"
START=$(date +%s.%N)
"$AEMU" up "$NAME" --backend android_avd --image "$IMAGE" \
  --memory 2048 --cpus 4 --wait-ms 300000 "${AVD_ARGS[@]}" \
  | tee /tmp/aemu-up.json
END=$(date +%s.%N)
BOOT_S=$(awk -v a="$START" -v b="$END" 'BEGIN { printf "%.2f", b - a }')
if ! grep -q '"state": "running"' /tmp/aemu-up.json && ! grep -q '"state": "Running"' /tmp/aemu-up.json; then
  echo "FAIL: instance did not reach Running" >&2
  exit 1
fi
echo "PASS: boot wall time ${BOOT_S}s"

echo "==> instances"
"$AEMU" instances

echo "==> stop + cleanup"
"$AEMU" down "$NAME" | tee /tmp/aemu-down.json
"$AEMU" delete "$NAME"
echo "PASS: Android AVD flow completed (boot ${BOOT_S}s)"
