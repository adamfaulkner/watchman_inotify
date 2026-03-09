#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ART_DIR="$ROOT_DIR/artifacts/benchmarks"
RUN_ID="$(date +%Y%m%d-%H%M%S)"
RUN_DIR="$ART_DIR/$RUN_ID"
BENCH_FILE_COUNT="${BENCH_FILE_COUNT:-2000}"
BENCH_CANDIDATE_USE_SUDO="${BENCH_CANDIDATE_USE_SUDO:-0}"
BENCH_CANDIDATE_PERSIST_STATE="${BENCH_CANDIDATE_PERSIST_STATE:-1}"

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
  printf '{}\n' >"$repo_dir/.watchmanconfig"
  for i in $(seq 1 "$files"); do
    printf 'file %s\n' "$i" >"$repo_dir/file-$i.txt"
  done
}

proc_rss_kb() {
  local pid="$1"
  ps -o rss= -p "$pid" | tr -d ' '
}

resolve_daemon_pid() {
  local root_pid="$1"
  local name_hint="$2"
  python3 - <<'PY' "$root_pid" "$name_hint"
import os
import sys

root = int(sys.argv[1])
hint = sys.argv[2]

children = {}
for pid in filter(str.isdigit, os.listdir('/proc')):
    try:
        with open(f'/proc/{pid}/stat', 'r', encoding='utf-8') as f:
            st = f.read().split()
        ppid = int(st[3])
    except Exception:
        continue
    children.setdefault(ppid, []).append(int(pid))

desc = []
q = [root]
while q:
    p = q.pop(0)
    for c in children.get(p, []):
        desc.append(c)
        q.append(c)

candidates = [root] + desc
named = []
for p in candidates:
    try:
        with open(f'/proc/{p}/comm', 'r', encoding='utf-8') as f:
            name = f.read().strip()
    except Exception:
        continue
    if hint in name:
        named.append(p)

if named:
    print(named[-1])
else:
    print(root)
PY
}

json_int() {
  local v="${1:-0}"
  if [[ -z "$v" ]]; then
    echo 0
  else
    echo "$v"
  fi
}

count_expected_items() {
  local repo="$1"
  find "$repo" -type f ! -name '.watchman-fanotify-state.json' | wc -l | tr -d ' '
}

baseline_query_names() {
  local sock="$1"
  local statedir="$2"
  local repo="$3"
  WATCHMAN_TEST_STATE_DIR="$statedir" watchman --no-site-spawner -j --unix-listener-path="$sock" <<JSON
["query", "$repo", {"fields":["name"]}]
JSON
}

candidate_query_names() {
  local sock="$1"
  local repo="$2"
  python3 - <<'PY' "$sock" "$repo"
import json
import socket
import sys

sock_path = sys.argv[1]
repo = sys.argv[2]

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall((json.dumps(["query", repo, {"fields": ["name"]}]) + "\n").encode())
chunks = []
while True:
    data = s.recv(64 * 1024)
    if not data:
        break
    chunks.append(data)
    if b"\n" in data:
        break
resp = b"".join(chunks).decode().strip()
print(resp)
s.close()
PY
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
  mk_workload "$repo" "$BENCH_FILE_COUNT"

  WATCHMAN_TEST_STATE_DIR="$statedir" watchman --no-site-spawner --no-save-state --unix-listener-path="$sock" --statefile="$statefile" --foreground --logfile="$RUN_DIR/watchman.log" >"$RUN_DIR/watchman.stdout" 2>&1 &
  local pid_wrap=$!
  sleep 1

  local pid
  pid="$(resolve_daemon_pid "$pid_wrap" "watchman")"
  local rss_kb="$(proc_rss_kb "$pid")"
  echo "[\"watch-project\", \"$repo\"]" >"$RUN_DIR/watch-project.request.json"
  local t0 t1 watch_ms query_ms
  t0="$(date +%s%N)"
  WATCHMAN_TEST_STATE_DIR="$statedir" watchman --no-site-spawner -j --unix-listener-path="$sock" <"$RUN_DIR/watch-project.request.json" >"$RUN_DIR/watchman.watch-project.json"
  t1="$(date +%s%N)"
  watch_ms=$(((t1 - t0) / 1000000))
  python3 - <<'PY' "$RUN_DIR/watchman.watch-project.json"
import json
import sys
with open(sys.argv[1], 'r', encoding='utf-8') as f:
    data = json.load(f)
if "error" in data:
    raise SystemExit(f"watchman watch-project failed: {data['error']}")
PY

  t0="$(date +%s%N)"
  baseline_query_names "$sock" "$statedir" "$repo" >/dev/null
  t1="$(date +%s%N)"
  query_ms=$(((t1 - t0) / 1000000))

  baseline_query_names "$sock" "$statedir" "$repo" >"$RUN_DIR/watchman.query"

  local expected_count
  expected_count="$(count_expected_items "$repo")"
  local reported_count
  reported_count="$(python3 - <<'PY' "$RUN_DIR/watchman.query"
import json
import sys
with open(sys.argv[1], 'r', encoding='utf-8') as f:
    data = json.load(f)
files = data.get('files', [])
print(len(files))
PY
)"

  kill "$pid_wrap" || true
  wait "$pid_wrap" || true

  cat >"$out" <<JSON
{
  "runner": "baseline",
  "rss_kb": $(json_int "$rss_kb"),
  "watch_project_ms": $(json_int "$watch_ms"),
  "query_ms": $(json_int "$query_ms"),
  "expected_item_count": $(json_int "$expected_count"),
  "reported_item_count": $(json_int "$reported_count"),
  "accuracy_ratio": $(python3 - <<'PY' "$expected_count" "$reported_count"
import sys
expected = int(sys.argv[1])
reported = int(sys.argv[2])
if expected == 0:
    print("1.0")
else:
    print(f"{reported/expected:.6f}")
PY
)
}
JSON

  echo "[bench] baseline output: $out"
}

bench_candidate() {
  mkdir -p "$RUN_DIR"
  local out="$RUN_DIR/candidate.json"
  local repo="$RUN_DIR/repo-candidate"
  local sock="$RUN_DIR/candidate.sock"
  mk_workload "$repo" "$BENCH_FILE_COUNT"

  cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml" >/dev/null

  local -a candidate_cmd=("$ROOT_DIR/target/release/watchman-fanotify" "--socket" "$sock")
  if [[ "$BENCH_CANDIDATE_USE_SUDO" == "1" ]]; then
    candidate_cmd=(
      sudo -n env
      "WATCHMAN_FANOTIFY_PERSIST_STATE=$BENCH_CANDIDATE_PERSIST_STATE"
      "${candidate_cmd[@]}"
    )
  fi
  if [[ "$BENCH_CANDIDATE_USE_SUDO" == "1" ]]; then
    "${candidate_cmd[@]}" >"$RUN_DIR/candidate.stdout" 2>&1 &
  else
    WATCHMAN_FANOTIFY_PERSIST_STATE="$BENCH_CANDIDATE_PERSIST_STATE" \
      "${candidate_cmd[@]}" >"$RUN_DIR/candidate.stdout" 2>&1 &
  fi
  local pid_wrap=$!
  sleep 1
  if [[ "$BENCH_CANDIDATE_USE_SUDO" == "1" ]]; then
    sudo -n chmod 666 "$sock"
  fi

  local pid
  pid="$(resolve_daemon_pid "$pid_wrap" "watchman-fanoti")"
  local rss_kb="$(proc_rss_kb "$pid")"

  local t0 t1 watch_ms query_ms
  t0="$(date +%s%N)"
  python3 - <<'PY' "$sock" "$repo" >"$RUN_DIR/candidate.watch-project.json"
import json
import socket
import sys
sock_path = sys.argv[1]
repo = sys.argv[2]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall((json.dumps(["watch-project", repo]) + "\n").encode())
resp = s.recv(1024 * 1024).decode().strip()
print(resp)
s.close()
PY
  t1="$(date +%s%N)"
  watch_ms=$(((t1 - t0) / 1000000))
  python3 - <<'PY' "$RUN_DIR/candidate.watch-project.json"
import json
import sys
with open(sys.argv[1], 'r', encoding='utf-8') as f:
    data = json.load(f)
if "error" in data:
    raise SystemExit(f"candidate watch-project failed: {data['error']}")
PY

  # Let watcher-rs settle before querying to reduce startup skew.
  sleep 1
  t0="$(date +%s%N)"
  candidate_query_names "$sock" "$repo" >/dev/null
  t1="$(date +%s%N)"
  query_ms=$(((t1 - t0) / 1000000))

  candidate_query_names "$sock" "$repo" >"$RUN_DIR/candidate.query"

  local expected_count
  expected_count="$(count_expected_items "$repo")"
  local reported_count
  reported_count="$(python3 - <<'PY' "$RUN_DIR/candidate.query"
import json
import sys
with open(sys.argv[1], 'r', encoding='utf-8') as f:
    data = json.load(f)
files = data.get('files', [])
print(len(files))
PY
)"

  kill "$pid_wrap" || true
  wait "$pid_wrap" || true

  cat >"$out" <<JSON
{
  "runner": "candidate",
  "rss_kb": $(json_int "$rss_kb"),
  "watch_project_ms": $(json_int "$watch_ms"),
  "query_ms": $(json_int "$query_ms"),
  "expected_item_count": $(json_int "$expected_count"),
  "reported_item_count": $(json_int "$reported_count"),
  "accuracy_ratio": $(python3 - <<'PY' "$expected_count" "$reported_count"
import sys
expected = int(sys.argv[1])
reported = int(sys.argv[2])
if expected == 0:
    print("1.0")
else:
    print(f"{reported/expected:.6f}")
PY
)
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
  python3 - <<'PY' "$latest" "$out"
import json
import pathlib
import sys

run_dir = pathlib.Path(sys.argv[1])
out = pathlib.Path(sys.argv[2])

baseline_path = run_dir / "baseline.json"
candidate_path = run_dir / "candidate.json"

baseline = json.loads(baseline_path.read_text()) if baseline_path.exists() else None
candidate = json.loads(candidate_path.read_text()) if candidate_path.exists() else None

def pct_delta(base, cand):
    if base in (None, 0):
        return "n/a"
    return f"{((cand - base) / base) * 100:.2f}%"

lines = ["# Benchmark Summary", "", f"Run: {run_dir.name}", ""]

if baseline is None or candidate is None:
    lines.append("- baseline or candidate result missing")
else:
    metrics = [
        ("rss_kb", "RSS (KB)"),
        ("watch_project_ms", "watch-project latency (ms)"),
        ("query_ms", "query latency (ms)"),
        ("accuracy_ratio", "accuracy ratio (reported/expected)"),
    ]
    lines.extend([
        "| Metric | Baseline | Candidate | Delta (candidate-baseline) |",
        "|---|---:|---:|---:|",
    ])
    for key, label in metrics:
        b = baseline.get(key)
        c = candidate.get(key)
        lines.append(f"| {label} | {b} | {c} | {pct_delta(b, c)} |")

out.write_text("\n".join(lines) + "\n")
print(f"[bench] wrote {out}")
PY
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
