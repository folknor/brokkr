#!/usr/bin/env bash
# The private Git workspace of one smoke run, for the shell and Python drivers.
#
#   smoke-fixture.sh NAME          create one; stdout is its path
#   smoke-fixture.sh --passed DIR  remove it, once every scenario passed
#
# A failed or interrupted run keeps its workspace for inspection. Each one
# holds a Cargo target directory, so passing runs do not.
set -euo pipefail

unset CDPATH
root="$(cd -P -- "$(dirname -- "$0")/.." && pwd -P)"

if [[ "$1" == --passed ]]; then
  # Only a workspace this script created, never a path that went missing.
  if [[ ! "$2" =~ ^"$root"/scratch/[a-z-]+-smoke\.[A-Za-z0-9]{8}$ ]]; then
    echo "smoke: '$2' is not a smoke workspace" >&2
    exit 1
  fi
  rm -rf -- "$2"
  exit 0
fi

# Git hooks can export the enclosing repository and its index. Git names the
# variables; the drivers clear the same list for their own commands.
# shellcheck disable=SC2046
unset $(git rev-parse --local-env-vars)
mkdir -p "$root/scratch"
fixture="$(mktemp -d "$root/scratch/$1-smoke.XXXXXXXX")"
echo "smoke: fixture at $fixture" >&2
cd -- "$fixture"
git init -q
top="$(git rev-parse --show-toplevel)"
if [[ ! "$top" -ef . ]]; then
  echo "smoke: git root '$top' differs from '$fixture'" >&2
  exit 1
fi
printf '%s\n' "$fixture"
