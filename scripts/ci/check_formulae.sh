#!/bin/sh
# Check Ruby syntax, tap structure, and the archive selected by each platform block.
set -eu
fail=0
err() { echo "FAIL: $*" >&2; fail=1; }
count() {
  grep -Ec "$@" || {
    status=$?
    [ "$status" -eq 1 ] || return "$status"
  }
}
command -v ruby >/dev/null || { echo "FAIL: no ruby on this host; the formulae cannot be parsed" >&2; exit 1; }
for f in Formula/busbar.rb Formula/busbar-admin.rb core-submission/busbar.rb; do
  # A real parse: a formula with a syntax error fails here (`brew style`/`brew audit` still run on the maintainer's machine).
  ruby -c "$f" >/dev/null || err "$f: Ruby syntax error (ruby -c)"
  grep -Eq '^class [A-Z][A-Za-z0-9]* < Formula$' "$f" || err "$f: missing 'class X < Formula'"
  [ "$(tail -n 1 "$f")" = "end" ] || err "$f: last line must be 'end'"
  ! grep -q 'BUSBAR_PROVIDERS' "$f" || err "$f: references retired BUSBAR_PROVIDERS env var"
done
for f in Formula/busbar.rb Formula/busbar-admin.rb; do
  case "$f" in
    Formula/busbar.rb) release_repo=GetBusbar/busbar ;;
    Formula/busbar-admin.rb) release_repo=GetBusbar/busbar-cli-admin ;;
  esac
  n=$(count '^  version([[:space:]]|$)' "$f")
  [ "$n" -eq 1 ] || err "$f: expected exactly one version line, got $n"
  version=$(LC_ALL=C sed -nE 's/^  version "((0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*))"$/\1/p' "$f")
  [ -n "$version" ] && [ "${#version}" -le 128 ] || err "$f: expected a stable release version MAJOR.MINOR.PATCH of at most 128 bytes"
  urls=$(count '^[[:space:]]*url ' "$f")
  shas=$(count '^[[:space:]]*sha256 ' "$f")
  good=$(count '^[[:space:]]*sha256 "[0-9a-f]{64}"$' "$f")
  [ "$urls" -gt 0 ] && [ "$urls" -eq "$shas" ] && [ "$shas" -eq "$good" ] || err "$f: url/sha256 mismatch or malformed ($urls/$shas/$good)"
  dup=$(grep -E '^[[:space:]]*sha256 ' "$f" | sed -E 's/^[[:space:]]+//' | sort | uniq -d | wc -l | tr -d ' ')
  [ "$dup" -eq 0 ] || err "$f: duplicate sha256"
  b_all=$(count '^[[:space:]]*BASE[[:space:]]*=' "$f")
  b=$(count '^[[:space:]]*BASE[[:space:]]*=[[:space:]]*"https://github\.com/'"$release_repo"'/releases/download/v#\{version\}"(\.freeze)?$' "$f")
  [ "$b_all" -eq 1 ] && [ "$b" -eq 1 ] || err "$f: BASE must be one https://github.com/$release_repo/releases/download/v#{version} line"
  bad=$(grep -E '^[[:space:]]*url ' "$f" | grep -Ev 'url "#\{BASE\}/[^"]*"$' | wc -l | tr -d ' ')
  [ "$bad" -eq 0 ] || err "$f: url not under #{BASE}"
  hard=$(count '^[[:space:]]*url .*[0-9]+\.[0-9]+\.[0-9]+' "$f")
  [ "$hard" -eq 0 ] || err "$f: hard-coded release in url"
  ruby "$(dirname "$0")/check_formula_bindings.rb" "$f" "$version" || err "$f: tap formula bindings"
  ! grep -q 'bump.yml' "$f" || err "$f: references bump.yml"
done
grep -q 'depends_on arch: :x86_64' Formula/busbar-admin.rb || err "busbar-admin: linux arm guard missing"
ruby "$(dirname "$0")/check_formula_bindings.rb" core-submission/busbar.rb || err "core-submission/busbar.rb: install binding"
grep -q 'version.head?' core-submission/busbar.rb || err "core-submission test block must accept head builds"
u=$(grep -o 'brew upgrade[^#]*' README.md | awk '{print $3}' | sort | tr '\n' ' ')
[ "$u" = "busbar busbar-admin " ] || err "README brew upgrade targets: '$u'"
[ "$fail" -eq 0 ] && echo "formula checks OK"
exit "$fail"
