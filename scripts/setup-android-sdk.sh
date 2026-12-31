#!/usr/bin/env bash
# Install the Android SDK components AEMU's android_avd backend needs.
# Idempotent; installs under $ANDROID_SDK_DIR (default: $HOME/android-sdk).
# Requires sudo for openjdk-17-jdk-headless and unzip on Debian/Ubuntu.
set -euo pipefail

SDK="${ANDROID_SDK_DIR:-$HOME/android-sdk}"
JAVA_HOME="${JAVA_HOME:-/usr/lib/jvm/java-17-openjdk-amd64}"
CMDLINE_URL="https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip"

if ! command -v java >/dev/null 2>&1 || ! java -version 2>&1 | grep -q 'version "17'; then
  echo "==> installing OpenJDK 17 and unzip"
  sudo apt-get update -qq
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq openjdk-17-jdk-headless unzip >/dev/null
fi

if [ ! -x "$SDK/cmdline-tools/latest/bin/sdkmanager" ]; then
  echo "==> downloading Android command-line tools"
  TMP=$(mktemp -d)
  trap 'rm -rf "$TMP"' EXIT
  curl -fsSL -o "$TMP/cmdline-tools.zip" "$CMDLINE_URL"
  unzip -q "$TMP/cmdline-tools.zip" -d "$TMP"
  mkdir -p "$SDK/cmdline-tools"
  rm -rf "$SDK/cmdline-tools/latest"
  mv "$TMP/cmdline-tools" "$SDK/cmdline-tools/latest"
fi

export ANDROID_HOME="$SDK" ANDROID_SDK_ROOT="$SDK" JAVA_HOME
export PATH="$SDK/cmdline-tools/latest/bin:$SDK/platform-tools:$SDK/emulator:$JAVA_HOME/bin:$PATH"

yes | sdkmanager --sdk_root="$SDK" --licenses >/dev/null || true
sdkmanager --sdk_root="$SDK" \
  "platform-tools" "emulator" "platforms;android-34" \
  "system-images;android-34;google_apis;x86_64" "build-tools;34.0.0"

echo
echo "SDK installed at $SDK"
echo "Add to your environment before running aemu:"
echo "  export ANDROID_HOME=$SDK ANDROID_SDK_ROOT=$SDK"
echo "  export JAVA_HOME=$JAVA_HOME"
echo "  export PATH=\$ANDROID_HOME/cmdline-tools/latest/bin:\$ANDROID_HOME/platform-tools:\$ANDROID_HOME/emulator:\$JAVA_HOME/bin:\$PATH"
