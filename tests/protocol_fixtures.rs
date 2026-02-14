use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::UnixStream;

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("protocol")
        .join(name)
}

fn unique_sock(test_name: &str) -> PathBuf {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!("watchman-fanotify-{test_name}-{ts}.sock"))
}

async fn send_cmd(stream: &mut UnixStream, request: &str) -> serde_json::Value {
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    stream.write_all(b"\n").await.expect("write newline");

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await.expect("read response");
    serde_json::from_str(&line).expect("parse response json")
}

fn assert_has_expected_keys(response: &serde_json::Value, fixture_name: &str) {
    let keys = fs::read_to_string(fixture_path(fixture_name)).expect("read expected keys fixture");
    for key in keys.lines().filter(|line| !line.trim().is_empty()) {
        assert!(
            response.get(key).is_some(),
            "response missing key {key} from fixture {fixture_name}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn protocol_fixtures_have_required_keys() {
    let sock = unique_sock("protocol-fixtures");
    let sock_for_server = sock.clone();
    tokio::spawn(async move {
        let _ = watchman_fanotify::server::serve(&sock_for_server).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut stream = UnixStream::connect(&sock).await.expect("connect socket");

    let version_request = fs::read_to_string(fixture_path("version.request.json"))
        .expect("read version request fixture");
    let version_response = send_cmd(&mut stream, version_request.trim()).await;
    assert_has_expected_keys(&version_response, "version.expect-keys.txt");

    let repo = std::env::temp_dir().join("watchman-fanotify-protocol-fixtures-repo");
    let _ = fs::remove_dir_all(&repo);
    fs::create_dir_all(&repo).expect("create repo dir");
    fs::write(repo.join("a.txt"), "one\n").expect("write seed file");

    let watch_template = fs::read_to_string(fixture_path("watch-project.request.json"))
        .expect("read watch-project request fixture");
    let watch_request = watch_template.replace("__REPO_PATH__", &repo.to_string_lossy());
    let watch_response = send_cmd(&mut stream, watch_request.trim()).await;
    assert_has_expected_keys(&watch_response, "watch-project.expect-keys.txt");

    let query_template =
        fs::read_to_string(fixture_path("query.request.json")).expect("read query request fixture");
    let query_request = query_template.replace("__REPO_PATH__", &repo.to_string_lossy());
    let query_response = send_cmd(&mut stream, query_request.trim()).await;
    assert_has_expected_keys(&query_response, "query.expect-keys.txt");

    let trigger_template = fs::read_to_string(fixture_path("trigger.request.json"))
        .expect("read trigger request fixture");
    let trigger_request = trigger_template.replace("__REPO_PATH__", &repo.to_string_lossy());
    let trigger_response = send_cmd(&mut stream, trigger_request.trim()).await;
    assert_has_expected_keys(&trigger_response, "trigger.expect-keys.txt");

    let trigger_list_template = fs::read_to_string(fixture_path("trigger-list.request.json"))
        .expect("read trigger-list request fixture");
    let trigger_list_request =
        trigger_list_template.replace("__REPO_PATH__", &repo.to_string_lossy());
    let trigger_list_response = send_cmd(&mut stream, trigger_list_request.trim()).await;
    assert_has_expected_keys(&trigger_list_response, "trigger-list.expect-keys.txt");

    let trigger_del_template = fs::read_to_string(fixture_path("trigger-del.request.json"))
        .expect("read trigger-del request fixture");
    let trigger_del_request =
        trigger_del_template.replace("__REPO_PATH__", &repo.to_string_lossy());
    let trigger_del_response = send_cmd(&mut stream, trigger_del_request.trim()).await;
    assert_has_expected_keys(&trigger_del_response, "trigger-del.expect-keys.txt");

    let _ = fs::remove_dir_all(repo);
    let _ = fs::remove_file(sock);
}
