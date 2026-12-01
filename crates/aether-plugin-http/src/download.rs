//! HTTP task execution: segmented ranges, resume state, checksums.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use aether_plugin_sdk::fsutil::write_all_at;
use aether_plugin_sdk::task::{SharedProgress, TaskControl};
use aether_plugin_sdk::{
    Budget, Checksum, ChecksumAlgorithm, ErrorKind, FileInfo, LogLevel, Metadata, PluginError,
    PluginEvent, PluginSender, TaskPaths, TaskSpec,
};
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT_ENCODING, RANGE, RETRY_AFTER};
use thiserror::Error;

use crate::client;
use crate::gate::{parse_retry_after, Cooldown, HostGate};
use crate::metalink;
use crate::queue::WorkQueue;
use crate::state::{self, ResumeState, CHUNK_BYTES};
use crate::throttle::Throttle;

const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// Detail is for the drawer's schema rows, not the progress bar: 1 Hz is plenty.
const DETAIL_INTERVAL: Duration = Duration::from_secs(1);
/// Resume state is small (one entry per 16 MiB chunk), so it is rewritten
/// four times a second: a kill -9 then loses at most a quarter second of
/// progress per worker instead of a full second.
const STATE_INTERVAL: Duration = Duration::from_millis(250);
const MAX_RETRIES: u32 = 3;
const CHUNK: usize = 64 * 1024;
/// Give up after this many 418/429 cooldowns; each halves the connection count
/// and backs off exponentially (1, 2, 4 … 30 s), so this bounds wasted time
/// while still letting an anti-leech source settle at one connection.
const MAX_RATE_LIMIT_STRIKES: u32 = 6;

/// Wall-clock ceiling for source probing. Injectable per task so regression
/// tests can exercise a hung mirror in seconds; invalid or non-positive
/// values fall back to the 20s default. Applied to probe requests only —
/// the shared client (and every actual download) is not time-bounded.
fn probe_timeout(task: &TaskSpec) -> Duration {
    task.settings
        .get("probe_timeout_ms")
        .and_then(serde_json::Value::as_u64)
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .unwrap_or(client::DEFAULT_PROBE_TIMEOUT)
}

/// Run one task with a private budget. Kept for plugins that reuse the HTTP
/// downloader (cloud drives, IPFS gateways, …) and do not need live updates.
pub fn run(
    sender: PluginSender,
    client: Client,
    task: TaskSpec,
    paths: TaskPaths,
    budget: Budget,
    control: Arc<TaskControl>,
    progress: SharedProgress,
) {
    run_with_budget(
        sender,
        client,
        None,
        Arc::new(HostGate::default()),
        task,
        paths,
        Arc::new(Mutex::new(budget)),
        control,
        progress,
    );
}

/// Run one task with a shared budget; `SetBudget` can change the limit while
/// the download is running (aria2 `changeOption`). `fallback` is the
/// auto-negotiation client used when the HTTP/1.1 client cannot talk to an
/// h2-only origin; `gate` is the process-wide per-host connection limiter.
#[allow(clippy::too_many_arguments)]
pub fn run_with_budget(
    sender: PluginSender,
    client: Client,
    fallback: Option<Client>,
    gate: Arc<HostGate>,
    task: TaskSpec,
    paths: TaskPaths,
    budget: Arc<Mutex<Budget>>,
    control: Arc<TaskControl>,
    progress: SharedProgress,
) {
    let result = run_inner(
        &sender,
        &client,
        fallback.as_ref(),
        &gate,
        &task,
        &paths,
        budget,
        control.clone(),
        &progress,
    );

    match result {
        Ok(()) => {}
        Err(DownloadError::Canceled) => {
            let _ = sender.send(&PluginEvent::Failed {
                task_id: task.task_id,
                error: DownloadError::Canceled.to_plugin_error(),
            });
        }
        Err(error) => {
            let plugin_error = error.to_plugin_error();
            let _ = sender.send(&PluginEvent::Failed {
                task_id: task.task_id,
                error: plugin_error,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_inner(
    sender: &PluginSender,
    client: &Client,
    fallback: Option<&Client>,
    gate: &Arc<HostGate>,
    task: &TaskSpec,
    paths: &TaskPaths,
    budget: Arc<Mutex<Budget>>,
    control: Arc<TaskControl>,
    progress: &SharedProgress,
) -> Result<(), DownloadError> {
    if control.is_canceled() {
        return Err(DownloadError::Canceled);
    }

    let mut resolved_task = task.clone();
    let extra = client::headers_from_settings(&task.settings)
        .map_err(|error| DownloadError::Protocol(error.to_string()))?;
    // The daemon folds a per-task `max_speed_bps` into this budget (including
    // the fair share of the global limit). Only fall back to the raw setting
    // when the caller passed no budget at all.
    let speed_limit_bps = {
        let mut current = budget.lock().unwrap();
        if current.download_bps == 0 {
            if let Some(limit) = task
                .settings
                .get("max_speed_bps")
                .and_then(serde_json::Value::as_u64)
            {
                current.download_bps = limit;
            }
        }
        current.download_bps
    };
    let throttle = Arc::new(Mutex::new(Throttle::new(speed_limit_bps, Instant::now())));

    let probe_timeout = probe_timeout(&resolved_task);
    if control.is_canceled() {
        return Err(DownloadError::Canceled);
    }

    if let Some(info) = metalink::resolve_with_timeout(client, &task.url, &extra, probe_timeout)
        .map_err(|error| DownloadError::Protocol(redact_secrets(&error.to_string())))?
    {
        resolved_task.url = info.url;
        resolved_task.filename = Some(info.filename);
        resolved_task.expected_size = info.size.or(resolved_task.expected_size);
        if resolved_task.checksum.is_none() {
            resolved_task.checksum = info.checksum;
        }
    }
    // The resume state must key on the stable source (the task/metalink URL),
    // not the mirror selected for this run.
    let resume_url = resolved_task.url.clone();
    // aria2 addUri accepts extra URIs as mirrors for the same file. Probe
    // every candidate once: the first healthy one becomes the starting source,
    // the rest are kept for mid-download failover when ETag/size match.
    let mut candidates = vec![resolved_task.url.clone()];
    if let Some(mirrors) = resolved_task
        .settings
        .get("mirrors")
        .and_then(serde_json::Value::as_array)
    {
        candidates.extend(
            mirrors
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|url| !url.is_empty())
                .map(str::to_string),
        );
    }
    // Probe each candidate with a wall-clock ceiling and check cancellation
    // between them: without these checks a Cancel during the probe phase had
    // no effect until the download workers started.
    let mut probes = Vec::with_capacity(candidates.len());
    for candidate in &candidates {
        probes.push((
            candidate.clone(),
            probe_cancelable(client, candidate, &extra, probe_timeout, &control)?,
        ));
    }
    if control.is_canceled() {
        return Err(DownloadError::Canceled);
    }

    // h2-only origins reject an HTTP/1.1 client at the protocol level (ALPN /
    // connection reset), which surfaces as an unusable probe. Only in that
    // case is the multiplexed client used, and the whole candidate list is
    // re-probed so mirror eligibility stays consistent with the real client.
    let mut download_client = client.clone();
    let primary_unusable = probes
        .first()
        .is_some_and(|(_, info)| probe_needs_h2_fallback(info));
    if let Some(fallback) = fallback {
        if primary_unusable {
            let mut alt = Vec::with_capacity(candidates.len());
            for candidate in &candidates {
                alt.push((
                    candidate.clone(),
                    probe_cancelable(fallback, candidate, &extra, probe_timeout, &control)?,
                ));
            }
            if alt.iter().any(|(_, info)| usable(info)) {
                probes = alt;
                download_client = fallback.clone();
                let _ = sender.send(&PluginEvent::Log {
                    level: LogLevel::Warn,
                    message: format!(
                        "source rejected HTTP/1.1 ({}); falling back to the h2 client, shards will share one TCP",
                        probes
                            .first()
                            .and_then(|(_, info)| info.reason.clone())
                            .unwrap_or_else(|| "protocol mismatch".into())
                    ),
                    fields: Default::default(),
                });
            }
        }
    }

    if control.is_canceled() {
        return Err(DownloadError::Canceled);
    }

    let mut active_url = candidates.first().cloned().unwrap_or_default();
    let mut info = probes
        .first()
        .map(|(_, info)| info.clone())
        .unwrap_or_else(|| {
            client::probe_with_timeout(&download_client, &active_url, &extra, probe_timeout)
        });
    if probes.len() > 1 && (!info.supported || info.reason.is_some()) {
        for (candidate, mirror) in &probes[1..] {
            if mirror.supported && mirror.reason.is_none() {
                active_url = candidate.clone();
                info = mirror.clone();
                break;
            }
        }
    }
    // A failed probe (timeout / connection error) is reported as
    // supported=true + reason="probe failed: …" so mirror selection can skip
    // that source. If no healthy mirror took over, do not hand an unreachable
    // URL to the unbounded download path — that would just re-create the
    // 15-minute stall the probe timeout is meant to prevent.
    if info
        .reason
        .as_deref()
        .is_some_and(|reason| reason.starts_with("probe failed:"))
    {
        return Err(DownloadError::Protocol(
            info.reason.unwrap_or_else(|| "probe failed".into()),
        ));
    }

    resolved_task.url = active_url.clone();
    let task = &resolved_task;

    fs::create_dir_all(&paths.staging)?;

    if !info.supported {
        return Err(DownloadError::Protocol(
            info.reason.unwrap_or_else(|| "unsupported URL".into()),
        ));
    }

    let filename = task
        .filename
        .as_deref()
        .and_then(aether_plugin_sdk::fsutil::sanitize_filename)
        .or_else(|| info.filename.clone())
        .or_else(|| client::filename_from_url(&reqwest::Url::parse(&task.url).ok()?))
        .unwrap_or_else(|| "download.bin".into());

    let total = task.expected_size.or(info.size).filter(|size| *size > 0);
    let supports_range = info.accept_ranges && total.is_some();
    let connections = if supports_range {
        budget.lock().unwrap().connections.clamp(1, 16)
    } else {
        1
    };

    // Only same-file mirrors are eligible: Range support, identical size and
    // an identical strong ETag. Weak/absent ETags cannot prove the two sources
    // are the same bytes, so mid-download failover stays disabled.
    let has_strong_etag = info
        .etag
        .as_deref()
        .is_some_and(|etag| !etag.trim_start().starts_with("W/"));
    let mut mirrors = vec![active_url.clone()];
    if has_strong_etag {
        for (candidate, mirror) in &probes {
            if candidate == &active_url {
                continue;
            }
            if mirror.supported
                && mirror.reason.is_none()
                && mirror.accept_ranges
                && mirror.size == total
                && mirror.etag == info.etag
            {
                mirrors.push(candidate.clone());
            }
        }
    }

    let mut resume = load_or_create_state(
        paths,
        &resume_url,
        info.etag.as_deref(),
        total,
        &filename,
        supports_range,
        connections,
        sender,
    )?;

    if control.is_canceled() {
        return Err(DownloadError::Canceled);
    }

    let file_path = paths.staging.join(&filename);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&file_path)?;

    if let Some(total) = total {
        if file.metadata()?.len() != total {
            file.set_len(total)?;
        }
    }

    if resume.ranges.is_empty() {
        resume = ResumeState::new(
            resume_url.clone(),
            info.etag.clone(),
            total.unwrap_or(0),
            filename.clone(),
            supports_range,
            connections,
        );
    }

    let total_downloaded = resume.downloaded();
    let shared = Arc::new(Mutex::new(WorkQueue::new(resume)));
    let downloaded = Arc::new(AtomicU64::new(total_downloaded));
    let chunk_count = shared.lock().unwrap().chunks() as u32;
    // `connections` is the number of workers; a short queue may need fewer.
    // Extra workers would only race for an empty queue.
    let worker_count = connections.min(chunk_count).max(1);

    {
        let mut snapshot = progress.lock().unwrap();
        snapshot.downloaded = total_downloaded;
        snapshot.total = total;
        snapshot.connections = worker_count;
        snapshot.chunks_total = chunk_count;
    }

    let _ = sender.send(&PluginEvent::Metadata {
        task_id: task.task_id.clone(),
        metadata: Metadata {
            final_url: info.final_url.clone(),
            size: total,
            etag: info.etag.clone(),
            content_type: info.content_type.clone(),
            files: vec![],
        },
    });

    let file = Arc::new(file);
    let mut mirror_index = 0_usize;
    let mut final_error: Option<DownloadError> = None;
    // Shared by all workers and kept across mirror attempts so a source that
    // taught us to use fewer connections does not get the full count back.
    let cooldown = Arc::new(Cooldown::new(worker_count));
    let host_cap = budget.lock().unwrap().per_host_connections.clamp(1, 16);

    // One attempt per compatible source. Completed chunks stay in `shared`,
    // so a failover re-requests only the missing bytes.
    loop {
        // A new source means new claims: rebuild so every unfinished chunk is
        // queued again instead of staying owned by a worker of the old mirror.
        shared.lock().unwrap().rebuild();
        let attempt_url = mirrors[mirror_index].clone();
        let host = host_of(&attempt_url);
        // Held for the whole attempt; dropping it releases the host share on
        // completion, failure and cancellation alike.
        let _registration = gate.register(&host, &task.task_id, host_cap);
        let stop = Arc::new(AtomicBool::new(false));
        let (result_tx, result_rx) = mpsc::channel();
        let mut workers = Vec::new();
        for _ in 0..worker_count as usize {
            let client = download_client.clone();
            let url = attempt_url.clone();
            let host = host.clone();
            let task_id = task.task_id.clone();
            let sender = sender.clone();
            let file = file.clone();
            let shared = shared.clone();
            let downloaded = downloaded.clone();
            let control = control.clone();
            let result_tx = result_tx.clone();
            let extra = extra.clone();
            let throttle = throttle.clone();
            let budget = budget.clone();
            let gate = gate.clone();
            let cooldown = cooldown.clone();
            let stop = stop.clone();
            workers.push(thread::spawn(move || {
                let result = download_worker(
                    &client,
                    &url,
                    &host,
                    &task_id,
                    &sender,
                    &file,
                    &shared,
                    &downloaded,
                    &control,
                    supports_range,
                    &extra,
                    &throttle,
                    &budget,
                    &gate,
                    &cooldown,
                    &stop,
                );
                let _ = result_tx.send(result);
            }));
        }
        drop(result_tx);

        let mut active = worker_count;
        let mut first_error: Option<DownloadError> = None;
        let mut last_bytes = downloaded.load(Ordering::Relaxed);
        let mut last_speed_time = Instant::now();
        let mut last_progress = Instant::now() - PROGRESS_INTERVAL;
        let mut last_detail = Instant::now() - DETAIL_INTERVAL;
        let mut last_state = Instant::now();
        let mut disconnected = false;

        loop {
            if control.is_canceled() {
                break;
            }

            loop {
                match result_rx.try_recv() {
                    Ok(Ok(())) => active = active.saturating_sub(1),
                    Ok(Err(error)) => {
                        active = active.saturating_sub(1);
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                        // Stop the remaining workers without touching the
                        // user's cancel/pause state: a mirror failover needs
                        // the same TaskControl for the next attempt.
                        stop.store(true, Ordering::Relaxed);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }

            if disconnected || active == 0 {
                break;
            }

            let now = Instant::now();
            if now.duration_since(last_progress) >= PROGRESS_INTERVAL {
                let bytes = downloaded.load(Ordering::Relaxed);
                let elapsed = now.duration_since(last_speed_time).as_secs_f64();
                let speed = if elapsed > 0.0 && !control.is_paused() {
                    ((bytes.saturating_sub(last_bytes)) as f64 / elapsed) as u64
                } else {
                    0
                };
                last_bytes = bytes;
                last_speed_time = now;
                last_progress = now;

                let (done, total_ranges) = {
                    let queue = shared.lock().unwrap();
                    (
                        queue
                            .state()
                            .ranges
                            .iter()
                            .filter(|range| range.is_complete())
                            .count() as u32,
                        queue.chunks() as u32,
                    )
                };

                let mut snapshot = progress.lock().unwrap();
                snapshot.downloaded = bytes;
                snapshot.total = total;
                snapshot.speed_bps = speed;
                snapshot.chunks_done = done;
                snapshot.chunks_total = total_ranges;
                snapshot.seq = snapshot.seq.saturating_add(1);

                let eta_secs = eta(bytes, total, speed);
                let _ = sender.send(&PluginEvent::Progress {
                    task_id: task.task_id.clone(),
                    seq: snapshot.seq,
                    downloaded: bytes,
                    total,
                    speed_bps: speed,
                    eta_secs,
                    connections: if control.is_paused() { 0 } else { worker_count },
                    chunks_done: Some(done),
                    chunks_total: Some(total_ranges),
                });

                if now.duration_since(last_detail) >= DETAIL_INTERVAL {
                    last_detail = now;
                    let size = match total {
                        Some(total) => format!("{} / {}", human_size(bytes), human_size(total)),
                        None => human_size(bytes),
                    };
                    let _ = sender.send(&PluginEvent::Detail {
                        task_id: task.task_id.clone(),
                        data: serde_json::json!({
                            "speed": format!("{}/s", human_size(speed)),
                            "eta": eta_secs.map(|secs| format!("{secs} s")).unwrap_or_else(|| "-".into()),
                            "size": size,
                        }),
                    });
                }
            }

            if now.duration_since(last_state) >= STATE_INTERVAL {
                persist_state(paths, &shared, sender);
                last_state = now;
            }

            thread::sleep(Duration::from_millis(50));
        }

        for worker in workers {
            if worker.join().is_err() && first_error.is_none() {
                first_error = Some(DownloadError::Protocol("download worker panicked".into()));
            }
        }
        // Collect the results the monitor loop did not consume after breaking
        // on cancel: every joined worker has already sent its result, so
        // `active` here means "never reported", not "still running".
        loop {
            match result_rx.try_recv() {
                Ok(Ok(())) => active = active.saturating_sub(1),
                Ok(Err(error)) => {
                    active = active.saturating_sub(1);
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        persist_state(paths, &shared, sender);

        if control.is_canceled() {
            // A cancel only counts as a completion when every byte was
            // already there when it landed; otherwise the task must ack
            // Canceled, no matter what a worker reported while stopping.
            // The daemon clears the cancel latch on Failed(Canceled); a
            // Protocol/"stopped before the range completed" ack leaves it
            // armed for the 30s TTL and the late failure can then kill the
            // resumed execution.
            let finished = first_error.is_none() && active == 0 && is_complete(&shared, total);
            if !finished {
                final_error = Some(DownloadError::Canceled);
            }
            break;
        }
        if active > 0 && first_error.is_none() {
            first_error = Some(DownloadError::Protocol(
                "download worker stopped before the range completed".into(),
            ));
        }

        let Some(error) = first_error else {
            break;
        };

        if matches!(error, DownloadError::Canceled) {
            final_error = Some(error);
            break;
        }

        if mirror_retryable(&error) && mirror_index + 1 < mirrors.len() && !control.is_canceled() {
            mirror_index += 1;
            let next = &mirrors[mirror_index];
            let _ = sender.send(&PluginEvent::Log {
                level: aether_plugin_sdk::LogLevel::Warn,
                message: format!(
                    "source failed ({error}); switching to mirror {next}, keeping completed chunks and rebuilding the work queue"
                ),
                fields: Default::default(),
            });
            continue;
        }

        final_error = Some(error);
        break;
    }

    control.cancel();
    if let Some(DownloadError::InvalidRange) = final_error {
        // 416 means the server's view of the file changed; the saved ranges
        // are unusable, so drop them before the daemon retries from scratch.
        let _ = state::remove(&paths.staging);
        let _ = fs::remove_file(&file_path);
    }
    if let Some(error) = final_error {
        return Err(error);
    }

    let final_size = file.metadata()?.len();
    if let Some(total) = total {
        if final_size != total {
            return Err(DownloadError::Protocol(format!(
                "size mismatch: expected {total}, got {final_size}"
            )));
        }
    }

    file.sync_all()?;
    let checksum = aether_plugin_sdk::checksum::sha256_file(&file_path)?;
    if let Some(expected) = &task.checksum {
        if expected.algorithm != ChecksumAlgorithm::Sha256 {
            return Err(DownloadError::Protocol(
                "only SHA-256 checksums are supported".into(),
            ));
        }
        if !checksum.eq_ignore_ascii_case(&expected.value) {
            let _ = fs::remove_file(&file_path);
            let _ = state::remove(&paths.staging);
            return Err(DownloadError::ChecksumMismatch);
        }
    }

    state::remove(&paths.staging)?;
    sender.send(&PluginEvent::Completed {
        task_id: task.task_id.clone(),
        files: vec![FileInfo {
            relative_path: filename,
            size: final_size,
            checksum: Some(Checksum {
                algorithm: ChecksumAlgorithm::Sha256,
                value: checksum,
            }),
        }],
        plugin_state: Some(serde_json::json!({
            "etag": info.etag,
            "final_url": info.final_url,
        })),
    })?;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn load_or_create_state(
    paths: &TaskPaths,
    url: &str,
    etag: Option<&str>,
    total: Option<u64>,
    filename: &str,
    supports_range: bool,
    connections: u32,
    sender: &PluginSender,
) -> Result<ResumeState, DownloadError> {
    if let Some(mut state) = state::read(&paths.staging)? {
        let same_file = state.filename == filename;
        let reusable =
            state.matches(url, etag, total) && same_file && state.supports_range == supports_range;
        if reusable {
            // New chunks are 16 MiB; legacy files still hold their static
            // ranges, so migrate once here (the next persist writes version 1).
            state.normalize();
            return Ok(state);
        }
        // Anything else (different source/size, changed Range support, or a
        // range list that fails the no-gap/no-overlap check) must restart from
        // zero: resuming from an unverified state could leave holes in the file.
        let reason = state
            .invariant_error()
            .unwrap_or_else(|| "source or file changed".into());
        state::remove(&paths.staging)?;
        if same_file {
            let _ = fs::remove_file(paths.staging.join(filename));
        }
        let _ = sender.send(&PluginEvent::Log {
            level: LogLevel::Warn,
            message: format!("discarding resume state ({reason}); restarting from zero"),
            fields: Default::default(),
        });
    }

    Ok(ResumeState::new(
        url,
        etag.map(ToOwned::to_owned),
        total.unwrap_or(0),
        filename,
        supports_range,
        connections,
    ))
}

fn persist_state(paths: &TaskPaths, shared: &Arc<Mutex<WorkQueue>>, sender: &PluginSender) {
    let snapshot = shared.lock().unwrap().state().clone();
    if let Err(error) = state::write(&paths.staging, &snapshot) {
        let _ = sender.send(&PluginEvent::Log {
            level: aether_plugin_sdk::LogLevel::Warn,
            message: format!("failed to persist resume state: {error}"),
            fields: Default::default(),
        });
    }
}

fn is_complete(shared: &Arc<Mutex<WorkQueue>>, total: Option<u64>) -> bool {
    if total.is_none() {
        return true;
    }
    shared.lock().unwrap().state().is_complete()
}

/// A private comment for the chunk a worker currently owns. Kept across a
/// 418/429 cooldown so the bytes already written are not queued again.
#[derive(Clone, Copy)]
struct ChunkRun {
    index: usize,
    started: Instant,
}

/// How often a worker checks whether its chunk deserves a tail split.
const SPLIT_CHECK_INTERVAL: Duration = Duration::from_millis(250);

enum ReadOutcome {
    /// The response body ended; the chunk may or may not be complete.
    Done,
    /// The chunk was cut in half mid-body; drop the rest and re-read it.
    Split,
}

#[allow(clippy::too_many_arguments)]
fn download_worker(
    client: &Client,
    url: &str,
    host: &str,
    task_id: &str,
    sender: &PluginSender,
    file: &File,
    shared: &Arc<Mutex<WorkQueue>>,
    downloaded: &Arc<AtomicU64>,
    control: &Arc<TaskControl>,
    supports_range: bool,
    extra: &client::HeaderMap,
    throttle: &Arc<Mutex<Throttle>>,
    budget: &Arc<Mutex<Budget>>,
    gate: &Arc<HostGate>,
    cooldown: &Arc<Cooldown>,
    stop: &Arc<AtomicBool>,
) -> Result<(), DownloadError> {
    let mut attempts = 0;
    let mut current: Option<ChunkRun> = None;
    let mut split_reported = false;

    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(DownloadError::Aborted);
        }
        if !control.wait_until_running() {
            return Err(DownloadError::Canceled);
        }

        // A 418/429 parks every worker of the task until the shared deadline;
        // by then the connection limit has already been halved. The slot is
        // taken before claiming so no worker can outrun the per-host cap.
        wait_out_cooldown(control, stop, cooldown)?;
        let slot = take_slot(gate, host, task_id, cooldown, control, stop)?;

        let run = match current {
            Some(run) => run,
            None => {
                let Some(index) = shared.lock().unwrap().claim() else {
                    drop(slot);
                    return Ok(());
                };
                let run = ChunkRun {
                    index,
                    started: Instant::now(),
                };
                current = Some(run);
                split_reported = false;
                run
            }
        };
        let index = run.index;

        let (start, end, done) = {
            let queue = shared.lock().unwrap();
            let range = queue.state().ranges[index];
            (range.start, range.end, range.done)
        };

        if supports_range && start + done > end {
            drop(slot);
            shared.lock().unwrap().finish(index, run.started.elapsed());
            current = None;
            continue;
        }

        // A chunk is at most `CHUNK_BYTES`, so one request covers it; the cap
        // keeps a legacy range from turning into a multi-hundred-MiB request.
        let request_end = if supports_range {
            end.min(start + done + CHUNK_BYTES - 1)
        } else {
            end
        };
        let mut request =
            client::apply_headers(client.get(url), extra).header(ACCEPT_ENCODING, "identity");
        if supports_range {
            request = request.header(RANGE, format!("bytes={}-{}", start + done, request_end));
        } else if done > 0 {
            request = request.header(RANGE, format!("bytes={done}-"));
        }

        let response = match request.send() {
            Ok(response) => response,
            Err(error) => {
                drop(slot);
                if attempts < MAX_RETRIES && retryable_reqwest(&error) {
                    attempts += 1;
                    backoff(attempts);
                    continue;
                }
                return Err(DownloadError::Http(error));
            }
        };

        let status = response.status();
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            return Err(DownloadError::InvalidRange);
        }
        if !status.is_success() {
            // 418/429 mean "too many connections", not "bad request": cool the
            // task down and retry with fewer connections instead of failing
            // the whole task in the first round.
            if matches!(status.as_u16(), 418 | 429) {
                let retry_after = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_retry_after);
                let (limit, wait) = cooldown.note_rejection(retry_after);
                let _ = sender.send(&PluginEvent::Log {
                    level: LogLevel::Warn,
                    message: format!(
                        "HTTP {status} from {host}: cooling down {wait:?} and lowering the task to {limit} connection(s)"
                    ),
                    fields: Default::default(),
                });
                drop(response);
                drop(slot);
                if cooldown.strikes() >= MAX_RATE_LIMIT_STRIKES {
                    return Err(DownloadError::HttpStatus(status.as_u16()));
                }
                continue;
            }
            drop(slot);
            if attempts < MAX_RETRIES && retryable_status(status.as_u16()) {
                attempts += 1;
                backoff(attempts);
                continue;
            }
            return Err(DownloadError::HttpStatus(status.as_u16()));
        }

        if supports_range && status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(DownloadError::RangeIgnored);
        }

        let mut offset = if supports_range { start + done } else { done };
        if !supports_range && status == reqwest::StatusCode::OK && done > 0 {
            // Server ignored the resume Range. Only one worker exists in this
            // mode, so restarting the file is safe.
            file.set_len(0)?;
            downloaded.fetch_sub(done, Ordering::Relaxed);
            shared.lock().unwrap().state_mut().ranges[index].done = 0;
            offset = 0;
        }

        let mut response = response;
        let mut buffer = vec![0_u8; CHUNK];
        let mut last_split_check = Instant::now();
        let read_result = (|| -> Result<ReadOutcome, DownloadError> {
            loop {
                if stop.load(Ordering::Relaxed) {
                    return Err(DownloadError::Aborted);
                }
                if !control.wait_until_running() {
                    return Err(DownloadError::Canceled);
                }
                let read = match response.read(&mut buffer) {
                    Ok(read) => read,
                    // A mid-stream reset/timeout is resumable; a disk write
                    // failure below is not, so the two paths stay distinct.
                    Err(error) => return Err(DownloadError::Read(error)),
                };
                if read == 0 {
                    break;
                }
                // Shared token bucket: the limit applies to the whole task,
                // and `SetBudget` (aria2 changeOption) updates it live.
                let limit = budget.lock().unwrap().download_bps;
                let delay = {
                    let mut throttle = throttle.lock().unwrap();
                    throttle.set_limit(limit);
                    throttle.delay_for(read, Instant::now())
                };
                if !delay.is_zero() {
                    // Waiting while paused costs nothing extra; the bucket
                    // refills only as real time passes.
                    thread::sleep(delay);
                }
                write_all_at(file, &buffer[..read], offset)?;
                offset += read as u64;
                downloaded.fetch_add(read as u64, Ordering::Relaxed);

                let (new_end, split_now) = {
                    let mut queue = shared.lock().unwrap();
                    queue.state_mut().ranges[index].done += read as u64;
                    if !supports_range {
                        queue.state_mut().ranges[index].end = offset.saturating_sub(1);
                    }
                    let mut split_now = false;
                    if supports_range && last_split_check.elapsed() >= SPLIT_CHECK_INTERVAL {
                        last_split_check = Instant::now();
                        // Splitting only when the queue is dry: with work left
                        // an idle worker can simply steal the next chunk.
                        split_now = queue.split(index, run.started).is_some();
                    }
                    (queue.state().ranges[index].end, split_now)
                };
                if split_now && !split_reported {
                    split_reported = true;
                    let _ = sender.send(&PluginEvent::Log {
                        level: LogLevel::Info,
                        message: format!(
                            "slow chunk at byte {offset}: tail queued for idle workers"
                        ),
                        fields: Default::default(),
                    });
                }
                if supports_range && offset > new_end {
                    // The chunk was cut in half; stop reading the discarded tail.
                    return Ok(ReadOutcome::Split);
                }
            }
            Ok(ReadOutcome::Done)
        })();

        match read_result {
            Ok(ReadOutcome::Split) => {
                drop(slot);
                continue;
            }
            Ok(ReadOutcome::Done) => {
                if supports_range {
                    let (next, end_now) = {
                        let queue = shared.lock().unwrap();
                        let range = queue.state().ranges[index];
                        (range.next_offset(), range.end)
                    };
                    if next <= request_end.min(end_now) {
                        // The body ended before the bytes this request asked
                        // for: a truncated response. Retry the same slice; a
                        // clean slice boundary continues to the next slice.
                        attempts += 1;
                        if attempts >= MAX_RETRIES {
                            drop(slot);
                            return Err(DownloadError::Read(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "response ended before the requested range",
                            )));
                        }
                        drop(slot);
                        backoff(attempts);
                        continue;
                    }
                    attempts = 0;
                    if next <= end_now {
                        drop(slot);
                        continue;
                    }
                }
                drop(slot);
                shared.lock().unwrap().finish(index, run.started.elapsed());
                current = None;
            }
            Err(DownloadError::Canceled) => return Err(DownloadError::Canceled),
            Err(error) => {
                drop(slot);
                if attempts < MAX_RETRIES && retryable_error(&error) {
                    attempts += 1;
                    backoff(attempts);
                    continue;
                }
                return Err(error);
            }
        }
    }
}

fn wait_out_cooldown(
    control: &Arc<TaskControl>,
    stop: &Arc<AtomicBool>,
    cooldown: &Arc<Cooldown>,
) -> Result<(), DownloadError> {
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(DownloadError::Aborted);
        }
        if !control.wait_until_running() {
            return Err(DownloadError::Canceled);
        }
        let remaining = cooldown.remaining();
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(Duration::from_millis(200)));
    }
}

/// Poll for a per-host slot, staying responsive to pause/cancel and to other
/// tasks on the same host entering or leaving.
fn take_slot(
    gate: &Arc<HostGate>,
    host: &str,
    task_id: &str,
    cooldown: &Arc<Cooldown>,
    control: &Arc<TaskControl>,
    stop: &Arc<AtomicBool>,
) -> Result<crate::gate::Slot, DownloadError> {
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(DownloadError::Aborted);
        }
        if !control.wait_until_running() {
            return Err(DownloadError::Canceled);
        }
        if let Some(slot) = gate.acquire(host, task_id, cooldown.limit()) {
            return Ok(slot);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Host key for the per-host limiter: the hostname, so different ports and
/// schemes on the same origin still share one cap.
fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| url.to_string())
}

fn usable(info: &client::ProbeInfo) -> bool {
    info.supported && info.reason.is_none()
}

/// An HTTP/1.1 probe that failed at the connection/protocol level is the
/// signal to retry with the h2 client. A plain HTTP error status is a source
/// answer, not a protocol mismatch, so it must not trigger the fallback.
fn probe_needs_h2_fallback(info: &client::ProbeInfo) -> bool {
    if usable(info) {
        return false;
    }
    let reason = info.reason.as_deref().unwrap_or_default();
    reason.starts_with("probe failed") || !info.supported
}

/// Run one bounded probe but keep watching `control` while the request is in
/// flight. A bare checkpoint between probes could only react after a hung
/// mirror's full timeout elapsed; polling here lets Cancel take effect within
/// ~100ms. The probe worker ends on its own once its timeout fires, so no
/// unbounded thread is left behind.
fn probe_cancelable(
    client: &Client,
    candidate: &str,
    extra: &reqwest::header::HeaderMap,
    timeout: Duration,
    control: &TaskControl,
) -> Result<client::ProbeInfo, DownloadError> {
    let (tx, rx) = mpsc::channel();
    let probe_client = client.clone();
    let probe_url = candidate.to_string();
    let probe_headers = extra.clone();
    thread::spawn(move || {
        let _ = tx.send(client::probe_with_timeout(
            &probe_client,
            &probe_url,
            &probe_headers,
            timeout,
        ));
    });
    loop {
        if control.is_canceled() {
            return Err(DownloadError::Canceled);
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(info) => return Ok(info),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                if control.is_canceled() {
                    return Err(DownloadError::Canceled);
                }
                return Err(DownloadError::Protocol("probe worker stopped".into()));
            }
        }
    }
}

/// Errors that justify trying the same byte ranges on another mirror. Disk
/// errors, checksum/state failures and cancellation are not mirror problems.
fn mirror_retryable(error: &DownloadError) -> bool {
    matches!(
        error,
        DownloadError::Http(_)
            | DownloadError::Read(_)
            | DownloadError::HttpStatus(_)
            | DownloadError::RangeIgnored
            | DownloadError::Protocol(_)
    )
}

fn retryable_error(error: &DownloadError) -> bool {
    match error {
        DownloadError::Http(error) => retryable_reqwest(error),
        DownloadError::HttpStatus(status) => retryable_status(*status),
        DownloadError::Read(error) => retryable_read(error),
        _ => false,
    }
}

fn retryable_read(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            // reqwest's blocking read timeout is surfaced as `Other`.
            | io::ErrorKind::Other
    )
}

fn retryable_reqwest(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_request()
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500..=599)
}

fn backoff(attempt: u32) {
    thread::sleep(Duration::from_millis(200 * 2_u64.pow(attempt.min(4))));
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn eta(downloaded: u64, total: Option<u64>, speed: u64) -> Option<u64> {
    let total = total?;
    if speed == 0 {
        return None;
    }
    Some(total.saturating_sub(downloaded) / speed)
}

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("network read error: {0}")]
    Read(io::Error),

    #[error("http status {0}")]
    HttpStatus(u16),

    #[error("server ignored a Range request")]
    RangeIgnored,

    #[error("range is no longer satisfiable")]
    InvalidRange,

    #[error("canceled")]
    Canceled,

    #[error("download worker stopped")]
    Aborted,

    #[error("checksum mismatch")]
    ChecksumMismatch,

    #[error("state error: {0}")]
    State(#[from] state::StateError),

    #[error("sdk error: {0}")]
    Sdk(#[from] aether_plugin_sdk::SdkError),

    #[error("protocol error: {0}")]
    Protocol(String),
}

/// Scrub credential-bearing query values from a diagnostic string before it
/// reaches `PluginEvent::Failed` (and from there the SQLite task log). reqwest
/// 0.12 appends the full request URL to its `Display` output, so even a plain
/// `error.to_string()` can carry `access_token=SECRET` into logs and UI.
///
/// Mirrors the baidupan plugin's `redact_secrets`: a value runs from just after
/// `name=` to `&`, whitespace, a quote, a closing bracket/paren, `#` or end of
/// text. Keys must start at a query/word boundary so ordinary prose such as
/// `error code 5` or `mytoken=value` is left untouched.
fn redact_secrets(text: &str) -> String {
    const SENSITIVE: &[&str] = &[
        "access_token",
        "refresh_token",
        "auth_token",
        "access_key",
        "secret_key",
        "api_key",
        "apikey",
        "client_secret",
        "password",
        "passwd",
        "sign",
        "signature",
        "nonce",
        "session_id",
        "token",
    ];

    fn is_boundary(ch: Option<u8>) -> bool {
        matches!(
            ch,
            None | Some(b'?')
                | Some(b'&')
                | Some(b'(')
                | Some(b' ')
                | Some(b'\t')
                | Some(b'\r')
                | Some(b'\n')
                | Some(b'"')
                | Some(b'\'')
                | Some(b'<')
                | Some(b';')
        )
    }

    fn value_end(bytes: &[u8], start: usize) -> usize {
        let mut end = start;
        while end < bytes.len() {
            match bytes[end] {
                b'&' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b')' | b'>' | b'<' | b'#'
                | b',' | b';' => break,
                _ => end += 1,
            }
        }
        end
    }

    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let mut matched: Option<(&str, usize)> = None;
        if is_boundary(i.checked_sub(1).map(|p| bytes[p])) {
            for &name in SENSITIVE {
                let after_key = i + name.len();
                if after_key < bytes.len()
                    && &bytes[i..after_key] == name.as_bytes()
                    && bytes[after_key] == b'='
                {
                    matched = Some((name, value_end(bytes, after_key + 1)));
                    break;
                }
            }
        }
        if let Some((name, end)) = matched {
            out.push_str(name);
            out.push('=');
            out.push_str("REDACTED");
            i = end;
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

impl DownloadError {
    /// reqwest's `Display` stops at the request URL and hides the underlying
    /// cause (DNS failure, TLS handshake, connection refused, …). The message
    /// is all the user ever sees in the task log, so walk the source chain
    /// into it, then scrub any credentials embedded in the request URL.
    fn reqwest_message(error: &reqwest::Error) -> String {
        let mut message = error.to_string();
        let mut source = std::error::Error::source(error);
        while let Some(cause) = source {
            message.push_str(": ");
            message.push_str(&cause.to_string());
            source = cause.source();
        }
        redact_secrets(&message)
    }

    pub fn to_plugin_error(&self) -> PluginError {
        match self {
            Self::Canceled => PluginError::new(ErrorKind::Canceled, "canceled"),
            Self::Aborted => PluginError::new(ErrorKind::Internal, "download worker stopped"),
            Self::ChecksumMismatch => {
                PluginError::new(ErrorKind::Checksum, "SHA-256 mismatch").retryable(true)
            }
            Self::HttpStatus(status) => {
                let kind = match status {
                    401 | 403 => ErrorKind::Auth,
                    404 | 410 => ErrorKind::HttpStatus,
                    416 => ErrorKind::RangeMismatch,
                    _ => ErrorKind::HttpStatus,
                };
                PluginError::new(kind, format!("HTTP {status}"))
                    .retryable(retryable_status(*status))
                    .with_status(*status)
            }
            Self::Http(error) if error.is_timeout() => {
                PluginError::new(ErrorKind::Timeout, Self::reqwest_message(error)).retryable(true)
            }
            Self::Http(error) if error.is_connect() => {
                PluginError::new(ErrorKind::Connect, Self::reqwest_message(error)).retryable(true)
            }
            Self::Http(error) => {
                PluginError::new(ErrorKind::Protocol, Self::reqwest_message(error))
            }
            Self::Read(error) => {
                let kind = if retryable_read(error) {
                    ErrorKind::Connect
                } else {
                    ErrorKind::Internal
                };
                PluginError::new(kind, error.to_string()).retryable(retryable_read(error))
            }
            Self::RangeIgnored => PluginError::new(ErrorKind::RangeMismatch, self.to_string()),
            Self::InvalidRange => {
                PluginError::new(ErrorKind::RangeMismatch, self.to_string()).retryable(true)
            }
            Self::State(error) => PluginError::new(ErrorKind::Internal, error.to_string()),
            Self::Sdk(error) => PluginError::new(ErrorKind::Internal, error.to_string()),
            Self::Io(error) => {
                let kind = match error.kind() {
                    io::ErrorKind::PermissionDenied => ErrorKind::Permission,
                    io::ErrorKind::StorageFull => ErrorKind::DiskFull,
                    _ => ErrorKind::Internal,
                };
                PluginError::new(kind, error.to_string()).retryable(false)
            }
            // Future Protocol constructors may carry unredacted text; scrub
            // here as well. redact_secrets is idempotent on already-clean text.
            Self::Protocol(message) => {
                PluginError::new(ErrorKind::Protocol, redact_secrets(message))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_full_is_not_retryable() {
        let error = DownloadError::Io(io::Error::new(
            io::ErrorKind::StorageFull,
            "No space left on device",
        ))
        .to_plugin_error();
        assert_eq!(error.kind, ErrorKind::DiskFull);
        assert!(!error.retryable);

        let denied = DownloadError::Io(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
            .to_plugin_error();
        assert_eq!(denied.kind, ErrorKind::Permission);
    }

    #[test]
    fn human_size_switches_units() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(25 * 1024 * 1024), "25.0 MB");
    }

    #[test]
    fn eta_is_none_without_speed() {
        assert_eq!(eta(10, Some(100), 0), None);
        assert_eq!(eta(10, Some(100), 10), Some(9));
    }

    fn probe(reason: Option<&str>, supported: bool) -> client::ProbeInfo {
        client::ProbeInfo {
            supported,
            protocol: Some("https".into()),
            http_version: None,
            final_url: "https://example.test/file".into(),
            size: None,
            etag: None,
            content_type: None,
            filename: None,
            accept_ranges: false,
            reason: reason.map(ToOwned::to_owned),
        }
    }

    /// An h2-only origin fails the HTTP/1.1 probe at the transport level; a
    /// plain status answer must never send the task back to the h2 client.
    #[test]
    fn only_protocol_level_probe_failures_fall_back_to_h2() {
        assert!(probe_needs_h2_fallback(&probe(
            Some("probe failed: error sending request: connection closed"),
            true
        )));
        assert!(probe_needs_h2_fallback(&probe(Some("unsupported"), false)));
        assert!(!probe_needs_h2_fallback(&probe(
            Some("HTTP 403 Forbidden"),
            true
        )));
        assert!(!probe_needs_h2_fallback(&probe(None, true)));
    }

    #[test]
    fn host_key_ignores_port_and_path() {
        assert_eq!(host_of("http://127.0.0.1:8080/a?b=1"), "127.0.0.1");
        assert_eq!(host_of("https://example.test/x"), "example.test");
        assert_eq!(host_of("not a url"), "not a url");
    }

    #[test]
    fn redacts_access_token_in_error_url() {
        let text =
            "error sending request for url (https://example.test/file?access_token=SECRET&keep=ok)";
        let clean = redact_secrets(text);
        assert!(!clean.contains("SECRET"), "leaked token in {clean}");
        assert!(clean.contains("access_token=REDACTED"));
        assert!(clean.contains("keep=ok"));
    }

    #[test]
    fn redacts_multiple_sensitive_params() {
        let text = "https://x.test/cb?sign=AAA&nonce=BBB&password=CCC&keep=visible";
        let clean = redact_secrets(text);
        for secret in ["AAA", "BBB", "CCC"] {
            assert!(!clean.contains(secret), "leaked {secret} in {clean}");
        }
        assert!(clean.contains("sign=REDACTED"));
        assert!(clean.contains("nonce=REDACTED"));
        assert!(clean.contains("password=REDACTED"));
        assert!(clean.contains("keep=visible"));
    }

    #[test]
    fn redaction_leaves_ordinary_text_untouched() {
        let plain = "error sending request: connection refused";
        assert_eq!(redact_secrets(plain), plain);
        assert_eq!(
            redact_secrets("mytoken=value-with-no-boundary"),
            "mytoken=value-with-no-boundary"
        );
        assert_eq!(redact_secrets("error code=5"), "error code=5");
    }

    /// End-to-end: a real `reqwest::Error` whose Display carries a URL with a
    /// credential must be scrubbed by `reqwest_message` before it reaches the
    /// plugin error (and from there the SQLite task log).
    #[test]
    fn reqwest_message_redacts_url_credentials() {
        // Drive an actual request so reqwest builds a genuine error whose
        // Display includes the full URL (reqwest 0.12 appends "for url (...)").
        let url = "http://127.0.0.1:1/file?access_token=SECRET&keep=ok";
        let error = Client::new().get(url).send().unwrap_err();
        let message = DownloadError::reqwest_message(&error);
        assert!(!message.contains("SECRET"), "leaked token in {message}");
        assert!(message.contains("access_token=REDACTED"), "{message}");
        assert!(message.contains("keep=ok"), "{message}");

        // Same URL must be scrubbed through the public to_plugin_error path
        // used for Timeout / Connect / Protocol events.
        let plugin_error = DownloadError::Http(error).to_plugin_error();
        assert!(
            !plugin_error.message.contains("SECRET"),
            "leaked token in {}",
            plugin_error.message
        );
        assert!(plugin_error.message.contains("access_token=REDACTED"));
    }

    /// A metalink GET failure is wrapped by `MetalinkError::Http`, whose
    /// Display embeds the reqwest error (and therefore the full request URL).
    /// Drive the whole `run_with_budget` path so both the construction site
    /// (`resolve_with(...).map_err(...)`) and the `Protocol` branch of
    /// `to_plugin_error` are exercised before the `Failed` frame is emitted.
    #[derive(Clone, Default)]
    struct SharedSink(Arc<Mutex<Vec<u8>>>);

    impl io::Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn metalink_failure_redacts_url_credentials_in_failed_event() {
        let sink = SharedSink::default();
        let sender = PluginSender::new(Box::new(sink.clone()));
        // Port 1 refuses the connection; reqwest's Display carries this URL,
        // including its query credentials, into MetalinkError::Http.
        let url = "http://127.0.0.1:1/fail.meta4?access_token=SECRET&keep=ok";
        let task = TaskSpec {
            task_id: "redact-check".into(),
            url: url.into(),
            filename: None,
            settings: serde_json::json!({}),
            plugin_state: None,
            expected_size: None,
            checksum: None,
            proxy: None,
        };
        let paths = TaskPaths {
            staging: std::env::temp_dir().join(format!(
                "aether-metalink-redact-unused-{}-unused",
                std::process::id()
            )),
            final_dir: std::env::temp_dir().join("aether-metalink-redact-final"),
        };
        run_with_budget(
            sender,
            Client::new(),
            None,
            Arc::new(HostGate::default()),
            task,
            paths,
            Arc::new(Mutex::new(Budget::default())),
            Arc::new(TaskControl::new()),
            aether_plugin_sdk::task::shared_progress(),
        );

        let bytes = sink.0.lock().unwrap().clone();
        let mut cursor = io::Cursor::new(bytes);
        let failed = loop {
            let event = aether_plugin_sdk::read_frame::<_, PluginEvent>(&mut cursor)
                .expect("valid IPC frame")
                .expect("Failed event frame");
            if let PluginEvent::Failed { task_id, error } = event {
                assert_eq!(task_id, "redact-check");
                break error;
            }
        };
        assert!(
            !failed.message.contains("SECRET"),
            "leaked token in {}",
            failed.message
        );
        assert!(
            failed.message.contains("access_token=REDACTED"),
            "{}",
            failed.message
        );
        assert!(failed.message.contains("keep=ok"), "{}", failed.message);
    }

    /// Pins the construction site itself: inspect the raw `DownloadError`
    /// before `to_plugin_error` can redact anything downstream.
    #[test]
    fn metalink_construction_redacts_url_credentials() {
        let sink = SharedSink::default();
        let sender = PluginSender::new(Box::new(sink.clone()));
        let url = "http://127.0.0.1:1/fail.meta4?access_token=SECRET&keep=ok";
        let task = TaskSpec {
            task_id: "redact-construction".into(),
            url: url.into(),
            filename: None,
            settings: serde_json::json!({}),
            plugin_state: None,
            expected_size: None,
            checksum: None,
            proxy: None,
        };
        let paths = TaskPaths {
            staging: std::env::temp_dir().join(format!(
                "aether-metalink-redact-unused-{}-unused-2",
                std::process::id()
            )),
            final_dir: std::env::temp_dir().join("aether-metalink-redact-final"),
        };
        let error = run_inner(
            &sender,
            &Client::new(),
            None,
            &Arc::new(HostGate::default()),
            &task,
            &paths,
            Arc::new(Mutex::new(Budget::default())),
            Arc::new(TaskControl::new()),
            &aether_plugin_sdk::task::shared_progress(),
        )
        .expect_err("metalink GET must fail on a refused port");
        let DownloadError::Protocol(message) = error else {
            panic!("expected Protocol error, got {error:?}");
        };
        assert!(!message.contains("SECRET"), "leaked token in {message}");
        assert!(message.contains("access_token=REDACTED"), "{message}");
        assert!(message.contains("keep=ok"), "{message}");
    }

    /// Proves the consumer-side defense independently of any constructor:
    /// a future `Protocol(String)` construction site is covered too.
    #[test]
    fn protocol_branch_redacts_url_credentials() {
        let error = DownloadError::Protocol(
            "protocol error: http error: error sending request for url (https://example.test/a.metalink?access_token=SECRET&keep=ok)"
                .into(),
        );
        let plugin_error = error.to_plugin_error();
        assert_eq!(plugin_error.kind, ErrorKind::Protocol);
        assert!(
            !plugin_error.message.contains("SECRET"),
            "leaked token in {}",
            plugin_error.message
        );
        assert!(plugin_error.message.contains("access_token=REDACTED"));
        assert!(plugin_error.message.contains("keep=ok"));
    }
}
