//! `set_task_limit` input validation. The parser tests pin the exact rule
//! (explicit non-negative integer only); the handler tests prove the parser is
//! wired into the RPC and that a rejected request leaves stored settings alone.

use super::{parse_speed_limit, set_task_limit};
use crate::server::*;
use serde_json::json;

fn request(settings: Value) -> Request {
    Request {
        id: 1,
        method: "set_task_limit".into(),
        url: None,
        plugin: None,
        dir: None,
        task_id: Some("t-limit".into()),
        priority: None,
        settings,
    }
}

#[test]
fn rejects_invalid_speed_limit_values() {
    let invalid = [
        json!({ "max_speed_bps": null }),
        json!({ "max_speed_bps": -1 }),
        json!({ "max_speed_bps": "abc" }),
        json!({ "max_speed_bps": 1.5 }),
        json!({}),
        json!(null),
        json!([]),
        json!("not-an-object"),
    ];
    for settings in invalid {
        let error = parse_speed_limit(&settings).expect_err("invalid limit must be rejected");
        let message = error.to_string();
        assert!(
            message.contains("max_speed_bps"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("non-negative integer"),
            "unexpected error: {message}"
        );
    }
}

#[test]
fn rejects_numbers_outside_u64_range() {
    // A JSON float beyond u64::MAX has no `as_u64()` value and must be
    // rejected, not silently treated as 0.
    let huge = serde_json::Number::from_f64(u64::MAX as f64 * 2.0).unwrap();
    let settings = json!({ "max_speed_bps": huge });
    assert!(parse_speed_limit(&settings).is_err());
}

#[test]
fn accepts_zero_and_positive_integers() {
    assert_eq!(
        parse_speed_limit(&json!({ "max_speed_bps": 0 })).unwrap(),
        0
    );
    assert_eq!(
        parse_speed_limit(&json!({ "max_speed_bps": 1024 })).unwrap(),
        1024
    );
}

/// Bootstrap a state with one task whose speed limit is already set, without
/// binding a socket or starting any plugin.
fn state_with_task() -> (State, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "aether-session-limit-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let plugins_dir = root.join("plugins");
    let download_dir = root.join("downloads");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::create_dir_all(&download_dir).unwrap();
    let config = DaemonConfig {
        download_dir,
        plugins_dir,
        socket: root.join("daemon.sock"),
        host_version: "0.2.0".to_string(),
        update_url: None,
        update_public_key: None,
        update_appimage: None,
        max_concurrent: 1,
        max_speed_bps: None,
        retry_max: 0,
        retry_base_secs: 1,
        rpc_listen: None,
        proxy: None,
        pac_url: None,
    };
    let mut state = State::bootstrap(&config).expect("bootstrap state");
    state
        .store
        .create_task(&NewTask {
            id: "t-limit".into(),
            url: "https://example.com/limit.bin".into(),
            plugin_id: "fake".into(),
            filename: None,
            settings: json!({ "max_speed_bps": 4096 }),
            state: TaskState::Queued,
            priority: 0,
            target_dir: None,
        })
        .unwrap();
    (state, root)
}

fn stored_limit(state: &State) -> Option<u64> {
    state
        .store
        .task("t-limit")
        .unwrap()
        .unwrap()
        .settings
        .get("max_speed_bps")
        .and_then(Value::as_u64)
}

#[test]
fn invalid_request_keeps_existing_task_limit() {
    let (mut state, root) = state_with_task();
    for settings in [
        json!({ "max_speed_bps": null }),
        json!({ "max_speed_bps": -1 }),
        json!({ "max_speed_bps": "abc" }),
        json!({}),
        json!([]),
    ] {
        let error = set_task_limit(&mut state, request(settings))
            .expect_err("invalid request must not report success");
        assert!(error.to_string().contains("max_speed_bps"), "{error}");
        assert_eq!(stored_limit(&state), Some(4096), "stored limit changed");
    }
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn zero_clears_and_positive_updates_the_task_limit() {
    let (mut state, root) = state_with_task();

    let result = set_task_limit(&mut state, request(json!({ "max_speed_bps": 0 }))).unwrap();
    assert_eq!(result["settings"]["max_speed_bps"], Value::Null);
    assert_eq!(stored_limit(&state), None, "zero must clear the limit");

    let result = set_task_limit(&mut state, request(json!({ "max_speed_bps": 2048 }))).unwrap();
    assert_eq!(result["settings"]["max_speed_bps"], json!(2048));
    assert_eq!(stored_limit(&state), Some(2048));

    std::fs::remove_dir_all(root).ok();
}
