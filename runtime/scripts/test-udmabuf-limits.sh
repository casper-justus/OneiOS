#!/bin/sh
# Exercise the A17 udmabuf ownership manifest and the return's SIGKILL fallback
# against a private fake sysfs tree. No phone state and no real sysfs node.
set -eu

SELF=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$SCRIPT_DIR/../.." && pwd)
SWITCH="$ROOT/runtime/scripts/oneios_switch.sh"
RETURN="$ROOT/runtime/scripts/oneios_return.sh"
TEST_SH=${ONEIOS_TEST_SH:-/bin/sh}
[ -x "$TEST_SH" ] || { echo "udmabuf-limit test: shell is not executable: $TEST_SH" >&2; exit 1; }

# The production scripts refuse fixture mode as root. Keep that safeguard
# intact in root-run CI too; map only this test process to an unprivileged uid.
if [ "$(id -u)" = 0 ]; then
    command -v unshare >/dev/null 2>&1 || { echo "udmabuf-limit test: unshare is required to run safely as an unprivileged user" >&2; exit 1; }
    exec unshare --user --map-user=65534 --map-group=65534 -- "$TEST_SH" "$SELF"
fi

TMP_CANDIDATE=${TMPDIR:-/tmp/opencode}
[ -d "$TMP_CANDIDATE" ] && [ -w "$TMP_CANDIDATE" ] || TMP_CANDIDATE=/tmp
TMP_BASE=$(cd "$TMP_CANDIDATE" && pwd)
FIXTURE=
cleanup() {
    if [ -n "$FIXTURE" ]; then
        case "$FIXTURE" in
            "$TMP_BASE"/oneios-udmabuf.*) chmod -R u+rwx "$FIXTURE" 2>/dev/null || true; rm -rf "$FIXTURE" ;;
            *) echo "udmabuf-limit test: refusing to remove unexpected fixture path: $FIXTURE" >&2; exit 1 ;;
        esac
        FIXTURE=
    fi
}
trap cleanup EXIT

fail() { echo "udmabuf-limit test: FAIL: $*" >&2; exit 1; }
equals_file() {
    value=$(cat "$1")
    [ "$value" = "$2" ] || fail "$1: expected '$2', got '$value'"
}
contains() {
    printf '%s\n' "$OUTPUT" | grep -F "$1" >/dev/null || fail "missing output: $1"
}

new_fixture() { # <model> <list_limit> <size_limit_mb>
    FIXTURE=$(mktemp -d "$TMP_BASE/oneios-udmabuf.XXXXXX")
    case "$FIXTURE" in "$TMP_BASE"/oneios-udmabuf.*) ;; *) fail "mktemp returned unexpected path: $FIXTURE" ;; esac
    stage="$FIXTURE/data/local/tmp/oneios"
    mkdir -p "$stage/control/base" "$stage/session" "$FIXTURE/bin" \
        "$FIXTURE/sys/module/udmabuf/parameters" "$FIXTURE/sys/fs/cgroup" \
        "$FIXTURE/proc/sys/kernel/random"
    printf '%s\n' "$1" > "$FIXTURE/model"
    printf '%s\n' "$2" > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
    printf '%s\n' "$3" > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
    printf '%s\n' boot-a > "$FIXTURE/proc/sys/kernel/random/boot_id"
    printf '%s\n' boot-a > "$stage/control/base/boot_id"
    cat > "$FIXTURE/bin/getprop" <<'GETPROP'
#!/bin/sh
case "$1" in
    ro.product.model) cat "$ONEIOS_TEST_ROOT/model" ;;
esac
GETPROP
    cat > "$FIXTURE/bin/now" <<'NOW'
#!/bin/sh
echo 123
NOW
    cat > "$FIXTURE/bin/sleep" <<'SLEEP'
#!/bin/sh
exit 0
SLEEP
    cat > "$FIXTURE/bin/setprop" <<'SETPROP'
#!/bin/sh
printf '%s\n' "$*" >> "$ONEIOS_TEST_ROOT/setprop.log"
SETPROP
    chmod 700 "$FIXTURE/bin/getprop" "$FIXTURE/bin/now" "$FIXTURE/bin/sleep" "$FIXTURE/bin/setprop"
}

run_switch() {
    if OUTPUT=$(ONEIOS_TEST_ROOT="$FIXTURE" ONEIOS_TEST_SH="$TEST_SH" "$TEST_SH" "$SWITCH" --udmabuf-save 2>&1); then
        return 0
    else
        rc=$?
        printf '%s\n' "$OUTPUT" >&2
        return "$rc"
    fi
}

run_return() {
    if OUTPUT=$(ONEIOS_TEST_ROOT="$FIXTURE" ONEIOS_TEST_SH="$TEST_SH" "$TEST_SH" "$RETURN" --udmabuf-restore 2>&1); then
        return 0
    else
        rc=$?
        printf '%s\n' "$OUTPUT" >&2
        return "$rc"
    fi
}

run_return_failsafe() {
    if OUTPUT=$(ONEIOS_TEST_ROOT="$FIXTURE" ONEIOS_TEST_SH="$TEST_SH" "$TEST_SH" "$RETURN" --udmabuf-failsafe 2>&1); then
        return 0
    else
        rc=$?
        printf '%s\n' "$OUTPUT" >&2
        return "$rc"
    fi
}

write_manifest() { # <contents>
    printf '%s' "$1" > "$stage/session/udmabuf-limits"
    chmod 600 "$stage/session/udmabuf-limits"
}

reject_manifest() { # <label> <contents>
    new_fixture SM-A175F 1024 64
    run_switch || fail "the A17 ownership-manifest save failed"
    write_manifest "$2"
    printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
    printf '256\n' > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
    if run_return; then fail "$1 was reported as restored"; fi
    equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1048576
    equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 256
    [ -e "$stage/session/udmabuf-limits" ] || fail "$1 removed the ownership manifest"
    contains "not applied"
    cleanup
    echo "udmabuf-limit test: pass ($1 fails closed)"
}

# A byte-level variant: the command writes the manifest's exact bytes, including
# NUL and CR, which cannot safely travel through a shell variable.
reject_manifest_command() { # <label> <command> [arguments...]
    label=$1
    shift
    new_fixture SM-A175F 1024 64
    run_switch || fail "the A17 ownership-manifest save failed"
    "$@" > "$stage/session/udmabuf-limits"
    chmod 600 "$stage/session/udmabuf-limits"
    printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
    printf '256\n' > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
    if run_return; then fail "$label was reported as restored"; fi
    equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1048576
    equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 256
    [ -e "$stage/session/udmabuf-limits" ] || fail "$label removed the ownership manifest"
    contains "not applied"
    cleanup
    echo "udmabuf-limit test: pass ($label fails closed)"
}

# The normal path: the renderer's manifest records the exact originals, the
# renderer raises the two limits, and the return restores both after SIGKILL.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
equals_file "$stage/session/udmabuf-limits" "oneios-udmabuf-v1
list_limit 1024 1048576
size_limit_mb 64 256"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
printf '256\n' > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
run_return || fail "the udmabuf-limit restore failed"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1024
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 64
[ ! -e "$stage/session/udmabuf-limits" ] || fail "the restored ownership manifest was left behind"
run_return || fail "the idempotent udmabuf-limit restore failed"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1024
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 64
cleanup
echo "udmabuf-limit test: pass (exact restore and idempotence)"

# The renderer's normal shutdown restores the values and removes its manifest
# before the return runs. The return must see no ownership record and do nothing.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
rm -f "$stage/session/udmabuf-limits"
run_return || fail "the no-manifest path failed"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1024
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 64
cleanup
echo "udmabuf-limit test: pass (the renderer's normal restore is idempotent)"

# A value changed by somebody else is not ours to overwrite.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
printf '2097152\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
printf '300\n' > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
run_return || fail "the ownership check failed"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 2097152
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 300
contains "it was left alone"
[ ! -e "$stage/session/udmabuf-limits" ] || fail "a lost ownership record was kept"
cleanup
echo "udmabuf-limit test: pass (a later owner's value is left alone)"

# A malformed current value cannot be ours to overwrite. The return leaves it
# alone and releases the manifest because ownership cannot be established.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
printf 'later-owner\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
run_return || fail "a malformed later value was reported as a restore failure"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" "later-owner"
contains "ownership was lost"
[ ! -e "$stage/session/udmabuf-limits" ] || fail "a non-numeric later value kept its ownership manifest"
cleanup
echo "udmabuf-limit test: pass (a malformed later value is left alone)"

# The manifest is the exact Rust-to-shell handoff. Its originals win over any
# time-of-switch snapshot (which no longer exists).
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
write_manifest "oneios-udmabuf-v1
list_limit 4096 1048576
size_limit_mb 32 256
"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
printf '256\n' > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
run_return || fail "the exact ownership handoff restore failed"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 4096
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 32
cleanup
echo "udmabuf-limit test: pass (the exact Rust ownership handoff is restored)"

# The renderer records only the limits it changes, so either single-record
# subset is valid when the other value was already at its target.
new_fixture SM-A175F 1048576 64
run_switch || fail "the list-only ownership-manifest save failed"
equals_file "$stage/session/udmabuf-limits" "oneios-udmabuf-v1
size_limit_mb 64 256"
printf '256\n' > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
run_return || fail "the list-only ownership handoff restore failed"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1048576
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 64
[ ! -e "$stage/session/udmabuf-limits" ] || fail "the list-only ownership manifest was left behind"
cleanup
echo "udmabuf-limit test: pass (a valid size-only ownership record is restored)"

new_fixture SM-A175F 1024 256
run_switch || fail "the size-only ownership-manifest save failed"
equals_file "$stage/session/udmabuf-limits" "oneios-udmabuf-v1
list_limit 1024 1048576"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
run_return || fail "the size-only ownership handoff restore failed"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1024
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 256
[ ! -e "$stage/session/udmabuf-limits" ] || fail "the size-only ownership manifest was left behind"
cleanup
echo "udmabuf-limit test: pass (a valid list-only ownership record is restored)"

# An original with the same digit count as its target exercises the portable
# decimal comparison used by every shell in the host-test matrix.
new_fixture SM-A175F 1000000 64
run_switch || fail "the equal-length ownership-manifest save failed"
equals_file "$stage/session/udmabuf-limits" "oneios-udmabuf-v1
list_limit 1000000 1048576
size_limit_mb 64 256"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
printf '256\n' > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
run_return || fail "the equal-length ownership handoff restore failed"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1000000
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 64
[ ! -e "$stage/session/udmabuf-limits" ] || fail "the equal-length ownership manifest was left behind"
cleanup
echo "udmabuf-limit test: pass (an equal-length original is compared portably)"

# A malformed manifest fails closed, is not applied, and remains for diagnosis
# or retry. No global value may change.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
write_manifest "oneios-udmabuf-v1
list_limit 1024 1048576
size_limit_mb 64 256 extra
"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
printf '256\n' > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
if run_return; then fail "a malformed ownership manifest was reported as restored"; fi
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1048576
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 256
[ -e "$stage/session/udmabuf-limits" ] || fail "the malformed ownership manifest was removed"
contains "not applied"
cleanup
echo "udmabuf-limit test: pass (a malformed manifest fails closed and remains)"

# The Rust-to-shell handoff is canonical: one exact header and one ASCII
# space between each record field. No whitespace variant is accepted.
reject_manifest_command "a header with trailing spaces" /bin/sh -c 'printf "oneios-udmabuf-v1\040\040\040\012list_limit 1024 1048576\012size_limit_mb 64 256\012"'
reject_manifest "a header with leading spaces" " oneios-udmabuf-v1
list_limit 1024 1048576
size_limit_mb 64 256
"
reject_manifest "a record with leading spaces" "oneios-udmabuf-v1
 list_limit 1024 1048576
size_limit_mb 64 256
"
reject_manifest "a record with repeated spaces" "oneios-udmabuf-v1
list_limit  1024 1048576
size_limit_mb 64 256
"
reject_manifest_command "a record with trailing spaces" /bin/sh -c 'printf "oneios-udmabuf-v1\012list_limit 1024 1048576\040\012size_limit_mb 64 256\012"'
reject_manifest "a list target other than the renderer's" "oneios-udmabuf-v1
list_limit 1024 999999
size_limit_mb 64 256
"
reject_manifest "a size target other than the renderer's" "oneios-udmabuf-v1
list_limit 1024 1048576
size_limit_mb 64 255
"
reject_manifest_command "a CRLF manifest" /bin/sh -c 'printf "oneios-udmabuf-v1\015\012list_limit 1024 1048576\015\012size_limit_mb 64 256\015\012"'
reject_manifest_command "a manifest containing NUL" /bin/sh -c 'printf "oneios-udmabuf-v1\012list_limit 1024 1048576\000\012size_limit_mb 64 256\012"'
reject_manifest_command "a tab-separated manifest" /bin/sh -c 'printf "oneios-udmabuf-v1\012list_limit\t1024 1048576\012size_limit_mb 64 256\012"'
reject_manifest_command "a manifest with an extra final newline" /bin/sh -c 'printf "oneios-udmabuf-v1\012list_limit 1024 1048576\012size_limit_mb 64 256\012\012"'
reject_manifest_command "a manifest with duplicate records" /bin/sh -c 'printf "oneios-udmabuf-v1\012list_limit 1024 1048576\012list_limit 2048 1048576\012size_limit_mb 64 256\012"'
reject_manifest_command "a manifest in the wrong record order" /bin/sh -c 'printf "oneios-udmabuf-v1\012size_limit_mb 64 256\012list_limit 1024 1048576\012"'
reject_manifest "a header-only manifest" "oneios-udmabuf-v1
"
reject_manifest_command "the largest u64 as an original" /bin/sh -c 'printf "oneios-udmabuf-v1\012list_limit 18446744073709551615 1048576\012size_limit_mb 64 256\012"'
reject_manifest_command "a u64 overflow as an original" /bin/sh -c 'printf "oneios-udmabuf-v1\012list_limit 18446744073709551616 1048576\012size_limit_mb 64 256\012"'

# The production fallback accepts only the root-owned, mode-0600 record. The
# fixture cannot chown to another uid, but it can prove that mode 0644 is
# rejected without touching either global value.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
chmod 644 "$stage/session/udmabuf-limits"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
printf '256\n' > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
if run_return; then fail "a mode-0644 ownership manifest was reported as restored"; fi
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1048576
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 256
[ -e "$stage/session/udmabuf-limits" ] || fail "the mode-0644 ownership manifest was removed"
contains "not 600"
cleanup
echo "udmabuf-limit test: pass (a mode-0644 ownership manifest fails closed)"

# An unterminated final record is malformed too; it must not be silently
# skipped and the other record must not be applied.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
printf '%s' "oneios-udmabuf-v1
list_limit 1024 1048576" > "$stage/session/udmabuf-limits"
chmod 600 "$stage/session/udmabuf-limits"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
if run_return; then fail "an unterminated ownership record was reported as restored"; fi
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1048576
[ -e "$stage/session/udmabuf-limits" ] || fail "the unterminated ownership manifest was removed"
contains "not newline-terminated"
cleanup
echo "udmabuf-limit test: pass (an unterminated final record fails closed)"

# A manifest from an earlier boot describes globals that this boot reset. It
# is discarded without writing either parameter.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
printf '256\n' > "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb"
printf '%s\n' boot-b > "$FIXTURE/proc/sys/kernel/random/boot_id"
run_return || fail "the cross-boot stale ownership path failed"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1048576
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 256
[ ! -e "$stage/session/udmabuf-limits" ] || fail "the cross-boot stale ownership manifest was kept"
contains "it was discarded"
cleanup
echo "udmabuf-limit test: pass (a cross-boot stale manifest is discarded without writing)"

# Without the switch's boot baseline there is no proof that the manifest
# belongs to this boot. The fallback fails closed and writes nothing.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
rm -f "$stage/control/base/boot_id"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
if run_return; then fail "a missing boot baseline was reported as a restore"; fi
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1048576
[ -e "$stage/session/udmabuf-limits" ] || fail "the ownership manifest was removed without a boot baseline"
contains "boot baseline is missing"
cleanup
echo "udmabuf-limit test: pass (a missing boot baseline fails closed)"

# A symlink is not a root-owned manifest and must never be followed.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
rm -f "$stage/session/udmabuf-limits"
printf '%s\n' "oneios-udmabuf-v1
list_limit 1024 1048576" > "$FIXTURE/other-manifest"
ln -s "$FIXTURE/other-manifest" "$stage/session/udmabuf-limits"
if run_return; then fail "a symlink ownership manifest was reported as restored"; fi
[ -L "$stage/session/udmabuf-limits" ] || fail "the symlink ownership manifest was removed"
cleanup
echo "udmabuf-limit test: pass (a symlink ownership manifest fails closed)"

# A failed write is reported as a failure. The production return turns that
# into its reboot failsafe; the manifest stays so a later return can retry.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
chmod 400 "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
if run_return; then fail "a failed udmabuf-limit restore was reported as success"; fi
contains "could not be restored"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1048576
[ -e "$stage/session/udmabuf-limits" ] || fail "the failed restore did not keep its manifest for retry"
chmod 600 "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
run_return || fail "the udmabuf-limit restore did not retry after the write failure"
equals_file "$FIXTURE/sys/module/udmabuf/parameters/list_limit" 1024
equals_file "$FIXTURE/sys/module/udmabuf/parameters/size_limit_mb" 64
[ ! -e "$stage/session/udmabuf-limits" ] || fail "the retried restore left its ownership manifest behind"
cleanup
echo "udmabuf-limit test: pass (a failed restore is reported and can be retried)"

# The production gate turns that same write failure into its reboot failsafe.
# The fake root has no reboot backend, so do_reboot exhausts its fallbacks and
# exits; the important evidence is the FAILSAFE line, the outcome record, and
# the retained ownership manifest.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
printf '1048576\n' > "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
chmod 400 "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
if run_return_failsafe; then fail "a failed production restore did not invoke the failsafe"; fi
contains "FAILSAFE"
contains "the A17's global udmabuf limits could not be restored"
grep -F "sys.powerctl reboot,oneios-inplace-failsafe" "$FIXTURE/setprop.log" >/dev/null ||
    fail "the production failsafe did not request the reboot property"
case "$(cat "$stage/return.outcome")" in failsafe*) ;; *) fail "the production failsafe outcome was not recorded" ;; esac
[ -e "$stage/session/udmabuf-limits" ] || fail "the production failsafe did not keep its manifest for retry"
chmod 600 "$FIXTURE/sys/module/udmabuf/parameters/list_limit"
cleanup
echo "udmabuf-limit test: pass (the production restore gate reaches its failsafe)"

# The test-only writer must fail rather than leave a session without the
# ownership handoff when the writable session directory cannot be written.
new_fixture SM-A175F 1024 64
chmod 500 "$stage/session"
if run_switch; then fail "an unwritable ownership-manifest session was reported as saved"; fi
contains "could not create the ownership manifest"
chmod 700 "$stage/session"
cleanup
echo "udmabuf-limit test: pass (an unwritable ownership handoff refuses)"

# An existing ownership record is never replaced silently: it may belong to a
# live renderer or be evidence left for the return's SIGKILL fallback.
new_fixture SM-A175F 1024 64
run_switch || fail "the A17 ownership-manifest save failed"
before=$(cat "$stage/session/udmabuf-limits")
if run_switch; then fail "an existing ownership manifest was replaced"; fi
contains "already exists"
equals_file "$stage/session/udmabuf-limits" "$before"
cleanup
echo "udmabuf-limit test: pass (an existing ownership manifest is not replaced)"

# Values already at or above the renderer's targets need no ownership record.
new_fixture SM-A175F 1048576 256
run_switch || fail "the A17 ownership-manifest save failed"
[ ! -e "$stage/session/udmabuf-limits" ] || fail "an unchanged limit was recorded for restoration"
cleanup
echo "udmabuf-limit test: pass (already-high limits need no ownership record)"

# Another phone has no A17 Mali path and no ownership record.
new_fixture SM-S928B 1024 64
run_switch || fail "the non-A17 ownership-manifest save failed"
[ ! -e "$stage/session/udmabuf-limits" ] || fail "a non-A17 ownership record was created"
cleanup
echo "udmabuf-limit test: pass (another phone is untouched)"
