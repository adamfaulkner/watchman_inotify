use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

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

#[derive(Debug, Default)]
pub struct ServerState {
    roots: HashMap<PathBuf, RootState>,
}

#[derive(Debug, Default)]
struct RootState {
    clock: u64,
    snapshot: HashMap<String, FileSig>,
    changes: Vec<(u64, String)>,
    named_cursors: HashMap<String, u64>,
    triggers: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSig {
    len: u64,
    modified_nanos: Option<u128>,
}

enum SinceSpec {
    None,
    Clock(u64),
    Named(String),
    Unknown,
}

impl ServerState {
    pub fn new() -> Self {
        Self::default()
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

        let current_snapshot = scan_files(&canonical)?;
        let changed = changed_paths(&root.snapshot, &current_snapshot);
        root.snapshot = current_snapshot;

        if !changed.is_empty() {
            root.clock = root.clock.saturating_add(1);
            let tick = root.clock;
            for path in changed {
                root.changes.push((tick, path));
            }
            if root.changes.len() > 50_000 {
                let keep_from = root.changes.len() - 50_000;
                root.changes.drain(0..keep_from);
            }
        }

        let since_spec = parse_since_spec(since);
        let (is_fresh_instance, files) = match since_spec {
            SinceSpec::None => (true, root.snapshot.keys().cloned().collect()),
            SinceSpec::Unknown => (true, root.snapshot.keys().cloned().collect()),
            SinceSpec::Clock(clock) => {
                if clock > root.clock {
                    (true, root.snapshot.keys().cloned().collect())
                } else {
                    (false, changed_since(root, clock))
                }
            }
            SinceSpec::Named(name) => {
                let previous = root.named_cursors.insert(name, root.clock);
                match previous {
                    None => (true, root.snapshot.keys().cloned().collect()),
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

    pub fn list_triggers(&mut self, requested_path: &Path) -> Result<Vec<String>, std::io::Error> {
        let canonical = requested_path.canonicalize()?;
        self.ensure_root(&canonical)?;
        let root = self
            .roots
            .get(&canonical)
            .expect("root must exist after ensure_root");
        let mut names = root.triggers.iter().cloned().collect::<Vec<_>>();
        names.sort();
        Ok(names)
    }

    pub fn register_trigger(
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
        root.triggers.insert(name.to_string());
        Ok(())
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
        Ok(())
    }

    fn ensure_root(&mut self, root: &Path) -> Result<(), std::io::Error> {
        if self.roots.contains_key(root) {
            return Ok(());
        }
        let snapshot = scan_files(root)?;
        self.roots.insert(
            root.to_path_buf(),
            RootState {
                clock: 1,
                snapshot,
                ..RootState::default()
            },
        );
        Ok(())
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

fn changed_paths(old: &HashMap<String, FileSig>, new: &HashMap<String, FileSig>) -> Vec<String> {
    let mut changed = BTreeSet::new();

    for (path, sig) in new {
        match old.get(path) {
            None => {
                changed.insert(path.clone());
            }
            Some(prev) if prev != sig => {
                changed.insert(path.clone());
            }
            Some(_) => {}
        }
    }

    for path in old.keys() {
        if !new.contains_key(path) {
            changed.insert(path.clone());
        }
    }

    changed.into_iter().collect()
}

fn scan_files(root: &Path) -> Result<HashMap<String, FileSig>, std::io::Error> {
    let mut out = HashMap::new();
    walk_dir(root, root, &mut out)?;
    Ok(out)
}

fn walk_dir(
    root: &Path,
    current: &Path,
    out: &mut HashMap<String, FileSig>,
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
        let rel = relative.to_string_lossy().to_string();
        out.insert(
            rel,
            FileSig {
                len: meta.len(),
                modified_nanos: meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|dur| dur.as_nanos()),
            },
        );

        if meta.is_dir() {
            walk_dir(root, &path, out)?;
        }
    }
    Ok(())
}

fn should_exclude(relative: &Path) -> bool {
    let Some(first) = relative.components().next() else {
        return false;
    };
    let first = first.as_os_str().to_string_lossy();
    first == ".git" || first == ".jj"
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
            .register_trigger(&base, "jj-background-monitor")
            .expect("register trigger");
        let triggers = state.list_triggers(&base).expect("list triggers");
        assert_eq!(triggers, vec!["jj-background-monitor".to_string()]);

        state
            .remove_trigger(&base, "jj-background-monitor")
            .expect("remove trigger");
        let triggers = state.list_triggers(&base).expect("list triggers");
        assert!(triggers.is_empty());

        fs::remove_dir_all(base).expect("cleanup temp root");
    }
}
