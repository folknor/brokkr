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
resolve = "workspace"

[[check]]
name = "scoped"
resolve = "${2:-workspace}"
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

# An alone sweep resolves each selected member separately. After a partial
# match the remaining members reach cargo by name.
config 'packages = ["fo*", "tool@0.1"]' alone
reached='.failed_phase == null and (.sweeps | index("scoped")) != null'
scenario "a -p glob over an alone sweep" 0 "$reached" -p foo -p '*'
config 'packages = ["foo@1.2.3"]'
scenario "a -p glob the sweep admits in part" 0 "$reached" -p '*'
if grep -q "eligible with -p foo" check.stdout; then
  echo "ok   the admitted member is named by its package name"
else
  echo "FAIL the admitted member is named by its package name"
  fail=1
fi

for operand in foo foo@1.2.3 'fo*'; do
  config "test_exclude_packages = [\"$operand\"]"
  scenario "test_exclude_packages = $operand leaves no library to test" 0 \
    ".failed_phase == null and ($carried | not)" --gate
done

# A bad feature in the second sweep must stop a named test before the
# first sweep builds. The build script records whether compilation began.
cat > foo/build.rs <<'EOF'
fn main() {
    std::fs::write("built", "yes").expect("write build marker");
}
EOF
config 'packages = ["foo"]
features = ["foo/missing"]'
if "$brokkr_bin" test --debug -p foo doubles > named.log 2>&1 ||
   ! grep -q 'missing' named.log || [ -e foo/built ]; then
  cat named.log
  echo "FAIL expected the missing feature to stop both builds"
  fail=1
fi
rm foo/build.rs

# Only the lender asks for ffi. Production code never calls halve, so the
# member check cannot catch the test's undeclared dependency on that feature.
mkdir -p lender/src
sed -i 's/"foo", "tool"/"foo", "tool", "lender"/' Cargo.toml
cat > lender/Cargo.toml <<'EOF'
[package]
name = "lender"
version = "0.1.0"
edition = "2021"

[dependencies]
foo = { path = "../foo", features = ["ffi"] }
EOF
touch lender/src/lib.rs
cat >> tool/Cargo.toml <<'EOF'

[dev-dependencies]
foo = { path = "../foo" }
EOF
cat >> tool/src/main.rs <<'EOF'

#[test]
fn needs_ffi() {
    assert_eq!(foo::halve(4), 2);
}
EOF
git add Cargo.toml lender tool
config 'packages = ["tool"]'
scenario "workspace lends ffi to tool's test" 0 '.failed_phase == null' -p tool
config 'packages = ["tool"]' alone
scenario "alone catches the missing feature in tool's test" 1 \
  '.failed_phase == "clippy"' -p tool
if ! grep -q 'cannot find function .*halve' check.stdout check.stderr; then
  echo "FAIL expected a diagnostic for the missing halve function"
  fail=1
fi

if "$brokkr_bin" test -p tool > alone.log 2>&1 ||
   ! grep -q 'cannot find function .*halve' alone.log; then
  cat alone.log
  echo "FAIL expected the test build itself to require ffi"
  fail=1
fi

if [ "$fail" -eq 0 ]; then
  echo "smoke: all scenarios passed"
  cd -- "$scripts"
  bash smoke-fixture.sh --passed "$smoke"
else
  echo "smoke: kept $smoke" >&2
fi
exit $fail
