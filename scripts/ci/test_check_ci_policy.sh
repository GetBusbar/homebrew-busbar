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

sh "$checker" .gitlab-ci.yml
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
      for (i = 1; i <= n; i++) if (paths[i] == "scripts/ci/**/*") found = 1
  }
  END { exit !found }
' .gitlab-ci.yml
awk '
  /^ci-pool-tags:/ { job = 1; next }
  /^[^[:space:]]/ { job = 0 }
  job && /^  timeout: 3h$/ { explicit_timeout = 1 }
  END { exit !explicit_timeout }
' .gitlab-ci.yml
reject timeout <<'YAML'
.native-check:
  'timeout': '30 minutes'
YAML
reject timeout <<'YAML'
job:
  "timeout": one hour
YAML
reject timeout <<'YAML'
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
reject timeout <<'YAML'
job:
  variables:
    timeout: "30s"
  timeout: 2h
YAML
reject 'explicit YAML tags are not allowed on timeout' <<'YAML'
job:
  !!str timeout: 30m
YAML
reject 'unprotected runner class: native' <<'YAML'
job:
  &a tags: [native]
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
  tags: !!seq [native-protected]
YAML
reject 'explicit YAML tags are not allowed on runner tags' <<'YAML'
job:
  tags: [!!str native-protected]
YAML
reject 'explicit YAML tags are not allowed on runner tags' <<'YAML'
job:
  tags:
    - &a !!str native-protected
YAML
reject 'unprotected runner class: native' <<'YAML'
job:
  "tags": ["good", "native"]
YAML
reject 'unsupported variable in runner tag: ${T}' <<'YAML'
job:
  timeout: 3h
  tags: ["${T}"]
YAML
reject 'unprotected runner class: native' <<'YAML'
job:
  'tags':
    - "native"
YAML
reject 'unprotected runner class: nix' <<'YAML'
job:
  tags: &classes [linux-protected, 'nix']
YAML
reject 'unprotected runner class: linux' <<'YAML'
job:
  tags:
    [native-protected, # comment
     linux]
YAML
reject 'unprotected runner class: x86' <<'YAML'
job: {timeout: "3 hours", tags: ["x\x38\u0036"]}
YAML
reject 'unprotected runner class: native' <<'YAML'
job: {
  "timeout":"3 hours",
  "tags":["native"]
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

sh "$checker" /dev/stdin <<'YAML'
default:
  timeout: "3 hours"
workflow:
  rules:
    - if: '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_REF_PROTECTED == "true"'
      variables:
        BUSBAR_POOL_SUFFIX: "-protected"
native-job:
  timeout: '03h'
  tags: &ordinary ["native${BUSBAR_POOL_SUFFIX}", "nix${BUSBAR_POOL_SUFFIX}"]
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
  tags: ["native-protected",
    'linux-protected']
  timeout: 6h
YAML
reject 'unprotected runner class: native' <<'YAML'
build:linux: {script: [make], tags: [native], timeout: 3h}
YAML
reject timeout <<'YAML'
build:linux: {script: [make], tags: [native-protected], timeout: 1h}
YAML
reject 'unprotected runner class: native' <<'YAML'
build:linux:
  tags: [native]
  timeout: 3h
YAML
reject 'job build:linux requires an explicit or inherited timeout' <<'YAML'
build:linux:
  script: make
YAML
reject 'unparseable top-level mapping' <<'YAML'
build:linux:tags:native
YAML
sh "$checker" /dev/stdin <<'YAML'
.template:
  script: echo ok
job: {timeout: 3h}
build:linux: {tags: ["native${BUSBAR_POOL_SUFFIX}"], timeout: 3h}
"quoted:key": {"timeout":3h}
YAML
echo "check_ci_policy self-test OK"
