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
      next unless assoc[0] == :assoc_new && assoc.dig(1, 0) == :@label && assoc.dig(1, 1) == "arch:"

      arch = assoc.dig(2, 1, 1, 1) if assoc.dig(2, 0) == :symbol_literal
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

def verify_scope(statements, version, assets, validated_urls, validated_shas, os = nil, arch = nil)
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
      validated_shas << node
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

      verify_scope(node.dig(2, 2, 1), version, assets, validated_urls, validated_shas,
                   block_os || os, block_arch || arch)
    end
  end
  raise "url is missing a following valid sha256" if pending
end

def declarations(node, name)
  return [] unless node.is_a?(Array)

  matched = case node[0]
            when :command
              node.dig(1, 1) == name
            when :fcall, :vcall
              name != "version" && node.dig(1, 1) == name
            when :command_call, :call
              (node[0] == :command_call || name != "version") && node.dig(3, 1) == name &&
                (name == "sha256" || self_reference?(node[1]))
            when :method_add_arg
              receiver = node[1]
              name == "version" && node.dig(2, 0) == :arg_paren && node.dig(2, 1) &&
                ((receiver[0] == :fcall && receiver.dig(1, 1) == name) ||
                 (receiver[0] == :call && receiver.dig(3, 1) == name && self_reference?(receiver[1])))
            end
  found = matched ? [node] : []
  found.concat(node.flat_map { |child| declarations(child, name) })
end

def self_reference?(node)
  node[0] == :var_ref && node.dig(1, 0) == :@kw && node.dig(1, 1) == "self"
end

def sha256_declarations(tree)
  declarations(tree, "sha256")
end

def verify_version(statements, tap_formula)
  versions = declarations(statements, "version")
  unless versions.all? { |node| statements.any? { |statement| statement.equal?(node) } }
    raise "nested version declaration in the formula class body"
  end
  return if !tap_formula && versions.empty?

  unless versions.size == 1
    raise "expected exactly one version declaration, got #{versions.size}"
  end

  parts = string_parts(command(versions.first, "version"))
  version = parts[0][1] if parts.size == 1 && parts[0][0] == :@tstring_content
  unless version && version.bytesize <= 128 && version.match?(/\A(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\z/)
    raise "expected a stable release version MAJOR.MINOR.PATCH of at most 128 bytes"
  end

  [version, statements.index { |statement| statement.equal?(versions.first) }]
end

def verify_base(statements, version_index, release_repo)
  assignments = statements.each_index.select do |i|
    node = statements[i]
    node[0] == :assign && node.dig(1, 0) == :var_field && node.dig(1, 1, 0) == :@const &&
      node.dig(1, 1, 1) == "BASE"
  end
  base_index = assignments.first
  platform_index = statements.index do |node|
    command(node, "url") || (node[0] == :method_add_block && %w[on_macos on_linux].include?(node.dig(1, 1, 1, 1)))
  end
  unless assignments.size == 1 && version_index < base_index && base_index < (platform_index || statements.size)
    raise "BASE must be assigned directly in the formula class body after version and before the first platform block or url"
  end

  value = statements[base_index][2]
  if value[0] == :call && value.dig(2, 1) == "." && value.dig(3, 1) == "freeze"
    value = value[1]
  end
  parts = string_parts([value])
  prefix, interpolation = parts
  unless parts.size == 2 && prefix[0] == :@tstring_content &&
         prefix[1] == "https://github.com/#{release_repo}/releases/download/v" &&
         interpolation[0] == :string_embexpr && interpolation[1].size == 1 &&
         interpolation.dig(1, 0, 0) == :vcall && interpolation.dig(1, 0, 1, 1) == "version"
    raise "BASE must reference the approved GitHub release URL"
  end
end

def verify_source_archive(statements, tree)
  urls = declarations(tree, "url")
  index = statements.index { |node| node.equal?(urls.first) }
  url = index && string_parts(command(statements[index], "url"))
  following = index && statements.drop(index + 1).find { |node| node != [:void_stmt] }
  sha = string_parts(command(following, "sha256"))
  stable_shas = sha256_declarations(tree)
  unless urls.size == 1 && url && url.size == 1 && url[0][0] == :@tstring_content &&
         stable_shas.size == 1 && stable_shas.first.equal?(following) &&
         sha.size == 1 && sha[0][0] == :@tstring_content && sha[0][1].match?(/\A[0-9a-f]{64}\z/)
    raise "expected one class-level stable url followed by a literal sha256"
  end
  unless url[0][1].match?(%r{\Ahttps://github\.com/GetBusbar/busbar/archive/refs/tags/v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.tar\.gz\z})
    raise "expected the approved GetBusbar/busbar stable source archive URL"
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

path, release_repo = ARGV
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

  version, version_index = verify_version(statements, release_repo)
  # The source formula has a single source tarball and builds on the host.
  if version
    verify_install(statements, binary)
    verify_base(statements, version_index, release_repo)
    assets = []
    validated_urls = []
    validated_shas = []
    verify_scope(statements, version, assets, validated_urls, validated_shas)
    unless declarations(tree, "url").map(&:object_id).sort == validated_urls.map(&:object_id).sort
      raise "unvalidated url declarations outside modeled platform blocks"
    end
    unless sha256_declarations(tree).map(&:object_id).sort == validated_shas.map(&:object_id).sort
      raise "unvalidated sha256 declarations outside modeled url/sha256 pairs"
    end

    expected = %w[aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu]
    expected << "aarch64-unknown-linux-gnu" if binary == "busbar"
    stem = binary == "busbar-admin" ? "#{binary}-v#{version}" : binary
    expected = expected.map { |target| "#{stem}-#{target}.tar.gz" }
    raise "incorrect platform archive set" unless assets.sort == expected.sort
  else
    verify_source_archive(statements, tree)
    verify_source_install(statements)
  end
rescue RuntimeError, SystemCallError => e
  warn "FAIL: #{path}: #{e.message}"
  exit 1
end
