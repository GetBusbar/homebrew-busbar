#!/bin/sh
# Check policy keys in the block mappings and flow collections used by GitLab CI.
set -eu
if [ "$#" -gt 1 ] || [ -z "${1-.gitlab-ci.yml}" ]; then
    echo "usage: $0 [ci-file]" >&2
    exit 2
fi
file=${1-.gitlab-ci.yml}
awk -v file="$file" -v bom="$(printf '\357\273\277')" \
    -v nel="$(printf '\302\205')" -v ls="$(printf '\342\200\250')" -v ps="$(printf '\342\200\251')" '
function trim(s) {
    sub(/^[[:space:]]+/, "", s)
    sub(/[[:space:]]+$/, "", s)
    return s
}
function fail(message) {
    print file ":" FNR ": " message
    failed = 1
}
function timeout(value, indent,    first,hours) {
    if (reject_multiline_quote(value)) return
    first = substr(value,1,1)
    if (indent >= 0 && first != sq && first != dq) timeout_scalar_indent = indent
    value = scalar(value)
    hours = value
    sub(/[[:space:]]*(hours?|h)$/, "", hours)
    if (value !~ /^[0-9]+[[:space:]]*(hours?|h)$/ || hours + 0 < 3)
        fail("timeout must be written in hours and be at least 3h")
}
function tag(value) {
    if (index(value, "$"))
        fail("unsupported variable in runner tag: " value)
    if (value ~ /-protected$/)
        fail("retired protected runner class: " value)
}
# Read one quoted token, honoring YAML single-quote doubling and double-quote escapes.
function quoted(s,    q,i,c,nextc,n,j,digits,num) {
    q = substr(s, 1, 1)
    token = ""
    for (i = 2; i <= length(s); i++) {
        c = substr(s, i, 1)
        nextc = substr(s, i+1, 1)
        if (c == q) {
            if (q != sq || nextc != sq) return i
            i++
        } else if (q == dq && c == "\\") {
            i++
            c = nextc
            n = c == "x" ? 2 : c == "u" ? 4 : c == "U" ? 8 : 0
            if (n) {
                digits = tolower(substr(s,i+1,n))
                if (length(digits) != n || digits ~ /[^0-9a-f]/) return 0
                num = 0
                for (j = 1; j <= n; j++)
                    num = num * 16 + index("0123456789abcdef",substr(digits,j,1))-1
                c = num > 0 && num < 128 ? sprintf("%c",num) : "?"
                i += n
            } else if (c != dq && c != "\\" && c != "/") {
                c = "?"
            }
        }
        token = token c
    }
    return 0
}
function scalar(s,    n) {
    s = trim(s)
    if (substr(s,1,1) == sq || substr(s,1,1) == dq) {
        n = quoted(s)
        if (n && n == length(s)) return token
    }
    return s
}
# Strip comments while preserving quoted hashes.
function uncomment(s,    i,c,n) {
    for (i = 1; i <= length(s); i++) {
        c = substr(s,i,1)
        if ((c == sq || c == dq) && (i == 1 || substr(s,i-1,1) ~ /[[:space:][:punct:]]/)) {
            n = quoted(substr(s,i))
            if (n) i += n-1
        } else if (c == "#" && (i == 1 || substr(s,i-1,1) ~ /[[:space:]]/)) {
            return substr(s,1,i-1)
        }
    }
    return s
}
# Remove node properties before interpreting the underlying key or value.
function properties(s,    n) {
    tagged = 0
    while (s ~ /^[!&]/) {
        if (s ~ /^!</ && (n = index(s, ">"))) {
            tagged = 1
            s = trim(substr(s,n+1))
        } else {
            if (s ~ /^!/) tagged = 1
            sub(/^[!&][^[:space:]]*/, "", s)
            s = trim(s)
        }
    }
    return s
}
function tag_item(s,    value) {
    s = properties(trim(s))
    if (tagged) fail("explicit YAML tags are not allowed on runner tags")
    else if (s ~ /^[*>|]/ || s == "") fail("expected a literal runner tag")
    else if (!reject_multiline_quote(s)) {
        value = scalar(s)
        if (substr(value,1,1) == sq || substr(value,1,1) == dq)
            fail("expected a complete quoted runner tag")
        else tag(value)
    }
}
# Find a flow delimiter outside quotes and shell variable interpolations.
function delimiter(s, choices,    i,c,n) {
    for (i = 1; i <= length(s); i++) {
        c = substr(s,i,1)
        if (c == sq || c == dq) {
            n = quoted(substr(s,i))
            if (n) i += n-1
        } else if (substr(s,i,2) == "${") {
            n = index(substr(s,i+2), "}")
            if (n) i += n+1
        } else if (substr(s,i,2) == "!<") {
            n = index(substr(s,i+2), ">")
            if (n) i += n+1
        } else if (index(choices,c)) return i
    }
    return 0
}
# Find the key/value separator: the first unquoted ":" followed by whitespace,
# end of line, or a flow collection. A ":" inside a plain key such as
# build:linux belongs to the key. In flow context a quoted key may be followed
# directly by ":".
function separator(s, in_flow,    first,off,n,c) {
    first = substr(s,1,1)
    off = 0
    while ((n = delimiter(substr(s,off+1), ":"))) {
        off += n
        if (in_flow && (first == sq || first == dq) && off == quoted(s) + 1) return off
        c = substr(s,off+1,1)
        if (c == "" || c ~ /^([[:space:]]|\[|\{)$/) return off
    }
    return 0
}
function explicit_mapping(s) {
    if (s !~ /^[?:]([[:space:]]|$)/) return 0
    fail("explicit YAML mapping syntax is not allowed")
    return 1
}
# Carry timeout policy context only through direct job/default/inherit mappings.
function block_parent(indent) {
    while (block_depth && block_key_indent[block_depth] >= indent) block_depth--
    return block_role[block_depth]
}
function mapping(s, indent, in_flow, in_variables, parent,    n,key,value,key_tagged,policy,role) {
    s = properties(s)
    if (explicit_mapping(s)) return
    key_tagged = tagged
    n = separator(s, in_flow)
    if (!n) {
        if (parent == "root" && !in_flow && delimiter(s, ":"))
            fail("unparseable top-level mapping: " s)
        return
    }
    # The raw first character keeps a quoted key such as "*x" legal.
    if (substr(s,1,1) == "*") {
        fail("YAML aliases are not allowed as mapping keys")
        return
    }
    key = scalar(substr(s,1,n-1))
    value = properties(trim(substr(s,n+1)))
    if (key == "BUSBAR_POOL_SUFFIX") {
        fail("retired pool-suffix variable is not allowed: BUSBAR_POOL_SUFFIX")
    }
    if (key == "variables" && value ~ /^\*/) {
        fail("YAML aliases are not allowed on variables")
    }
    policy = !in_variables && (parent == "job" || parent == "default")
    in_variables = in_variables || key == "variables"
    role = "other"
    if (parent == "root") {
        if (key == "include") {
            fail("include is not allowed: included jobs bypass the timeout/tag policy")
        } else if (key == "default") {
            role = "default"
        } else if (key !~ /^(stages|types|variables|workflow|spec|image|services|cache|before_script|after_script)$/) {
            job = key
            jobs[job] = FNR
            role = "job"
            job_timeout[job] = 0
            parent_count[job] = 0
        }
    } else if (parent == "job" && key == "extends") {
        parent_count[job] = 0
        if (tagged || key_tagged) fail("extends must name literal jobs or templates")
        else if (value ~ /^\[/) {
            flow_list(substr(value,2), "extends")
            if (in_flow && list_flow) fail("incomplete flow extends")
        } else if (value == "" && !in_flow) {
            extends_indent = indent
        } else extends_item(value, in_flow ? -1 : indent)
        return
    }
    if (key == "<<" && parent ~ /^(root|default|job)$/) {
        fail("YAML merges are not allowed in timeout policy mappings")
    }
    if (role == "default" || role == "job") {
        if (value ~ /^\*/) reject_policy_alias()
        else if (tagged) reject_policy_tag()
        policy_body_pending = !in_flow && value == ""
    }
    if (!in_flow && value == "") {
        block_key_indent[++block_depth] = indent
        block_role[block_depth] = role
        value_pending = 1
    }
    if (key == "variables" && value == "" && !in_flow && variables_indent < 0)
        variables_indent = indent
    if (policy && (key == "timeout" || key == "tags") && (key_tagged || tagged)) {
        fail("explicit YAML tags are not allowed on " key)
        return
    }
    if (policy && key == "timeout") {
        if (parent == "job") job_timeout[job] = 1
        if (value == "" && !in_flow) timeout_indent = indent
        else timeout(value, in_flow ? -1 : indent)
    } else if (policy && key == "tags") {
        if (substr(value,1,1) == "[") {
            flow_list(substr(value,2), "tags")
            if (in_flow && list_flow) fail("incomplete flow tags")
        } else if (value == "" && !in_flow) {
            tag_indent = indent
            tag_item_indent = -1
        }
        else fail("tags must be a flow list or block list")
    } else if (value ~ /^[|>][0-9+-]*$/ && !in_flow) {
        block_indent = indent
    } else if (substr(value,1,1) == "{") {
        if (in_flow) {
            if (value == "{") push_flow("{", in_variables, role)
        } else start_flow(substr(value,2), "{", in_variables, role)
    } else if (substr(value,1,1) == "[") {
        if (in_flow) {
            if (value == "[") push_flow("[", in_variables, "other")
        } else start_flow(substr(value,2), "[", in_variables, "other")
    } else if (!in_flow && starts_quoted_scalar(value)) {
        scalar_quote = substr(value,1,1)
    } else if (!in_flow && plain_scalar(value)) {
        # Deeper lines continue the scalar, whatever they look like.
        block_indent = indent
    }
}
# An alias would supply policy keys that were anchored outside a policy role.
function reject_policy_alias() {
    fail("YAML aliases are not allowed as default or job mappings")
}
# A tagged body such as !reference can supply policy keys that are never checked.
function reject_policy_tag() {
    fail("explicit YAML tags are not allowed on default or job mappings")
}
function plain_scalar(s) {
    return s != "" && !index("[]{}*|>" sq dq, substr(s,1,1)) && s !~ /:([[:space:]]|$)/
}
function starts_quoted_scalar(s,    first) {
    first = substr(s,1,1)
    return (first == sq || first == dq) && !quoted(s)
}
function reject_multiline_quote(s,    newline) {
    newline = index(s, "\n")
    if (newline) s = substr(s,1,newline-1)
    if (!starts_quoted_scalar(s)) return 0
    fail("multiline quoted scalars are not allowed in runner tags/timeout")
    return 1
}
function extends_item(s, indent,    first,name) {
    s = properties(trim(s))
    first = substr(s,1,1)
    name = scalar(s)
    if (tagged || s ~ /^[*>{|\[]/ || name == "" || starts_quoted_scalar(s))
        fail("extends must name literal jobs or templates")
    else if (s ~ /\n/) fail("multiline extends scalars are not allowed")
    else {
        parent_name[job, ++parent_count[job]] = name
        if (indent >= 0 && first != sq && first != dq) extends_scalar_indent = indent
    }
}
function flow_list(s, role,    n,c,item) {
    list_flow = 1
    list_role = role
    while ((n = delimiter(s, ",]"))) {
        c = substr(s,n,1)
        item = trim(list_buffer substr(s,1,n-1))
        list_buffer = ""
        if (item != "" || c == ",") {
            if (role == "extends") extends_item(item, -1)
            else tag_item(item)
        }
        s = substr(s,n+1)
        if (c == "]") {
            list_flow = 0
            return s
        }
    }
    list_buffer = trim(list_buffer s)
    if (reject_multiline_quote(properties(list_buffer))) list_flow = 0
    if (list_buffer != "") list_buffer = list_buffer (role == "extends" ? "\n" : " ")
    return ""
}
function job_error(name, message) {
    print file ":" jobs[name] ": job " name " " message
    failed = 1
}
function resolve(name,    i,base) {
    if (resolution[name] == "done") return
    if (resolution[name] == "visiting") {
        job_error(name, "has an extends cycle")
        return
    }
    resolution[name] = "visiting"
    # GitLab merges parents in order, then applies the child keys.
    for (i = 1; i <= parent_count[name]; i++) {
        base = parent_name[name, i]
        if (!(base in jobs)) {
            job_error(name, "extends unknown job or template " base)
            continue
        }
        resolve(base)
        if (effective_timeout[base]) effective_timeout[name] = 1
    }
    if (job_timeout[name]) effective_timeout[name] = 1
    resolution[name] = "done"
}
function push_flow(kind, in_variables, parent) {
    flow_level++
    flow_kind[flow_level] = kind
    map_variables[flow_level] = in_variables
    map_parent[flow_level] = parent
    map_entry[flow_level] = ""
    map_depth[flow_level] = 0
    map_value[flow_level] = 0
    map_quoted_scalar[flow_level] = 0
}
function start_flow(s, kind, in_variables, parent) {
    push_flow(kind, in_variables, parent)
    flow_map(s)
}
# Scan nested mappings and sequences in place so a large multiline child never
# needs to be buffered and scanned again as part of its parent entry.
function flow_map(s,    i,c,previous,nextc,start,entry,level,n,size,key) {
    start = 1
    size = length(s)
    for (i = 1; i <= size; i++) {
        level = flow_level
        c = substr(s,i,1)
        previous = i == 1 ? "" : substr(s,i-1,1)
        nextc = substr(s,i+1,1)
        if (flow_quote != "") {
            if (flow_quote == dq && c == "\\") i++
            else if (c == flow_quote) {
                if (flow_quote == sq && nextc == sq) i++
                else flow_quote = ""
            }
        } else if (flow_opaque != "") {
            if (c == flow_opaque) flow_opaque = ""
        } else if (c == "#" && (i == 1 || previous ~ /[[:space:]]/)) {
            break
        } else if ((c == sq || c == dq) &&
                   (i == 1 || previous ~ /[[:space:]]/ || index("[{,:", previous))) {
            flow_quote = c
        } else if ((c == "$" && nextc == "{") || (c == "!" && nextc == "<")) {
            flow_opaque = c == "$" ? "}" : ">"
            i++
        } else if (flow_kind[level] == "[") {
            if (c == "[" || c == "{") {
                push_flow(c, map_variables[level], "other")
                start = i+1
            } else if (c == "]") {
                if (--flow_level == 0) return
                start = i+1
            } else if (c == ",") {
                start = i+1
            }
        } else if (c == ":" && !map_depth[level]) {
            map_value[level] = 1
        } else if (c == "{" && !map_depth[level]) {
            entry = trim(map_entry[level] substr(s,start,i-start+1))
            n = separator(entry, 1)
            if (n && properties(trim(substr(entry,n+1))) == "{") {
                mapping(entry, 0, 1, map_variables[level], map_parent[level])
                if (flow_level > level) {
                    map_entry[level] = ""
                    map_value[level] = 0
                    start = i+1
                    continue
                }
            }
            map_depth[level]++
        } else if (c == "[" && !map_depth[level]) {
            entry = trim(map_entry[level] substr(s,start,i-start+1))
            n = separator(entry, 1)
            key = n ? scalar(properties(substr(entry,1,n-1))) : ""
            if (n && properties(trim(substr(entry,n+1))) == "[" && key != "tags" && key != "extends") {
                mapping(entry, 0, 1, map_variables[level], map_parent[level])
                if (flow_level > level) {
                    map_entry[level] = ""
                    map_value[level] = 0
                    start = i+1
                    continue
                }
            }
            map_depth[level]++
        } else if ((c == "," || c == "}") && !map_depth[level]) {
            entry = trim(map_entry[level] substr(s,start,i-start))
            if (map_quoted_scalar[level]) entry = map_entry[level]
            map_entry[level] = ""
            map_value[level] = map_quoted_scalar[level] = 0
            mapping(entry, 0, 1, map_variables[level], map_parent[level])
            if (c == "}" && --flow_level == 0) return
            start = i+1
        } else if (c == "[" || c == "{") map_depth[level]++
        else if (c == "]" || c == "}") map_depth[level]--
    }
    if (flow_kind[flow_level] == "{" && !map_quoted_scalar[flow_level]) {
        map_entry[flow_level] = map_entry[flow_level] substr(s,start,i-start) "\n"
        # Policy fields reject multiline quoted scalars using the first line.
        # For other fields the rest of the quoted value has no policy effect.
        if (flow_quote != "" && !map_depth[flow_level] && map_value[flow_level])
            map_quoted_scalar[flow_level] = 1
    }
}
BEGIN {
    sq = sprintf("%c",39)
    dq = sprintf("%c",34)
    tag_indent = timeout_indent = timeout_scalar_indent = block_indent = variables_indent = -1
    extends_indent = extends_scalar_indent = item_indent = -1
    block_depth = 0
    block_role[0] = "root"
}
{
    if (FNR == 1 && index($0, bom) == 1) $0 = substr($0, length(bom) + 1)
    # YAML also ends a line at these characters. A trailing CR belongs to CRLF.
    line_break = index($0, "\r")
    if (line_break && line_break < length($0)) fail("bare carriage returns are not allowed")
    if (index($0, nel) || index($0, ls) || index($0, ps)) fail("Unicode line breaks are not allowed")
    if (scalar_quote != "") {
        if (quoted(scalar_quote $0)) scalar_quote = ""
        next
    }
    if (flow_level) {
        flow_map($0)
        next
    }
    match($0,/^ */)
    indent = RLENGTH
    s = trim(uncomment($0))
    if (s == "") next
    if (timeout_scalar_indent >= 0) {
        if (indent > timeout_scalar_indent) fail("multiline timeout scalars are not allowed")
        timeout_scalar_indent = -1
    }
    if (extends_scalar_indent >= 0) {
        if (indent > extends_scalar_indent) fail("multiline extends scalars are not allowed")
        extends_scalar_indent = -1
    }
    if (block_indent >= 0) {
        if (indent > block_indent) next
        block_indent = -1
    }
    if (list_flow) {
        flow_list(s, list_role)
        next
    }
    if (explicit_mapping(s)) next
    if (extends_indent >= 0) {
        if (indent >= extends_indent && s ~ /^-([[:space:]]|$)/) {
            extends_item(substr(s,2), indent)
            next
        }
        if (indent > extends_indent && s ~ /^\[/) {
            extends_indent = -1
            flow_list(substr(s,2), "extends")
            next
        }
        if (indent > extends_indent && !parent_count[job]) {
            extends_item(s, extends_indent)
            extends_indent = -1
            next
        }
        if (!parent_count[job]) fail("missing extends value")
        extends_indent = -1
    }
    if (indent <= variables_indent) variables_indent = -1
    if (timeout_indent >= 0) {
        if (indent > timeout_indent) {
            value = properties(s)
            if (tagged) fail("explicit YAML tags are not allowed on timeout")
            else timeout(value, timeout_indent)
            timeout_indent = -1
            next
        }
        fail("missing timeout value")
        timeout_indent = -1
    }
    # A plain block-list tag can fold any number of deeper lines into
    # the same scalar. Check each before interpreting it as YAML syntax.
    if (tag_indent >= 0 && tag_item_indent >= 0 && indent > tag_item_indent) {
        tag(s)
        next
    }
    if (tag_indent >= 0 && indent >= tag_indent && s ~ /^-([[:space:]]|$)/) {
        tag_item(substr(s,2))
        tag_item_indent = indent
        next
    }
    if (tag_indent >= 0 && indent > tag_indent) {
        value = properties(s)
        if (tagged) fail("explicit YAML tags are not allowed on tags")
        if (substr(value,1,1) == "[") {
            tag_indent = -1
            flow_list(substr(value,2), "tags")
            next
        }
    }
    if (tag_indent >= 0 && tag_item_indent < 0) fail("tags must be a flow list or block list")
    tag_indent = -1
    if (s ~ /^-([[:space:]]+|$)/) {
        value_pending = 0
        while (block_depth && block_key_indent[block_depth] > indent) block_depth--
        parent = "other"
        dash_indent = indent
        if (!block_depth || block_key_indent[block_depth] < dash_indent || block_role[block_depth] != "other") {
            block_key_indent[++block_depth] = dash_indent
            block_role[block_depth] = "other"
        }
        # Descend through compact nested sequences to the innermost item.
        while (match(s,/^-[[:space:]]+/)) {
            dash_indent = indent
            indent += RLENGTH
            s = substr(s,RLENGTH+1)
        }
        if (s == "-") {
            item_indent = indent
            next
        }
        if (explicit_mapping(s)) next
        if (properties(s) ~ /^[|>][0-9+-]*$/) {
            block_indent = dash_indent
            next
        }
        item_indent = dash_indent
    } else {
        parent = block_parent(indent)
    }
    value = properties(s)
    if (policy_body_pending && parent ~ /^(default|job)$/) {
        if (value ~ /^\*/ && !separator(value, 0)) reject_policy_alias()
        # A tag before a block key belongs to the key, not to the whole body.
        else if (tagged && (value ~ /^[{\[]/ || !separator(value, 0))) reject_policy_tag()
    }
    if (value != "") {
        # A sequence item or the value of the previous key. Deeper lines continue
        # a plain scalar, whatever they look like.
        scalar_indent = -1
        if (item_indent >= 0 && indent > item_indent) scalar_indent = item_indent
        else if (value_pending) scalar_indent = block_key_indent[block_depth]
        item_indent = -1
        policy_body_pending = value_pending = 0
        if (scalar_indent >= 0 && plain_scalar(value)) block_indent = scalar_indent
        else if (scalar_indent >= 0 && starts_quoted_scalar(value)) {
            scalar_quote = substr(value,1,1)
            next
        }
    }
    if (substr(value,1,1) == "{") {
        start_flow(substr(value,2), "{", variables_indent >= 0, parent)
    } else if (substr(value,1,1) == "[") {
        start_flow(substr(value,2), "[", variables_indent >= 0, "other")
    } else mapping(s, indent, 0, variables_indent >= 0, parent)
}
END {
    if (list_flow) fail("unterminated flow " list_role)
    if (flow_level) fail(flow_kind[flow_level] == "[" ? "unterminated flow sequence" : "unterminated flow mapping")
    if (scalar_quote != "") fail("unterminated quoted scalar")
    if (tag_indent >= 0 && tag_item_indent < 0) fail("missing tags list")
    if (timeout_indent >= 0) fail("missing timeout value")
    if (extends_indent >= 0 && !parent_count[job]) fail("missing extends value")
    for (job in jobs) resolve(job)
    for (job in jobs)
        if (job !~ /^\./ && !effective_timeout[job])
            job_error(job, "requires an explicit or inherited timeout of at least 3h")
    exit failed ? 1 : 0
}
' < "$file" >&2
