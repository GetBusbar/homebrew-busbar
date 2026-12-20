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

# Canonical 1.6.0 contract: engine SHA256SUMS carries macOS + Linux raw Lite binaries,
# and busbar-migrate ships from its own standalone tool release and SHA256SUMS.
sed '/busbar-lite-/d; /busbar-migrate-/d' "$tmp/good" > "$tmp/engine.sums"
ruby -rdigest -e '
  %w[busbar-aarch64-apple-darwin-lite busbar-x86_64-apple-darwin-lite busbar-aarch64 busbar-x86_64].each do |f|
    puts "#{Digest::SHA256.hexdigest(f)}  #{f}"
  end
' >> "$tmp/engine.sums"
ruby -rdigest -e '
  files = ["busbar-migrate-9.8.7.cdx.json", "busbar-migrate-9.8.7-x86_64-pc-windows-msvc.zip"]
  %w[aarch64 x86_64].product(%w[apple-darwin unknown-linux-gnu]) do |arch, os|
    files << "busbar-migrate-9.8.7-#{arch}-#{os}.tar.gz"
  end
  files.each { |f| puts "#{Digest::SHA256.hexdigest(f)}  #{f}" }
' > "$tmp/migrate.sums"
engine_digest=$(ruby -rdigest -e 'puts Digest::SHA256.file(ARGV.fetch(0)).hexdigest' "$tmp/engine.sums")
migrate_digest=$(ruby -rdigest -e 'puts Digest::SHA256.file(ARGV.fetch(0)).hexdigest' "$tmp/migrate.sums")

# Fail-closed checks for canonical tool/lite inputs.
if ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" --migrate-digest bad-digest \
    v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-mig" > "$tmp/log" 2>&1 || [ -e "$tmp/bad-mig" ]; then
  echo "FAIL: unapproved migrate SHA256SUMS accepted" >&2
  exit 1
fi
if ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" \
    v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-mig2" > "$tmp/log" 2>&1 || [ -e "$tmp/bad-mig2" ]; then
  echo "FAIL: --migrate-sums without --migrate-digest accepted" >&2
  exit 1
fi
sed '/busbar-migrate-9\.8\.7\.cdx\.json/d' "$tmp/migrate.sums" > "$tmp/migrate-nosbom.sums"
nosbom_digest=$(ruby -rdigest -e 'puts Digest::SHA256.file(ARGV.fetch(0)).hexdigest' "$tmp/migrate-nosbom.sums")
if ruby scripts/render-release.rb --migrate-sums "$tmp/migrate-nosbom.sums" --migrate-digest "$nosbom_digest" \
    v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-mig3" > "$tmp/log" 2>&1 || [ -e "$tmp/bad-mig3" ]; then
  echo "FAIL: migrate SHA256SUMS without SBOM accepted" >&2
  exit 1
fi
sed '/busbar-x86_64-apple-darwin-lite/d' "$tmp/engine.sums" > "$tmp/engine-partial-mac.sums"
partial_digest=$(ruby -rdigest -e 'puts Digest::SHA256.file(ARGV.fetch(0)).hexdigest' "$tmp/engine-partial-mac.sums")
if ruby scripts/render-release.rb v9.8.7 "$tmp/engine-partial-mac.sums" "$partial_digest" "$tmp/bad-mac-lite" busbar-lite > "$tmp/log" 2>&1 || [ -e "$tmp/bad-mac-lite" ]; then
  echo "FAIL: partial macOS raw Lite accepted" >&2
  exit 1
fi

ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" --migrate-digest "$migrate_digest" \
  v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/canonical"
cp "$tmp/canonical/"*.rb "$tmp/Formula/"
check
if [ -n "${SET_SHAS_BIN:-}" ]; then
  (
    cd "$tmp"
    for f in Formula/busbar.rb Formula/busbar-lite.rb; do
      "$SET_SHAS_BIN" "$f" --check-shas --checksums=engine.sums --expected-version=9.8.7 --release-tag=v9.8.7
    done
    "$SET_SHAS_BIN" Formula/busbar-migrate.rb --check-shas --checksums=migrate.sums --expected-version=9.8.7 --release-tag=v9.8.7
  )
fi
ruby -rdigest -e '
  lite = File.read(ARGV.fetch(0))
  abort "macOS+Linux raw lite must not depend on :linux" if lite.include?("depends_on :linux")
  lite_pairs = lite.scan(%r{url "#\{BASE\}/([^"]+)"\s+sha256 "([^"]+)"})
  abort "expected 4 raw lite binaries" unless lite_pairs.size == 4
  expected_lite = %w[busbar-aarch64-apple-darwin-lite busbar-x86_64-apple-darwin-lite busbar-aarch64 busbar-x86_64]
  abort "unexpected raw lite assets: #{lite_pairs.map(&:first)}" unless lite_pairs.map(&:first).sort == expected_lite.sort
  abort "raw lite digest mismatch" unless lite_pairs.all? { |asset, sha| Digest::SHA256.hexdigest(asset) == sha }

  mig = File.read(ARGV.fetch(1))
  abort "migrate BASE mismatch" unless mig.include?(%q{BASE = "https://getbusbar.com/download/busbar-migrate/v#{version}".freeze})
  mig_pairs = mig.scan(%r{url "#\{BASE\}/([^"]+)"\s+sha256 "([^"]+)"})
  abort "expected 4 migrate archives" unless mig_pairs.size == 4
  abort "migrate digest mismatch" unless mig_pairs.all? { |asset, sha| Digest::SHA256.hexdigest(asset.gsub(%q{#{version}}, "9.8.7")) == sha }
' "$tmp/Formula/busbar-lite.rb" "$tmp/Formula/busbar-migrate.rb"

sed 's@/busbar-aarch64-apple-darwin-lite"@/busbar-x86_64-apple-darwin-lite"@' "$tmp/canonical/busbar-lite.rb" > "$tmp/Formula/busbar-lite.rb"
reject "incorrect macOS Lite binary"
sed 's/if OS\.mac?/if OS.linux?/' "$tmp/canonical/busbar-lite.rb" > "$tmp/Formula/busbar-lite.rb"
reject "platform-specific busbar-lite install"
cp "$tmp/canonical/busbar-lite.rb" "$tmp/Formula/busbar-lite.rb"
sed 's@/download/busbar/v@/download/busbar-migrate/v@' "$tmp/canonical/busbar.rb" > "$tmp/Formula/busbar.rb"
reject "BASE must be one"
cp "$tmp/canonical/busbar.rb" "$tmp/Formula/busbar.rb"
sed 's@busbar-migrate-#{version}-aarch64@busbar-migrate-aarch64@' "$tmp/canonical/busbar-migrate.rb" > "$tmp/Formula/busbar-migrate.rb"
reject "incorrect platform archive set"
echo "canonical macOS+Linux Lite and standalone busbar-migrate rendering OK"
