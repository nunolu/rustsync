#!/bin/sh
# Bundles a built rustsync binary with the deployment files and the install
# guide, for a GitHub release. Used by .github/workflows/release.yml.
#
#   tools/package-release.sh <path to binary> <output dir>
#
# Writes <output dir>/rustsync-<version>-x86_64-linux-musl.tar.gz and
# <output dir>/SHA256SUMS. The archive keeps the repository's layout, so the
# commands in docs/install.md work from the unpacked directory.
set -eu

bin=$1
out=$2
root=$(cd "$(dirname "$0")/.." && pwd)

# The binary must run on any x86_64 Linux, whatever its C library.
file "$bin" | grep -q 'statically linked\|static-pie linked' \
  || { echo "$bin is not statically linked" >&2; exit 1; }
version=$("$bin" --version | awk '{print $2}')
"$bin" --config "$root/rustsync.example.toml" --check-config

name=rustsync-$version-x86_64-linux-musl
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
dir=$stage/$name

mkdir -p "$dir/docs"
install -m 0755 "$bin" "$dir/rustsync"
cp -R "$root/deploy" "$dir/deploy"
cp "$root/docs/install.md" "$dir/docs/"
cp "$root/rustsync.example.toml" "$root/README.md" "$root/LICENSE" "$dir/"

mkdir -p "$out"
tar -C "$stage" --owner=0 --group=0 --numeric-owner -czf "$out/$name.tar.gz" "$name"
(cd "$out" && sha256sum "$name.tar.gz" > SHA256SUMS)
echo "wrote $out/$name.tar.gz"
cat "$out/SHA256SUMS"
