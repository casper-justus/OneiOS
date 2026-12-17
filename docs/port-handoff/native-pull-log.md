# Pull the live iKernel unified log

Run this during the native takeover. Choose a fresh directory on a volume with room for the decoded text.
The example uses the matching 24B156 cache outside this worktree.

```sh
T=tools/oneios-tool/target/debug/oneios-tool
$T phone pull-log out/native-capture --native --dyld-cache ../../out/dsc-24B156/dyld_shared_cache_arm64e --keep
```

Omit `--dyld-cache MAIN` to use only the phone's string tables. Some messages may lack format strings.
The main cache and its siblings stay on the host. The command writes `ioslog.txt`, `ioslog-health.txt`,
`ioslog-keyboard.txt` and `ioslog-haptics.txt` with mode 0600. Only counts and progress go to the console.
Keep the files private, including the reports. They can contain identifiers, addresses and message text.

By default the host deletes the raw capture after decoding. With `--keep`, a complete transfer remains in
`out/native-capture/native/db/` even if decoding fails. To decode it again, use a private destination.

```sh
umask 077
$T ioslog show out/native-capture/native --boot last \
    --dyld-cache ../../out/dsc-24B156/dyld_shared_cache_arm64e -o out/native-capture/redecoded.txt
```

## Session and file selection

The hosted Data image can belong to a different run. The native takeover writes its unified log under
`/data/local/tmp/oneios/ikernel-root/private/var/db`. The command checks that
`/data/local/tmp/oneios/session/xnuhost.pid` identifies a live `xnuhost --mode ikernel` process and
rechecks the PID before and after streaming. It never falls back to the hosted image or a saved text log.
`--live` and `--boot` conflict with `--native`.

- From `diagnostics/Persist` and `diagnostics/Special`, only 16-hex-digit `.tracev3` files strictly newer
  than the PID file qualify. The shell tests each file with `-nt`. A missing session or no current
  traces is an error. Logd may still be buffering the latest events.
- Time mappings and string tables can predate the session. The reader admits 16-hex-digit `.timesync`
  files in `diagnostics/timesync`, two plus thirty hex digits in `uuidtext/XX/...`, and 32 hex digits in
  `uuidtext/dsc`. The host selects the last boot during decoding.
- The phone streams named files through `toybox tar` without a temporary copy. The host accepts up to
  8,192 regular files and 512 MiB of payload in a new mode-0700 directory under the requested destination.
  Links, path overrides, duplicate names, invalid checksums and incomplete transfers fail validation.

## Verification

Host-tested with synthetic files and fake adb using the saved boot39 early capture from the S24 Ultra.
With the matching cache, two traces plus metadata (15,426,514 bytes) decoded to 100,913,681 bytes of text.
On S24 Ultra Boot 40 the first live pull decoded two traces (10,053,638 bytes with metadata).
A later pull decoded five (31,664,086 bytes with metadata) and showed the Wi-Fi routability
timeouts. Both wrote the three private reports. Verify the
expected event locally in the report or decoded file before attributing it to that switch.

```sh
cd tools/oneios-tool
cargo test --locked -p oneios-phone --lib -- pull_log pulllog
```
