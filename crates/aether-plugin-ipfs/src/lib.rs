//! IPFS/IPNS gateway plugin: resolves content to an HTTP gateway and reuses
//! the HTTP download engine.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aether_plugin_http::client::HttpVersion;
use aether_plugin_sdk::task::{shared_progress, SharedProgress, TaskControl};
use aether_plugin_sdk::{
    Budget, Capability, HostCommand, Metadata, Plugin, PluginContext, PluginEvent, ProxyConfig,
    SdkError,
};
use url::Url;

const PLUGIN_ID: &str = "ipfs";
const PLUGIN_VERSION: &str = "0.1.0";
const CAPABILITIES: &[Capability] = &[Capability::Network, Capability::FilesystemTask];

pub struct IpfsPlugin {
    tasks: HashMap<String, TaskRecord>,
}

struct TaskRecord {
    control: Arc<TaskControl>,
    progress: SharedProgress,
    /// Shared with the download worker so a later `SetBudget` can retune the
    /// live throttle instead of being silently dropped.
    budget: Arc<Mutex<Budget>>,
}

fn insert_task_record(
    tasks: &mut HashMap<String, TaskRecord>,
    task_id: String,
    control: Arc<TaskControl>,
    progress: SharedProgress,
    budget: Arc<Mutex<Budget>>,
) {
    tasks.insert(
        task_id,
        TaskRecord {
            control,
            progress,
            budget,
        },
    );
}

/// Replace the budget a running worker reads on every chunk. The worker
/// holds a clone of the same `Arc`, so the new limit takes effect live.
fn update_task_budget(tasks: &HashMap<String, TaskRecord>, task_id: &str, budget: Budget) {
    if let Some(record) = tasks.get(task_id) {
        *record.budget.lock().unwrap() = budget;
    }
}

impl IpfsPlugin {
    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
        }
    }
}

impl Default for IpfsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for IpfsPlugin {
    fn id(&self) -> &str {
        PLUGIN_ID
    }

    fn version(&self) -> &str {
        PLUGIN_VERSION
    }

    fn capabilities(&self) -> &[Capability] {
        CAPABILITIES
    }

    fn on_command(
        &mut self,
        ctx: &mut PluginContext,
        command: HostCommand,
    ) -> Result<(), SdkError> {
        match command {
            HostCommand::Probe {
                request_id,
                input,
                proxy,
            } => {
                let gateway = gateway(&serde_json::Value::Null);
                let (supported, url, filename, reason) = match resolve(&input, &gateway) {
                    Ok(url) => {
                        let effective_init = init_for(ctx, &proxy)?;
                        let client = aether_plugin_http::client::build_client_with_protocol(
                            &effective_init,
                            None,
                            None,
                            HttpVersion::Auto,
                        )
                        .map_err(|error| SdkError::Protocol(error.to_string()))?;
                        let probe = aether_plugin_http::client::probe(&client, &url);
                        (probe.supported, Some(url), probe.filename, probe.reason)
                    }
                    Err(error) => (false, None, None, Some(error)),
                };
                ctx.send(&PluginEvent::ProbeResult {
                    request_id,
                    supported,
                    protocol: supported.then(|| "ipfs".into()),
                    priority: 50,
                    metadata: supported.then(|| Metadata {
                        final_url: url.clone().unwrap_or(input),
                        size: None,
                        etag: None,
                        content_type: None,
                        files: vec![],
                    }),
                    suggested_filename: filename,
                    reason,
                })?;
            }
            HostCommand::Start {
                task,
                paths,
                budget,
                ..
            } => {
                let gateway = gateway(&task.settings);
                let Ok(url) = resolve(&task.url, &gateway) else {
                    ctx.send(&PluginEvent::Failed {
                        task_id: task.task_id.clone(),
                        error: aether_plugin_sdk::PluginError::new(
                            aether_plugin_sdk::ErrorKind::Protocol,
                            "invalid ipfs/ipns URL",
                        ),
                    })?;
                    return Ok(());
                };
                let effective_init = init_for(ctx, &task.proxy)?;
                let client = aether_plugin_http::client::build_client_with_protocol(
                    &effective_init,
                    None,
                    None,
                    HttpVersion::Auto,
                )
                .map_err(|error| SdkError::Protocol(error.to_string()))?;
                let mut task = task;
                task.url = url;
                let task_id = task.task_id.clone();
                let sender = ctx.sender();
                let control = Arc::new(TaskControl::new());
                let progress = shared_progress();
                let thread_control = control.clone();
                let thread_progress = progress.clone();
                let budget = Arc::new(Mutex::new(budget));
                let thread_budget = budget.clone();
                std::thread::spawn(move || {
                    aether_plugin_http::download::run_with_budget(
                        sender,
                        client,
                        None,
                        Arc::new(aether_plugin_http::gate::HostGate::default()),
                        task,
                        paths,
                        thread_budget,
                        thread_control,
                        thread_progress,
                    );
                });
                insert_task_record(&mut self.tasks, task_id, control, progress, budget);
            }
            HostCommand::Pause { task_id } => {
                if let Some(record) = self.tasks.get(&task_id) {
                    record.control.pause();
                }
            }
            HostCommand::Resume { task_id } => {
                if let Some(record) = self.tasks.get(&task_id) {
                    record.control.resume();
                }
            }
            HostCommand::Cancel { task_id } => {
                if let Some(record) = self.tasks.get(&task_id) {
                    record.control.cancel();
                }
            }
            HostCommand::SetBudget { task_id, budget } => {
                update_task_budget(&self.tasks, &task_id, budget)
            }
            HostCommand::Snapshot { task_id, .. } => {
                let Some(record) = self.tasks.get(&task_id) else {
                    return Ok(());
                };
                let snapshot = record.progress.lock().unwrap().clone();
                ctx.send(&PluginEvent::Progress {
                    task_id,
                    seq: snapshot.seq,
                    downloaded: snapshot.downloaded,
                    total: snapshot.total,
                    speed_bps: snapshot.speed_bps,
                    eta_secs: None,
                    connections: snapshot.connections,
                    chunks_done: Some(snapshot.chunks_done),
                    chunks_total: Some(snapshot.chunks_total),
                })?;
            }
            HostCommand::Init { .. } => {
                return Err(SdkError::Protocol(
                    "init must be handled by the SDK runner".into(),
                ));
            }
            // Service/bridge commands target `kind: "service"` plugins
            // (aria2 compatibility); download plugins must not accept them.
            HostCommand::ServiceInit { .. }
            | HostCommand::ServiceAddress { .. }
            | HostCommand::BridgeCall { .. } => {
                return Err(SdkError::Protocol(
                    "service commands are not supported by this plugin".into(),
                ));
            }
            HostCommand::Ping { .. } | HostCommand::Shutdown => {
                return Err(SdkError::Protocol(
                    "ping/shutdown must be handled by the SDK runner".into(),
                ));
            }
        }
        Ok(())
    }

    fn on_shutdown(&mut self, _ctx: &mut PluginContext) -> Result<(), SdkError> {
        for record in self.tasks.values() {
            record.control.cancel();
        }
        Ok(())
    }
}

fn init(ctx: &PluginContext) -> Result<&aether_plugin_sdk::Init, SdkError> {
    ctx.init()
        .ok_or_else(|| SdkError::Protocol("ipfs command before Init".into()))
}

/// Build a download/probe client honoring the Host-resolved per-task / PAC
/// proxy. When the effective proxy differs from the process-level default we
/// clone `Init`, replace its proxy and build from the clone, so the per-task
/// choice actually reaches the HTTP engine.
///
/// Returns an owned `Cow` when the proxy is overridden (so the cloned `Init`
/// lives long enough to build from) and a borrowed one otherwise. `ipfs` does
/// not depend on `reqwest` directly, so the client construction stays at the
/// call sites where the HTTP engine's own return type is in scope.
fn init_for<'a>(
    ctx: &'a PluginContext,
    proxy: &Option<ProxyConfig>,
) -> Result<Cow<'a, aether_plugin_sdk::Init>, SdkError> {
    let init = init(ctx)?;
    let effective = effective_proxy(init.proxy.as_ref(), proxy.as_ref());
    if effective.as_ref() == init.proxy.as_ref() {
        Ok(Cow::Borrowed(init))
    } else {
        let mut overridden = init.clone();
        overridden.proxy = effective;
        Ok(Cow::Owned(overridden))
    }
}

/// Pure proxy-decision helper: the Host-resolved per-task (PAC) proxy always
/// wins, otherwise the process-level `Init.proxy` remains the default. In
/// particular a task-level `Some(Direct)` overrides an Init `Custom` proxy.
///
/// Exposed publicly so `tests/proxy.rs` can verify the override logic without
/// a network service or observable client internals.
pub fn effective_proxy(
    init_proxy: Option<&ProxyConfig>,
    task_proxy: Option<&ProxyConfig>,
) -> Option<ProxyConfig> {
    task_proxy.cloned().or_else(|| init_proxy.cloned())
}

fn gateway(settings: &serde_json::Value) -> String {
    settings
        .get("gateway")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| std::env::var("AETHER_IPFS_GATEWAY").ok())
        .unwrap_or_else(|| "https://ipfs.io".into())
}

pub fn resolve(input: &str, gateway: &str) -> Result<String, String> {
    let url = Url::parse(input).map_err(|error| error.to_string())?;
    let (ns, name) = match url.scheme() {
        "ipfs" => ("ipfs", url.host_str().unwrap_or_default()),
        "ipns" => ("ipns", url.host_str().unwrap_or_default()),
        other => return Err(format!("unsupported IPFS scheme {other}")),
    };
    if name.is_empty() {
        return Err("IPFS URL has no CID/name".into());
    }
    let path = url.path().trim_start_matches('/');
    let base = gateway.trim_end_matches('/');
    if path.is_empty() {
        Ok(format!("{base}/{ns}/{name}"))
    } else {
        Ok(format!("{base}/{ns}/{name}/{path}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_gateway_urls() {
        assert_eq!(
            resolve("ipfs://bafy/file.bin", "https://gateway.example").unwrap(),
            "https://gateway.example/ipfs/bafy/file.bin"
        );
        assert_eq!(
            resolve("ipns://example.com", "https://gateway.example/").unwrap(),
            "https://gateway.example/ipns/example.com"
        );
    }

    // --- budget regression: the daemon-supplied budget must be stored on the
    // task record and shared with the download worker, so a later SetBudget
    // updates the live throttle instead of being silently dropped.

    fn budget(download_bps: u64) -> Budget {
        Budget {
            connections: 1,
            per_host_connections: 1,
            download_bps,
            upload_bps: 0,
        }
    }

    #[test]
    fn start_record_holds_command_budget_not_default() {
        // The old code discarded the command's budget and handed
        // `Budget::default()` (download_bps=0, i.e. unlimited) to the worker.
        let from_daemon = budget(100_000);
        let worker_budget = Arc::new(Mutex::new(from_daemon));
        let mut tasks = HashMap::new();
        insert_task_record(
            &mut tasks,
            "t1".into(),
            Arc::new(TaskControl::new()),
            shared_progress(),
            worker_budget.clone(),
        );

        let record = tasks.get("t1").expect("record stored");
        assert_eq!(*record.budget.lock().unwrap(), from_daemon);
        assert_ne!(*record.budget.lock().unwrap(), Budget::default());
        assert_eq!(record.budget.lock().unwrap().download_bps, 100_000);
        // The worker's clone points at the same shared value.
        assert_eq!(*worker_budget.lock().unwrap(), from_daemon);
    }

    #[test]
    fn set_budget_replaces_shared_value_seen_by_worker() {
        // The old code had an empty `SetBudget` arm, so this shared value
        // never changed. `update_task_budget` writes through the same Arc the
        // worker holds, so the live throttle observes the new limit.
        let worker_budget = Arc::new(Mutex::new(budget(40_000)));
        let mut tasks = HashMap::new();
        insert_task_record(
            &mut tasks,
            "t1".into(),
            Arc::new(TaskControl::new()),
            shared_progress(),
            worker_budget.clone(),
        );

        let updated = budget(250_000);
        update_task_budget(&tasks, "t1", updated);
        assert_eq!(*worker_budget.lock().unwrap(), updated);
        assert_eq!(worker_budget.lock().unwrap().download_bps, 250_000);

        // Unknown task IDs are a no-op and must not alter other tasks.
        update_task_budget(&tasks, "missing", budget(999_999));
        assert_eq!(*worker_budget.lock().unwrap(), updated);
    }
}
