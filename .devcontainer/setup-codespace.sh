#!/bin/bash
# Codespace first-run setup: Android cmdline-tools where setup-build.sh
# expects them, then the CI setup (pinned NDK, Rust targets, host tool).
set -e
cd "$(dirname "$0")/.."
SDK=/usr/local/lib/android/sdk
if [ ! -x "$SDK/cmdline-tools/latest/bin/sdkmanager" ]; then
  sudo mkdir -p "$SDK/cmdline-tools"
  curl -sSL https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip -o /tmp/cmdline-tools.zip
  sudo unzip -q /tmp/cmdline-tools.zip -d "$SDK/cmdline-tools"
  rm -f /tmp/cmdline-tools.zip
  sudo mv "$SDK/cmdline-tools/cmdline-tools" "$SDK/cmdline-tools/latest"
  sudo chown -R codespace:codespace "$SDK"
fi
export ANDROID_SDK_ROOT="$SDK" ANDROID_HOME="$SDK"
bash .github/scripts/setup-build.sh
