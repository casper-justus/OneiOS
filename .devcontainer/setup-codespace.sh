#!/bin/bash
# Codespace first-run setup: Android cmdline-tools where setup-build.sh
# expects them, then the CI setup (pinned NDK, Rust targets, host tool).
set -e
SDK=/usr/local/lib/android/sdk
if [ ! -x "$SDK/cmdline-tools/latest/bin/sdkmanager" ]; then
  sudo mkdir -p "$SDK/cmdline-tools"
  curl -sSL https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip | sudo unzip -q - -d "$SDK/cmdline-tools"
  sudo mv "$SDK/cmdline-tools/cmdline-tools" "$SDK/cmdline-tools/latest"
  sudo chown -R codespace:codespace "$SDK"
fi
export ANDROID_SDK_ROOT="$SDK" ANDROID_HOME="$SDK"
bash .github/scripts/setup-build.sh
