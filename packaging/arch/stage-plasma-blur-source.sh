#!/usr/bin/env bash
set -euo pipefail

packaging=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd -- "$packaging/../.." && pwd)
target=x86_64-unknown-linux-gnu
export CARGO_NET_OFFLINE=true
mkdir -p "$repo/target"
stage=$(mktemp -d "$repo/target/plasma-blur-source.XXXXXX")
source="$stage/lente-plasma-blur-source"
mkdir -p "$source/.cargo"
cp -R "$packaging/plasma-blur-source/." "$source/"
cp "$repo/rust-toolchain.toml" "$source/"
cp "$repo/Cargo.lock" "$source/Cargo.lock"
cp "$repo/Cargo.lock" "$source/release-Cargo.lock"

wayland_features() {
    cargo tree --offline --locked --target "$target" -e normal,build --prefix none -f '{p} [{f}]' "$@" |
        sed -E -n '/^wayland-(backend|client|protocols|protocols-plasma|scanner|sys) v/s/( \(\*\))?$//p' |
        LC_ALL=C sort -u
}

(cd "$repo" && wayland_features -p lente) > "$stage/release-features.txt"
(
    cd "$source"
    cargo metadata --offline --format-version 1 --filter-platform "$target" > /dev/null
    wayland_features > wayland-features.txt
    cmp "$stage/release-features.txt" wayland-features.txt
    python - <<'PY'
from pathlib import Path
import tomllib


def pins(lockfile):
    packages = tomllib.loads(Path(lockfile).read_text())["package"]
    return {(p["name"], p["version"], p["source"], p["checksum"])
            for p in packages if "source" in p}


companion = pins("Cargo.lock")
if not companion or companion - pins("release-Cargo.lock"):
    raise SystemExit("Companion resolution differs from the release lockfile")
PY
    cargo vendor --offline --locked --versioned-dirs vendor > .cargo/config.toml
    printf '\n[net]\noffline = true\n' >> .cargo/config.toml
)

archive="$stage/lente-plasma-blur-source.tar.gz"
tar -C "$stage" --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
    -czf "$archive" lente-plasma-blur-source
printf '%s\n' "$archive"
