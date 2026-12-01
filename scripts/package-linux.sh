#!/usr/bin/env bash
set -euo pipefail

kind="${1:?usage: package-linux.sh deb|rpm|arch}"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
bundle="target/release/bundle"
bundle_dir="$(realpath "$bundle")"
archive="$bundle/Lente-$version-linux-x86_64.tar.gz"
app_id="io.github.sigmauno.Lente"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/usr"
tar -C "$stage/usr" -xzf "$archive"

case "$kind" in
    deb)
        mkdir -p "$stage/DEBIAN"
        cat > "$stage/DEBIAN/control" <<EOF
Package: lente
Version: $version
Section: devel
Priority: optional
Architecture: amd64
Maintainer: Lente contributors
Depends: libc6 (>= 2.39), libstdc++6, libfontconfig1, libfreetype6, libxcb1, libxkbcommon0, libxkbcommon-x11-0, libvulkan1, libwayland-client0
Description: Native GPU-rendered Kubernetes workbench for Wayland, X11, and Omarchy
EOF
        dpkg-deb --build --root-owner-group "$stage" "$bundle/Lente-$version-ubuntu-amd64.deb"
        ;;
    rpm)
        command -v rpmbuild >/dev/null
        mkdir -p "$stage/rpmbuild" "$stage/rpmroot"
        mv "$stage/usr" "$stage/rpmroot/usr"
        cat > "$stage/lente.spec" <<EOF
Name: lente
Version: $version
Release: 1%{?dist}
Summary: Native GPU-rendered Kubernetes workbench
License: MIT
Requires: vulkan-loader, fontconfig, freetype, libxcb, libxkbcommon, libxkbcommon-x11
BuildArch: x86_64

%description
Lente is a native GPU-rendered Kubernetes workbench built with Rust and GPUI.

%install
mkdir -p %{buildroot}
cp -a $stage/rpmroot/usr %{buildroot}/

%files
/usr/bin/lente
/usr/share/applications/${app_id}.desktop
/usr/share/icons/hicolor/scalable/apps/${app_id}.svg
/usr/share/doc/lente/LICENSE
/usr/share/doc/lente/THIRD-PARTY-NOTICES.md
EOF
        rpmbuild -bb --define "_topdir $stage/rpmbuild" --define "_rpmdir $bundle" "$stage/lente.spec"
        mv "$bundle/x86_64/lente-$version"-*.rpm "$bundle/Lente-$version-fedora-x86_64.rpm"
        rmdir "$bundle/x86_64"
        ;;
    arch)
        command -v makepkg >/dev/null
        ln -s "$PWD/$archive" "$stage/$(basename "$archive")"
        checksum="$(sha256sum "$archive" | cut -d' ' -f1)"
        cat > "$stage/PKGBUILD" <<EOF
pkgname=lente
pkgver=$version
pkgrel=1
pkgdesc='Native Kubernetes workbench for Arch Linux and Omarchy'
arch=('x86_64')
url='https://github.com/SigmaUno/lente'
license=('MIT')
depends=('fontconfig' 'freetype2' 'glibc' 'hicolor-icon-theme' 'libglvnd' 'libxcb' 'libxkbcommon' 'libxkbcommon-x11' 'vulkan-icd-loader' 'wayland')
optdepends=('vulkan-driver: hardware Vulkan rendering' 'xdg-desktop-portal: native file picker' 'xdg-desktop-portal-gtk: FileChooser backend for Hyprland')
options=('!strip')
source=('$(basename "$archive")')
sha256sums=('$checksum')

package() {
    install -d "\$pkgdir/usr"
    cp -R "\$srcdir/bin" "\$srcdir/share" "\$pkgdir/usr/"
    install -Dm644 "\$srcdir/share/doc/lente/LICENSE" "\$pkgdir/usr/share/licenses/lente/LICENSE"
    install -Dm644 "\$srcdir/share/doc/lente/THIRD-PARTY-NOTICES.md" "\$pkgdir/usr/share/licenses/lente/THIRD-PARTY-NOTICES.md"
}
EOF
        (cd "$stage" && PKGDEST="$bundle_dir" makepkg --nodeps --noconfirm)
        mv "$bundle/lente-$version-1-x86_64.pkg.tar.zst" "$bundle/Lente-$version-arch-x86_64.pkg.tar.zst"
        ;;
    *) echo "unknown package format: $kind" >&2; exit 2 ;;
esac
