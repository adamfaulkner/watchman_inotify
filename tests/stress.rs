use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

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
#[ignore = "slow stress test"]
fn stress_large_tree_bursty_updates_stay_bounded() {
    const FILE_COUNT: usize = 5_000;
    const BURST_COUNT: usize = 1_200;

    let repo = make_repo("stress");
    for i in 0..FILE_COUNT {
        fs::write(repo.join(format!("f-{i}.txt")), format!("{i}\n")).expect("write seed file");
    }

    let mut state = ServerState::with_limits(256, 64, 64);
    state.watch_project(&repo).expect("watch project");
    let baseline = state.query(&repo, Some("c:0")).expect("baseline query");

    let burst_start = Instant::now();
    for i in 0..BURST_COUNT {
        let path = repo.join(format!("f-{i}.txt"));
        fs::write(&path, format!("burst-{i}\n")).expect("burst write");
        state
            .record_event(&repo, &path.to_string_lossy())
            .expect("record event");
    }
    let burst_elapsed = burst_start.elapsed();
    let burst_secs = burst_elapsed.as_secs_f64();
    let burst_rate = BURST_COUNT as f64 / burst_secs.max(0.001);
    assert!(
        burst_elapsed < Duration::from_secs(12),
        "burst processing too slow: {:?}",
        burst_elapsed
    );
    assert!(
        burst_rate >= 120.0,
        "burst throughput below threshold: {burst_rate:.2} events/s",
    );

    let query_start = Instant::now();
    let delta = state
        .query(&repo, Some(&baseline.clock))
        .expect("delta query");
    let query_elapsed = query_start.elapsed();
    assert!(
        query_elapsed < Duration::from_secs(2),
        "delta query too slow: {:?}",
        query_elapsed
    );

    assert!(
        !delta.is_fresh_instance,
        "expected incremental result, got fresh instance"
    );
    assert!(
        !delta.files.is_empty(),
        "expected at least one changed file in bounded history window"
    );
    assert!(
        delta.files.len() <= 256,
        "delta should respect bounded history window; got {}",
        delta.files.len()
    );

    for i in 0..100 {
        let _ = state
            .query(&repo, Some(&format!("n:cursor-{i}")))
            .expect("named cursor query");
    }
    let stats = state.debug_stats().expect("debug stats");
    let root = stats
        .iter()
        .find(|s| {
            s.root
                == repo
                    .canonicalize()
                    .expect("canonical")
                    .display()
                    .to_string()
        })
        .expect("root present");
    assert!(
        root.changes <= 256,
        "changes bound exceeded: {}",
        root.changes
    );
    assert!(
        root.named_cursors <= 64,
        "named cursor bound exceeded: {}",
        root.named_cursors
    );

    fs::remove_dir_all(repo).expect("cleanup repo");
}
