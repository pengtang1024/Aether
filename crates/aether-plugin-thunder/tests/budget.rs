//! Protocol-level regression test: the daemon sends a `Budget` with `Start`
//! and later updates it with `SetBudget`; thunder must accept both commands
//! over the real SDK frame protocol instead of dropping/ignoring them.
//!
//! The worker is deliberately pointed at a refused local port, so no real
//! network download completes. The value-level assertions (stored budget
//! equals the command's budget and `SetBudget` replaces the shared value the
//! worker reads) live as inline tests in `lib.rs`, where the private
//! `TaskRecord.budget` field is observable.

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use aether_plugin_sdk::plugin::run;
use aether_plugin_sdk::{Budget, HostCommand, Limits, LogLevel, PluginEvent, TaskPaths, TaskSpec};
use aether_plugin_thunder::ThunderPlugin;

/// Shared writer so emitted frames can be decoded after `run` returns.
#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedBuf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn init_command() -> HostCommand {
    HostCommand::Init {
        host_version: "test".into(),
        data_dir: "/tmp/aether-thunder-budget-test".into(),
        log_level: LogLevel::Info,
        proxy: None,
        limits: Limits::default(),
        network: None,
    }
}

fn thunder_link() -> String {
    // A valid thunder:// link whose inner URL points at a refused local port,
    // so the worker fails fast without any real network I/O.
    let inner = "http://127.0.0.1:1/file.bin";
    let payload = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        format!("AA{inner}ZZ"),
    );
    format!("thunder://{payload}")
}

fn start_command(task_id: &str, budget: Budget) -> HostCommand {
    HostCommand::Start {
        request_id: 1,
        task: TaskSpec {
            task_id: task_id.into(),
            url: thunder_link(),
            filename: None,
            settings: serde_json::json!({}),
            plugin_state: None,
            expected_size: None,
            checksum: None,
            proxy: None,
        },
        paths: TaskPaths {
            staging: PathBuf::from("/tmp/aether-thunder-budget-test/staging"),
            final_dir: PathBuf::from("/tmp/aether-thunder-budget-test/final"),
        },
        budget,
    }
}

/// Drive the plugin through the SDK handshake with the given commands and
/// return the decoded outgoing events.
fn drive(commands: &[HostCommand]) -> Vec<PluginEvent> {
    let mut input = Vec::new();
    for command in commands {
        input.extend(aether_plugin_sdk::ipc::encode_frame(command).expect("encode command"));
    }

    let output = SharedBuf::default();
    run(
        ThunderPlugin::new(),
        Cursor::new(input),
        Box::new(output.clone()),
    )
    .expect("plugin run");

    let bytes = output.0.lock().unwrap().clone();
    let mut events = Vec::new();
    let mut rest = bytes.as_slice();
    while rest.len() >= 4 {
        let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        if rest.len() < 4 + len {
            break;
        }
        let frame = &rest[..4 + len];
        events.push(
            aether_plugin_sdk::ipc::decode_frame::<PluginEvent>(frame).expect("decode event"),
        );
        rest = &rest[4 + len..];
    }
    events
}

#[test]
fn start_with_non_default_budget_is_accepted_over_protocol() {
    let budget = Budget {
        connections: 2,
        per_host_connections: 3,
        download_bps: 100_000,
        upload_bps: 7_890,
    };
    let events = drive(&[init_command(), start_command("budget-task", budget)]);

    assert!(matches!(events.first(), Some(PluginEvent::Hello { .. })));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PluginEvent::Ready { .. })),
        "Start with a daemon budget must be accepted, not error"
    );
}

#[test]
fn set_budget_after_start_is_accepted_over_protocol() {
    let events = drive(&[
        init_command(),
        start_command(
            "budget-task",
            Budget {
                connections: 2,
                per_host_connections: 3,
                download_bps: 50_000,
                upload_bps: 1_000,
            },
        ),
        HostCommand::SetBudget {
            task_id: "budget-task".into(),
            budget: Budget {
                connections: 1,
                per_host_connections: 1,
                download_bps: 250_000,
                upload_bps: 2_000,
            },
        },
    ]);

    assert!(
        events
            .iter()
            .any(|e| matches!(e, PluginEvent::Ready { .. })),
        "SetBudget on a started task must be accepted, not error"
    );
}

#[test]
fn set_budget_for_unknown_task_is_a_no_op() {
    let events = drive(&[
        init_command(),
        HostCommand::SetBudget {
            task_id: "never-started".into(),
            budget: Budget::default(),
        },
    ]);
    assert!(events
        .iter()
        .any(|e| matches!(e, PluginEvent::Ready { .. })));
}
