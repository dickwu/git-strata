#!/usr/bin/env bash
# Render the dickwu/homebrew-tap cask for a release.
# usage: render-tap.sh <version> <dmg sha256> <out dir>
#
# STRATA_CASK_SIGNING (optional) is the release's distribution signing kind, from
# signing-kind.txt on the GitHub Release: developer-id-notarized, developer-id,
# self-signed or adhoc. Only developer-id-notarized drops the first-open /
# quarantine hint (@GATEKEEPER_CAVEAT@) from the cask caveats; any other value,
# or none, keeps it.
# Writes <out>/Casks/git-strata-desktop.rb from packaging/homebrew/git-strata-desktop.rb.in
# and nothing else. Used by the update-tap job in .github/workflows/release.yml
# and by .github/workflows/homebrew.yml.
#
# The Formula/git-strata.rb in the tap is frozen at the last release that shipped a
# standalone CLI tarball (see docs/release.md). This script never renders it, and the
# old four-argument form (with a tarball sha256) fails on purpose so a stale caller
# cannot publish a formula that points at a tarball that no longer exists.
set -euo pipefail
[[ $# == 3 ]] || { echo "usage: render-tap.sh <version> <dmg sha256> <out dir> (the CLI tarball sha256 argument was removed)" >&2; exit 64; }
version="$1"; dmg_sha="$2"; out="$3"
root="$(cd "$(dirname "$0")/../.." && pwd)"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.]+)?$ ]] || { echo "error: bad version $version" >&2; exit 1; }
[[ "$dmg_sha" =~ ^[0-9a-f]{64}$ ]] || { echo "error: bad sha256 $dmg_sha" >&2; exit 1; }
dest="$out/Casks/git-strata-desktop.rb"
mkdir -p "$(dirname "$dest")"
caveat="$(dirname "$dest")/.gatekeeper-caveat"
if [[ "${STRATA_CASK_SIGNING:-}" == developer-id-notarized ]]; then
  : > "$caveat"
else
  cat > "$caveat" <<'EOF'
    Unless this release is notarized, macOS blocks the first open: allow it in
    System Settings > Privacy & Security > Open Anyway.
    If the app is not listed there, run:
      sudo xattr -dr com.apple.quarantine "/Applications/GIT STRATA.app"

EOF
fi
sed -e "s/@VERSION@/$version/g" -e "s/@DMG_SHA256@/$dmg_sha/g" \
  "$root/packaging/homebrew/git-strata-desktop.rb.in" |
  awk -v caveat="$caveat" '
    $0 == "@GATEKEEPER_CAVEAT@" { while ((getline line < caveat) > 0) print line; close(caveat); next }
    { print }
  ' > "$dest"
rm -f "$caveat"
if grep -q '@[A-Z0-9_]*@' "$dest"; then echo "error: unrendered placeholder in $dest" >&2; exit 1; fi
echo "rendered git-strata-desktop $version into $out"
