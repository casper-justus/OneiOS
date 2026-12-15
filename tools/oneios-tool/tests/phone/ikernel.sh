# Sourced by tests/phone/run.sh (with lib.sh's helpers, HERE, W and TOOL set): `phone ikernel` against a stand-in
# phone of its own ($W/ikphone) and a stand-in build output ($W/ikout) whose bin/ikernel and bin/ikernel-ref are
# shell scripts that print their arguments (and, for --log, a line with an address that differs between runs) and
# whose bin/fwprep notes its calls in .fake/fwprep.log.
# Checked: the phone must be named (no serial: refused, nothing run); a model that is not the S24 Ultra's is refused;
# ONEIOS_ADB_DENY; stage (the files at their places, stage.sha256, a pushed file that is not the file sent);
# run before a root exists; run (the program and its arguments as ikernel's, fwprep registry and data first, the
# guest files copied into the root, the log kept, the exit status passed on); a word with shell characters refused
# before anything reaches the phone; boot (detached, in the cgroup, boot.log) and run refused while it runs; stop;
# status; log --file; diff (same after the addresses are masked; differ with --raw).
ikernel_checks() {
  local P=$W/ikphone O=$W/ikout before=${FAKE_PHONE:-} out st
  local I=$P/data/local/tmp/oneios/ikernel
  export FAKE_PHONE=$P
  make_phone "$P"
  mkdir -p "$P/sys/fs/cgroup"
  rm -rf "$O"; mkdir -p "$O/bin" "$O/guest/usr/local/bin" "$O/cache"
  for ik in ikernel ikernel-ref; do
    cat > "$O/bin/$ik" <<SH
#!/bin/sh
# the stand-in $ik: its arguments, then an address that is not the same from one run to the next
echo "args: \$*"
case "\$*" in *--log*) echo "trap at 0x\$(printf '%x' \$((\$\$ + 1048576)))" ;; esac
case "\$*" in */sbin/launchd*) exec sleep 30 ;; esac
case "\$*" in *fail*) exit 7 ;; esac
exit 0
SH
  done
  cat > "$O/bin/fwprep" <<'SH'
#!/bin/sh
echo "$*" >> "$FAKE_PHONE/.fake/fwprep.log"
SH
  echo "guest program" > "$O/guest/usr/local/bin/hello"
  echo "a cache file, never staged" > "$O/cache/x"
  chmod 755 "$O/bin/"*
  ik() { ANDROID_SERIAL=FAKE0001 "$TOOL" phone ikernel "$@"; }

  # ---- the phone is named and checked
  check "ikernel: no serial is refused" 1 "needs the phone named" env -u ANDROID_SERIAL "$TOOL" phone ikernel status
  check "ikernel: ONEIOS_ADB_DENY" 1 "is in ONEIOS_ADB_DENY" env ONEIOS_ADB_DENY=x,FAKE0001 ANDROID_SERIAL=FAKE0001 "$TOOL" phone ikernel status
  printf '[ro.product.model]: [iPhone]\n' > "$P/.fake/props"
  check "ikernel: another model is refused" 1 "says it is \"iPhone\", not one of SM-S928" ik status
  check "ikernel: ONEIOS_IKERNEL_MODELS names others" 0 "root: none" env ONEIOS_IKERNEL_MODELS=iPhone ANDROID_SERIAL=FAKE0001 "$TOOL" phone ikernel status
  rm -f "$P/.fake/props"

  # ---- stage
  check "ikernel stage: a folder without an ikernel" 1 "has no bin/ikernel" ik stage "$W"
  check "ikernel stage" 0 "staged 4 files in /data/local/tmp/oneios/ikernel" ik stage "$O"
  cmp -s "$O/bin/ikernel" "$I/bin/ikernel" && cmp -s "$O/guest/usr/local/bin/hello" "$I/guest/usr/local/bin/hello" && [ -x "$I/bin/ikernel-ref" ] \
    && [ ! -e "$I/cache" ] && [ "$(wc -l < "$I/stage.sha256")" = 4 ] && [ ! -e "$P/data/local/tmp/oneios-ikernel-push" ] \
    && ok "ikernel stage: the files at their places, executable, stage.sha256, the push folder gone" || bad "ikernel stage: the staged files" "$(ls -R "$I" | tr '\n' ' ')"
  check "ikernel stage: a copy that is not the file sent" 1 "not the file sent" env FAKE_PUSH_CORRUPT=1 ANDROID_SERIAL=FAKE0001 "$TOOL" phone ikernel stage "$O"
  cmp -s "$O/bin/ikernel" "$I/bin/ikernel" && ok "ikernel stage: nothing placed from a bad copy" || bad "ikernel stage: a bad copy was placed"
  ik stage "$O" > /dev/null 2>&1

  # ---- run
  check "ikernel run: no root yet" 1 "no iOS root in .*phone ikernel prepare-root first" ik run /usr/local/bin/hello
  mkdir -p "$I/root/sbin"; echo launchd > "$I/root/sbin/launchd"
  check "ikernel run: shell characters refused" 1 "does not put into a root shell" ik run /usr/local/bin/hello 'a;id'
  check "ikernel run: a relative program refused" 1 "not an absolute path" ik run hello
  out=$(ik run --log trap /usr/local/bin/hello a=1 2>&1); st=$?
  [ $st = 0 ] && printf '%s\n' "$out" | grep -q "^args: --root root --panel-port 0 --log trap /usr/local/bin/hello a=1$" \
    && ok "ikernel run: the Rust port with the program and its arguments, status 0" || bad "ikernel run" "status $st: $(printf '%s' "$out" | tr '\n' '|')"
  grep -q "^registry -root .*/ikernel/root$" "$P/.fake/fwprep.log" && grep -q "^data -root .*/ikernel/root -ikernel .*/ikernel/bin/ikernel$" "$P/.fake/fwprep.log" \
    && ok "ikernel run: fwprep registry and data first" || bad "ikernel run: fwprep" "$(cat "$P/.fake/fwprep.log" 2>/dev/null | tr '\n' '|')"
  [ -f "$I/root/usr/local/bin/hello" ] && grep -q "^args:" "$I/logs/run.log" && [ ! -d "$P/sys/fs/cgroup/oneios_ikernel" ] \
    && ok "ikernel run: the guest files in the root, logs/run.log kept, the cgroup removed" || bad "ikernel run: root, log, cgroup"
  check "ikernel run --ref: a failing program's status" 7 "args: .*fail" ik run --ref /usr/local/bin/fail
  check "ikernel log --file run-ref" 0 "args: " ik log --file run-ref
  check "ikernel log --file x refused" 1 "boot, run, run-ref or prepare" ik log --file x

  # ---- boot, run refused while it runs, status, stop
  check "ikernel boot" 0 "ikernel-ref booting /sbin/launchd" ik boot --ref -- --only SpringBoard
  grep -q -- "--root root --only SpringBoard /sbin/launchd" "$I/logs/boot.log" && [ -s "$P/sys/fs/cgroup/oneios_ikernel/cgroup.procs" ] \
    && ok "ikernel boot: launchd's command line, its pid in the cgroup" || bad "ikernel boot: log or cgroup" "$(cat "$I/logs/boot.log" 2>/dev/null)"
  check "ikernel run while booted is refused" 1 "ikernel is running .*phone ikernel stop first" ik run /usr/local/bin/hello
  check "ikernel boot while booted is refused" 1 "ikernel is running" ik boot
  check "ikernel status" 0 "running: [1-9][0-9]* processes" ik status
  check "ikernel log" 0 "only SpringBoard /sbin/launchd" ik log --tail 5
  local pid; pid=$(head -n 1 "$P/sys/fs/cgroup/oneios_ikernel/cgroup.procs")
  check "ikernel stop" 0 "ikernel stopped: [1-9][0-9]* processes ended" ik stop
  ! kill -0 "$pid" 2>/dev/null && [ ! -d "$P/sys/fs/cgroup/oneios_ikernel" ] && ok "ikernel stop: the process gone, the cgroup removed" || bad "ikernel stop: pid $pid"
  check "ikernel stop with nothing running" 0 "ikernel stopped: 0 processes ended" ik stop

  # ---- diff
  check "ikernel diff: the same log once addresses are masked" 0 "^same: 2 lines" ik diff --log trap --out "$W/ikdiff" /usr/local/bin/hello
  [ -f "$W/ikdiff/ikernel-ref.log" ] && [ -f "$W/ikdiff/ikernel.log" ] && ok "ikernel diff: both logs kept" || bad "ikernel diff: logs"
  check "ikernel diff --raw: the stand-ins differ" 1 "^differ: 1 lines only in ikernel-ref, 1 only in ikernel" ik diff --raw --log trap --out "$W/ikdiff2" /usr/local/bin/hello

  # ---- prepare-root's refusals (the download itself is the phone's)
  check "ikernel prepare-root: no staged runtime tool" 1 "runtime/bin/oneios-tool" ik prepare-root --force
  printf '#!/bin/sh\nexit 0\n' > "$P/data/local/tmp/oneios/runtime/bin/oneios-tool"; chmod 755 "$P/data/local/tmp/oneios/runtime/bin/oneios-tool"
  check "ikernel prepare-root: the root is there" 1 "the root is made already" ik prepare-root
  check "ikernel prepare-root: too little free space" 1 "less than 999999 GB" ik prepare-root --force --min-free-gb 999999
  check "ikernel prepare-root: --ipsw on this computer" 1 "an https URL or the absolute path" ik prepare-root --ipsw x.ipsw
  export FAKE_PHONE=$before
}
