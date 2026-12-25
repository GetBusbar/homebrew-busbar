#!/bin/sh
# Check Ruby syntax, tap structure, and the archive selected by each platform block.
# Hermetic CI checks syntax, bindings, and digest uniqueness without fetching release assets.
# Release publishing can supply verified SHA256SUMS files inside the checkout via
# BUSBAR_SHA256SUMS, BUSBAR_MIGRATE_SHA256SUMS, and BUSBAR_ADMIN_SHA256SUMS, with
# the corresponding *_EXPECTED_VERSION and *_RELEASE_TAG set and set-shas on PATH.
set -eu
fail=0
cr=$(printf '\r')
err() { echo "FAIL: $*" >&2; fail=1; }
grep_allow_no_match() {
  grep "$@" || {
    status=$?
    if [ "$status" -ne 1 ]; then
      echo "FAIL: grep exited with status $status" >&2
      return "$status"
    fi
  }
}
count_formula_lines() {
  grep_allow_no_match -Ec "$1" <<EOF
$normalized
EOF
}
command -v ruby >/dev/null || { echo "FAIL: no ruby on this host; the formulae cannot be parsed" >&2; exit 1; }
for f in Formula/*.rb; do
  [ -e "$f" ] || [ -L "$f" ] || continue
  case "$f" in
    Formula/busbar.rb|Formula/busbar-lite.rb|Formula/busbar-migrate.rb|Formula/busbar-admin.rb) ;;
    *) err "$f: unexpected formula file" ;;
  esac
done
engine_files=Formula/busbar.rb
for f in Formula/busbar-lite.rb Formula/busbar-migrate.rb; do
  if [ -e "$f" ] || [ -L "$f" ]; then engine_files="$engine_files $f"; fi
done
for f in $engine_files Formula/busbar-admin.rb core-submission/busbar.rb; do
  # A real parse: a formula with a syntax error fails here (`brew style`/`brew audit` still run on the maintainer's machine).
  ruby -c "$f" >/dev/null || err "$f: Ruby syntax error (ruby -c)"
  last=$(tail -n 1 "$f")
  [ "${last%"$cr"}" = "end" ] || err "$f: last line must be 'end'"
  retired=$(grep_allow_no_match -c 'BUSBAR_PROVIDERS' "$f")
  [ "$retired" -eq 0 ] || err "$f: references retired BUSBAR_PROVIDERS env var"
done
for f in $engine_files Formula/busbar-admin.rb; do
  case "$f" in
    Formula/busbar-admin.rb) release_repo=GetBusbar/busbar-cli-admin ;;
    *) release_repo=GetBusbar/busbar ;;
  esac
  # Capture the normalized file first so a read failure cannot be masked.
  normalized=$(sed "s/$cr\$//" "$f")
  urls=$(count_formula_lines '^[[:space:]]*url ')
  shas=$(count_formula_lines '^[[:space:]]*sha256 ')
  good=$(count_formula_lines '^[[:space:]]*sha256 "[0-9a-f]{64}"[[:space:]]*$')
  [ "$urls" -gt 0 ] && [ "$urls" -eq "$shas" ] && [ "$shas" -eq "$good" ] || err "$f: url/sha256 mismatch or malformed ($urls/$shas/$good)"
  duplicates=$(awk '
    /^[[:space:]]*sha256 / {
      sub(/^[[:space:]]+/, "")
      sub(/[[:space:]]+$/, "")
      if (seen[$0]++) print
    }
  ' <<EOF
$normalized
EOF
  )
  [ -z "$duplicates" ] || err "$f: duplicate sha256"
  b_all=$(count_formula_lines '^[[:space:]]*BASE[[:space:]]*([+*/%&|^-]|\*\*|<<|>>|\|\||&&)?=([^=~>]|$)')
  case "$f" in
    Formula/busbar.rb|Formula/busbar-lite.rb)
      b=$(count_formula_lines '^[[:space:]]*BASE[[:space:]]*=[[:space:]]*"(https://github\.com/'"$release_repo"'/releases/download/v#\{version\}|https://getbusbar\.com/download/busbar/v#\{version\})"\.freeze$')
      [ "$b_all" -eq 1 ] && [ "$b" -eq 1 ] || err "$f: BASE must be one https://github.com/$release_repo/releases/download/v#{version} or https://getbusbar.com/download/busbar/v#{version} line"
      ;;
    Formula/busbar-migrate.rb)
      b=$(count_formula_lines '^[[:space:]]*BASE[[:space:]]*=[[:space:]]*"https://getbusbar\.com/download/busbar-migrate/v#\{version\}"\.freeze$')
      [ "$b_all" -eq 1 ] && [ "$b" -eq 1 ] || err "$f: BASE must be one https://getbusbar.com/download/busbar-migrate/v#{version} line"
      ;;
    *)
      b=$(count_formula_lines '^[[:space:]]*BASE[[:space:]]*=[[:space:]]*"https://github\.com/'"$release_repo"'/releases/download/v#\{version\}"\.freeze$')
      [ "$b_all" -eq 1 ] && [ "$b" -eq 1 ] || err "$f: BASE must be one https://github.com/$release_repo/releases/download/v#{version} line"
      ;;
  esac
  valid_urls=$(count_formula_lines '^[[:space:]]*url "#{BASE}/[^"]*"$')
  [ "$valid_urls" -eq "$urls" ] || err "$f: url not under #{BASE}"
  hard=$(count_formula_lines '^[[:space:]]*url .*[0-9]+\.[0-9]+\.[0-9]+')
  [ "$hard" -eq 0 ] || err "$f: hard-coded release in url"
  version=$(ruby "$(dirname "$0")/check_formula_bindings.rb" "$f" "$release_repo") || err "$f: tap formula bindings"
  case "$f" in
    Formula/busbar.rb) engine_version=$version ;;
    Formula/busbar-admin.rb|Formula/busbar-migrate.rb) ;;
    *) [ "$version" = "$engine_version" ] || err "$f: version must match busbar" ;;
  esac
  bumps=$(grep_allow_no_match -Fc 'bump.yml' "$f")
  [ "$bumps" -eq 0 ] || err "$f: references bump.yml"
done
# Match the renderer: each engine package ships distinct release assets.
# engine_files is a fixed list of repository paths without spaces.
awk '
  { sub(/\r$/, "") }
  $1 == "sha256" {
    if ($2 in owner && owner[$2] != FILENAME) {
      print "duplicate sha256 across engine formulae: " owner[$2] " and " FILENAME
      bad = 1
    }
    owner[$2] = FILENAME
  }
  END { exit bad }
' $engine_files >&2 || err "engine release checksum comparison failed"
case "$engine_version" in
  0.*|1.[0-5].*) [ "$engine_files" = Formula/busbar.rb ] || err "companions require Busbar 1.6.0 or later" ;;
esac
verify_release_checksums() {
  if [ -z "$3" ] || [ -z "$4" ] || [ -z "$5" ]; then
    err "$1: ${2}_SHA256SUMS, ${2}_EXPECTED_VERSION, and ${2}_RELEASE_TAG must all be nonempty for release verification"
  else
    set-shas "$1" --check-shas "--checksums=$3" "--expected-version=$4" "--release-tag=$5" ||
      err "$1: release checksum verification"
  fi
}
if [ -n "${BUSBAR_SHA256SUMS+x}${BUSBAR_EXPECTED_VERSION+x}${BUSBAR_RELEASE_TAG+x}" ]; then
  for f in $engine_files; do
    if [ "$f" = Formula/busbar-migrate.rb ]; then
      if [ -z "${BUSBAR_MIGRATE_SHA256SUMS+x}${BUSBAR_MIGRATE_EXPECTED_VERSION+x}${BUSBAR_MIGRATE_RELEASE_TAG+x}" ]; then
        err "Formula/busbar-migrate.rb: BUSBAR_MIGRATE_SHA256SUMS, BUSBAR_MIGRATE_EXPECTED_VERSION, and BUSBAR_MIGRATE_RELEASE_TAG must all be nonempty for release verification"
      fi
      continue
    fi
    verify_release_checksums "$f" BUSBAR "${BUSBAR_SHA256SUMS-}" \
      "${BUSBAR_EXPECTED_VERSION-}" "${BUSBAR_RELEASE_TAG-}"
  done
fi
if [ -n "${BUSBAR_MIGRATE_SHA256SUMS+x}${BUSBAR_MIGRATE_EXPECTED_VERSION+x}${BUSBAR_MIGRATE_RELEASE_TAG+x}" ]; then
  if [ -e Formula/busbar-migrate.rb ] || [ -L Formula/busbar-migrate.rb ]; then
    verify_release_checksums Formula/busbar-migrate.rb BUSBAR_MIGRATE "${BUSBAR_MIGRATE_SHA256SUMS-}" \
      "${BUSBAR_MIGRATE_EXPECTED_VERSION-}" "${BUSBAR_MIGRATE_RELEASE_TAG-}"
  else
    err "Formula/busbar-migrate.rb: missing formula for BUSBAR_MIGRATE release verification"
  fi
fi
if [ -n "${BUSBAR_ADMIN_SHA256SUMS+x}${BUSBAR_ADMIN_EXPECTED_VERSION+x}${BUSBAR_ADMIN_RELEASE_TAG+x}" ]; then
  verify_release_checksums Formula/busbar-admin.rb BUSBAR_ADMIN "${BUSBAR_ADMIN_SHA256SUMS-}" \
    "${BUSBAR_ADMIN_EXPECTED_VERSION-}" "${BUSBAR_ADMIN_RELEASE_TAG-}"
fi
ruby "$(dirname "$0")/check_formula_bindings.rb" core-submission/busbar.rb || err "core-submission/busbar.rb: source formula bindings"
upgrades=$(grep_allow_no_match -o 'brew upgrade[^#]*' README.md)
targets=$(awk 'NF {
  for (i = 3; i <= NF; i++) printf "%s%s", (i == 3 ? "" : " "), $i
  printf "\n"
}' <<EOF
$upgrades
EOF
)
u=$(sort -u <<EOF
$targets
EOF
)
[ "$u" = "busbar
busbar-admin
busbar-lite
busbar-migrate" ] || err "README brew upgrade targets: '$u'"
[ "$fail" -eq 0 ] && echo "formula checks OK"
exit "$fail"
