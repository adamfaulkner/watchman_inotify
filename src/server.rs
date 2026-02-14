use std::path::Path;
use std::sync::Arc;

use anyhow::Context;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::sync::Mutex;

use crate::protocol;
use crate::protocol::Command;
use crate::state::ServerState;

pub async fn serve(sock_path: &Path) -> anyhow::Result<()> {
    if sock_path.exists() {
        std::fs::remove_file(sock_path)
            .with_context(|| format!("remove stale socket {}", sock_path.display()))?;
    }

    let listener = UnixListener::bind(sock_path)
        .with_context(|| format!("bind socket {}", sock_path.display()))?;

    let state = Arc::new(Mutex::new(ServerState::new()));

    loop {
        let (stream, _) = listener.accept().await.context("accept socket client")?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = handle_client(stream, state).await {
                eprintln!("client error: {err:#}");
            }
        });
    }
}

async fn handle_client(stream: UnixStream, state: Arc<Mutex<ServerState>>) -> anyhow::Result<()> {
    let (reader_half, mut writer_half) = stream.into_split();
    let mut reader = BufReader::new(reader_half);

    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .await
            .context("read command line")?;
        if read == 0 {
            return Ok(());
        }

        let parsed: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                write_response(&mut writer_half, &protocol::error("invalid json command")).await?;
                continue;
            }
        };

        let response = dispatch_command(parsed, &state).await;
        write_response(&mut writer_half, &response).await?;
    }
}

async fn write_response(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    value: &serde_json::Value,
) -> anyhow::Result<()> {
    let mut out = serde_json::to_vec(value).context("serialize response")?;
    out.push(b'\n');
    writer.write_all(&out).await.context("write response")?;
    Ok(())
}

async fn dispatch_command(
    input: serde_json::Value,
    state: &Arc<Mutex<ServerState>>,
) -> serde_json::Value {
    match protocol::parse_command(&input) {
        Command::Version => protocol::ok_with(serde_json::json!({
            "capabilities": {
                "cmd-query": true,
                "cmd-trigger": true,
                "cmd-trigger-del": true,
                "cmd-trigger-list": true,
                "cmd-watch-project": true,
                "cmd-version": true,
            }
        })),
        Command::WatchProject { path } => {
            let mut lock = state.lock().await;
            match lock.watch_project(Path::new(&path)) {
                Ok(result) => protocol::ok_with(serde_json::json!({
                    "watch": result.watch.display().to_string(),
                    "relative_path": result.relative_path,
                })),
                Err(err) => protocol::error(&format!("watch-project failed: {err}")),
            }
        }
        Command::Query { path, since } => {
            let mut lock = state.lock().await;
            match lock.query(Path::new(&path), since.as_deref()) {
                Ok(result) => protocol::ok_with(serde_json::json!({
                    "clock": result.clock,
                    "is_fresh_instance": result.is_fresh_instance,
                    "files": result.files.into_iter().map(|name| serde_json::json!({"name": name})).collect::<Vec<_>>()
                })),
                Err(err) => protocol::error(&format!("query failed: {err}")),
            }
        }
        Command::TriggerList { path } => {
            let mut lock = state.lock().await;
            match lock.list_triggers(Path::new(&path)) {
                Ok(triggers) => protocol::ok_with(serde_json::json!({
                    "triggers": triggers.into_iter().map(|name| serde_json::json!({"name": name})).collect::<Vec<_>>()
                })),
                Err(err) => protocol::error(&format!("trigger-list failed: {err}")),
            }
        }
        Command::Trigger { path, name } => {
            let mut lock = state.lock().await;
            match lock.register_trigger(Path::new(&path), &name) {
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
    }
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

        let _ = std::fs::remove_dir_all(repo);
        let _ = std::fs::remove_file(sock);
    }
}
