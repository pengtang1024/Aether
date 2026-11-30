//! yt-dlp adapter: probe with `-J`, download with a staging output template.

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use aether_plugin_sdk::task::{ProgressSnapshot, SharedProgress, TaskControl};
use aether_plugin_sdk::{
    Budget, Checksum, ChecksumAlgorithm, ErrorKind, FileInfo, PluginError, PluginEvent,
    PluginSender, TaskPaths, TaskSpec,
};
use serde_json::Value;
use thiserror::Error;

// Keep the local command probe below the host's 10s probe deadline so a slow
// site falls back to the optimistic, shape-based answer instead of timing out
// the whole probe at the supervisor level.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// Shared slot holding the PID of the running yt-dlp child. The worker fills
/// it right after `spawn()` and clears it once the child is reaped; the plugin
/// command loop reads it to send SIGSTOP/SIGCONT. A cleared slot makes
/// pause/resume/cancel idempotent after the child has exited.
#[derive(Clone, Default)]
pub struct ChildPid {
    #[cfg(unix)]
    slot: Arc<Mutex<Option<u32>>>,
}

impl ChildPid {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, pid: u32) {
        #[cfg(unix)]
        {
            *self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(pid);
        }
    }

    pub fn clear(&self) {
        #[cfg(unix)]
        {
            *self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
    }

    /// Genuinely freeze the child so it stops writing progress and files.
    /// No-op when no child is registered (not spawned yet / already reaped).
    pub fn stop(&self) {
        #[cfg(unix)]
        self.signal(libc::SIGSTOP);
    }

    /// Resume a frozen child. Also used before cancel so `wait()` can reap it.
    pub fn cont(&self) {
        #[cfg(unix)]
        self.signal(libc::SIGCONT);
    }

    #[cfg(unix)]
    fn signal(&self, signal: libc::c_int) {
        let pid = *self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(pid) = pid {
            // SAFETY: a positive pid targets that single process; SIGSTOP and
            // SIGCONT have no payload. ESRCH (process already exited) is a
            // benign race and is intentionally ignored — pause/resume stay
            // idempotent after the child exits.
            unsafe {
                libc::kill(pid as libc::pid_t, signal);
            }
        }
    }
}

pub struct ExtractProbe {
    pub supported: bool,
    pub filename: Option<String>,
    pub size: Option<u64>,
    pub reason: Option<String>,
}

/// URL shapes the extractor can hand to yt-dlp.
///
/// Probe must not depend on launching the binary: availability errors belong
/// to Start, where the configured `yt_dlp_path` is actually visible. This
/// function is the single support decision for both success and failure
/// branches so a successful probe of a non-http input cannot widen the shape.
pub fn supported_input(input: &str) -> bool {
    let lower = input.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

pub fn probe(input: &str, executable: &str) -> ExtractProbe {
    let output = match run_with_timeout(
        Command::new(executable)
            .args(["-J", "--no-warnings", "--no-playlist", "--", input])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
        PROBE_TIMEOUT,
    ) {
        Ok(output) => output,
        Err(error) => {
            return ExtractProbe {
                supported: supported_input(input),
                filename: None,
                size: None,
                reason: Some(error.to_string()),
            }
        }
    };

    if !output.status.success() {
        return ExtractProbe {
            supported: supported_input(input),
            filename: None,
            size: None,
            reason: Some(
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .last()
                    .unwrap_or("yt-dlp probe failed")
                    .to_string(),
            ),
        };
    }

    let value: Value = match serde_json::from_slice(&output.stdout) {
        Ok(value) => value,
        Err(error) => {
            return ExtractProbe {
                supported: supported_input(input),
                filename: None,
                size: None,
                reason: Some(format!("invalid yt-dlp JSON: {error}")),
            }
        }
    };

    let title = value
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("download");
    let ext = value.get("ext").and_then(Value::as_str).unwrap_or("bin");
    let filename = aether_plugin_sdk::fsutil::sanitize_filename(&format!("{title}.{ext}"));
    let size = value
        .get("filesize")
        .and_then(Value::as_u64)
        .or_else(|| value.get("filesize_approx").and_then(Value::as_u64));

    ExtractProbe {
        supported: supported_input(input),
        filename,
        size,
        reason: None,
    }
}

pub fn run(
    sender: PluginSender,
    task: TaskSpec,
    paths: TaskPaths,
    control: Arc<TaskControl>,
    progress: SharedProgress,
    executable: String,
    budget: Budget,
) {
    run_with_child_pid(
        sender,
        task,
        paths,
        control,
        progress,
        executable,
        ChildPid::new(),
        budget,
    );
}

/// Same as [`run`], but shares the running child's PID with the caller so the
/// plugin command loop can freeze/resume it. `run` keeps its public signature
/// and simply supplies a private handle.
// The extra `budget` parameter is required to forward the Start-time rate
// limit down to spawn; keep the call chain explicit rather than bundling.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with_child_pid(
    sender: PluginSender,
    task: TaskSpec,
    paths: TaskPaths,
    control: Arc<TaskControl>,
    progress: SharedProgress,
    executable: String,
    child_pid: ChildPid,
    budget: Budget,
) {
    match run_inner(
        &sender,
        &task,
        &paths,
        &control,
        &progress,
        &executable,
        &child_pid,
        &budget,
    ) {
        Ok(()) => {}
        Err(ExtractError::Canceled) => {}
        Err(error) => {
            let _ = sender.send(&PluginEvent::Failed {
                task_id: task.task_id,
                error: error.to_plugin_error(),
            });
        }
    }
}

/// Clears the shared PID slot on every exit path, so a later pause/resume is
/// a harmless no-op once the worker has reaped the child.
struct ChildPidGuard<'a>(&'a ChildPid);

impl Drop for ChildPidGuard<'_> {
    fn drop(&mut self) {
        self.0.clear();
    }
}

/// Build the yt-dlp argument vector. Pure so the start-up rate-limit contract
/// can be tested without spawning a process or touching the network.
///
/// Only `download_bps` is mapped: yt-dlp's `--limit-rate` is bytes/second,
/// the same unit as the SDK budget, so the value is passed through verbatim;
/// `0` means unlimited and omits the flag. `connections`,
/// `per_host_connections` and `upload_bps` have no equivalent here.
/// `--` and the task URL stay the final two arguments.
///
/// Scope: the Start budget is consumed once, here, at spawn time. yt-dlp
/// parses `--limit-rate` only when the process starts, so mid-run
/// `HostCommand::SetBudget` changes are deliberately NOT applied.
pub fn build_args(task: &TaskSpec, template: &Path, budget: &Budget) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--newline".into(),
        "--no-playlist".into(),
        "--no-warnings".into(),
        "--no-part".into(),
    ];
    if budget.download_bps > 0 {
        args.push("--limit-rate".into());
        args.push(budget.download_bps.to_string().into());
    }
    args.push("-o".into());
    args.push(template.as_os_str().to_owned());
    args.push("--".into());
    args.push(task.url.as_str().into());
    args
}

#[allow(clippy::too_many_arguments)]
fn run_inner(
    sender: &PluginSender,
    task: &TaskSpec,
    paths: &TaskPaths,
    control: &TaskControl,
    progress: &SharedProgress,
    executable: &str,
    child_pid: &ChildPid,
    budget: &Budget,
) -> Result<(), ExtractError> {
    if control.is_canceled() {
        return Err(ExtractError::Canceled);
    }
    fs::create_dir_all(&paths.staging)?;
    let template = paths.staging.join("%(title)s.%(ext)s");

    let mut child = Command::new(executable)
        .args(build_args(task, &template, budget))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    // Publish the pid so Pause can SIGSTOP and Resume can SIGCONT the child.
    child_pid.set(child.id());
    let _pid_guard = ChildPidGuard(child_pid);

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ExtractError::Protocol("yt-dlp stdout unavailable".into()))?;
    let stderr = child.stderr.take();
    let stderr_thread = stderr.map(|stderr| {
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                line.clear();
            }
        })
    });

    let mut snapshot = ProgressSnapshot {
        connections: 1,
        ..Default::default()
    };
    let mut seq = 0_u64;
    let mut last_progress = Instant::now();

    for line in BufReader::new(stdout).lines() {
        let line = line?;
        if control.is_canceled() {
            // A SIGSTOPped child cannot process SIGKILL's reaping handshake
            // until it is continued; resume first so `wait()` cannot hang.
            child_pid.cont();
            let _ = child.kill();
            let _ = child.wait();
            if let Some(handle) = stderr_thread {
                let _ = handle.join();
            }
            return Err(ExtractError::Canceled);
        }
        // While paused the child is SIGSTOPped, so no new lines arrive; this
        // also blocks progress reporting and freezes the shared snapshot.
        if !control.wait_until_running() {
            child_pid.cont();
            let _ = child.kill();
            let _ = child.wait();
            if let Some(handle) = stderr_thread {
                let _ = handle.join();
            }
            return Err(ExtractError::Canceled);
        }
        if let Some((percent, total, speed)) = parse_progress(&line) {
            let downloaded = total.map(|total| total * percent / 100).unwrap_or(percent);
            if last_progress.elapsed() >= PROGRESS_INTERVAL {
                seq = seq.saturating_add(1);
                snapshot.downloaded = downloaded;
                snapshot.total = total;
                snapshot.speed_bps = speed;
                snapshot.seq = seq;
                *progress.lock().unwrap() = snapshot.clone();
                let _ = sender.send(&PluginEvent::Progress {
                    task_id: task.task_id.clone(),
                    seq,
                    downloaded,
                    total,
                    speed_bps: speed,
                    eta_secs: None,
                    connections: 1,
                    chunks_done: None,
                    chunks_total: None,
                });
                last_progress = Instant::now();
            }
        }
    }

    let status = child.wait()?;
    if let Some(handle) = stderr_thread {
        let _ = handle.join();
    }
    if !status.success() {
        return Err(ExtractError::Protocol(format!(
            "yt-dlp exited with {status}"
        )));
    }

    let mut files = Vec::new();
    for path in list_files(&paths.staging)? {
        let metadata = fs::metadata(&path)?;
        if metadata.len() == 0 {
            continue;
        }
        let relative = path
            .strip_prefix(&paths.staging)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let checksum = aether_plugin_sdk::checksum::sha256_file(&path)?;
        files.push(FileInfo {
            relative_path: relative,
            size: metadata.len(),
            checksum: Some(Checksum {
                algorithm: ChecksumAlgorithm::Sha256,
                value: checksum,
            }),
        });
    }

    if files.is_empty() {
        return Err(ExtractError::Protocol("yt-dlp produced no files".into()));
    }

    sender.send(&PluginEvent::Completed {
        task_id: task.task_id.clone(),
        files,
        plugin_state: None,
    })?;

    Ok(())
}

fn list_files(root: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            files.extend(list_files(&path)?);
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if name.ends_with(".part") || name.ends_with(".ytdl") {
            continue;
        }
        files.push(path);
    }
    Ok(files)
}

fn parse_progress(line: &str) -> Option<(u64, Option<u64>, u64)> {
    let rest = line.strip_prefix("[download] ")?;
    let percent = rest.split('%').next()?.trim().parse::<f64>().ok()?;
    let percent = percent.clamp(0.0, 100.0) as u64;

    let total = rest
        .split(" of ")
        .nth(1)
        .and_then(|value| value.split_whitespace().next())
        .and_then(parse_size);
    let speed = rest
        .split(" at ")
        .nth(1)
        .and_then(|value| value.split_whitespace().next())
        .and_then(parse_size)
        .unwrap_or(0);

    Some((percent, total, speed))
}

fn parse_size(value: &str) -> Option<u64> {
    let number = value
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect::<String>()
        .parse::<f64>()
        .ok()?;
    let multiplier = if value.contains("GiB") {
        1024.0 * 1024.0 * 1024.0
    } else if value.contains("MiB") {
        1024.0 * 1024.0
    } else if value.contains("KiB") {
        1024.0
    } else {
        1.0
    };
    Some((number * multiplier) as u64)
}

fn run_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> Result<std::process::Output, ExtractError> {
    let mut child = command.spawn()?;
    let start = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            let output = child.wait_with_output()?;
            return Ok(output);
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ExtractError::Timeout);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("sdk error: {0}")]
    Sdk(#[from] aether_plugin_sdk::SdkError),

    #[error("canceled")]
    Canceled,

    #[error("yt-dlp timed out")]
    Timeout,

    #[error("protocol error: {0}")]
    Protocol(String),
}

impl ExtractError {
    pub fn to_plugin_error(&self) -> PluginError {
        match self {
            Self::Canceled => PluginError::new(ErrorKind::Canceled, "canceled"),
            Self::Timeout => {
                PluginError::new(ErrorKind::Timeout, "yt-dlp timed out").retryable(true)
            }
            Self::Io(error) => PluginError::new(ErrorKind::Internal, error.to_string()),
            Self::Sdk(error) => PluginError::new(ErrorKind::Internal, error.to_string()),
            Self::Protocol(message) => PluginError::new(ErrorKind::Protocol, message.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ytdlp_progress() {
        let parsed = parse_progress("[download]  12.3% of 1.50MiB at 1.20MiB/s ETA 00:01").unwrap();
        assert_eq!(parsed.0, 12);
        assert_eq!(parsed.1, Some(1_572_864));
        assert_eq!(parsed.2, 1_258_291);
    }

    #[test]
    fn supported_input_accepts_http_and_https() {
        assert!(supported_input("https://example.com/video"));
        assert!(supported_input("http://example.com/video"));
        assert!(supported_input("HTTPS://example.com/video"));
    }

    #[test]
    fn supported_input_rejects_other_schemes() {
        assert!(!supported_input("ftp://example.com/video"));
        assert!(!supported_input("magnet:?xt=urn:btih:123"));
        assert!(!supported_input("/tmp/video"));
        assert!(!supported_input("not a url"));
    }

    #[test]
    fn probe_is_supported_when_binary_is_missing() {
        let probe = probe(
            "https://example.com/video",
            "/nonexistent/definitely-not-ytdlp",
        );
        assert!(probe.supported);
        assert!(probe.reason.is_some());
        assert!(probe.filename.is_none());
    }
}
