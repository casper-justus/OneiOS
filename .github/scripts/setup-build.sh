#!/bin/bash
# CI: the pinned NDK (through the SDK's own manager), a current stable Rust with rustfmt and clippy, and the Rust
# targets (aarch64-linux-android: the runtime and oneios-tool for the phone; aarch64-unknown-none: the task stub and the
# test kernel), optional qemu-user (SETUP_QEMU=1, for runtime/tests/host.sh), and host oneios-tool (SKIP_TOOL_BUILD=0):
# oneios-tool build package checks the package with it (`oneios-tool package`: no Apple file may go in) and
# kernel/tests/host.sh runs its checks.
# The NDK revision is the one oneios-tool build package checks.
set -euo pipefail
fail() {
  message=${1//'%'/'%25'}
  message=${message//$'\r'/'%0D'}
  message=${message//$'\n'/'%0A'}
  printf '::error title=Runtime setup failed::%s\n' "$message"
  exit 1
}
NDK_REVISION=28.2.13676358
SDK=${ANDROID_SDK_ROOT:-${ANDROID_HOME:-}}
[ -n "$SDK" ] || fail 'No Android SDK on this runner: ANDROID_SDK_ROOT and ANDROID_HOME are unset'
NDK="$SDK/ndk/$NDK_REVISION"
if [ ! -f "$NDK/source.properties" ]; then
  manager=$(find "$SDK/cmdline-tools" -type f -name sdkmanager -print 2>/dev/null | sort -V | tail -1 || true)
  [ -x "$manager" ] || fail "sdkmanager was not found under $SDK/cmdline-tools"
  echo "Installing pinned NDK $NDK_REVISION into $SDK with $manager"
  # `yes` ends with SIGPIPE when the manager has read its answers: not a failure of the install.
  set +o pipefail
  if yes 2>/dev/null | "$manager" --sdk_root="$SDK" --install "ndk;$NDK_REVISION"; then
    install_status=0
  else
    install_status=$?
  fi
  set -o pipefail
  [ "$install_status" -eq 0 ] || fail "sdkmanager failed to install NDK $NDK_REVISION (exit $install_status)"
fi
if ! grep -Fqx "Pkg.Revision = $NDK_REVISION" "$NDK/source.properties"; then
  fail "NDK at $NDK does not report the pinned revision $NDK_REVISION"
fi
if [ -n "${GITHUB_ENV:-}" ]; then
  echo "ANDROID_NDK_ROOT=$NDK" >> "$GITHUB_ENV"
fi
export ANDROID_NDK_ROOT="$NDK"
echo "Verified NDK $NDK_REVISION at $NDK"
install_stable_toolchain() {
  local rustup_log rustup_status rustup_details
  rustup_log=$(mktemp)
  if rustup toolchain install stable --profile minimal --component rustfmt,clippy --no-self-update >"$rustup_log" 2>&1; then
    cat "$rustup_log"
    rm -f "$rustup_log"
    return 0
  else
    rustup_status=$?
  fi

  if grep -Fq "could not rename 'component' file" "$rustup_log"; then
    echo 'Detected a partial stable toolchain cache; removing only stable and retrying once'
    cat "$rustup_log"
    rm -f "$rustup_log"
    rustup toolchain uninstall stable || fail 'rustup could not remove the conflicted stable toolchain cache'
    rustup_log=$(mktemp)
    if rustup toolchain install stable --profile minimal --component rustfmt,clippy --no-self-update >"$rustup_log" 2>&1; then
      cat "$rustup_log"
      rm -f "$rustup_log"
      return 0
    else
      rustup_status=$?
    fi
  fi

  rustup_details=$(tail -n 8 "$rustup_log" | tr -d '\r' | tr '\n' ' ')
  cat "$rustup_log"
  rm -f "$rustup_log"
  fail "rustup toolchain install failed (exit $rustup_status): ${rustup_details:-no diagnostic output}"
}
install_stable_toolchain
rustup default stable || fail 'rustup could not select the stable toolchain'
rustup target add aarch64-linux-android aarch64-unknown-none || fail 'rustup could not install the required Rust targets'
if [ "${SETUP_QEMU:-1}" = 1 ] && ! command -v qemu-aarch64 > /dev/null; then
  echo 'Installing qemu-user for the host tests'
  # qemu-user is from Ubuntu. Do not depend on unrelated runner package mirrors.
  ubuntu_apt=()
  if [ -f /etc/apt/sources.list.d/ubuntu.sources ]; then
    ubuntu_apt=(-o Dir::Etc::sourcelist=/etc/apt/sources.list.d/ubuntu.sources -o Dir::Etc::sourceparts=-)
  fi
  sudo apt-get "${ubuntu_apt[@]}" update -qq || fail 'apt-get update failed while preparing qemu-user'
  sudo apt-get "${ubuntu_apt[@]}" install -y -qq qemu-user || fail 'apt-get could not install qemu-user'
fi
if [ "${SKIP_TOOL_BUILD:-0}" != 1 ]; then
  CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_INCREMENTAL=0 \
    cargo build --release --locked --manifest-path "$(dirname "${BASH_SOURCE[0]}")/../../tools/oneios-tool/Cargo.toml" -p oneios-tool ||
    fail 'cargo could not build oneios-tool'
fi
