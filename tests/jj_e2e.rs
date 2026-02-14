use std::ffi::OsStr;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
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

fn wait_until(
    timeout: Duration,
    poll: Duration,
    mut predicate: impl FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "condition not met in time",
            ));
        }
        thread::sleep(poll);
    }
}

struct TestEnv {
    base: PathBuf,
    repo: PathBuf,
    sock: PathBuf,
    daemon: Child,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "watchman-fanotify-jj-e2e-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp base");

        let sock = base.join("daemon.sock");
        let repo = base.join("repo");

        let daemon_bin = env!("CARGO_BIN_EXE_watchman-fanotify");
        let daemon = Command::new(daemon_bin)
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

        Self {
            base,
            repo,
            sock,
            daemon,
        }
    }

    fn jj<I, S>(&self, args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_with_timeout(
            "jj",
            args,
            &self.base,
            Some(&self.sock),
            Duration::from_secs(20),
        )
        .expect("run jj command")
    }

    fn jj_watchman<I, S>(&self, extra_config: &[&str], command: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut args = vec![
            "--repository".to_string(),
            self.repo.to_string_lossy().to_string(),
            "--config=core.fsmonitor=watchman".to_string(),
        ];
        args.extend(extra_config.iter().map(|s| s.to_string()));
        args.extend(["debug", "watchman"].into_iter().map(ToString::to_string));
        args.extend(
            command
                .into_iter()
                .map(|s| s.as_ref().to_string_lossy().to_string()),
        );
        self.jj(args)
    }

    fn socket_request(&self, request: serde_json::Value) -> serde_json::Value {
        let mut stream = StdUnixStream::connect(&self.sock).expect("connect daemon socket");
        let line = format!(
            "{}\n",
            serde_json::to_string(&request).expect("serialize request")
        );
        stream
            .write_all(line.as_bytes())
            .expect("write request to socket");
        stream.flush().expect("flush socket");
        let mut reader = BufReader::new(stream);
        let mut response_line = String::new();
        reader
            .read_line(&mut response_line)
            .expect("read response from socket");
        serde_json::from_str(&response_line).expect("parse socket response")
    }

    fn socket_query_since(&self, since: &str) -> serde_json::Value {
        self.socket_request(serde_json::json!([
            "query",
            self.repo.to_string_lossy(),
            { "fields": ["name"], "since": since }
        ]))
    }

    fn socket_trigger_names(&self) -> Vec<String> {
        let resp = self.socket_request(serde_json::json!([
            "trigger-list",
            self.repo.to_string_lossy()
        ]));
        resp.get("triggers")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|v| {
                v.get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .collect()
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn parse_clock_from_jj(stdout: &str) -> Option<u64> {
    let idx = stdout.find("c:")?;
    let digits = stdout[idx + 2..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>();
    digits.parse::<u64>().ok()
}

fn assert_success(label: &str, out: &Output) {
    assert!(
        out.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[ignore = "slow end-to-end test"]
fn jj_watchman_e2e_status_and_query_changed_files() {
    if !has_cmd("jj") {
        eprintln!("skipping jj e2e test because `jj` is not in PATH");
        return;
    }

    let env = TestEnv::new("status-changed-files");

    let status = env.jj_watchman(&[], ["status"]);
    assert_success("jj debug watchman status", &status);
    let status_stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_stdout.contains("working correctly")
            || status_stdout.contains("Watchman is enabled"),
        "unexpected status output\nstdout:\n{}\nstderr:\n{}",
        status_stdout,
        String::from_utf8_lossy(&status.stderr)
    );

    std::fs::write(env.repo.join("hello.txt"), "hello\n").expect("write hello file");
    let track = env.jj([
        "--repository",
        env.repo.to_str().expect("repo path"),
        "file",
        "track",
        "root:hello.txt",
    ]);
    assert_success("jj file track", &track);

    let prime = env.jj_watchman(&[], ["query-changed-files"]);
    assert_success("jj debug watchman query-changed-files (prime)", &prime);

    std::fs::write(env.repo.join("hello.txt"), "hello v2\n").expect("modify hello file");
    thread::sleep(Duration::from_millis(300));

    let raw_query = env.socket_query_since("c:0");
    let raw_files = raw_query
        .get("files")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert!(
        raw_files.iter().any(|v| v.as_str() == Some("hello.txt")),
        "expected daemon query to include hello.txt\nresponse:\n{}",
        serde_json::to_string_pretty(&raw_query).expect("pretty print response")
    );

    let changed = env.jj_watchman(&[], ["query-changed-files"]);
    assert_success("jj debug watchman query-changed-files", &changed);
    let changed_stdout = String::from_utf8_lossy(&changed.stdout);
    assert!(
        changed_stdout.contains("Changed files:"),
        "expected changed-files output\nstdout:\n{}\nstderr:\n{}",
        changed_stdout,
        String::from_utf8_lossy(&changed.stderr)
    );
}

#[test]
#[ignore = "slow end-to-end test"]
fn jj_watchman_e2e_query_clock_monotonic_across_mutations() {
    if !has_cmd("jj") {
        eprintln!("skipping jj e2e test because `jj` is not in PATH");
        return;
    }
    let env = TestEnv::new("clock-monotonic");

    let c0 = env.jj_watchman(&[], ["query-clock"]);
    assert_success("jj debug watchman query-clock (initial)", &c0);
    let mut clock_prev =
        parse_clock_from_jj(&String::from_utf8_lossy(&c0.stdout)).expect("parse initial clock");

    std::fs::write(env.repo.join("a.txt"), "one\n").expect("write a.txt");
    let track_a = env.jj([
        "--repository",
        env.repo.to_str().expect("repo path"),
        "file",
        "track",
        "root:a.txt",
    ]);
    assert_success("jj file track a.txt", &track_a);

    wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
        let out = env.jj_watchman(&[], ["query-clock"]);
        if !out.status.success() {
            return Ok(false);
        }
        let now = parse_clock_from_jj(&String::from_utf8_lossy(&out.stdout)).unwrap_or(0);
        if now > clock_prev {
            clock_prev = now;
            Ok(true)
        } else {
            Ok(false)
        }
    })
    .expect("clock should increase after create/track");

    std::fs::write(env.repo.join("a.txt"), "two\n").expect("modify a.txt");
    wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
        let out = env.jj_watchman(&[], ["query-clock"]);
        if !out.status.success() {
            return Ok(false);
        }
        let now = parse_clock_from_jj(&String::from_utf8_lossy(&out.stdout)).unwrap_or(0);
        if now > clock_prev {
            clock_prev = now;
            Ok(true)
        } else {
            Ok(false)
        }
    })
    .expect("clock should increase after modify");

    std::fs::rename(env.repo.join("a.txt"), env.repo.join("b.txt")).expect("rename a -> b");
    let track_b = env.jj([
        "--repository",
        env.repo.to_str().expect("repo path"),
        "file",
        "track",
        "root:b.txt",
    ]);
    assert_success("jj file track b.txt", &track_b);
    wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
        let out = env.jj_watchman(&[], ["query-clock"]);
        if !out.status.success() {
            return Ok(false);
        }
        let now = parse_clock_from_jj(&String::from_utf8_lossy(&out.stdout)).unwrap_or(0);
        if now > clock_prev {
            clock_prev = now;
            Ok(true)
        } else {
            Ok(false)
        }
    })
    .expect("clock should increase after rename");

    std::fs::remove_file(env.repo.join("b.txt")).expect("remove b.txt");
    wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
        let out = env.jj_watchman(&[], ["query-clock"]);
        if !out.status.success() {
            return Ok(false);
        }
        let now = parse_clock_from_jj(&String::from_utf8_lossy(&out.stdout)).unwrap_or(0);
        if now > clock_prev {
            clock_prev = now;
            Ok(true)
        } else {
            Ok(false)
        }
    })
    .expect("clock should increase after delete");
}

#[test]
#[ignore = "slow end-to-end test"]
fn jj_watchman_e2e_snapshot_trigger_registration_and_specific_filenames() {
    if !has_cmd("jj") {
        eprintln!("skipping jj e2e test because `jj` is not in PATH");
        return;
    }
    let env = TestEnv::new("trigger-and-filenames");

    let inactive = env.jj_watchman(
        &["--config=core.watchman.register_snapshot_trigger=false"],
        ["status"],
    );
    assert_success("jj debug watchman status (trigger disabled)", &inactive);
    assert!(
        String::from_utf8_lossy(&inactive.stdout).contains("currently inactive"),
        "expected inactive snapshot trigger\nstdout:\n{}",
        String::from_utf8_lossy(&inactive.stdout)
    );

    let active = env.jj_watchman(
        &["--config=core.watchman.register_snapshot_trigger=true"],
        ["status"],
    );
    assert_success("jj debug watchman status (trigger enabled)", &active);
    assert!(
        String::from_utf8_lossy(&active.stdout).contains("currently active"),
        "expected active snapshot trigger\nstdout:\n{}",
        String::from_utf8_lossy(&active.stdout)
    );

    let trigger_names = env.socket_trigger_names();
    assert!(
        trigger_names.iter().any(|n| n == "jj-background-monitor"),
        "expected jj-background-monitor trigger to be present, got: {:?}",
        trigger_names
    );

    std::fs::write(env.repo.join("alpha.txt"), "alpha\n").expect("write alpha");
    let track_alpha = env.jj([
        "--repository",
        env.repo.to_str().expect("repo path"),
        "file",
        "track",
        "root:alpha.txt",
    ]);
    assert_success("jj file track alpha.txt", &track_alpha);

    wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
        let q = env.socket_query_since("c:0");
        let files = q
            .get("files")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(files.iter().any(|v| v.as_str() == Some("alpha.txt")))
    })
    .expect("alpha.txt should appear in watchman query");

    let q1 = env.socket_query_since("c:0");
    let c1 = q1
        .get("clock")
        .and_then(serde_json::Value::as_str)
        .expect("query clock")
        .to_string();

    std::fs::rename(env.repo.join("alpha.txt"), env.repo.join("beta.txt"))
        .expect("rename alpha -> beta");
    let track_beta = env.jj([
        "--repository",
        env.repo.to_str().expect("repo path"),
        "file",
        "track",
        "root:beta.txt",
    ]);
    assert_success("jj file track beta.txt", &track_beta);

    wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
        let q = env.socket_query_since(&c1);
        let files = q
            .get("files")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(files.iter().any(|v| v.as_str() == Some("beta.txt")))
    })
    .expect("beta.txt should appear after rename");

    let q2 = env.socket_query_since(&c1);
    let c2 = q2
        .get("clock")
        .and_then(serde_json::Value::as_str)
        .expect("query clock")
        .to_string();

    std::fs::remove_file(env.repo.join("beta.txt")).expect("remove beta.txt");
    wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
        let q = env.socket_query_since(&c2);
        let files = q
            .get("files")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(files.iter().any(|v| v.as_str() == Some("beta.txt")))
    })
    .expect("beta.txt should appear after delete");
}
