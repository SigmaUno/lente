#!/usr/bin/env bash
set -euo pipefail

packaging=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd -- "$packaging/../.." && pwd)
pkgver=$(sed -n 's/^pkgver=//p' "$packaging/PKGBUILD")
workspace_version=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$repo/Cargo.toml")
if [[ -z $pkgver || $pkgver != "$workspace_version" ]]; then
    printf '%s\n' 'PKGBUILD pkgver must match the version in Cargo.toml.' >&2
    exit 1
fi

mkdir -p "$repo/target"
stage=$(mktemp -d "$repo/target/arch.XXXXXX")
install -m644 -t "$stage" "$packaging/PKGBUILD" "$packaging"/io.github.sigmauno.Lente.{desktop,svg}
install -m644 -t "$stage" "$packaging/collect-licenses.py" "$packaging/LICENSE-INVENTORY.md"
install -m644 -t "$stage" "$packaging"/upstream-licenses/*
git -C "$repo" ls-files --cached --others --exclude-standard -z -- \
    Cargo.toml Cargo.lock rust-toolchain.toml LICENSE THIRD-PARTY-NOTICES.md crates |
    LC_ALL=C sort -zu |
    tar -C "$repo" --null --no-recursion --files-from=- --transform="s|^|lente-$pkgver/|" \
        --mtime=@0 --owner=0 --group=0 --numeric-owner -czf "$stage/lente-$pkgver.tar.gz"
(
    cd "$stage"
    TMPDIR="$stage" updpkgsums >&2
)
printf '%s\n' "$stage"
