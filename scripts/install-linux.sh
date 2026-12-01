#!/usr/bin/env bash
set -euo pipefail

if ! command -v cargo >/dev/null; then
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
fi
cd "$(dirname "$0")/.."
cargo build --locked --release -p lente --bin lente

bin_dir="$HOME/.local/bin"
data_dir="${XDG_DATA_HOME:-$HOME/.local/share}"
app_id="io.github.sigmauno.Lente"

install -Dm755 "${CARGO_TARGET_DIR:-target}/release/lente" "$bin_dir/lente"
install -Dm644 "packaging/arch/${app_id}.svg" "$data_dir/icons/hicolor/scalable/apps/${app_id}.svg"
install -Dm644 "packaging/arch/${app_id}.desktop" "$data_dir/applications/${app_id}.desktop"
install -Dm644 LICENSE "$data_dir/doc/lente/LICENSE"
install -Dm644 THIRD-PARTY-NOTICES.md "$data_dir/doc/lente/THIRD-PARTY-NOTICES.md"
echo "Installed Lente to $bin_dir/lente"
