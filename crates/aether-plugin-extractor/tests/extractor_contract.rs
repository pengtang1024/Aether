#![cfg(unix)]
//! Extractor plugin test with a fake yt-dlp executable.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// Poll `predicate` until it holds or `timeout` elapses.
fn wait_for(label: &str, timeout: Duration, predicate: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    eprintln!("wait_for({label}) timed out after {timeout:?}");
    false
}

#[cfg(target_os = "linux")]
fn proc_state(pid: u32) -> Option<char> {
    // /proc/<pid>/stat: "pid (comm) state ppid ..."; comm may contain spaces
    // and parentheses, so locate the final ')' instead of splitting on space.
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let tail = &stat[stat.rfind(')')? + 1..];
    tail.split_whitespace().next()?.chars().next()
}

/// A slow fake yt-dlp: records its PID, then emits 30 progress lines while
/// appending 4 bytes per iteration, sleeping 300ms each time (~9s total).
#[cfg(target_os = "linux")]
fn write_slow_fake_ytdlp(root: &Path) -> (PathBuf, PathBuf) {
    let pid_file = root.join("fake.pid");
    let pid_path = pid_file.display().to_string();
    let script = format!(
        r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "-J" ]; then
    printf '{{"title":"Slow Clip","ext":"mp4","filesize":122880}}\n'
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
out=$(printf '%s' "$out" | sed 's/%(title)s/Slow Clip/; s/%(ext)s/mp4/')
mkdir -p "$(dirname "$out")"
echo $$ > '{pid_path}'
i=0
while [ "$i" -lt 30 ]; do
  printf 'abcd' >> "$out"
  printf '[download] %d.0%% of 30.00KiB at 1.00MiB/s ETA 00:00\n' "$i"
  sleep 0.3
  i=$((i + 1))
done
"#
    );
    let fake = root.join("slow-fake-ytdlp");
    fs::write(&fake, script).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    (fake, pid_file)
}

#[cfg(target_os = "linux")]
fn read_pid(pid_file: &Path) -> Option<u32> {
    fs::read_to_string(pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

#[cfg(target_os = "linux")]
fn slow_task(fake: PathBuf, staging: PathBuf) -> (TaskSpec, TaskPaths) {
    (
        TaskSpec {
            task_id: "task-1".into(),
            url: "https://example.com/video".into(),
            filename: None,
            settings: serde_json::json!({ "yt_dlp_path": fake }),
            plugin_state: None,
            expected_size: None,
            checksum: None,
            proxy: None,
        },
        TaskPaths {
            staging,
            final_dir: PathBuf::from("/tmp/aether-final"),
        },
    )
}

/// Wait for the fake process to write its PID and for at least two Progress
/// events to prove the worker is actively streaming before we pause.
#[cfg(target_os = "linux")]
fn wait_until_streaming(plugin: &mut PluginProcess, pid_file: &Path, want_progress: usize) -> u32 {
    let pid = loop {
        if let Some(pid) = read_pid(pid_file) {
            break pid;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = 0;
    while seen < want_progress && Instant::now() < deadline {
        match plugin.recv_event(Duration::from_secs(2)) {
            Ok(PluginEvent::Progress { .. }) => seen += 1,
            Ok(PluginEvent::Failed { task_id, error }) if task_id == "task-1" => {
                panic!("task failed before pause: {error:?}")
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        seen >= want_progress,
        "expected >= {want_progress} progress events before pause, got {seen}"
    );
    pid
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

/// Pause must actually freeze the yt-dlp child process (not just flip a flag):
/// the child lands in /proc state 'T', emits no new Progress and stops growing
/// its staging file; resume unfreezes it and the task completes normally.
#[cfg(target_os = "linux")]
#[test]
fn pause_freezes_ytdlp_and_resume_continues() {
    let _env = EnvGuard::lock();
    let root = temp_dir("pause-resume");
    let (fake, pid_file) = write_slow_fake_ytdlp(&root);
    let staging = root.join("staging");
    let (task, paths) = slow_task(fake, staging.clone());

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin.start_task(task, paths, Budget::default()).unwrap();

    let pid = wait_until_streaming(&mut plugin, &pid_file, 2);
    let output = staging.join("Slow Clip.mp4");
    let size_before = fs::metadata(&output).map(|m| m.len()).unwrap_or(0);

    plugin.pause("task-1").unwrap();
    assert!(
        wait_for("child stopped", Duration::from_millis(1000), || proc_state(
            pid
        ) == Some(
            'T'
        )),
        "child {pid} did not enter stopped state after pause; state={:?}",
        proc_state(pid)
    );

    // While paused: no new Progress event and the staging file stops growing.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        match plugin.recv_event(Duration::from_millis(100)) {
            Ok(PluginEvent::Progress { .. }) => {
                panic!("received a Progress event while paused")
            }
            Ok(PluginEvent::Failed { .. }) | Ok(PluginEvent::Completed { .. }) => {
                panic!("task finished while paused")
            }
            Ok(_) => {}
            Err(_) => {} // timeout: expected while the child is frozen
        }
    }
    let size_during = fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        size_during, size_before,
        "staging file grew while paused: {size_before} -> {size_during}"
    );

    plugin.resume("task-1").unwrap();
    assert!(
        wait_for("child resumed", Duration::from_millis(1000), || {
            proc_state(pid) != Some('T')
        }),
        "child {pid} stayed in stopped state after resume; state={:?}",
        proc_state(pid)
    );

    let mut completed = false;
    for _ in 0..50 {
        match plugin.recv_event(Duration::from_secs(2)).unwrap() {
            PluginEvent::Completed { task_id, .. } if task_id == "task-1" => {
                completed = true;
                break;
            }
            PluginEvent::Failed { task_id, error } if task_id == "task-1" => {
                panic!("task failed after resume: {error:?}")
            }
            _ => {}
        }
    }
    assert!(completed, "no Completed event after resume");
    let size_after = fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
    assert!(
        size_after > size_before,
        "staging file did not grow after resume"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// Cancel issued while the child is SIGSTOPped must not hang: the plugin
/// resumes the child before killing it so `wait()` can reap it, and no
/// Completed event is emitted.
#[cfg(target_os = "linux")]
#[test]
fn cancel_while_paused_does_not_hang() {
    let _env = EnvGuard::lock();
    let root = temp_dir("pause-cancel");
    let (fake, pid_file) = write_slow_fake_ytdlp(&root);
    let staging = root.join("staging");
    let (task, paths) = slow_task(fake, staging);

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin.start_task(task, paths, Budget::default()).unwrap();

    let pid = wait_until_streaming(&mut plugin, &pid_file, 1);
    plugin.pause("task-1").unwrap();
    assert!(
        wait_for(
            "child stopped before cancel",
            Duration::from_millis(1000),
            || proc_state(pid) == Some('T')
        ),
        "child {pid} did not stop before cancel"
    );

    plugin.cancel("task-1").unwrap();

    // The worker must react promptly. If it were still stopped, the plugin
    // process would never drain its event loop / reaped child.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_completed = false;
    while Instant::now() < deadline {
        match plugin.recv_event(Duration::from_millis(200)) {
            Ok(PluginEvent::Completed { task_id, .. }) if task_id == "task-1" => {
                saw_completed = true;
                break;
            }
            Ok(_) => {}
            Err(_) => {} // no event after cancel is the expected outcome
        }
    }
    assert!(!saw_completed, "canceled task must not emit Completed");

    // Child must be reaped (or at least no longer stopped).
    assert!(
        wait_for(
            "child gone after cancel",
            Duration::from_secs(3),
            || proc_state(pid).is_none() || proc_state(pid) != Some('T')
        ),
        "child {pid} remained after cancel; state={:?}",
        proc_state(pid)
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}
