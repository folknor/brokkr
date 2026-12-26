#!/usr/bin/env bash
# Smoke test: sweeps whose package operands are package ID specs and globs.
#
# Cargo reads `packages` and `test_exclude_packages` as `-p` and `--exclude`
# operands, so `foo@1.2.3` and `fo*` select packages as `foo` does. brokkr has
# to read them the same way wherever it asks which packages a sweep selects.
#
# Generates a throwaway workspace under scratch/operand-smoke.* with a library
# whose doc example fails under one feature, and a member with no library. A
# complete claim must run that example for the build that has the feature,
# however the entry spells the package. It must owe nothing for a sweep that
# excludes every library. Requires `jq`.
#
# The binary under test is `$BROKKR_BIN` (default: `brokkr` on PATH). Run from
# the brokkr repo root:
#
#   bash scripts/smoke-package-operands.sh
#   BROKKR_BIN=/path/to/brokkr bash scripts/smoke-package-operands.sh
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
smoke="$(bash "$scripts/smoke-fixture.sh" operand)"
cd -- "${smoke:?missing fixture path}"
mkdir -p foo/src tool/src

cat > Cargo.toml <<'EOF'
[workspace]
members = ["foo", "tool"]
resolver = "2"
EOF

cat > foo/Cargo.toml <<'EOF'
[package]
name = "foo"
version = "1.2.3"
edition = "2021"

[features]
ffi = []
EOF

cat > foo/src/lib.rs <<'EOF'
/// Doubles.
///
/// ```
/// assert_eq!(foo::double(2), 4);
/// ```
pub fn double(x: u64) -> u64 {
    x * 2
}

/// Halves, wrongly documented.
///
/// ```
/// assert_eq!(foo::halve(4), 3);
/// ```
#[cfg(feature = "ffi")]
pub fn halve(x: u64) -> u64 {
    x / 2
}

#[cfg(test)]
mod tests {
    #[test]
    fn doubles() {
        assert_eq!(super::double(2), 4);
    }
}
EOF

cat > tool/Cargo.toml <<'EOF'
[package]
name = "tool"
version = "0.1.0"
edition = "2021"
EOF

cat > tool/src/main.rs <<'EOF'
fn main() {}

#[cfg(test)]
mod tests {
    #[test]
    fn runs() {
        super::main();
    }
}
EOF

# The config of one scenario: the workspace sweep, then the entry in $1.
config() {
  cat > brokkr.toml <<EOF
project = "brokkr"

[[check]]
name = "default"

[[check]]
name = "scoped"
$1

[test]
gate_profile = "gate"

[test.profiles.gate]
certifies = "complete"
sweeps = ["default", "scoped"]
EOF
}
config ''
git add -A

fail=0

# Run check with the arguments after $3, and assert exit code $2 and the jq
# filter $3 on the summary.
scenario() {
  local desc="$1" want="$2" filter="$3" rc=0 got summary
  shift 3
  echo "=== $desc ==="
  "$brokkr_bin" check --json "$@" > check.stdout 2> check.stderr || rc=$?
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

carried='(.sweeps | index("scoped (doctests)")) != null'
for operand in foo foo@1.2.3 foo@1 'fo*' "path+file://$PWD/foo#1.2.3"; do
  config "packages = [\"$operand\"]
features = [\"ffi\"]"
  scenario "packages = $operand owes the feature's doctests" 1 \
    ".failed_phase == \"test\" and $carried" --gate
  scenario "-p foo reaches packages = $operand" 0 \
    '.failed_phase == null and (.sweeps | index("scoped")) != null' -p foo
done

# A package-mode lane runs one resolution per member a `-p` glob selects, and a
# glob the rules split reaches cargo as the package IDs of what is left.
config 'packages = ["fo*", "tool@0.1"]
feature_unification = "package"'
reached='.failed_phase == null and (.sweeps | index("scoped")) != null'
scenario "a -p glob over a package-mode sweep" 0 "$reached" -p foo -p '*'
config 'packages = ["foo@1.2.3"]'
scenario "a -p glob the sweep admits in part" 0 "$reached" -p '*'
if grep -q "eligible with -p path+file://$PWD/foo#1.2.3" check.stdout; then
  echo "ok   the admitted member is named by its package ID"
else
  echo "FAIL the admitted member is named by its package ID"
  fail=1
fi

for operand in foo foo@1.2.3 'fo*'; do
  config "test_exclude_packages = [\"$operand\"]"
  scenario "test_exclude_packages = $operand leaves no library to test" 0 \
    ".failed_phase == null and ($carried | not)" --gate
done

if [ "$fail" -eq 0 ]; then
  echo "smoke: all scenarios passed"
  cd -- "$scripts"
  bash smoke-fixture.sh --passed "$smoke"
else
  echo "smoke: kept $smoke" >&2
fi
exit $fail
