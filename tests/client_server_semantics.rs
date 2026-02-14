use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;

fn tmp_dir(name: &str) -> PathBuf {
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

#[test]
fn json_client_auto_starts_server_and_returns_response() {
    let base = tmp_dir("client-autostart");
    let sock = base.join("daemon.sock");
    let pid_file = base.join("daemon.pid");

    let bin = env!("CARGO_BIN_EXE_watchman-fanotify");
    let mut child = Command::new(bin)
        .arg("--socket")
        .arg(&sock)
        .arg("--pid-file")
        .arg(&pid_file)
        .arg("-j")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn client command");
    {
        let stdin = child.stdin.as_mut().expect("stdin available");
        stdin
            .write_all(b"[\"version\"]\n")
            .expect("write version request");
    }
    let out = child.wait_with_output().expect("wait client");
    assert!(
        out.status.success(),
        "client request failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"version\""),
        "unexpected output: {stdout}"
    );

    wait_for_socket(&sock);
    assert!(
        pid_file.exists(),
        "pid file missing: {}",
        pid_file.display()
    );
    let pid_txt = std::fs::read_to_string(&pid_file).expect("read pid file");
    let pid = pid_txt.trim().parse::<u32>().expect("parse pid");

    let _ = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status();
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn json_client_no_spawn_fails_when_server_missing() {
    let base = tmp_dir("client-nospawn");
    let sock = base.join("daemon.sock");

    let bin = env!("CARGO_BIN_EXE_watchman-fanotify");
    let mut child = Command::new(bin)
        .arg("--socket")
        .arg(&sock)
        .arg("-j")
        .arg("--no-spawn")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn client command");
    {
        let stdin = child.stdin.as_mut().expect("stdin available");
        stdin
            .write_all(b"[\"version\"]\n")
            .expect("write version request");
    }
    let out = child.wait_with_output().expect("wait client");
    assert!(
        !out.status.success(),
        "expected client failure with --no-spawn\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let _ = std::fs::remove_dir_all(base);
}
