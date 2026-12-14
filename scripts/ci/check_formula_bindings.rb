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
  return [] unless args.is_a?(Array) && args.size == 1 && args[0].is_a?(Array) &&
                   args[0][0] == :string_literal

  args[0][1].drop(1)
end

def archive(args, version)
  url = string_parts(args).map do |part|
    if part[0] == :@tstring_content
      part[1]
    elsif part[0] == :string_embexpr
      expression = part[1]
      name = expression.dig(0, 1, 1)
      raise "unsupported URL interpolation" unless expression.size == 1 && %w[BASE version].include?(name)

      name == "BASE" ? "BASE" : version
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

def verify_scope(statements, version, assets, validated_urls, os = nil, arch = nil)
  constraints = ([arch] + statements.map { |node| dependency(node) }).compact.uniq
  raise "conflicting architecture constraints" if constraints.size > 1

  arch = constraints.first
  pending = nil
  statements.each do |node|
    next if node == [:void_stmt]

    args = command(node, "sha256")
    if pending
      parts = args && string_parts(args)
      unless parts && parts.size == 1 && parts[0][0] == :@tstring_content &&
             parts[0][1].match?(/\A[0-9a-f]{64}\z/)
        raise "url is missing a following valid sha256"
      end

      raise "duplicate archive URL #{pending}" if assets.include?(pending)

      verify_archive(pending, os, arch)
      assets << pending
      pending = nil
    elsif args
      raise "sha256 is missing a preceding url"
    elsif (args = command(node, "url"))
      pending = archive(args, version)
      validated_urls << node
    elsif node[0] == :method_add_block && node.dig(1, 0) == :method_add_arg &&
          node.dig(1, 1, 0) == :fcall && node.dig(1, 2) == [] &&
          node.dig(2, 0) == :do_block && node.dig(2, 1).nil?
      platform = PLATFORMS[node.dig(1, 1, 1, 1)]
      next unless platform

      block_os, block_arch = platform
      if (os && block_os && os != block_os) || (arch && block_arch && arch != block_arch)
        raise "conflicting platform blocks"
      end

      verify_scope(node.dig(2, 2, 1), version, assets, validated_urls, block_os || os, block_arch || arch)
    end
  end
  raise "url is missing a following valid sha256" if pending
end

def url_declarations(node)
  return [] unless node.is_a?(Array)

  case node[0]
  when :command, :fcall, :vcall
    return [node] if node.dig(1, 1) == "url"
  when :command_call, :call
    return [node] if node.dig(1, 1, 1) == "self" && node.dig(3, 1) == "url"
  end
  node.flat_map { |child| url_declarations(child) }
end

def verify_version(statements, version)
  declarations = statements.select do |node|
    case node[0]
    when :command, :vcall then node.dig(1, 1) == "version"
    when :method_add_arg then node.dig(1, 0) == :fcall && node.dig(1, 1, 1) == "version"
    end
  end
  parts = declarations.size == 1 ? string_parts(command(declarations.first, "version")) : []
  unless parts.size == 1 && parts[0][0] == :@tstring_content && parts[0][1] == version
    raise "expected one literal release version in the formula class body"
  end
end

def verify_install(statements, binary)
  methods = statements.select { |node| node[0] == :def && node.dig(1, 1) == "install" }
  body = methods.size == 1 ? methods.first.dig(3, 1) : []
  calls = body.flat_map do |node|
    if node.is_a?(Array) && node[0] == :method_add_block &&
       command(node[1], "cd") && node.dig(2, 0) == :do_block
      node.dig(2, 2, 1)
    else
      [node]
    end
  end
  valid = calls.any? do |node|
    next false unless node.is_a?(Array) && node[0] == :command_call && node.dig(1, 0) == :vcall &&
                      node.dig(1, 1, 1) == "bin" && node.dig(2, 1) == "." &&
                      node.dig(3, 1) == "install"

    parts = string_parts(node.dig(4, 1))
    parts.size == 1 && parts[0][0] == :@tstring_content && parts[0][1] == binary
  end
  raise "def install must call bin.install \"#{binary}\"" unless valid
end

def verify_source_install(statements)
  methods = statements.select { |node| node[0] == :def && node.dig(1, 1) == "install" }
  body = methods.size == 1 ? methods.first.dig(3, 1) : []
  valid = body.any? do |node|
    args = command(node, "system")
    next false unless args.is_a?(Array) && args[0] == :args_add_star &&
                      args[1].is_a?(Array) && args[1].size == 2

    first = string_parts([args[1][0]])
    second = string_parts([args[1][1]])
    splat = args[2]
    first.size == 1 && first[0][0] == :@tstring_content && first[0][1] == "cargo" &&
      second.size == 1 && second[0][0] == :@tstring_content && second[0][1] == "install" &&
      splat.is_a?(Array) && splat[0] == :method_add_arg &&
      splat.dig(1, 0) == :fcall && splat.dig(1, 1, 1) == "std_cargo_args"
  end
  raise "def install must call system \"cargo\", \"install\", *std_cargo_args(...)" unless valid
end

path, version = ARGV
begin
  tree = Ripper.sexp(File.read(path))
  raise "could not parse Ruby" unless tree

  formulae = tree[1].select { |node| node[0] == :class && node.dig(2, 1, 1) == "Formula" }
  raise "expected exactly one formula class" unless formulae.size == 1

  statements = formulae.first.dig(3, 1)
  binary = File.basename(path, ".rb")
  expected_class = binary.capitalize.gsub(/[-_.\s]([a-zA-Z0-9])/) { Regexp.last_match(1).upcase }
  expected_class = expected_class.tr("+", "x").sub(/(.)@(\d)/, '\1AT\2')
  unless formulae.first[1][0] == :const_ref && formulae.first.dig(1, 1, 1) == expected_class
    raise "expected 'class #{expected_class} < Formula' for #{File.basename(path)}"
  end

  # The source formula has a single source tarball and builds on the host.
  if version
    verify_install(statements, binary)
    verify_version(statements, version)
    assets = []
    validated_urls = []
    verify_scope(statements, version, assets, validated_urls)
    unless url_declarations(tree).map(&:object_id).sort == validated_urls.map(&:object_id).sort
      raise "unvalidated url declarations outside modeled platform blocks"
    end

    expected = %w[aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu]
    expected << "aarch64-unknown-linux-gnu" if binary == "busbar"
    stem = binary == "busbar-admin" ? "#{binary}-v#{version}" : binary
    expected = expected.map { |target| "#{stem}-#{target}.tar.gz" }
    raise "incorrect platform archive set" unless assets.sort == expected.sort
  else
    verify_source_install(statements)
  end
rescue RuntimeError, SystemCallError => e
  warn "FAIL: #{path}: #{e.message}"
  exit 1
end
