# Build a local Arch package

This recipe packages the current checkout for x86_64 Arch and Omarchy. It stages a local source archive because Lente does not have a tagged source release yet. The archive includes the workspace manifests, lockfile, pinned Rust toolchain, crate sources, and project licenses. The staging script uses `updpkgsums` from `pacman-contrib` to record checksums for the archive, desktop entry, and icon.

From the repository root, with Arch's `base-devel` and the recipe's dependencies available:

```sh
stage=$(bash packaging/arch/stage.sh)
cd "$stage"
export SRCDEST="$stage" PKGDEST="$stage" BUILDDIR="$stage" TMPDIR="$stage"
makepkg --verifysource
makepkg
```

The resulting archive stays under workspace `target/`. With Rust 1.98.0 and the locked dependencies already cached, set `CARGO_NET_OFFLINE=true` for the build. The recipe fetches locked dependencies in `prepare()` and uses Cargo's frozen release build and headless desktop tests. The launcher runs the resource browser. The binary's `--smoke` flag opens the separate synthetic desktop test window.

Inspect the package before installation:

```sh
bsdtar -tf lente-*.pkg.tar.zst
pacman -Qip lente-*.pkg.tar.zst
```

The archive should contain `/usr/bin/lente`, the desktop entry and scalable hicolor icon named `io.github.sigmauno.Lente`, and the notices under `/usr/share/licenses/lente/`.

## Offline Plasma blur source companion

The binary package contains the linked blur client bindings and their notices. The local application source tarball contains Lente's Rust sources, toolchain pin, and workspace lockfile. Cargo normally obtains the dependency sources separately during `prepare()`.

Generate and test a separate source archive from the repository root with the locked crates already cached and the pinned Rust toolchain available:

```sh
archive=$(bash packaging/arch/stage-plasma-blur-source.sh)
check=$(mktemp -d "$PWD/target/plasma-blur-check.XXXXXX")
tar -xzf "$archive" -C "$check"
(
  cd "$check/lente-plasma-blur-source"
  CARGO_HOME="$check/cargo-home" CARGO_TARGET_DIR="$check/target" \
    cargo test --frozen --target x86_64-unknown-linux-gnu
)
```

The archive includes the release lockfile, a smaller build lockfile checked against the release pins, an offline Cargo source replacement, and the vendored dependency sources. The exact `blur.xml` and `src/protocol_macro.rs` come from `wayland-protocols-plasma` 0.3.12. Its wrapper invokes `wayland-scanner` 0.31.11 to produce the client Rust and interface metadata. The scanner reads the XML at compile time. The generated types use the core protocol types from `wayland-client` and the locked Wayland backend. The staging script compares the six Wayland crates' feature sets with Lente's locked Linux build. The harness checks both interface versions and the client requests in opcode order without starting a compositor.

The archive demonstrates offline regeneration of the dependency bindings. The application call sites remain in the separately fetched `gpui-pre-linux` 0.3.6 source at `src/linux/wayland/{client,window}.rs`.

An offline relink experiment used a temporary copy of the Arch source tarball, cached registry sources and build outputs, and the installed native toolchain. It appended the test-only request `lente_relink_probe_r1` to the Plasma blur manager XML and rebuilt the release executable. Static inspection found the request after `create` and `unset` in the linked manager table, including after stripping. The packaged release retained the original two requests.

A second build started with empty Cargo caches and used the unmodified Arch source snapshot, the installed Arch toolchain, and a local registry of 883 checksum-verified archives. `cargo build --frozen --release -p lente --bin lente` succeeded with the original lockfile. Static inspection confirmed the original Plasma blur request order and the same direct dynamic dependencies as the Arch package. The source supply remains local. Package byte reproducibility and distribution review remain open.

See [the license inventory](LICENSE-INVENTORY.md) for the collected evidence and remaining distribution checks. Validate the recipe in a clean Arch build environment and test the launcher, Wayland app ID, file picker, theme changes, upgrade, and removal on Omarchy.
