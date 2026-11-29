#![cfg(unix)]
//! RTMP plugin test with a fake ffmpeg.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aether_plugin_sdk::checksum::{sha256_bytes, sha256_file};
use aether_plugin_sdk::{
    current_platform_key, Budget, Checksum, ChecksumAlgorithm, ErrorKind, Init, LogLevel,
    PluginEvent, PluginManifest, PluginProcess, TaskPaths, TaskSpec, API_VERSION,
};

const FAKE_FFMPEG: &str = r#"#!/bin/sh
if [ "$1" = "-version" ]; then
  echo "ffmpeg version fake"
  exit 0
fi
out=""
for arg in "$@"; do out="$arg"; done
dd if=/dev/zero of="$out" bs=1024 count=2 2>/dev/null
echo "frame= 10 time=00:00:01.00 bitrate=1.2" >&2
exit 0
"#;

/// Non-zero exit with a real ffmpeg-style error on stderr and no output file.
const FAILING_FFMPEG: &str = r#"#!/bin/sh
if [ "$1" = "-version" ]; then
  echo "ffmpeg version fake"
  exit 0
fi
echo "stream error: invalid rtmp stream" >&2
exit 1
"#;

/// Slow stream: the background writer emits frequent progress lines and
/// keeps the parent shell alive, so the Cancel command lands while `run()`
/// is reading stderr (one of its explicit cancellation points).
const SLOW_FFMPEG: &str = r#"#!/bin/sh
if [ "$1" = "-version" ]; then
  echo "ffmpeg version fake"
  exit 0
fi
out=""
for arg in "$@"; do out="$arg"; done
dd if=/dev/zero of="$out" bs=1024 count=2 2>/dev/null
(
  i=0
  while [ "$i" -lt 200 ]; do
    echo "frame= $i time=00:00:0$i.00 bitrate=1.2" >&2
    sleep 0.05
    i=$((i + 1))
  done
) &
wait $!
"#;

fn write_ffmpeg(root: &Path, name: &str, script: &str) -> PathBuf {
    let path = root.join(name);
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn task_spec(id: &str, url: &str, ffmpeg_path: &Path) -> TaskSpec {
    TaskSpec {
        task_id: id.into(),
        url: url.into(),
        filename: None,
        settings: serde_json::json!({ "ffmpeg_path": ffmpeg_path }),
        plugin_state: None,
        expected_size: None,
        checksum: None,
        proxy: None,
    }
}

fn task_paths(root: &Path) -> TaskPaths {
    TaskPaths {
        staging: root.join("staging"),
        final_dir: PathBuf::from("/tmp/aether-final"),
    }
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-rtmp-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest() -> PluginManifest {
    let mut manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "id": "rtmp",
        "name": "RTMP plugin",
        "version": "0.1.0",
        "api": API_VERSION,
        "protocols": ["rtmp", "rtmps", "rtsp"],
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
    PathBuf::from(env!("CARGO_BIN_EXE_aether-plugin-rtmp"))
}

#[test]
fn manifest_file_is_valid() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.json");
    let manifest = PluginManifest::from_path(&path).unwrap();
    manifest.validate().unwrap();
}

#[test]
fn captures_with_fake_ffmpeg() {
    let root = temp_dir("capture");
    let fake = root.join("fake-ffmpeg");
    fs::write(&fake, FAKE_FFMPEG).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("AETHER_FFMPEG", &fake);

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    let probe = plugin.probe("rtmp://example.com/live").unwrap();
    assert!(probe.supported);

    let staging = root.join("staging");
    let expected = vec![0_u8; 2048];
    plugin
        .start_task(
            TaskSpec {
                task_id: "task-1".into(),
                url: "rtmp://example.com/live".into(),
                filename: None,
                settings: serde_json::json!({ "ffmpeg_path": fake }),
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
    let output = staging.join("stream.flv");
    assert_eq!(fs::read(&output).unwrap().len(), 2048);
    assert_eq!(sha256_file(&output).unwrap(), sha256_bytes(&expected));

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

#[test]
fn failed_ffmpeg_reports_failed_with_real_error() {
    let root = temp_dir("failed");
    let fake = write_ffmpeg(&root, "fake-ffmpeg", FAILING_FFMPEG);

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin
        .start_task(
            task_spec("task-fail", "rtmp://example.com/live", &fake),
            task_paths(&root),
            Budget::default(),
        )
        .unwrap();

    // The worker must surface the error within seconds, not the daemon's
    // 900 s stall watchdog.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut failed = None;
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match plugin.recv_event(remaining.min(Duration::from_secs(2))) {
            Ok(PluginEvent::Failed { task_id, error }) if task_id == "task-fail" => {
                failed = Some(error);
                break;
            }
            Ok(PluginEvent::Completed { task_id, .. }) if task_id == "task-fail" => {
                panic!("failed ffmpeg must not report Completed")
            }
            Ok(_) => {}
            Err(error) => panic!("no Failed event before watchdog: {error:?}"),
        }
    }
    let error = failed.expect("ffmpeg failure did not produce a Failed event within 10 s");
    assert_eq!(error.kind, ErrorKind::Protocol);
    assert!(
        error.message.contains("ffmpeg exited with"),
        "error should describe the non-zero exit: {:?}",
        error.message
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

#[test]
fn cancel_of_slow_stream_does_not_emit_failed() {
    let root = temp_dir("cancel");
    let fake = write_ffmpeg(&root, "fake-ffmpeg", SLOW_FFMPEG);

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin
        .start_task(
            task_spec("task-cancel", "rtmp://example.com/live", &fake),
            task_paths(&root),
            Budget::default(),
        )
        .unwrap();

    // Wait for at least one Progress line so Cancel lands while the worker
    // is streaming, then confirm the Canceled error is swallowed.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut saw_progress = false;
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match plugin.recv_event(remaining.min(Duration::from_secs(2))) {
            Ok(PluginEvent::Progress { downloaded, .. }) if downloaded > 0 => {
                saw_progress = true;
                break;
            }
            Ok(PluginEvent::Failed { error, .. }) => {
                panic!("failed before cancel: {error:?}")
            }
            Ok(_) => {}
            Err(error) => panic!("no progress before cancel: {error:?}"),
        }
    }
    assert!(saw_progress, "slow stream never reported progress");

    plugin.cancel("task-cancel").unwrap();

    // All plugins swallow RtmpError::Canceled: no Failed(Canceled) ack.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match plugin.recv_event(remaining.min(Duration::from_millis(500))) {
            Ok(PluginEvent::Failed { task_id, error }) if task_id == "task-cancel" => {
                assert_ne!(
                    error.kind,
                    ErrorKind::Canceled,
                    "canceled task must not emit Failed(Canceled)"
                );
                panic!("canceled task emitted a Failed event: {error:?}");
            }
            Ok(PluginEvent::Completed { task_id, .. }) if task_id == "task-cancel" => {
                panic!("canceled task must not complete")
            }
            Ok(_) => {}
            // Timeout is expected once the worker has exited quietly.
            Err(aether_plugin_sdk::SdkError::Timeout(_)) => {}
            Err(error) => panic!("unexpected plugin error after cancel: {error:?}"),
        }
    }

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}
