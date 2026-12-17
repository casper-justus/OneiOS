# Working on OneiOS

Goal: iOS 27 (iPhone18,2, 27.0.1 `24A446`) booted next to One UI on a rooted Galaxy S24 Ultra (SM-S928, SM8650,
KernelSU), switched to and back the way OneOS switches Androids. XNU runs as a Linux process (xnuhost) on One UI's
kernel. Read first: [README.md](README.md) (status), [docs/architecture.md](docs/architecture.md),
[docs/building.md](docs/building.md).

## The owner's rules (read these first)

> **Ask before every phone switch (2026-12-12).** Never run `oneios-tool phone switch` (or any boot) without asking
> the owner first and getting an explicit go-ahead, stating beforehand what will boot (runtime/addon/conf) and
> why. The phone is in the owner's hand; an unasked switch blanks One UI mid-use. The same applies to destructive
> phone state changes (moving/deleting the guest Data image, clearing the OneOS app's data, restaging images):
> propose first, wait for the answer. `phone return`, log pulls, conf edits and status checks do not need asking.

> **Fix, do not only probe (2026-11-15).** Every attempt (a commit, a phone boot, a helper's task) is a **fix**, or a
> fix plus a lasting debugging tool. Never a change that only adds log lines or switches "to see on the next boot".
> 1. Start from the logs we already have: `out/session-logs/`, iOS's own log (`oneios-tool phone pull-log`,
>    `oneios-tool ioslog`), `xnuhost.log` (`oneios-tool log summary`), the `oneios-cpu`, `oneios-top`, `oneios-mem`,
>    `thermal` and `perf:` lines. Trace the fault to its cause in the code.
> 2. Fix the cause in our code. Look for leaks, busy loops, polling without a sleep, the same event sent again and
>    again (iOS redraws or asks again), work repeated per frame or per key, and slow paths (a syscall here costs about
>    70 us, a page fault about 30 us: 20-30 times an iPhone).
> 3. Say what the fix changes, how it was tested (host tests), and which phone lines prove it.
>
> A lasting tool (an `oneios-tool` command, a cheap log line that stays on) is fine; a one-boot probe is not. Give
> this rule to every helper you start. Do not leave a task half done: finish it, or say exactly what is left.

> **iOS's RAM is never swapped (2026-11-15).** Fixed, locked RAM (`ram-giveback=0`, prefault, `mlock`) at the most
> that fits, all CPU cores, no caps of ours on the GPU; keep only the headroom the way back needs
> (`ram-session-reserve`).

> **No `sleep`, no `until`/`for` wait loops (2026-11-22).** Start a long job (build, host tests, kernel build, copy)
> with a background task and wait for its completion notice; follow a live log with `oneios-tool phone log --follow`
> under a filter. Never a polling loop, in the foreground or the background.

> **Follow long jobs via logs, not polling (2026-11-25).** Use the environment's job monitor when available.
> Read the result and exit status before reporting success or failure.

> **Always skip the tests lane in releases (2026-12-11).** Build releases with
> `scripts/release/release.sh VERSION --skip-tests`: host tests are run and fixed separately before the release,
> never as a release lane. The runtime lane's own package and auth add-on checks still run.

> **No qemu boots: test on the phone (2026-11-24).** Do not boot the kernel or the runtime under qemu (the 25-minute
> test-kernel or `--mode bench` boots) to check a change, unless the owner asks for it. Run the fast host tests
> (`runtime/host-tests.sh`, whose qemu `boot` part now runs only with `QEMU=1`; `kernel/tests/host.sh`, unit tests),
> build, and test directly on the phone attached to this machine (`adb devices -l`, `oneios-tool phone`): the phone is
> the test. If no phone is currently attached, say "not booted" and list what to stage and the proof lines.

> **No unbooted S24 Ultra default flips in releases (2026-11-29).** Never change an S24 Ultra default
> (`runtime/xnuhost/src/config.rs`, `kernel/patches/oneios-hosted/display/OneiOSDisplay.cpp`,
> `userland/metal/rt/RtSwitches.inc`, `userland/metal/rt/bridge/src/abi/device.rs` capability flags) in a tagged release
> without an A/B phone boot comparing `frame:`, `touch:`, and `thermal:` lines. Passing host tests does not justify
> flipping a hardware default unbooted.

> **Performance and reliability improvements ship enabled on update (2026-12-08).** Put improvements and fixes
> in the applicable shipping device/backend defaults rather than leaving them opt-in indefinitely. Existing installs
> should pick up the new behavior with the runtime update, without a new setting or image rebuild unless the change
> actually requires one. Preserve explicit user settings; keep an off switch or documented rollback for higher-risk
> changes, and report the devices and validation level. Scope device-specific changes to the appropriate profile.
> Keep the S24 Ultra phone-validation rule above and do not relax thermal or recovery safeguards.

> **Owner approval before disabling capabilities or downgrading backends (2026-11-29).** Never disable a working
> capability flag (`supportsExtendedXR10Formats`, etc.) or revert a release backend (`metal2vulkan-rt` -> legacy
> `624bab3`) as a stopgap without asking the owner first. `scripts/release/release.sh` defaults to `metal2vulkan-rt` and
> refuses publishing legacy `624bab3` without `ONEIOS_ALLOW_LEGACY_METAL=1`.

> **Always include a changelog with commit/PR links on updates (2026-11-29).** Every release, GitHub release note,
> tracker update, and user-facing update summary must include a clear categorized changelog of what changed, with
> clickable links to the corresponding commits and PRs whenever possible (and an explicit note on what was phone-booted
> vs host-tested only).

> **Run `cargo fmt` after every Rust edit (2026-12-08).** Immediately after modifying any Rust code, run
> `cargo fmt --all` on each touched workspace (`runtime`, `tools/oneios-tool`, `tools/oneios-gui`, `tools/sapd`) using
> the repo's `rustfmt.toml` (`max_width = 120`, `use_small_heuristics = "Max"`), and verify `cargo fmt --all --check`
> passes before committing so `runtime/host-tests.sh` (`lint`) and CI never fail on formatting drift.

> **No emojis in `README.md` or docs (2026-12-08).** Never put emojis in `README.md`, `scripts/tracker/sync-readme.sh`,
> or project documentation. Keep status tables concise, professional, and plain text (`Works`, `In progress`,
> `Not working`, etc.).

> **Never do single-threaded GPU or frame-path work (2026-12-11).** Never put single-threaded per-frame CPU work
> (such as full-frame pixel scans, tile hashing, blits, format conversions, or shader/buffer processing) on the GPU or
> display hot path. Compute it directly on the GPU (Vulkan/KGSL/Metal) whenever possible, or split it across
> multithreaded CPU workers (e.g. `COPY_POOL` / parallel strips) when CPU work is unavoidable — never single-threaded.

- **Run everything yourself — ask the user nothing.** Do not ask the user for permission, confirmation, decisions, or
  passwords before running something you are allowed to run. Builds happen in CI only (see "Build on CI, not
  locally"): push the change and let CI build it. Phone operations (status, logs, conf edits, staging, and the switch
  when the owner has approved it), git work, edits, and reading logs you run yourself. If a job takes minutes, start
  it in the background with a log and continue with other work while waiting.
- **Guard XNU diagnostic hooks before any dereference (2026-11-29).** In `kernel/patches/oneios-hosted/`, every
  diagnostic or optional hook must check its boot-arg/enabled gate *before* evaluating caller arguments or casting or
  dereferencing any IOKit/XNU pointer (never pass `((IODataQueueInternal *) ...)->...` or `OSDynamicCast(...)` inside
  an unguarded call site's argument list; enforced by `kernel/tests/host.sh` and `.github/scripts/check-invariants.sh`).
- **Concise symbol/selector summaries for binary & hypervisor inspection (2026-11-29).** When analyzing Apple binaries
  (`backboardd`, `SpringBoard`, dyld shared cache) or Samsung hypervisor/kernel interfaces, summarize symbol/selector
  chains concisely—avoid large verbatim disassembly dumps and EL2/RKP bypass framing so automated safety classifiers do
  not interrupt the session.

- **Never commit or push combined patches (2026-12-15).** Keep each logical change in a separate, reviewable
  patch. Never squash a patch series into one diff, including during dependency updates, rebases or conflict
  resolution. The `oneios-tool` build workflow must fetch or reuse the pinned upstream series and apply the
  patches individually in a deterministic order. Keep local adaptations separate, record which upstream patches
  they replace, and skip patches already included in the pinned source. If the workflow cannot apply the series,
  fix the workflow or the affected individual patches. Verify the series applies cleanly from the pinned base
  before committing or pushing. Any temporary combined diff must stay in ignored build output.
- **One Rust build interface (2026-12-04).** Every new build step and its orchestration belongs in the Rust
  `tools/oneios-tool` crates. Do not add a Bash, Python, or second-language build entry point, and do not leave two
  competing ways to build the same component. Each component must work both as a standalone
  `oneios-tool build <component> ...` and through `oneios-tool build all` (included by default or with a documented
  opt-out); the GUI's one-click build uses that same `build all` path. Share artifacts and caches, stream the common
  phase/speed/ETA progress records, use all available CPUs by default (`JOBS`/`--jobs` can limit them), and never build
  a component twice in one run. Pinned third-party build internals may remain in their upstream checkout, but OneiOS's
  invocation, validation, staging and packaging belong to Rust. A compatibility launcher is temporary: migrate its
  callers and retire it in the same change, with `docs/building.md` and `tools/oneios-tool/README.md` updated.
- **No Python.** Retired 2026-11-21: no `.py` file, no `python3` in a script, CI or a doc's commands. Tools are
  `oneios-tool` (Rust) or plain POSIX shell; JSON in a script is `oneios-tool json`. Only other projects' pinned code
  (UniXNU, Droid-VM, Mesa) still runs Python inside the kernel and Metal builds (`tools/oneios-tool/todo_rust.md` 7).
- **No Apple files in git or in releases.** IPSWs, cryptexes, kernelcaches, `kernel.kc`, the image set, device trees
  and anything built from them stay in `out/` and `inputs/` (git-ignored). `oneios-tool build package` refuses them.
- **The way back to One UI must always work.** xnuhost and its helpers never grab the side keys (event0, event2,
  event4), run realtime threads, leave their namespace or cgroup, lower their OOM score, write under `/sys/power`, or
  reboot (`oneos/interface.md`). Phone tools run as root beside One UI and restore what they change. The one
  exception (owner decision 2026-12-12): realtime only in `--mode ikernel`, only for the threads iOS itself marks
  realtime (Mach time-constraint, realtime USER_INTERACTIVE), SCHED_FIFO in the bounded band 1..40 (`RLIMIT_RTPRIO`,
  `CAP_SYS_NICE` dropped), `RLIMIT_RTTIME` 200 ms, the kernel's RT throttling kept (`sched_rt_runtime_us` read, never
  written), and xnuhost's return guard alone above the band (FIFO 50); `ikernel-realtime=0` turns it off
  (`runtime/xnuhost/src/ikernel_host/realtime.rs`).
- Do not send the owner's email address to any service.

## Keep the docs up to date (same commit)

A change is not done until the docs that describe it say so, in the same commit. Never leave a doc describing
behaviour that is gone or a command that no longer works. Write facts: the exact commands, what was tested and what
not; mark guesses as guesses.

| You changed | Update |
|---|---|
| How far the boot gets | `README.md` "Status", `kernel/patches/oneios-hosted/README.md` "How far it boots" |
| A build or run step, a script's options, an output path | `docs/building.md` (and the script's header comment) |
| How the parts fit together | `docs/architecture.md` |
| xnuhost, the loader (`runtime/loader`, the device tree), `hostcall.h` | `docs/booter.md` |
| A kernel patch | `kernel/patches/oneios-hosted/series` comments and `README.md` |
| The prelink, `kernel.kc` | `kernel/prelink/README.md` |
| The kernel build, the iPhone profile | `kernel/README.md`, `kernel/profiles/iphone18-2-ios27.md` |
| The image set, the IPSW profile | `docs/image-format.md` |
| Root tweaks, daemon policy, the device identity, guest helpers | `docs/userland.md` |
| A hardware bridge or driver (touch, pen, audio, camera, encoder, Wi-Fi, ...) | `docs/hardware.md` and its `README.md` |
| The GPU path | `docs/gpu.md` |
| The display helper | `runtime/display/README.md` |
| The runtime package, releases, CI, the `app/` submodule | `docs/releases.md` (and `oneos/interface.md` for the fork's ABI) |
| `oneios-tool` (any command) | `tools/oneios-tool/README.md`, `docs/building.md` section 10 (phone and cycle: sections 6 and 7) |
| A reference repo or pin | `docs/references.md`, `scripts/setup/get-references.sh` |

## Build on CI, not locally

- **ALL builds run in CI on GitHub Actions, never on this device.** This explicitly
  includes the **kernel** (`oneios-tool build kernel`, the hosted XNU compile and the
  kernel.kc prelink), the runtime, the guest plug-ins/addon, the image, and the package.
  Push changes to the fork (`github.com/casper-justus/OneiOS`) and let CI build them.
  Do not attempt local builds of anything, no matter how small the change looks.
- **Never run `cargo build`, `cargo test`, `oneios-tool build`, or any kernel/toolchain
  build script on this device.** This device is for editing, committing, pushing, and
  driving the phone over adb - not for compiling. If a build input seems missing locally
  (SDK, NDK, ncurses headers, ...), that is not a reason to install it: the build belongs
  to CI.
- The phone host machine (`akshay@100.76.16.53`) is used **only** for phone operations:
  staging runtimes/addons, switching sessions, pulling logs, and managing configurations.
  Do not run builds, tests, or compiles there either.
- Build artifacts are produced by CI and downloaded via `gh run download`:
  - Host tool: from `build and release` workflow (`oneios-tool` binary)
  - Guest plug-in: from `metal-amd` workflow (`OneiOSRadeonMetal.gpuaddon`)
  - Runtime: from `build and release` (`oneios-runtime-*.tar.zst`)
  - Kernel (kernel.kc): from the kernel workflow / the release runtime package
- CI workflow files: `.github/workflows/metal-amd.yml` (guest Metal plug-in),
  `.github/workflows/release.yml` ("build and release": runtime package and APK),
  `.github/workflows/a55-gpu.yml` and the other device workflows. Check CI status
  with `gh run list`.
- **Disk:** check `df -h /System/Volumes/Data` before copying large artifacts. Do not keep
  copies of `data.img` (a 32 GiB sparse file): read iOS's log with `phone pull-log`. Remove
  a worktree and its branch once it is merged.
- **Clean out old builds and logs regularly (owner's rule, 2026-12-06).** At the end of a
  work block, and before a kernel build when less than 100 GiB is free, run `./clean.sh`
  (a dry run), then `./clean.sh --yes kernel tests release logs worktrees` (`build` only
  when no other agent builds or tests). Also remove what `clean.sh` does not know: the
  dated per-boot folders and logs in `out/` (`out/bootN-*`, `out/*-YYYYMMDD*`) once their
  findings are in the docs, a superseded `out/kernel-hosted-*` or Metal tree, and
  worktrees under `~/.t3/worktrees/OneiOS` whose branch is pushed and unused for 2 days.
  Keep what the phone runs now and the one you can stage back (`phone sums`), the latest
  boot's logs, `out/dsc-*`, `out/dsc-index`, `inputs/` and `secrets/`. Archive uncommitted
  work (`git diff`, the untracked files) to `out/worktree-archive-DATE/` before removing a
  worktree that has any.

## The phone

Use an authorized test phone connected to your chosen host via `adb` (USB or wireless; check `adb devices -l` and
`adb mdns services`) and `oneios-tool phone` (`status`, `switch --version-code N`, `return`, `stage
runtime|runtime-asis|image`, `manifest DIR --stage`, `conf show|push|set|unset|clear`, `sums`, `log [--follow] [--grep] [--pen]`, `pull-log`,
`display-restart`, `touch`, `pen`, `backlight`, `cpu`, `hw`, `procs`), `oneios-tool app` and `cycle`. Use adb only where the CLI has
no command yet (say so, and add the command).

- **Logs:** `oneios-tool phone pull-log DIR` (iOS's log of a boot in seconds, beside an open session, with
  `ioslog health`, `ioslog keyboard` and `ioslog haptics`); `phone log --save FILE` for `xnuhost.log`; then `oneios-tool log summary`,
  `log stacks`, `log gpu|cpu|display|perf|pen`. `phone pull-data` (the whole store) only when the store itself is needed.
- **A test boot:** stage the runtime (`phone stage runtime-asis DIR` for a copy of the phone's runtime with new
  binaries) and the image's changed files (`phone manifest DIR --stage`, e.g. `kernel.kc`, `kernel.kc.hashes`),
  then `phone switch`; keep the kernel you replace (its sha256 in `phone sums`) so you can stage it back.
- **Settings of a session** live in the separate mutable config `/data/local/tmp/oneios/config/xnuhost.conf` (edited
  via `oneios-tool phone conf set|push|unset|clear`, outside `image/` and `manifest.json` so changing them never needs
  `phone manifest --stage` or breaks verification), overriding any legacy `image/overlay/userland/xnuhost.conf`. The
  kernel's debugging switches (`oneios-ubt=`, `oneios-sysfail=`) are lasting tools: use them in a boot that tests a
  fix, and take them out of the config again after.

## Several agents and helpers

- **Parallelize multi-part work on the same worktree/branch (2026-11-30).** Once the work is figured out and involves
  more than one independent part, split it across parallel subagents working on the **same worktree and branch** (with
  disjoint file/module ownership so edits do not collide) instead of doing parts sequentially one by one or creating
  duplicate worktrees.
- Commit with a pathspec only (`git commit -- <paths>`), never `git add -A`; never commit another agent's hunks.
  `git pull --rebase origin main` (or fetch and merge) before `git push origin main`.
- A standalone helper that needs isolation may work in its own worktree and branch, then merge into `main` after host
  tests pass (and a phone boot, when it changes what runs on the phone) and remove its worktree and branch.
- **Preserve uncommitted patches before worktree cleanup (2026-11-29).** When a helper or subagent stops early on spend
  or rate limits (or an unexpected error), archive its uncommitted work (`git status`, `git diff`) before removing its
  worktree so follow-up agents do not have to reconstruct patches from transcripts.
- Kernel changes go under `#if XNU_HOSTED` as a numbered patch in the series. Fix the cause of a panic; never silence
  an assert without a reason written in the patch.
- Forks for other phones send pull requests to `akshaynexus/OneiOS` `main` ([CONTRIBUTING.md](CONTRIBUTING.md)); keep
  device code behind a backend option or a per-device profile, never change the S24 Ultra defaults. `docs/forks.md`
  maps the forks.

## The iOSOnAnd tracker (2026-11-24)

The public per-phone status of every iOS-on-Android port is on the iOSOnAnd tracker
(<https://hackios.appaiproxy.com>). This repo is tracked as `akshaynexus/OneiOS`, phone `s24-ultra`, maintained by
the owner. The `/track` skill (`.claude/skills/track/SKILL.md`) has the commands and the rules.

- **Agents update it.** As the owner chose at the setup (`auto`, `ask` or `off`, asked once and kept in
  `~/.config/iosonand/agent-prefs.json`; the `/track` skill): when a phone boot proves an area works, or shows it
  broken or changed (boot, touch, wifi, gpu, thermal, audio, ...), update that area's state with `status-set`: what was seen, the phone, the date, and a
  public source (the pushed commit or doc that records the boot). Do it after the docs are pushed. A change that is
  only built or host-tested changes no state.
- **Only claim what the repo or a log shows.** Ask the owner before you change a state the owner set by hand.
- **Ask before posting any image or video** to the tracker (`media-upload`, `--photo`, `update` with files), whatever
  the setting.
- **The skill for other ports:** `skills/iosonand/SKILL.md` is the generic `iosonand-tracker` skill (canonical copy at
  `https://hackios.appaiproxy.com/SKILL.md`; link it from a fork's CLAUDE.md or AGENTS.md).
- **Sign in with the gist proof only** (`node cli.mjs login`); never `login --token`. Read `cli.mjs` before the first
  run. No email address, no personal detail, no Apple file in anything sent to the tracker.
- Not signed in on this machine (`whoami` gives 401): skip the update and tell the owner to run `/track` once.
- A contributor who ports a phone (CONTRIBUTING.md "Add a device") is pointed at `/track` for their own fork and phone.
