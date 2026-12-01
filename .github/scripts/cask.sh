#!/usr/bin/env bash
# Write Casks/lente.rb for $VERSION / $SHA256 into the Homebrew tap repo and push it.
set -euo pipefail

: "${VERSION:?}" "${SHA256:?}" "${TAP_REPO:?}" "${TAP_TOKEN:?}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

git clone -q "https://x-access-token:${TAP_TOKEN}@github.com/${TAP_REPO}.git" "$work/tap"
mkdir -p "$work/tap/Casks"
cat > "$work/tap/Casks/lente.rb" <<EOF
cask "lente" do
  version "$VERSION"
  sha256 "$SHA256"

  url "https://github.com/SigmaUno/lente/releases/download/v#{version}/Lente-#{version}-macos-arm64.dmg"
  name "Lente"
  desc "Native GPU-rendered Kubernetes workbench"
  homepage "https://github.com/SigmaUno/lente"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on arch: :arm64
  depends_on macos: :sonoma

  app "Lente.app"

  zap trash: [
    "~/Library/Application Support/lente",
    "~/Library/Caches/io.github.sigmauno.Lente",
    "~/Library/Preferences/io.github.sigmauno.Lente.plist",
    "~/Library/Saved Application State/io.github.sigmauno.Lente.savedState",
  ]
end
EOF

cd "$work/tap"
git add Casks/lente.rb
if git diff --cached --quiet; then
    echo "cask: already at $VERSION"
    exit 0
fi
git -c user.name="lente-release" -c user.email="41898282+github-actions[bot]@users.noreply.github.com" \
    commit -q -m "lente $VERSION"
git push -q origin HEAD
echo "cask: lente $VERSION pushed to $TAP_REPO"
