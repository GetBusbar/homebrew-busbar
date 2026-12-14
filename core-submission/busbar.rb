class Busbar < Formula
  desc "Single-binary LLM gateway — one API in front of every model and provider"
  homepage "https://getbusbar.com"
  url "https://github.com/GetBusbar/busbar/archive/refs/tags/v1.5.5.tar.gz"
  sha256 "6499fbc31dc7b6830794655f59e86e119c0a627f4c3e6a56c3e75962eab2c480"
  license "Apache-2.0"
  head "https://github.com/GetBusbar/busbar.git", branch: "main"

  depends_on "rust" => :build

  def install
    # Busbar 1.6+ moves the default distribution (with standard plugins linked)
    # to dist/default; 1.5.x builds directly from crates/busbar.
    crate_path = File.exist?("dist/default/Cargo.toml") ? "dist/default" : "crates/busbar"
    system "cargo", "install", *std_cargo_args(path: crate_path)
    # Ship the default provider catalog alongside Homebrew's etc/busbar directory.
    (etc/"busbar").install "providers.yaml"
  end

  def caveats
    <<~EOS
      The default provider catalog has been installed to:
        #{etc}/busbar/providers.yaml

      Place your config.yaml in #{etc}/busbar/ (Busbar loads providers.yaml
      beside the resolved config file by default), or set `providers_file:`
      in config.yaml to point at #{etc}/busbar/providers.yaml.
      Supply your gateway configuration path via BUSBAR_CONFIG.
    EOS
  end

  test do
    expected = version.head? ? /\Abusbar / : /\Abusbar #{Regexp.escape(version.to_s)}(?=\s|\z)/
    assert_match expected, shell_output("#{bin}/busbar --version")
  end
end
