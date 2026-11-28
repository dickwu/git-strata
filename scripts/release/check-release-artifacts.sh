#!/usr/bin/env bash
# Release is app-only: dist/ carries the DMG and the in-app updater files, and no standalone
# CLI tarball. usage: check-release-artifacts.sh <dist dir> <version>
set -euo pipefail
[[ $# == 2 ]] || { echo "usage: check-release-artifacts.sh <dist dir> <version>" >&2; exit 64; }
dist="$1"; version="$2"
bad() { echo "release artifacts: $*" >&2; exit 1; }
[[ -d "$dist" ]] || bad "no such directory $dist"
dmg="Git-Strata_${version}_arm64.dmg"
for f in "$dmg" "$dmg.sha256" "Git-Strata_${version}_arm64.app.tar.gz" latest.json SHA256SUMS.txt; do
  [[ -f "$dist/$f" ]] || bad "missing $f"
done
shopt -s nullglob dotglob
for f in "$dist"/*; do
  n="${f##*/}"
  case "$n" in
    git-strata-*|*-apple-darwin*|*cli*.tar.gz|*cli*.zip) bad "standalone CLI artifact $n must not be released" ;;
  esac
done
if grep -Eq 'apple-darwin|git-strata-[0-9].*\.tar\.gz' "$dist/SHA256SUMS.txt"; then
  bad "SHA256SUMS.txt lists a standalone CLI tarball"
fi
grep -Fq "  $dmg" "$dist/SHA256SUMS.txt" || bad "SHA256SUMS.txt does not list the DMG"
echo "release artifacts: app-only ok"
