#!/bin/sh
# Static checks on the Homebrew formulae (shell + awk + ruby -c; no Python).
set -eu
fail=0
err() { echo "FAIL: $*" >&2; fail=1; }
for f in Formula/busbar.rb Formula/busbar-admin.rb core-submission/busbar.rb; do
  ruby -c "$f" >/dev/null || err "$f: ruby syntax"
done
for f in Formula/busbar.rb Formula/busbar-admin.rb; do
  n=$(grep -Ec '^  version "[0-9]+\.[0-9]+\.[0-9]+"$' "$f")
  [ "$n" -eq 1 ] || err "$f: expected exactly one version line, got $n"
  urls=$(grep -Ec '^[[:space:]]*url ' "$f")
  shas=$(grep -Ec '^[[:space:]]*sha256 ' "$f")
  good=$(grep -Ec '^[[:space:]]*sha256 "[0-9a-f]{64}"$' "$f")
  [ "$urls" -gt 0 ] && [ "$urls" -eq "$shas" ] && [ "$shas" -eq "$good" ] || err "$f: url/sha256 mismatch or malformed ($urls/$shas/$good)"
  dup=$(grep -E '^[[:space:]]*sha256 ' "$f" | sort | uniq -d | wc -l | tr -d ' ')
  [ "$dup" -eq 0 ] || err "$f: duplicate sha256"
  b=$(grep -Ec '^[[:space:]]*BASE[[:space:]]*=.*/download/v#\{version\}"' "$f")
  [ "$b" -eq 1 ] || err "$f: BASE must be one line ending in /download/v#{version}"
  bad=$(grep -E '^[[:space:]]*url ' "$f" | grep -Ev 'url "#\{BASE\}/[^"]*"$' | wc -l | tr -d ' ')
  [ "$bad" -eq 0 ] || err "$f: url not under #{BASE}"
  hard=$(grep -E '^[[:space:]]*url ' "$f" | grep -Ec '[0-9]+\.[0-9]+\.[0-9]+' || true)
  [ "$hard" -eq 0 ] || err "$f: hard-coded release in url"
  ! grep -q 'bump.yml' "$f" || err "$f: references bump.yml"
done
grep -q 'depends_on arch: :x86_64' Formula/busbar-admin.rb || err "busbar-admin: linux arm guard missing"
grep -q 'version.head?' core-submission/busbar.rb || err "core-submission test block must accept head builds"
u=$(grep -o 'brew upgrade[^#]*' README.md | awk '{print $3}' | sort | tr '\n' ' ')
[ "$u" = "busbar busbar-admin " ] || err "README brew upgrade targets: '$u'"
[ "$fail" -eq 0 ] && echo "formula checks OK"
exit "$fail"
