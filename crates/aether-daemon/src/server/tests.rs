use crate::server::*;

use serde_json::json;
use std::fs;

#[test]
fn staging_falls_back_when_the_preferred_path_is_blocked() {
    let root = std::env::temp_dir().join(format!(
        "aether-staging-fallback-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let blocker = root.join("not-a-directory");
    fs::write(&blocker, b"x").unwrap();
    let preferred = blocker.join("staging");
    let fallback = root.join("fallback").join("staging");
    let chosen = super::create_dir_with_fallback(&preferred, &fallback).unwrap();
    assert_eq!(chosen, fallback);
    assert!(fallback.is_dir());
    fs::remove_dir_all(root).ok();
}

#[test]
fn splits_the_global_limit_without_overshooting() {
    let tasks = vec![("a".to_string(), None), ("b".to_string(), None)];
    let shares = super::distribute_budget(Some(1000), &tasks);
    assert_eq!(shares["a"] + shares["b"], 1000);

    // An explicit limit below its fair share keeps it and frees the rest.
    let tasks = vec![("a".to_string(), Some(100)), ("b".to_string(), None)];
    let shares = super::distribute_budget(Some(1000), &tasks);
    assert_eq!(shares["a"], 100);
    assert_eq!(shares["b"], 900);

    // An explicit limit above its fair share is capped, so the sum holds.
    let tasks = vec![("a".to_string(), Some(600)), ("b".to_string(), Some(600))];
    let shares = super::distribute_budget(Some(1000), &tasks);
    assert_eq!(shares["a"] + shares["b"], 1000);

    // Without a global limit only explicit per-task limits apply.
    let shares = super::distribute_budget(None, &[("a".to_string(), Some(50))]);
    assert_eq!(shares["a"], 50);
    let shares = super::distribute_budget(None, &[("a".to_string(), None)]);
    assert_eq!(shares["a"], 0);
}

#[test]
fn parses_task_checksums() {
    let hex = "a".repeat(64);
    let checksum = parse_checksum(&json!({ "checksum": format!("sha-256={hex}") }))
        .unwrap()
        .unwrap();
    assert_eq!(checksum.value, hex);

    let object = json!({ "checksum": { "algorithm": "SHA256", "value": hex } });
    assert!(parse_checksum(&object).unwrap().is_some());
    assert!(parse_checksum(&json!({ "checksum": "md5=abc" })).is_err());
    assert!(parse_checksum(&json!({ "checksum": "sha256=short" })).is_err());
    assert!(parse_checksum(&json!({})).unwrap().is_none());
}

#[test]
fn schedule_window_decides_by_clock_time() {
    let window = (Some(true), Some("01:00"), Some("07:00"));

    // Inside the window.
    assert!(schedule_active(window.0, window.1, window.2, 60));
    assert!(schedule_active(window.0, window.1, window.2, 6 * 60 + 59));
    // Outside the window.
    assert!(!schedule_active(window.0, window.1, window.2, 0));
    assert!(!schedule_active(window.0, window.1, window.2, 7 * 60));
    assert!(!schedule_active(window.0, window.1, window.2, 12 * 60));

    // Overnight windows (end < start) wrap midnight.
    assert!(schedule_active(
        Some(true),
        Some("22:00"),
        Some("07:00"),
        23 * 60
    ));
    assert!(schedule_active(
        Some(true),
        Some("22:00"),
        Some("07:00"),
        2 * 60
    ));
    assert!(!schedule_active(
        Some(true),
        Some("22:00"),
        Some("07:00"),
        12 * 60
    ));

    // Disabled or incomplete schedules never stall the queue.
    assert!(schedule_active(None, Some("01:00"), Some("07:00"), 12 * 60));
    assert!(schedule_active(
        Some(false),
        Some("01:00"),
        Some("07:00"),
        12 * 60
    ));
    assert!(schedule_active(Some(true), Some("01:00"), None, 12 * 60));
    assert!(schedule_active(
        Some(true),
        Some("bad"),
        Some("07:00"),
        12 * 60
    ));
}

#[test]
fn task_connections_override_the_daemon_default() {
    // A task-level setting wins over the settings-page default.
    assert_eq!(super::task_connections(&json!({"connections": 8}), 4), 8);
    // Without it, the daemon-wide value applies.
    assert_eq!(super::task_connections(&json!({}), 4), 4);
    // Values the engine clamps are clamped here too, never widened.
    assert_eq!(super::task_connections(&json!({"connections": 99}), 4), 16);
    assert_eq!(super::task_connections(&json!({"connections": 0}), 4), 1);
}

#[test]
fn out_of_range_task_connections_are_rejected_at_add_time() {
    assert!(super::validate_task_connections(&json!({"connections": 8})).is_ok());
    assert!(super::validate_task_connections(&json!({})).is_ok());
    assert!(super::validate_task_connections(&json!({"connections": 0})).is_err());
    assert!(super::validate_task_connections(&json!({"connections": 17})).is_err());
    assert!(super::validate_task_connections(&json!({"connections": "8"})).is_err());
}

/// Smoke test for the daemon event loop: it serves a plain RPC, turns an
/// unknown method into a protocol error, and exits after dispatching
/// `shutdown`. The loop is driven through a hand-fed command channel (the
/// same `Command` the socket transport sends) instead of a real client, so no
/// socket, no accept thread and no polling are involved.
#[test]
fn event_loop_serves_ping_and_stops_on_shutdown() {
    let root = std::env::temp_dir().join(format!(
        "aether-event-loop-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let plugins_dir = root.join("plugins");
    let download_dir = root.join("downloads");
    fs::create_dir_all(&plugins_dir).unwrap();
    fs::create_dir_all(&download_dir).unwrap();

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

    let (tx, rx) = std::sync::mpsc::channel::<Command>();
    let mut pending = Vec::new();
    for (id, method) in [(1_u64, "ping"), (2, "bogus"), (3, "shutdown")] {
        let (respond, respond_rx) = std::sync::mpsc::channel::<Response>();
        tx.send(Command {
            request: Request {
                id,
                method: method.to_string(),
                url: None,
                plugin: None,
                dir: None,
                task_id: None,
                priority: None,
                settings: serde_json::Value::Null,
            },
            respond,
            subscriber: None,
            written: None,
        })
        .expect("queue command");
        pending.push((id, method, respond_rx));
    }
    // Dropping the sender is safe: queued commands are still delivered, and if
    // the loop somehow ignored `shutdown` it ends on the disconnect instead of
    // hanging the test.
    drop(tx);

    let accept_thread = std::thread::spawn(|| {});
    event_loop(&mut state, rx, accept_thread).expect("event loop returns after shutdown");

    let mut responses = Vec::new();
    for (id, method, respond_rx) in pending {
        let response = respond_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("no response for {method}"));
        assert_eq!(response.id, id);
        responses.push((method, response));
    }

    let (_, ping) = &responses[0];
    assert!(ping.ok, "ping failed: {:?}", ping.error);
    let result = ping.result.as_ref().expect("ping must return a result");
    assert_eq!(result["ok"], json!(true));

    let (_, bogus) = &responses[1];
    assert!(!bogus.ok, "an unknown method must not report success");
    let error = bogus
        .error
        .as_deref()
        .expect("unknown method needs an error");
    assert!(
        error.contains("unknown method"),
        "unexpected error for an unknown method: {error}"
    );

    // Reaching this point means event_loop() already returned on `shutdown`.
    let (_, shutdown) = &responses[2];
    assert!(shutdown.ok, "shutdown failed: {:?}", shutdown.error);

    fs::remove_dir_all(root).ok();
}
/// Cancel latches are a double-cancel guard, not state: a plugin that died
/// between the `Cancel` send and its ack (or an `ensure_process` respawn that
/// never learned about it) must not keep `resume` refusing forever.
#[test]
fn stale_cancel_latches_expire_after_the_ttl() {
    let root = std::env::temp_dir().join(format!(
        "aether-cancel-sweep-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let plugins_dir = root.join("plugins");
    let download_dir = root.join("downloads");
    fs::create_dir_all(&plugins_dir).unwrap();
    fs::create_dir_all(&download_dir).unwrap();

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

    state.arm_cancel("oldest");
    state.arm_cancel("newer");
    assert!(state.cancel_armed("oldest"));
    assert!(state.cancel_armed("newer"));

    // A fresh latch is well inside the TTL.
    assert!(
        state
            .sweep_cancel_latches(std::time::Duration::from_secs(30))
            .is_empty(),
        "a just-armed latch must survive the sweep"
    );
    assert!(state.cancel_armed("oldest"));

    // Everything is older than a zero TTL; the sweep reports arm order so the
    // operator log is deterministic.
    let swept = state.sweep_cancel_latches(std::time::Duration::ZERO);
    assert_eq!(swept, vec!["oldest".to_string(), "newer".to_string()]);
    assert!(!state.cancel_armed("oldest"));
    assert!(!state.cancel_armed("newer"));

    // Disarming is idempotent and reports how long it had been armed.
    state.arm_cancel("acked");
    assert!(state.disarm_cancel("acked").is_some());
    assert!(state.disarm_cancel("acked").is_none());

    fs::remove_dir_all(root).ok();
}
/// Bootstrap a daemon state over a private temporary root, without binding a
/// socket or starting any thread.
fn test_state(label: &str) -> (State, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "aether-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let plugins_dir = root.join("plugins");
    let download_dir = root.join("downloads");
    fs::create_dir_all(&plugins_dir).unwrap();
    fs::create_dir_all(&download_dir).unwrap();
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
    let state = State::bootstrap(&config).expect("bootstrap state");
    (state, root)
}

fn progress_event(
    task_id: &str,
    seq: u64,
    downloaded: u64,
    total: u64,
    speed: u64,
) -> PluginEventEnvelope {
    PluginEventEnvelope {
        plugin_id: "fake".into(),
        event: PluginEvent::Progress {
            task_id: task_id.into(),
            seq,
            downloaded,
            total: Some(total),
            speed_bps: speed,
            eta_secs: None,
            connections: 1,
            chunks_done: None,
            chunks_total: None,
        },
    }
}

/// A progress frame from a task that holds no running execution must not move
/// its row. `update_progress` rewrites `downloaded`/`speed_bps` in every case,
/// so an in-flight frame arriving after a pause used to walk the row backwards.
#[test]
fn progress_from_a_paused_task_does_not_touch_its_row() {
    let (mut state, root) = test_state("paused-progress");
    state
        .store
        .create_task(&NewTask {
            id: "t-paused".into(),
            url: "https://example.com/p.bin".into(),
            plugin_id: "fake".into(),
            filename: None,
            settings: json!({}),
            state: TaskState::Paused,
            priority: 0,
            target_dir: None,
        })
        .unwrap();
    state
        .store
        .update_progress("t-paused", 500, Some(1000), 42)
        .unwrap();
    // In-process pause: the execution is still live, it just has no slot.
    state.live.insert("t-paused".into());

    handle_event(&mut state, progress_event("t-paused", 1, 100, 1000, 999));

    let row = state.store.task("t-paused").unwrap().unwrap();
    assert_eq!(row.state, TaskState::Paused);
    assert_eq!(row.downloaded, 500, "a paused row must not move backwards");
    assert_eq!(row.speed_bps, 42);
    fs::remove_dir_all(root).ok();
}

/// A straggler frame from an earlier execution keeps its total (that fact does
/// not go stale) but must not regress `downloaded` or the speed.
#[test]
fn a_straggler_progress_frame_is_dropped_after_the_high_water_mark() {
    let (mut state, root) = test_state("progress-seq");
    state
        .store
        .create_task(&NewTask {
            id: "t-seq".into(),
            url: "https://example.com/s.bin".into(),
            plugin_id: "fake".into(),
            filename: None,
            settings: json!({}),
            state: TaskState::Running,
            priority: 0,
            target_dir: None,
        })
        .unwrap();
    state.active.insert("t-seq".into());
    state.live.insert("t-seq".into());

    handle_event(&mut state, progress_event("t-seq", 5, 800, 1000, 100));
    let row = state.store.task("t-seq").unwrap().unwrap();
    assert_eq!(row.downloaded, 800);

    handle_event(&mut state, progress_event("t-seq", 3, 300, 2000, 10));
    let row = state.store.task("t-seq").unwrap().unwrap();
    assert_eq!(row.downloaded, 800, "a straggler must not rewind progress");
    assert_eq!(row.speed_bps, 100);
    assert_eq!(row.total, Some(2000), "the total is still news");
    fs::remove_dir_all(root).ok();
}

/// A new execution numbers its frames from zero again; keeping the old
/// high-water mark would silently drop every frame of the resumed download.
#[test]
fn a_new_execution_starts_its_progress_sequence_over() {
    let (mut state, root) = test_state("progress-reset");
    state
        .store
        .create_task(&NewTask {
            id: "t-reset".into(),
            url: "https://example.com/r.bin".into(),
            plugin_id: "fake".into(),
            filename: None,
            settings: json!({}),
            state: TaskState::Running,
            priority: 0,
            target_dir: None,
        })
        .unwrap();
    state.active.insert("t-reset".into());
    state.live.insert("t-reset".into());

    handle_event(&mut state, progress_event("t-reset", 9, 900, 1000, 50));
    state.clear_progress_seq("t-reset");
    handle_event(&mut state, progress_event("t-reset", 1, 100, 1000, 10));

    let row = state.store.task("t-reset").unwrap().unwrap();
    assert_eq!(row.downloaded, 100, "a fresh execution must be accepted");
    fs::remove_dir_all(root).ok();
}
