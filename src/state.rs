use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchProjectResult {
    pub watch: PathBuf,
    pub relative_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryResultData {
    pub clock: String,
    pub is_fresh_instance: bool,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerSpec {
    pub name: String,
    pub command: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootDebugStats {
    pub root: String,
    pub clock: u64,
    pub known_files: usize,
    pub changes: usize,
    pub named_cursors: usize,
    pub triggers: usize,
}

#[derive(Debug, Default)]
pub struct ServerState {
    roots: HashMap<PathBuf, RootState>,
    max_changes: usize,
    max_named_cursors: usize,
    max_triggers: usize,
    persist_state: bool,
}

#[derive(Debug)]
struct RootState {
    state_file: PathBuf,
    clock: u64,
    known_files: HashSet<String>,
    changes: Vec<(u64, String)>,
    named_cursors: HashMap<String, u64>,
    named_cursor_order: VecDeque<String>,
    triggers: HashMap<String, TriggerSpec>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedRootState {
    version: u32,
    clock: u64,
    known_files: HashSet<String>,
    changes: Vec<(u64, String)>,
    named_cursors: HashMap<String, u64>,
    #[serde(default)]
    named_cursor_order: VecDeque<String>,
    triggers: HashMap<String, TriggerSpec>,
}

enum SinceSpec {
    None,
    Clock(u64),
    Named(String),
    Unknown,
}

impl ServerState {
    pub fn new() -> Self {
        Self::with_limits_and_persistence(
            std::env::var("WATCHMAN_FANOTIFY_MAX_CHANGES")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(50_000),
            std::env::var("WATCHMAN_FANOTIFY_MAX_NAMED_CURSORS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(4_096),
            std::env::var("WATCHMAN_FANOTIFY_MAX_TRIGGERS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1_024),
            persistence_enabled_from_env(),
        )
    }

    pub fn with_limits(max_changes: usize, max_named_cursors: usize, max_triggers: usize) -> Self {
        Self::with_limits_and_persistence(
            max_changes,
            max_named_cursors,
            max_triggers,
            persistence_enabled_from_env(),
        )
    }

    pub fn with_limits_and_persistence(
        max_changes: usize,
        max_named_cursors: usize,
        max_triggers: usize,
        persist_state: bool,
    ) -> Self {
        let max_changes = std::env::var("WATCHMAN_FANOTIFY_MAX_CHANGES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(max_changes);
        let max_named_cursors = std::env::var("WATCHMAN_FANOTIFY_MAX_NAMED_CURSORS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(max_named_cursors);
        let max_triggers = std::env::var("WATCHMAN_FANOTIFY_MAX_TRIGGERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(max_triggers);
        Self {
            roots: HashMap::new(),
            max_changes,
            max_named_cursors,
            max_triggers,
            persist_state,
        }
    }

    pub fn watch_project(
        &mut self,
        requested_path: &Path,
    ) -> Result<WatchProjectResult, std::io::Error> {
        let canonical = requested_path.canonicalize()?;
        self.ensure_root(&canonical)?;
        Ok(WatchProjectResult {
            watch: canonical,
            relative_path: None,
        })
    }

    pub fn query(
        &mut self,
        requested_path: &Path,
        since: Option<&str>,
    ) -> Result<QueryResultData, std::io::Error> {
        let canonical = requested_path.canonicalize()?;
        self.ensure_root(&canonical)?;
        let root = self
            .roots
            .get_mut(&canonical)
            .expect("root must exist after ensure_root");

        let since_spec = parse_since_spec(since);
        let (is_fresh_instance, files) = match since_spec {
            SinceSpec::None | SinceSpec::Unknown => {
                (true, root.known_files.iter().cloned().collect())
            }
            SinceSpec::Clock(clock) => {
                if clock > root.clock {
                    (true, root.known_files.iter().cloned().collect())
                } else {
                    (false, changed_since(root, clock))
                }
            }
            SinceSpec::Named(name) => {
                let previous = root.named_cursors.insert(name.clone(), root.clock);
                touch_named_cursor(root, &name, self.max_named_cursors);
                maybe_persist_root_state(self.persist_state, root)?;
                match previous {
                    None => (true, root.known_files.iter().cloned().collect()),
                    Some(clock) => (false, changed_since(root, clock)),
                }
            }
        };

        let mut files = files;
        files.sort();
        Ok(QueryResultData {
            clock: format!("c:{}", root.clock),
            is_fresh_instance,
            files,
        })
    }

    pub fn record_event(
        &mut self,
        root_path: &Path,
        event_path: &str,
    ) -> Result<(), std::io::Error> {
        let canonical = root_path.canonicalize()?;
        self.ensure_root(&canonical)?;
        let Some(relative) = normalize_event_path(&canonical, event_path) else {
            return Ok(());
        };

        let root = self
            .roots
            .get_mut(&canonical)
            .expect("root must exist after ensure_root");

        root.clock = root.clock.saturating_add(1);
        root.changes.push((root.clock, relative.clone()));
        if root.changes.len() > self.max_changes {
            let keep_from = root.changes.len() - self.max_changes;
            root.changes.drain(0..keep_from);
        }

        let abs = canonical.join(&relative);
        if abs.exists() {
            root.known_files.insert(relative);
        } else {
            root.known_files.remove(&relative);
        }

        maybe_persist_root_state(self.persist_state, root)?;
        Ok(())
    }

    pub fn list_triggers(
        &mut self,
        requested_path: &Path,
    ) -> Result<Vec<TriggerSpec>, std::io::Error> {
        let canonical = requested_path.canonicalize()?;
        self.ensure_root(&canonical)?;
        let root = self
            .roots
            .get(&canonical)
            .expect("root must exist after ensure_root");
        let mut specs = root.triggers.values().cloned().collect::<Vec<_>>();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(specs)
    }

    pub fn register_trigger(
        &mut self,
        requested_path: &Path,
        name: &str,
        command: Option<Vec<String>>,
    ) -> Result<(), std::io::Error> {
        let canonical = requested_path.canonicalize()?;
        self.ensure_root(&canonical)?;
        let root = self
            .roots
            .get_mut(&canonical)
            .expect("root must exist after ensure_root");
        if !root.triggers.contains_key(name) && root.triggers.len() >= self.max_triggers {
            return Err(io::Error::other("trigger limit reached"));
        }
        root.triggers.insert(
            name.to_string(),
            TriggerSpec {
                name: name.to_string(),
                command,
            },
        );
        maybe_persist_root_state(self.persist_state, root)?;
        Ok(())
    }

    pub fn debug_stats(&mut self) -> Result<Vec<RootDebugStats>, std::io::Error> {
        let mut roots = self.roots.keys().cloned().collect::<Vec<_>>();
        roots.sort();

        let mut out = Vec::with_capacity(roots.len());
        for root_path in roots {
            self.ensure_root(&root_path)?;
            let root = self
                .roots
                .get(&root_path)
                .expect("root exists after ensure_root");
            out.push(RootDebugStats {
                root: root_path.display().to_string(),
                clock: root.clock,
                known_files: root.known_files.len(),
                changes: root.changes.len(),
                named_cursors: root.named_cursors.len(),
                triggers: root.triggers.len(),
            });
        }
        Ok(out)
    }

    pub fn remove_trigger(
        &mut self,
        requested_path: &Path,
        name: &str,
    ) -> Result<(), std::io::Error> {
        let canonical = requested_path.canonicalize()?;
        self.ensure_root(&canonical)?;
        let root = self
            .roots
            .get_mut(&canonical)
            .expect("root must exist after ensure_root");
        root.triggers.remove(name);
        maybe_persist_root_state(self.persist_state, root)?;
        Ok(())
    }

    fn ensure_root(&mut self, root: &Path) -> Result<(), std::io::Error> {
        if self.roots.contains_key(root) {
            return Ok(());
        }

        let state_file = root_state_file(root);
        let (clock, known_files, changes, named_cursors, named_cursor_order, triggers) = if self
            .persist_state
        {
            if let Some(parent) = state_file.parent() {
                fs::create_dir_all(parent)?;
            }

            let loaded = load_persisted_state(&state_file)?;
            if let Some(data) = loaded {
                // One-time startup reconciliation; query-time fallback is intentionally avoided.
                let current = scan_files(root)?;
                let mut reconciled_changes = data.changes;
                let mut reconciled_clock = data.clock;
                let delta = changed_entries(&data.known_files, &current);
                if !delta.is_empty() {
                    reconciled_clock = reconciled_clock.saturating_add(1);
                    for path in delta {
                        reconciled_changes.push((reconciled_clock, path));
                    }
                }
                (
                    reconciled_clock,
                    current,
                    reconciled_changes,
                    data.named_cursors,
                    data.named_cursor_order,
                    data.triggers,
                )
            } else {
                (
                    1,
                    scan_files(root)?,
                    Vec::new(),
                    HashMap::new(),
                    VecDeque::new(),
                    HashMap::new(),
                )
            }
        } else {
            (
                1,
                scan_files(root)?,
                Vec::new(),
                HashMap::new(),
                VecDeque::new(),
                HashMap::new(),
            )
        };

        let root_state = RootState {
            state_file,
            clock,
            known_files,
            changes,
            named_cursors,
            named_cursor_order,
            triggers,
        };
        maybe_persist_root_state(self.persist_state, &root_state)?;
        self.roots.insert(root.to_path_buf(), root_state);
        Ok(())
    }
}

fn persistence_enabled_from_env() -> bool {
    match std::env::var("WATCHMAN_FANOTIFY_PERSIST_STATE") {
        Ok(v) => {
            let normalized = v.trim().to_ascii_lowercase();
            !matches!(normalized.as_str(), "0" | "false" | "off" | "no")
        }
        Err(_) => true,
    }
}

fn root_state_file(root: &Path) -> PathBuf {
    let jj = root.join(".jj");
    if jj.exists() {
        return jj.join("watchman-fanotify-state.json");
    }

    let git = root.join(".git");
    if git.exists() {
        return git.join("watchman-fanotify-state.json");
    }

    root.join(".watchman-fanotify-state.json")
}

fn load_persisted_state(path: &Path) -> io::Result<Option<PersistedRootState>> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(path)?;
    let data: PersistedRootState = serde_json::from_slice(&bytes)
        .map_err(|err| io::Error::other(format!("parse state: {err}")))?;
    Ok(Some(data))
}

fn persist_root_state(root: &RootState) -> io::Result<()> {
    let data = PersistedRootState {
        version: 1,
        clock: root.clock,
        known_files: root.known_files.clone(),
        changes: root.changes.clone(),
        named_cursors: root.named_cursors.clone(),
        named_cursor_order: root.named_cursor_order.clone(),
        triggers: root.triggers.clone(),
    };
    let serialized = serde_json::to_vec_pretty(&data)
        .map_err(|err| io::Error::other(format!("serialize state: {err}")))?;
    fs::write(&root.state_file, serialized)
}

fn maybe_persist_root_state(persist_state: bool, root: &RootState) -> io::Result<()> {
    if persist_state {
        persist_root_state(root)?;
    }
    Ok(())
}

fn touch_named_cursor(root: &mut RootState, cursor: &str, max_named_cursors: usize) {
    root.named_cursor_order.retain(|name| name != cursor);
    root.named_cursor_order.push_back(cursor.to_string());
    while root.named_cursors.len() > max_named_cursors {
        let Some(evicted) = root.named_cursor_order.pop_front() else {
            break;
        };
        root.named_cursors.remove(&evicted);
    }
}

fn parse_since_spec(since: Option<&str>) -> SinceSpec {
    match since {
        None => SinceSpec::None,
        Some(spec) if spec.starts_with("c:") => match spec[2..].parse::<u64>() {
            Ok(v) => SinceSpec::Clock(v),
            Err(_) => SinceSpec::Unknown,
        },
        Some(spec) if spec.starts_with("n:") => SinceSpec::Named(spec.to_string()),
        Some(_) => SinceSpec::Unknown,
    }
}

fn changed_since(root: &RootState, since_clock: u64) -> Vec<String> {
    let mut uniq = BTreeSet::new();
    for (tick, path) in &root.changes {
        if *tick > since_clock {
            uniq.insert(path.clone());
        }
    }
    uniq.into_iter().collect()
}

fn changed_entries(old: &HashSet<String>, new: &HashSet<String>) -> Vec<String> {
    let mut uniq = BTreeSet::new();
    for path in new {
        if !old.contains(path) {
            uniq.insert(path.clone());
        }
    }
    for path in old {
        if !new.contains(path) {
            uniq.insert(path.clone());
        }
    }
    uniq.into_iter().collect()
}

fn scan_files(root: &Path) -> Result<HashSet<String>, std::io::Error> {
    let mut out = HashSet::new();
    walk_dir(root, root, &mut out)?;
    Ok(out)
}

fn walk_dir(root: &Path, current: &Path, out: &mut HashSet<String>) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .expect("path should remain inside root")
            .to_path_buf();

        if should_exclude(&relative) {
            continue;
        }

        out.insert(relative.to_string_lossy().to_string());

        let meta = entry.metadata()?;
        if meta.is_dir() {
            walk_dir(root, &path, out)?;
        }
    }
    Ok(())
}

fn normalize_event_path(root: &Path, event_path: &str) -> Option<String> {
    let input = Path::new(event_path);
    let mut relative = if input.is_absolute() {
        input.strip_prefix(root).ok()?.to_path_buf()
    } else {
        input.to_path_buf()
    };

    relative = relative
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect::<PathBuf>();

    if relative.as_os_str().is_empty() || should_exclude(&relative) {
        return None;
    }

    Some(relative.to_string_lossy().to_string())
}

fn should_exclude(relative: &Path) -> bool {
    let Some(first) = relative.components().next() else {
        return false;
    };
    let first = first.as_os_str().to_string_lossy();
    first == ".git" || first == ".jj" || first == ".watchman-fanotify-state.json"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_repo(name: &str) -> PathBuf {
        let base =
            std::env::temp_dir().join(format!("watchman-fanotify-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("create temp root");
        base
    }

    #[test]
    fn adds_canonical_watch_root() {
        let base = make_repo("state-watch-project");

        let mut state = ServerState::new();
        let result = state
            .watch_project(&base)
            .expect("watch-project should succeed");
        assert_eq!(result.watch, base.canonicalize().expect("canonical path"));
        assert_eq!(result.relative_path, None);

        fs::remove_dir_all(base).expect("cleanup temp root");
    }

    #[test]
    fn query_since_clock_returns_incremental_changes() {
        let base = make_repo("state-query-clock");
        fs::write(base.join("a.txt"), "one\n").expect("write initial file");

        let mut state = ServerState::new();
        let first = state
            .query(&base, Some("c:0"))
            .expect("first query should succeed");

        fs::write(base.join("a.txt"), "two\n").expect("modify file");
        state
            .record_event(&base, &base.join("a.txt").to_string_lossy())
            .expect("record event");

        let second = state
            .query(&base, Some(&first.clock))
            .expect("second query should succeed");

        assert!(!second.is_fresh_instance);
        assert_eq!(second.files, vec!["a.txt".to_string()]);

        fs::remove_dir_all(base).expect("cleanup temp root");
    }

    #[test]
    fn named_cursor_first_query_is_fresh() {
        let base = make_repo("state-query-named");
        fs::write(base.join("a.txt"), "one\n").expect("write initial file");

        let mut state = ServerState::new();
        let first = state
            .query(&base, Some("n:bench"))
            .expect("query should succeed");
        assert!(first.is_fresh_instance);

        fs::write(base.join("b.txt"), "two\n").expect("write file");
        state
            .record_event(&base, &base.join("b.txt").to_string_lossy())
            .expect("record event");
        let second = state
            .query(&base, Some("n:bench"))
            .expect("query should succeed");
        assert!(!second.is_fresh_instance);
        assert_eq!(second.files, vec!["b.txt".to_string()]);

        fs::remove_dir_all(base).expect("cleanup temp root");
    }

    #[test]
    fn trigger_lifecycle_round_trip() {
        let base = make_repo("state-trigger");

        let mut state = ServerState::new();
        state
            .register_trigger(
                &base,
                "jj-background-monitor",
                Some(vec![
                    "jj".to_string(),
                    "debug".to_string(),
                    "snapshot".to_string(),
                ]),
            )
            .expect("register trigger");
        let triggers = state.list_triggers(&base).expect("list triggers");
        assert_eq!(triggers.len(), 1);
        assert_eq!(triggers[0].name, "jj-background-monitor");
        assert_eq!(
            triggers[0].command,
            Some(vec![
                "jj".to_string(),
                "debug".to_string(),
                "snapshot".to_string()
            ])
        );

        // Registration is idempotent by trigger name and updates metadata.
        state
            .register_trigger(
                &base,
                "jj-background-monitor",
                Some(vec!["jj".to_string(), "status".to_string()]),
            )
            .expect("re-register trigger");
        let triggers = state.list_triggers(&base).expect("list triggers");
        assert_eq!(triggers.len(), 1);
        assert_eq!(
            triggers[0].command,
            Some(vec!["jj".to_string(), "status".to_string()])
        );

        state
            .remove_trigger(&base, "jj-background-monitor")
            .expect("remove trigger");
        let triggers = state.list_triggers(&base).expect("list triggers");
        assert!(triggers.is_empty());

        fs::remove_dir_all(base).expect("cleanup temp root");
    }

    #[test]
    fn ignores_internal_vcs_paths() {
        let base = make_repo("state-ignore");
        fs::create_dir_all(base.join(".git")).expect("create .git dir");
        fs::write(base.join(".git").join("index"), "x\n").expect("write .git/index");

        let mut state = ServerState::new();
        state.watch_project(&base).expect("watch project");
        state
            .record_event(&base, &base.join(".git").join("index").to_string_lossy())
            .expect("record event");

        let response = state.query(&base, Some("c:0")).expect("query");
        assert!(!response.files.iter().any(|p| p.starts_with(".git")));

        fs::remove_dir_all(base).expect("cleanup temp root");
    }

    #[test]
    fn persists_state_across_reloads() {
        let base = make_repo("state-persist");
        fs::create_dir_all(base.join(".jj")).expect("create .jj dir");
        fs::write(base.join("a.txt"), "one\n").expect("write initial file");

        {
            let mut state = ServerState::new();
            let _ = state.query(&base, Some("c:0")).expect("initial query");
            state
                .register_trigger(
                    &base,
                    "jj-background-monitor",
                    Some(vec![
                        "jj".to_string(),
                        "debug".to_string(),
                        "snapshot".to_string(),
                    ]),
                )
                .expect("register trigger");
            fs::write(base.join("a.txt"), "two\n").expect("modify file");
            state
                .record_event(&base, &base.join("a.txt").to_string_lossy())
                .expect("record event");
        }

        {
            let mut state = ServerState::new();
            let changed = state.query(&base, Some("c:1")).expect("query after reload");
            assert!(changed.files.contains(&"a.txt".to_string()));
            let triggers = state.list_triggers(&base).expect("list triggers");
            assert_eq!(triggers.len(), 1);
            assert_eq!(triggers[0].name, "jj-background-monitor");
        }

        fs::remove_dir_all(base).expect("cleanup temp root");
    }

    #[test]
    fn bounds_change_history_and_named_cursors() {
        let base = make_repo("state-bounds");
        fs::write(base.join("a.txt"), "one\n").expect("write initial file");

        let mut state = ServerState::with_limits(3, 2, 8);
        state.watch_project(&base).expect("watch");

        for idx in 0..10 {
            let path = base.join(format!("f-{idx}.txt"));
            fs::write(&path, format!("{idx}\n")).expect("write");
            state
                .record_event(&base, &path.to_string_lossy())
                .expect("record");
            let _ = state
                .query(&base, Some(&format!("n:cursor-{idx}")))
                .expect("query named cursor");
        }

        let stats = state.debug_stats().expect("debug stats");
        let root = stats
            .iter()
            .find(|s| {
                s.root
                    == base
                        .canonicalize()
                        .expect("canonical")
                        .display()
                        .to_string()
            })
            .expect("root present");
        assert!(
            root.changes <= 3,
            "changes bound exceeded: {}",
            root.changes
        );
        assert!(
            root.named_cursors <= 2,
            "named cursor bound exceeded: {}",
            root.named_cursors
        );

        fs::remove_dir_all(base).expect("cleanup temp root");
    }

    #[test]
    fn enforces_trigger_limit() {
        let base = make_repo("state-trigger-limit");
        let mut state = ServerState::with_limits(128, 128, 1);
        state.watch_project(&base).expect("watch");

        state
            .register_trigger(&base, "jj-background-monitor", None)
            .expect("first trigger");
        let err = state
            .register_trigger(&base, "another-trigger", None)
            .expect_err("expected trigger limit error");
        assert!(err.to_string().contains("trigger limit"));

        // Re-registering existing name remains idempotent under the limit.
        state
            .register_trigger(&base, "jj-background-monitor", Some(vec!["jj".to_string()]))
            .expect("update existing trigger");

        fs::remove_dir_all(base).expect("cleanup temp root");
    }

    #[test]
    fn reload_reconciles_offline_changes_without_fresh_instance() {
        let base = make_repo("state-offline-gap");
        fs::create_dir_all(base.join(".jj")).expect("create .jj");
        fs::write(base.join("a.txt"), "one\n").expect("write a");

        let prior_clock = {
            let mut state = ServerState::new();
            let first = state.query(&base, Some("c:0")).expect("initial query");
            first.clock
        };

        fs::remove_file(base.join("a.txt")).expect("remove a");
        fs::write(base.join("b.txt"), "two\n").expect("write b");

        let mut state = ServerState::new();
        let next = state
            .query(&base, Some(&prior_clock))
            .expect("query after offline changes");
        assert!(
            !next.is_fresh_instance,
            "expected incremental reconciliation"
        );
        assert!(next.files.iter().any(|f| f == "a.txt"));
        assert!(next.files.iter().any(|f| f == "b.txt"));

        fs::remove_dir_all(base).expect("cleanup");
    }

    #[test]
    fn excludes_internal_state_file_after_reload_scan() {
        let base = make_repo("state-internal-file-filter");
        fs::write(base.join("a.txt"), "one\n").expect("write a");

        {
            let mut state = ServerState::new();
            let _ = state.query(&base, Some("c:0")).expect("initial query");
        }

        let mut state = ServerState::new();
        let q = state.query(&base, Some("c:0")).expect("query after reload");
        assert!(
            !q.files.iter().any(|f| f == ".watchman-fanotify-state.json"),
            "internal state file leaked into query files: {:?}",
            q.files
        );

        fs::remove_dir_all(base).expect("cleanup");
    }

    #[test]
    fn disabled_persistence_does_not_write_state_or_reload_triggers() {
        let base = make_repo("state-no-persist");
        fs::create_dir_all(base.join(".jj")).expect("create .jj");
        let state_path = root_state_file(&base);

        {
            let mut state = ServerState::with_limits_and_persistence(50_000, 4_096, 1_024, false);
            state.watch_project(&base).expect("watch");
            state
                .register_trigger(&base, "t-no-persist", None)
                .expect("register trigger");
        }

        assert!(
            !state_path.exists(),
            "state file should not be created when persistence is disabled"
        );

        {
            let mut state = ServerState::with_limits_and_persistence(50_000, 4_096, 1_024, false);
            let triggers = state.list_triggers(&base).expect("list triggers");
            assert!(triggers.is_empty(), "triggers should not persist");
        }

        fs::remove_dir_all(base).expect("cleanup");
    }
}
