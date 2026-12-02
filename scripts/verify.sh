#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"
check_args=()
case "${RWAY_STRICT_BUDGET:-${AIA_SKILLS_STRICT_BUDGET:-0}}" in
  1|true|TRUE|yes|YES) check_args=(--strict) ;;
esac
for arg in "$@"; do
  case "$arg" in
    --strict|--strict-budget) check_args=(--strict) ;;
    *)
      echo "Unknown option: $arg (supported: --strict)" >&2
      exit 2
      ;;
  esac
done

# Prefer the repository's native `rway step` cache when available (and not disabled).
# ITERATION_SPEED_FORCE=1 reruns everything even when cached.
STEP_BIN="${RWAY_STEP_BIN:-}"
if [ -z "$STEP_BIN" ] && [ -x "$REPO_ROOT/skill/bin/rway" ]; then
  STEP_BIN="$REPO_ROOT/skill/bin/rway"
fi

step() {
  local name=$1
  shift
  if [ "${RWAY_STEP_DISABLE:-0}" = "1" ] || [ -z "$STEP_BIN" ] || [ ! -x "$STEP_BIN" ]; then
    "$@"
    return
  fi
  "$STEP_BIN" step --name "rway $name" --exclude 'skill/bin.sha256' --exclude 'skills/*/bin.sha256' --exclude dist \
    --key "python3 --version" --key "cargo --version" -- "$@"
}

step check scripts/check.sh "${check_args[@]}"
step tests python3 scripts/run-tests.py
if [ -f "$REPO_ROOT/scripts/eval-novice.py" ]; then
  step novice python3 scripts/eval-novice.py --scripted
fi
if command -v cargo >/dev/null 2>&1; then
  step workspace-test cargo test --workspace
  step workspace-clippy cargo clippy --workspace -- -D warnings
fi
