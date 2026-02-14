# watchman-fanotify

A Watchman-compatible server focused on `jj` fsmonitor use-cases, backed by the
`watcher` project so Linux can use `fanotify` instead of per-file `inotify`
watch registrations.

## Why this exists

`jj` currently integrates with Watchman and explicitly warns that large repos can
hit inotify limits. This project aims to keep the existing `jj` integration path
(`fsmonitor.backend = "watchman"`) while replacing the watch backend with
`watcher`'s Linux adapter selection (fanotify-first where available).

## Current status

Scaffolded project with an implementation plan in `PLAN.md`.

## Running tests repeatedly

Use `make` targets for consistent local and CI execution:

- `make test-fast`
- `make test-e2e`
- `make test-backend`
- `make test-stress`
- `make test-all`
- `make bench`

`make test-all` runs format and lint checks first.

## Initial scope

- Linux-only first target
- Compatibility with `jj` watchman client behavior in `jj/lib/src/fsmonitor.rs`
- Minimum command surface to support:
- `watch-project` / root resolution
- `query` (with `since` clocks and file list)
- `trigger-list`
- `trigger` registration
- `trigger-del`

## Non-goals for phase 1

- Full Watchman feature parity
- Cross-platform support
- Source-control-aware clocks

## Planned architecture

- `src/main.rs`: process entrypoint and runtime bootstrap
- `src/server`: Unix socket server and request dispatch
- `src/protocol`: request/response models (JSON initially; BSER later)
- `src/state`: watch roots, clock state, changed-file index, triggers
- `src/watcher_bridge`: integration with `watcher-c` (or direct C++ shim)

See `PLAN.md` for phases, deliverables, and test strategy.
