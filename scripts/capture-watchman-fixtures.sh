#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$ROOT_DIR/tests/fixtures/upstream-watchman"
TMP_DIR="$(mktemp -d)"
SOCK="$TMP_DIR/watchman.sock"
STATEFILE="$TMP_DIR/watchman.state"
STATEDIR="$TMP_DIR/watchman-statedir"
REPO="$TMP_DIR/repo"
UNWATCHED="$TMP_DIR/unwatched"

mkdir -p "$OUT_DIR" "$STATEDIR" "$REPO" "$UNWATCHED"
printf '{}\n' >"$REPO/.watchmanconfig"
printf 'seed\n' >"$REPO/a.txt"

cleanup() {
  if [[ -n "${WM_PID:-}" ]]; then
    kill "$WM_PID" >/dev/null 2>&1 || true
    wait "$WM_PID" >/dev/null 2>&1 || true
  fi
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

WATCHMAN_TEST_STATE_DIR="$STATEDIR" watchman --no-site-spawner --no-save-state --unix-listener-path="$SOCK" --statefile="$STATEFILE" --foreground --logfile="$TMP_DIR/watchman.log" >"$TMP_DIR/watchman.stdout" 2>&1 &
WM_PID=$!
sleep 1

capture() {
  local name="$1"
  local request="$2"
  printf '%s\n' "$request" >"$OUT_DIR/${name}.request.json"
  WATCHMAN_TEST_STATE_DIR="$STATEDIR" watchman --no-site-spawner -j --unix-listener-path="$SOCK" <<<"$request" >"$OUT_DIR/${name}.response.json"
}

capture "version-ok" '["version"]'
capture "watch-project-ok" "[\"watch-project\", \"$REPO\"]"
capture "query-ok" "[\"query\", \"$REPO\", {\"fields\":[\"name\"]}]"
capture "query-unwatched-error" "[\"query\", \"$UNWATCHED\", {\"fields\":[\"name\"]}]"
capture "trigger-del-unwatched-error" "[\"trigger-del\", \"$UNWATCHED\", \"jj-background-monitor\"]"
capture "unknown-command-error" '["definitely-not-a-command"]'

cat >"$OUT_DIR/manifest.json" <<JSON
{
  "fixtures": [
    {"name": "version-ok", "kind": "ok", "required_keys": ["version"]},
    {"name": "watch-project-ok", "kind": "ok", "required_keys": ["version", "watch"]},
    {"name": "query-ok", "kind": "ok", "required_keys": ["version", "clock", "files"]},
    {"name": "query-unwatched-error", "kind": "error", "required_keys": ["version", "error"]},
    {"name": "trigger-del-unwatched-error", "kind": "error", "required_keys": ["version", "error"]},
    {"name": "unknown-command-error", "kind": "error", "required_keys": ["version", "error"]}
  ]
}
JSON

echo "captured fixtures in $OUT_DIR"
