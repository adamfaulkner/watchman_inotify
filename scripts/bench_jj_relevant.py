#!/usr/bin/env python3
import argparse
import json
import os
import shutil
import subprocess
import time
from pathlib import Path


def now_ms() -> float:
    return time.perf_counter() * 1000.0


def parse_clock_identity(clock: str) -> dict:
    # clock format: c:<start_time>:<pid>:<root_number>:<ticks>
    if not isinstance(clock, str) or not clock.startswith("c:"):
        return {"raw": clock}
    parts = clock.split(":")
    if len(parts) != 5:
        return {"raw": clock}
    return {
        "raw": clock,
        "start_time": parts[1],
        "pid": parts[2],
        "root_number": parts[3],
        "ticks": parts[4],
    }


def build_child_index() -> dict[int, list[int]]:
    children: dict[int, list[int]] = {}
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            with open(f"/proc/{pid}/stat", "r", encoding="utf-8") as f:
                stat = f.read().split()
            ppid = int(stat[3])
        except Exception:
            continue
        children.setdefault(ppid, []).append(int(pid))
    return children


def resolve_daemon_pid(root_pid: int, name_hint: str) -> int:
    children = build_child_index()
    queue = [root_pid]
    descendants: list[int] = []
    while queue:
        pid = queue.pop(0)
        for child in children.get(pid, []):
            descendants.append(child)
            queue.append(child)

    candidates = [root_pid] + descendants
    named: list[int] = []
    for pid in candidates:
        try:
            with open(f"/proc/{pid}/comm", "r", encoding="utf-8") as f:
                name = f.read().strip()
        except Exception:
            continue
        if name_hint in name:
            named.append(pid)
    return named[-1] if named else root_pid


def stop_pid(pid: int, use_sudo: bool) -> None:
    if pid <= 1:
        return
    cmd = ["kill", str(pid)]
    if use_sudo:
        cmd = ["sudo", "-n"] + cmd
    subprocess.run(cmd, check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(50):
        if not Path(f"/proc/{pid}").exists():
            return
        time.sleep(0.1)
    cmd = ["kill", "-9", str(pid)]
    if use_sudo:
        cmd = ["sudo", "-n"] + cmd
    subprocess.run(cmd, check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def wait_for_socket(sock: Path, timeout_s: float = 10.0) -> None:
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        if sock.exists():
            return
        time.sleep(0.05)
    raise RuntimeError(f"timed out waiting for socket {sock}")


def json_cli_cmd(cmd: list[str], payload: list, env: dict[str, str] | None = None) -> dict:
    proc = subprocess.run(
        cmd,
        input=(json.dumps(payload) + "\n").encode(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(proc.stderr.decode(errors="ignore"))
    return json.loads(proc.stdout.decode())


def baseline_cmd(sock: Path, statedir: Path, payload: list) -> dict:
    env = os.environ.copy()
    env["WATCHMAN_TEST_STATE_DIR"] = str(statedir)
    return json_cli_cmd(
        ["watchman", "--no-site-spawner", "-j", "--unix-listener-path", str(sock)],
        payload,
        env=env,
    )


def candidate_cmd(candidate_bin: Path, sock: Path, payload: list) -> dict:
    return json_cli_cmd(
        [str(candidate_bin), "-j", "--no-spawn", "--socket", str(sock)],
        payload,
    )


def mutate_files(repo: Path, start: int, count: int) -> None:
    for idx in range(start, start + count):
        path = repo / f"file-{idx}.txt"
        path.write_text(f"mutated {idx} {time.time_ns()}\n", encoding="utf-8")


def query_until_min_delta(
    query_fn,
    min_count: int,
    timeout_s: float = 30.0,
    poll_s: float = 0.2,
) -> tuple[dict, float]:
    start = now_ms()
    deadline = time.time() + timeout_s
    last = query_fn()
    while len(last.get("files", [])) < min_count and time.time() < deadline:
        time.sleep(poll_s)
        last = query_fn()
    return last, now_ms() - start


def prepare_repo_copy(source_repo: Path, dest_repo: Path) -> Path:
    if dest_repo.exists():
        shutil.rmtree(dest_repo)
    shutil.copytree(source_repo, dest_repo, symlinks=True)
    return dest_repo


def start_baseline(run_dir: Path) -> tuple[subprocess.Popen, int, Path, Path]:
    sock = run_dir / "watchman.sock"
    statefile = run_dir / "watchman.state"
    statedir = run_dir / "watchman-statedir"
    logfile = run_dir / "watchman.log"
    statedir.mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env["WATCHMAN_TEST_STATE_DIR"] = str(statedir)
    wrapper = subprocess.Popen(
        [
            "watchman",
            "--no-site-spawner",
            "--no-save-state",
            "--unix-listener-path",
            str(sock),
            "--statefile",
            str(statefile),
            "--foreground",
            "--logfile",
            str(logfile),
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=env,
    )
    wait_for_socket(sock)
    daemon_pid = resolve_daemon_pid(wrapper.pid, "watchman")
    return wrapper, daemon_pid, sock, statedir


def start_candidate(
    run_dir: Path, candidate_bin: Path, persist_state: bool, use_sudo: bool
) -> tuple[subprocess.Popen, int, Path]:
    sock = run_dir / "candidate.sock"
    log = run_dir / "candidate.stdout"
    env_flag = f"WATCHMAN_FANOTIFY_PERSIST_STATE={'1' if persist_state else '0'}"
    cmd = ["env", env_flag, str(candidate_bin), "--socket", str(sock)]
    if use_sudo:
        cmd = ["sudo", "-n"] + cmd
    with open(log, "ab") as log_file:
        wrapper = subprocess.Popen(cmd, stdout=log_file, stderr=subprocess.STDOUT)
    wait_for_socket(sock)
    if use_sudo:
        subprocess.run(["sudo", "-n", "chmod", "666", str(sock)], check=True)
    daemon_pid = resolve_daemon_pid(wrapper.pid, "watchman-fanoti")
    return wrapper, daemon_pid, sock


def run_baseline(repo: Path, run_dir: Path) -> dict:
    wrapper, daemon_pid, sock, statedir = start_baseline(run_dir)
    try:
        t0 = now_ms()
        baseline_cmd(sock, statedir, ["watch-project", str(repo)])
        watch_project_ms = now_ms() - t0

        t0 = now_ms()
        first = baseline_cmd(sock, statedir, ["query", str(repo), {"fields": ["name"]}])
        first_query_ms = now_ms() - t0
        clock_before = first["clock"]

        t0 = now_ms()
        steady = baseline_cmd(
            sock, statedir, ["query", str(repo), {"fields": ["name"], "since": clock_before}]
        )
        steady_incremental_query_ms = now_ms() - t0

        mutate_files(repo, 1, 1000)
        churn, post_churn_incremental_query_ms = query_until_min_delta(
            lambda: baseline_cmd(
                sock, statedir, ["query", str(repo), {"fields": ["name"], "since": clock_before}]
            ),
            min_count=1000,
        )
        clock_after_churn = churn["clock"]
    finally:
        stop_pid(daemon_pid, use_sudo=False)
        stop_pid(wrapper.pid, use_sudo=False)

    mutate_files(repo, 1001, 500)

    wrapper2, daemon_pid2, sock2, statedir2 = start_baseline(run_dir)
    try:
        baseline_cmd(sock2, statedir2, ["watch-project", str(repo)])
        t0 = now_ms()
        restart = baseline_cmd(
            sock2, statedir2, ["query", str(repo), {"fields": ["name"], "since": clock_after_churn}]
        )
        restart_gap_query_ms = now_ms() - t0
    finally:
        stop_pid(daemon_pid2, use_sudo=False)
        stop_pid(wrapper2.pid, use_sudo=False)

    return {
        "daemon_pid_before_restart": daemon_pid,
        "daemon_pid_after_restart": daemon_pid2,
        "watch_project_ms": round(watch_project_ms, 3),
        "first_query_ms": round(first_query_ms, 3),
        "first_clock": parse_clock_identity(clock_before),
        "first_is_fresh_instance": bool(first.get("is_fresh_instance", False)),
        "steady_incremental_query_ms": round(steady_incremental_query_ms, 3),
        "steady_delta_count": len(steady.get("files", [])),
        "post_churn_incremental_query_ms": round(post_churn_incremental_query_ms, 3),
        "post_churn_clock": parse_clock_identity(clock_after_churn),
        "post_churn_is_fresh_instance": bool(churn.get("is_fresh_instance", False)),
        "post_churn_delta_count": len(churn.get("files", [])),
        "restart_gap_query_ms": round(restart_gap_query_ms, 3),
        "restart_clock": parse_clock_identity(restart.get("clock")),
        "restart_gap_is_fresh_instance": bool(restart.get("is_fresh_instance", False)),
        "restart_gap_delta_count": len(restart.get("files", [])),
    }


def run_candidate(
    repo: Path,
    run_dir: Path,
    candidate_bin: Path,
    persist_state: bool,
    use_sudo: bool,
    mutation_start: int,
) -> dict:
    wrapper, daemon_pid, sock = start_candidate(run_dir, candidate_bin, persist_state, use_sudo)
    try:
        t0 = now_ms()
        candidate_cmd(candidate_bin, sock, ["watch-project", str(repo)])
        watch_project_ms = now_ms() - t0

        time.sleep(1.0)
        t0 = now_ms()
        first = candidate_cmd(candidate_bin, sock, ["query", str(repo), {"fields": ["name"]}])
        first_query_ms = now_ms() - t0
        clock_before = first["clock"]

        t0 = now_ms()
        steady = candidate_cmd(
            candidate_bin,
            sock,
            ["query", str(repo), {"fields": ["name"], "since": clock_before}],
        )
        steady_incremental_query_ms = now_ms() - t0

        mutate_files(repo, mutation_start, 1000)
        churn, post_churn_incremental_query_ms = query_until_min_delta(
            lambda: candidate_cmd(
                candidate_bin,
                sock,
                ["query", str(repo), {"fields": ["name"], "since": clock_before}],
            ),
            min_count=1000,
        )
        clock_after_churn = churn["clock"]
    finally:
        stop_pid(daemon_pid, use_sudo=use_sudo)
        stop_pid(wrapper.pid, use_sudo=use_sudo)

    mutate_files(repo, mutation_start + 1000, 500)

    wrapper2, daemon_pid2, sock2 = start_candidate(run_dir, candidate_bin, persist_state, use_sudo)
    try:
        candidate_cmd(candidate_bin, sock2, ["watch-project", str(repo)])
        t0 = now_ms()
        restart = candidate_cmd(
            candidate_bin,
            sock2,
            ["query", str(repo), {"fields": ["name"], "since": clock_after_churn}],
        )
        restart_gap_query_ms = now_ms() - t0
        debug_status = candidate_cmd(candidate_bin, sock2, ["debug-status"])
    finally:
        stop_pid(daemon_pid2, use_sudo=use_sudo)
        stop_pid(wrapper2.pid, use_sudo=use_sudo)

    backend = "unknown"
    roots = debug_status.get("roots", [])
    repo_root = str(repo.resolve())
    for root in roots:
        if root.get("root") == repo_root:
            backend = str(root.get("backend", "unknown"))
            break

    return {
        "daemon_pid_before_restart": daemon_pid,
        "daemon_pid_after_restart": daemon_pid2,
        "detected_backend": backend,
        "watch_project_ms": round(watch_project_ms, 3),
        "first_query_ms": round(first_query_ms, 3),
        "first_clock": parse_clock_identity(clock_before),
        "first_is_fresh_instance": bool(first.get("is_fresh_instance", False)),
        "steady_incremental_query_ms": round(steady_incremental_query_ms, 3),
        "steady_delta_count": len(steady.get("files", [])),
        "post_churn_incremental_query_ms": round(post_churn_incremental_query_ms, 3),
        "post_churn_clock": parse_clock_identity(clock_after_churn),
        "post_churn_is_fresh_instance": bool(churn.get("is_fresh_instance", False)),
        "post_churn_delta_count": len(churn.get("files", [])),
        "restart_gap_query_ms": round(restart_gap_query_ms, 3),
        "restart_clock": parse_clock_identity(restart.get("clock")),
        "restart_gap_is_fresh_instance": bool(restart.get("is_fresh_instance", False)),
        "restart_gap_delta_count": len(restart.get("files", [])),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="Benchmark jj-relevant watchman operations.")
    parser.add_argument("--repo", required=True, type=Path, help="Path to benchmark repository")
    parser.add_argument("--run-dir", type=Path, default=None, help="Output directory")
    parser.add_argument(
        "--candidate-bin",
        type=Path,
        default=Path("target/release/watchman-fanotify"),
        help="Path to watchman-fanotify release binary",
    )
    parser.add_argument(
        "--candidate-persist-state",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Enable candidate state persistence (default: true)",
    )
    parser.add_argument(
        "--mode",
        choices=["both", "baseline", "candidate"],
        default="both",
        help="Which benchmark sections to run",
    )
    parser.add_argument(
        "--candidate-use-sudo",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Run candidate daemon under sudo (default: true)",
    )
    parser.add_argument(
        "--candidate-label",
        default="candidate",
        help="Label for candidate variant in output",
    )
    parser.add_argument(
        "--candidate-mutation-start",
        type=int,
        default=2001,
        help="First file index mutated during candidate churn phase",
    )
    args = parser.parse_args()

    repo = args.repo.resolve()
    if not repo.exists():
        raise SystemExit(f"missing repo: {repo}")

    run_dir = (
        args.run_dir.resolve()
        if args.run_dir
        else (Path("artifacts/benchmarks") / f"jjrel-rerun-{int(time.time())}").resolve()
    )
    run_dir.mkdir(parents=True, exist_ok=True)

    candidate_bin = args.candidate_bin.resolve()
    if args.mode in ("both", "candidate"):
        if args.candidate_bin == Path("target/release/watchman-fanotify"):
            subprocess.run(["cargo", "build", "--release"], check=True)
        elif not candidate_bin.exists():
            raise SystemExit(f"missing candidate binary: {candidate_bin}")

    out = {
        "run_dir": str(run_dir),
        "source_repo": str(repo),
        "candidate_persist_state": args.candidate_persist_state,
    }
    if args.mode in ("both", "baseline"):
        baseline_repo = prepare_repo_copy(repo, run_dir / "repo-baseline")
        out["baseline_repo"] = str(baseline_repo)
        out["baseline"] = run_baseline(baseline_repo, run_dir)
    if args.mode in ("both", "candidate"):
        candidate_repo = prepare_repo_copy(repo, run_dir / "repo-candidate")
        out["candidate_repo"] = str(candidate_repo)
        out[args.candidate_label] = run_candidate(
            candidate_repo,
            run_dir,
            candidate_bin,
            args.candidate_persist_state,
            args.candidate_use_sudo,
            args.candidate_mutation_start,
        )

    out_path = run_dir / "jj_relevant_ops.json"
    out_path.write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")
    print(out_path)
    print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
