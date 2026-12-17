#!/usr/bin/env bash
# Fail closed before artifact upload and again before publishing.
set -euo pipefail
archive=${1:?usage: check-release-runtime.sh ARCHIVE VERSION COMMIT}
version=${2:?missing version}
commit=${3:?missing commit}
auth_mode=${4:-report}
[[ "$auth_mode" == report || "$auth_mode" == require-auth ]] || { echo "invalid auth-check mode" >&2; exit 2; }
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
tar --zstd -tf "$archive" > "$dir/list"
[[ $(head -1 "$dir/list") == runtime.json ]]
if grep -Ev '^(runtime\.json|NOTICE|LICENSE(\.ikernel)?|(bin|lib|scripts)/[^/].*|kernel/([0-9A-Z]+/)?(xnu\.macho(\.build\.json)?|gpuaddon(\.cdhashes)?))$' "$dir/list"; then
  echo "unexpected archive member" >&2; exit 1
fi
tar --zstd -xOf "$archive" runtime.json > "$dir/runtime.json"
jq -e --arg v "$version" --arg commit "$commit" '
  .version == $v and .git.commit == $commit and .git.dirty == false and .placeholder == false
  and (([.kernels[].build] | sort) == ["24A446", "24B156"])
  and (([.metals[].target] | sort) == ["iPhone18,2 24A446", "iPhone18,2 24B156"])
  and (([.cameras[].target] | sort) == ["iPhone18,2 24A446", "iPhone18,2 24B156"])
  and .metal_a56.target == "iPhone10,3 20F66"
' "$dir/runtime.json" >/dev/null || { echo "release manifest is incomplete or has wrong provenance" >&2; exit 1; }
# The default build's files sit at the archive's root (kernel/, lib/guest/); the other build's under kernel/<build>/
# and lib/guest/<build>/. Which build is the default is the package's to say (kernel/release-kernel.txt's first line,
# runtime.json "kernel"'s profile): since v0.1.73 that is 24B156's and the subfolder is 24A446's, so the subfolder is
# read off the manifest here rather than named.
default_build=$(jq -r '.kernel.profile | split("-")[-1]' "$dir/runtime.json")
other_build=$(jq -r --arg d "$default_build" '[.kernels[].build] | map(select(. != $d)) | if length == 1 then .[0] else empty end' \
  "$dir/runtime.json")
[[ -n "$other_build" ]] || { echo "runtime.json names no single non-default kernel build" >&2; exit 1; }
# Check actual native bytes against runtime.json, including the empty wire marker.
mapfile -t native < scripts/release/ikernel-members.txt
tar --zstd -xf "$archive" -C "$dir" -- "${native[@]}"
for f in "${native[@]}"; do
  [[ -f "$dir/$f" && ! -L "$dir/$f" ]] || { echo "missing native file $f" >&2; exit 1; }
  digest=$(sha256sum "$dir/$f" | cut -d' ' -f1)
  size=$(stat -c %s "$dir/$f")
  [[ $size -gt 0 || $f == */wire-version-3 ]] || { echo "empty native file $f" >&2; exit 1; }
  jq -e --arg f "$f" --arg sha "$digest" --argjson size "$size" \
    'any(.files[]; .path == $f and .size == $size and .sha256 == $sha)' "$dir/runtime.json" >/dev/null ||
    { echo "native file $f missing or mismatched in manifest" >&2; exit 1; }
done
files=(
  kernel/xnu.macho kernel/xnu.macho.build.json kernel/gpuaddon kernel/gpuaddon.cdhashes
  "kernel/$other_build/xnu.macho" "kernel/$other_build/xnu.macho.build.json"
  "kernel/$other_build/gpuaddon" "kernel/$other_build/gpuaddon.cdhashes"
  lib/guest/NativeAdrenoMetal.bundle/NativeAdrenoMetal lib/guest/NativeAdrenoMetal.build.json
  lib/guest/camera/H9ISP.mediacapture
  "lib/guest/$other_build/NativeAdrenoMetal.bundle/NativeAdrenoMetal"
  "lib/guest/$other_build/NativeAdrenoMetal.build.json" "lib/guest/$other_build/camera/H9ISP.mediacapture"
  lib/guest/NOTICE lib/guest/OneiOSRadeonMetal.bundle/OneiOSRadeonMetal lib/guest/OneiOSRadeonGL.bundle/OneiOSRadeonGL)
for f in "${files[@]}"; do
  grep -Fxq "$f" "$dir/list" || { echo "release is missing $f" >&2; exit 1; }
  jq -e --arg f "$f" 'any(.files[]; .path == $f and .size > 0)' "$dir/runtime.json" >/dev/null ||
    { echo "$f missing or empty in manifest" >&2; exit 1; }
done
tar --zstd -xf "$archive" -C "$dir" -- kernel/xnu.macho.build.json kernel/gpuaddon kernel/gpuaddon.cdhashes \
  "kernel/$other_build/xnu.macho.build.json" "kernel/$other_build/gpuaddon" "kernel/$other_build/gpuaddon.cdhashes"
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
. "$root/scripts/lib/oneios-tool.sh"
oneios_tool "$root"
if ! "$ONEIOS_TOOL" ios check-release-addons "$dir" --source "$root"; then
  if [[ "$auth_mode" == require-auth ]]; then
    echo "Release refused: refresh the verified guest seed with the Apple ID and FairPlay companions." >&2
    exit 1
  fi
  echo "::warning::Auth add-on incomplete: this CI artifact is not publishable as a complete release."
fi
echo "Verified runtime structure: native iKernel GPU stack, both kernels, both Adreno/camera sets and boot addons, plus A56 Metal/GL"
