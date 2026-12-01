#!/usr/bin/env bash
# Cut a release: bump the workspace version, commit, tag, and push.
# The tag push triggers .github/workflows/release.yml.
#   scripts/tag-release.sh 0.2.0
set -euo pipefail

cd "$(dirname "$0")/.."
version="${1:?usage: scripts/tag-release.sh <version, e.g. 0.2.0>}"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
    echo "tag-release: version must look like 1.2.3" >&2
    exit 1
}
[ -z "$(git status --porcelain)" ] || {
    echo "tag-release: commit or stash your changes first" >&2
    exit 1
}
[ "$(git branch --show-current)" = main ] || {
    echo "tag-release: releases are cut from main" >&2
    exit 1
}
git pull --ff-only -q

if sed --version >/dev/null 2>&1; then
    sed -i "s/^version = \".*\"/version = \"$version\"/" Cargo.toml
    sed -i "s/^pkgver=.*/pkgver=$version/" packaging/arch/PKGBUILD
    sed -i "s/version = \".*\";/version = \"$version\";/" nix/package.nix
else
    sed -i '' "s/^version = \".*\"/version = \"$version\"/" Cargo.toml
    sed -i '' "s/^pkgver=.*/pkgver=$version/" packaging/arch/PKGBUILD
    sed -i '' "s/version = \".*\";/version = \"$version\";/" nix/package.nix
fi

cargo update -p lente -p lente-kube --offline -q 2>/dev/null || cargo update -p lente -p lente-kube -q
git add Cargo.toml Cargo.lock packaging/arch/PKGBUILD nix/package.nix

if ! git diff --cached --quiet; then
    git commit -q -m "Release $version"
fi
git tag -a "v$version" -m "Lente $version"
git push -q origin main "v$version"
echo "Tagged v$version. Follow the build: gh run watch \$(gh run list -w release -L1 --json databaseId -q '.[0].databaseId')"
