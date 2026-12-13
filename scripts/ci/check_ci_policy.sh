#!/bin/sh
# Check policy keys in the block mappings and flow collections used by GitLab CI.
set -eu
awk '
function trim(s) {
    sub(/^[[:space:]]+/, "", s)
    sub(/[[:space:]]+$/, "", s)
    return s
}
function fail(message) {
    print FILENAME ":" FNR ": " message
    failed = 1
}
function timeout(value,    hours) {
    if (reject_multiline_quote(value)) return
    value = scalar(value)
    hours = value
    sub(/[[:space:]]*(hours?|h)$/, "", hours)
    if (value !~ /^[0-9]+[[:space:]]*(hours?|h)$/ || hours + 0 < 3)
        fail("timeout must be written in hours and be at least 3h")
}
function tag(value) {
    if (value ~ /^(native|nix|linux|x86)$/)
        fail("unprotected runner class: " value)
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
function explicit_mapping(s) {
    if (s !~ /^[?:]([[:space:]]|$)/) return 0
    fail("explicit YAML mapping syntax is not allowed")
    return 1
}
function mapping(s, indent, in_flow, in_variables,    n,key,value,first,key_tagged,policy) {
    s = properties(s)
    if (explicit_mapping(s)) return
    key_tagged = tagged
    n = delimiter(s, ":")
    if (!n) return
    first = substr(s,1,1)
    if (!(in_flow && (first == sq || first == dq)) &&
        substr(s,n+1,1) !~ /^([[:space:]]|$|\[|\{)/) return
    key = scalar(substr(s,1,n-1))
    value = properties(trim(substr(s,n+1)))
    policy = !in_variables
    in_variables = in_variables || key == "variables"
    if (key == "variables" && value == "" && !in_flow && variables_indent < 0)
        variables_indent = indent
    if (policy && (key == "timeout" || key == "tags") && (key_tagged || tagged)) {
        fail("explicit YAML tags are not allowed on " key)
        return
    }
    if (policy && key == "timeout") {
        if (value == "" && !in_flow) timeout_indent = indent
        else timeout(value)
    } else if (policy && key == "tags") {
        if (substr(value,1,1) == "[") {
            flow_tags(substr(value,2))
            if (in_flow && tag_flow) fail("incomplete flow tags")
        } else if (value == "" && !in_flow) {
            tag_indent = indent
            block_tags = 0
        }
        else fail("tags must be a flow list or block list")
    } else if (value ~ /^[|>][0-9+-]*$/ && !in_flow) {
        block_indent = indent
    } else if (substr(value,1,1) == "{") {
        if (!flow_map(substr(value,2), in_variables) && !in_flow) {
            map_buffer = substr(value,2) "\n"
            map_in_variables = in_variables
        }
    } else if (!in_flow && starts_quoted_scalar(value)) {
        scalar_quote = substr(value,1,1)
    }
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
function flow_tags(s,    n,c,item) {
    tag_flow = 1
    while ((n = delimiter(s, ",]"))) {
        c = substr(s,n,1)
        item = trim(tag_buffer " " substr(s,1,n-1))
        tag_buffer = ""
        if (item != "" || c == ",") tag_item(item)
        s = substr(s,n+1)
        if (c == "]") {
            tag_flow = 0
            return s
        }
    }
    tag_buffer = trim(tag_buffer " " s)
    if (reject_multiline_quote(properties(tag_buffer))) tag_flow = 0
    return ""
}
# Split flow mappings at their own commas, keeping nested collections intact.
function flow_map(s, in_variables,    i,n,c,depth,start) {
    depth = 0
    start = 1
    for (i = 1; i <= length(s);) {
        n = delimiter(substr(s,i), "[{]},")
        if (!n) break
        i += n-1
        c = substr(s,i,1)
        if ((c == "," || c == "}") && depth == 0) {
            mapping(trim(substr(s,start,i-start)), 0, 1, in_variables)
            if (c == "}") return 1
            start = i+1
        } else if (c == "[" || c == "{") depth++
        else if (c == "]" || c == "}") depth--
        i++
    }
    return 0
}
BEGIN {
    sq = sprintf("%c",39)
    dq = sprintf("%c",34)
    tag_indent = timeout_indent = block_indent = variables_indent = -1
}
{
    if (scalar_quote != "") {
        if (quoted(scalar_quote $0)) scalar_quote = ""
        next
    }
    match($0,/^ */)
    indent = RLENGTH
    s = trim(uncomment($0))
    if (s == "") next
    if (block_indent >= 0) {
        if (indent > block_indent) next
        block_indent = -1
    }
    if (tag_flow) {
        flow_tags(s)
        next
    }
    if (map_buffer != "") {
        map_buffer = map_buffer s
        if (flow_map(map_buffer, map_in_variables)) map_buffer = ""
        else map_buffer = map_buffer "\n"
        next
    }
    if (explicit_mapping(s)) next
    if (indent <= variables_indent) variables_indent = -1
    if (timeout_indent >= 0) {
        if (indent > timeout_indent) {
            value = properties(s)
            if (tagged) fail("explicit YAML tags are not allowed on timeout")
            else timeout(value)
            timeout_indent = -1
            next
        }
        fail("missing timeout value")
        timeout_indent = -1
    }
    if (tag_indent >= 0 && indent >= tag_indent && s ~ /^-[[:space:]]/) {
        tag_item(substr(s,2))
        block_tags = 1
        next
    }
    if (tag_indent >= 0 && indent > tag_indent) {
        value = properties(s)
        if (tagged) fail("explicit YAML tags are not allowed on tags")
        if (substr(value,1,1) == "[") {
            tag_indent = -1
            flow_tags(substr(value,2))
            next
        }
    }
    if (tag_indent >= 0 && !block_tags) fail("tags must be a flow list or block list")
    tag_indent = -1
    if (s ~ /^-[[:space:]]+/) {
        dash_indent = indent
        match(s,/^-[[:space:]]+/)
        indent += RLENGTH
        s = substr(s,RLENGTH+1)
        if (explicit_mapping(s)) next
        if (s ~ /^[|>][0-9+-]*$/) {
            block_indent = dash_indent
            next
        }
        if (starts_quoted_scalar(s)) {
            scalar_quote = substr(s,1,1)
            next
        }
    }
    if (substr(s,1,1) == "{") {
        if (!flow_map(substr(s,2), variables_indent >= 0)) {
            map_buffer = substr(s,2) "\n"
            map_in_variables = variables_indent >= 0
        }
    } else mapping(s, indent, 0, variables_indent >= 0)
}
END {
    if (tag_flow) fail("unterminated flow tags")
    if (map_buffer != "") fail("unterminated flow mapping")
    if (scalar_quote != "") fail("unterminated quoted scalar")
    if (tag_indent >= 0 && !block_tags) fail("missing tags list")
    if (timeout_indent >= 0) fail("missing timeout value")
    exit failed ? 1 : 0
}
' "${1:-.gitlab-ci.yml}" >&2
