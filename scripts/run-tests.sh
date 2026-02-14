#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

mode="${1:-fast}"

run_optional_test() {
  local test_name="$1"
  local test_file="tests/${test_name}.rs"
  if [[ -f "$test_file" ]]; then
    echo "[run-tests] running integration test: ${test_name}"
    cargo test --test "$test_name" -- --ignored
  else
    echo "[run-tests] skipping ${test_name} (missing ${test_file})"
  fi
}

case "$mode" in
  fmt)
    cargo fmt --all --check
    ;;
  lint)
    cargo clippy --all-targets --all-features -- -D warnings
    ;;
  fast)
    cargo test
    ;;
  e2e)
    run_optional_test "jj_e2e"
    ;;
  backend)
    run_optional_test "linux_backend"
    ;;
  stress)
    run_optional_test "stress"
    ;;
  all)
    "$0" fmt
    "$0" lint
    "$0" fast
    "$0" e2e
    "$0" backend
    "$0" stress
    ;;
  *)
    echo "usage: $0 {fmt|lint|fast|e2e|backend|stress|all}" >&2
    exit 2
    ;;
esac
