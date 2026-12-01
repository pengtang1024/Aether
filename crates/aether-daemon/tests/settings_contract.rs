#![cfg(unix)]
//! Settings contract: what the UI pushes through `set_settings` must be echoed
//! back, survive a daemon restart, and be rejected when the key or value is
//! unusable.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aether_daemon::{Client, DaemonConfig};
use serde_json::{json, Value};

fn temp_root(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-settings-contract-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(dir.join("plugins")).unwrap();
    dir
}

fn spawn(
    root: &Path,
) -> (
    thread::JoinHandle<Result<(), aether_daemon::DaemonError>>,
    Client,
) {
    let socket = root.join("daemon.sock");
    let config = DaemonConfig {
        download_dir: root.join("downloads"),
        plugins_dir: root.join("plugins"),
        socket: socket.clone(),
        host_version: "0.2.0".into(),
        update_url: None,
        update_public_key: None,
        update_appimage: None,
        max_concurrent: 1,
        max_speed_bps: None,
        retry_max: 0,
        retry_base_secs: 1,
        proxy: None,
        pac_url: None,
        rpc_listen: None,
    };
    let handle = thread::spawn(move || aether_daemon::run(config));
    let mut client = None;
    for _ in 0..100 {
        if let Ok(connected) = Client::connect(&socket) {
            client = Some(connected);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    (handle, client.expect("daemon never became reachable"))
}

fn stop(handle: thread::JoinHandle<Result<(), aether_daemon::DaemonError>>, root: &Path) {
    if let Ok(mut client) = Client::connect(&root.join("daemon.sock")) {
        let _ = client.shutdown();
    }
    let _ = handle.join();
}

/// The payload the settings panel pushes: every field is a plain JSON value,
/// so the daemon must hand back the same types instead of stringifying them.
fn pushed() -> Value {
    json!({
        "max_concurrent": 5,
        "user_agent": "aether-contract",
        "connections": 9,
        "retry_max": 2,
        "bt_trackers": "udp://a.example:1\nudp://b.example:2",
        // `IpMode` is serialised snake_case: "ipv4_only" / "ipv6_only".
        "ip_mode": "ipv4_only",
    })
}

fn assert_pushed(settings: &Value) {
    assert_eq!(settings["max_concurrent"], json!(5), "{settings}");
    assert_eq!(
        settings["user_agent"],
        json!("aether-contract"),
        "{settings}"
    );
    assert_eq!(settings["connections"], json!(9), "{settings}");
    assert_eq!(settings["retry_max"], json!(2), "{settings}");
    assert_eq!(
        settings["bt_trackers"],
        json!("udp://a.example:1\nudp://b.example:2"),
        "{settings}"
    );
    assert_eq!(settings["ip_mode"], json!("ipv4_only"), "{settings}");
    // Numbers stay numbers: the panel reads them with `as_u64`.
    assert!(settings["max_concurrent"].is_number(), "{settings}");
    assert!(settings["connections"].is_number(), "{settings}");
    assert!(settings["retry_max"].is_number(), "{settings}");
}

#[test]
fn settings_roundtrip_survives_restart() {
    let root = temp_root("roundtrip");
    let (handle, mut client) = spawn(&root);

    let stored = client.set_settings(pushed()).unwrap();
    assert_pushed(&stored);
    // `get_settings` reports the same stored state, not just the reply.
    assert_pushed(&client.settings().unwrap());

    // The persisted file is the only thing left after the daemon stops.
    stop(handle, &root);
    let (handle, mut client) = spawn(&root);
    assert_pushed(&client.settings().unwrap());
    stop(handle, &root);
    fs::remove_dir_all(root).ok();
}

#[test]
fn rejects_unknown_key_and_bad_value() {
    let root = temp_root("reject");
    let (handle, mut client) = spawn(&root);

    let unknown = client
        .set_settings(json!({ "bogus": 1 }))
        .unwrap_err()
        .to_string();
    assert!(unknown.contains("unknown setting"), "{unknown}");

    // A string where the scheduler needs a number is refused by `parse_limit`.
    let wrong_type = client
        .set_settings(json!({ "max_speed_bps": "abc" }))
        .unwrap_err()
        .to_string();
    assert!(wrong_type.contains("max_speed_bps"), "{wrong_type}");

    // `parse_limit` accepts 0, but `Settings::validate` rejects a queue with no
    // capacity, so the whole patch fails and the running value is untouched.
    let zero = client
        .set_settings(json!({ "max_concurrent": 0 }))
        .unwrap_err()
        .to_string();
    assert!(zero.contains("max_concurrent"), "{zero}");
    assert!(
        zero.contains("at least 1"),
        "expected the capacity check to reject 0, got {zero}"
    );
    assert_eq!(
        client.settings().unwrap()["max_concurrent"],
        json!(1),
        "a rejected patch must leave the running settings alone"
    );

    stop(handle, &root);
    fs::remove_dir_all(root).ok();
}

#[test]
fn blank_user_agent_clears() {
    let root = temp_root("user-agent");
    let (handle, mut client) = spawn(&root);

    client
        .set_settings(json!({ "user_agent": "aether-x" }))
        .unwrap();
    assert_eq!(client.settings().unwrap()["user_agent"], json!("aether-x"));

    // Whitespace is normalised to "unset" so plugins fall back to their own
    // `Aether/<version>` agent.
    client.set_settings(json!({ "user_agent": "   " })).unwrap();
    assert_eq!(client.settings().unwrap()["user_agent"], Value::Null);

    stop(handle, &root);
    fs::remove_dir_all(root).ok();
}
