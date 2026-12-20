# Render into a NEW staging directory. The publisher supplies the SHA256SUMS
# digest from the verified, owner-signed handoff, never from the download.
require "digest"

tag, manifest, approved, out, *selected = ARGV
abort "usage: ruby scripts/render-release.rb TAG SHA256SUMS APPROVED_DIGEST OUT [PACKAGE ...]" unless ARGV.size >= 4
abort "expected stable vMAJOR.MINOR.PATCH" unless tag.match?(/\Av(?:0|[1-9]\d*)(?:\.(?:0|[1-9]\d*)){2}\z/)
version = tag.delete_prefix("v")
abort "requires Busbar 1.6.0 or later" if (version.split(".").map(&:to_i) <=> [1, 6, 0]).negative?
sums = File.binread(manifest)
abort "unapproved SHA256SUMS" unless Digest::SHA256.hexdigest(sums) == approved
hashes = {}
sums.each_line(chomp: true) do |line|
  match = /\A([0-9a-f]{64}) [ *]([^\s]+)\z/.match(line) or abort "invalid SHA256SUMS entry"
  digest, file = match.captures
  abort "duplicate entry for #{file}" if hashes.key?(file)
  hashes[file] = digest
end
# The platform archives have no version in their names. The SBOM does.
abort "missing SBOM for #{tag}" unless hashes.key?("busbar-#{tag}.cdx.json")

packages = {
  "busbar" => "All-in-one LLM gateway with bundled plugins",
  "busbar-lite" => "Minimal LLM gateway engine for signed drop-in plugins",
  "busbar-migrate" => "Standalone Busbar 1.5.5 to 1.6.0 configuration migration tool"
}
used = {}
selected = packages.keys if selected.empty?
formulae = selected.map do |name|
  desc = packages.fetch(name) { abort "unknown package #{name}" }
  klass = name.split("-").map(&:capitalize).join
  source = <<~FORMULA
    class #{klass} < Formula
      desc "#{desc}"
      homepage "https://getbusbar.com"
      version "#{version}"
      license "Apache-2.0"

      BASE = "https://getbusbar.com/download/busbar/v\#{version}".freeze
  FORMULA
  # The current engine handoff publishes the two Linux Lite executables
  # directly. A partial new archive set must never fall back to raw files.
  raw = name == "busbar-lite" && hashes.keys.none? { |file| file.start_with?("busbar-lite-") && file.end_with?(".tar.gz") }
  platforms = { "macos" => "apple-darwin", "linux" => "unknown-linux-gnu" }
  if raw
    source << "\n  depends_on :linux\n"
    platforms.delete("macos")
  end
  platforms.each do |os, target|
    source << "\n  on_#{os} do\n"
    { "arm" => "aarch64", "intel" => "x86_64" }.each do |cpu, arch|
      asset = raw ? "busbar-#{arch}" : "#{name}-#{arch}-#{target}.tar.gz"
      digest = hashes.fetch(asset) { abort "missing #{asset}" }
      abort "duplicate checksum for #{asset}" if used[digest]
      used[digest] = true
      source << "    on_#{cpu} do\n      url \"\#{BASE}/#{asset}\"\n      sha256 \"#{digest}\"\n    end\n"
    end
    source << "  end\n"
  end
  banner = name == "busbar-lite" ? "busbar" : name
  install = raw ? 'bin.install (Hardware::CPU.arm? ? "busbar-aarch64" : "busbar-x86_64") => "busbar-lite"' : %Q{bin.install "#{name}"}
  source << <<-FORMULA

  def install
    #{install}
  end

  test do
    assert_match(/\\A#{banner} \#{Regexp.escape(version.to_s)}(?=\\s|\\z)/, shell_output("\#{bin}/#{name} --version"))
  FORMULA
  if name == "busbar-lite"
    source << '    assert_match(/^distribution: .* linked=0(?:\s|$)/, shell_output("#{bin}/busbar-lite --version"))' << "\n"
  elsif name == "busbar"
    source << '    assert_match(/^distribution: busbar-default linked=[1-9]\d*\b/, shell_output("#{bin}/busbar --version"))' << "\n"
  end
  source << "  end\nend\n"
  [name, source]
end

Dir.mkdir(out)
formulae.each { |name, source| File.write(File.join(out, "#{name}.rb"), source, mode: "wx") }
