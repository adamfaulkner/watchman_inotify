use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::thread;
use std::time::Duration;

fn make_temp_dir(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "watchman-fanotify-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("create temp dir");
    base
}

fn wait_for_socket(path: &Path) {
    for _ in 0..100 {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("socket not created: {}", path.display());
}

fn spawn_daemon(sock: &Path) -> Child {
    let bin = env!("CARGO_BIN_EXE_watchman-fanotify");
    let child = Command::new(bin)
        .arg("--serve")
        .arg("--socket")
        .arg(sock)
        .spawn()
        .expect("spawn daemon");
    wait_for_socket(sock);
    child
}

fn socket_request(sock: &Path, request: serde_json::Value) -> serde_json::Value {
    let mut stream = None;
    for _ in 0..100 {
        match StdUnixStream::connect(sock) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
    let mut stream = stream.expect("connect socket");
    let line = format!("{}\n", serde_json::to_string(&request).expect("serialize"));
    stream.write_all(line.as_bytes()).expect("write request");
    stream.flush().expect("flush request");
    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    reader.read_line(&mut response_line).expect("read response");
    serde_json::from_str(&response_line).expect("parse response")
}

#[test]
fn restart_gap_preserves_incremental_correctness_and_reports_backend() {
    let base = make_temp_dir("restart-gap");
    let sock = base.join("daemon.sock");
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join(".jj")).expect("create .jj");
    std::fs::write(repo.join("a.txt"), "one\n").expect("write a");

    let mut daemon1 = spawn_daemon(&sock);
    let watch = socket_request(
        &sock,
        serde_json::json!(["watch-project", repo.to_string_lossy()]),
    );
    assert!(
        watch.get("error").is_none(),
        "watch-project failed: {}",
        serde_json::to_string_pretty(&watch).expect("pretty")
    );
    let first = socket_request(
        &sock,
        serde_json::json!(["query", repo.to_string_lossy(), {"fields": ["name"], "since": "c:0"}]),
    );
    let prior_clock = first
        .get("clock")
        .and_then(serde_json::Value::as_str)
        .expect("clock in first query")
        .to_string();
    let _ = daemon1.kill();
    let _ = daemon1.wait();

    std::fs::remove_file(repo.join("a.txt")).expect("remove a");
    std::fs::write(repo.join("b.txt"), "two\n").expect("write b");

    let mut daemon2 = spawn_daemon(&sock);
    let watch2 = socket_request(
        &sock,
        serde_json::json!(["watch-project", repo.to_string_lossy()]),
    );
    assert!(
        watch2.get("error").is_none(),
        "watch-project after restart failed: {}",
        serde_json::to_string_pretty(&watch2).expect("pretty")
    );

    let delta = socket_request(
        &sock,
        serde_json::json!(["query", repo.to_string_lossy(), {"fields": ["name"], "since": prior_clock}]),
    );
    assert_eq!(
        delta
            .get("is_fresh_instance")
            .and_then(serde_json::Value::as_bool),
        Some(false),
        "expected non-fresh incremental result: {}",
        serde_json::to_string_pretty(&delta).expect("pretty")
    );
    let files = delta
        .get("files")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert!(
        files.iter().any(|v| v.as_str() == Some("a.txt")),
        "missing deleted file a.txt in delta: {}",
        serde_json::to_string_pretty(&delta).expect("pretty")
    );
    assert!(
        files.iter().any(|v| v.as_str() == Some("b.txt")),
        "missing created file b.txt in delta: {}",
        serde_json::to_string_pretty(&delta).expect("pretty")
    );

    let dbg = socket_request(&sock, serde_json::json!(["debug-status"]));
    let roots = dbg
        .get("roots")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let repo_canon = repo.canonicalize().expect("canonical");
    let matching = roots
        .iter()
        .find(|r| {
            r.get("root").and_then(serde_json::Value::as_str)
                == Some(repo_canon.to_string_lossy().as_ref())
        })
        .cloned()
        .expect("debug-status should contain watched root");
    let backend = matching
        .get("backend")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    assert_ne!(backend, "unknown", "backend should be reported: {matching}");

    let _ = daemon2.kill();
    let _ = daemon2.wait();
    let _ = std::fs::remove_dir_all(base);
}
