#!/usr/bin/env bash
# Inputs for Actions packaging. Only checksummed OneiOS release assets are used.
set -euo pipefail
repo=akshaynexus/OneiOS
work=${1:?usage: stage-release-runtime.sh OUTPUT_DIRECTORY}
mkdir -p "$work"
work=$(cd "$work" && pwd)
# The packager accepts whitespace-separated KERNEL_MORE_DIRS.
[[ $work != *[[:space:]]* ]] || { echo "input path must not contain whitespace" >&2; exit 1; }
: "${GITHUB_ENV:?missing GITHUB_ENV}"
verify() { printf '%s  %s\n' "$1" "$2" | sha256sum -c -; }

kernel_dirs=()
while read -r tag sha extra || [[ -n ${tag:-} ]]; do
  [[ -n $tag ]] || continue
  [[ $tag =~ ^kernel-xnu-[A-Za-z0-9._-]+$ && $sha =~ ^[0-9a-f]{64}$ && -z $extra ]] || {
    echo "invalid kernel/release-kernel.txt entry: $tag" >&2; exit 1;
  }
  dir="$work/$tag"
  mkdir -p "$dir/download" "$dir/unpacked"
  gh release download "$tag" --repo "$repo" --pattern 'xnu-*.tar.zst' --dir "$dir/download"
  matches=("$dir/download"/xnu-*.tar.zst)
  [[ ${#matches[@]} = 1 && -f ${matches[0]} ]] || { echo "$tag: expected one archive" >&2; exit 1; }
  verify "$sha" "${matches[0]}"
  # Extract only the package builder's two inputs per kernel.
  tar --zstd -xf "${matches[0]}" -C "$dir/unpacked" -- xnu.macho xnu.macho.build.json
  kernel_dirs+=("$dir/unpacked")
done < kernel/release-kernel.txt
[[ ${#kernel_dirs[@]} -ge 2 ]] || { echo "expected pins for both supported iOS builds" >&2; exit 1; }

# Carry forward hosted guest binaries. Exclude the seed's native Reims bundle and
# record because PACKAGE_EXTRA_DIR is copied over the current build's stage.
# Document the seed per release; updating guest binaries requires refreshing this pin.
read -r seed seed_sha seed_commit extra < .github/release-guest-pin.txt
[[ $seed =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ && $seed_sha =~ ^[0-9a-f]{64}$ &&
   $seed_commit =~ ^[0-9a-f]{40}$ && -z $extra ]] || { echo "invalid guest seed pin" >&2; exit 1; }
asset="oneios-runtime-${seed#v}-arm64.tar.zst"
gh release download "$seed" --repo "$repo" --pattern "$asset" --dir "$work"
verify "$seed_sha" "$work/$asset"
tar --zstd -xOf "$work/$asset" runtime.json > "$work/seed.json"
jq -e --arg sha "$seed_commit" --arg v "${seed#v}" \
  '.git.commit == $sha and .git.dirty == false and .version == $v' "$work/seed.json" >/dev/null
# A new kernel pin must be reviewed with the corresponding plug-in snapshot.
for kdir in "${kernel_dirs[@]}"; do
  sum=$(sha256sum "$kdir/xnu.macho" | cut -d' ' -f1)
  jq -e --arg sum "$sum" 'any(.kernels[]; .sha256 == $sum)' "$work/seed.json" > /dev/null ||
    { echo "Kernel $kdir is not in $seed; refresh the guest seed before packaging" >&2; exit 1; }
done
mkdir -p "$work/guest"
tar --zstd -tf "$work/$asset" | grep -E '^(lib/guest/.+|kernel/([0-9A-Za-z._-]+/)?gpuaddon(\.cdhashes)?)$' |
  grep -Ev '^lib/guest/reims-graphics\.(bundle(/|$)|build\.json$)' > "$work/guest-members"
tar --zstd -xf "$work/$asset" -C "$work/guest" --no-recursion --verbatim-files-from -T "$work/guest-members"
# Keep exact upstream build records/addons and attribute the original plugin sources.
printf '\nBinaries above are carried forward from OneiOS %s, source commit %s.\n' "$seed" "$seed_commit" >> "$work/guest/lib/guest/NOTICE"
{
  echo "KERNEL_DIR=${kernel_dirs[0]}"
  (IFS=' '; echo "KERNEL_MORE_DIRS=${kernel_dirs[*]:1}")
  echo "PACKAGE_EXTRA_DIR=$work/guest"
} >> "$GITHUB_ENV"
