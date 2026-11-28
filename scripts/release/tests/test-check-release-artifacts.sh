#!/usr/bin/env bash
# Test scripts/release/check-release-artifacts.sh on inert fixtures.
set -euo pipefail
root="$(cd "$(dirname "$0")/../../.." && pwd)"
script="$root/scripts/release/check-release-artifacts.sh"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
v=1.2.3
d="$tmp/dist"; mkdir -p "$d"
for f in "Git-Strata_${v}_arm64.dmg" "Git-Strata_${v}_arm64.app.tar.gz" "Git-Strata_${v}_arm64.app.tar.gz.sig" latest.json; do echo x > "$d/$f"; done
(cd "$d" && shasum -a 256 -- "Git-Strata_${v}_arm64.dmg" > "Git-Strata_${v}_arm64.dmg.sha256"; shasum -a 256 -- Git-Strata_* latest.json > SHA256SUMS.txt)
"$script" "$d" "$v" > /dev/null || fail "an app-only dist was rejected"

expect_reject() { # message-fragment, then command
  local frag=$1; shift
  if "$@" > "$tmp/log" 2>&1; then fail "expected rejection: $frag"; fi
  grep -Fq "$frag" "$tmp/log" || { cat "$tmp/log" >&2; fail "wrong error for: $frag"; }
}
cp -R "$d" "$tmp/d1"; echo x > "$tmp/d1/git-strata-$v-aarch64-apple-darwin.tar.gz"
expect_reject "standalone CLI artifact" "$script" "$tmp/d1" "$v"
cp -R "$d" "$tmp/d2"; rm "$tmp/d2/Git-Strata_${v}_arm64.dmg"
expect_reject "missing Git-Strata_${v}_arm64.dmg" "$script" "$tmp/d2" "$v"
cp -R "$d" "$tmp/d3"; echo "abc  git-strata-$v-aarch64-apple-darwin.tar.gz" >> "$tmp/d3/SHA256SUMS.txt"
expect_reject "SHA256SUMS.txt lists a standalone CLI tarball" "$script" "$tmp/d3" "$v"
cp -R "$d" "$tmp/d4"; echo x > "$tmp/d4/cli.tar.gz"
expect_reject "standalone CLI artifact" "$script" "$tmp/d4" "$v"
echo "check-release-artifacts: ok"
