# Brief for every agent on the ikernel port

Read this, then `docs/port-handoff/README.md`, then your part's note `docs/port-handoff/<part>.md`.

## Where

- Worktree: `/home/akshay/Documents/GitHub/OneiOS/out/wt-native-runtime`, branch `native-runtime/ikernel-rust`. Work
  only there. Many agents share this one worktree at the same time, each in its own paths.
- Reference source (read only, git-ignored): `/home/akshay/Documents/GitHub/OneiOS/out/ref/idroid`, a clean clone of
  tiann/iDroid at commit `2340844` (GPL-3.0-or-later). `kernel/` is the ikernel, `gpu/host` the GPU host,
  `tools/fwprep` the Go firmware prep, `app/` the Android app (reference for the bridge only).
- Archive of earlier stopped runs: `out/session-logs/codex-wip-20261212/`, `out/session-logs/agents-wip-20261213/`.

## What

A one-to-one Rust port: same function names (snake_case), behaviour, constants, struct layouts, log text and error
paths as the C/C++/Go, so a C++ run and a Rust run can be diffed log line by log line (`oneios-tool phone ikernel
diff`). No redesign, no "planning" layers, no stubs that pretend to work: a function is either ported in full or
left with `todo!()` and listed in your handoff note. `unsafe` is fine where the C++ does raw memory, syscalls or
shared memory. The ikernel is built static for `aarch64-linux-android` with `panic = "abort"`.

## Rules (owner rules, CLAUDE.md)

- Commit with a pathspec only: `git add -- <your paths>` then `git commit -m ... -- <your paths>`. Never `git add -A`,
  never commit other paths. Never `git pull --rebase`, `git stash`, `git checkout --`, `git reset` in this worktree.
- After each finished unit (one module or one command): `cargo fmt --all` in your crate, build/tests, commit,
  update your handoff note in the same commit, `git push origin native-runtime/ikernel-rust`. If the push is
  rejected because another agent pushed: `git fetch origin` then `git merge --no-edit origin/native-runtime/ikernel-rust`
  (only if `git status` shows none of your files conflicted), then push again. Never force push.
- Fix, do not only probe. No `sleep`, no polling loops. No Python. No qemu. No Apple files in git. No emojis in docs.
  Docs change in the same commit. Never put single-threaded per-frame work on the frame path.
- Never use the adb device `192.168.1.50:5555` (the owner's iPhone). Any phone command: `ANDROID_SERIAL=R5CX315X6FT`.
  You do not need the phone for this task; do not boot anything on it.
- GPL code stays in the GPL crates (`runtime/ikernel`, `runtime/ikernel-gpuhost`, `tools/oneios-tool/crates/oneios-fwprep`).
  MIT xnuhost implements wire protocols from their description, never copies GPL code.
- Owner decision 2026-12-12: in ikernel mode iOS gets every CPU core, the whole RAM on demand (no locked pool, no RAM
  block, no prefault) and no OneiOS CPU/GPU caps, plus bounded realtime (SCHED_FIFO 1..40, RLIMIT_RTTIME, kernel RT
  throttling kept on, `ikernel-realtime=0` off switch) for threads iOS itself marks realtime.
- Shared contract of `runtime/ikernel` (owned by the base part): `main.rs`, `build.rs`, `Cargo.toml`, `gen.rs`,
  `entry.S`, `global.rs`, `sys.rs`, `lock.rs`, `log.rs`, `path.rs`, `macho.rs`, `commpage.rs`, `identity.rs`,
  `isa_compat.rs`. Group agents (G1-G7) do not edit these; if you need a type or helper that the base has not ported
  yet, port the C++ header's piece into your own module with a `// TODO(base): move to <file>` note and list it in
  your handoff note. Declaring your module in `main.rs` is the base's job; until it is, check your module with the
  base's current tree by temporarily adding the `mod` line locally and do not commit `main.rs`.

## Before your run ends

When usage runs low, or you are done: commit what compiles, write your handoff note (done, in progress, next step,
exact test commands, known failures), push. Your last message: the commits you pushed and what is left.

## Central record of agents (local)

Every agent has a folder in `/home/akshay/Documents/GitHub/OneiOS/out/agents/<name>/` (git-ignored), listed in
`out/agents/REGISTRY.md` with its provider, owned files, T3 thread id and transcript path. Keep
`out/agents/<name>/status.md` current after every unit (done, in progress, next step, commits, test commands,
failures, your transcript path) and put scratch files, logs and drafts in `out/agents/<name>/files/`, not in `/tmp`.
To take over a stopped agent, follow `out/agents/README.md`.
