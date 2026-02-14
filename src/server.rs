use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use bytes::BytesMut;
use futures_util::StreamExt;
use serde_bser::de::Bunser;
use serde_bser::de::SliceRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::sync::Mutex;

use crate::protocol;
use crate::protocol::Command;
use crate::state::ServerState;
use crate::telemetry::Telemetry;
use crate::telemetry::log_event;

const WATCHER_BACKOFF_MIN: Duration = Duration::from_millis(200);
const WATCHER_BACKOFF_MAX: Duration = Duration::from_secs(5);

pub async fn serve(sock_path: &Path) -> anyhow::Result<()> {
    if sock_path.exists() {
        std::fs::remove_file(sock_path)
            .with_context(|| format!("remove stale socket {}", sock_path.display()))?;
    }

    let listener = UnixListener::bind(sock_path)
        .with_context(|| format!("bind socket {}", sock_path.display()))?;

    let state = Arc::new(Mutex::new(ServerState::new()));
    let watchers: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
    let backends: Arc<Mutex<HashMap<PathBuf, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let telemetry = Arc::new(Telemetry::default());

    loop {
        let (stream, _) = listener.accept().await.context("accept socket client")?;
        let state = Arc::clone(&state);
        let watchers = Arc::clone(&watchers);
        let backends = Arc::clone(&backends);
        let telemetry = Arc::clone(&telemetry);
        tokio::spawn(async move {
            if let Err(err) = handle_client(stream, state, watchers, backends, telemetry).await {
                eprintln!("client error: {err:#}");
            }
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireMode {
    Unknown,
    Json,
    Bser,
}

async fn handle_client(
    stream: UnixStream,
    state: Arc<Mutex<ServerState>>,
    watchers: Arc<Mutex<HashSet<PathBuf>>>,
    backends: Arc<Mutex<HashMap<PathBuf, String>>>,
    telemetry: Arc<Telemetry>,
) -> anyhow::Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let mut buf = BytesMut::with_capacity(8 * 1024);
    let mut mode = WireMode::Unknown;

    loop {
        let mut scratch = [0_u8; 4096];
        let read = reader.read(&mut scratch).await.context("read socket")?;
        if read == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&scratch[..read]);

        if mode == WireMode::Unknown {
            if let Some(first_non_ws) = buf.iter().copied().find(|b| !b.is_ascii_whitespace()) {
                mode = if first_non_ws == b'[' || first_non_ws == b'{' {
                    WireMode::Json
                } else {
                    WireMode::Bser
                };
            }
        }

        loop {
            let parsed = match mode {
                WireMode::Unknown => None,
                WireMode::Json => take_json_request(&mut buf)?,
                WireMode::Bser => take_bser_request(&mut buf)?,
            };

            let Some(input) = parsed else {
                break;
            };

            let response = dispatch_command(input, &state, &watchers, &backends, &telemetry).await;
            write_response(&mut writer, mode, &response).await?;
        }
    }
}

fn take_json_request(buf: &mut BytesMut) -> anyhow::Result<Option<serde_json::Value>> {
    let Some(pos) = buf.iter().position(|b| *b == b'\n') else {
        return Ok(None);
    };
    let line = buf.split_to(pos + 1);
    let text = std::str::from_utf8(&line)
        .context("json request is not utf8")?
        .trim();
    if text.is_empty() {
        return Ok(None);
    }

    let parsed = serde_json::from_str::<serde_json::Value>(text).context("invalid json command")?;
    Ok(Some(parsed))
}

fn take_bser_request(buf: &mut BytesMut) -> anyhow::Result<Option<serde_json::Value>> {
    let mut bunser = Bunser::new(SliceRead::new(buf.as_ref()));

    let pdu = match bunser.read_pdu() {
        Ok(pdu) => pdu,
        Err(err) => {
            // Behave like watchman_client's splitter: wait for at least a minimal frame before erroring.
            const MIN_FRAME: usize = 16;
            if buf.len() < MIN_FRAME {
                buf.reserve(MIN_FRAME - buf.len());
                return Ok(None);
            }
            return Err(anyhow::anyhow!("invalid bser frame: {err}"));
        }
    };

    let total_size = (pdu.start + pdu.len) as usize;
    if buf.len() < total_size {
        buf.reserve(total_size - buf.len());
        return Ok(None);
    }

    let frame = buf.split_to(total_size).freeze();
    let parsed = serde_bser::from_slice::<serde_bser::value::Value>(&frame)
        .context("failed to decode bser request")?;
    let parsed = bser_value_to_json(parsed);
    Ok(Some(parsed))
}

fn bser_value_to_json(value: serde_bser::value::Value) -> serde_json::Value {
    match value {
        serde_bser::value::Value::Array(items) => serde_json::Value::Array(
            items
                .into_iter()
                .map(bser_value_to_json)
                .collect::<Vec<_>>(),
        ),
        serde_bser::value::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, bser_value_to_json(v)))
                .collect::<serde_json::Map<_, _>>(),
        ),
        serde_bser::value::Value::ByteString(bs) => {
            serde_json::Value::String(String::from_utf8_lossy(bs.as_bytes()).to_string())
        }
        serde_bser::value::Value::Utf8String(s) => serde_json::Value::String(s),
        serde_bser::value::Value::Integer(i) => serde_json::Value::Number(i.into()),
        serde_bser::value::Value::Real(f) => serde_json::Number::from_f64(f)
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        serde_bser::value::Value::Bool(b) => serde_json::Value::Bool(b),
        serde_bser::value::Value::Null => serde_json::Value::Null,
    }
}

async fn write_response(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    mode: WireMode,
    value: &serde_json::Value,
) -> anyhow::Result<()> {
    match mode {
        WireMode::Unknown => Ok(()),
        WireMode::Json => {
            let mut out = serde_json::to_vec(value).context("serialize json response")?;
            out.push(b'\n');
            writer
                .write_all(&out)
                .await
                .context("write json response")?;
            Ok(())
        }
        WireMode::Bser => {
            let mut out = Vec::new();
            serde_bser::ser::serialize(&mut out, value).context("serialize bser response")?;
            writer
                .write_all(&out)
                .await
                .context("write bser response")?;
            Ok(())
        }
    }
}

async fn ensure_root_watcher(
    root: PathBuf,
    state: &Arc<Mutex<ServerState>>,
    watchers: &Arc<Mutex<HashSet<PathBuf>>>,
    backends: &Arc<Mutex<HashMap<PathBuf, String>>>,
    telemetry: &Arc<Telemetry>,
) {
    {
        let lock = watchers.lock().await;
        if lock.contains(&root) {
            return;
        }
    }

    let mut lock = watchers.lock().await;
    if lock.contains(&root) {
        return;
    }
    lock.insert(root.clone());
    drop(lock);

    start_watcher_supervisor(
        root,
        Arc::clone(state),
        Arc::clone(backends),
        Arc::clone(telemetry),
    );
}

fn start_watcher_supervisor(
    root: PathBuf,
    state: Arc<Mutex<ServerState>>,
    backends: Arc<Mutex<HashMap<PathBuf, String>>>,
    telemetry: Arc<Telemetry>,
) {
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                eprintln!(
                    "watcher supervisor failed to start runtime for {}: {err}",
                    root.display()
                );
                return;
            }
        };

        let mut backoff = WATCHER_BACKOFF_MIN;
        loop {
            telemetry
                .watcher_sessions_started
                .fetch_add(1, Ordering::Relaxed);
            let outcome = rt.block_on(run_watcher_session(&root, &state, &backends, &telemetry));
            match outcome {
                Ok(()) => {
                    log_event(
                        "watcher_session_ended",
                        &[
                            ("root", root.display().to_string()),
                            ("restart_backoff_ms", backoff.as_millis().to_string()),
                        ],
                    );
                }
                Err(err) => {
                    telemetry
                        .watcher_sessions_failed
                        .fetch_add(1, Ordering::Relaxed);
                    log_event(
                        "watcher_session_failed",
                        &[
                            ("root", root.display().to_string()),
                            ("error", err.to_string()),
                            ("restart_backoff_ms", backoff.as_millis().to_string()),
                        ],
                    );
                }
            }

            telemetry
                .watcher_restarts_total
                .fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(backoff);
            backoff = std::cmp::min(backoff.saturating_mul(2), WATCHER_BACKOFF_MAX);
        }
    });
}

async fn run_watcher_session(
    root: &Path,
    state: &Arc<Mutex<ServerState>>,
    backends: &Arc<Mutex<HashMap<PathBuf, String>>>,
    telemetry: &Arc<Telemetry>,
) -> anyhow::Result<()> {
    let root_text = root.to_string_lossy().to_string();
    let mut watch = wtr_watcher::Watch::try_new(&root_text)
        .map_err(|err| anyhow::anyhow!("open watcher failed: {err}"))?;
    let mut selected_backend = detect_backend_from_open_fds();
    {
        let mut lock = backends.lock().await;
        lock.insert(root.to_path_buf(), selected_backend.clone());
    }

    log_event(
        "watcher_session_started",
        &[
            ("root", root.display().to_string()),
            ("selected_backend", selected_backend.clone()),
        ],
    );

    while let Some(ev) = watch.next().await {
        if matches!(ev.path_type, wtr_watcher::PathType::Watcher) {
            let runtime_backend = detect_backend_from_open_fds();
            if runtime_backend != selected_backend {
                selected_backend = runtime_backend.clone();
                let mut lock = backends.lock().await;
                lock.insert(root.to_path_buf(), runtime_backend.clone());
                log_event(
                    "watcher_backend_detected",
                    &[
                        ("root", root.display().to_string()),
                        ("selected_backend", runtime_backend),
                    ],
                );
            }
            log_event(
                "watcher_internal_event",
                &[
                    ("root", root.display().to_string()),
                    ("message", ev.path_name),
                ],
            );
            continue;
        }

        let mut guard = state.lock().await;
        let _ = guard.record_event(root, &ev.path_name);
        if let Some(assoc) = ev.associated_path_name.as_deref() {
            let _ = guard.record_event(root, assoc);
        }
        telemetry
            .events_ingested_total
            .fetch_add(1, Ordering::Relaxed);
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn detect_backend_from_open_fds() -> String {
    let Ok(read_dir) = std::fs::read_dir("/proc/self/fd") else {
        return "unknown".to_string();
    };
    let mut saw_inotify = false;
    for entry in read_dir.flatten() {
        let Ok(link) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let text = link.to_string_lossy();
        if text.contains("anon_inode:[fanotify]") {
            return "fanotify".to_string();
        }
        if text.contains("anon_inode:inotify") || text.contains("anon_inode:[inotify]") {
            saw_inotify = true;
        }
    }
    if saw_inotify {
        "inotify-fallback".to_string()
    } else {
        "unknown".to_string()
    }
}

#[cfg(not(target_os = "linux"))]
fn detect_backend_from_open_fds() -> String {
    "non-linux-fallback".to_string()
}

async fn dispatch_command(
    input: serde_json::Value,
    state: &Arc<Mutex<ServerState>>,
    watchers: &Arc<Mutex<HashSet<PathBuf>>>,
    backends: &Arc<Mutex<HashMap<PathBuf, String>>>,
    telemetry: &Arc<Telemetry>,
) -> serde_json::Value {
    telemetry.commands_total.fetch_add(1, Ordering::Relaxed);
    let response = match protocol::parse_command(&input) {
        Command::Version => protocol::ok_with(serde_json::json!({
            "capabilities": {
                "cmd-debug-status": true,
                "cmd-query": true,
                "cmd-trigger": true,
                "cmd-trigger-del": true,
                "cmd-trigger-list": true,
                "cmd-watch-project": true,
                "cmd-version": true,
            }
        })),
        Command::DebugStatus => {
            let mut lock = state.lock().await;
            let backend_by_root = backends.lock().await.clone();
            let roots = match lock.debug_stats() {
                Ok(roots) => roots
                    .into_iter()
                    .map(|r| {
                        let backend = backend_by_root
                            .iter()
                            .find_map(|(path, name)| {
                                if path.display().to_string() == r.root {
                                    Some(name.clone())
                                } else {
                                    None
                                }
                            })
                            .unwrap_or_else(|| "unknown".to_string());
                        serde_json::json!({
                            "root": r.root,
                            "backend": backend,
                            "clock": r.clock,
                            "known_files": r.known_files,
                            "changes": r.changes,
                            "named_cursors": r.named_cursors,
                            "triggers": r.triggers,
                        })
                    })
                    .collect::<Vec<_>>(),
                Err(err) => {
                    return protocol::error(&format!("debug-status failed: {err}"));
                }
            };
            let snap = telemetry.snapshot();
            protocol::ok_with(serde_json::json!({
                "metrics": {
                    "commands_total": snap.commands_total,
                    "command_errors_total": snap.command_errors_total,
                    "watcher_sessions_started": snap.watcher_sessions_started,
                    "watcher_sessions_failed": snap.watcher_sessions_failed,
                    "watcher_restarts_total": snap.watcher_restarts_total,
                    "events_ingested_total": snap.events_ingested_total
                },
                "roots": roots,
            }))
        }
        Command::WatchProject { path } => {
            let watch_result = {
                let mut lock = state.lock().await;
                lock.watch_project(Path::new(&path))
            };

            match watch_result {
                Ok(result) => {
                    ensure_root_watcher(result.watch.clone(), state, watchers, backends, telemetry)
                        .await;
                    protocol::ok_with(serde_json::json!({
                        "watch": result.watch.display().to_string(),
                        "relative_path": result.relative_path,
                        "watcher": "watchman-fanotify",
                    }))
                }
                Err(err) => protocol::error(&format!("watch-project failed: {err}")),
            }
        }
        Command::Query { path, since } => {
            let mut lock = state.lock().await;
            match lock.query(Path::new(&path), since.as_deref()) {
                Ok(result) => protocol::ok_with(serde_json::json!({
                    "clock": result.clock,
                    "is_fresh_instance": result.is_fresh_instance,
                    "files": result.files
                })),
                Err(err) => protocol::error(&format!("query failed: {err}")),
            }
        }
        Command::TriggerList { path } => {
            let mut lock = state.lock().await;
            match lock.list_triggers(Path::new(&path)) {
                Ok(triggers) => protocol::ok_with(serde_json::json!({
                    "triggers": triggers.into_iter().map(|spec| {
                        serde_json::json!({
                            "name": spec.name,
                            "command": spec.command
                        })
                    }).collect::<Vec<_>>()
                })),
                Err(err) => protocol::error(&format!("trigger-list failed: {err}")),
            }
        }
        Command::Trigger {
            path,
            name,
            command,
        } => {
            let mut lock = state.lock().await;
            match lock.register_trigger(Path::new(&path), &name, command.clone()) {
                Ok(()) => protocol::ok_with(serde_json::json!({"triggerid": name})),
                Err(err) => protocol::error(&format!("trigger failed: {err}")),
            }
        }
        Command::TriggerDel { path, name } => {
            let mut lock = state.lock().await;
            match lock.remove_trigger(Path::new(&path), &name) {
                Ok(()) => protocol::ok_with(serde_json::json!({"deleted": true, "trigger": name})),
                Err(err) => protocol::error(&format!("trigger-del failed: {err}")),
            }
        }
        Command::Unknown { name } => protocol::error(&format!("unknown command: {name}")),
        Command::Invalid => protocol::error("invalid command payload"),
    };

    if response.get("error").is_some() {
        telemetry
            .command_errors_total
            .fetch_add(1, Ordering::Relaxed);
    }
    response
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::AsyncBufReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::io::BufReader;
    use tokio::net::UnixStream;

    use super::*;

    fn test_sock_path(test_name: &str) -> std::path::PathBuf {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("watchman-fanotify-{test_name}-{ts}.sock"))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn serves_version_watch_project_and_query() {
        let sock = test_sock_path("version-watch-project");
        let sock_for_server = sock.clone();
        tokio::spawn(async move {
            let _ = serve(&sock_for_server).await;
        });

        tokio::time::sleep(Duration::from_millis(50)).await;

        let stream = UnixStream::connect(&sock)
            .await
            .expect("connect test socket");
        let (reader_half, mut writer_half) = stream.into_split();
        let mut reader = BufReader::new(reader_half);

        writer_half
            .write_all(b"[\"version\"]\n")
            .await
            .expect("write version command");
        let mut version_line = String::new();
        reader
            .read_line(&mut version_line)
            .await
            .expect("read version response");
        let version_json: serde_json::Value =
            serde_json::from_str(&version_line).expect("valid json response");
        assert!(version_json.get("version").is_some());

        let repo = std::env::temp_dir().join("watchman-fanotify-server-test-repo");
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).expect("create repo dir");
        std::fs::write(repo.join("a.txt"), "one\n").expect("write file");

        let watch_cmd = format!("[\"watch-project\",\"{}\"]\n", repo.display());
        writer_half
            .write_all(watch_cmd.as_bytes())
            .await
            .expect("write watch-project command");

        let mut watch_line = String::new();
        reader
            .read_line(&mut watch_line)
            .await
            .expect("read watch-project response");
        let watch_json: serde_json::Value =
            serde_json::from_str(&watch_line).expect("valid json response");
        assert_eq!(
            watch_json.get("watch").and_then(serde_json::Value::as_str),
            Some(
                repo.canonicalize()
                    .expect("canonical path")
                    .to_string_lossy()
                    .as_ref()
            )
        );

        let query_cmd = format!(
            "[\"query\",\"{}\",{{\"since\":\"c:0\",\"fields\":[\"name\"]}}]\n",
            repo.display()
        );
        writer_half
            .write_all(query_cmd.as_bytes())
            .await
            .expect("write query command");

        let mut query_line = String::new();
        reader
            .read_line(&mut query_line)
            .await
            .expect("read query response");
        let query_json: serde_json::Value =
            serde_json::from_str(&query_line).expect("valid json response");
        assert!(query_json.get("clock").is_some());
        assert!(query_json.get("files").is_some());

        let trigger_cmd = format!(
            "[\"trigger\",\"{}\",{{\"name\":\"jj-background-monitor\",\"command\":[\"jj\",\"debug\",\"snapshot\"]}}]\n",
            repo.display()
        );
        writer_half
            .write_all(trigger_cmd.as_bytes())
            .await
            .expect("write trigger command");
        let mut trigger_line = String::new();
        reader
            .read_line(&mut trigger_line)
            .await
            .expect("read trigger response");
        let trigger_json: serde_json::Value =
            serde_json::from_str(&trigger_line).expect("valid json response");
        assert_eq!(
            trigger_json
                .get("triggerid")
                .and_then(serde_json::Value::as_str),
            Some("jj-background-monitor")
        );

        let trigger_list_cmd = format!("[\"trigger-list\",\"{}\"]\n", repo.display());
        writer_half
            .write_all(trigger_list_cmd.as_bytes())
            .await
            .expect("write trigger-list command");
        let mut trigger_list_line = String::new();
        reader
            .read_line(&mut trigger_list_line)
            .await
            .expect("read trigger-list response");
        let trigger_list_json: serde_json::Value =
            serde_json::from_str(&trigger_list_line).expect("valid json response");
        assert!(trigger_list_json.get("triggers").is_some());

        let trigger_del_cmd = format!(
            "[\"trigger-del\",\"{}\",\"jj-background-monitor\"]\n",
            repo.display()
        );
        writer_half
            .write_all(trigger_del_cmd.as_bytes())
            .await
            .expect("write trigger-del command");
        let mut trigger_del_line = String::new();
        reader
            .read_line(&mut trigger_del_line)
            .await
            .expect("read trigger-del response");
        let trigger_del_json: serde_json::Value =
            serde_json::from_str(&trigger_del_line).expect("valid json response");
        assert_eq!(
            trigger_del_json
                .get("deleted")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );

        writer_half
            .write_all(b"[\"debug-status\"]\n")
            .await
            .expect("write debug-status command");
        let mut debug_line = String::new();
        reader
            .read_line(&mut debug_line)
            .await
            .expect("read debug-status response");
        let debug_json: serde_json::Value =
            serde_json::from_str(&debug_line).expect("valid json response");
        assert!(debug_json.get("metrics").is_some());
        assert!(debug_json.get("roots").is_some());

        let _ = std::fs::remove_dir_all(repo);
        let _ = std::fs::remove_file(sock);
    }
}
