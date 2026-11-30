//! Extractor plugin state machine.

use std::collections::HashMap;
use std::sync::Arc;
use std::thread;

use aether_plugin_sdk::task::{shared_progress, SharedProgress, TaskControl};
use aether_plugin_sdk::{
    Capability, HostCommand, Metadata, Plugin, PluginContext, PluginEvent, SdkError, TaskSpec,
};

use crate::extractor::{self, ChildPid};

use serde_json::Value;

const PLUGIN_ID: &str = "extractor";
const PLUGIN_VERSION: &str = "0.1.0";
const CAPABILITIES: &[Capability] = &[
    Capability::Network,
    Capability::FilesystemTask,
    Capability::ExternalProcess,
];

pub struct ExtractorPlugin {
    tasks: HashMap<String, TaskRecord>,
}

struct TaskRecord {
    control: Arc<TaskControl>,
    progress: SharedProgress,
    /// Shared PID slot for the running yt-dlp child; lets Pause/Resume signal
    /// the actual process rather than only toggling the control flag.
    child_pid: ChildPid,
}

impl ExtractorPlugin {
    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
        }
    }

    fn yt_dlp(&self, task: &TaskSpec) -> String {
        resolve_ytdlp(Some(&task.settings))
    }
}

/// Shared executable resolver for Probe and Start.
///
/// Probe has no settings channel in the protocol, so it passes `None` and
/// still benefits from the env/bundled layers; Start passes task settings.
fn resolve_ytdlp(settings: Option<&Value>) -> String {
    settings
        .and_then(|value| value.get("yt_dlp_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            std::env::var("AETHER_YTDLP")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|path| !path.is_empty())
        })
        .or_else(|| {
            aether_plugin_sdk::tool::bundled("yt-dlp")
                .map(|path| path.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "yt-dlp".into())
}

impl Default for ExtractorPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ExtractorPlugin {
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
                request_id, input, ..
            } => {
                let executable = resolve_ytdlp(None);
                let probe = extractor::probe(&input, &executable);
                ctx.send(&PluginEvent::ProbeResult {
                    request_id,
                    supported: probe.supported,
                    protocol: probe.supported.then(|| "extractor".into()),
                    priority: 40,
                    metadata: probe.supported.then(|| Metadata {
                        final_url: input.clone(),
                        size: probe.size,
                        etag: None,
                        content_type: None,
                        files: vec![],
                    }),
                    suggested_filename: probe.filename,
                    reason: probe.reason,
                })?;
            }
            HostCommand::Start {
                task,
                paths,
                budget,
                ..
            } => {
                let executable = self.yt_dlp(&task);
                let task_id = task.task_id.clone();
                let sender = ctx.sender();
                let control = Arc::new(TaskControl::new());
                let progress = shared_progress();
                let child_pid = ChildPid::new();
                let thread_control = control.clone();
                let thread_progress = progress.clone();
                let thread_child_pid = child_pid.clone();
                thread::spawn(move || {
                    extractor::run_with_child_pid(
                        sender,
                        task,
                        paths,
                        thread_control,
                        thread_progress,
                        executable,
                        thread_child_pid,
                        budget,
                    );
                });
                self.tasks.insert(
                    task_id,
                    TaskRecord {
                        control,
                        progress,
                        child_pid,
                    },
                );
            }
            HostCommand::Pause { task_id } => {
                if let Some(record) = self.tasks.get(&task_id) {
                    record.control.pause();
                    // Freeze the actual process; no-op if it is not running.
                    record.child_pid.stop();
                }
            }
            HostCommand::Resume { task_id } => {
                if let Some(record) = self.tasks.get(&task_id) {
                    record.control.resume();
                    record.child_pid.cont();
                }
            }
            HostCommand::Cancel { task_id } => {
                if let Some(record) = self.tasks.get(&task_id) {
                    record.control.cancel();
                    // Lift SIGSTOP first so the worker's kill+wait cannot hang
                    // on a child that is stopped and never scheduled.
                    record.child_pid.cont();
                }
            }
            // Deliberate no-op: yt-dlp parses `--limit-rate` only at spawn
            // time, so a mid-run rate change cannot be applied without
            // restarting the process (and `--no-part` writes straight to the
            // staging target, making a restart-then-resume unsafe). The Start
            // budget is consumed once when the child is spawned; dynamic
            // SetBudget is explicitly out of scope for this plugin.
            HostCommand::SetBudget { .. } => {}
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
                    connections: 1,
                    chunks_done: None,
                    chunks_total: None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    // The existing contract test sets AETHER_YTDLP without unsetting it; keep
    // env-touching tests in this crate serialized so they cannot race.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn resolve_ytdlp_prefers_setting_then_env_then_default() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var("AETHER_YTDLP");

        assert_eq!(
            resolve_ytdlp(Some(&json!({ "yt_dlp_path": "/custom/ytdlp" }))),
            "/custom/ytdlp"
        );

        std::env::set_var("AETHER_YTDLP", "/env/ytdlp");
        assert_eq!(resolve_ytdlp(Some(&json!({}))), "/env/ytdlp");
        assert_eq!(resolve_ytdlp(None), "/env/ytdlp");

        std::env::remove_var("AETHER_YTDLP");
        assert_eq!(
            resolve_ytdlp(None),
            aether_plugin_sdk::tool::bundled("yt-dlp")
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "yt-dlp".into())
        );
    }

    #[test]
    fn resolve_ytdlp_trims_and_ignores_empty_setting() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var("AETHER_YTDLP", "/env/ytdlp");

        assert_eq!(
            resolve_ytdlp(Some(&json!({ "yt_dlp_path": "  " }))),
            "/env/ytdlp"
        );
        assert_eq!(
            resolve_ytdlp(Some(&json!({ "yt_dlp_path": "  /trimmed/ytdlp  " }))),
            "/trimmed/ytdlp"
        );
        std::env::remove_var("AETHER_YTDLP");
    }
}
