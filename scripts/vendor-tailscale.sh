#!/usr/bin/env bash
# Regenerate vendor/ from pinned crates.io releases plus the local patches:
#
# - vendor/tailscale/: tailscale-rs, patched by patches/tailscale-rs/
# - vendor/kameo/: kameo, the actor library tailscale-rs runs on, patched
#   by patches/kameo/
#
# The result is committed so a plain `cargo build` works; CI reruns this
# script and fails on any diff.
#
# To upgrade a crate: bump its version and checksums, rerun, and rebase the
# patches until they apply.
set -euo pipefail

TAILSCALE_VERSION=0.7.1
# crate name and sha256 of its .crate file on crates.io
TAILSCALE_CRATES=(
  "tailscale e6597dc371f38fbe9654bb16664b3a978059dd9e351f6757567456f09e28f3d5"
  "ts_control c6ebf4cf0ac62692a42ccba460c8ea6d1d065bb3a4e0844ee7236be9d785e1d9"
  "ts_dataplane b6659e791fc463dbc2d956032da664ac89f4c52ace920e963b6c2b3147b004c5"
  "ts_derp 1ef7ce500f38225c92634a803ccf2aa4e9e506a66cb71c7d7eabeca752d7c5b0"
  "ts_netstack_smoltcp 6680a0ee790ac59b012a96386855b4a1770ffd80fce1d666bdb7737419025659"
  "ts_runtime be55057fd4c4561d4615883802892582ab891d7f5989f55fb7a1249eab252df5"
  "ts_tunnel 7d62222388b8729806d6a5ebb112b76109e628f447e8c5421fdaba81b765ba7d"
)

KAMEO_VERSION=0.21.1
KAMEO_CRATES=(
  "kameo aea00bfc3709c5b95be7c9a93289d0c3ff42cf9a3b77d532387242992705bca7"
)

repo=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

# vendor <dest> <patch dir> <version> <"name sha256">...
#
# Each crate ends up in <dest>/<name>; the patches apply to <dest>'s
# contents (paths start with the crate name).
vendor() {
  local dest=$1 patches=$2 version=$3
  shift 3
  local stage="$work/$(basename "$dest")"
  mkdir -p "$stage"
  local entry name sum file actual
  for entry in "$@"; do
    read -r name sum <<<"$entry"
    file="$work/$name.crate"
    curl -fsSL -o "$file" "https://static.crates.io/crates/$name/$name-$version.crate"
    actual=$(sha256 "$file")
    if [[ "$actual" != "$sum" ]]; then
      echo "checksum mismatch for $name $version: $actual" >&2
      exit 1
    fi
    tar -xzf "$file" -C "$stage"
    mv "$stage/$name-$version" "$stage/$name"
    # Packaging metadata that would only add noise to the committed tree.
    rm -f "$stage/$name/.cargo_vcs_info.json" "$stage/$name/Cargo.toml.orig"
  done

  local patch
  for patch in "$patches"/*.patch; do
    patch --quiet --directory "$stage" --strip 1 --forward <"$patch"
  done

  rm -rf "$dest"
  mkdir -p "$dest"
  for entry in "$@"; do
    read -r name _ <<<"$entry"
    mv "$stage/$name" "$dest/$name"
  done
  echo "vendored $version into ${dest#"$repo"/}"
}

vendor "$repo/vendor/tailscale" "$repo/patches/tailscale-rs" "$TAILSCALE_VERSION" "${TAILSCALE_CRATES[@]}"
vendor "$repo/vendor/kameo" "$repo/patches/kameo" "$KAMEO_VERSION" "${KAMEO_CRATES[@]}"
