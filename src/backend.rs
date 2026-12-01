//! Daemon bridge for the Slint UI.
//!
//! The window never touches SQLite, plugins or worker threads: a background
//! thread keeps a long-lived subscription to `aether-daemon`, mirrors the task
//! list into [`crate::model::Task`] values, and accepts commands over a
//! channel. The UI polls a cheap snapshot at its own pace.

use std::collections::{HashMap, VecDeque};

use aether_daemon::{PluginInfo, Stats};
use serde_json::{json, Value};

use crate::model::Task;

/// Split a pasted download field into individual URLs: whitespace
/// separates them (newline-separated clipboard content included), so one
/// dialog submit can queue a batch or several magnets at once. Returns
/// tokens in order; empty input yields nothing (the dialog already guards
/// an empty field).
pub fn split_urls(input: &str) -> Vec<&str> {
    input.split_whitespace().collect()
}

/// Immutable view of the daemon state, cloned per UI refresh.
#[derive(Clone, Default, PartialEq)]
pub struct Snapshot {
    pub tasks: Vec<Task>,
    /// Aggregate download speed samples (one per second).
    pub history: VecDeque<f64>,
    /// False while the daemon is unreachable (the UI can show a hint).
    pub connected: bool,
    /// Default download root, used as the new-download dialog's path.
    pub download_dir: String,
    /// Dashboard counters, refreshed about once a second.
    pub stats: Option<Stats>,
    /// Installed plugins, sorted by id (stable order doubles as row ids).
    pub plugins: Vec<PluginInfo>,
    /// Current daemon settings (`get_settings`), `None` while disconnected.
    pub settings: Option<Value>,
    /// Latest plugin detail payload per UI task id (BT peers/seeding, …).
    pub details: HashMap<i32, Value>,
}

pub use imp::Backend;

/// Build the task-level settings JSON for an `add` request. Speed limit is
/// kept as `max_speed_bps`; the UI's segments choice becomes `connections`
/// only when it is an explicit override; a non-empty note rides along in the
/// same free-form settings object (persisted verbatim by the daemon store).
fn add_task_settings(speed_limit_kb: f32, connections: Option<u32>, note: &str) -> Value {
    let mut settings = if speed_limit_kb > 0.0 {
        json!({"max_speed_bps": (speed_limit_kb as u64) * 1024})
    } else {
        json!({})
    };
    if let Some(connections) = connections {
        settings["connections"] = json!(connections);
    }
    if !note.is_empty() {
        settings["note"] = json!(note);
    }
    settings
}

/// A task that reached a terminal state, with everything the UI needs to
/// notify or open it.
#[derive(Debug, Clone)]
pub struct Finished {
    pub done: bool,
    pub name: String,
    /// Download directory (present for completions).
    pub dir: Option<String>,
    /// File name inside `dir` (present for completions).
    pub file: Option<String>,
    pub error: Option<String>,
}

mod imp {
    use std::collections::{HashMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::process::{Command as Process, Stdio};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use aether_daemon::client::Client;
    use aether_daemon::client::Subscription;
    use aether_daemon::{DaemonError, PluginInfo, Stats, StoredTask, TaskState};
    use serde_json::{json, Value};

    use super::{add_task_settings, Finished, Snapshot};
    use crate::model::{Status, Task, CHUNK_COUNT, HISTORY_LEN};

    enum Command {
        Add {
            url: String,
            dir: String,
            speed_limit_kb: f32,
            connections: Option<u32>,
            note: String,
        },
        Action {
            id: i32,
            action: i32,
        },
        Proxy {
            mode: String,
            url: String,
        },
        /// One `set_settings` patch, e.g. `{"dns": "223.5.5.5"}`.
        Setting {
            patch: Value,
        },
        Plugin {
            row: i32,
            enabled: bool,
        },
        /// Install a plugin package directory (daemon verifies its manifest
        /// signature when a release key is configured).
        InstallPlugin {
            path: String,
        },
        /// Remove an installed plugin package (refused while tasks run).
        UninstallPlugin {
            row: i32,
        },
        /// Reinstall the retained previous version of a plugin.
        RollbackPlugin {
            row: i32,
        },
        /// Replace one plugin's stored configuration (validated by the daemon).
        PluginSettings {
            plugin_id: String,
            settings: Value,
        },
        /// Re-scan the plugins directory without restarting the daemon.
        RescanPlugins,
        /// Check the update manifest and install every outdated plugin.
        PluginUpdateAll,
        /// Refresh the cached `plugin_updates` reply (rate-limited: the
        /// daemon fetches and verifies a remote manifest).
        PluginUpdates,
        /// Ask the daemon to check for a new app release now. The result
        /// appears in `stats.update` on the next sample.
        CheckUpdate,
        /// Stop polling while the window is not visible. Resuming forces one
        /// full refresh so the first visible frame is not stale.
        Pause(bool),
    }

    struct Shared {
        snapshot: Snapshot,
        notice: Option<String>,
        completed: Vec<Finished>,
        /// Last `plugin_updates` reply; `configured: false` means the daemon
        /// has no update channel, not that everything is current.
        plugin_updates: Option<Value>,
    }

    pub struct Backend {
        commands: Sender<Command>,
        shared: Arc<Mutex<Shared>>,
        started: Instant,
    }

    impl Backend {
        pub fn spawn() -> Self {
            let (commands, receiver) = mpsc::channel();
            let shared = Arc::new(Mutex::new(Shared {
                snapshot: Snapshot::default(),
                notice: None,
                completed: Vec::new(),
                plugin_updates: None,
            }));
            let worker_shared = shared.clone();
            thread::spawn(move || worker(receiver, worker_shared));
            Self {
                commands,
                shared,
                started: Instant::now(),
            }
        }

        pub fn snapshot(&self) -> Snapshot {
            let guard = self.shared.lock().unwrap();
            Snapshot {
                tasks: guard.snapshot.tasks.clone(),
                history: guard.snapshot.history.clone(),
                connected: guard.snapshot.connected,
                download_dir: guard.snapshot.download_dir.clone(),
                stats: guard.snapshot.stats.clone(),
                plugins: guard.snapshot.plugins.clone(),
                settings: guard.snapshot.settings.clone(),
                details: guard.snapshot.details.clone(),
            }
        }

        /// Slow sine used by the “live” indicator, independent of the daemon.
        pub fn drift(&self) -> f32 {
            (self.started.elapsed().as_secs_f32() * 0.22).sin()
        }

        /// Only the app-update status the 5 Hz UI clock watches. Reading it
        /// through `snapshot()` cloned every task, plugin and detail payload
        /// twice a tick just to inspect `stats.update`.
        pub fn update_status(&self) -> Option<Value> {
            self.shared
                .lock()
                .unwrap()
                .snapshot
                .stats
                .as_ref()
                .and_then(|stats| stats.update.clone())
        }

        pub fn apply_action(&self, id: i32, action: i32) {
            let _ = self.commands.send(Command::Action { id, action });
        }

        /// Stop or resume the polling loop. Hidden windows do not need
        /// samples; resuming re-reads the daemon once before the next tick.
        pub fn set_paused(&self, paused: bool) {
            let _ = self.commands.send(Command::Pause(paused));
        }

        pub fn add_task(
            &self,
            url: &str,
            path: &str,
            speed_limit_kb: f32,
            connections: Option<u32>,
            note: &str,
        ) {
            let _ = self.commands.send(Command::Add {
                url: url.to_string(),
                dir: path.to_string(),
                speed_limit_kb,
                connections,
                note: note.to_string(),
            });
        }

        pub fn set_proxy(&self, mode: &str, url: &str) {
            let _ = self.commands.send(Command::Proxy {
                mode: mode.to_string(),
                url: url.to_string(),
            });
        }

        /// Send one `set_settings` patch (key → value pairs) to the daemon.
        pub fn set_setting(&self, patch: Value) {
            let _ = self.commands.send(Command::Setting { patch });
        }

        /// Enable/disable the plugin displayed at row `row` (index into the
        /// snapshot's plugin list).
        pub fn set_plugin_enabled(&self, row: i32, enabled: bool) {
            let _ = self.commands.send(Command::Plugin { row, enabled });
        }

        /// Install a plugin package (directory containing plugin.json).
        /// Success and failure both surface through `take_notice`.
        pub fn install_plugin(&self, path: &str) {
            let _ = self.commands.send(Command::InstallPlugin {
                path: path.to_string(),
            });
        }

        /// Remove an installed plugin. The daemon refuses while its tasks
        /// are running; the outcome surfaces through `take_notice`.
        pub fn uninstall_plugin(&self, row: i32) {
            let _ = self.commands.send(Command::UninstallPlugin { row });
        }

        /// Reinstall the retained previous version (same verification path
        /// as a fresh install).
        pub fn rollback_plugin(&self, row: i32) {
            let _ = self.commands.send(Command::RollbackPlugin { row });
        }

        /// Save one plugin's configuration. The daemon validates it against
        /// the plugin's `settings_schema`; the outcome surfaces as a notice.
        pub fn set_plugin_settings(&self, plugin_id: &str, settings: Value) {
            let _ = self.commands.send(Command::PluginSettings {
                plugin_id: plugin_id.to_string(),
                settings,
            });
        }

        /// Ask the daemon to re-scan the plugins directory (count in the
        /// resulting notice).
        pub fn rescan_plugins(&self) {
            let _ = self.commands.send(Command::RescanPlugins);
        }

        /// Check the update manifest and install every outdated plugin;
        /// the summary arrives through `take_notice`.
        pub fn plugin_update_all(&self) {
            let _ = self.commands.send(Command::PluginUpdateAll);
        }

        /// Last `plugin_updates` reply, refreshed by the worker at plugin
        /// list refresh time. `configured: false` means no update channel.
        pub fn plugin_updates(&self) -> Option<Value> {
            self.shared.lock().unwrap().plugin_updates.clone()
        }

        /// Trigger one app-update check in the daemon. The About panel reads
        /// the live status from the dashboard sample, so no reply is needed.
        pub fn check_update(&self) {
            let _ = self.commands.send(Command::CheckUpdate);
        }

        /// Pop the most recent error surfaced by the daemon.
        pub fn take_notice(&self) -> Option<String> {
            self.shared.lock().unwrap().notice.take()
        }

        /// Drain finished tasks (completed or failed) since the last call;
        /// the UI uses them for the after-done action and notifications.
        pub fn take_finished(&self, out: &mut Vec<Finished>) {
            let mut guard = self.shared.lock().unwrap();
            out.append(&mut guard.completed);
        }

        /// Wall-clock epoch millis, used for the records' relative times.
        pub fn now_ms(&self) -> i64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_millis() as i64)
                .unwrap_or(0)
        }
    }

    #[derive(Default)]
    struct Worker {
        client: Option<Client>,
        subscription: Option<Subscription>,
        /// Success feedback from the last command, drained into `Shared`
        /// by the worker loop (errors travel through the `handle` result).
        notice: Option<String>,
        /// Daemon records keyed by ASCII id.
        records: HashMap<String, StoredTask>,
        /// Display order (newest first).
        order: Vec<String>,
        ids: HashMap<String, i32>,
        reverse: HashMap<i32, String>,
        next_id: i32,
        history: HashMap<String, VecDeque<f64>>,
        global: VecDeque<f64>,
        download_dir: String,
        sampled: Option<Instant>,
        refreshed: Option<Instant>,
        needs_refresh: bool,
        offline_notice: bool,
        stats: Option<Stats>,
        stats_sampled: Option<Instant>,
        plugins: Vec<PluginInfo>,
        /// Cached `plugin_updates` reply and when it was last fetched (the
        /// manifest check is a network round-trip).
        plugin_updates: Option<Value>,
        plugin_updates_at: Option<Instant>,
        /// Daemon settings, from `get_settings` and `settings_changed` events.
        settings: Option<Value>,
        /// Detail payloads from plugin `Detail` events, keyed by daemon id.
        details: HashMap<String, Value>,
        /// Finished tasks (completed or failed), drained by the UI to run the
        /// "after done" action and the desktop notification.
        completed: VecDeque<Finished>,
        /// The window is hidden: no sampling, no daemon round-trips, no
        /// publishing. The loop parks on the command channel instead.
        paused: bool,
    }

    fn worker(receiver: Receiver<Command>, shared: Arc<Mutex<Shared>>) {
        let socket = aether_daemon::client::default_socket();
        let mut worker = Worker {
            next_id: 1,
            ..Worker::default()
        };

        loop {
            // Hidden window: park on the command channel. Resuming flips
            // `paused` in `handle`, and the next pass does a full refresh.
            if worker.paused {
                let Ok(command) = receiver.recv() else { return };
                run_command(&mut worker, command, &shared);
                continue;
            }

            if worker.client.is_none() {
                match worker.ensure_client(&socket) {
                    Ok(()) => worker.offline_notice = false,
                    Err(error) => {
                        // One notice per outage, not one per retry.
                        if !worker.offline_notice {
                            worker.offline_notice = true;
                            start_daemon();
                            let mut guard = shared.lock().unwrap();
                            guard.snapshot.connected = false;
                            guard.notice = Some(crate::i18n::tr(
                                format!("后台服务未就绪：{error}。已尝试自动启动 aether-daemon。"),
                                format!("Daemon not ready: {error}. Tried starting aether-daemon automatically."),
                            ));
                        }
                        thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                }
            }

            if let Ok(command) = receiver.recv_timeout(Duration::from_millis(50)) {
                run_command(&mut worker, command, &shared);
            }
            worker.pump_events();
            worker.sample();
            worker.maybe_refresh();
            worker.maybe_stats();
            worker.publish(&shared);
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn run_command(worker: &mut Worker, command: Command, shared: &Arc<Mutex<Shared>>) {
        match worker.handle(command) {
            Ok(()) => {
                if let Some(notice) = worker.notice.take() {
                    shared.lock().unwrap().notice = Some(notice);
                }
            }
            Err(error) => {
                // Connection died mid-command: drop it and reconnect.
                worker.disconnect();
                shared.lock().unwrap().notice = Some(error.to_string());
            }
        }
    }

    /// Best effort: start the daemon the same way a packaged install would.
    fn start_daemon() {
        if std::env::var_os("AETHER_NO_AUTOSTART").is_some() {
            return;
        }
        let download_dir = default_download_dir();
        let daemon_name = format!("aether-daemon{}", std::env::consts::EXE_SUFFIX);
        let mut candidates = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join(&daemon_name));
            }
        }
        candidates.push(PathBuf::from(&daemon_name));
        for candidate in candidates {
            let spawned = Process::new(&candidate)
                .arg("--download-dir")
                .arg(&download_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if spawned.is_ok() {
                return;
            }
        }
    }

    /// `XDG_DOWNLOAD_DIR` from `user-dirs.dirs`, else `~/Downloads`. On
    /// Windows: the user profile's `Downloads`.
    fn default_download_dir() -> PathBuf {
        #[cfg(windows)]
        if let Some(home) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(home).join("Downloads");
        }
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            let config = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"))
                .join("user-dirs.dirs");
            if let Ok(text) = std::fs::read_to_string(config) {
                for line in text.lines() {
                    let Some(value) = line.strip_prefix("XDG_DOWNLOAD_DIR=") else {
                        continue;
                    };
                    let value = value.trim().trim_matches('"');
                    let value = value.replace("$HOME", &home.to_string_lossy());
                    if !value.is_empty() {
                        return PathBuf::from(value);
                    }
                }
            }
            return home.join("Downloads");
        }
        PathBuf::from("downloads")
    }

    /// Map a reveal outcome to the exact notice text. Success is only ever
    /// reported for the `Opened` variant: a refused opener or a missing path
    /// gets a distinct, accurate message instead of a false "revealed".
    fn reveal_notice(outcome: crate::platform::RevealOutcome) -> String {
        use crate::platform::RevealOutcome;
        match outcome {
            RevealOutcome::Opened(_) => {
                crate::i18n::tr("已在文件管理器中定位到文件", "Revealed in the file manager")
            }
            RevealOutcome::Failed(path) => crate::i18n::tr(
                format!("无法打开：{}", path.display()),
                format!("Could not open: {}", path.display()),
            ),
            RevealOutcome::NoPath => crate::i18n::tr(
                "该任务没有可打开的文件路径",
                "This task has no file path to open",
            ),
        }
    }

    impl Worker {
        /// Resolve the task's landed path from the cached records and open it,
        /// reporting the real outcome through the notice channel. No daemon
        /// round-trip is needed: `records`/`reverse` are already mirrored.
        fn reveal_task(&mut self, id: i32) {
            let Some(daemon_id) = self.reverse.get(&id).cloned() else {
                self.notice = Some(reveal_notice(crate::platform::RevealOutcome::NoPath));
                return;
            };
            let record = self.records.get(&daemon_id);
            let dir = record
                .and_then(|record| record.target_dir.clone())
                .unwrap_or_else(|| self.download_dir.clone());
            // Only a completed task has a landed file worth revealing; for
            // every other state open the directory instead of a phantom file.
            let file = record
                .filter(|record| record.state == TaskState::Completed)
                .and_then(|record| record.filename.clone())
                .filter(|name| !name.is_empty());
            let path = crate::platform::reveal_task_path(&dir, file.as_deref());
            let outcome =
                crate::platform::reveal_task(path, |path| crate::platform::open_path(path));
            self.notice = Some(reveal_notice(outcome));
        }

        fn disconnect(&mut self) {
            self.client = None;
            self.subscription = None;
            self.records.clear();
            self.order.clear();
            self.ids.clear();
            self.reverse.clear();
            self.stats = None;
            self.plugins.clear();
            self.settings = None;
            self.plugin_updates = None;
            self.plugin_updates_at = None;
            self.needs_refresh = true;
        }

        fn ensure_client(&mut self, socket: &Path) -> Result<(), DaemonError> {
            // Reconnected lazily after a failure.
            let _ = socket;
            if self.client.is_some() && self.subscription.is_some() {
                return Ok(());
            }
            let mut client = Client::connect(&aether_daemon::client::default_socket())?;
            client.ping()?;
            let subscription =
                Client::connect(&aether_daemon::client::default_socket())?.subscribe()?;
            self.client = Some(client);
            self.subscription = Some(subscription);
            self.refresh_all()?;
            // Seed the settings mirror so the page shows real daemon state.
            if let Some(client) = self.client.as_mut() {
                let value = client.call("get_settings", None, None, None, None, json!({}))?;
                self.settings = Some(value["settings"].clone());
            }
            Ok(())
        }

        fn handle(&mut self, command: Command) -> Result<(), DaemonError> {
            // Visibility is handled without a daemon round-trip: pausing must
            // work even while the daemon is down.
            if let Command::Pause(paused) = command {
                self.paused = paused;
                if !paused {
                    // Back on screen: re-read everything on the next pass
                    // instead of waiting for the usual 1s/5s/20s intervals.
                    self.needs_refresh = true;
                    self.refreshed = None;
                    self.stats_sampled = None;
                    self.sampled = None;
                }
                return Ok(());
            }
            // Revealing a file uses the already-mirrored task records, so it
            // works without a daemon round-trip (and even while the daemon is
            // briefly unreachable). The outcome is reported as a notice.
            if let Command::Action { id, action: 3 } = command {
                self.reveal_task(id);
                return Ok(());
            }
            let socket = aether_daemon::client::default_socket();
            self.ensure_client(&socket)?;
            let Some(client) = self.client.as_mut() else {
                return Ok(());
            };
            match command {
                Command::Add {
                    url,
                    dir,
                    speed_limit_kb,
                    connections,
                    note,
                } => {
                    let dir = dir.trim();
                    let dir = (!dir.is_empty()).then_some(dir);
                    let settings = add_task_settings(speed_limit_kb, connections, &note);
                    client.call_with_priority(
                        "add",
                        Some(&url),
                        None,
                        dir,
                        None,
                        None,
                        settings,
                    )?;
                    self.needs_refresh = true;
                }
                Command::Action { id, action } => {
                    let Some(daemon_id) = self.reverse.get(&id).cloned() else {
                        return Ok(());
                    };
                    let state = self
                        .records
                        .get(&daemon_id)
                        .map(|record| record.state)
                        .unwrap_or(TaskState::Queued);
                    match action {
                        // 0 = pause / resume toggle.
                        0 => {
                            if matches!(state, TaskState::Running | TaskState::Queued) {
                                client.call(
                                    "pause",
                                    None,
                                    None,
                                    None,
                                    Some(&daemon_id),
                                    json!({}),
                                )?;
                            } else if !matches!(state, TaskState::Completed) {
                                client.call(
                                    "resume",
                                    None,
                                    None,
                                    None,
                                    Some(&daemon_id),
                                    json!({}),
                                )?;
                            }
                        }
                        // 1 = retry a failed task.
                        1 => {
                            client.call("resume", None, None, None, Some(&daemon_id), json!({}))?;
                        }
                        // 2 = remove: cancel first, terminal tasks can be deleted.
                        2 => {
                            if !matches!(state, TaskState::Completed | TaskState::Canceled) {
                                let _ = client.call(
                                    "cancel",
                                    None,
                                    None,
                                    None,
                                    Some(&daemon_id),
                                    json!({}),
                                );
                            }
                            client.call("delete", None, None, None, Some(&daemon_id), json!({}))?;
                            self.forget(&daemon_id);
                        }
                        // 3 is handled before connecting (see `handle`).
                        3 => {}
                        _ => {}
                    }
                    self.needs_refresh = true;
                }
                Command::Proxy { mode, url } => {
                    let proxy = match mode.as_str() {
                        "直连" | "none" | "direct" => json!({"mode": "none"}),
                        "手动" | "custom" => {
                            if url.trim().is_empty() {
                                return Ok(());
                            }
                            json!({"mode": "custom", "url": url.trim()})
                        }
                        _ => json!({"mode": "system"}),
                    };
                    client.call(
                        "set_settings",
                        None,
                        None,
                        None,
                        None,
                        json!({"proxy": proxy}),
                    )?;
                }
                Command::Setting { patch } => {
                    client.call("set_settings", None, None, None, None, patch)?;
                }
                Command::Plugin { row, enabled } => {
                    let Some(plugin) = self.plugins.get(row as usize) else {
                        return Ok(());
                    };
                    let plugin_id = plugin.id.clone();
                    client.set_plugin_enabled(&plugin_id, enabled)?;
                    self.needs_refresh = true;
                }
                Command::PluginSettings {
                    plugin_id,
                    settings,
                } => {
                    client.set_plugin_settings(&plugin_id, settings)?;
                    self.needs_refresh = true;
                    self.notice = Some(crate::i18n::tr(
                        format!("已保存 {plugin_id} 的插件设置"),
                        format!("Saved settings for {plugin_id}"),
                    ));
                }
                Command::UninstallPlugin { row } => {
                    let Some(plugin) = self.plugins.get(row as usize) else {
                        return Ok(());
                    };
                    let plugin_id = plugin.id.clone();
                    client.uninstall_plugin(&plugin_id)?;
                    self.needs_refresh = true;
                    self.notice = Some(crate::i18n::tr(
                        format!("已卸载插件 {plugin_id}"),
                        format!("Uninstalled plugin {plugin_id}"),
                    ));
                }
                Command::RollbackPlugin { row } => {
                    let Some(plugin) = self.plugins.get(row as usize) else {
                        return Ok(());
                    };
                    let plugin_id = plugin.id.clone();
                    let value = client.rollback_plugin(&plugin_id)?;
                    let version = value["version"].as_str().unwrap_or_default().to_string();
                    self.needs_refresh = true;
                    self.notice = Some(crate::i18n::tr(
                        format!("已回滚插件 {plugin_id} 到 {version}"),
                        format!("Rolled plugin {plugin_id} back to {version}"),
                    ));
                }
                Command::InstallPlugin { path } => {
                    let value = client.install_plugin(&path)?;
                    let id = value["plugin_id"].as_str().unwrap_or("plugin").to_string();
                    let version = value["version"].as_str().unwrap_or_default().to_string();
                    let replaced = value["replaced"].as_bool().unwrap_or(false);
                    self.needs_refresh = true;
                    self.notice = Some(if replaced {
                        crate::i18n::tr(
                            format!("已更新插件 {id} {version}"),
                            format!("Updated plugin {id} {version}"),
                        )
                    } else {
                        crate::i18n::tr(
                            format!("已安装插件 {id} {version}"),
                            format!("Installed plugin {id} {version}"),
                        )
                    });
                }
                Command::RescanPlugins => {
                    let value = client.rescan_plugins()?;
                    let total = value["plugins"].as_u64().unwrap_or(0);
                    self.needs_refresh = true;
                    self.notice = Some(crate::i18n::tr(
                        format!("已重新扫描插件目录：{total} 个插件"),
                        format!("Re-scanned the plugin directory: {total} plugins"),
                    ));
                }
                Command::CheckUpdate => {
                    // `checking` is already reported through stats; a daemon
                    // without an update source answers `disabled`, which the
                    // panel renders as "not configured".
                    client.update_check()?;
                    self.stats_sampled = None;
                }
                Command::PluginUpdates => {
                    let due = self
                        .plugin_updates_at
                        .map(|at| at.elapsed() >= Duration::from_secs(300))
                        .unwrap_or(true);
                    if due {
                        if let Ok(value) = client.plugin_updates() {
                            self.plugin_updates = Some(value);
                            self.plugin_updates_at = Some(Instant::now());
                        }
                    }
                }
                Command::PluginUpdateAll => {
                    let value = client.plugin_update_all()?;
                    let updated = value["updated"].as_array().cloned().unwrap_or_default();
                    let failed = value["failed"].as_array().cloned().unwrap_or_default();
                    // Re-check on the next refresh so updated rows stop
                    // claiming an update is available.
                    self.plugin_updates = None;
                    self.plugin_updates_at = None;
                    self.needs_refresh = true;
                    self.notice = Some(if value["rollout_gated"].as_bool().unwrap_or(false) {
                        // Outside the manifest's staged rollout: nothing was
                        // installed, and "up to date" would be a lie.
                        crate::i18n::tr(
                            "本机不在本次发布灰度内，插件更新已暂缓",
                            "This machine is outside the release rollout; plugin updates are held back",
                        )
                    } else if updated.is_empty() && failed.is_empty() {
                        crate::i18n::tr("插件已是最新", "Plugins are up to date")
                    } else {
                        let names = updated
                            .iter()
                            .filter_map(|item| item.as_str())
                            .collect::<Vec<_>>()
                            .join("、");
                        let failures = if failed.is_empty() {
                            String::new()
                        } else {
                            crate::i18n::tr(
                                format!("；{} 个失败", failed.len()),
                                format!("; {} failed", failed.len()),
                            )
                        };
                        crate::i18n::tr(
                            format!("已更新 {} 个插件：{names}{failures}", updated.len()),
                            format!("Updated {} plugins: {names}{failures}", updated.len()),
                        )
                    });
                }
                Command::Pause(_) => unreachable!("handled before connecting"),
            }
            Ok(())
        }

        fn refresh_all(&mut self) -> Result<(), DaemonError> {
            let Some(client) = self.client.as_mut() else {
                return Ok(());
            };
            let value = client.call("list", None, None, None, None, json!({}))?;
            self.download_dir = value["download_dir"].as_str().unwrap_or("").to_string();
            let tasks: Vec<StoredTask> =
                serde_json::from_value(value["tasks"].clone()).unwrap_or_default();
            let mut records = HashMap::new();
            let mut order = Vec::new();
            for task in tasks {
                order.push(task.id.clone());
                records.insert(task.id.clone(), task);
            }
            self.records = records;
            self.order = order;
            // Drop ids of tasks that disappeared.
            let known = self.order.clone();
            for (daemon_id, id) in self.ids.clone() {
                if !known.contains(&daemon_id) {
                    self.ids.remove(&daemon_id);
                    self.reverse.remove(&id);
                }
            }
            let plugins = client.plugins()?;
            self.plugins = plugins;
            self.needs_refresh = false;
            self.refreshed = Some(Instant::now());
            self.sample_due();
            // Plugin-list refresh is also the natural time to refresh the
            // update status (the handler rate-limits the network check).
            self.handle(Command::PluginUpdates)
        }

        /// Dashboard counters, refreshed about once a second (cheap SQL + one
        /// filesystem stat).
        fn maybe_stats(&mut self) {
            let due = self
                .stats_sampled
                .map(|at| at.elapsed() >= Duration::from_secs(1))
                .unwrap_or(true);
            if !due {
                return;
            }
            let result = self.client.as_mut().map(Client::stats);
            match result {
                Some(Ok(stats)) => {
                    self.stats = Some(stats);
                    self.stats_sampled = Some(Instant::now());
                }
                Some(Err(_)) => self.disconnect(),
                None => {}
            }
        }

        fn maybe_refresh(&mut self) {
            let due = self
                .refreshed
                .map(|at| at.elapsed() >= Duration::from_secs(5))
                .unwrap_or(true);
            if (self.needs_refresh || due) && self.refresh_all().is_err() {
                self.disconnect();
            }
        }

        fn pump_events(&mut self) {
            let mut events = Vec::new();
            if let Some(subscription) = self.subscription.as_ref() {
                while let Ok(event) = subscription.recv_timeout(Duration::from_millis(0)) {
                    events.push(event);
                }
            }
            for event in events {
                self.apply_event(event);
            }
        }

        fn apply_event(&mut self, event: Value) {
            let Some(kind) = event["event"].as_str() else {
                return;
            };
            // Settings events carry no task id; keep the mirror current.
            if kind == "settings_changed" {
                self.settings = Some(event["settings"].clone());
                return;
            }
            let Some(task_id) = event["task_id"].as_str().map(ToOwned::to_owned) else {
                return;
            };
            match kind {
                "task_added" => {
                    if let Ok(task) = serde_json::from_value::<StoredTask>(event["task"].clone()) {
                        if !self.records.contains_key(&task_id) {
                            self.order.insert(0, task_id.clone());
                        }
                        self.records.insert(task_id, task);
                    }
                }
                "task_state" => {
                    if let Some(state) = event["state"].as_str() {
                        if let Some(record) = self.records.get_mut(&task_id) {
                            if let Ok(state) = TaskState::parse(state) {
                                record.state = state;
                                if state != TaskState::Running {
                                    record.speed_bps = 0;
                                }
                            }
                        }
                    }
                }
                "progress" => {
                    if let Some(record) = self.records.get_mut(&task_id) {
                        if let Some(downloaded) = event["downloaded"].as_u64() {
                            record.downloaded = downloaded;
                        }
                        if let Some(total) = event["total"].as_u64() {
                            record.total = Some(total);
                        }
                        if let Some(speed) = event["speed_bps"].as_u64() {
                            record.speed_bps = speed;
                        }
                    }
                }
                "completed" => {
                    if let Some(record) = self.records.get_mut(&task_id) {
                        record.state = TaskState::Completed;
                        record.speed_bps = 0;
                        record.downloaded = record.total.unwrap_or(record.downloaded);
                        let dir = record.target_dir.clone().or_else(|| {
                            (!self.download_dir.is_empty()).then(|| self.download_dir.clone())
                        });
                        let file = record
                            .filename
                            .clone()
                            .or_else(|| Some(name_from_url(&record.url)));
                        let name = file.clone().unwrap_or_else(|| name_from_url(&record.url));
                        if self.completed.len() < 32 {
                            self.completed.push_back(Finished {
                                done: true,
                                name,
                                dir,
                                file,
                                error: None,
                            });
                        }
                    }
                    self.needs_refresh = true;
                }
                "failed" => {
                    if let Some(record) = self.records.get_mut(&task_id) {
                        let canceled = event["error"]["kind"]
                            .as_str()
                            .is_some_and(|kind| kind.eq_ignore_ascii_case("canceled"));
                        record.state = if canceled {
                            TaskState::Canceled
                        } else {
                            TaskState::Failed
                        };
                        record.speed_bps = 0;
                        record.error_message = event["error"]["message"]
                            .as_str()
                            .filter(|message| !message.is_empty())
                            .map(ToOwned::to_owned)
                            .or_else(|| Some(crate::i18n::tr("下载失败", "Download failed")));
                        // Cancellations are the user's own doing; only real
                        // failures earn a desktop notification.
                        if !canceled && self.completed.len() < 32 {
                            let name = record
                                .filename
                                .clone()
                                .unwrap_or_else(|| name_from_url(&record.url));
                            self.completed.push_back(Finished {
                                done: false,
                                name,
                                dir: None,
                                file: None,
                                error: record.error_message.clone(),
                            });
                        }
                    }
                }
                "retry_scheduled" => {
                    if let Some(record) = self.records.get_mut(&task_id) {
                        let delay = event["delay_secs"].as_u64().unwrap_or(0);
                        record.error_message = Some(crate::i18n::tr(
                            format!("{delay} 秒后自动重试"),
                            format!("Retry in {delay}s"),
                        ));
                    }
                }
                "task_detail" => {
                    if let Some(detail) = event.get("detail") {
                        self.details.insert(task_id, detail.clone());
                    }
                }
                "task_deleted" => self.forget(&task_id),
                _ => {}
            }
        }

        fn forget(&mut self, task_id: &str) {
            self.details.remove(task_id);
            self.records.remove(task_id);
            self.order.retain(|id| id != task_id);
            if let Some(id) = self.ids.remove(task_id) {
                self.reverse.remove(&id);
            }
            self.history.remove(task_id);
        }

        fn sample_due(&mut self) {
            if self.history.len() < self.records.len() {
                for task_id in self.records.keys() {
                    self.history
                        .entry(task_id.clone())
                        .or_insert_with(|| VecDeque::from(vec![0.0; HISTORY_LEN]));
                }
            }
        }

        fn sample(&mut self) {
            let due = self
                .sampled
                .map(|at| at.elapsed() >= Duration::from_secs(1))
                .unwrap_or(true);
            if !due {
                return;
            }
            self.sampled = Some(Instant::now());
            let mut total = 0.0;
            for (task_id, record) in &self.records {
                let running = matches!(record.state, TaskState::Running | TaskState::Queued)
                    && record.speed_bps > 0;
                let speed = if running {
                    record.speed_bps as f64
                } else {
                    0.0
                };
                total += speed;
                let history = self
                    .history
                    .entry(task_id.clone())
                    .or_insert_with(|| VecDeque::from(vec![0.0; HISTORY_LEN]));
                if history.len() == HISTORY_LEN {
                    history.pop_front();
                }
                history.push_back(speed);
            }
            if self.global.len() == HISTORY_LEN {
                self.global.pop_front();
            }
            self.global.push_back(total);
        }

        fn publish(&mut self, shared: &Arc<Mutex<Shared>>) {
            self.sample_due();
            let pairs: Vec<(String, StoredTask)> = self
                .order
                .iter()
                .filter_map(|task_id| {
                    self.records
                        .get(task_id)
                        .map(|record| (task_id.clone(), record.clone()))
                })
                .collect();
            let tasks = pairs
                .iter()
                .map(|(task_id, record)| self.materialise(task_id, record))
                .collect::<Vec<_>>();
            let details = self
                .details
                .iter()
                .filter_map(|(task_id, detail)| {
                    self.ids.get(task_id).map(|id| (*id, detail.clone()))
                })
                .collect();
            let mut guard = shared.lock().unwrap();
            while let Some(entry) = self.completed.pop_front() {
                if guard.completed.len() < 32 {
                    guard.completed.push(entry);
                }
            }
            guard.plugin_updates = self.plugin_updates.clone();
            guard.snapshot = Snapshot {
                tasks,
                history: self.global.clone(),
                connected: self.client.is_some(),
                download_dir: self.download_dir.clone(),
                stats: self.stats.clone(),
                plugins: self.plugins.clone(),
                settings: self.settings.clone(),
                details,
            };
        }

        /// The drawer's single "note" slot must carry both the user's tag
        /// (stored in the task's free-form settings) and the daemon's real
        /// error message, without one masking the other. When both are empty
        /// the caller (`detail.rs`) renders its "—" placeholder.
        fn detail_note(record: &StoredTask) -> String {
            let user_note = record
                .settings
                .get("note")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            let error = record.error_message.as_deref().unwrap_or_default().trim();
            let mut parts = Vec::new();
            if !user_note.is_empty() {
                parts.push(format!("备注：{user_note}"));
            }
            if !error.is_empty() {
                parts.push(format!("错误：{error}"));
            }
            parts.join("\n")
        }

        fn materialise(&mut self, task_id: &str, record: &StoredTask) -> Task {
            let id = match self.ids.get(task_id) {
                Some(id) => *id,
                None => {
                    let id = self.next_id;
                    self.next_id += 1;
                    self.ids.insert(task_id.to_string(), id);
                    self.reverse.insert(id, task_id.to_string());
                    id
                }
            };
            let history = self
                .history
                .entry(task_id.to_string())
                .or_insert_with(|| VecDeque::from(vec![0.0; HISTORY_LEN]))
                .clone();
            let torrent = torrent(&self.plugins, record);
            Task {
                id,
                name: record
                    .filename
                    .clone()
                    .unwrap_or_else(|| name_from_url(&record.url)),
                source: source_of(record, torrent),
                path: record
                    .target_dir
                    .clone()
                    .unwrap_or_else(|| self.download_dir.clone()),
                plugin_id: record.plugin_id.clone(),
                note: Self::detail_note(record),
                total: record.total.unwrap_or(0),
                done: record.downloaded as f64,
                status: status_of(record.state),
                torrent,
                speed: if record.state == TaskState::Running {
                    record.speed_bps as f64
                } else {
                    0.0
                },
                history,
                order: chunk_order(task_id),
                time_ms: record.completed_at.unwrap_or(record.updated_at),
            }
        }
    }

    fn status_of(state: TaskState) -> Status {
        match state {
            TaskState::Running => Status::Downloading,
            TaskState::Queued => Status::Queued,
            TaskState::Paused => Status::Paused,
            TaskState::Completed => Status::Completed,
            TaskState::Failed | TaskState::Canceled => Status::Failed,
        }
    }

    fn name_from_url(url: &str) -> String {
        let without_query = url.split(['?', '#']).next().unwrap_or(url);
        let name = without_query
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(url);
        name.to_string()
    }

    /// Torrent tasks are declared by the plugin (`features: ["torrent"]`) or
    /// recognised from a magnet URL when plugin metadata is not loaded yet.
    fn torrent(plugins: &[PluginInfo], record: &StoredTask) -> bool {
        record.url.starts_with("magnet:")
            || plugins.iter().any(|plugin| {
                plugin.id == record.plugin_id
                    && plugin.features.iter().any(|feature| feature == "torrent")
            })
    }

    fn source_of(record: &StoredTask, torrent: bool) -> String {
        if torrent {
            return "BT · magnet".to_string();
        }
        let authority = record
            .url
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(record.url.as_str())
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("");
        let authority = authority
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(authority);
        let host = if authority.starts_with('[') {
            authority
        } else {
            authority.split(':').next().unwrap_or("")
        };
        if host.is_empty() {
            record.plugin_id.clone()
        } else {
            host.to_string()
        }
    }

    /// Deterministic chunk completion order so the drawer looks alive without
    /// pretending to know the server's real segment schedule.
    fn chunk_order(key: &str) -> [u8; CHUNK_COUNT] {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        for byte in key.bytes() {
            seed ^= byte as u64;
            seed = seed.wrapping_mul(0x1000_0000_01B3);
        }
        let mut ranks: Vec<u8> = (0..CHUNK_COUNT as u8).collect();
        for index in (1..ranks.len()).rev() {
            let pick = (rand_u32(&mut seed) as usize) % (index + 1);
            ranks.swap(index, pick);
        }
        let mut order = [0_u8; CHUNK_COUNT];
        for (rank, chunk) in ranks.iter().enumerate() {
            order[*chunk as usize] = rank as u8;
        }
        order
    }

    fn rand_u32(state: &mut u64) -> u32 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 32) as u32
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::backend::{add_task_settings, split_urls};

        #[test]
        fn chunk_order_is_a_permutation_and_stable() {
            let first = chunk_order("task-1");
            let again = chunk_order("task-1");
            assert_eq!(first, again);
            let mut seen = [false; CHUNK_COUNT];
            for rank in first {
                assert!(!seen[rank as usize], "rank {rank} repeated");
                seen[rank as usize] = true;
            }
            assert_ne!(first, chunk_order("task-2"));
        }

        #[test]
        fn names_and_sources_come_from_the_url() {
            assert_eq!(name_from_url("https://x.test/a/b.iso?token=1"), "b.iso");
            assert_eq!(
                source_of(
                    &StoredTask {
                        id: "t".into(),
                        url: "https://user@host.test:8443/x".into(),
                        plugin_id: "http".into(),
                        filename: None,
                        state: TaskState::Queued,
                        priority: 0,
                        downloaded: 0,
                        total: None,
                        speed_bps: 0,
                        error_kind: None,
                        error_message: None,
                        error_retryable: false,
                        settings: json!({}),
                        plugin_state: None,
                        target_dir: None,
                        retry_attempts: 0,
                        retry_at: None,
                        created_at: 0,
                        updated_at: 0,
                        completed_at: None,
                        files: Vec::new(),
                    },
                    false
                ),
                "host.test"
            );
        }
        #[test]
        fn task_detail_events_are_kept_until_delete() {
            let mut worker = Worker::default();
            worker.apply_event(json!({
                "event": "task_detail",
                "task_id": "task-1",
                "detail": { "seeding": true, "ratio": 1.0, "peers": [] },
            }));
            assert_eq!(worker.details["task-1"]["seeding"], json!(true));
            worker.forget("task-1");
            assert!(!worker.details.contains_key("task-1"));
        }

        #[test]
        fn failed_row_subtitle_is_not_a_checksum_claim() {
            use crate::format::failed_subtitle;
            let (zh, en) = failed_subtitle();
            assert_eq!(zh, "下载失败");
            assert_eq!(en, "Download failed");
            assert_ne!(zh, "校验失败");
            assert_ne!(en, "Checksum failed");
        }

        #[test]
        fn reveal_notice_never_false_claims_success() {
            use std::path::PathBuf;
            let failed = reveal_notice(crate::platform::RevealOutcome::Failed(PathBuf::from(
                "/downloads/movie.mp4",
            )));
            assert!(failed.contains("无法打开"), "unexpected notice: {failed}");
            assert!(
                !failed.contains("已在文件管理器"),
                "false success: {failed}"
            );
            let missing = reveal_notice(crate::platform::RevealOutcome::NoPath);
            assert!(
                !missing.contains("已在文件管理器"),
                "false success: {missing}"
            );
            let ok = reveal_notice(crate::platform::RevealOutcome::Opened(PathBuf::from(
                "/downloads",
            )));
            assert!(ok.contains("已在文件管理器"), "unexpected notice: {ok}");
        }

        #[test]
        fn detail_note_keeps_user_note_and_error() {
            let record = |note: Value, error: Option<&str>| StoredTask {
                id: "t".into(),
                url: "https://host.test/a.bin".into(),
                plugin_id: "http".into(),
                filename: None,
                state: TaskState::Failed,
                priority: 0,
                downloaded: 0,
                total: None,
                speed_bps: 0,
                error_kind: None,
                error_message: error.map(str::to_string),
                error_retryable: false,
                settings: json!({ "note": note }),
                plugin_state: None,
                target_dir: None,
                retry_attempts: 0,
                retry_at: None,
                created_at: 0,
                updated_at: 0,
                completed_at: None,
                files: Vec::new(),
            };

            let both =
                Worker::default().materialise("t", &record(json!("my tag"), Some("404 Not Found")));
            assert!(
                both.note.contains("my tag"),
                "lost user note: {}",
                both.note
            );
            assert!(
                both.note.contains("404 Not Found"),
                "masked real error: {}",
                both.note
            );

            let note_only = Worker::default().materialise("t", &record(json!("my tag"), None));
            assert!(note_only.note.contains("my tag"));
            assert!(!note_only.note.contains("错误"));

            let error_only =
                Worker::default().materialise("t", &record(Value::Null, Some("404 Not Found")));
            assert!(error_only.note.contains("404 Not Found"));
            assert!(!error_only.note.contains("备注"));

            let neither = Worker::default().materialise("t", &record(Value::Null, None));
            assert_eq!(neither.note, "", "empty note must let detail.rs show —");
        }

        #[test]
        fn add_settings_include_note_and_connections() {
            let settings = add_task_settings(512.0, Some(8), "my tag");
            assert_eq!(settings["max_speed_bps"], json!(524288));
            assert_eq!(settings["connections"], json!(8));
            assert_eq!(settings["note"], json!("my tag"));

            // With no speed limit, no override and an empty note the settings
            // stay empty — the original behaviour before this fix.
            let empty = add_task_settings(0.0, None, "");
            assert_eq!(empty, json!({}));
        }

        #[test]
        fn split_urls_handles_pasted_batches() {
            // One URL is the common case and must pass through unchanged.
            assert_eq!(
                split_urls("https://example.com/a.bin"),
                vec!["https://example.com/a.bin"]
            );
            // Whitespace-separated batches and multiple magnets queue in
            // order; newline-separated clipboard content counts too.
            assert_eq!(
                split_urls("https://a/x.bin  magnet:?xt=urn:btih:aa\nftp://b/y"),
                vec!["https://a/x.bin", "magnet:?xt=urn:btih:aa", "ftp://b/y"]
            );
            // Tabs and trailing newlines are separators too; blanks drop out.
            assert_eq!(split_urls("  a\t\t b \n"), vec!["a", "b"]);
            assert!(split_urls("   \n ").is_empty());
        }
    }
}
