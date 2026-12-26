#!/usr/bin/env bash
# Test scripts/release/render-tap.sh: the release renders only the cask, the cask links the
# CLI out of the app bundle, and the retired four-argument form fails.
set -euo pipefail
root="$(cd "$(dirname "$0")/../../.." && pwd)"
script="$root/scripts/release/render-tap.sh"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
sha=$(printf 'dmg' | shasum -a 256 | cut -d ' ' -f1)
fail() { echo "FAIL: $*" >&2; exit 1; }
# The release job sets STRATA_CASK_SIGNING for its own render; the default cases below must not inherit it.
unset STRATA_CASK_SIGNING

"$script" 9.8.7 "$sha" "$tmp/out" > /dev/null
cask="$tmp/out/Casks/git-strata-desktop.rb"
[[ -f "$cask" ]] || fail "no cask rendered"
[[ ! -e "$tmp/out/Formula" ]] || fail "a Formula directory was rendered"
[[ "$(find "$tmp/out" -type f | wc -l | tr -d ' ')" == 1 ]] || fail "more than the cask was rendered"
grep -q '^  version "9.8.7"$' "$cask" || fail "version not rendered"
grep -q "sha256 \"$sha\"" "$cask" || fail "dmg sha not rendered"
! grep -q '@[A-Z0-9_]*@' "$cask" || fail "placeholder left in cask"
[[ "$(grep -c '^  binary ' "$cask")" == 2 ]] || fail "cask needs exactly two binary lines"
grep -q 'binary "#{appdir}/GIT STRATA.app/Contents/MacOS/git-strata", target: "git-strata"' "$cask" || fail "git-strata binary"
grep -q 'binary "#{appdir}/GIT STRATA.app/Contents/MacOS/git-stratad", target: "git-stratad"' "$cask" || fail "git-stratad binary"
! grep -q 'conflicts_with' "$cask" || fail "cask must not conflict with the formula"
! grep -q 'tab --installed-on-request' "$cask" || fail "0.3.0 brew tab advice is stale"
! grep -q 'depends_on formula' "$cask" || fail "cask must not depend on the formula"
grep -q 'auto_updates true' "$cask" || fail "auto_updates"
! grep -q 'tar.gz' "$cask" || fail "cask references a tarball"
if command -v ruby > /dev/null; then ruby -c "$cask" > /dev/null || fail "cask is not valid ruby"; fi

# The first-open / quarantine hint stays unless the release is developer-id-notarized.
grep -q 'sudo xattr -dr com.apple.quarantine' "$cask" || fail "default cask lost the quarantine hint"
for kind in "" self-signed adhoc developer-id developer-id-notarized; do
  STRATA_CASK_SIGNING="$kind" "$script" 9.8.7 "$sha" "$tmp/k" > /dev/null
  kcask="$tmp/k/Casks/git-strata-desktop.rb"
  ! grep -q '@[A-Z0-9_]*@' "$kcask" || fail "placeholder left in cask for '$kind'"
  [[ "$(find "$tmp/k" -type f | wc -l | tr -d ' ')" == 1 ]] || fail "extra file rendered for '$kind'"
  if command -v ruby > /dev/null; then ruby -c "$kcask" > /dev/null || fail "cask is not valid ruby for '$kind'"; fi
  if [[ "$kind" == developer-id-notarized ]]; then
    ! grep -q 'xattr' "$kcask" || fail "notarized cask still shows the quarantine hint"
    ! grep -q 'Open Anyway' "$kcask" || fail "notarized cask still shows the Open Anyway hint"
    grep -q '^    This app includes the daemon' "$kcask" || fail "notarized cask caveats lost their next paragraph"
  else
    grep -q 'sudo xattr -dr com.apple.quarantine' "$kcask" || fail "cask for '$kind' lost the quarantine hint"
    cmp -s "$cask" "$kcask" || fail "cask for '$kind' differs from the default cask"
  fi
done

# The retired four-argument form fails and writes nothing.
if "$script" 9.8.7 "$sha" "$sha" "$tmp/old" 2> "$tmp/err"; then fail "four-argument form succeeded"; fi
grep -q 'tarball' "$tmp/err" || fail "four-argument error does not explain"
[[ ! -e "$tmp/old" ]] || fail "four-argument form wrote output"
# Bad version and sha fail.
if "$script" 9.8 "$sha" "$tmp/b1" 2> /dev/null; then fail "bad version accepted"; fi
if "$script" 9.8.7 nothex "$tmp/b2" 2> /dev/null; then fail "bad sha accepted"; fi
[[ ! -e "$tmp/b1" && ! -e "$tmp/b2" ]] || fail "bad input wrote output"
echo "render-tap: ok"
