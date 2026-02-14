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
    fs::create_dir_all(base.join(".jj")).expect("create .jj");
    base
}

#[test]
fn trigger_registration_is_idempotent_and_updates_metadata() {
    let repo = make_repo("phase4-trigger-idempotent");
    let mut state = ServerState::new();

    state
        .register_trigger(
            &repo,
            "jj-background-monitor",
            Some(vec![
                "jj".to_string(),
                "debug".to_string(),
                "snapshot".to_string(),
            ]),
        )
        .expect("register trigger");
    state
        .register_trigger(
            &repo,
            "jj-background-monitor",
            Some(vec!["jj".to_string(), "status".to_string()]),
        )
        .expect("re-register trigger");

    let triggers = state.list_triggers(&repo).expect("list triggers");
    assert_eq!(triggers.len(), 1);
    assert_eq!(triggers[0].name, "jj-background-monitor");
    assert_eq!(
        triggers[0].command,
        Some(vec!["jj".to_string(), "status".to_string()])
    );

    fs::remove_dir_all(repo).expect("cleanup");
}

#[test]
fn trigger_persists_across_state_reload() {
    let repo = make_repo("phase4-trigger-persist");
    {
        let mut state = ServerState::new();
        state
            .register_trigger(
                &repo,
                "jj-background-monitor",
                Some(vec![
                    "jj".to_string(),
                    "debug".to_string(),
                    "snapshot".to_string(),
                ]),
            )
            .expect("register trigger");
    }

    {
        let mut state = ServerState::new();
        let triggers = state.list_triggers(&repo).expect("list triggers");
        assert_eq!(triggers.len(), 1);
        assert_eq!(triggers[0].name, "jj-background-monitor");
    }

    fs::remove_dir_all(repo).expect("cleanup");
}
