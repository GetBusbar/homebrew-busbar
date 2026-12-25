#!/bin/sh
set -eu
repo=$(pwd)
checker=$repo/scripts/ci/check_ci_policy.sh
reject() {
    expected=$1
    fixture=$(cat)
    if output=$(printf '%s\n' "$fixture" | sh "$checker" /dev/stdin 2>&1) ||
        ! printf '%s\n' "$output" | grep -Fq "$expected"; then
        printf '%s\n%s\n' "$fixture" "$output" >&2
        exit 1
    fi
}

sh "$checker"
sh "$checker" .gitlab-ci.yml
expect_usage() {
    status=0
    sh "$checker" "$@" >/dev/null 2>&1 || status=$?
    [ "$status" -eq 2 ] || { echo "expected usage error, got $status" >&2; exit 1; }
}
expect_usage ''
expect_usage .gitlab-ci.yml .gitlab-ci.yml
# A UTF-8 BOM must not become part of the template name.
printf '\357\273\277.base:\n  timeout: 3h\njob:\n  extends: .base\n' | sh "$checker" /dev/stdin
awk '
  /^[[:space:]]*#/ { next }
  /^[^[:space:]]/ { job = /^ci-checks:[[:space:]]*$/; rules = mr = 0 }
  job && /^  [^[:space:]]/ { rules = /^  rules:[[:space:]]*$/; mr = 0 }
  rules && /^    - / {
      quote = sprintf("%c", 39)
      condition = "    - if: " quote "$CI_PIPELINE_SOURCE == \"merge_request_event\"" quote
      mr = index($0, condition) == 1 && substr($0, length(condition) + 1) ~ /^[[:space:]]*(#.*)?$/
  }
  mr && /^      changes: *\[[^]]*\][[:space:]]*(#.*)?$/ {
      list = $0
      sub(/^[^[]*\[/, "", list)
      sub(/\].*$/, "", list)
      n = split(list, paths, /[[:space:]]*,[[:space:]]*/)
      for (i = 1; i <= n; i++) {
        if (paths[i] == "scripts/ci/**/*") found_ci = 1
        if (paths[i] == "scripts/render-release.rb") found_render = 1
      }
  }
  END { exit !(found_ci && found_render) }
' .gitlab-ci.yml
awk '
  /^ci-pool-tags:/ { job = 1; next }
  /^[^[:space:]]/ { job = 0 }
  job && /^  timeout: 3h$/ { explicit_timeout = 1 }
  END { exit !explicit_timeout }
' .gitlab-ci.yml
reject 'timeout must be written in hours and be at least 3h' <<'YAML'
.native-check:
  'timeout': '30 minutes'
YAML
reject 'timeout must be written in hours and be at least 3h' <<'YAML'
job:
  "timeout": one hour
YAML
reject 'timeout must be written in hours and be at least 3h' <<'YAML'
job:
  timeout: 2h
YAML
reject 'multiline timeout scalars are not allowed' <<'YAML'
job:
  timeout: 3h
    10m
YAML
reject 'multiline timeout scalars are not allowed' <<'YAML'
default:
  timeout:
    3h
    10m
job:
  script: echo ok
YAML
reject 'job job requires an explicit or inherited timeout' <<'YAML'
.template:
  inherit: {default: false}
default:
  timeout: 3h
job:
  extends: .template
  variables:
    timeout: 3h
YAML
reject 'job job requires an explicit or inherited timeout' <<'YAML'
job:
  script: echo ok
YAML
reject 'job job requires an explicit or inherited timeout' <<'YAML'
default:
  timeout: 3h
job:
  script: echo ok
YAML
reject 'extends unknown job or template .missing' <<'YAML'
.template:
  extends: .missing
job: {extends: .template, timeout: 3h}
YAML
reject 'multiline extends scalars are not allowed' <<'YAML'
.template: {timeout: 3h}
.template alternative: {script: echo alternative}
job:
  extends: .template
    alternative
YAML
reject 'multiline extends scalars are not allowed' <<'YAML'
.template: {timeout: 3h}
.template alternative: {script: echo alternative}
job:
  extends:
    .template
    alternative
YAML
reject 'multiline extends scalars are not allowed' <<'YAML'
.template: {timeout: 3h}
.template alternative: {script: echo alternative}
job:
  extends:
    - .template
      alternative
YAML
reject 'multiline extends scalars are not allowed' <<'YAML'
.template: {timeout: 3h}
.template alternative: {script: echo alternative}
job: {extends: .template
       alternative}
YAML
reject 'multiline extends scalars are not allowed' <<'YAML'
.template: {timeout: 3h}
.template alternative: {script: echo alternative}
job:
  extends: [.template
            alternative]
YAML
reject 'has an extends cycle' <<'YAML'
.a: {extends: .b}
.b: {extends: [.a], timeout: 3h}
job:
  extends: .a
YAML
reject 'job job requires an explicit or inherited timeout' <<'YAML'
default: {timeout: 3h}
job:
  inherit:
    default: false
YAML
reject 'job job requires an explicit or inherited timeout' <<'YAML'
default:
  timeout: 3h
job: {inherit: {default: false}}
YAML
reject 'job job requires an explicit or inherited timeout' <<'YAML'
default:
  timeout: 3h
job: {inherit: {default: [retry, tags]}}
YAML
reject 'job job requires an explicit or inherited timeout' <<'YAML'
default:
  timeout: 3h
job:
  inherit:
    default:
      - retry
      - tags
YAML
reject 'timeout must be written in hours and be at least 3h' <<'YAML'
default: {timeout: 3h}
job: {timeout: 2h}
YAML
reject 'explicit YAML mapping syntax is not allowed' <<'YAML'
job:
  ? timeout
  : 30m
YAML
reject 'explicit YAML mapping syntax is not allowed' <<'YAML'
job:
  ? tags
  : [native]
YAML
reject 'timeout must be written in hours and be at least 3h' <<'YAML'
job:
  variables:
    timeout: "30s"
  timeout: 2h
YAML
reject 'explicit YAML tags are not allowed on timeout' <<'YAML'
job:
  !!str timeout: 30m
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  &a tags: [native-protected]
YAML
reject 'explicit YAML tags are not allowed on tags' <<'YAML'
job:
  !!str tags: ["native"]
YAML
reject 'explicit YAML tags are not allowed on timeout' <<'YAML'
job: {&a !<tag:yaml.org,2002:str> "timeout":"30m"}
YAML
reject 'explicit YAML tags are not allowed on timeout' <<'YAML'
job:
  timeout: &duration !!str 3h
YAML
reject 'explicit YAML tags are not allowed on tags' <<'YAML'
job:
  tags: !!seq [native]
YAML
reject 'explicit YAML tags are not allowed on runner tags' <<'YAML'
job:
  tags: [!!str native]
YAML
reject 'explicit YAML tags are not allowed on runner tags' <<'YAML'
job:
  tags:
    - &a !!str native
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  "tags": ["good", "native-protected"]
YAML
reject 'unsupported variable in runner tag: ${T}' <<'YAML'
job:
  timeout: 3h
  tags: ["${T}"]
YAML
reject 'unsupported variable in runner tag: native${BUSBAR_POOL_SUFFIX}' <<'YAML'
job:
  timeout: 3h
  tags: ["native${BUSBAR_POOL_SUFFIX}"]
YAML
reject 'unsupported variable in runner tag' <<'YAML'
job:
  timeout: 3h
  tags:
    - native
      ${BUSBAR_POOL_SUFFIX}
YAML
reject 'unsupported variable in runner tag' <<'YAML'
job:
  timeout: 3h
  tags:
  - native
    extra
    $RUNNER
YAML
sh "$checker" /dev/stdin <<'YAML'
job:
  tags:
    - native
    - linux # $IGNORED
  timeout: 3h
  script:
    - echo $RUNNER
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  'tags':
    - "native-protected"
YAML
reject 'retired protected runner class: nix-protected' <<'YAML'
job:
  tags: &classes [linux, 'nix-protected']
YAML
reject 'retired protected runner class: linux-protected' <<'YAML'
job:
  tags:
    [native, # comment
     linux-protected]
YAML
reject 'retired protected runner class: x86-protected' <<'YAML'
job: {timeout: "3 hours", tags: ["x\x38\u0036-protected"]}
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job: {
  "timeout":"3 hours",
  "tags":["native-protected"]
}
YAML
reject 'multiline quoted scalars are not allowed in runner tags/timeout' <<'YAML'
job:
  tags: ["na\
    tive"]
YAML
reject 'multiline quoted scalars are not allowed in runner tags/timeout' <<'YAML'
job:
  tags:
    - "na\
      tive"
YAML
reject 'multiline quoted scalars are not allowed in runner tags/timeout' <<'YAML'
job: {
  tags: ["na\
    tive"]
}
YAML
reject 'multiline quoted scalars are not allowed in runner tags/timeout' <<'YAML'
job:
  timeout: '3
    hours'
YAML

reject 'include is not allowed: included jobs bypass the timeout/tag policy' <<'YAML'
include:
  - local: jobs.yml
job: {timeout: 3h}
YAML
reject 'YAML merges are not allowed in timeout policy mappings' <<'YAML'
.base: &base
  timeout: 30m
job:
  <<: *base
  timeout: 3h
YAML
reject 'tags must be a flow list or block list' <<'YAML'
.tags: &t [native]
job:
  timeout: 3h
  tags: *t
YAML
reject 'expected a literal runner tag' <<'YAML'
.tag: &t native
job:
  timeout: 3h
  tags:
    - *t
YAML
reject 'job same-indent-no-timeout requires an explicit or inherited timeout' <<'YAML'
same-indent-no-timeout:
  rules:
  - if: '$CI_PIPELINE_SOURCE == "push"'
    timeout: 3h
YAML
sh "$checker" /dev/stdin <<'YAML'
.rule_defaults: &rule_defaults
  when: on_success
same-indent-rules:
  timeout: 3h
  rules:
  - if: '$CI_PIPELINE_SOURCE == "push"'
    <<: *rule_defaults
  - if: '$CI_COMMIT_TAG'
    timeout: 1m
YAML

sh "$checker" /dev/stdin <<'YAML'
default:
  timeout: "3 hours"
workflow:
  rules:
    - if: '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_REF_PROTECTED == "true"'
native-job:
  timeout: '03h'
  tags: &ordinary ["native", "nix"]
  variables:
    timeout: "30s"
    tags: "native"
    MULTILINE: "first line
      ? scalar text
      : scalar text"
  script:
    - |
      timeout: 2h
      tags: [native]
      ? scalar text
      : scalar text
    - &body |
      ? help
    - !!str >-
      ? help
flow-job: {timeout: 3h, variables: {timeout: "30s", tags: "native"}}
matrix-job:
  timeout: 3h
  parallel:
    matrix:
      - timeout: ["30m"]
        tags: ["foo"]
.template: {timeout: 3h}
.opt-out: {inherit: {default: false}}
.chain:
  extends:
    - .template
    - .opt-out
inherited:
  extends: .template
  script: echo ok
inherited-scalar:
  extends:
    .template
  script: echo ok
inherit-all: {extends: [.opt-out, .template], inherit: {default: true}}
flow-whitelist: {extends: .chain, inherit: {default: [retry, "timeout"]}}
block-whitelist:
  extends:
    - .chain
  inherit:
    default:
      - timeout
multiline-whitelist:
  extends: [.opt-out,
            .template]
  inherit:
    default: [retry,
              timeout]
multiline-flow: {
  extends: .template,
  script: don't panic,
  variables: {
    MESSAGE: "a comma, a brace }, and a hash # inside a string",
    timeout: 30m # This variable has no effect on job timeout.
  }
}
explicit-override: {inherit: {default: false}, timeout: 4h}
mirror:
  tags: ["native",
    'linux']
  timeout: 6h
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
build:linux: {script: [make], tags: [native-protected], timeout: 3h}
YAML
reject 'timeout must be written in hours and be at least 3h' <<'YAML'
build:linux: {script: [make], tags: [native], timeout: 1h}
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
build:linux:
  tags: [native-protected]
  timeout: 3h
YAML
reject 'job build:linux requires an explicit or inherited timeout' <<'YAML'
build:linux:
  script: make
YAML
reject 'unparseable top-level mapping' <<'YAML'
build:linux:tags:native
YAML
reject 'retired pool-suffix variable is not allowed: BUSBAR_POOL_SUFFIX' <<'YAML'
job:
  timeout: 3h
  variables: {DISPATCH_REUSE: "off", BUSBAR_POOL_SUFFIX: "-protected"}
YAML
reject 'retired pool-suffix variable is not allowed: BUSBAR_POOL_SUFFIX' <<'YAML'
variables:
  BUSBAR_POOL_SUFFIX: ""
job:
  timeout: 3h
YAML
sh "$checker" /dev/stdin <<'YAML'
.template:
  script: echo ok
job: {timeout: 3h}
build:linux: {tags: ["native"], timeout: 3h}
"quoted:key": {"timeout":3h}
YAML
reject 'expected a literal runner tag' <<'YAML'
job:
  timeout: 3h
  tags:
    - native
    -
      native-protected
YAML
reject 'extends must name literal jobs or templates' <<'YAML'
.template: {timeout: 3h}
job:
  extends:
    - .template
    -
      .missing
YAML
reject 'job job requires an explicit or inherited timeout' <<'YAML'
default:
  timeout: 3h
job:
  inherit:
    default:
      - retry
      -
        timeout
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
default:
  &d {tags: [native-protected]}
job:
  timeout: 3h
  script: make
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
default:
  !!map {tags: [native-protected]}
job:
  timeout: 3h
  script: make
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  !<tag:yaml.org,2002:map> {tags: [native-protected]}
  timeout: 3h
  script: make
YAML
# Continuations of plain sequence scalars must not open a quoted scalar that
# swallows later policy keys.
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  timeout: 3h
  script:
    - echo one
      - "two
  tags: [native-protected]
  variables: {NOTE: "x"}
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  timeout: 3h
  script:
    - - echo one
        - "two
  tags: [native-protected]
  variables: {NOTE: "x"}
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  timeout: 3h
  script:
    -
      echo one
      - "two
  tags: [native-protected]
  variables: {NOTE: "x"}
YAML
sh "$checker" /dev/stdin <<'YAML'
job:
  timeout: 3h
  script:
    - echo one
      - "two
    - - echo three
      - echo four
  tags: [native]
  variables: {NOTE: "x"}
YAML
reject 'YAML aliases are not allowed as default or job mappings' <<'YAML'
.shared:
  body: &body
    tags: [native-protected]
default: *body
job:
  timeout: 3h
  script: make
YAML
reject 'YAML aliases are not allowed as default or job mappings' <<'YAML'
.shared:
  body: &body
    tags: [native-protected]
.template: *body
job:
  extends: .template
  timeout: 3h
  script: make
YAML
reject 'YAML aliases are not allowed as default or job mappings' <<'YAML'
.shared:
  body: &body
    tags: [native-protected]
default:
  *body
job:
  timeout: 3h
  script: make
YAML
sh "$checker" /dev/stdin <<'YAML'
.commands: &commands
  - |
    make
  - &clean make clean
  - *clean
job: &job
  timeout: 3h
  script: rm
    *.o
  after_script: *commands
YAML
# An alias key resolves to a policy key that the checker cannot see.
reject 'YAML aliases are not allowed as mapping keys' <<'YAML'
variables: {K: &k tags}
job:
  timeout: 3h
  *k : [native-protected]
YAML
reject 'YAML aliases are not allowed as mapping keys' <<'YAML'
variables: {K: &k tags}
job: {timeout: 3h, *k : [native-protected]}
YAML
reject 'YAML aliases are not allowed as mapping keys' <<'YAML'
variables: {K: &k include}
*k : [{local: jobs.yml}]
job: {timeout: 3h}
YAML
sh "$checker" /dev/stdin <<'YAML'
job:
  timeout: 3h
  variables:
    "*x": quoted
YAML
# Tagged bodies can pull in policy keys from mappings that are never checked.
reject 'explicit YAML tags are not allowed on default or job mappings' <<'YAML'
.x: {y: {tags: [native-protected]}}
default: !reference [.x, y]
job: {timeout: 3h, script: make}
YAML
reject 'explicit YAML tags are not allowed on default or job mappings' <<'YAML'
.x: {y: {tags: [native-protected]}}
default:
  !reference [.x, y]
job: {timeout: 3h, script: make}
YAML
reject 'explicit YAML tags are not allowed on default or job mappings' <<'YAML'
.x: {y: {tags: [native-protected]}}
default: &d
  !reference
    [.x, y]
job: {timeout: 3h, script: make}
YAML
reject 'explicit YAML tags are not allowed on default or job mappings' <<'YAML'
.x: {y: {timeout: 10m}}
.good: {timeout: 3h}
.bad: !reference [.x, y]
job: {extends: [.good, .bad]}
YAML
reject 'explicit YAML tags are not allowed on default or job mappings' <<'YAML'
job:
  !<tag:yaml.org,2002:map> {timeout: 3h}
YAML
sh "$checker" /dev/stdin <<'YAML'
.x: {script: [make]}
job:
  !!str script: !reference [.x, script]
  timeout: 3h
YAML
# YAML ends a line at these characters, so they must not hide keys in a comment.
for break in '\r' '\302\205' '\342\200\250' '\342\200\251'; do
  case "$break" in
    '\r') expected='bare carriage returns are not allowed' ;;
    *) expected='Unicode line breaks are not allowed' ;;
  esac
  if output=$(printf "job:\n  timeout: 3h\n  # x$break  tags: [native-protected]\n" |
      sh "$checker" /dev/stdin 2>&1) ||
      ! printf '%s\n' "$output" | grep -Fq "$expected"; then
    printf 'line break %s: %s\n' "$break" "$output" >&2
    exit 1
  fi
done
printf 'job:\r\n  # comment\r\n  timeout: 3h\r\n  tags: [native]\r\n\r\n  variables: {\r\n    A: b,\r\n  }\r\n' |
  sh "$checker" /dev/stdin
# Continuations of plain mapping values must not open quoted scalars or flow maps.
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  timeout: 3h
  script: echo a
    - "b
  tags: [native-protected]
  # "
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  timeout: 3h
  script:
    echo a
    - "b
  tags: [native-protected]
  # "
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  timeout: 3h
  script:
    &command
    echo a
    - "b
  tags: [native-protected]
  # "
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  timeout: 3h
  script: echo a
    {b
  tags: [native-protected]
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  timeout: 3h
  script:
    "echo a
    - 'b
    c"
  tags: [native-protected]
  # '
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  timeout: 3h
  script:
    - &command "echo a
      - 'b
      c"
  tags: [native-protected]
  # '
YAML
reject 'retired protected runner class: native-protected' <<'YAML'
job:
  timeout: 3h
  script:
    -
      "echo a
      - 'b
      c"
  tags: [native-protected]
  # '
YAML
sh "$checker" /dev/stdin <<'YAML'
job:
  timeout: 3h
  rules:
    - if: $CI_COMMIT_TAG
      when: always
  environment:
    name: github
    action: access
  script:
    echo a
    - "b
  tags: [native]
YAML
reject 'retired pool-suffix variable is not allowed: BUSBAR_POOL_SUFFIX' <<'YAML'
job:
  timeout: 3h
  parallel:
    matrix:
      - BUSBAR_POOL_SUFFIX: "-protected"
YAML
reject 'retired pool-suffix variable is not allowed: BUSBAR_POOL_SUFFIX' <<'YAML'
job:
  timeout: 3h
  parallel: {matrix: [{BUSBAR_POOL_SUFFIX: "-protected"}]}
YAML
reject 'YAML aliases are not allowed on variables' <<'YAML'
.vars: &v
  FOO: bar
job:
  timeout: 3h
  variables: *v
YAML
reject 'retired pool-suffix variable is not allowed: BUSBAR_POOL_SUFFIX' <<'YAML'
job:
  timeout: 3h
  rules: [{if: '$CI_COMMIT_BRANCH', variables: {BUSBAR_POOL_SUFFIX: "-protected"}}]
YAML
reject 'unterminated flow mapping' <<'YAML'
job: {timeout: 3h
YAML
reject 'unterminated quoted scalar' <<'YAML'
job:
  timeout: 3h
  variables:
    A: "unterminated
YAML
echo "check_ci_policy self-test OK"
