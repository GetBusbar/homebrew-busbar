#!/bin/sh
set -eu
repo=$(pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/render-release.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
# Synthetic bytes for a test-only release. No release pins in the checkout.
ruby -rdigest -e '
  files = ["busbar-v9.8.7.cdx.json"]
  %w[busbar busbar-lite busbar-migrate].product(%w[aarch64 x86_64], %w[apple-darwin unknown-linux-gnu]) do |name, arch, os|
    files << "#{name}-#{arch}-#{os}.tar.gz"
  end
  files.reverse_each { |file| puts "#{Digest::SHA256.hexdigest(file)}  #{file}" }
' > "$tmp/sums"
render() {
  ruby scripts/render-release.rb "$1" "$tmp/sums" "${2:-$(ruby -rdigest -e 'puts Digest::SHA256.file(ARGV.fetch(0)).hexdigest' "$tmp/sums")}" "$tmp/Formula"
}
reject_render() {
  if render "$@" > "$tmp/log" 2>&1 || [ -e "$tmp/Formula" ]; then
    echo "FAIL: unsafe release accepted" >&2
    exit 1
  fi
}
reject_render v9.8.7 bad-digest
reject_render v9.8.6
reject_render v9.8.7-rc.1
cp "$tmp/sums" "$tmp/good"
head -1 "$tmp/good" >> "$tmp/sums"
reject_render v9.8.7
sed '/busbar-lite-aarch64-apple/d' "$tmp/good" > "$tmp/sums"
reject_render v9.8.7
cp "$tmp/good" "$tmp/sums"
render v9.8.7
cp -R core-submission README.md "$tmp/"
cp Formula/busbar-admin.rb "$tmp/Formula/"
check() { (cd "$tmp" && sh "$repo/scripts/ci/check_formulae.sh"); }
# The Rust integration test supplies the real binary on both CI platforms.
verify_sums() {
  [ -n "${SET_SHAS_BIN:-}" ] || return 0
  (
    cd "$tmp"
    for f in Formula/busbar.rb Formula/busbar-lite.rb Formula/busbar-migrate.rb; do
      [ -f "$f" ] || continue
      "$SET_SHAS_BIN" "$f" --check-shas --checksums=sums --expected-version=9.8.7 --release-tag=v9.8.7
    done
  )
}
check
verify_sums
ruby -rdigest -e '
  ARGV.each do |file|
    pairs = File.read(file).scan(%r{url "#\{BASE\}/([^"]+)"\s+sha256 "([^"]+)"})
    abort file unless pairs.size == 4 && pairs.all? { |asset, sha| Digest::SHA256.hexdigest(asset) == sha }
  end
' "$tmp/Formula/busbar.rb" "$tmp/Formula/busbar-lite.rb" "$tmp/Formula/busbar-migrate.rb"
reject() {
  if check > "$tmp/log" 2>&1 || ! grep -Fq "$1" "$tmp/log"; then
    cat "$tmp/log" >&2
    exit 1
  fi
}
mv "$tmp/Formula/busbar-lite.rb" "$tmp/lite"
check
sed 's/9.8.7/9.8.6/' "$tmp/lite" > "$tmp/Formula/busbar-lite.rb"
reject "version must match"
sed 's@/busbar-lite-aarch64@/busbar-aarch64@g' "$tmp/lite" > "$tmp/Formula/busbar-lite.rb"
reject "incorrect platform archive set"
echo "release rendering OK"

# Today's signed handoff has raw Linux core binaries, no Lite tarballs.
sed '/busbar-lite-/d; /busbar-migrate-/d' "$tmp/good" > "$tmp/sums"
ruby -rdigest -e '%w[busbar-aarch64 busbar-x86_64].each { |f| puts "#{Digest::SHA256.hexdigest(f)}  #{f}" }' >> "$tmp/sums"
ruby scripts/render-release.rb v9.8.7 "$tmp/sums" "$(ruby -rdigest -e 'puts Digest::SHA256.file(ARGV.fetch(0)).hexdigest' "$tmp/sums")" "$tmp/linux" busbar busbar-lite
rm "$tmp/Formula/busbar-migrate.rb"
cp "$tmp/linux/"*.rb "$tmp/Formula/"
check
verify_sums
sed 's@/busbar-aarch64"@/busbar-x86_64"@' "$tmp/linux/busbar-lite.rb" > "$tmp/Formula/busbar-lite.rb"
reject "incorrect Linux Lite binary"
sed 's/=> "busbar-lite"/=> "busbar"/' "$tmp/linux/busbar-lite.rb" > "$tmp/Formula/busbar-lite.rb"
reject "architecture-specific busbar-lite install"
echo "Linux Lite rendering OK"
