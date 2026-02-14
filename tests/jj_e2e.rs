use std::ffi::OsStr;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

fn has_cmd(cmd: &str) -> bool {
    Command::new("bash")
        .arg("-lc")
        .arg(format!("command -v {cmd} >/dev/null 2>&1"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run_with_timeout<I, S>(
    program: &str,
    args: I,
    cwd: &Path,
    watchman_sock: Option<&Path>,
    timeout: Duration,
) -> io::Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(sock) = watchman_sock {
        cmd.env("WATCHMAN_SOCK", sock);
    }

    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + timeout;

    loop {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("process timed out: {program}"),
            ));
        }

        if child.try_wait()?.is_some() {
            return child.wait_with_output();
        }

        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_socket(path: &Path) {
    for _ in 0..50 {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("socket not created in time: {}", path.display());
}

fn socket_query(sock: &Path, repo: &Path) -> serde_json::Value {
    let mut stream = StdUnixStream::connect(sock).expect("connect to daemon socket");
    let request = serde_json::json!([
        "query",
        repo.to_string_lossy(),
        { "fields": ["name"], "since": "c:0" }
    ]);
    let line = format!(
        "{}\n",
        serde_json::to_string(&request).expect("encode request")
    );
    stream
        .write_all(line.as_bytes())
        .expect("write query request");
    stream.flush().expect("flush query request");

    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    reader
        .read_line(&mut response_line)
        .expect("read query response");
    serde_json::from_str(&response_line).expect("parse query response")
}

#[test]
#[ignore = "slow end-to-end test"]
fn jj_watchman_e2e_status_and_query_changed_files() {
    if !has_cmd("jj") {
        eprintln!("skipping jj e2e test because `jj` is not in PATH");
        return;
    }

    let base =
        std::env::temp_dir().join(format!("watchman-fanotify-jj-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("create temp base");

    let sock = base.join("daemon.sock");
    let repo = base.join("repo");

    let daemon_bin = env!("CARGO_BIN_EXE_watchman-fanotify");
    let mut daemon = Command::new(daemon_bin)
        .arg("--socket")
        .arg(&sock)
        .current_dir(&base)
        .spawn()
        .expect("spawn daemon");

    wait_for_socket(&sock);

    let init = run_with_timeout(
        "jj",
        ["git", "init", repo.to_str().expect("repo path")],
        &base,
        Some(&sock),
        Duration::from_secs(20),
    )
    .expect("run jj init");
    assert!(
        init.status.success(),
        "jj init failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );

    let status = run_with_timeout(
        "jj",
        [
            "--repository",
            repo.to_str().expect("repo path"),
            "--config=core.fsmonitor=watchman",
            "debug",
            "watchman",
            "status",
        ],
        &base,
        Some(&sock),
        Duration::from_secs(20),
    )
    .expect("run jj debug watchman status");

    let status_stdout = String::from_utf8_lossy(&status.stdout);
    let status_stderr = String::from_utf8_lossy(&status.stderr);
    assert!(
        status.status.success(),
        "jj debug watchman status failed\nstdout:\n{}\nstderr:\n{}",
        status_stdout,
        status_stderr
    );
    assert!(
        status_stdout.contains("working correctly")
            || status_stdout.contains("Watchman is enabled"),
        "unexpected status output\nstdout:\n{}\nstderr:\n{}",
        status_stdout,
        status_stderr
    );

    std::fs::write(repo.join("hello.txt"), "hello\n").expect("write hello file");
    let track = run_with_timeout(
        "jj",
        [
            "--repository",
            repo.to_str().expect("repo path"),
            "file",
            "track",
            "root:hello.txt",
        ],
        &base,
        Some(&sock),
        Duration::from_secs(20),
    )
    .expect("run jj file track");
    assert!(
        track.status.success(),
        "jj file track failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&track.stdout),
        String::from_utf8_lossy(&track.stderr)
    );

    // Prime the previous watchman clock before we mutate the tracked file.
    let prime = run_with_timeout(
        "jj",
        [
            "--repository",
            repo.to_str().expect("repo path"),
            "--config=core.fsmonitor=watchman",
            "debug",
            "watchman",
            "query-changed-files",
        ],
        &base,
        Some(&sock),
        Duration::from_secs(20),
    )
    .expect("run jj debug watchman query-changed-files (prime)");
    assert!(
        prime.status.success(),
        "priming query-changed-files failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&prime.stdout),
        String::from_utf8_lossy(&prime.stderr)
    );

    std::fs::write(repo.join("hello.txt"), "hello v2\n").expect("modify hello file");
    // Give watcher-rs callback processing a brief window before querying.
    thread::sleep(Duration::from_millis(250));

    let raw_query = socket_query(&sock, &repo);
    let raw_files = raw_query
        .get("files")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_hello = raw_files.iter().any(|v| v.as_str() == Some("hello.txt"));
    assert!(
        has_hello,
        "expected daemon query to include hello.txt\nresponse:\n{}",
        serde_json::to_string_pretty(&raw_query).expect("pretty print response")
    );

    let changed = run_with_timeout(
        "jj",
        [
            "--repository",
            repo.to_str().expect("repo path"),
            "--config=core.fsmonitor=watchman",
            "debug",
            "watchman",
            "query-changed-files",
        ],
        &base,
        Some(&sock),
        Duration::from_secs(20),
    )
    .expect("run jj debug watchman query-changed-files");

    let changed_stdout = String::from_utf8_lossy(&changed.stdout);
    let changed_stderr = String::from_utf8_lossy(&changed.stderr);
    assert!(
        changed.status.success(),
        "jj debug watchman query-changed-files failed\nstdout:\n{}\nstderr:\n{}",
        changed_stdout,
        changed_stderr
    );
    assert!(
        changed_stdout.contains("Changed files:"),
        "expected changed-files output\nstdout:\n{}\nstderr:\n{}",
        changed_stdout,
        changed_stderr
    );

    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = std::fs::remove_dir_all(base);
}
