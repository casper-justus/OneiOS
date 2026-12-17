# One iOS screenshot during native takeover

The host CLI can request one [ordinary iOS screenshot](../phone-takeover-screenshot.md)
from a running iKernel session. **A successful capture leaves the original in guest
Photos.** Only run this on an unlocked, non-sensitive screen when that save is intended.
Use a fresh local path inside a private directory, outside a benchmark interval.

```sh
umask 077
mkdir -p out/private
oneios-tool phone --serial SERIAL screenshot --out out/private/current.png
```

The CLI sends the normal Power + Volume Up chord once. iOS controls capture restrictions,
the preview and saving. The command needs an SDR PNG saved within 12 seconds. With
Full-Screen Previews enabled, iOS may wait for a manual save. The CLI leaves the preview
alone. It never changes preferences, deletes a photo, or retries the chord. If the guest
did not save a PNG, inspect the preview before deciding whether to take another shot.
An HEIC photo cannot be distinguished from a camera photo by its filename alone and is
never downloaded. Keep the image private.

## Changelog

- **Storage.** The [original screenshot command](https://github.com/akshaynexus/OneiOS/pull/184)
  used the hosted APFS Data image. [PR 275](https://github.com/akshaynexus/OneiOS/pull/275)
  selects storage from the running xnuhost process. Native sessions use
  `/data/local/tmp/oneios/ikernel-root/private/var/mobile/Media/DCIM` directly, with
  no temporary phone copy or fallback to `data.img`. Hosted XNU keeps its APFS path.
  Only the host tool needs rebuilding.
- **Session and file checks.** The native path checks the live PID, takeover log, ready
  marker and active panel before input. It refuses a pending return to One UI. Exactly
  one new `NNNAPPLE/IMG_NNNN.PNG` name must appear. No existing photo payload is requested.
  Keep other photo saves idle because a filename alone cannot prove the origin of an
  unrelated new PNG. The reader checks the open file's path, link count, modification
  time and size and confirms the same session after streaming. The host checks PNG
  framing and chunk checksums, limits the image to 32 MiB and creates a new mode-0600
  file. No panel stream, scanout read, listener or screen recording is involved.

## Verification

On the host, replay of the Galaxy S24 Ultra Boot 39 log accepted the matching
`xnuhost: session ABI 1, mode takeover, pid …`, `ikernel: panel power on, refresh 120 Hz`
and `guest ready: first frame` lines. It rejected a different PID or engine. The guest
log recorded `screenshot configured for lock + volume up`. These lines show the session
and key mapping only. The new command was **host-tested only, not booted**. A live
check requires a successful `Guest screenshot saved to …` message and private inspection
that the PNG shows the intended current screen.

```sh
cd tools/oneios-tool
cargo fmt --all --check
cargo test --locked --offline -p oneios-phone --lib screenshot::
```
