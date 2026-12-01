use crate::server::*;

pub(crate) struct State {
    pub(crate) manager: PluginManager,
    pub(crate) store: TaskStore,
    pub(crate) download_dir: PathBuf,
    pub(crate) plugins_dir: PathBuf,
    pub(crate) data_dir: PathBuf,
    /// Shared lifecycle for `kind: "service"` plugins (aria2 compatibility).
    pub(crate) services: Arc<crate::service::ServiceSupervisor>,
    /// Loopback `ip:port` of the bound RPC listener, used by the aria2 plugin
    /// to publish `addTorrent`/`addMetalink` blobs. `None` while RPC is off.
    pub(crate) rpc_base: Option<String>,
    /// Latest plugin detail payload per task (BT peers/seeding, HTTP chunks).
    pub(crate) details: HashMap<String, serde_json::Value>,
    /// Last time a task reported progress; drives the stall watchdog.
    pub(crate) last_progress: HashMap<String, Instant>,
    pub(crate) active: HashSet<String>,
    pub(crate) update: Option<Arc<Mutex<serde_json::Value>>>,
    /// Progress of `plugin_update_all` / `install_plugin`, read by `stats`
    /// so the UI can draw a bar instead of waiting for the RPC to return.
    pub(crate) plugin_progress: Arc<Mutex<serde_json::Value>>,
    /// Event subscribers. The channel is bounded: a client that stops reading
    /// must not grow the daemon's heap without limit, so events are dropped
    /// for that subscriber instead (each event is a full snapshot, and the UI
    /// re-lists tasks periodically, so a gap is recoverable).
    pub(crate) subscribers: Vec<mpsc::SyncSender<serde_json::Value>>,
    /// Events dropped because a subscriber's queue was full; logged periodically.
    pub(crate) dropped_events: u64,
    pub(crate) max_concurrent: usize,
    pub(crate) max_speed_bps: Option<u64>,
    pub(crate) retry_max: u32,
    pub(crate) retry_base_secs: u64,
    /// Tasks whose plugin execution thread is alive in this daemon session
    /// (running or paused). A task outside this set must be (re)started from
    /// its stored record instead of receiving an in-process Resume.
    pub(crate) live: HashSet<String>,
    /// Tasks whose cancel command is still being executed by their plugin,
    /// mapped to the instant the latch was armed. A latch outlives the
    /// execution it belongs to (the plugin acks asynchronously), so it is
    /// timestamped and swept on the health tick instead of relying on the
    /// Failed event alone.
    pub(crate) canceling: HashMap<String, Instant>,
    /// Tasks the schedule paused (not the user); resumed when the window
    /// opens again. In-memory on purpose: after a daemon restart they simply
    /// stay paused until the user or the next window acts.
    pub(crate) schedule_paused: HashSet<String>,
    /// Automatic retry schedule per failed task: attempt count and next start.
    pub(crate) retries: HashMap<String, RetrySchedule>,
    /// Persisted daemon settings: proxy, network behaviour (user agent, IP
    /// mode, DNS servers) and the scheduler limits below. The limits are
    /// resolved at startup, so this always reports what is in force.
    pub(crate) settings: Settings,
    pub(crate) settings_path: PathBuf,
    /// PAC evaluator, present only while the proxy setting is `pac`.
    pub(crate) pac: Option<PacResolver>,
    /// Cached desktop proxy detection for `mode: "system"`.
    pub(crate) system_proxy: SystemProxyCache,
    /// PAC resolver for a desktop-configured PAC URL (GNOME/KDE "auto").
    pub(crate) system_pac: Option<(String, PacResolver)>,
    /// RPC token shared with the TCP accept loop: `set_settings` updates it
    /// in place, so a rotation applies to the next connection.
    pub(crate) rpc_secret: Arc<Mutex<Option<String>>>,
    /// Host version for plugin compatibility checks at install time
    /// (mirrors what the manager was built with).
    pub(crate) host_version: String,
    /// Release Ed25519 public key that signs plugin manifests; the trust
    /// root for `install_plugin`. `None` = unsigned installs need the
    /// explicit `AETHER_ALLOW_UNSIGNED_PLUGINS=1` escape hatch.
    pub(crate) plugin_public_key: Option<String>,
    /// Update manifest URL; when set together with the key, the plugin
    /// update channel (`plugin_updates` / `plugin_update_all`) is live.
    pub(crate) update_url: Option<String>,
    /// AppImage path the updater replaces when a release is applied.
    pub(crate) update_appimage: Option<PathBuf>,
    /// Finalize jobs run on their own threads (hashing + moving a large file
    /// must not freeze the RPC loop); results come back through this channel.
    pub(crate) finalize_tx: Sender<FinalizeOutcome>,
    pub(crate) finalize_rx: mpsc::Receiver<FinalizeOutcome>,
    /// Number of finalize jobs still in flight; the idle loop polls faster
    /// while this is non-zero so completion is not delayed by a second.
    pub(crate) finalize_pending: usize,
    /// Terminal transitions the store refused (a full disk makes every write
    /// fail). They are retried on the health tick so the list stops claiming a
    /// dead task is still running once space is available again.
    pub(crate) unpersisted: Vec<UnpersistedFailure>,
    /// Highest progress sequence number seen per task for the *current*
    /// execution. Plugins number their progress frames monotonically; a frame
    /// below the high-water mark is a straggler from an execution that already
    /// ended (or resumed) and must not move `downloaded` backwards.
    pub(crate) progress_seq: HashMap<String, u64>,
    /// Throttle map for late-event warnings: key -> last logged instant.
    /// A misbehaving plugin must not turn into an unbounded log flood.
    pub(crate) late_events: HashMap<String, Instant>,
    /// Late events suppressed by that throttle since startup, for diagnostics.
    pub(crate) late_suppressed: u64,
    /// The single-instance lock file, held for the whole process lifetime so a
    /// second daemon over the same socket (or download root on Windows) cannot
    /// race this one's store. Released when run() returns.
    pub(crate) _lock: std::fs::File,
}

impl State {
    /// Assemble everything the event loop needs: the single-instance lock, the
    /// plugin registry and manager, the task store, the persisted settings and
    /// the recovered task bookkeeping.
    ///
    /// Deliberately binds no socket, starts no RPC listener and spawns no
    /// thread: run() adds those, and tests drive event_loop() with a hand-fed
    /// command channel instead of a real transport.
    pub(crate) fn bootstrap(config: &DaemonConfig) -> Result<Self, DaemonError> {
        let data_dir = config.download_dir.join(".aether");
        fs::create_dir_all(&data_dir)?;
        // The endpoint is a socket file on Unix (its parent must exist) and a
        // pipe name on Windows (no filesystem presence at all).
        #[cfg(unix)]
        fs::create_dir_all(config.socket.parent().unwrap_or(Path::new(".")))?;

        // Single-instance guard. Unix keys it off the socket path; a Windows
        // pipe name has no directory, so the lock lives in the data dir and
        // only serializes daemons that share a download root (the pipe name
        // itself is per user, so a second daemon on the same user still gets
        // rejected by the connect probe below).
        #[cfg(unix)]
        let lock_path = config.socket.with_extension("lock");
        #[cfg(windows)]
        let lock_path = data_dir.join("daemon.lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        lock.try_lock_exclusive()
            .map_err(|_| DaemonError::AlreadyRunning)?;

        #[cfg(unix)]
        {
            if config.socket.exists() {
                if Conn::connect(&config.socket).is_ok() {
                    return Err(DaemonError::AlreadyRunning);
                }
                let _ = fs::remove_file(&config.socket);
            }
        }
        // A live pipe refuses a second FILE_FLAG_FIRST_PIPE_INSTANCE at bind
        // time, so the same probe is inherent on Windows.
        #[cfg(windows)]
        if Conn::connect(&config.socket).is_ok() {
            return Err(DaemonError::AlreadyRunning);
        }

        let registry = PluginRegistry::discover(std::slice::from_ref(&config.plugins_dir))?;
        let mut manager = PluginManager::new(registry, &data_dir, config.host_version.clone());
        let store = TaskStore::open(data_dir.join("aether.db"))?;
        // Plugins the user switched off last time stay off.
        for plugin_id in store.disabled_plugins()? {
            let _ = manager.registry_mut().set_enabled(&plugin_id, false);
        }

        // Persisted settings, with AETHER_PROXY winning over the file so ops
        // and tests can override a user's choice for one run.
        let settings_path = Settings::path(&config.download_dir);
        let mut settings = Settings::load(&settings_path);
        // RPC is useful out of the box (CLI, second device): seed a loopback
        // address and a token on first boot, then persist so the UI and the
        // CLI read the same values. Explicit empty strings are preserved —
        // except for the listener/token pair, which must never be
        // unauthenticated.
        let seeded = settings.seed_rpc_defaults();
        let repaired = settings.ensure_rpc_auth();
        if seeded || repaired {
            settings.save(&settings_path)?;
        }
        if let Some(pac) = &config.pac_url {
            settings.proxy = Some(ProxySetting::Pac {
                url: Some(pac.clone()),
                script: None,
            });
        } else if let Some(spec) = &config.proxy {
            settings.proxy = Some(ProxySetting::parse_spec(spec).map_err(DaemonError::Protocol)?);
        }
        // Scheduler limits: the file wins, AETHER_MAX_* fills what it leaves
        // out, and the resolved values are written back so get_settings
        // reports the truth instead of null.
        let limits = settings.resolve_limits(Limits {
            max_concurrent: config.max_concurrent,
            max_speed_bps: config.max_speed_bps,
            retry_max: config.retry_max,
        });
        manager.set_proxy(init_proxy(settings.proxy.as_ref()));
        manager.set_network(settings.network());
        manager.set_allow_external_process(settings.plugin_external_process.unwrap_or(true));

        // The updater loop itself starts in run(); the status cell it writes
        // to is part of the state from the beginning so update_status never
        // reports "disabled" once the loop is live.
        let update = match (&config.update_url, &config.update_public_key) {
            (Some(_), Some(_)) => Some(Arc::new(Mutex::new(serde_json::json!({
                "status": "idle",
                "latest": null,
                "artifact": null,
                "error": null,
            })))),
            _ => None,
        };

        // Captured before settings moves into State; the accept loop shares
        // this handle so a rotation via set_settings applies live.
        let rpc_secret = Arc::new(Mutex::new(
            settings
                .rpc_secret
                .clone()
                .filter(|secret| !secret.trim().is_empty()),
        ));
        let (finalize_tx, finalize_rx) = mpsc::channel();
        let mut state = State {
            manager,
            store,
            download_dir: config.download_dir.clone(),
            plugins_dir: config.plugins_dir.clone(),
            data_dir: data_dir.clone(),
            services: ServiceSupervisor::new(
                config.socket.clone(),
                data_dir.clone(),
                config.host_version.clone(),
            ),
            rpc_base: None,
            details: HashMap::new(),
            last_progress: HashMap::new(),
            active: HashSet::new(),
            update,
            plugin_progress: Arc::new(Mutex::new(json!({"running": false}))),
            subscribers: Vec::new(),
            dropped_events: 0,
            max_concurrent: limits.max_concurrent,
            max_speed_bps: limits.max_speed_bps,
            retry_max: limits.retry_max,
            retry_base_secs: config.retry_base_secs,
            live: HashSet::new(),
            canceling: HashMap::new(),
            progress_seq: HashMap::new(),
            late_events: HashMap::new(),
            late_suppressed: 0,
            schedule_paused: HashSet::new(),
            retries: HashMap::new(),
            pac: settings.proxy.as_ref().and_then(ProxySetting::resolver),
            settings,
            settings_path,
            system_proxy: SystemProxyCache::default(),
            system_pac: None,
            rpc_secret,
            host_version: config.host_version.clone(),
            plugin_public_key: config.update_public_key.clone(),
            update_url: config.update_url.clone(),
            update_appimage: config.update_appimage.clone(),
            finalize_tx,
            finalize_rx,
            finalize_pending: 0,
            unpersisted: Vec::new(),
            _lock: lock,
        };

        recover_tasks(&mut state);
        restore_retries(&mut state);
        cleanup_stale_staging(&state);
        Ok(state)
    }

    /// True while a cancel request is still unacknowledged by the plugin.
    pub(crate) fn cancel_armed(&self, task_id: &str) -> bool {
        self.canceling.contains_key(task_id)
    }

    /// Remember that a Cancel was actually written to the plugin.
    ///
    /// Arming is conditional on the send: a queued task never receives a
    /// Cancel, and a latch with no corresponding command can never be cleared
    /// by the plugin's own ack (there is none), which is exactly how a
    /// canceled-while-queued task used to poison `resume` for the rest of the
    /// session.
    pub(crate) fn arm_cancel(&mut self, task_id: &str) {
        self.canceling.insert(task_id.to_string(), Instant::now());
    }

    /// Clear the latch and report how long it had been armed. Every plugin
    /// ack calls this before any existence check: an ack is an unconditional
    /// fact about the *plugin*, and the task may legitimately be outside
    /// `active`/`live` by the time it arrives.
    pub(crate) fn disarm_cancel(&mut self, task_id: &str) -> Option<Instant> {
        self.canceling.remove(task_id)
    }

    /// Drop latches older than `ttl` and return them in arm order.
    ///
    /// Covers the two remaining leak paths: the plugin died between the send
    /// and its ack, or the manager silently respawned it (`ensure_process`)
    /// and the new process knows nothing about the cancel.
    pub(crate) fn sweep_cancel_latches(&mut self, ttl: Duration) -> Vec<String> {
        let now = Instant::now();
        let mut stale: Vec<(String, Instant)> = self
            .canceling
            .iter()
            .filter(|(_, armed)| now.duration_since(**armed) >= ttl)
            .map(|(id, armed)| (id.clone(), *armed))
            .collect();
        stale.sort_by_key(|(_, armed)| *armed);
        for (id, _) in &stale {
            self.canceling.remove(id);
        }
        stale.into_iter().map(|(id, _)| id).collect()
    }
    /// Record a progress sequence number and report the previous high-water
    /// mark, so the caller can drop a straggler frame.
    pub(crate) fn note_progress_seq(&mut self, task_id: &str, seq: u64) -> Option<u64> {
        match self.progress_seq.get(task_id) {
            Some(previous) if *previous > seq => Some(*previous),
            _ => {
                self.progress_seq.insert(task_id.to_string(), seq);
                None
            }
        }
    }

    /// Forget the progress high-water mark: a new execution numbers its frames
    /// from zero again, so keeping the old mark would drop every frame of it.
    pub(crate) fn clear_progress_seq(&mut self, task_id: &str) {
        self.progress_seq.remove(task_id);
    }

    /// Should a late-event warning be logged now? Also reports how many
    /// warnings for this key were folded into it by the throttle.
    pub(crate) fn late_event_allowed(&mut self, key: &str, window: Duration) -> (bool, u64) {
        let now = Instant::now();
        match self.late_events.get(key) {
            Some(last) if now.duration_since(*last) < window => {
                self.late_suppressed += 1;
                (false, 0)
            }
            _ => {
                self.late_events.insert(key.to_string(), now);
                let suppressed = std::mem::take(&mut self.late_suppressed);
                (true, suppressed)
            }
        }
    }
}
/// A failure the store could not record; replayed by `flush_unpersisted`.
#[derive(Clone)]
pub(crate) struct UnpersistedFailure {
    pub(crate) task_id: String,
    pub(crate) kind: String,
    pub(crate) message: String,
    pub(crate) retryable: bool,
}

/// Result of a background finalize pass, applied on the daemon's main loop.
pub(crate) struct FinalizeOutcome {
    pub(crate) task_id: String,
    pub(crate) files: Vec<FileInfo>,
    pub(crate) staging_root: PathBuf,
    pub(crate) result: Result<Vec<PathBuf>, String>,
}

/// Detection shells out, so it is sampled once a minute instead of per task.
#[derive(Default)]
pub(crate) struct SystemProxyCache {
    pub(crate) checked: Option<Instant>,
    pub(crate) value: Option<SystemProxy>,
}

impl SystemProxyCache {
    pub(crate) fn lookup(&mut self) -> Option<&SystemProxy> {
        let stale = self
            .checked
            .map(|at| at.elapsed() >= SYSTEM_PROXY_TTL)
            .unwrap_or(true);
        if stale {
            self.value = system_proxy::detect();
            self.checked = Some(Instant::now());
        }
        self.value.as_ref()
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RetrySchedule {
    pub(crate) next: Instant,
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
