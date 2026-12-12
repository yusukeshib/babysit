#!/usr/bin/env bash
# Regenerate vendor/tailscale/ from pinned crates.io releases plus the local
# patches in patches/tailscale-rs/. The result is committed so a plain
# `cargo build` works; CI reruns this script and fails on any diff.
#
# To upgrade tailscale-rs: bump VERSION and the checksums, rerun, and rebase
# the patches until they apply.
set -euo pipefail

VERSION=0.7.1
# crate name and sha256 of its .crate file on crates.io
CRATES=(
  "tailscale e6597dc371f38fbe9654bb16664b3a978059dd9e351f6757567456f09e28f3d5"
  "ts_control c6ebf4cf0ac62692a42ccba460c8ea6d1d065bb3a4e0844ee7236be9d785e1d9"
  "ts_dataplane b6659e791fc463dbc2d956032da664ac89f4c52ace920e963b6c2b3147b004c5"
  "ts_runtime be55057fd4c4561d4615883802892582ab891d7f5989f55fb7a1249eab252df5"
  "ts_tunnel 7d62222388b8729806d6a5ebb112b76109e628f447e8c5421fdaba81b765ba7d"
)

repo=$(cd "$(dirname "$0")/.." && pwd)
dest="$repo/vendor/tailscale"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

for entry in "${CRATES[@]}"; do
  read -r name sum <<<"$entry"
  file="$work/$name.crate"
  curl -fsSL -o "$file" "https://static.crates.io/crates/$name/$name-$VERSION.crate"
  actual=$(sha256 "$file")
  if [[ "$actual" != "$sum" ]]; then
    echo "checksum mismatch for $name $VERSION: $actual" >&2
    exit 1
  fi
  tar -xzf "$file" -C "$work"
  mv "$work/$name-$VERSION" "$work/$name"
  # Packaging metadata that would only add noise to the committed tree.
  rm -f "$work/$name/.cargo_vcs_info.json" "$work/$name/Cargo.toml.orig"
done

for patch in "$repo"/patches/tailscale-rs/*.patch; do
  patch --quiet --directory "$work" --strip 1 --forward <"$patch"
done

rm -rf "$dest"
mkdir -p "$dest"
for entry in "${CRATES[@]}"; do
  read -r name _ <<<"$entry"
  mv "$work/$name" "$dest/$name"
done
echo "vendored tailscale-rs $VERSION into vendor/tailscale"
