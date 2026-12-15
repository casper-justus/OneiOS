#!/bin/bash
# Remove build outputs and caches of this checkout. Dry run unless --yes: it lists what it would remove and the size.
#
#   ./clean.sh [--yes] [CATEGORY...]
#
# Categories (default: build):
#   build      cargo target/ dirs (runtime, tools, testkernel, stub, sapd, keystore-tee, the GUI's target-*), the
#              runtime's and the app's CMake/Gradle build/ dirs and .gradle caches
#   kernel     the hosted kernel build trees: out/kernel*, out/hosted-*, out/prelink*
#   tests      host-test scratch: out/host-tests, out/test*, runtime/target/host-tests-*
#   release    packages and release scratch: out/release, out/package*, out/stage*
#   logs       logs/ and out/session-logs (iOS logs pulled from the phone: keep them while you still need them)
#   images     out/image* (the image sets: rebuilt from inputs/ by scripts/image/build.sh, which takes long)
#   worktrees  git worktrees of this repo, wherever they are (out/, T3 Code's ~/.t3/worktrees/OneiOS, ...), with no
#              tracked changes whose commits are safe on origin: merged into origin/main; or the branch pushed and
#              its pull request merged; or pushed (detached: HEAD on an origin branch) and unused for 2 days.
#              Untracked files are archived to out/worktree-archive-DATE/ first; the local branch is deleted too
#   all        every category above except images and worktrees
#
# Never touched: inputs/, secrets/, external/, Firmware/, tracked files, and any directory that holds a tracked
# file (tools/oneios-tool/tests/kernelgen/golden/build/ is tracked on purpose). A worktree with uncommitted changes
# is reported, never removed (CLAUDE.md: preserve uncommitted patches).
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
cd "$ROOT"

yes=0
cats=()
for arg in "$@"; do
  case $arg in
    --yes|-y) yes=1 ;;
    -h|--help) sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    build|kernel|tests|release|logs|images|worktrees) cats+=("$arg") ;;
    all) cats+=(build kernel tests release logs) ;;
    *) echo "clean.sh: unknown argument '$arg' (./clean.sh --help)" >&2; exit 2 ;;
  esac
done
[ ${#cats[@]} -gt 0 ] || cats=(build)

total=0
# Remove one path if it exists, is inside the checkout, is git-ignored and holds no tracked file.
consider() {
  local p=$1
  [ -e "$p" ] || [ -L "$p" ] || return 0
  case "$p" in
    inputs|inputs/*|secrets|secrets/*|external|external/*|Firmware|Firmware/*|.git|.git/*) return 0 ;;
  esac
  # A path in a submodule (app/) is checked by that submodule's own git.
  local repo=. rel=$p sub
  for sub in $(git config --file .gitmodules --get-regexp '\.path$' 2>/dev/null | awk '{print $2}'); do
    case "$p" in "$sub"/*) repo=$sub; rel=${p#"$sub"/} ;; esac
  done
  if ! git -C "$repo" check-ignore -q -- "$rel"; then
    echo "  skip (not ignored by git): $p"; return 0
  fi
  if [ -n "$(git -C "$repo" ls-files -- "$rel" | head -n 1)" ]; then
    echo "  skip (holds tracked files): $p"; return 0
  fi
  local kb
  if [ -L "$p" ]; then kb=0; else kb=$(du -sk -- "$p" 2>/dev/null | cut -f1); fi
  total=$((total + ${kb:-0}))
  printf '  %8s  %s\n' "$(human "${kb:-0}")" "$p"
  if [ "$yes" = 1 ]; then rm -rf -- "$p"; fi
}
human() {
  local kb=$1
  if [ "$kb" -ge 1048576 ]; then echo "$((kb / 1048576))G"; elif [ "$kb" -ge 1024 ]; then echo "$((kb / 1024))M"; else echo "${kb}K"; fi
}
# Every build-output directory (target, target-*, build, .gradle) under DIRS, not below another one (a build/ inside
# a target/ goes with its target/), outside the never-touched trees.
build_dirs() {
  find "$@" \( -path ./external -o -path ./inputs -o -path ./.git \) -prune -o -type d \
    \( -name target -o -name 'target-*' -o -name build -o -name .gradle \) -prune -print 2>/dev/null |
    sed 's|^\./||' | sort
}
out_glob() {
  local g
  for g in "$@"; do
    # out/ may be a symlink to the main checkout's out/ (a worktree): its entries still count.
    for p in out/$g; do [ -e "$p" ] && echo "$p"; done
  done
}

for cat in "${cats[@]}"; do
  echo "$cat:"
  case $cat in
    build)
      while read -r p; do [ -n "$p" ] && consider "$p"; done < <(build_dirs ./runtime ./tools ./kernel ./userland ./scripts ./app)
      ;;
    kernel) while read -r p; do consider "$p"; done < <(out_glob 'kernel*' 'hosted-*' 'prelink*') ;;
    tests)
      while read -r p; do consider "$p"; done < <(out_glob 'host-tests' 'test*')
      for p in runtime/target/host-tests-*; do [ -e "$p" ] && consider "$p"; done
      ;;
    release) while read -r p; do consider "$p"; done < <(out_glob 'release' 'package*' 'stage*') ;;
    logs) consider logs; while read -r p; do consider "$p"; done < <(out_glob 'session-logs') ;;
    images) while read -r p; do consider "$p"; done < <(out_glob 'image*') ;;
    worktrees)
      # Every worktree of this repo wherever it lives: under out/, T3 Code's ~/.t3/worktrees/OneiOS, or elsewhere.
      git fetch -q origin 2>/dev/null || echo "  (could not fetch origin: using the local copies)"
      git worktree prune
      archive="$ROOT/out/worktree-archive-$(date +%Y-%m-%d)"
      stale=$(( $(date +%s) - 2 * 86400 ))
      while read -r wt ref; do
        [ "$wt" = "$ROOT" ] && continue
        [ -d "$wt" ] || continue
        head=$(git -C "$wt" rev-parse HEAD 2>/dev/null) || continue
        br=${ref#refs/heads/}; [ "$ref" = detached ] && br=""
        label=${br:-detached ${head:0:8}}
        if [ -n "$(git -C "$wt" status --porcelain --untracked-files=no 2>/dev/null | head -n 1)" ]; then
          echo "  keep (uncommitted changes): $wt [$label]"; continue
        fi
        # Removable when its commits are safe elsewhere and nobody uses it: merged into origin/main; or the branch is
        # pushed (origin/<branch> holds HEAD) and its pull request merged (squash merges are not ancestors) or it is
        # unused for 2 days; or, detached, HEAD is on some origin branch and unused for 2 days. CLAUDE.md "Disk".
        why=""
        if git merge-base --is-ancestor "$head" origin/main 2>/dev/null; then
          why=merged
        elif [ -n "$br" ] && git merge-base --is-ancestor "$head" "origin/$br" 2>/dev/null; then
          if command -v gh >/dev/null && [ "$(gh pr list --head "$br" --state merged --json number --jq length 2>/dev/null)" -gt 0 ] 2>/dev/null; then
            why="pushed, pull request merged"
          fi
        elif [ -z "$br" ] && [ -n "$(git branch -r --contains "$head" 2>/dev/null | head -n 1)" ]; then
          why="detached, on an origin branch"
        fi
        if [ -z "$why" ] && [ -n "$br" ] && git merge-base --is-ancestor "$head" "origin/$br" 2>/dev/null; then why=pushed; fi
        if [ "$why" != merged ] && [ "$why" != "pushed, pull request merged" ]; then
          used=$(git -C "$wt" log -1 --format=%ct 2>/dev/null || echo 0)
          idx="$(git -C "$wt" rev-parse --git-dir 2>/dev/null)/index"
          [ -f "$idx" ] && [ "$(stat -c %Y "$idx" 2>/dev/null || stat -f %m "$idx")" -gt "$used" ] && used=$(stat -c %Y "$idx" 2>/dev/null || stat -f %m "$idx")
          if [ -z "$why" ]; then echo "  keep (commits not on origin): $wt [$label]"; continue; fi
          if [ "$used" -gt "$stale" ]; then echo "  keep (used in the last 2 days): $wt [$label]"; continue; fi
          why="$why, unused 2 days"
        fi
        untracked=$(git -C "$wt" ls-files --others --exclude-standard | wc -l | tr -d ' ')
        kb=$(du -sk -- "$wt" 2>/dev/null | cut -f1); total=$((total + ${kb:-0}))
        printf '  %8s  %s [%s, %s%s]\n' "$(human "${kb:-0}")" "$wt" "$label" "$why" \
          "$([ "$untracked" -gt 0 ] && echo ", $untracked untracked file(s) archived first")"
        if [ "$yes" = 1 ]; then
          if [ "$untracked" -gt 0 ]; then
            mkdir -p "$archive"
            name=$(echo "${wt#"$HOME"/}" | tr '/' '-')
            git -C "$wt" ls-files --others --exclude-standard -z | tar --null -C "$wt" -czf "$archive/$name-untracked.tgz" -T -
            echo "$head $label" > "$archive/$name.head"
          fi
          git worktree remove --force "$wt"
          # The local branch goes only when its commits are on origin (merged, or origin/<branch> holds them).
          [ -n "$br" ] && { git branch -d "$br" >/dev/null 2>&1 || git branch -D "$br" >/dev/null; }
        fi
      done < <(git worktree list --porcelain | awk '/^worktree /{w=$2} /^branch /{print w" "$2} /^detached/{print w" detached"}')
      # T3 Code's folder may hold directories git no longer knows as worktrees: report them, never remove them.
      for d in "$HOME/.t3/worktrees/$(basename "$ROOT")"/*; do
        [ -d "$d" ] || continue
        git worktree list --porcelain | grep -qxF "worktree $d" || echo "  not a worktree of this repo (left alone): $d"
      done
      ;;
  esac
done
if [ "$yes" = 1 ]; then
  echo "removed $(human "$total")"
else
  echo "would remove $(human "$total") (dry run: ./clean.sh --yes ${cats[*]})"
fi
