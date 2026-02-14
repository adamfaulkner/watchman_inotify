use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Version,
    DebugStatus,
    WatchProject {
        path: String,
    },
    Query {
        path: String,
        since: Option<String>,
    },
    TriggerList {
        path: String,
    },
    Trigger {
        path: String,
        name: String,
        command: Option<Vec<String>>,
    },
    TriggerDel {
        path: String,
        name: String,
    },
    Unknown {
        name: String,
    },
    Invalid,
}

pub fn parse_command(input: &Value) -> Command {
    let Value::Array(parts) = input else {
        return Command::Invalid;
    };
    if parts.is_empty() {
        return Command::Invalid;
    }
    let Some(name) = parts[0].as_str() else {
        return Command::Invalid;
    };

    match name {
        "version" => Command::Version,
        "debug-status" => Command::DebugStatus,
        "watch-project" => {
            let Some(path) = parts.get(1).and_then(Value::as_str) else {
                return Command::Invalid;
            };
            Command::WatchProject {
                path: path.to_owned(),
            }
        }
        "query" => {
            let Some(path) = parts.get(1).and_then(Value::as_str) else {
                return Command::Invalid;
            };
            let since = parts
                .get(2)
                .and_then(Value::as_object)
                .and_then(|obj| obj.get("since"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            Command::Query {
                path: path.to_owned(),
                since,
            }
        }
        "trigger-list" => {
            let Some(path) = parts.get(1).and_then(Value::as_str) else {
                return Command::Invalid;
            };
            Command::TriggerList {
                path: path.to_owned(),
            }
        }
        "trigger" => {
            let Some(path) = parts.get(1).and_then(Value::as_str) else {
                return Command::Invalid;
            };
            let Some(spec) = parts.get(2).and_then(Value::as_object) else {
                return Command::Invalid;
            };
            let Some(name) = spec.get("name").and_then(Value::as_str) else {
                return Command::Invalid;
            };
            let command = spec
                .get("command")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect::<Vec<_>>()
                })
                .filter(|items| !items.is_empty());
            Command::Trigger {
                path: path.to_owned(),
                name: name.to_owned(),
                command,
            }
        }
        "trigger-del" => {
            let Some(path) = parts.get(1).and_then(Value::as_str) else {
                return Command::Invalid;
            };
            let Some(name) = parts.get(2).and_then(Value::as_str) else {
                return Command::Invalid;
            };
            Command::TriggerDel {
                path: path.to_owned(),
                name: name.to_owned(),
            }
        }
        other => Command::Unknown {
            name: other.to_owned(),
        },
    }
}

pub fn ok_with(payload: Value) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "version".to_string(),
        Value::String("watchman-fanotify/0.1.0".to_string()),
    );
    if let Value::Object(map) = payload {
        for (k, v) in map {
            obj.insert(k, v);
        }
    }
    Value::Object(obj)
}

pub fn error(message: &str) -> Value {
    serde_json::json!({
        "version": "watchman-fanotify/0.1.0",
        "error": message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version() {
        let cmd = parse_command(&serde_json::json!(["version"]));
        assert_eq!(cmd, Command::Version);
    }

    #[test]
    fn parse_debug_status() {
        let cmd = parse_command(&serde_json::json!(["debug-status"]));
        assert_eq!(cmd, Command::DebugStatus);
    }

    #[test]
    fn parse_watch_project() {
        let cmd = parse_command(&serde_json::json!(["watch-project", "/tmp/repo"]));
        assert_eq!(
            cmd,
            Command::WatchProject {
                path: "/tmp/repo".to_string()
            }
        );
    }

    #[test]
    fn parse_query_with_since() {
        let cmd = parse_command(&serde_json::json!([
            "query",
            "/tmp/repo",
            {"since": "c:4", "fields": ["name"]}
        ]));
        assert_eq!(
            cmd,
            Command::Query {
                path: "/tmp/repo".to_string(),
                since: Some("c:4".to_string())
            }
        );
    }

    #[test]
    fn parse_trigger_commands() {
        let list = parse_command(&serde_json::json!(["trigger-list", "/tmp/repo"]));
        assert_eq!(
            list,
            Command::TriggerList {
                path: "/tmp/repo".to_string()
            }
        );

        let register = parse_command(&serde_json::json!([
            "trigger",
            "/tmp/repo",
            {"name": "jj-background-monitor", "command": ["jj", "debug", "snapshot"]}
        ]));
        assert_eq!(
            register,
            Command::Trigger {
                path: "/tmp/repo".to_string(),
                name: "jj-background-monitor".to_string(),
                command: Some(vec![
                    "jj".to_string(),
                    "debug".to_string(),
                    "snapshot".to_string()
                ])
            }
        );

        let del = parse_command(&serde_json::json!([
            "trigger-del",
            "/tmp/repo",
            "jj-background-monitor"
        ]));
        assert_eq!(
            del,
            Command::TriggerDel {
                path: "/tmp/repo".to_string(),
                name: "jj-background-monitor".to_string()
            }
        );
    }

    #[test]
    fn parse_unknown() {
        let cmd = parse_command(&serde_json::json!(["clock", "/tmp/repo"]));
        assert_eq!(
            cmd,
            Command::Unknown {
                name: "clock".to_string()
            }
        );
    }
}
