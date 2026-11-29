#![cfg(unix)]
//! Extractor plugin test with a fake yt-dlp executable.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aether_plugin_sdk::checksum::sha256_bytes;
use aether_plugin_sdk::{
    current_platform_key, Budget, Checksum, ChecksumAlgorithm, Init, LogLevel, PluginEvent,
    PluginManifest, PluginProcess, TaskPaths, TaskSpec, API_VERSION,
};

// Serialize AETHER_YTDLP access: the legacy test sets it without unsetting it.
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    previous: Option<OsString>,
}

impl EnvGuard {
    fn lock() -> Self {
        let lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("AETHER_YTDLP");
        Self {
            _lock: lock,
            previous,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("AETHER_YTDLP", value),
            None => std::env::remove_var("AETHER_YTDLP"),
        }
    }
}

const FAKE_YTDLP: &str = r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "-J" ]; then
    printf '{"title":"Test Clip","ext":"mp4","filesize":4096}\n'
    exit 0
  fi
done
out=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "-o" ]; then
    out="$arg"
  fi
  prev="$arg"
done
out=$(printf '%s' "$out" | sed 's/%(title)s/Test Clip/; s/%(ext)s/mp4/')
mkdir -p "$(dirname "$out")"
dd if=/dev/zero of="$out" bs=1024 count=4 2>/dev/null
printf '[download] 100.0%% of 4.00KiB at 1.00MiB/s ETA 00:00\n'
"#;

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-extractor-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest() -> PluginManifest {
    let mut manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "id": "extractor",
        "name": "Extractor plugin",
        "version": "0.1.0",
        "api": API_VERSION,
        "protocols": ["extractor"],
        "capabilities": ["network", "filesystem:task", "external-process"],
        "executable": {}
    }))
    .unwrap();
    manifest
        .executable
        .insert(current_platform_key().into(), "unused".into());
    manifest
}

fn init(data_dir: &Path) -> Init {
    Init {
        network: None,
        host_version: "0.2.0".into(),
        data_dir: data_dir.to_string_lossy().into_owned(),
        log_level: LogLevel::Debug,
        proxy: None,
        limits: Default::default(),
    }
}

fn executable() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aether-plugin-extractor"))
}

#[test]
fn manifest_file_is_valid() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.json");
    let manifest = PluginManifest::from_path(&path).unwrap();
    manifest.validate().unwrap();
}

#[test]
fn probes_and_downloads_with_fake_ytdlp() {
    let _env = EnvGuard::lock();
    let root = temp_dir("run");
    let fake = root.join("fake-ytdlp");
    fs::write(&fake, FAKE_YTDLP).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("AETHER_YTDLP", &fake);

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    let probe = plugin.probe("https://example.com/video").unwrap();
    assert!(probe.supported);
    assert_eq!(probe.suggested_filename.as_deref(), Some("Test Clip.mp4"));

    let staging = root.join("staging");
    let expected = vec![0_u8; 4096];
    plugin
        .start_task(
            TaskSpec {
                task_id: "task-1".into(),
                url: "https://example.com/video".into(),
                filename: None,
                settings: serde_json::json!({ "yt_dlp_path": fake }),
                plugin_state: None,
                expected_size: None,
                checksum: Some(Checksum {
                    algorithm: ChecksumAlgorithm::Sha256,
                    value: sha256_bytes(&expected),
                }),
                proxy: None,
            },
            TaskPaths {
                staging: staging.clone(),
                final_dir: PathBuf::from("/tmp/aether-final"),
            },
            Budget::default(),
        )
        .unwrap();

    let mut completed = false;
    for _ in 0..50 {
        match plugin.recv_event(Duration::from_secs(2)).unwrap() {
            PluginEvent::Completed { task_id, .. } if task_id == "task-1" => {
                completed = true;
                break;
            }
            PluginEvent::Failed { task_id, error } if task_id == "task-1" => {
                panic!("task failed: {error:?}")
            }
            _ => {}
        }
    }
    assert!(completed);
    assert_eq!(fs::read(staging.join("Test Clip.mp4")).unwrap().len(), 4096);

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

#[test]
fn probe_succeeds_with_settings_path_and_no_env() {
    let _env = EnvGuard::lock();
    std::env::remove_var("AETHER_YTDLP");

    let root = temp_dir("settings-probe");
    let custom = root.join("custom-tools");
    fs::create_dir_all(&custom).unwrap();
    let fake = custom.join("yt-dlp-at-custom-path");
    fs::write(&fake, FAKE_YTDLP).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    // Probe carries no settings; the URL must still be reported as supported
    // even though the configured yt-dlp path is invisible at probe time.
    let probe = plugin.probe("https://example.com/video").unwrap();
    assert!(probe.supported, "reason: {:?}", probe.reason);

    // Start still resolves the configured path from task settings.
    plugin
        .start_task(
            TaskSpec {
                task_id: "task-settings-probe".into(),
                url: "https://example.com/video".into(),
                filename: None,
                settings: serde_json::json!({ "yt_dlp_path": fake }),
                plugin_state: None,
                expected_size: None,
                checksum: None,
                proxy: None,
            },
            TaskPaths {
                staging: root.join("staging"),
                final_dir: root.join("final"),
            },
            Budget::default(),
        )
        .unwrap();

    let mut completed = false;
    for _ in 0..50 {
        match plugin.recv_event(Duration::from_secs(2)).unwrap() {
            PluginEvent::Completed { task_id, .. } if task_id == "task-settings-probe" => {
                completed = true;
                break;
            }
            PluginEvent::Failed { task_id, error } if task_id == "task-settings-probe" => {
                panic!("task failed: {error:?}")
            }
            _ => {}
        }
    }
    assert!(completed);

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

#[test]
fn probe_reports_unsupported_for_non_http_input() {
    let _env = EnvGuard::lock();
    // Point at a fake binary so the probe never depends on a real yt-dlp
    // lookup; the only thing under test is the input-shape decision.
    let root = temp_dir("non-http");
    let fake = root.join("fake-ytdlp");
    fs::write(&fake, FAKE_YTDLP).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("AETHER_YTDLP", &fake);

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    // The fake script succeeds for any input (as an old-style probe would),
    // but a non-http input must still be rejected on shape alone.
    let probe = plugin.probe("ftp://example.com/video").unwrap();
    assert!(!probe.supported);
    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}
