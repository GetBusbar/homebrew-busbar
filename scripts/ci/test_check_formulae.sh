#!/bin/sh
# Self-test of check_formulae.sh: the real tap must pass, and a copy whose formula has a Ruby syntax error the
# structural greps cannot see (an unclosed parenthesis) must fail.
set -eu
repo=$(pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/check-formulae.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
cp -R Formula core-submission README.md "$tmp/"
sed 's/^  desc \(.*\)$/  desc(\1/' Formula/busbar.rb > "$tmp/Formula/busbar.rb"
cmp -s Formula/busbar.rb "$tmp/Formula/busbar.rb" && { echo "FAIL: self-test could not break Formula/busbar.rb" >&2; exit 1; }
sh scripts/ci/check_formulae.sh >/dev/null || { echo "FAIL: the real formulae do not pass" >&2; exit 1; }
if (cd "$tmp" && sh "$repo/scripts/ci/check_formulae.sh") >/dev/null 2>&1; then
  echo "FAIL: check_formulae.sh accepted a formula with a Ruby syntax error" >&2; exit 1
fi
echo "check_formulae self-test OK"
