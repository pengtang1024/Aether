//! Regression: probing a cdylib plugin must not swallow in-flight task events.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use aether_host::{PluginManager, PluginRegistry};
use aether_plugin_sdk::{current_platform_key, Budget, PluginEvent, TaskPaths, TaskSpec};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-host-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn cdylib_fake() -> Option<PathBuf> {
    let name = format!(
        "{}aether_plugin_cdylib_fake{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let exe = std::env::current_exe().ok()?;
    let mut candidates = vec![exe.parent()?.parent()?.join(&name)];
    // `cargo test -p aether-host` does not build the cdylib fake itself. Fall
    // back to the workspace/global target dirs where a workspace build puts it.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(workspace) = manifest_dir.parent().and_then(|p| p.parent()) {
        candidates.push(workspace.join("target").join("debug").join(&name));
    }
    if let Some(home) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
    {
        candidates.push(home.join("target").join("debug").join(&name));
    }
    candidates.into_iter().find(|path| path.is_file())
}

#[test]
fn probe_after_start_keeps_task_events() {
    let Some(library) = cdylib_fake() else {
        eprintln!("cdylib fake is not built; skipping");
        return;
    };

    let root = temp_dir("cdylib-probe");
    let package = root.join("plugins").join("abi-fake");
    fs::create_dir_all(package.join("bin")).unwrap();
    let name = format!(
        "{}aether_plugin_cdylib_fake{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    fs::copy(&library, package.join("bin").join(&name)).unwrap();
    let manifest = serde_json::json!({
        "id": "abi-fake",
        "name": "ABI fake",
        "version": "0.1.0",
        "api": aether_plugin_sdk::API_VERSION,
        "kind": "cdylib",
        "protocols": ["http"],
        "capabilities": ["network", "filesystem:task"],
        "executable": { current_platform_key(): format!("bin/{name}") }
    });
    fs::write(
        package.join("plugin.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();

    let registry = PluginRegistry::discover(&[root.join("plugins")]).unwrap();
    let mut manager = PluginManager::new(registry, root.join("data"), "0.2.0");

    // First probe (handshake + probe) succeeds as usual.
    let first = manager
        .probe("https://example.com/file.bin")
        .into_iter()
        .find_map(|outcome| outcome.result)
        .expect("first ABI probe");
    assert!(first.supported);

    let staging = root.join("task").join("staging");
    let final_dir = root.join("task").join("final");
    fs::create_dir_all(&staging).unwrap();
    manager
        .start(
            "abi-fake",
            TaskSpec {
                task_id: "task-1".into(),
                url: "https://example.com/file.bin".into(),
                filename: None,
                settings: serde_json::json!({}),
                plugin_state: None,
                expected_size: Some(2048),
                checksum: None,
                proxy: None,
            },
            TaskPaths {
                staging: staging.clone(),
                final_dir,
            },
            Budget::default(),
        )
        .unwrap();

    // The fake emits Metadata/Progress/Completed synchronously on Start.
    // Probe again without draining them: this used to error out with
    // "unexpected event while probing" and swallow the Metadata event.
    let second = manager
        .probe_plugin("abi-fake", "https://example.com/file.bin", None)
        .expect("second ABI probe outcome");
    assert_eq!(
        second.error, None,
        "probe after start must not report an error: {:?}",
        second.error
    );
    let result = second
        .result
        .expect("probe after start must return a result");
    assert_eq!(result.request_id, 1);
    assert!(result.supported);

    // The events read by the probe must be handed to the general event loop.
    let mut saw_metadata = false;
    let mut saw_progress = false;
    let mut saw_completed = false;
    for _ in 0..8 {
        let Some(envelope) = manager.recv_event(Duration::from_secs(1)).unwrap() else {
            break;
        };
        assert_eq!(envelope.plugin_id, "abi-fake");
        match envelope.event {
            PluginEvent::Metadata { .. } => saw_metadata = true,
            PluginEvent::Progress { .. } => saw_progress = true,
            PluginEvent::Completed { .. } => saw_completed = true,
            other => panic!("unexpected event after probe: {other:?}"),
        }
        if saw_metadata && saw_progress && saw_completed {
            break;
        }
    }
    assert!(
        saw_metadata,
        "Metadata from the in-flight task was swallowed by probe"
    );
    assert!(
        saw_progress,
        "Progress from the in-flight task was swallowed by probe"
    );
    assert!(
        saw_completed,
        "Completed from the in-flight task was swallowed by probe"
    );

    manager.shutdown();
    fs::remove_dir_all(root).ok();
}
