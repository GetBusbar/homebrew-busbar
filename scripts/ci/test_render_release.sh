#!/bin/sh
set -eu
unset BUSBAR_SHA256SUMS BUSBAR_EXPECTED_VERSION BUSBAR_RELEASE_TAG \
  BUSBAR_MIGRATE_SHA256SUMS BUSBAR_MIGRATE_EXPECTED_VERSION BUSBAR_MIGRATE_RELEASE_TAG \
  BUSBAR_ADMIN_SHA256SUMS BUSBAR_ADMIN_EXPECTED_VERSION BUSBAR_ADMIN_RELEASE_TAG
repo=$(pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/render-release.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

digest_of() {
  ruby -rdigest -e 'puts Digest::SHA256.file(ARGV.fetch(0)).hexdigest' "$1"
}

# Synthetic bytes for a test-only canonical 1.6.0+ release. No release pins in the checkout.
ruby -rdigest -e '
  files = ["busbar-v9.8.7.cdx.json"]
  %w[aarch64 x86_64].product(%w[apple-darwin unknown-linux-gnu]) do |arch, os|
    files << "busbar-#{arch}-#{os}.tar.gz"
  end
  files.concat(%w[busbar-aarch64-apple-darwin-lite busbar-x86_64-apple-darwin-lite busbar-aarch64 busbar-x86_64])
  files.reverse_each { |file| puts "#{Digest::SHA256.hexdigest(file)}  #{file}" }
' > "$tmp/engine.good"

ruby -rdigest -e '
  files = ["busbar-migrate-9.8.7.cdx.json", "busbar-migrate-9.8.7-x86_64-pc-windows-msvc.zip"]
  %w[aarch64 x86_64].product(%w[apple-darwin unknown-linux-gnu]) do |arch, os|
    files << "busbar-migrate-9.8.7-#{arch}-#{os}.tar.gz"
  end
  files.each { |file| puts "#{Digest::SHA256.hexdigest(file)}  #{file}" }
' > "$tmp/migrate.good"

cp "$tmp/engine.good" "$tmp/engine.sums"
cp "$tmp/migrate.good" "$tmp/migrate.sums"
engine_digest=$(digest_of "$tmp/engine.sums")
migrate_digest=$(digest_of "$tmp/migrate.sums")

reject_cmd() {
  out_dir=$1
  shift
  if "$@" > "$tmp/log" 2>&1 || [ -e "$out_dir" ]; then
    echo "FAIL: unsafe release accepted: $*" >&2
    cat "$tmp/log" >&2 || true
    exit 1
  fi
}

reject_cmd_msg() {
  expected=$1
  out_dir=$2
  shift 2
  if "$@" > "$tmp/log" 2>&1 || [ -e "$out_dir" ] || ! grep -Fq "$expected" "$tmp/log"; then
    echo "FAIL: expected '$expected' for: $*" >&2
    cat "$tmp/log" >&2 || true
    exit 1
  fi
}

# Basic manifest / tag / digest fail-closed checks.
reject_cmd_msg "unapproved SHA256SUMS" "$tmp/bad-digest" ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" --migrate-digest "$migrate_digest" \
  v9.8.7 "$tmp/engine.sums" bad-digest "$tmp/bad-digest"
reject_cmd_msg "missing SBOM for v9.8.6" "$tmp/bad-sbom" ruby scripts/render-release.rb \
  v9.8.6 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-sbom" busbar
reject_cmd_msg "expected stable vMAJOR.MINOR.PATCH" "$tmp/bad-rc" ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" --migrate-digest "$migrate_digest" \
  v9.8.7-rc.1 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-rc"
sed 's/busbar-v9\.8\.7\.cdx\.json/busbar-v1.5.5.cdx.json/' "$tmp/engine.good" > "$tmp/engine-155.sums"
reject_cmd_msg "requires Busbar 1.6.0 or later" "$tmp/bad-old" ruby scripts/render-release.rb \
  v1.5.5 "$tmp/engine-155.sums" "$(digest_of "$tmp/engine-155.sums")" "$tmp/bad-old" busbar

cp "$tmp/engine.good" "$tmp/engine-dup.sums"
head -1 "$tmp/engine.good" >> "$tmp/engine-dup.sums"
reject_cmd "$tmp/bad-dup" ruby scripts/render-release.rb v9.8.7 "$tmp/engine-dup.sums" "$(digest_of "$tmp/engine-dup.sums")" "$tmp/bad-dup" busbar

# Fail closed: busbar-migrate must never render without --migrate-sums and --migrate-digest,
# even when the engine manifest contains legacy unversioned OR canonical versioned migrate archives.
reject_cmd "$tmp/bad-mig-missing" ruby scripts/render-release.rb v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-mig-missing"

cp "$tmp/engine.good" "$tmp/engine-with-canonical-mig.sums"
grep 'busbar-migrate-9\.8\.7-' "$tmp/migrate.good" >> "$tmp/engine-with-canonical-mig.sums"
reject_cmd "$tmp/bad-mig-engine-canonical" ruby scripts/render-release.rb v9.8.7 "$tmp/engine-with-canonical-mig.sums" \
  "$(digest_of "$tmp/engine-with-canonical-mig.sums")" "$tmp/bad-mig-engine-canonical" busbar-migrate

cp "$tmp/engine.good" "$tmp/engine-with-legacy-mig.sums"
ruby -rdigest -e '
  %w[aarch64 x86_64].product(%w[apple-darwin unknown-linux-gnu]) do |arch, os|
    file = "busbar-migrate-#{arch}-#{os}.tar.gz"
    puts "#{Digest::SHA256.hexdigest(file)}  #{file}"
  end
' >> "$tmp/engine-with-legacy-mig.sums"
reject_cmd "$tmp/bad-mig-engine-legacy" ruby scripts/render-release.rb v9.8.7 "$tmp/engine-with-legacy-mig.sums" \
  "$(digest_of "$tmp/engine-with-legacy-mig.sums")" "$tmp/bad-mig-engine-legacy" busbar-migrate

reject_cmd "$tmp/bad-mig-digest" ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" --migrate-digest bad-digest \
  v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-mig-digest"
reject_cmd "$tmp/bad-mig-pair" ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" \
  v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-mig-pair"
# Fail closed on repeated manifest / approval-digest options or unknown flags.
reject_cmd "$tmp/bad-dup-mig-sums-1" ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" --migrate-sums "$tmp/migrate.sums" \
  --migrate-digest "$migrate_digest" v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-dup-mig-sums-1"
reject_cmd "$tmp/bad-dup-mig-sums-2" ruby scripts/render-release.rb --migrate-sums="$tmp/migrate.sums" --migrate-sums "$tmp/migrate.sums" \
  --migrate-digest "$migrate_digest" v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-dup-mig-sums-2"
reject_cmd "$tmp/bad-dup-mig-digest-1" ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" \
  --migrate-digest "$migrate_digest" --migrate-digest "$migrate_digest" v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-dup-mig-digest-1"
reject_cmd "$tmp/bad-dup-mig-digest-2" ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" \
  --migrate-digest="$migrate_digest" --migrate-digest="$migrate_digest" v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-dup-mig-digest-2"
reject_cmd "$tmp/bad-unknown-sums" ruby scripts/render-release.rb --sums "$tmp/engine.sums" --digest "$engine_digest" \
  v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-unknown-sums" busbar

sed '/busbar-migrate-9\.8\.7\.cdx\.json/d' "$tmp/migrate.good" > "$tmp/migrate-nosbom.sums"
reject_cmd "$tmp/bad-mig-nosbom" ruby scripts/render-release.rb --migrate-sums "$tmp/migrate-nosbom.sums" \
  --migrate-digest "$(digest_of "$tmp/migrate-nosbom.sums")" v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/bad-mig-nosbom"

# Fail closed: busbar-lite must never silently drop macOS or fall back to legacy archive tarballs.
sed '/-apple-darwin-lite$/d' "$tmp/engine.good" > "$tmp/engine-linux-only-lite.sums"
reject_cmd "$tmp/bad-linux-only-lite" ruby scripts/render-release.rb v9.8.7 "$tmp/engine-linux-only-lite.sums" \
  "$(digest_of "$tmp/engine-linux-only-lite.sums")" "$tmp/bad-linux-only-lite" busbar busbar-lite

sed '/busbar-x86_64-apple-darwin-lite$/d' "$tmp/engine.good" > "$tmp/engine-partial-mac-lite.sums"
reject_cmd "$tmp/bad-partial-mac-lite" ruby scripts/render-release.rb v9.8.7 "$tmp/engine-partial-mac-lite.sums" \
  "$(digest_of "$tmp/engine-partial-mac-lite.sums")" "$tmp/bad-partial-mac-lite" busbar-lite

sed '/-apple-darwin-lite$/d; /  busbar-aarch64$/d; /  busbar-x86_64$/d' "$tmp/engine.good" > "$tmp/engine-legacy-lite-only.sums"
ruby -rdigest -e '
  %w[aarch64 x86_64].product(%w[apple-darwin unknown-linux-gnu]) do |arch, os|
    file = "busbar-lite-#{arch}-#{os}.tar.gz"
    puts "#{Digest::SHA256.hexdigest(file)}  #{file}"
  end
' >> "$tmp/engine-legacy-lite-only.sums"
reject_cmd "$tmp/bad-legacy-lite" ruby scripts/render-release.rb v9.8.7 "$tmp/engine-legacy-lite-only.sums" \
  "$(digest_of "$tmp/engine-legacy-lite-only.sums")" "$tmp/bad-legacy-lite" busbar-lite

# Canonical raw Lite binaries take strict precedence even if legacy busbar-lite-*.tar.gz entries also exist.
cp "$tmp/engine.good" "$tmp/engine-both-lite.sums"
ruby -rdigest -e '
  %w[aarch64 x86_64].product(%w[apple-darwin unknown-linux-gnu]) do |arch, os|
    file = "busbar-lite-#{arch}-#{os}.tar.gz"
    puts "#{Digest::SHA256.hexdigest(file)}  #{file}"
  end
' >> "$tmp/engine-both-lite.sums"
ruby scripts/render-release.rb v9.8.7 "$tmp/engine-both-lite.sums" "$(digest_of "$tmp/engine-both-lite.sums")" "$tmp/precedence" busbar-lite
ruby -e '
  lite = File.read(ARGV.fetch(0))
  abort "legacy archive selected instead of canonical raw lite" if lite.include?("busbar-lite-")
  pairs = lite.scan(%r{url "#\{BASE\}/([^"]+)"\s+sha256 "([^"]+)"})
  expected = %w[busbar-aarch64-apple-darwin-lite busbar-x86_64-apple-darwin-lite busbar-aarch64 busbar-x86_64]
  abort "expected canonical raw lite binaries, got #{pairs.map(&:first)}" unless pairs.map(&:first).sort == expected.sort
' "$tmp/precedence/busbar-lite.rb"

# Canonical 3-package render and full formula validation.
ruby scripts/render-release.rb --migrate-sums "$tmp/migrate.sums" --migrate-digest "$migrate_digest" \
  v9.8.7 "$tmp/engine.sums" "$engine_digest" "$tmp/canonical"

mkdir -p "$tmp/Formula"
cp -R core-submission README.md "$tmp/"
cp Formula/busbar-admin.rb "$tmp/Formula/"
cp "$tmp/canonical/"*.rb "$tmp/Formula/"

check() { (cd "$tmp" && sh "$repo/scripts/ci/check_formulae.sh"); }
reject() {
  if check > "$tmp/log" 2>&1 || ! grep -Fq "$1" "$tmp/log"; then
    cat "$tmp/log" >&2
    exit 1
  fi
}
# Distinct packages must not reuse the same release artifact digest.
cp "$tmp/Formula/busbar-lite.rb" "$tmp/lite-original"
digest=$(awk '/sha256 / { print $2; exit }' "$tmp/Formula/busbar.rb")
awk -v digest="$digest" '/sha256 / && !changed { $2 = digest; changed = 1 } { print }' \
  "$tmp/lite-original" > "$tmp/Formula/busbar-lite.rb"
reject "duplicate sha256 across engine formulae"
sed 's/9.8.7/1.5.9/' "$tmp/lite-original" > "$tmp/Formula/busbar-lite.rb"
if ruby "$repo/scripts/ci/check_formula_bindings.rb" "$tmp/Formula/busbar-lite.rb" GetBusbar/busbar > "$tmp/log" 2>&1 ||
    ! grep -Fq 'companions require Busbar 1.6.0 or later' "$tmp/log"; then
  echo "FAIL: standalone binding check did not diagnose a pre-1.6 companion" >&2
  exit 1
fi
mv "$tmp/lite-original" "$tmp/Formula/busbar-lite.rb"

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
  busbar = File.read(ARGV.fetch(0))
  busbar_pairs = busbar.scan(%r{url "#\{BASE\}/([^"]+)"\s+sha256 "([^"]+)"})
  abort "expected 4 busbar archives" unless busbar_pairs.size == 4
  abort "busbar digest mismatch" unless busbar_pairs.all? { |asset, sha| Digest::SHA256.hexdigest(asset) == sha }

  lite = File.read(ARGV.fetch(1))
  abort "macOS+Linux raw lite must not depend on :linux" if lite.include?("depends_on :linux")
  lite_pairs = lite.scan(%r{url "#\{BASE\}/([^"]+)"\s+sha256 "([^"]+)"})
  abort "expected 4 raw lite binaries" unless lite_pairs.size == 4
  expected_lite = %w[busbar-aarch64-apple-darwin-lite busbar-x86_64-apple-darwin-lite busbar-aarch64 busbar-x86_64]
  abort "unexpected raw lite assets: #{lite_pairs.map(&:first)}" unless lite_pairs.map(&:first).sort == expected_lite.sort
  abort "raw lite digest mismatch" unless lite_pairs.all? { |asset, sha| Digest::SHA256.hexdigest(asset) == sha }

  mig = File.read(ARGV.fetch(2))
  abort "migrate BASE mismatch" unless mig.include?(%q{BASE = "https://getbusbar.com/download/busbar-migrate/v#{version}".freeze})
  mig_pairs = mig.scan(%r{url "#\{BASE\}/([^"]+)"\s+sha256 "([^"]+)"})
  abort "expected 4 migrate archives" unless mig_pairs.size == 4
  abort "migrate digest mismatch" unless mig_pairs.all? { |asset, sha| Digest::SHA256.hexdigest(asset.gsub(%q{#{version}}, "9.8.7")) == sha }
' "$tmp/Formula/busbar.rb" "$tmp/Formula/busbar-lite.rb" "$tmp/Formula/busbar-migrate.rb"

sed 's/9.8.7/9.8.6/' "$tmp/canonical/busbar-lite.rb" > "$tmp/Formula/busbar-lite.rb"
reject "version must match"
sed 's@/busbar-aarch64-apple-darwin-lite"@/busbar-x86_64-apple-darwin-lite"@' "$tmp/canonical/busbar-lite.rb" > "$tmp/Formula/busbar-lite.rb"
reject "incorrect macOS Lite binary"
sed 's@/busbar-aarch64"@/busbar-x86_64"@' "$tmp/canonical/busbar-lite.rb" > "$tmp/Formula/busbar-lite.rb"
reject "incorrect Linux Lite binary"
sed 's/if OS\.mac?/if OS.linux?/' "$tmp/canonical/busbar-lite.rb" > "$tmp/Formula/busbar-lite.rb"
reject "platform-specific busbar-lite install"
cp "$tmp/canonical/busbar-lite.rb" "$tmp/Formula/busbar-lite.rb"
sed 's@/download/busbar/v@/download/busbar-migrate/v@' "$tmp/canonical/busbar.rb" > "$tmp/Formula/busbar.rb"
reject "BASE must be one"
if ruby "$repo/scripts/ci/check_formula_bindings.rb" "$tmp/Formula/busbar.rb" GetBusbar/busbar > "$tmp/log" 2>&1 ||
    ! grep -Fq 'BASE must reference the approved release URL' "$tmp/log"; then
  cat "$tmp/log" >&2
  echo "FAIL: check_formula_bindings.rb must reject disallowed BASE URL" >&2
  exit 1
fi
cp "$tmp/canonical/busbar.rb" "$tmp/Formula/busbar.rb"
sed 's@busbar-migrate-#{version}-aarch64@busbar-migrate-aarch64@' "$tmp/canonical/busbar-migrate.rb" > "$tmp/Formula/busbar-migrate.rb"
reject "incorrect platform archive set"
cp "$tmp/canonical/busbar-migrate.rb" "$tmp/Formula/busbar-migrate.rb"

# Engine-only patch (busbar + busbar-lite at 9.8.8 while standalone busbar-migrate stays at 9.8.7) must pass.
sed 's/9.8.7/9.8.8/' "$tmp/canonical/busbar.rb" > "$tmp/Formula/busbar.rb"
sed 's/9.8.7/9.8.8/' "$tmp/canonical/busbar-lite.rb" > "$tmp/Formula/busbar-lite.rb"
check
cp "$tmp/canonical/busbar.rb" "$tmp/Formula/busbar.rb"
cp "$tmp/canonical/busbar-lite.rb" "$tmp/Formula/busbar-lite.rb"

# Fail closed: check_formula_bindings.rb must reject Linux-only Lite, legacy Lite archives,
# and engine-hosted unversioned (or versioned) Migrate formulae.
sha_for() {
  awk -v f="$2" '$2 == f { print $1; exit }' "$1"
}
lite_linux_arm_sha=$(sha_for "$tmp/engine.sums" busbar-aarch64)
lite_linux_intel_sha=$(sha_for "$tmp/engine.sums" busbar-x86_64)
cat > "$tmp/Formula/busbar-lite.rb" <<EOF
class BusbarLite < Formula
  desc "Minimal LLM gateway engine for signed drop-in plugins"
  homepage "https://getbusbar.com"
  version "9.8.7"
  license "Apache-2.0"

  BASE = "https://getbusbar.com/download/busbar/v#{version}".freeze

  depends_on :linux

  on_linux do
    on_arm do
      url "#{BASE}/busbar-aarch64"
      sha256 "$lite_linux_arm_sha"
    end
    on_intel do
      url "#{BASE}/busbar-x86_64"
      sha256 "$lite_linux_intel_sha"
    end
  end

  def install
    bin.install (Hardware::CPU.arm? ? "busbar-aarch64" : "busbar-x86_64") => "busbar-lite"
  end

  test do
    assert_match(/\\Abusbar #{Regexp.escape(version.to_s)}(?=\\s|\\z)/, shell_output("#{bin}/busbar-lite --version"))
  end
end
EOF
reject "depends_on linux does not match enclosing platform target"
if [ -n "${SET_SHAS_BIN:-}" ]; then
  if (cd "$tmp" && "$SET_SHAS_BIN" Formula/busbar-lite.rb --check-shas --checksums=engine.sums --expected-version=9.8.7 --release-tag=v9.8.7) > "$tmp/log" 2>&1 ||
      ! grep -Fq 'platform requirement excludes active target' "$tmp/log"; then
    cat "$tmp/log" >&2
    echo "FAIL: set-shas must reject Linux-only busbar-lite.rb structurally" >&2
    exit 1
  fi
fi

leg_mac_arm_sha=$(sha_for "$tmp/engine-legacy-lite-only.sums" busbar-lite-aarch64-apple-darwin.tar.gz)
leg_mac_intel_sha=$(sha_for "$tmp/engine-legacy-lite-only.sums" busbar-lite-x86_64-apple-darwin.tar.gz)
leg_lin_arm_sha=$(sha_for "$tmp/engine-legacy-lite-only.sums" busbar-lite-aarch64-unknown-linux-gnu.tar.gz)
leg_lin_intel_sha=$(sha_for "$tmp/engine-legacy-lite-only.sums" busbar-lite-x86_64-unknown-linux-gnu.tar.gz)
cat > "$tmp/Formula/busbar-lite.rb" <<EOF
class BusbarLite < Formula
  desc "Minimal LLM gateway engine for signed drop-in plugins"
  homepage "https://getbusbar.com"
  version "9.8.7"
  license "Apache-2.0"

  BASE = "https://getbusbar.com/download/busbar/v#{version}".freeze

  on_macos do
    on_arm do
      url "#{BASE}/busbar-lite-aarch64-apple-darwin.tar.gz"
      sha256 "$leg_mac_arm_sha"
    end
    on_intel do
      url "#{BASE}/busbar-lite-x86_64-apple-darwin.tar.gz"
      sha256 "$leg_mac_intel_sha"
    end
  end

  on_linux do
    on_arm do
      url "#{BASE}/busbar-lite-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "$leg_lin_arm_sha"
    end
    on_intel do
      url "#{BASE}/busbar-lite-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "$leg_lin_intel_sha"
    end
  end

  def install
    bin.install "busbar-lite"
  end

  test do
    assert_match(/\\Abusbar #{Regexp.escape(version.to_s)}(?=\\s|\\z)/, shell_output("#{bin}/busbar-lite --version"))
  end
end
EOF
reject "expected platform-specific busbar-lite install"
if [ -n "${SET_SHAS_BIN:-}" ]; then
  if (cd "$tmp" && "$SET_SHAS_BIN" Formula/busbar-lite.rb --check-shas --checksums=engine-legacy-lite-only.sums --expected-version=9.8.7 --release-tag=v9.8.7) > "$tmp/log" 2>&1 ||
      ! grep -Fq 'incorrect Lite binary' "$tmp/log"; then
    cat "$tmp/log" >&2
    echo "FAIL: set-shas must reject legacy tarball busbar-lite.rb structurally" >&2
    exit 1
  fi
fi
cp "$tmp/canonical/busbar-lite.rb" "$tmp/Formula/busbar-lite.rb"

mig_mac_arm_sha=$(sha_for "$tmp/engine-with-legacy-mig.sums" busbar-migrate-aarch64-apple-darwin.tar.gz)
mig_mac_intel_sha=$(sha_for "$tmp/engine-with-legacy-mig.sums" busbar-migrate-x86_64-apple-darwin.tar.gz)
mig_lin_arm_sha=$(sha_for "$tmp/engine-with-legacy-mig.sums" busbar-migrate-aarch64-unknown-linux-gnu.tar.gz)
mig_lin_intel_sha=$(sha_for "$tmp/engine-with-legacy-mig.sums" busbar-migrate-x86_64-unknown-linux-gnu.tar.gz)
cat > "$tmp/Formula/busbar-migrate.rb" <<EOF
class BusbarMigrate < Formula
  desc "Standalone Busbar 1.5.5 to 1.6.0 configuration migration tool"
  homepage "https://getbusbar.com"
  version "9.8.7"
  license "Apache-2.0"

  BASE = "https://getbusbar.com/download/busbar/v#{version}".freeze

  on_macos do
    on_arm do
      url "#{BASE}/busbar-migrate-aarch64-apple-darwin.tar.gz"
      sha256 "$mig_mac_arm_sha"
    end
    on_intel do
      url "#{BASE}/busbar-migrate-x86_64-apple-darwin.tar.gz"
      sha256 "$mig_mac_intel_sha"
    end
  end

  on_linux do
    on_arm do
      url "#{BASE}/busbar-migrate-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "$mig_lin_arm_sha"
    end
    on_intel do
      url "#{BASE}/busbar-migrate-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "$mig_lin_intel_sha"
    end
  end

  def install
    bin.install "busbar-migrate"
  end

  test do
    assert_match(/\\Abusbar-migrate #{Regexp.escape(version.to_s)}(?=\\s|\\z)/, shell_output("#{bin}/busbar-migrate --version"))
  end
end
EOF
reject "BASE must be one https://getbusbar.com/download/busbar-migrate/v#{version} line"
if ruby "$repo/scripts/ci/check_formula_bindings.rb" "$tmp/Formula/busbar-migrate.rb" GetBusbar/busbar > "$tmp/log" 2>&1; then
  echo "FAIL: check_formula_bindings.rb accepted engine-hosted unversioned migrate formula" >&2
  exit 1
fi
if [ -n "${SET_SHAS_BIN:-}" ]; then
  if (cd "$tmp" && "$SET_SHAS_BIN" Formula/busbar-migrate.rb --check-shas --checksums=engine-with-legacy-mig.sums --expected-version=9.8.7 --release-tag=v9.8.7) > "$tmp/log" 2>&1 ||
      ! grep -Fq 'BASE must reference the approved GitHub release repository' "$tmp/log"; then
    cat "$tmp/log" >&2
    echo "FAIL: set-shas must reject engine-hosted unversioned busbar-migrate.rb structurally" >&2
    exit 1
  fi
fi
cp "$tmp/canonical/busbar-migrate.rb" "$tmp/Formula/busbar-migrate.rb"

# Fail closed: release checksum verification with BusbarMigrate present must require
# standalone BUSBAR_MIGRATE_* vars and never route Migrate through engine checksums.
mkdir -p "$tmp/fake-bin"
cat > "$tmp/fake-bin/set-shas" <<'EOF'
#!/bin/sh
set -eu
printf '%s %s %s %s\n' "$1" "$3" "$4" "$5" >> checksum-calls
case "$1" in
  Formula/busbar.rb|Formula/busbar-lite.rb)
    [ "$3" = '--checksums=engine.sums' ] && [ "$4" = '--expected-version=9.8.7' ] && [ "$5" = '--release-tag=v9.8.7' ] ;;
  Formula/busbar-migrate.rb)
    [ "$3" = '--checksums=migrate.sums' ] && [ "$4" = '--expected-version=9.8.7' ] && [ "$5" = '--release-tag=v9.8.7' ] ;;
  *) exit 1 ;;
esac
EOF
chmod +x "$tmp/fake-bin/set-shas"
: > "$tmp/checksum-calls"
if (
  cd "$tmp"
  PATH="$tmp/fake-bin:$PATH" BUSBAR_SHA256SUMS=engine.sums BUSBAR_EXPECTED_VERSION=9.8.7 BUSBAR_RELEASE_TAG=v9.8.7 \
    sh "$repo/scripts/ci/check_formulae.sh"
) > "$tmp/log" 2>&1 || ! grep -Fq 'BUSBAR_MIGRATE_SHA256SUMS, BUSBAR_MIGRATE_EXPECTED_VERSION, and BUSBAR_MIGRATE_RELEASE_TAG must all be nonempty' "$tmp/log"; then
  cat "$tmp/log" >&2
  echo "FAIL: check_formulae.sh must fail closed when BusbarMigrate is present without BUSBAR_MIGRATE_* vars" >&2
  exit 1
fi
if grep -Fq 'Formula/busbar-migrate.rb' "$tmp/checksum-calls"; then
  echo "FAIL: BusbarMigrate was routed through engine checksum verification" >&2
  cat "$tmp/checksum-calls" >&2
  exit 1
fi

: > "$tmp/checksum-calls"
(
  cd "$tmp"
  PATH="$tmp/fake-bin:$PATH" \
    BUSBAR_SHA256SUMS=engine.sums BUSBAR_EXPECTED_VERSION=9.8.7 BUSBAR_RELEASE_TAG=v9.8.7 \
    BUSBAR_MIGRATE_SHA256SUMS=migrate.sums BUSBAR_MIGRATE_EXPECTED_VERSION=9.8.7 BUSBAR_MIGRATE_RELEASE_TAG=v9.8.7 \
    sh "$repo/scripts/ci/check_formulae.sh"
) > "$tmp/log" 2>&1 || { cat "$tmp/log" >&2; exit 1; }
printf '%s\n' \
  'Formula/busbar.rb --checksums=engine.sums --expected-version=9.8.7 --release-tag=v9.8.7' \
  'Formula/busbar-lite.rb --checksums=engine.sums --expected-version=9.8.7 --release-tag=v9.8.7' \
  'Formula/busbar-migrate.rb --checksums=migrate.sums --expected-version=9.8.7 --release-tag=v9.8.7' | diff - "$tmp/checksum-calls"

echo "canonical macOS+Linux Lite and standalone busbar-migrate rendering OK"
