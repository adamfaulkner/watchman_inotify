use std::fs;
use std::path::PathBuf;

use watchman_fanotify::state::ServerState;

fn make_repo(name: &str) -> PathBuf {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let base = std::env::temp_dir().join(format!("watchman-fanotify-{name}-{ts}"));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("create temp repo");
    base
}

#[test]
fn unknown_clock_is_fresh_instance() {
    let repo = make_repo("phase3-unknown-clock");
    fs::write(repo.join("a.txt"), "one\n").expect("write file");

    let mut state = ServerState::new();
    let result = state.query(&repo, Some("c:999999")).expect("query");

    assert!(result.is_fresh_instance);
    assert!(result.files.iter().any(|f| f == "a.txt"));

    fs::remove_dir_all(repo).expect("cleanup repo");
}

#[test]
fn invalid_since_token_is_fresh_instance() {
    let repo = make_repo("phase3-invalid-since");
    fs::write(repo.join("a.txt"), "one\n").expect("write file");

    let mut state = ServerState::new();
    let result = state.query(&repo, Some("totally-invalid")).expect("query");

    assert!(result.is_fresh_instance);
    assert!(result.files.iter().any(|f| f == "a.txt"));

    fs::remove_dir_all(repo).expect("cleanup repo");
}

#[test]
fn empty_delta_returns_no_files_without_fresh_instance() {
    let repo = make_repo("phase3-empty-delta");
    fs::write(repo.join("a.txt"), "one\n").expect("write file");

    let mut state = ServerState::new();
    let first = state.query(&repo, Some("c:0")).expect("first query");
    let second = state
        .query(&repo, Some(&first.clock))
        .expect("second query");

    assert!(!second.is_fresh_instance);
    assert!(second.files.is_empty());

    fs::remove_dir_all(repo).expect("cleanup repo");
}
