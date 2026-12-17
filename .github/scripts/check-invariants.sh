#!/bin/bash
# Fast static regression checks for key OneiOS runtime, kernel, Metal, and release invariants (no toolchain, no network).
# Run by CI (.github/workflows/release.yml) and scripts/release/release.sh.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$ROOT"

bad=0
fail() { echo "invariant FAIL: $*" >&2; bad=1; }

# C-1: Fixed vsync default (sheng-vsync-fixed=1) across xnuhost, OneiOSDisplay.cpp, and switches catalog.
grep -qF 'append_arg(args, size, "sheng-vsync-fixed=1")' runtime/xnuhost/src/config.rs \
  || fail "runtime/xnuhost/src/config.rs must default sheng-vsync-fixed=1 above 60 Hz"
grep -qE '\{"sheng-vsync-fixed",[[:space:]]*1\}' kernel/patches/oneios-hosted/display/OneiOSDisplay.cpp \
  || fail "kernel/patches/oneios-hosted/display/OneiOSDisplay.cpp must default sheng-vsync-fixed to 1"
grep -qF 'arg("sheng-vsync-fixed", BOOL, "1", Some("0"))' runtime/switches/src/lib.rs \
  || fail "runtime/switches/src/lib.rs must default sheng-vsync-fixed to 1"

# C-2: IODataQueue diagnostic hooks guarded by 0110 after 0102/0103, and no unguarded IOKit casts in hosted_* call args.
series=kernel/patches/oneios-hosted/series
p0102=$(grep -n '^0102-data-queue-head-dump\.patch$' "$series" | cut -d: -f1 || true)
p0103=$(grep -n '^0103-hid-digitizer-ios16\.patch$' "$series" | cut -d: -f1 || true)
p0110=$(grep -n '^0110-data-queue-shared-size\.patch$' "$series" | cut -d: -f1 || true)
if [ -z "$p0102" ] || [ -z "$p0103" ] || [ -z "$p0110" ] || [ "$p0110" -le "$p0102" ] || [ "$p0110" -le "$p0103" ]; then
  fail "0110-data-queue-shared-size.patch must follow 0102 and 0103 in $series"
fi
dq_fix=kernel/patches/oneios-hosted/0110-data-queue-shared-size.patch
grep -qF -- '-	hosted_hid16_queue(dataQueue, ((IODataQueueInternal *) notifyMsg)->queueSize);' "$dq_fix" \
  || fail "$dq_fix must remove 0103's unguarded IODataQueueInternal cast"
grep -qF -- '-	hosted_dqh_dump(dataQueue, ((IODataQueueInternal *) notifyMsg)->queueSize);' "$dq_fix" \
  || fail "$dq_fix must remove 0102's unguarded IODataQueueInternal cast"
grep -qF 'if (hosted_dq_tools_on())' "$dq_fix" \
  || fail "$dq_fix must gate DataQueue hooks behind hosted_dq_tools_on()"
grep -qF 'OSDynamicCast(IOSharedDataQueue, q)' "$dq_fix" \
  || fail "$dq_fix must handle IOSharedDataQueue safely via OSDynamicCast"
if awk '
  /^\+/ && !/^\+\+\+/ && /hosted_[A-Za-z0-9_]*\([^;]*(OSDynamicCast\(|\(\(IODataQueueInternal[[:space:]]*\*\))/ {
    # 0102 and 0103 add the two historical lines explicitly removed by 0110 (checked above).
    if ((FILENAME ~ /0102-data-queue-head-dump\.patch$/ || FILENAME ~ /0103-hid-digitizer-ios16\.patch$/) &&
        /hosted_(dqh_dump|hid16_queue)\(dataQueue, \(\(IODataQueueInternal \*\) notifyMsg\)->queueSize\)/) next
    print FILENAME ":" FNR ": " $0 > "/dev/stderr"
    bad = 1
  }
  END { exit bad }
' kernel/patches/oneios-hosted/*.patch kernel/patches/oneios-hosted/optional/*.patch; then
  :
else
  fail "hosted kernel patch passes OSDynamicCast or IODataQueueInternal cast directly in a hosted_*() call argument"
fi

# H-1: Extended XR10 capability enabled and 8-bit Turnip default stays TU_DEBUG=nocb (oneios-sysmem=1 opt-in).
grep -qF '("supportsExtendedXR10Formats", Some(true))' userland/metal/rt/bridge/src/abi/device.rs \
  || fail "userland/metal/rt/bridge/src/abi/device.rs must keep supportsExtendedXR10Formats = Some(true)"
grep -qF 'setenv("TU_DEBUG", wantSysmem ? "sysmem,nocb" : "nocb", 0);' userland/metal/rt/RtSwitches.inc \
  || fail "userland/metal/rt/RtSwitches.inc must default TU_DEBUG to nocb (with oneios-sysmem=1 opt-in)"

# H-2: DontCare stores off by default on metal2vulkan-rt (opt-in via oneios-dont-care=1).
grep -qF 'METAL2VULKAN_DONT_CARE_STORES").is_ok_and(|v| v == "1")' userland/metal/rt/bridge/src/abi/device.rs \
  || fail "userland/metal/rt/bridge/src/abi/device.rs must enable dont_care_stores only when METAL2VULKAN_DONT_CARE_STORES=1"
grep -qF 'bootWord(args, "oneios-dont-care=1")' userland/metal/rt/RtSwitches.inc \
  || fail "userland/metal/rt/RtSwitches.inc must enable METAL2VULKAN_DONT_CARE_STORES only on oneios-dont-care=1"
grep -qF 'arg("oneios-dont-care", BOOL, "0", Some("1"))' runtime/switches/src/lib.rs \
  || fail "runtime/switches/src/lib.rs must default oneios-dont-care to 0"

# H-3: DRM/KMS swap & concurrency fixes (complete_on_post=0, !inFlight guard, flip seq tags, EBUSY backoff, queue gen, telemetry).
grep -qF 'uint32_t complete_on_post = 0;' kernel/patches/oneios-hosted/display/OneiOSDisplay.cpp \
  || fail "OneiOSDisplay.cpp must default complete_on_post = 0"
grep -qF 'if (!pending.memory && !bootDirty && !inFlight)' tools/oneios-tool/crates/oneios-kernel/src/staged/display.rs \
  || fail "staged/display.rs must guard IOLockSleep with && !inFlight"
for sym in 'fn next_flip_seq(' 'fn accept_flip_event(' 'const BUSY_RETRY_MS:' 'fn is_current(' 'crate::frame_path::answered('; do
  grep -qF "$sym" runtime/xnuhost/src/display.rs \
    || fail "runtime/xnuhost/src/display.rs is missing DRM invariant: $sym"
done

# H-4: Release script defaults to metal2vulkan-rt and gates publishing legacy 624bab3 behind ONEIOS_ALLOW_LEGACY_METAL=1.
grep -qE 'METAL_RT=rt([[:space:]]|$)' scripts/release/release.sh \
  || fail "scripts/release/release.sh must default METAL_RT=rt"
grep -qF 'ONEIOS_ALLOW_LEGACY_METAL' scripts/release/release.sh \
  || fail "scripts/release/release.sh must gate legacy 624bab3 publishing behind ONEIOS_ALLOW_LEGACY_METAL=1"

# M-1: Fixed, locked RAM default (ram-giveback=0, ram-ondemand=0) and Python refusal intact.
grep -qE '^[[:space:]]*ram_giveback:[[:space:]]*false,' runtime/xnuhost/src/config.rs \
  || fail "runtime/xnuhost/src/config.rs must default ram_giveback to false"
grep -qF 'conf("ram-ondemand", BOOL, "0", None)' runtime/switches/src/lib.rs \
  || fail "runtime/switches/src/lib.rs must default ram-ondemand to 0"
grep -qF '*.py|*.pyc)' .github/scripts/check-tracked-files.sh \
  || fail ".github/scripts/check-tracked-files.sh must refuse tracked Python files"

# M-2: Prelink pairing tables are packed into the OneiOS runtime package (lib/kb/<build>/) rather than bundled in the OneOS APK.
grep -qF 'oneios_phone::kb::stage_to(' tools/oneios-tool/crates/oneios-tool/src/build_package.rs \
  || fail "tools/oneios-tool/crates/oneios-tool/src/build_package.rs must stage lib/kb/<build>/ into the runtime package"
if [ -d app/app-android/app/src/full/assets/kb ] || ls -d app/app-android/app/src/full/assets/kb-* >/dev/null 2>&1; then
  fail "app/app-android/app/src/full/assets/kb* must not be bundled in the OneOS APK (prelink kb lives in runtime lib/kb/)"
fi

# M-3: The Metal stage edits and the code under userland/metal run in every Metal process, backboardd among them, whose
# sandbox ends the process at a syscall it denies (zm64: `deny(1) syscall-unix 482`, the thread clock, crash-looped
# backboardd and iOS never came up). None of them reads a CPU clock or usage by syscall.
if grep -nE 'CLOCK_(THREAD|PROCESS)_CPUTIME_ID|thread_self(usage|counts)|proc_pid_rusage|getrusage\(' \
  tools/oneios-tool/crates/oneios-ios/src/metal.rs $(find userland/metal -path userland/metal/rt/patches -prune -o \
  -type f \( -name '*.inc' -o -name '*.mm' -o -name '*.m' -o -name '*.c' -o -name '*.cpp' -o -name '*.h' \) -print); then
  fail "the Metal stage edits and userland/metal must not read a CPU clock by syscall (backboardd's sandbox denies it)"
fi

if [ "$bad" = 0 ]; then
  echo "invariants: ok"
fi
exit "$bad"
