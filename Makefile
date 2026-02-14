.PHONY: help fmt lint test-fast test-e2e test-backend test-stress test-all ci bench bench-baseline bench-candidate bench-compare

help:
	@echo "Targets:"
	@echo "  make fmt           - check formatting"
	@echo "  make lint          - run clippy with warnings as errors"
	@echo "  make test-fast     - run default cargo test suite"
	@echo "  make test-e2e      - run jj integration test (if scaffolded)"
	@echo "  make test-backend  - run Linux backend test (if scaffolded)"
	@echo "  make test-stress   - run stress/perf test (if scaffolded)"
	@echo "  make test-all      - run all test suites"
	@echo "  make ci            - alias for test-all"
	@echo "  make bench         - run baseline+candidate benchmark suite"
	@echo "  make bench-baseline - run benchmark against upstream watchman"
	@echo "  make bench-candidate - run benchmark against watchman-fanotify"
	@echo "  make bench-compare - compare latest benchmark outputs"

fmt:
	./scripts/run-tests.sh fmt

lint:
	./scripts/run-tests.sh lint

test-fast:
	./scripts/run-tests.sh fast

test-e2e:
	./scripts/run-tests.sh e2e

test-backend:
	./scripts/run-tests.sh backend

test-stress:
	./scripts/run-tests.sh stress

test-all:
	./scripts/run-tests.sh all

ci: test-all

bench:
	./scripts/bench.sh run-all

bench-baseline:
	./scripts/bench.sh run-baseline

bench-candidate:
	./scripts/bench.sh run-candidate

bench-compare:
	./scripts/bench.sh compare
