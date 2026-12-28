#!/usr/bin/env bash
# Smoke test: a complete run whose own scripts edit a manifest.
#
# Generates a throwaway workspace under scratch/replan-smoke.* with one member
# whose library has a failing doc example and `doctest = false`. Each scenario
# turns doctests on from a different place: a script check at each stage, and
# a build script. A complete claim must then run the example and fail on it,
# or refuse because the workspace changed too late to run it. It must never
# pass. Requires `jq`.
#
# The binary under test is `$BROKKR_BIN` (default: `brokkr` on PATH). Run from
# the brokkr repo root:
#
#   bash scripts/smoke-replan.sh
#   BROKKR_BIN=/path/to/brokkr bash scripts/smoke-replan.sh
#
# Each run generates its own directory. A passing run removes it; a failed or
# interrupted one leaves it behind for inspection.
set -euo pipefail

unset CDPATH
scripts="$(cd -P -- "$(dirname -- "$0")" && pwd -P)"
brokkr_bin="${BROKKR_BIN:-brokkr}"
if [[ "$brokkr_bin" == */* && "$brokkr_bin" != /* ]]; then
  brokkr_bin="$PWD/$brokkr_bin"
fi
if ! command -v jq >/dev/null 2>&1; then
  echo "smoke: jq is required (the scenarios assert on the --json summary)" >&2
  exit 2
fi
# Git hooks can export the enclosing repository and its index.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars)
smoke="$(bash "$scripts/smoke-fixture.sh" replan)"
cd -- "${smoke:?missing fixture path}"
mkdir -p member/src

cat > Cargo.toml <<'EOF'
[workspace]
members = ["member"]
resolver = "2"
EOF

member_manifest() {
  cat <<EOF
[package]
name = "member"
version = "0.1.0"
edition = "2021"

[lib]
doctest = $1
EOF
}
member_manifest false > doctest-off.toml
member_manifest true > doctest-on.toml

# The example fails when it runs. SMOKE_DOC_OK turns it into a passing one.
cat > member/src/lib.rs <<'EOF'
/// Doubles.
///
/// ```
/// let ok = std::env::var_os("SMOKE_DOC_OK").is_some();
/// assert!(ok, "the doc example ran");
/// ```
pub fn double(x: u64) -> u64 {
    x * 2
}

#[cfg(test)]
mod tests {
    #[test]
    fn doubles() {
        assert_eq!(super::double(2), 4);
    }
}
EOF

# A build script runs in the member's directory, during clippy at the latest.
cat > member/build.rs <<'EOF'
fn main() {
    println!("cargo::rerun-if-env-changed=SMOKE_EDIT_AT");
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("SMOKE_EDIT_AT").as_deref() == Ok("build-script") {
        std::fs::copy("../doctest-on.toml", "Cargo.toml").expect("edit the manifest");
    }
}
EOF

# The edit is to a member's manifest, which no cache key of brokkr's covers.
# The background edit waits until the pre-test stage has passed, and then for
# the planning after it, so nothing but the last look at the workspace can
# see it. Preparation waits for the script.
cat > edit.sh <<'EOF'
if [ "${SMOKE_EDIT_AT:-}" = "$1" ]; then
  if [ "$1" = background ]; then
    while [ ! -e pre-test-ran ]; do sleep 0.1; done
    sleep 2
  fi
  cp doctest-on.toml member/Cargo.toml
fi
if [ "$1" = pre-test ]; then touch pre-test-ran; fi
echo "edit: ok"
EOF

cat > plain.toml <<'EOF'
project = "brokkr"

[[check]]
name = "default"

[test]
gate_profile = "gate"

[test.profiles.gate]
certifies = "complete"
sweeps = ["default"]
EOF
cp plain.toml scripted.toml
cat >> scripted.toml <<'EOF'

[[script_check]]
name = "edit-pre-clippy"
command = "sh edit.sh pre-clippy"
expect = "edit: ok"
writes = true

[[script_check]]
name = "edit-pre-test"
command = "sh edit.sh pre-test"
expect = "edit: ok"
writes = true
stage = "pre-test"

[[script_check]]
name = "edit-background"
command = "sh edit.sh background"
expect = "edit: ok"
writes = true
stage = "background"
EOF
cp doctest-off.toml member/Cargo.toml
cp scripted.toml brokkr.toml
git add -A

fail=0
summary=""

# Run the gate with the edit made at $1, and assert exit code $3 and the jq
# filter $4 on the summary.
scenario() {
  local at="$1" desc="$2" want="$3" filter="$4" rc=0 got
  echo "=== $desc ==="
  cp doctest-off.toml member/Cargo.toml
  rm -f pre-test-ran
  # A build script runs in clippy. With no script check after it, nothing
  # plans again before the last look.
  if [ "$at" = build-script ]; then
    cp plain.toml brokkr.toml
  else
    cp scripted.toml brokkr.toml
  fi
  SMOKE_EDIT_AT="$at" "$brokkr_bin" check --gate --json > check.stdout 2> check.stderr || rc=$?
  cat check.stdout check.stderr
  summary="$(tail -n 1 check.stdout)"
  got="$(printf '%s' "$summary" | jq -r "$filter" 2>/dev/null)" || got="jq error"
  if [ "$rc" -eq "$want" ] && [ "$got" = "true" ]; then
    echo "ok   $desc"
  else
    echo "FAIL $desc: exit $rc (want $want), jq '$filter' => '$got' (summary: $summary)"
    fail=1
  fi
}

ran='(.doctests.observed.carriers | length) == 1 and .doctests.observed.carriers[0].streams >= 1
  and (.sweeps | index("default (doctests)")) != null'
none='(.doctests.observed.carriers | length) == 0'

scenario never "no edit: nothing owes doctests" 0 ".failed_phase == null and $none"
scenario pre-clippy "a pre-clippy edit runs the example" 1 ".failed_phase == \"test\" and $ran"
scenario pre-test "a pre-test edit runs the example" 1 ".failed_phase == \"test\" and $ran"

for at in background build-script; do
  scenario "$at" "a $at edit is refused" 1 '.failed_phase == "prepare"'
  if grep -q "added default (doctests)" check.stdout check.stderr; then
    echo "ok   the refusal names the lane"
  else
    echo "FAIL the refusal names the lane"
    fail=1
  fi
done

# The rerun the refusal asks for: the workspace now starts out edited.
cp doctest-on.toml doctest-off.toml
export SMOKE_DOC_OK=1
scenario build-script "the rerun certifies with the carrier" 0 ".failed_phase == null and $ran"
scenario pre-test "an edit that changes nothing certifies too" 0 ".failed_phase == null and $ran"
if grep -q "planned again" check.stdout; then
  echo "FAIL an unchanged workspace is announced as planned again"
  fail=1
else
  echo "ok   an unchanged workspace is not announced"
fi

if [ "$fail" -eq 0 ]; then
  echo "smoke: all scenarios passed"
  cd -- "$scripts"
  bash smoke-fixture.sh --passed "$smoke"
else
  echo "smoke: kept $smoke" >&2
fi
exit $fail
