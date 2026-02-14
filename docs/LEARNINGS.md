# watchman-fanotify: Learnings So Far

Date: 2026-02-14

## Goal and framing

We are building a Watchman-compatible daemon for `jj` that uses the `watcher`
stack on Linux, with fanotify as the preferred backend where possible.

Primary success criterion: `jj` can use this daemon via existing Watchman
integration without correctness regressions, while improving behavior on large
repos.

## What has been implemented

The core plan phases are implemented through phase 5:

1. Protocol and compatibility foundation
- JSON and BSER request handling implemented.
- Command routing implemented for `version`, `watch-project`, `query`,
  `trigger-list`, `trigger`, `trigger-del`, and `debug-status`.
- Upstream fixture capture and fixture-based compatibility tests added.

2. Daemon/client semantics
- Unix socket daemon lifecycle implemented.
- Client mode (`-j`) implemented with auto-spawn behavior and reconnect flow,
  matching expected Watchman-style client/server ergonomics.

3. Watch ingestion and incremental state
- `watcher` integration added with per-root watcher workers.
- Event normalization and internal-path filtering (`.git`, `.jj`, internal state
  file) implemented.
- Incremental query semantics (`since`) implemented with deterministic output.
- Fresh-instance behavior implemented for unknown/invalid clocks.
- Query-time full scan fallback removed for normal incremental operation.

4. Trigger semantics for `jj`
- Trigger CRUD (`trigger-list`, `trigger`, `trigger-del`) implemented.
- Idempotent trigger re-registration behavior implemented for
  `jj-background-monitor`.
- Trigger execution remains intentionally compatibility-focused (metadata and API
  behavior first).

5. Reliability/observability
- Watcher supervision with restart backoff implemented.
- Structured diagnostics and runtime counters exposed (`debug-status`).
- Bounded-memory policies implemented (history/cursors/trigger limits).
- Stress tests and restart-gap e2e coverage added.

## Test strategy now in place

Repeatable test execution exists in `Makefile`:
- `make test-fast`
- `make test-e2e`
- `make test-backend`
- `make test-stress`
- `make test-all`

Key test coverage in `tests/`:
- `jj_e2e.rs` for end-to-end `jj`-relevant compatibility, including filename
  assertions.
- `client_server_semantics.rs` for client auto-spawn and daemon interactions.
- `restart_gap_e2e.rs` for restart behavior and post-restart query semantics.
- `phase3_query_semantics.rs` and `phase4_trigger_semantics.rs` for incremental
  and trigger correctness.
- `protocol_fixtures.rs` and `upstream_watchman_fixtures.rs` for protocol
  contract checks.
- `stress.rs` for bounded-memory and churn-oriented checks.

## Benchmark harness and measurements

Benchmark script: `scripts/bench_jj_relevant.py`

Current harness measures operations most likely to influence `jj` fsmonitor
latency characteristics:
- `watch_project_ms`
- `first_query_ms`
- steady incremental query latency
- post-churn incremental query latency
- restart-gap query behavior and fresh-instance semantics
- delta counts

### 1M file backend comparison (recorded)

From `artifacts/benchmarks/jjrel-1m-backend-summary.md`:

- Baseline `watch-project`: 9038.703 ms
- Fanotify `watch-project`: 3221.710 ms
- Inotify `watch-project`: 3269.589 ms
- Warthog `watch-project`: 3278.283 ms

- Baseline steady incremental query: 33.699 ms
- Fanotify steady incremental query: 0.433 ms
- Inotify steady incremental query: 0.524 ms
- Warthog steady incremental query: 0.439 ms

- Restart-gap query (`is_fresh_instance`) was `true` for all backends in that
  run; restart-gap delta counts differed by backend/run context.

Backend detection in that benchmark run:
- fanotify run detected `fanotify`
- inotify run detected `inotify-fallback`
- warthog run reported `unknown` (expected with current FD-based detector)

### 50M-path experiment (timeboxed)

From `artifacts/benchmarks/rss-50m-summary.md`:

- Dataset was 50 hardlinked shards of a 1M-file tree (50M path entries, not
  50M unique inodes).
- 120s `watch-project` timeout used.
- All backends timed out in this setup.

RSS at timeout (KB):
- baseline: 2,769,388
- fanotify: 1,705,848
- inotify: 2,562,624
- warthog: 2,606,956

Important caveat: these are timeboxed snapshots during incomplete watch-project,
not full steady-state completion numbers.

## Key technical learnings

1. Fanotify privilege model matters
- On this system, fanotify required elevated privileges/capabilities; non-root
  execution fell back to inotify-like behavior.
- For true fanotify benchmarking, daemon execution as root (or equivalent
  capability setup) was necessary.

2. Full-rescan behavior dominates risk to `jj` latency
- Incremental correctness and continuity across restarts are the dominant
  factors for avoiding expensive re-walk behavior.
- We focused benchmark metrics on operations that proxy this path rather than a
  synthetic `jj st` macro-benchmark.

3. Accuracy bugs were found and fixed during benchmarking
- We identified and fixed benchmark/accounting correctness issues.
- Internal state file leakage into change results was fixed by filtering.

4. Persistence is a tradeoff
- Persistence continuity helps restart semantics.
- JSON persistence has overhead and is not ideal at large scale.
- Persistence was made optional (`WATCHMAN_FANOTIFY_PERSIST_STATE`) to allow
  cleaner large-repo benchmarking while a better persistence format is designed.

5. Baseline and candidate continuity behavior differ because architecture differs
- Upstream Watchman has mature continuity/indexing strategies.
- Candidate continuity currently depends on simpler persisted per-root state and
  bounded history/cursor behavior; this explains some restart behavior gaps and
  variability.

## Progress history (recent commits)

Recent milestones on `main`:
- `64078b8` bootstrap daemon, protocol, tests, benchmark harness
- `9755411` BSER support + jj e2e coverage
- `ae55615` upstream protocol fixtures + persistent incremental state
- `c04b702` phase 2/3 watcher supervision + query semantics tests
- `13c23d1` phase 4 trigger metadata/idempotency
- `f57dbae` phase 5 observability, bounds, stress gates
- `77f2211` expanded jj e2e coverage for filename deltas
- `683e939` client auto-spawn semantics + correctness gaps
- `85c2284` benchmark scale parameterization + release candidate runs
- `fcc0dc8` benchmark accuracy fixes + internal state file filtering
- `62b90d1` optional state persistence for large-repo benchmarking

## Current practical stance

For 1M-scale benchmarking and correctness work, the project is in a usable
state for `jj`-relevant compatibility testing and backend comparisons.

For production confidence at multi-million-file scale, remaining work is mostly
in continuity/persistence design and broader repeated benchmark matrices
(medians, tails, and failure-mode scenarios).
