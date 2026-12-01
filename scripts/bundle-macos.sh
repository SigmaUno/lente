#!/usr/bin/env bash
# Build Lente.app and package Lente-<version>-macos-<arch>.dmg.
#   scripts/bundle-macos.sh
set -euo pipefail

cd "$(dirname "$0")/.."
root="$(pwd)"
version="${LENTE_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}"
arch="$(uname -m)"
case "$arch" in
    arm64|aarch64) arch_label="arm64" ;;
    x86_64) arch_label="x86_64" ;;
    *) arch_label="$arch" ;;
esac

cargo build --locked --release -p lente --bin lente

bundle_dir="$root/target/release/bundle"
app="$bundle_dir/Lente.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

cp "$root/target/release/lente" "$app/Contents/MacOS/Lente"
cp "$root/LICENSE" "$app/Contents/Resources/LICENSE"
cp "$root/THIRD-PARTY-NOTICES.md" "$app/Contents/Resources/THIRD-PARTY-NOTICES.md"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>Lente</string>
  <key>CFBundleDisplayName</key><string>Lente</string>
  <key>CFBundleIdentifier</key><string>io.github.sigmauno.Lente</string>
  <key>CFBundleExecutable</key><string>Lente</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${version}</string>
  <key>CFBundleVersion</key><string>${version}</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSHumanReadableCopyright</key><string>Copyright (c) 2026 Lente contributors (MIT).</string>
</dict></plist>
PLIST

dist="${LENTE_DIST_IDENTITY:-$(security find-identity -v -p codesigning 2>/dev/null \
    | sed -n 's/.*"\(Developer ID Application:[^"]*\)".*/\1/p' | head -1 || true)}"
if [ -n "$dist" ]; then
    codesign --force --options runtime --timestamp --sign "$dist" \
        --identifier io.github.sigmauno.Lente "$app"
else
    codesign --force --deep --sign - "$app" || true
fi

dmg="$bundle_dir/Lente-${version}-macos-${arch_label}.dmg"
rm -f "$dmg"
dmg_stage="$(mktemp -d)"
trap 'rm -rf "$dmg_stage"' EXIT
cp -R "$app" "$dmg_stage/Lente.app"
ln -s /Applications "$dmg_stage/Applications"
hdiutil create -volname "Lente ${version}" -srcfolder "$dmg_stage" -ov -format UDZO "$dmg"

if [ -n "$dist" ]; then
    codesign --force --timestamp --sign "$dist" "$dmg"
fi

echo "$dmg"
