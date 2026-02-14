use std::fs;
use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Manifest {
    fixtures: Vec<Fixture>,
}

#[derive(Debug, Deserialize)]
struct Fixture {
    name: String,
    kind: String,
    required_keys: Vec<String>,
}

fn fixture_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("upstream-watchman")
}

#[test]
fn upstream_watchman_fixtures_match_contract() {
    let dir = fixture_dir();
    let manifest_path = dir.join("manifest.json");
    assert!(
        manifest_path.exists(),
        "missing fixture manifest: {}",
        manifest_path.display()
    );

    let manifest: Manifest =
        serde_json::from_slice(&fs::read(&manifest_path).expect("read upstream fixture manifest"))
            .expect("parse upstream fixture manifest");

    let mut error_count = 0;

    for fixture in manifest.fixtures {
        let response_path = dir.join(format!("{}.response.json", fixture.name));
        let request_path = dir.join(format!("{}.request.json", fixture.name));
        assert!(
            request_path.exists(),
            "missing request fixture: {}",
            request_path.display()
        );
        assert!(
            response_path.exists(),
            "missing response fixture: {}",
            response_path.display()
        );

        let response: serde_json::Value = serde_json::from_slice(
            &fs::read(&response_path).expect("read upstream response fixture"),
        )
        .expect("parse upstream response fixture");

        for key in fixture.required_keys {
            assert!(
                response.get(&key).is_some(),
                "fixture {} missing key {}",
                fixture.name,
                key
            );
        }

        match fixture.kind.as_str() {
            "ok" => {
                assert!(
                    response.get("error").is_none(),
                    "fixture {} expected ok but has error",
                    fixture.name
                );
            }
            "error" => {
                error_count += 1;
                let err = response.get("error").and_then(serde_json::Value::as_str);
                assert!(
                    err.is_some() && !err.unwrap_or_default().is_empty(),
                    "fixture {} expected non-empty error",
                    fixture.name
                );
            }
            other => panic!("unknown fixture kind: {other}"),
        }
    }

    assert!(
        error_count >= 2,
        "expected at least two captured error fixtures, found {error_count}"
    );
}
