# busbar-admin — the human-facing CLI for the Busbar gateway's admin API.
# Installs the prebuilt release binary from GitHub Releases.
# Version + checksums are updated by hand with tools/ci-checks (cargo run --manifest-path tools/ci-checks/Cargo.toml -- --help).
class BusbarAdmin < Formula
  desc "CLI for the Busbar gateway admin API (info, keys, hooks, config)"
  homepage "https://getbusbar.com/docs/sdks/#busbar-admin-cli"
  version "0.2.4"
  license "Apache-2.0"

  BASE = "https://github.com/GetBusbar/busbar-cli-admin/releases/download/v#{version}".freeze

  on_macos do
    on_arm do
      url "#{BASE}/busbar-admin-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "f317563423b02131ddeeccd3cfec5ad6b9d980ae87851dc1d42ffe034da816a5"
    end
    on_intel do
      url "#{BASE}/busbar-admin-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "d2809dbfd87324913c42956232fa664c3a87d3bb527afba7e837c2645ede2015"
    end
  end

  on_linux do
    depends_on arch: :x86_64 # no Linux arm64 build is published
    url "#{BASE}/busbar-admin-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
    sha256 "75d56273c004b052f68f8e21b52fa265a859316acc56d2a2b486c355df7e0941"
  end

  def install
    bin.install "busbar-admin"
  end

  test do
    assert_match(/\bbusbar-admin #{Regexp.escape(version.to_s)}(?=\s|\z)/, shell_output("#{bin}/busbar-admin --version"))
  end
end
