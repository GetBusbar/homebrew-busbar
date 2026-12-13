require "ripper"

PLATFORMS = {
  "on_macos" => [:macos, nil], "on_linux" => [:linux, nil],
  "on_arm" => [nil, :arm64], "on_intel" => [nil, :x86_64]
}.freeze

def command(node, name)
  return unless node && node[0] == :command && node.dig(1, 1) == name

  node.dig(2, 1)
end

def dependency(node)
  args = command(node, "depends_on")
  return unless args

  args.each do |arg|
    next unless arg[0] == :bare_assoc_hash

    arg[1].each do |assoc|
      next unless assoc.dig(1, 1) == "arch:"

      arch = assoc.dig(2, 1, 1, 1)
      raise "unsupported depends_on arch constraint" unless %w[arm64 x86_64].include?(arch)

      return arch.to_sym
    end
  end
  nil
end

def string_parts(args)
  return [] unless args.size == 1 && args[0][0] == :string_literal

  args[0][1].drop(1)
end

def archive(args)
  url = string_parts(args).map do |part|
    if part[0] == :@tstring_content
      part[1]
    elsif part[0] == :string_embexpr
      expression = part[1]
      name = expression.dig(0, 1, 1)
      raise "unsupported URL interpolation" unless expression.size == 1 && %w[BASE version].include?(name)

      name == "BASE" ? "BASE" : "VERSION"
    else
      raise "unsupported URL expression"
    end
  end.join
  match = /\ABASE\/([A-Za-z0-9_.-]+)\z/.match(url)
  raise "url must name an archive under \#{BASE}" unless match

  match[1]
end

def verify_archive(asset, os, arch)
  tokens = asset.downcase.split(/[._-]/)
  systems = []
  systems << :macos unless (tokens & %w[darwin macos osx]).empty?
  systems << :linux if tokens.include?("linux")
  architectures = []
  architectures << :arm64 unless (tokens & %w[aarch64 arm64]).empty?
  architectures << :x86_64 if tokens.include?("amd64") || asset.match?(/(?:\A|[._-])x86_64(?:[._-]|\z)/i)
  unless os && arch && systems == [os] && architectures == [arch]
    raise "archive #{asset} does not match enclosing platform #{os}/#{arch}"
  end
end

def verify_scope(statements, os = nil, arch = nil)
  statements ||= []
  constraints = ([arch] + statements.map { |node| dependency(node) }).compact.uniq
  raise "conflicting architecture constraints" if constraints.size > 1

  arch = constraints.first
  pending = nil
  count = 0
  statements.each do |node|
    next if node == [:void_stmt]

    args = command(node, "sha256")
    if pending
      parts = args && string_parts(args)
      unless parts && parts.size == 1 && parts[0][0] == :@tstring_content &&
             parts[0][1].match?(/\A[0-9a-f]{64}\z/)
        raise "url is missing a following valid sha256"
      end

      verify_archive(pending, os, arch)
      pending = nil
      count += 1
    elsif args
      raise "sha256 is missing a preceding url"
    elsif (args = command(node, "url"))
      pending = archive(args)
    elsif node[0] == :class
      count += verify_scope(node.dig(3, 1), os, arch)
    elsif node[0] == :method_add_block && node.dig(2, 0) == :do_block
      block_os, block_arch = PLATFORMS.fetch(node.dig(1, 1, 1, 1), [nil, nil])
      if (os && block_os && os != block_os) || (arch && block_arch && arch != block_arch)
        raise "conflicting platform blocks"
      end

      count += verify_scope(node.dig(2, 2, 1), block_os || os, block_arch || arch)
    end
  end
  raise "url is missing a following valid sha256" if pending

  count
end

path, expected = ARGV
begin
  tree = Ripper.sexp(File.read(path))
  raise "could not parse Ruby" unless tree

  count = verify_scope(tree[1])
  raise "unvalidated url declarations" unless count.positive? && count == Integer(expected)
rescue RuntimeError, SystemCallError => e
  warn "FAIL: #{path}: #{e.message}"
  exit 1
end
