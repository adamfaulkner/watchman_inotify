#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ART_DIR="$ROOT_DIR/artifacts/benchmarks"
RUN_ID="$(date +%Y%m%d-%H%M%S)"
RUN_DIR="$ART_DIR/$RUN_ID"

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "missing required command: $1" >&2
    exit 1
  fi
}

mk_workload() {
  local repo_dir="$1"
  local files="${2:-2000}"
  mkdir -p "$repo_dir"
  for i in $(seq 1 "$files"); do
    printf 'file %s\n' "$i" >"$repo_dir/file-$i.txt"
  done
}

bench_baseline() {
  mkdir -p "$RUN_DIR"
  require_cmd watchman
  local out="$RUN_DIR/baseline.json"
  local repo="$RUN_DIR/repo-baseline"
  local sock="$RUN_DIR/watchman.sock"
  local statefile="$RUN_DIR/watchman.state"
  local statedir="$RUN_DIR/watchman-statedir"
  mkdir -p "$statedir"
  mk_workload "$repo" 2000

  # Baseline process-level startup+query timing as an initial benchmark.
  WATCHMAN_TEST_STATE_DIR="$statedir" /usr/bin/time -v watchman --no-site-spawner --no-save-state --unix-listener-path="$sock" --statefile="$statefile" --foreground --logfile="$RUN_DIR/watchman.log" >"$RUN_DIR/watchman.stdout" 2>"$RUN_DIR/watchman.time" &
  local pid=$!
  sleep 1

  WATCHMAN_TEST_STATE_DIR="$statedir" watchman --no-site-spawner -j --unix-listener-path="$sock" <<JSON >"$RUN_DIR/watchman.query"
["watch-project", "$repo"]
JSON
  WATCHMAN_TEST_STATE_DIR="$statedir" watchman --no-site-spawner -j --unix-listener-path="$sock" <<JSON >>"$RUN_DIR/watchman.query"
["query", "$repo", {"fields":["name"], "since":"n:bench"}]
JSON

  kill "$pid" || true
  wait "$pid" || true

  cat >"$out" <<JSON
{
  "runner": "baseline",
  "watchman_time_file": "$(basename "$RUN_DIR/watchman.time")",
  "query_file": "$(basename "$RUN_DIR/watchman.query")",
  "notes": "Initial benchmark stub; will expand with latency percentiles and accuracy metrics"
}
JSON

  echo "[bench] baseline output: $out"
}

bench_candidate() {
  mkdir -p "$RUN_DIR"
  local out="$RUN_DIR/candidate.json"
  local repo="$RUN_DIR/repo-candidate"
  mk_workload "$repo" 2000

  cargo build --manifest-path "$ROOT_DIR/Cargo.toml" >/dev/null

  /usr/bin/time -v "$ROOT_DIR/target/debug/watchman-fanotify" --socket "$RUN_DIR/candidate.sock" >"$RUN_DIR/candidate.stdout" 2>"$RUN_DIR/candidate.time" &
  local pid=$!
  sleep 1

  python3 - <<'PY' "$RUN_DIR/candidate.sock" "$repo" >"$RUN_DIR/candidate.query"
import json
import socket
import sys

sock_path = sys.argv[1]
repo = sys.argv[2]

client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
client.connect(sock_path)

def send(cmd):
    client.sendall((json.dumps(cmd) + "\n").encode())
    return client.recv(65536).decode().strip()

print(send(["version"]))
print(send(["watch-project", repo]))
client.close()
PY

  kill "$pid" || true
  wait "$pid" || true

  cat >"$out" <<JSON
{
  "runner": "candidate",
  "candidate_time_file": "$(basename "$RUN_DIR/candidate.time")",
  "query_file": "$(basename "$RUN_DIR/candidate.query")",
  "notes": "Initial benchmark stub; will expand with multi-run perf/memory/accuracy metrics"
}
JSON

  echo "[bench] candidate output: $out"
}

compare_runs() {
  local latest
  latest="$(ls -1dt "$ART_DIR"/* 2>/dev/null | head -n1 || true)"
  if [[ -z "$latest" ]]; then
    echo "no benchmark runs found in $ART_DIR" >&2
    exit 1
  fi

  local out="$latest/summary.md"
  {
    echo "# Benchmark Summary"
    echo
    echo "Run: $(basename "$latest")"
    echo
    if [[ -f "$latest/baseline.json" ]]; then
      echo "- baseline: present"
    else
      echo "- baseline: missing"
    fi
    if [[ -f "$latest/candidate.json" ]]; then
      echo "- candidate: present"
    else
      echo "- candidate: missing"
    fi
    echo
    echo "This is a scaffold summary. Add parsed RSS/query-latency/accuracy deltas in the next iteration."
  } >"$out"

  echo "[bench] wrote $out"
}

case "${1:-run-all}" in
  run-baseline)
    bench_baseline
    ;;
  run-candidate)
    bench_candidate
    ;;
  run-all)
    bench_baseline
    bench_candidate
    compare_runs
    ;;
  compare)
    compare_runs
    ;;
  *)
    echo "usage: $0 {run-baseline|run-candidate|run-all|compare}" >&2
    exit 2
    ;;
esac
