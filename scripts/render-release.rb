# Render into a NEW staging directory. The publisher supplies the SHA256SUMS
# digest from the verified, owner-signed handoff, never from the download.
require "digest"

usage = "usage: ruby scripts/render-release.rb [--migrate-sums FILE --migrate-digest DIGEST] TAG SHA256SUMS APPROVED_DIGEST OUT [PACKAGE ...]"
migrate_manifest = nil
migrate_approved = nil
positional = []
i = 0
while i < ARGV.length
  arg = ARGV[i]
  if arg == "--migrate-sums"
    abort "duplicate --migrate-sums option" unless migrate_manifest.nil?
    i += 1
    abort usage if i >= ARGV.length
    migrate_manifest = ARGV[i]
  elsif arg.start_with?("--migrate-sums=")
    abort "duplicate --migrate-sums option" unless migrate_manifest.nil?
    migrate_manifest = arg.delete_prefix("--migrate-sums=")
  elsif arg == "--migrate-digest"
    abort "duplicate --migrate-digest option" unless migrate_approved.nil?
    i += 1
    abort usage if i >= ARGV.length
    migrate_approved = ARGV[i]
  elsif arg.start_with?("--migrate-digest=")
    abort "duplicate --migrate-digest option" unless migrate_approved.nil?
    migrate_approved = arg.delete_prefix("--migrate-digest=")
  elsif arg == "--"
    positional.concat(ARGV[(i + 1)..])
    break
  elsif arg.start_with?("-")
    abort "unknown option #{arg}\n#{usage}"
  else
    positional << arg
  end
  i += 1
end

abort usage unless positional.size >= 4
abort "--migrate-sums and --migrate-digest must be supplied together" if migrate_manifest.nil? != migrate_approved.nil?

tag, manifest, approved, out, *selected = positional
abort "expected stable vMAJOR.MINOR.PATCH" unless tag.match?(/\Av(?:0|[1-9]\d*)(?:\.(?:0|[1-9]\d*)){2}\z/)
version = tag.delete_prefix("v")
abort "requires Busbar 1.6.0 or later" if (version.split(".").map(&:to_i) <=> [1, 6, 0]).negative?

def parse_sums(path, approved, label)
  sums = File.binread(path)
  abort "unapproved #{label}" unless Digest::SHA256.hexdigest(sums) == approved
  hashes = {}
  sums.each_line(chomp: true) do |line|
    match = /\A([0-9a-f]{64}) [ *]([^\s]+)\z/.match(line) or abort "invalid #{label} entry"
    digest, file = match.captures
    abort "duplicate entry for #{file}" if hashes.key?(file)
    hashes[file] = digest
  end
  hashes
rescue SystemCallError => e
  abort "cannot read #{label}: #{e.message}"
end

hashes = parse_sums(manifest, approved, "SHA256SUMS")
# The platform archives have no version in their names. The SBOM does.
abort "missing SBOM for #{tag}" unless hashes.key?("busbar-#{tag}.cdx.json")

migrate_hashes = nil
if migrate_manifest
  migrate_hashes = parse_sums(migrate_manifest, migrate_approved, "migrate SHA256SUMS")
  abort "missing busbar-migrate SBOM for #{version}" unless migrate_hashes.key?("busbar-migrate-#{version}.cdx.json")
end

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
  migrate_tool = name == "busbar-migrate"
  if migrate_tool && migrate_hashes.nil?
    abort "busbar-migrate requires --migrate-sums and --migrate-digest"
  end
  pkg_hashes = migrate_tool ? migrate_hashes : hashes
  base_project = migrate_tool ? "busbar-migrate" : "busbar"
  source = <<~FORMULA
    class #{klass} < Formula
      desc "#{desc}"
      homepage "https://getbusbar.com"
      version "#{version}"
      license "Apache-2.0"

      BASE = "https://getbusbar.com/download/#{base_project}/v\#{version}".freeze
  FORMULA
  # Canonical 1.6.0+ engine releases publish signed macOS Lite binaries
  # (`busbar-<arch>-apple-darwin-lite`) alongside Linux raw Lite binaries
  # (`busbar-<arch>`). Require all four canonical raw Lite binaries and fail
  # closed if macOS Lite binaries are absent or only legacy archives exist.
  raw_lite = name == "busbar-lite"
  platforms = { "macos" => "apple-darwin", "linux" => "unknown-linux-gnu" }
  platforms.each do |os, target|
    source << "\n  on_#{os} do\n"
    { "arm" => "aarch64", "intel" => "x86_64" }.each do |cpu, arch|
      if raw_lite
        asset = os == "macos" ? "busbar-#{arch}-#{target}-lite" : "busbar-#{arch}"
        url_asset = asset
      elsif migrate_tool
        asset = "busbar-migrate-#{version}-#{arch}-#{target}.tar.gz"
        url_asset = "busbar-migrate-\#{version}-#{arch}-#{target}.tar.gz"
      else
        asset = "#{name}-#{arch}-#{target}.tar.gz"
        url_asset = asset
      end
      digest = pkg_hashes.fetch(asset) { abort "missing #{asset}" }
      abort "duplicate checksum for #{asset}" if used[digest]
      used[digest] = true
      source << "    on_#{cpu} do\n      url \"\#{BASE}/#{url_asset}\"\n      sha256 \"#{digest}\"\n    end\n"
    end
    source << "  end\n"
  end
  banner = raw_lite ? "busbar" : name
  install_body = if raw_lite
                   <<~INSTALL.chomp
                     if OS.mac?
                       bin.install (Hardware::CPU.arm? ? "busbar-aarch64-apple-darwin-lite" : "busbar-x86_64-apple-darwin-lite") => "busbar-lite"
                     else
                       bin.install (Hardware::CPU.arm? ? "busbar-aarch64" : "busbar-x86_64") => "busbar-lite"
                     end
                   INSTALL
                 else
                   %Q{bin.install "#{name}"}
                 end
  indented_install = install_body.lines.map { |line| "    #{line}" }.join
  source << <<-FORMULA

  def install
#{indented_install}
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

begin
  Dir.mkdir(out)
  formulae.each { |name, source| File.write(File.join(out, "#{name}.rb"), source, mode: "wx") }
rescue SystemCallError => e
  abort "cannot write rendered formulae: #{e.message}"
end
