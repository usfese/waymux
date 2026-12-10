#!/usr/bin/env bash
# cargo-tree-guard.sh: dependency-isolation regression guard.
#
# Fail if a paid crate appears anywhere in the public dependency graph.
# A resolution error is a failing check, not evidence of isolation.
set -uo pipefail

PAID=(waymux-api waymux-meter waymux-bridge)
fail=0
tree="$(cargo tree --locked --prefix none)" || exit 1

for crate in "${PAID[@]}"; do
  if matches="$(grep -E "^${crate} v" <<< "$tree")"; then
    echo "REGRESSION: public tree resolves paid crate '$crate':" >&2
    echo "$matches" >&2
    fail=1
  else
    echo "OK: '$crate' is not in the public dependency graph"
  fi
done

if [ "$fail" -ne 0 ]; then
  echo "cargo-tree-guard: FAILED (a paid crate was reintroduced)" >&2
  exit 1
fi
echo "cargo-tree-guard: PASSED (no paid crate in the public graph)"
