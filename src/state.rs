use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::io::BufRead;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PathChecksum {
    mtime_ns: i64,
    ctime_ns: i64,
    inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
enum PersistedDelta {
    FileChange {
        clock: u64,
        path: String,
        checksum: Option<PathChecksum>,
    },
    NamedCursorSet {
        name: String,
        clock: u64,
        evicted: Vec<String>,
    },
    TriggerSet {
        spec: TriggerSpec,
    },
    TriggerRemove {
        name: String,
    },
}

#[derive(Debug)]
struct RootState {
    state_file: PathBuf,
    delta_file: PathBuf,
    delta_count: usize,
    clock: u64,
    known_files: HashMap<String, PathChecksum>,
    changes: Vec<(u64, String)>,
    named_cursors: HashMap<String, u64>,
    named_cursor_order: VecDeque<String>,
    triggers: HashMap<String, TriggerSpec>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedRootState {
    version: u32,
    clock: u64,
    known_files: HashMap<String, PathChecksum>,
    changes: Vec<(u64, String)>,
    named_cursors: HashMap<String, u64>,
    #[serde(default)]
    named_cursor_order: VecDeque<String>,
    triggers: HashMap<String, TriggerSpec>,
}

const PERSISTED_STATE_VERSION: u32 = 3;
const PERSISTED_DELTA_COMPACT_AFTER: usize = 1024;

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
                (true, root.known_files.keys().cloned().collect())
            }
            SinceSpec::Clock(clock) => {
                if clock > root.clock {
                    (true, root.known_files.keys().cloned().collect())
                } else {
                    (false, changed_since(root, clock))
                }
            }
            SinceSpec::Named(name) => {
                let previous = root.named_cursors.insert(name.clone(), root.clock);
                let evicted = touch_named_cursor(root, &name, self.max_named_cursors);
                maybe_persist_delta(
                    self.persist_state,
                    root,
                    PersistedDelta::NamedCursorSet {
                        name: name.clone(),
                        clock: root.clock,
                        evicted,
                    },
                )?;
                match previous {
                    None => (true, root.known_files.keys().cloned().collect()),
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

        let abs = canonical.join(&relative);
        let checksum = if abs.exists() {
            Some(path_checksum(&abs)?)
        } else {
            None
        };
        apply_file_change(root, self.max_changes, relative.clone(), checksum.clone());
        maybe_persist_delta(
            self.persist_state,
            root,
            PersistedDelta::FileChange {
                clock: root.clock,
                path: relative,
                checksum,
            },
        )?;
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
        let spec = root
            .triggers
            .get(name)
            .expect("trigger should exist after insert")
            .clone();
        maybe_persist_delta(
            self.persist_state,
            root,
            PersistedDelta::TriggerSet { spec },
        )?;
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
        maybe_persist_delta(
            self.persist_state,
            root,
            PersistedDelta::TriggerRemove {
                name: name.to_string(),
            },
        )?;
        Ok(())
    }

    fn ensure_root(&mut self, root: &Path) -> Result<(), std::io::Error> {
        if self.roots.contains_key(root) {
            return Ok(());
        }

        let state_file = root_state_file(root);
        let delta_file = root_delta_file(&state_file);
        let (clock, known_files, changes, named_cursors, named_cursor_order, triggers, delta_count) =
            if self.persist_state {
                if let Some(parent) = state_file.parent() {
                    fs::create_dir_all(parent)?;
                }

                let loaded = load_persisted_state(&state_file)?;
                if let Some(data) = loaded {
                    let mut root_state = RootState {
                        state_file: state_file.clone(),
                        delta_file: delta_file.clone(),
                        delta_count: 0,
                        clock: data.clock,
                        known_files: data.known_files,
                        changes: data.changes,
                        named_cursors: data.named_cursors,
                        named_cursor_order: data.named_cursor_order,
                        triggers: data.triggers,
                    };

                    for delta in load_persisted_deltas(&delta_file)? {
                        apply_persisted_delta(
                            &mut root_state,
                            self.max_changes,
                            self.max_named_cursors,
                            delta,
                        );
                    }

                    // One-time startup reconciliation; query-time fallback is intentionally avoided.
                    let current = scan_files(root)?;
                    let changed = changed_entries(&root_state.known_files, &current);
                    if !changed.is_empty() {
                        for path in changed {
                            let checksum = current.get(&path).cloned();
                            apply_file_change(&mut root_state, self.max_changes, path, checksum);
                        }
                    }
                    (
                        root_state.clock,
                        current,
                        root_state.changes,
                        root_state.named_cursors,
                        root_state.named_cursor_order,
                        root_state.triggers,
                        root_state.delta_count,
                    )
                } else {
                    (
                        1,
                        scan_files(root)?,
                        Vec::new(),
                        HashMap::new(),
                        VecDeque::new(),
                        HashMap::new(),
                        0,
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
                    0,
                )
            };

        let mut root_state = RootState {
            state_file,
            delta_file,
            delta_count,
            clock,
            known_files,
            changes,
            named_cursors,
            named_cursor_order,
            triggers,
        };
        maybe_compact_persisted_state(self.persist_state, &mut root_state)?;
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

fn root_delta_file(state_file: &Path) -> PathBuf {
    state_file.with_extension("deltas.jsonl")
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

fn load_persisted_deltas(path: &Path) -> io::Result<Vec<PersistedDelta>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = fs::File::open(path)?;
    let reader = io::BufReader::new(file);
    let mut out = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let delta = serde_json::from_str::<PersistedDelta>(&line)
            .map_err(|err| io::Error::other(format!("parse delta: {err}")))?;
        out.push(delta);
    }
    Ok(out)
}

fn persist_root_state(root: &RootState) -> io::Result<()> {
    let data = PersistedRootState {
        version: PERSISTED_STATE_VERSION,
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

fn clear_persisted_deltas(path: &Path) -> io::Result<()> {
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn compact_persisted_state(root: &mut RootState) -> io::Result<()> {
    persist_root_state(root)?;
    clear_persisted_deltas(&root.delta_file)?;
    root.delta_count = 0;
    Ok(())
}

fn maybe_compact_persisted_state(persist_state: bool, root: &mut RootState) -> io::Result<()> {
    if persist_state {
        compact_persisted_state(root)?;
    }
    Ok(())
}

fn append_persisted_delta(root: &mut RootState, delta: &PersistedDelta) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&root.delta_file)?;
    serde_json::to_writer(&mut file, delta)
        .map_err(|err| io::Error::other(format!("serialize delta: {err}")))?;
    file.write_all(b"\n")?;
    root.delta_count = root.delta_count.saturating_add(1);
    Ok(())
}

fn maybe_persist_delta(
    persist_state: bool,
    root: &mut RootState,
    delta: PersistedDelta,
) -> io::Result<()> {
    if !persist_state {
        return Ok(());
    }
    append_persisted_delta(root, &delta)?;
    if root.delta_count >= PERSISTED_DELTA_COMPACT_AFTER {
        compact_persisted_state(root)?;
        root.delta_count = 0;
    }
    Ok(())
}

fn touch_named_cursor(root: &mut RootState, cursor: &str, max_named_cursors: usize) -> Vec<String> {
    root.named_cursor_order.retain(|name| name != cursor);
    root.named_cursor_order.push_back(cursor.to_string());
    let mut evicted_names = Vec::new();
    while root.named_cursors.len() > max_named_cursors {
        let Some(evicted_name) = root.named_cursor_order.pop_front() else {
            break;
        };
        root.named_cursors.remove(&evicted_name);
        evicted_names.push(evicted_name);
    }
    evicted_names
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

fn apply_file_change(
    root: &mut RootState,
    max_changes: usize,
    path: String,
    checksum: Option<PathChecksum>,
) {
    root.clock = root.clock.saturating_add(1);
    root.changes.push((root.clock, path.clone()));
    if root.changes.len() > max_changes {
        let keep_from = root.changes.len() - max_changes;
        root.changes.drain(0..keep_from);
    }
    match checksum {
        Some(checksum) => {
            root.known_files.insert(path, checksum);
        }
        None => {
            root.known_files.remove(&path);
        }
    }
}

fn apply_persisted_delta(
    root: &mut RootState,
    max_changes: usize,
    max_named_cursors: usize,
    delta: PersistedDelta,
) {
    root.delta_count = root.delta_count.saturating_add(1);
    match delta {
        PersistedDelta::FileChange {
            clock,
            path,
            checksum,
        } => {
            root.clock = root.clock.max(clock);
            root.changes.push((clock, path.clone()));
            if root.changes.len() > max_changes {
                let keep_from = root.changes.len() - max_changes;
                root.changes.drain(0..keep_from);
            }
            match checksum {
                Some(checksum) => {
                    root.known_files.insert(path, checksum);
                }
                None => {
                    root.known_files.remove(&path);
                }
            }
        }
        PersistedDelta::NamedCursorSet {
            name,
            clock,
            evicted,
        } => {
            root.clock = root.clock.max(clock);
            root.named_cursors.insert(name.clone(), clock);
            touch_named_cursor(root, &name, max_named_cursors);
            for evicted_name in evicted {
                root.named_cursors.remove(&evicted_name);
                root.named_cursor_order
                    .retain(|cursor| cursor != &evicted_name);
            }
        }
        PersistedDelta::TriggerSet { spec } => {
            root.triggers.insert(spec.name.clone(), spec);
        }
        PersistedDelta::TriggerRemove { name } => {
            root.triggers.remove(&name);
        }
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

fn changed_entries(
    old: &HashMap<String, PathChecksum>,
    new: &HashMap<String, PathChecksum>,
) -> Vec<String> {
    let mut uniq = BTreeSet::new();
    for (path, checksum) in new {
        match old.get(path) {
            None => {
                uniq.insert(path.clone());
            }
            Some(previous) if previous != checksum => {
                uniq.insert(path.clone());
            }
            Some(_) => {}
        }
    }
    for path in old.keys() {
        if !new.contains_key(path) {
            uniq.insert(path.clone());
        }
    }
    uniq.into_iter().collect()
}

fn scan_files(root: &Path) -> Result<HashMap<String, PathChecksum>, std::io::Error> {
    let mut out = HashMap::new();
    walk_dir(root, root, &mut out)?;
    Ok(out)
}

fn walk_dir(
    root: &Path,
    current: &Path,
    out: &mut HashMap<String, PathChecksum>,
) -> Result<(), std::io::Error> {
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

        let meta = entry.metadata()?;
        out.insert(
            relative.to_string_lossy().to_string(),
            checksum_from_metadata(&meta),
        );
        if meta.is_dir() {
            walk_dir(root, &path, out)?;
        }
    }
    Ok(())
}

fn path_checksum(path: &Path) -> io::Result<PathChecksum> {
    let meta = fs::metadata(path)?;
    Ok(checksum_from_metadata(&meta))
}

fn checksum_from_metadata(meta: &fs::Metadata) -> PathChecksum {
    PathChecksum {
        mtime_ns: timespec_ns(meta.mtime(), meta.mtime_nsec()),
        ctime_ns: timespec_ns(meta.ctime(), meta.ctime_nsec()),
        inode: meta.ino(),
    }
}

fn timespec_ns(seconds: i64, nanos: i64) -> i64 {
    seconds.saturating_mul(1_000_000_000).saturating_add(nanos)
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
    first == ".git"
        || first == ".jj"
        || first == ".watchman-fanotify-state.json"
        || first == ".watchman-fanotify-state.deltas.jsonl"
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
    fn appends_file_change_deltas_without_rewriting_snapshot() {
        let base = make_repo("state-delta-journal");
        fs::create_dir_all(base.join(".jj")).expect("create .jj dir");
        fs::write(base.join("a.txt"), "one\n").expect("write initial file");

        let state_path = root_state_file(&base);
        let delta_path = root_delta_file(&state_path);
        let mut state = ServerState::new();
        let _ = state.query(&base, Some("c:0")).expect("initial query");
        let initial_snapshot = fs::read(&state_path).expect("read state snapshot");

        fs::write(base.join("a.txt"), "two\n").expect("modify file");
        state
            .record_event(&base, &base.join("a.txt").to_string_lossy())
            .expect("record event");

        let later_snapshot = fs::read(&state_path).expect("read snapshot after event");
        assert_eq!(
            initial_snapshot, later_snapshot,
            "snapshot should not be rewritten for a single file delta"
        );
        let delta_bytes = fs::read(&delta_path).expect("read delta journal");
        assert!(
            !delta_bytes.is_empty(),
            "delta journal should contain appended file change entries"
        );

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
    fn reload_reconciles_offline_in_place_modification() {
        let base = make_repo("state-offline-modify");
        fs::create_dir_all(base.join(".jj")).expect("create .jj");
        fs::write(base.join("a.txt"), "one\n").expect("write a");

        let prior_clock = {
            let mut state = ServerState::new();
            let first = state.query(&base, Some("c:0")).expect("initial query");
            first.clock
        };

        fs::write(base.join("a.txt"), "two\n").expect("modify a while daemon is down");

        let mut state = ServerState::new();
        let next = state
            .query(&base, Some(&prior_clock))
            .expect("query after offline modification");
        assert!(
            !next.is_fresh_instance,
            "expected incremental reconciliation"
        );
        assert_eq!(next.files, vec!["a.txt".to_string()]);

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
        let delta_path = root_delta_file(&state_path);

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
        assert!(
            !delta_path.exists(),
            "delta file should not be created when persistence is disabled"
        );

        {
            let mut state = ServerState::with_limits_and_persistence(50_000, 4_096, 1_024, false);
            let triggers = state.list_triggers(&base).expect("list triggers");
            assert!(triggers.is_empty(), "triggers should not persist");
        }

        fs::remove_dir_all(base).expect("cleanup");
    }
}
