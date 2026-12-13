#!/bin/sh
set -eu
repo=$(pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/check-formulae.XXXXXX")
trap 'rm -rf "$tmp"' 0
cp -R Formula core-submission README.md "$tmp/"

reject() {
  expected=$1
  if (cd "$tmp" && sh "$repo/scripts/ci/check_formulae.sh") > "$tmp/log" 2>&1 ||
      ! grep -Fq "$expected" "$tmp/log"; then
    cat "$tmp/log" >&2
    echo "FAIL: fixture must fail with '$expected'" >&2
    exit 1
  fi
}

sh scripts/ci/check_formulae.sh >/dev/null
sed 's@/GetBusbar/busbar/releases/@/GetBusbar/busbar-cli-admin/releases/@' Formula/busbar.rb > "$tmp/Formula/busbar.rb"
reject 'Formula/busbar.rb: BASE must be one https://github.com/GetBusbar/busbar/releases/'
cp Formula/busbar.rb "$tmp/Formula/busbar.rb"
sed 's@/GetBusbar/busbar-cli-admin/releases/@/GetBusbar/busbar/releases/@' Formula/busbar-admin.rb > "$tmp/Formula/busbar-admin.rb"
reject 'Formula/busbar-admin.rb: BASE must be one https://github.com/GetBusbar/busbar-cli-admin/releases/'
cp Formula/busbar-admin.rb "$tmp/Formula/busbar-admin.rb"

sed 's/^  desc \(.*\)$/  desc(\1/' Formula/busbar.rb > "$tmp/Formula/busbar.rb"
reject 'Ruby syntax error'

awk '
  /^      sha256 / { sha = $2 }
  /^    sha256 / { $0 = "    sha256 " sha }
  { print }
' Formula/busbar-admin.rb > "$tmp/Formula/busbar-admin.rb"
cp Formula/busbar.rb "$tmp/Formula/busbar.rb"
reject 'duplicate sha256'
cp Formula/busbar-admin.rb "$tmp/Formula/busbar-admin.rb"

awk '
  { line[NR] = $0 }
  /url.*aarch64-apple-darwin/ { arm = NR }
  /url.*x86_64-apple-darwin/ { intel = NR }
  END {
    for (i=1; i<=NR; i++) {
      if (i == arm || i == arm+1) print line[i-arm+intel]
      else if (i == intel || i == intel+1) print line[i-intel+arm]
      else print line[i]
    }
  }
' Formula/busbar.rb > "$tmp/Formula/busbar.rb"
reject 'does not match enclosing platform'

sed '/^  version /d' Formula/busbar.rb > "$tmp/Formula/busbar.rb"
reject 'expected exactly one version line, got 0'
cp Formula/busbar.rb "$tmp/Formula/busbar.rb"

awk '
  /depends_on arch:/ { constraint = $0; next }
  { print }
  /^    sha256 / { print constraint }
' Formula/busbar-admin.rb > "$tmp/Formula/busbar-admin.rb"
(cd "$tmp" && sh "$repo/scripts/ci/check_formulae.sh") > "$tmp/log" 2>&1 || { cat "$tmp/log" >&2; exit 1; }
sed 's/depends_on arch: :x86_64/depends_on arch: :arm64/' "$tmp/Formula/busbar-admin.rb" > "$tmp/mismatch.rb"
mv "$tmp/mismatch.rb" "$tmp/Formula/busbar-admin.rb"
reject 'does not match enclosing platform'

echo "check_formulae self-test OK"
