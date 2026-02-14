use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Component;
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
    known_files: HashSet<String>,
    changes: Vec<(u64, String)>,
    named_cursors: HashMap<String, u64>,
    triggers: HashSet<String>,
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

        // Reconcile on-disk state in case watcher events were delayed/missed.
        let current_files = scan_files(&canonical)?;
        let changed = changed_entries(&root.known_files, &current_files);
        if !changed.is_empty() {
            root.clock = root.clock.saturating_add(1);
            for path in changed {
                root.changes.push((root.clock, path));
            }
            if root.changes.len() > 50_000 {
                let keep_from = root.changes.len() - 50_000;
                root.changes.drain(0..keep_from);
            }
            root.known_files = current_files;
        }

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
                let previous = root.named_cursors.insert(name, root.clock);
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
        if root.changes.len() > 50_000 {
            let keep_from = root.changes.len() - 50_000;
            root.changes.drain(0..keep_from);
        }

        let abs = canonical.join(&relative);
        if abs.exists() {
            root.known_files.insert(relative);
        } else {
            root.known_files.remove(&relative);
        }

        Ok(())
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
        let known_files = scan_files(root)?;
        self.roots.insert(
            root.to_path_buf(),
            RootState {
                clock: 1,
                known_files,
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

    // Remove leading ./ style components.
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
}
