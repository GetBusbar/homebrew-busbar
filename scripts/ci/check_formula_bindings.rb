require "ripper"

PLATFORMS = {
  "on_macos" => [:macos, nil], "on_linux" => [:linux, nil],
  "on_arm" => [nil, :arm64], "on_intel" => [nil, :x86_64]
}.freeze

PLATFORM_PREDICATES = {
  "OS.mac?" => [:macos, nil], "OS.linux?" => [:linux, nil],
  "Hardware::CPU.arm?" => [nil, :arm64], "Hardware::CPU.intel?" => [nil, :x86_64]
}.to_h { |expression, platform| [Ripper.sexp(expression).dig(1, 0), platform] }.freeze

def command(node, name)
  return unless node && node[0] == :command && node.dig(1, 1) == name

  node.dig(2, 1)
end

def token_positions(node, positions = [])
  return positions unless node.is_a?(Array)

  if node[0].is_a?(Symbol) && node[0].to_s.start_with?("@") && node[2].is_a?(Array)
    positions << node[2]
  else
    node.each { |child| token_positions(child, positions) }
  end
  positions
end

def verify_single_line_dependency(node, source_lines)
  positions = token_positions(node)
  lines = positions.map(&:first).uniq
  if lines.size != 1
    raise "multiline depends_on declarations are unsupported in prebuilt formulae"
  end

  line, col = positions.first
  line_text = source_lines[line - 1].to_s
  fragment = line_text.byteslice(col, line_text.bytesize - col)
  if fragment.nil? || Ripper.sexp(fragment).nil?
    raise "multiline depends_on declarations are unsupported in prebuilt formulae"
  end
end

def dependency_args(node)
  arguments = case node[0]
              when :method_add_arg then node.dig(2, 1)
              when :command_call then node[4]
              when :command then node[2]
              end
  unless arguments && arguments[0] == :args_add_block && arguments[2] == false &&
         arguments[1].is_a?(Array) && arguments[1].first.is_a?(Array)
    raise "unsupported depends_on arguments"
  end
  arguments[1]
end

def literal_dependency_value?(node)
  return false unless node.is_a?(Array)

  case node[0]
  when :symbol_literal, :@int, :@float then true
  when :string_literal, :dyna_symbol
    node[1].drop(1).all? { |part| part[0] == :@tstring_content && !part[1].include?("\\") }
  when :var_ref
    node.dig(1, 0) == :@kw && %w[true false nil].include?(node.dig(1, 1))
  when :array
    (node[1] || []).all? { |value| literal_dependency_value?(value) }
  else false
  end
end

def dependency(node)
  args = dependency_args(node)

  keys = {}
  requirements = []
  args.each do |arg|
    unless arg.is_a?(Array) && %i[bare_assoc_hash hash].include?(arg[0])
      raise "unsupported depends_on arguments" unless literal_dependency_value?(arg)

      os = case arg[0]
           when :symbol_literal then arg.dig(1, 1, 1)
           when :dyna_symbol
             parts = arg[1].drop(1)
             parts.first[1] if parts.size == 1 && parts.first[0] == :@tstring_content
           end
      requirements << [os.to_sym, nil] if %w[macos linux].include?(os)
      next
    end

    entries = arg[0] == :hash ? arg.dig(1, 1) : arg[1]
    (entries || []).each do |assoc|
      raise "unsupported depends_on arguments" unless assoc[0] == :assoc_new

      key = assoc[1]
      unless key[0] == :@label || literal_dependency_value?(key)
        raise "unsupported depends_on keyword key"
      end
      name = case key[0]
             when :@label then key[1].delete_suffix(":")
             when :symbol_literal then key.dig(1, 1, 1)
             when :dyna_symbol
               parts = key[1].drop(1)
               if parts.size != 1 || parts[0][0] != :@tstring_content || parts[0][1].include?("\\")
                 raise "unsupported depends_on keyword key"
               end

               parts[0][1]
             end
      if name != "arch" && !literal_dependency_value?(assoc[2])
        raise "unsupported depends_on arguments"
      end
      next unless name

      raise "duplicate depends_on keyword #{name}:" if keys.key?(name)

      keys[name] = true
      if %w[macos linux].include?(name)
        raise "unsupported depends_on #{name} constraint"
      end
      if name == "arch"
        arch = assoc.dig(2, 1, 1, 1) if assoc.dig(2, 0) == :symbol_literal
        raise "unsupported depends_on arch constraint" unless %w[arm64 x86_64].include?(arch)
        requirements << [nil, arch.to_sym]
      end
    end
  end
  requirements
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

def verify_archive(asset, os, arch, raw_lite)
  if raw_lite
    if os == :macos
      expected = arch == :arm64 ? "busbar-aarch64-apple-darwin-lite" : "busbar-x86_64-apple-darwin-lite"
      raise "incorrect macOS Lite binary #{asset}" unless asset == expected
    elsif os == :linux
      expected = arch == :arm64 ? "busbar-aarch64" : "busbar-x86_64"
      raise "incorrect Linux Lite binary #{asset}" unless asset == expected
    else
      raise "archive #{asset} does not match enclosing platform #{os}/#{arch}"
    end
    return
  end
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

def platform_scope(node)
  if node[0] == :if && node[3].nil?
    condition = node[1]
    condition = condition.dig(1, 0) while condition[0] == :paren && condition[1].size == 1
    platform = PLATFORM_PREDICATES.find do |predicate, _|
      without_token_positions(predicate) == without_token_positions(condition)
    end
    return [platform.last, node[2]] if platform
  end
  return unless node[0] == :method_add_block && node.dig(1, 0) == :method_add_arg &&
                node.dig(1, 1, 0) == :fcall && node.dig(1, 2) == [] &&
                node.dig(2, 0) == :do_block && node.dig(2, 1).nil?

  platform = PLATFORMS[node.dig(1, 1, 1, 1)]
  [platform, checked_body(node.dig(2, 2), "platform block")] if platform
end

def verify_scope(statements, version, assets, validated_urls, validated_shas, targets, supported, raw_lite)
  pending = nil
  statements.each do |node|
    next if node == [:void_stmt]

    if (child = platform_scope(node))
      raise "url is missing a following valid sha256" if pending

      platform, body = child
      verify_scope(body, version, assets, validated_urls, validated_shas,
                   selected_targets(targets, platform), supported, raw_lite)
      next
    end
    raise "possible exit in formula scope" if may_exit?(node)

    args = command(node, "sha256")
    if pending
      parts = args && string_parts(args)
      unless parts && parts.size == 1 && parts[0][0] == :@tstring_content &&
             parts[0][1].match?(/\A[0-9a-f]{64}\z/)
        raise "url is missing a following valid sha256"
      end

      raise "duplicate archive URL #{pending}" if assets.key?(pending)

      unsupported = (targets - supported).first
      if unsupported
        raise "archive #{pending} applies to unsupported platform #{unsupported.join('/')}"
      end
      raise "archive #{pending} has no active platform target" if targets.empty?

      targets.each { |os, arch| verify_archive(pending, os, arch, raw_lite) }
      assets[pending] = targets
      validated_shas << node
      pending = nil
    elsif args
      raise "sha256 is missing a preceding url"
    elsif (args = command(node, "url"))
      pending = archive(args, version)
      validated_urls << node
    end
  end
  raise "url is missing a following valid sha256" if pending
end

def selected_targets(targets, platform)
  block_os, block_arch = platform
  targets.select { |os, arch| (!block_os || os == block_os) && (!block_arch || arch == block_arch) }
end

def verify_platform_dependencies(statements, dependencies, targets, supported, excluded)
  statements.each do |node|
    Array(dependencies.delete(node.object_id)).each do |requirement|
      blocked = targets - selected_targets(targets, requirement)
      incompatible = (blocked & supported).first
      if incompatible
        raise "depends_on #{requirement.compact.first} does not match enclosing platform target #{incompatible.join('/')}"
      end
      excluded.concat(blocked)
    end

    next unless (child = platform_scope(node))

    platform, body = child
    verify_platform_dependencies(body, dependencies, selected_targets(targets, platform), supported, excluded)
  end
end

def verify_dependency_coverage(dependencies)
  return if dependencies.empty?

  raise "platform dependency must be a standalone declaration in a modeled platform block"
end

def declarations(node, name)
  return [] unless node.is_a?(Array)

  matched = case node[0]
            when :command
              node.dig(1, 1) == name
            when :fcall, :vcall
              (%w[url sha256].include?(name) || (name == "depends_on" && node[0] == :vcall)) && node.dig(1, 1) == name
            when :command_call, :call
              (node[0] == :command_call || %w[url sha256 depends_on].include?(name)) && node.dig(3, 1) == name &&
                (name == "sha256" || self_reference?(node[1]))
            when :method_add_arg
              receiver = node[1]
              %w[version depends_on head mirror].include?(name) && node.dig(2, 0) == :arg_paren &&
                (name == "depends_on" || node.dig(2, 1)) &&
                ((receiver[0] == :fcall && receiver.dig(1, 1) == name) ||
                 (receiver[0] == :call && receiver.dig(3, 1) == name && self_reference?(receiver[1])))
            end
  found = matched ? [node] : []
  children = matched && name == "depends_on" && node[0] == :method_add_arg ? node.drop(2) : node
  found.concat(children.flat_map { |child| declarations(child, name) })
end

# Return the release setter that a reflective send names literally and calls with a value.
# An escaped name is reported as "release" because Ripper does not decode it.
def reflective_setter(node)
  return unless node.is_a?(Array)

  method, args = case node[0]
                 when :command then [node[1], node[2]]
                 when :command_call then [node[3], node[4]]
                 when :method_add_arg
                   [node.dig(1, 0) == :fcall ? node.dig(1, 1) : node.dig(1, 3), node.dig(2, 1)]
                 end
  if method.is_a?(Array) && %w[send __send__ public_send].include?(method[1]) &&
     args.is_a?(Array) && args[0] == :args_add_block
    values = args[1]
    splat = values[0] == :args_add_star
    values = values[1] while values[0] == :args_add_star
    literal = values[0]
    parts = case literal&.first
            when :symbol_literal then [literal.dig(1, 1)]
            when :dyna_symbol, :string_literal
              content = literal[1].drop(1)
              content if content.all? { |part| part[0] == :@tstring_content }
            end
    # A send without further arguments is a getter read.
    if parts && (splat || values.size > 1 || args[2])
      name = parts.map { |part| part[1] }.join
      return "release" if name.include?("\\")
      return name if %w[url sha256 version].include?(name)
    end
  end

  node.each do |child|
    name = reflective_setter(child)
    return name if name
  end
  nil
end

def self_reference?(node)
  node[0] == :var_ref && node.dig(1, 0) == :@kw && node.dig(1, 1) == "self"
end

def sha256_declarations(tree)
  declarations(tree, "sha256")
end

def verify_version(statements, tap_formula, source, source_lines)
  unless method_definitions(statements, "version").empty?
    raise "competing version method definition is not allowed"
  end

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

  unless Ripper.lex(source).each_cons(2).any? { |opening, content|
    opening[1] == :on_tstring_beg && opening[2] == '"' && content[0] == parts[0][2]
  }
    raise 'expected a double-quoted version literal'
  end

  positions = token_positions(versions.first)
  lines = positions.map(&:first).uniq
  line_text = lines.size == 1 ? source_lines[lines.first - 1].to_s : ""
  unless lines.size == 1 &&
         line_text.match?(/\A[ \t]*version[ \t]+"#{Regexp.escape(version)}"[ \t;]*(?:#[^\r\n]*)?\r?\n?\z/)
    raise "expected a standalone single-line version declaration"
  end

  [version, statements.index { |statement| statement.equal?(versions.first) }]
end

def other_base_write?(node, approved_target)
  return false unless node.is_a?(Array)

  # Ripper uses these fields for write targets, including nested multiple assignment
  # and for-loop targets. Constant reads use different node types.
  case node[0]
  when :var_field, :top_const_field, :const_path_field
    return true if !node.equal?(approved_target) && node.last.is_a?(Array) && node.last.first(2) == [:@const, "BASE"]
  when :fcall, :vcall, :command
    return true if %w[const_set remove_const].include?(node.dig(1, 1))
  when :call, :command_call
    return true if %w[const_set remove_const].include?(node.dig(3, 1))
  end

  node.any? { |child| other_base_write?(child, approved_target) }
end

def verify_base(statements, tree, version_index, release_repo, binary)
  assignments = statements.each_index.select do |i|
    node = statements[i]
    node[0] == :assign && node.dig(1, 0) == :var_field && node.dig(1, 1, 0) == :@const &&
      node.dig(1, 1, 1) == "BASE"
  end
  base_index = assignments.first
  platform_index = statements.index do |node|
    command(node, "url") || platform_scope(node)
  end
  unless assignments.size == 1 && version_index < base_index && base_index < (platform_index || statements.size)
    raise "BASE must be assigned directly in the formula class body after version and before the first platform block or url"
  end
  if other_base_write?(tree, statements[base_index][1])
    raise "BASE must have a single assignment without other constant writes to BASE"
  end

  value = statements[base_index][2]
  # A frozen string cannot be mutated in place after this literal is validated.
  unless value[0] == :call && value.dig(2, 1) == "." && value.dig(3, 1) == "freeze"
    raise "BASE must be frozen"
  end
  parts = string_parts([value[1]])
  prefix, interpolation = parts
  allowed_prefixes = if binary == "busbar-migrate"
                       ["https://getbusbar.com/download/busbar-migrate/v"]
                     else
                       prefixes = ["https://github.com/#{release_repo}/releases/download/v"]
                       prefixes << "https://getbusbar.com/download/busbar/v" if release_repo == "GetBusbar/busbar"
                       prefixes
                     end
  unless parts.size == 2 && prefix[0] == :@tstring_content &&
         allowed_prefixes.include?(prefix[1]) &&
         interpolation[0] == :string_embexpr && interpolation[1].size == 1 &&
         interpolation.dig(1, 0, 0) == :vcall && interpolation.dig(1, 0, 1, 1) == "version"
    raise "BASE must reference the approved release URL"
  end
  prefix[1]
end

def verify_source_archive(statements, tree, version)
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
  archive = url[0][1].match(%r{\Ahttps://github\.com/GetBusbar/busbar/archive/refs/tags/v(?<version>(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))\.tar\.gz\z})
  unless archive
    raise "expected the approved GetBusbar/busbar stable source archive URL"
  end
  archive_version = archive[:version]
  if version && version != archive_version
    raise "explicit version #{version} does not match source archive version #{archive_version}"
  end
end

def may_exit?(node)
  return false unless node.is_a?(Array)

  case node[0]
  when :return, :return0, :next, :break, :redo, :retry
    return true
  when :def, :defs, :lambda
    # These bodies are deferred.
    return false
  end

  name = case node[0]
         when :fcall, :vcall, :command
           node.dig(1, 1)
         when :call, :command_call
           receiver = node[1]
           if self_reference?(receiver) ||
              (%i[var_ref top_const_ref].include?(receiver[0]) && receiver.dig(1, 0) == :@const &&
               %w[Kernel Process].include?(receiver.dig(1, 1)))
             node.dig(3, 1)
           end
         end
  %w[raise fail exit exit! abort throw odie].include?(name) || node.any? { |child| may_exit?(child) }
end

def reachable_statement?(body, requirement)
  found = false
  body.each_with_index do |node, index|
    if may_exit?(node)
      position = found ? "after" : "before"
      raise "possible exit #{position} #{requirement}"
    end
    found ||= yield(node, index)
  end
  found
end

def method_definitions(node, name)
  return [] unless node.is_a?(Array)

  matched = (node[0] == :def && node.dig(1, 1) == name) ||
            (node[0] == :defs && node.dig(3, 1) == name)
  found = matched ? [node] : []
  found.concat(node.flat_map { |child| method_definitions(child, name) })
end

def install_body(statements)
  methods = statements.select { |node| node[0] == :def && node.dig(1, 1) == "install" }
  all_installs = method_definitions(statements, "install")
  return [] if all_installs.empty?

  unless all_installs.size == 1 && methods.size == 1 && all_installs.first.equal?(methods.first)
    raise "expected a single class-level def install"
  end

  params = methods.first[2]
  params = params[1] if params[0] == :paren
  _, required, _, _, post, keywords = params
  if required || post || Array(keywords).any? { |_, default| default == false }
    raise "def install must accept a zero-argument call"
  end

  checked_body(methods.first[3], "def install")
end

def checked_body(body, label)
  if body[2] || body[3] || body[4]
    raise "#{label} must not use rescue, else, or ensure clauses"
  end

  body[1]
end

def verify_install(statements, binary, raw_lite)
  if raw_lite
    install = <<~RUBY
      if OS.mac?
        bin.install (Hardware::CPU.arm? ? "busbar-aarch64-apple-darwin-lite" : "busbar-x86_64-apple-darwin-lite") => "busbar-lite"
      else
        bin.install (Hardware::CPU.arm? ? "busbar-aarch64" : "busbar-x86_64") => "busbar-lite"
      end
    RUBY
    unless without_token_positions(install_body(statements)) == without_token_positions(Ripper.sexp(install)[1])
      raise "expected platform-specific busbar-lite install"
    end

    return
  end
  valid = reachable_statement?(install_body(statements), "bin.install") do |node|
    next false unless node.is_a?(Array) && node[0] == :command_call && node.dig(1, 0) == :vcall &&
                      node.dig(1, 1, 1) == "bin" && node.dig(2, 1) == "." &&
                      node.dig(3, 1) == "install" && node.dig(4, 2) == false

    parts = string_parts(node.dig(4, 1))
    parts.size == 1 && parts[0][0] == :@tstring_content && parts[0][1] == binary
  end
  raise "def install must call bin.install \"#{binary}\"" unless valid
end

def verify_source_install(statements)
  body = install_body(statements)
  cargo_index = nil
  valid = reachable_statement?(body, 'system "cargo", "install"') do |node, index|
    args = command(node, "system")
    next false unless args.is_a?(Array) && node.dig(2, 2) == false &&
                      args[0] == :args_add_star && args.size == 3 &&
                      args[1].is_a?(Array) && args[1].size == 2

    first = string_parts([args[1][0]])
    second = string_parts([args[1][1]])
    splat = args[2]
    next false unless first.size == 1 && first[0][0] == :@tstring_content && first[0][1] == "cargo" &&
                      second.size == 1 && second[0][0] == :@tstring_content && second[0][1] == "install" &&
                      splat.is_a?(Array) && splat[0] == :method_add_arg &&
                      splat.dig(1, 0) == :fcall && splat.dig(1, 1, 1) == "std_cargo_args"

    previous = body[index - 1] if index.positive?
    unless selected_crate_path?(splat, previous)
      raise "std_cargo_args must use the crate path selected from dist/default and crates/busbar"
    end
    cargo_index = index
    true
  end
  raise "def install must call system \"cargo\", \"install\", *std_cargo_args(...)" unless valid

  catalog = '(etc/"busbar").install "providers.yaml"'
  expected = without_token_positions(Ripper.sexp(catalog).dig(1, 0))
  valid = reachable_statement?(body.drop(cargo_index + 1), "provider catalog install") do |node|
    without_token_positions(node) == expected
  end
  raise "def install must call #{catalog}" unless valid
end

def selected_crate_path?(args, assignment)
  return false unless assignment&.first == :assign && assignment.dig(1, 0) == :var_field &&
                      assignment.dig(1, 1, 0) == :@ident

  selection = 'File.exist?("dist/default/Cargo.toml") ? "dist/default" : "crates/busbar"'
  variable = assignment.dig(1, 1, 1)
  expected_assignment, expected_args = Ripper.sexp("#{variable} = #{selection}; std_cargo_args(path: #{variable})")[1]
  without_token_positions(assignment) == without_token_positions(expected_assignment) &&
    without_token_positions(args) == without_token_positions(expected_args)
end

def calls_version_head?(node)
  return false unless node.is_a?(Array)

  if node[0] == :call && node.dig(1, 0) == :vcall &&
     node.dig(1, 1, 1) == "version" && node[2].is_a?(Array) &&
     node[2][1] == "." && node.dig(3, 1) == "head?"
    return true
  end

  node.any? { |child| calls_version_head?(child) }
end

def without_token_positions(node)
  return node unless node.is_a?(Array)
  return node.first(2) if node.first.is_a?(Symbol) && node.first.to_s.start_with?("@")

  node.map { |child| without_token_positions(child) }
end

def source_test_matcher?(matcher, previous)
  if matcher[0] == :var_ref && matcher.dig(1, 0) == :@ident &&
     previous&.first == :assign && previous.dig(1, 0) == :var_field &&
     previous.dig(1, 1, 0) == :@ident && previous.dig(1, 1, 1) == matcher.dig(1, 1)
    matcher = previous[2]
  end

  pattern = %q{version.head? ? /\Abusbar / : /\Abusbar #{Regexp.escape(version.to_s)}(?=\s|\z)/}
  without_token_positions(matcher) == without_token_positions(Ripper.sexp(pattern).dig(1, 0))
end

def test_blocks(statements)
  unless method_definitions(statements, "test").empty?
    raise "competing test method definition is not allowed"
  end

  statements.select do |node|
    next false unless node[0] == :method_add_block

    call = node[1]
    if call[0] == :method_add_arg
      args = call[2]
      call = call[1]
    end
    is_test = case call[0]
              when :fcall, :command
                call.dig(1, 1) == "test"
              when :call, :command_call
                self_reference?(call[1]) && call.dig(3, 1) == "test"
              end
    next false unless is_test

    if %i[command command_call].include?(call[0]) || ![nil, [], [:arg_paren, nil]].include?(args)
      raise "test declaration must take zero arguments"
    end
    true
  end
end

def test_body(test)
  body = test.dig(2, 2)
  test.dig(2, 0) == :do_block ? checked_body(body, "test block") : body
end

def version_shell_output(binary)
  # Parsing this source requires a string_embexpr for bin and a literal suffix.
  %q{shell_output("#{bin}/%s --version")} % binary
end

def verify_prebuilt_test(statements, binary)
  tests = test_blocks(statements)
  raise "expected exactly one class-level test block" unless tests.length == 1

  banner = binary == "busbar-lite" ? "busbar" : binary
  assertion = %q{assert_match(/\A%s #{Regexp.escape(version.to_s)}(?=\s|\z)/, %s)}
  expected = without_token_positions(Ripper.sexp(assertion % [banner, version_shell_output(binary)]).dig(1, 0))
  valid = reachable_statement?(test_body(tests.first), "version assert_match") do |node|
    without_token_positions(node) == expected
  end
  raise "test block must assert the installed #{binary} version" unless valid
end

def verify_source_test(statements)
  tests = test_blocks(statements)
  raise "expected exactly one class-level test block" unless tests.length == 1
  test = tests.first
  raise "source formula test block must call version.head?" unless calls_version_head?(test.dig(2, 2))

  body = test_body(test)
  expected_output = without_token_positions(Ripper.sexp(version_shell_output("busbar")).dig(1, 0))
  valid = reachable_statement?(body, "version assert_match") do |node, index|
    args = command(node, "assert_match")
    next false unless args.is_a?(Array) && args.size == 2
    previous = body[index - 1] if index.positive?
    next false unless source_test_matcher?(args[0], previous)

    without_token_positions(args[1]) == expected_output
  end
  raise 'source formula test block must assert_match against shell_output("#{bin}/busbar --version") with an anchored version regex' unless valid
end

def verify_source_head(statements, tree)
  declaration = 'head "https://github.com/GetBusbar/busbar.git", branch: "main"'
  expected_args = Ripper.sexp(declaration).dig(1, 0, 2)
  heads = declarations(tree, "head")
  head = heads.first
  args = case head&.first
         when :command then head[2]
         when :command_call then head[4]
         when :method_add_arg then head.dig(2, 1)
         end
  unless heads.length == 1 && statements.any? { |node| node.equal?(head) } &&
         without_token_positions(args) == without_token_positions(expected_args)
    raise "expected one class-level #{declaration}"
  end
end

def verify_source_build_dependency(statements)
  declaration = 'depends_on "rust" => :build'
  expected = Ripper.sexp(declaration).dig(1, 0, 2, 1, 0, 1)
  direct = declarations(statements, "depends_on").any? do |node|
    next false unless statements.any? { |statement| statement.equal?(node) }

    args = dependency_args(node)
    next false unless args.is_a?(Array) && args.size == 1

    entries = case args.first&.first
              when :bare_assoc_hash then args.first[1]
              when :hash then args.first.dig(1, 1)
              end
    without_token_positions(entries) == without_token_positions(expected)
  end
  raise "expected class-level #{declaration}" unless direct
end

path, release_repo = ARGV
begin
  source = File.read(path, encoding: "UTF-8")
  tree = Ripper.sexp(source)
  raise "could not parse Ruby" unless tree

  top_level = tree[1].reject { |node| node == [:void_stmt] }
  formulae = top_level.select { |node| node[0] == :class && node.dig(2, 1, 1) == "Formula" }
  raise "expected exactly one formula class" unless formulae.size == 1 && top_level.size == 1

  statements = checked_body(formulae.first[3], "formula class body")
  binary = File.basename(path, ".rb")
  expected_class = binary.capitalize.gsub(/[-_.\s]([a-zA-Z0-9])/) { Regexp.last_match(1).upcase }
  expected_class = expected_class.tr("+", "x").sub(/(.)@(\d)/, '\1AT\2')
  unless formulae.first[1][0] == :const_ref && formulae.first.dig(1, 1, 1) == expected_class
    raise "expected 'class #{expected_class} < Formula' for #{File.basename(path)}"
  end

  reflective = reflective_setter(tree)
  raise "reflective #{reflective} declarations are unsupported" if reflective
  raise "mirror declarations are unsupported" unless declarations(tree, "mirror").empty?
  if release_repo && !declarations(tree, "head").empty?
    raise "head declarations are unsupported in prebuilt formulae"
  end

  targets = [[:macos, :arm64], [:macos, :x86_64], [:linux, :x86_64], [:linux, :arm64]]
  supported = release_repo && binary == "busbar-admin" ? targets.first(3) : targets
  dependencies = {}
  source_lines = source.lines
  declarations(tree, "depends_on").each do |node|
    requirements = dependency(node)
    verify_single_line_dependency(node, source_lines) if release_repo
    dependencies[node.object_id] = requirements if requirements && !requirements.empty?
  end
  version, version_index = verify_version(statements, release_repo, source, source_lines)
  raw_lite = !release_repo.nil? && binary == "busbar-lite"
  if release_repo && %w[busbar-lite busbar-migrate].include?(binary) &&
     (version.split(".").map(&:to_i) <=> [1, 6, 0]).negative?
    raise "companions require Busbar 1.6.0 or later"
  end
  excluded = []
  verify_platform_dependencies(statements, dependencies, targets, supported, excluded)
  verify_dependency_coverage(dependencies)
  # The source formula has a single source tarball and builds on the host.
  if release_repo
    verify_install(statements, binary, raw_lite)
    verify_prebuilt_test(statements, binary)
    verify_base(statements, tree, version_index, release_repo, binary)
    assets = {}
    validated_urls = []
    validated_shas = []
    verify_scope(statements, version, assets, validated_urls, validated_shas, targets - excluded, supported, raw_lite)
    unless declarations(tree, "url").map(&:object_id).sort == validated_urls.map(&:object_id).sort
      raise "unvalidated url declarations outside modeled platform blocks"
    end
    unless sha256_declarations(tree).map(&:object_id).sort == validated_shas.map(&:object_id).sort
      raise "unvalidated sha256 declarations outside modeled url/sha256 pairs"
    end

    expected = if raw_lite
                 %w[busbar-aarch64-apple-darwin-lite busbar-x86_64-apple-darwin-lite busbar-aarch64 busbar-x86_64]
               else
                 arch_targets = %w[aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu]
                 arch_targets << "aarch64-unknown-linux-gnu" unless binary == "busbar-admin"
                 stem = case binary
                        when "busbar-admin" then "#{binary}-v#{version}"
                        when "busbar-migrate" then "#{binary}-#{version}"
                        else binary
                        end
                 arch_targets.map { |target| "#{stem}-#{target}.tar.gz" }
               end
    raise "incorrect platform archive set" unless assets.keys.sort == expected.sort && assets.values.flatten(1).sort == supported.sort
    puts version
  else
    verify_source_archive(statements, tree, version)
    verify_source_head(statements, tree)
    verify_source_build_dependency(statements)
    verify_source_install(statements)
    verify_source_test(statements)
    statements.each do |node|
      raise "possible exit in formula scope" if may_exit?(node)
    end
  end
rescue StandardError => e
  warn "FAIL: #{path}: #{e.message}"
  exit 1
end
