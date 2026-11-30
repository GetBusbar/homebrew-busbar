#!/bin/sh
# Checks on the Homebrew formulae: a Ruby parse (ruby -c, the macOS system ruby on the native host) plus structural
# greps for the tap conventions. No Python.
set -eu
fail=0
err() { echo "FAIL: $*" >&2; fail=1; }
command -v ruby >/dev/null || { echo "FAIL: no ruby on this host; the formulae cannot be parsed" >&2; exit 1; }
for f in Formula/busbar.rb Formula/busbar-admin.rb core-submission/busbar.rb; do
  # A real parse: a formula with a syntax error fails here (`brew style`/`brew audit` still run on the maintainer's machine).
  ruby -c "$f" >/dev/null || err "$f: Ruby syntax error (ruby -c)"
  grep -Eq '^class [A-Z][A-Za-z0-9]* < Formula$' "$f" || err "$f: missing 'class X < Formula'"
  [ "$(tail -n 1 "$f")" = "end" ] || err "$f: last line must be 'end'"
  opens=$(grep -Ec '^[[:space:]]*(class|def|if|unless|case|on_[a-z_]+|livecheck|test|resource|service|head)[[:space:]].*\bdo\b|^[[:space:]]*(class|def|if|unless|case)\b|[[:space:]]do([[:space:]]*\|[^|]*\|)?[[:space:]]*$' "$f")
  closes=$(grep -Ec '^[[:space:]]*end[[:space:]]*$' "$f")
  [ "$opens" -eq "$closes" ] || err "$f: block openers ($opens) and end lines ($closes) differ"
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
