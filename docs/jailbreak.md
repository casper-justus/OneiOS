# Optional Rootless Jailbreak Support (`ikernel`)

OneiOS provides **strictly opt-in** rootless jailbreak support for the native `ikernel` runtime:

- **Procursus rootless bootstrap** installed under `/var/jb` (`dpkg`, `apt`, coreutils, `dash`/`bash`, CLI tools)
- **Sileo** (`org.coolstar.sileo`) rootless package manager
- **Opt-in ElleKit tweak injection** separated from bootstrap installation
- **Automatic SpringBoard Safe Mode crash recovery** with backtrace culprit attribution

This subsystem is ported from upstream [`tiann/iDroid#1381`](https://github.com/tiann/iDroid/pull/1381) by `tqmane`
(GPL-3.0-or-later for `runtime/ikernel/src/jailbreak.rs`; MIT for `tools/oneios-tool/crates/oneios-tool/src/jailbreak.rs`)
and adapted to OneiOS's opt-in configuration, Rust build interface, and security boundaries.

> **Status:** Host-tested only (14 standalone unit tests passing across `runtime/ikernel/src/jailbreak.rs` and
> `tools/oneios-tool/crates/oneios-tool/src/jailbreak.rs`). Not yet wired into `ikernel` or phone-booted on the Galaxy
> S24 Ultra.

## Opt-In Gates (Default Off)

Stock `ikernel` boots are completely unaffected unless the user explicitly opts in. Bootstrap installation and tweak
injection are separated into two independent gates:

| Feature | `xnuhost.conf` switch | Environment variable | Guest root marker | Default |
|---|---|---|---|---|
| Rootless `/var/jb` support | `ikernel-jailbreak=1` | `ONEIOS_IKERNEL_JAILBREAK=1` | `/var/jb/.oneios_jb_enabled` | **Off (`0`)** |
| ElleKit tweak injection | `ikernel-tweaks=1` | `ONEIOS_IKERNEL_TWEAKS=1` | `/var/jb/.oneios_tweaks_enabled` | **Off (`0`)** |

Precedence rules:

1. An explicit `ONEIOS_IKERNEL_JAILBREAK=0` (`ikernel-jailbreak=0`) forces both jailbreak support and tweak injection
   off, even if guest marker files exist.
2. Tweak injection requires jailbreak support to be enabled; setting `ONEIOS_IKERNEL_TWEAKS=1` alone while jailbreak is
   off has no effect.
3. An explicit `ONEIOS_IKERNEL_TWEAKS=0` (`ikernel-tweaks=0`) disables ElleKit tweak injection while keeping `/var/jb`
   CLI tools and Sileo available.

## On-Demand Bootstrap Assembly (No Binaries in Git)

OneiOS does not commit Procursus, Sileo, ElleKit, or Apple binaries to git. Once wired into `oneios-tool`, the optional
CLI downloads and verifies artifacts on demand into `out/ikernel-cache/jailbreak/`:

```sh
# Download Procursus iphoneos-arm64 bootstrap + Sileo 2.5.1, verify SHA-256,
# assemble jb.tar.gz with virtual dpkg packages and iOS 27 launchctl/uicache shims:
oneios-tool build ikernel jailbreak

# Or unpack a user-supplied archive safely into a local staging directory:
oneios-tool phone ikernel jailbreak unpack --archive /path/to/jb.tar.gz --dest /path/to/root/private/var/jb

# Manage opt-in markers and Safe Mode recovery on the phone:
oneios-tool phone ikernel jailbreak status
oneios-tool phone ikernel jailbreak enable
oneios-tool phone ikernel jailbreak enable-tweaks
oneios-tool phone ikernel jailbreak safe-mode-reset
```

The pure-Rust tar extractor (`tools/oneios-tool/crates/oneios-tool/src/jailbreak.rs`) enforces:

- POSIX ustar, PAX (`x`/`g`), and GNU LongName (`L`/`K`) support
- Rejection of `..` path traversal, backslashes, NUL bytes, and writes through symlinked ancestor directories
- Validation of symlink targets (no relative escape above `/var/jb`; absolute targets restricted to `/var/jb` or
  `/private/var/jb`)
- Validation of hardlink targets inside the destination root, with an atomic regular-file copy fallback when Android
  SELinux denies hard links
- Stripping of setuid (`04000`) and setgid (`02000`) mode bits on extraction
- Upgrade-safe preservation of user `Library/dpkg/status`, `Library/dpkg/info/*`, `etc/apt/sources.list*`,
  `etc/apt/sileo.list.d/*`, `etc/apt/trusted.gpg.d/*`, and `var/lib/apt/{lists,sileolists}/*`

## ElleKit Tweak Injection and Automatic SpringBoard Safe Mode

When both `jailbreak` and `tweaks` are opted in:

1. `ikernel` checks whether the executable is SpringBoard (`/System/Library/CoreServices/SpringBoard.app/SpringBoard`)
   or a foreground UIKit `.app/` bundle (excluding `.appex/` extensions and system daemons).
2. `ikernel` only injects `/var/jb/usr/lib/TweakInject.dylib` (or fallback `/var/jb/usr/lib/ellekit/libinjector.dylib`)
   when the injector exists **and** at least one third-party `.dylib` is present in `/var/jb/usr/lib/TweakInject` or
   `/var/jb/Library/MobileSubstrate/DynamicLibraries`.
3. Every injected process is flagged `Proc::tweak_injected = true` in the process table.

### Automatic Safe Mode Recovery

To prevent a broken tweak from boot-looping SpringBoard:

- `SafeModeState` lives in `ikernel`'s shared-memory process table (`#[repr(C)]`, atomic fields) so crash counts survive
  `launchd` respawning SpringBoard.
- If a `tweak_injected` SpringBoard terminates on a fatal crash signal (`SIGILL`, `SIGTRAP`, `SIGABRT`, `SIGBUS`, or
  `SIGSEGV`) within **60 seconds** of launch, the crash counter increments.
- During `signals::crash_report`, `identify_tweak_culprit_from_maps` walks `pc`, `lr`, and the arm64 frame-pointer chain
  (masking PAC bits `& 0x0000_007F_FFFF_FFFF`) against `/proc/self/maps` to attribute the faulting `.dylib` while
  excluding ElleKit/Substrate infrastructure and `liboneios-ultra-island.dylib`. If no tweak frame is on the stack, it
  records the loaded third-party tweak list as a fallback.
- After **2 consecutive startup crashes** within the 60-second window, the next SpringBoard exec triggers Safe Mode:
  - Emits `ikernel: jailbreak: safe mode triggered (crashes=2, culprit=..., exact=0|1); suppressing /var/jb ElleKit injection while keeping OneiOS system shims intact`.
  - Atomically writes `/private/var/idroid/safe-mode.txt` and `/var/jb/.oneios_safe_mode`.
  - Suppresses `/var/jb` ElleKit injection for SpringBoard while keeping OneiOS's own system shims (such as
    `/usr/local/lib/liboneios-ultra-island.dylib`) active.
- Running stably for 60+ seconds or exiting cleanly (`status == 0`) resets the consecutive crash counter automatically.
- To exit Safe Mode after removing the incompatible tweak in Sileo, run
  `oneios-tool phone ikernel jailbreak safe-mode-reset` (or remove `/var/jb/.oneios_safe_mode` and
  `/private/var/idroid/safe-mode.txt`).

## Security Boundaries

- **No ambient root elevation or setuid in `ikernel`:** `allow_jb_setuid` always returns `false`. Privileged Sileo
  package operations are designed to go through a peer-authenticated `AF_UNIX` (`SOL_LOCAL` / `LOCAL_PEERPID`) guest
  service (`pkgd.sock`), matching upstream `tiann/iDroid#1381`, never unrestricted `giveMeRoot` wrappers or path-based
  kernel elevation.
- **Scoped `CS_STATUS` relaxation:** `cs_status_flags` only drops `CS_HARD | CS_KILL | CS_RESTRICT | CS_REQUIRE_LV` and
  sets `CS_DEBUGGED` for processes with `Proc::tweak_injected == true`. Unrelated processes — including non-injected
  `/var/jb` binaries and processes that set `DYLD_INSERT_LIBRARIES` themselves — retain unmodified hardened platform
  flags.
- **Root-owned package metadata:** `/var/jb/Library/dpkg` and `/var/jb/etc/apt/sources.list.d` remain `0755` root-owned
  and protected from non-root `chown`. Only `/var/jb/var/lib/apt/sileolists` and `/var/jb/tmp` are writable by `mobile`.
- **One UI return path unchanged:** No side-key grabs, realtime threads, cgroup escapes, OOM score changes, or
  `/sys/power` writes are added.

## Rollback

To immediately disable all jailbreak behavior without rebuilding the image or runtime:

```sh
# Disable via session config (overrides guest markers):
oneios-tool phone conf set ikernel-jailbreak 0
oneios-tool phone conf set ikernel-tweaks 0

# Or disable tweaks only while keeping /var/jb CLI tools:
oneios-tool phone conf set ikernel-tweaks 0
```

To remove the rootless environment completely, delete `/private/var/jb` and `/private/var/idroid/safe-mode.txt` from the
`ikernel` guest root.

## Planned Phone Boot Proof Lines

Once wired and booted on an authorized Galaxy S24 Ultra (`SM-S928`), verify both stock and opt-in sessions:

1. **Stock regression check (`ikernel-jailbreak=0`, default):**
   - No `ikernel: jailbreak:` lines appear.
   - `SpringBoard` loads `/usr/local/lib/liboneios-ultra-island.dylib` only (no `/var/jb` injector).
   - `csops(CS_OPS_STATUS)` preserves hardened platform flags and leaves `CS_DEBUGGED` clear.
2. **Opt-in bootstrap + Safe Mode check (`ikernel-jailbreak=1`, `ikernel-tweaks=1`):**
   - `AF_UNIX` `getsockopt(SOL_LOCAL, LOCAL_PEERPID)` returns the peer's guest PID.
   - `dpkg`/`tar` timestamp updates succeed without `EINVAL` (Darwin 32-bit `tv_usec` decode).
   - Deliberate SpringBoard tweak crash twice within 60 s logs `ikernel: jailbreak: safe mode triggered`, writes
     `/private/var/idroid/safe-mode.txt` and `/var/jb/.oneios_safe_mode`, and relaunches SpringBoard cleanly with
     Ultra Island intact.
