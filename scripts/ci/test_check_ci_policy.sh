#!/bin/sh
set -eu
repo=$(pwd)
checker=$repo/scripts/ci/check_ci_policy.sh
tmp=$(mktemp -d "${TMPDIR:-/tmp}/check-ci-policy.XXXXXX")
trap 'rm -rf "$tmp"' 0

reject() {
    expected=$1
    cat > "$tmp/ci.yml"
    if sh "$checker" "$tmp/ci.yml" > "$tmp/log" 2>&1 || ! grep -Fq "$expected" "$tmp/log"; then
        cat "$tmp/ci.yml" "$tmp/log" >&2
        exit 1
    fi
}

sh "$checker" .gitlab-ci.yml
grep -Fq 'changes: [Formula/*.rb, tools/ci-checks/**/*, scripts/ci/**/*, .gitlab-ci.yml]' .gitlab-ci.yml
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
reject 'unprotected runner class: native' <<'YAML'
job:
  "tags": ["good", "native"]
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

cat > "$tmp/ci.yml" <<'YAML'
default:
  timeout: "3 hours"
workflow:
  rules:
    - if: '$CI_PIPELINE_SOURCE == "push" && $CI_COMMIT_REF_PROTECTED == "true"'
      variables:
        BUSBAR_POOL_SUFFIX: "-protected"
native-job:
  timeout: '03h'
  tags: &ordinary ["native${BUSBAR_POOL_SUFFIX}", nix${BUSBAR_POOL_SUFFIX}]
  script:
    - |
      timeout: 2h
      tags: [native]
mirror:
  tags: [native-protected]
  timeout: 6h
YAML
sh "$checker" "$tmp/ci.yml"
echo "check_ci_policy self-test OK"
