#!/usr/bin/env bash
# Mutation-tests the merge rules and the limitation state machine, and compares the mutants no
# test catches with scripts/mutants-baseline.txt. Fails on a new survivor and on a baseline
# entry that no longer survives. Needs cargo-mutants and cargo-nextest.
#
#   [MUTANTS_JOBS=4] scripts/mutants-check.sh [output directory]
#
# Each job builds in a copy of its own: about 3 GB of disk apiece.
set -euo pipefail
cd "$(dirname "$0")/.."
out="${1:-target/mutants}"
mkdir -p "$out"

# Exit code 2 means "some were missed", which is what is compared below.
code=0
export CARGO_PROFILE_DEV_DEBUG=none CARGO_PROFILE_TEST_DEBUG=none
cargo mutants --no-shuffle --jobs "${MUTANTS_JOBS:-1}" -f src/model/rfe.rs -f src/usecases/limitation/state.rs \
  --test-tool nextest --timeout 60 -o "$out" --features full -- \
  --lib --test spine_engine --test spine_test_specification --test limitation_state_machine \
  --test conformance --test limitation_both_directions --test energy_guard --test exact_text || code=$?
[ "$code" -eq 0 ] || [ "$code" -eq 2 ] || exit "$code"

# Positions move with every edit; what was mutated does not.
found=$(sed -E 's/^([^:]+):[0-9]+:[0-9]+: /\1: /' "$out/mutants.out/missed.txt" | sort -u)
known=$(grep -v '^#' scripts/mutants-baseline.txt | sed '/^$/d' | sort -u)
if ! diff <(echo "$known") <(echo "$found"); then
  echo "< is in the baseline and is caught now; > survives and is not in the baseline" >&2
  exit 1
fi
echo "✓ every surviving mutant is explained in scripts/mutants-baseline.txt"
