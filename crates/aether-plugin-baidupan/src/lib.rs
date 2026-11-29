//! Baidu Netdisk (official API) download plugin.
//!
//! Input: `baidupan://<fs_id>` (the numeric file id). OAuth `access_token` is
//! supplied via settings/env. The plugin calls `filemetas` with `dlink=1`,
//! then downloads the returned dlink with the required `pan.baidu.com` UA.
//! Shared-link scraping and private APIs are intentionally not implemented.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aether_plugin_http::client;
use aether_plugin_sdk::task::{shared_progress, SharedProgress, TaskControl};
use aether_plugin_sdk::{
    Budget, Capability, HostCommand, Metadata, Plugin, PluginContext, PluginEvent, SdkError,
};
use url::Url;

const PLUGIN_ID: &str = "baidupan";
const PLUGIN_VERSION: &str = "0.1.0";
const CAPABILITIES: &[Capability] = &[Capability::Network, Capability::FilesystemTask];
const DEFAULT_API: &str = "https://pan.baidu.com/rest/2.0/xpan/multimedia";

pub struct BaiduPlugin {
    tasks: HashMap<String, TaskRecord>,
}

struct TaskRecord {
    control: Arc<TaskControl>,
    progress: SharedProgress,
    /// Budget shared with the download worker so a later `SetBudget` can
    /// retune the live throttle instead of being silently dropped.
    budget: Arc<Mutex<Budget>>,
}

/// Store the daemon-supplied budget alongside the task's control/progress so
/// later `SetBudget` commands can reach the worker through the same `Arc`.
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

/// Replace a running task's budget in place. The download thread holds a
/// clone of the same `Arc`, so it observes the new limit on its next read.
fn update_task_budget(tasks: &HashMap<String, TaskRecord>, task_id: &str, budget: Budget) {
    if let Some(record) = tasks.get(task_id) {
        *record.budget.lock().unwrap() = budget;
    }
}

impl BaiduPlugin {
    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
        }
    }
}

impl Default for BaiduPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for BaiduPlugin {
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
                let fs_id = parse_fs_id(&input);
                let token = env_token();
                let (supported, filename, size, reason) = match (fs_id, token) {
                    (Some(fs_id), Some(token)) => {
                        let client = client::build_client(init(ctx)?).map_err(|error| {
                            SdkError::Protocol(redact_secrets(&error.to_string()))
                        })?;
                        let api = std::env::var("BAIDU_API_BASE")
                            .unwrap_or_else(|_| DEFAULT_API.to_string());
                        match resolve(&client, &fs_id, &token, &api) {
                            Ok(info) => (true, Some(info.name), Some(info.size), None),
                            Err(error) => (true, None, None, Some(redact_secrets(&error))),
                        }
                    }
                    (Some(_), None) => (
                        true,
                        None,
                        None,
                        Some("Baidu access_token is required".into()),
                    ),
                    (None, _) => (
                        false,
                        None,
                        None,
                        Some("expected baidupan://<fs_id>".into()),
                    ),
                };
                ctx.send(&PluginEvent::ProbeResult {
                    request_id,
                    supported,
                    protocol: supported.then(|| "baidupan".into()),
                    priority: 55,
                    metadata: supported.then(|| Metadata {
                        final_url: input.clone(),
                        size,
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
                let Some(fs_id) = parse_fs_id(&task.url) else {
                    ctx.send(&PluginEvent::Failed {
                        task_id: task.task_id.clone(),
                        error: aether_plugin_sdk::PluginError::new(
                            aether_plugin_sdk::ErrorKind::Protocol,
                            "invalid baidupan:// link",
                        ),
                    })?;
                    return Ok(());
                };
                let token = task
                    .settings
                    .get("access_token")
                    .and_then(|value| value.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(env_token);
                let Some(token) = token else {
                    ctx.send(&PluginEvent::Failed {
                        task_id: task.task_id.clone(),
                        error: aether_plugin_sdk::PluginError::new(
                            aether_plugin_sdk::ErrorKind::Auth,
                            "Baidu access_token is required",
                        ),
                    })?;
                    return Ok(());
                };
                let api = task
                    .settings
                    .get("api_base")
                    .and_then(|value| value.as_str())
                    .unwrap_or(DEFAULT_API)
                    .to_string();
                let init = init(ctx)?.clone();
                let client = client::build_client(&init)
                    .map_err(|error| SdkError::Protocol(redact_secrets(&error.to_string())))?;
                let resolved = match resolve(&client, &fs_id, &token, &api) {
                    Ok(info) => info,
                    Err(error) => {
                        ctx.send(&PluginEvent::Failed {
                            task_id: task.task_id.clone(),
                            error: aether_plugin_sdk::PluginError::new(
                                aether_plugin_sdk::ErrorKind::Protocol,
                                redact_secrets(&error),
                            ),
                        })?;
                        return Ok(());
                    }
                };
                let download_client =
                    client::build_client_custom(&init, Some("pan.baidu.com"), None)
                        .map_err(|error| SdkError::Protocol(redact_secrets(&error.to_string())))?;
                let mut task = task;
                task.url = with_token(&resolved.dlink, &token);
                task.filename = Some(resolved.name);
                task.expected_size = Some(resolved.size);

                let task_id = task.task_id.clone();
                let sender = ctx.sender();
                let control = Arc::new(TaskControl::new());
                let progress = shared_progress();
                let thread_control = control.clone();
                let thread_progress = progress.clone();
                // Share the daemon-supplied budget with the worker so a later
                // SetBudget updates the live throttle instead of being dropped.
                let budget = Arc::new(Mutex::new(budget));
                let thread_budget = budget.clone();
                std::thread::spawn(move || {
                    aether_plugin_http::download::run_with_budget(
                        sender,
                        download_client,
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
                update_task_budget(&self.tasks, &task_id, budget);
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

struct Resolved {
    dlink: String,
    name: String,
    size: u64,
}

fn resolve(
    client: &reqwest::blocking::Client,
    fs_id: &str,
    token: &str,
    api: &str,
) -> Result<Resolved, String> {
    let mut url = Url::parse(api).map_err(|error| redact_secrets(&error.to_string()))?;
    url.query_pairs_mut()
        .append_pair("method", "filemetas")
        .append_pair("access_token", token)
        .append_pair("fsids", &format!("[{fs_id}]"))
        .append_pair("dlink", "1");
    let response = client
        .get(url)
        .send()
        .map_err(|error| redact_secrets(&error.to_string()))?
        .error_for_status()
        .map_err(|error| redact_secrets(&error.to_string()))?;
    let value: serde_json::Value = response
        .json()
        .map_err(|error| redact_secrets(&error.to_string()))?;
    if value
        .get("errno")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0)
        != 0
    {
        return Err(format!("Baidu API error: {value}"));
    }
    let file = value
        .get("list")
        .and_then(serde_json::Value::as_array)
        .and_then(|list| list.first())
        .ok_or_else(|| "Baidu API returned no file".to_string())?;
    let dlink = file
        .get("dlink")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "Baidu file has no dlink".to_string())?;
    let name = file
        .get("server_filename")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("baidu-file.bin")
        .to_string();
    let size = file
        .get("size")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    Ok(Resolved {
        dlink: dlink.to_string(),
        name,
        size,
    })
}

/// Scrub credential-bearing query values from any text before it is reported
/// to the host (probe reason, failure event, SDK error). reqwest 0.12 appends
/// the full request URL to its `Display` output, so even a plain
/// `error.to_string()` can carry `access_token=SECRET` into logs and UI.
///
/// A value runs from just after `name=` to `&`, whitespace, a quote, a closing
/// bracket/paren, `#` or end of text. Keys must start at a query/word boundary
/// so ordinary prose such as `error code 5` is left untouched.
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

fn parse_fs_id(input: &str) -> Option<String> {
    let value = input.strip_prefix("baidupan://")?;
    (!value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit())).then(|| value.to_string())
}

fn with_token(dlink: &str, token: &str) -> String {
    let separator = if dlink.contains('?') { '&' } else { '?' };
    format!("{dlink}{separator}access_token={token}")
}

fn env_token() -> Option<String> {
    std::env::var("BAIDU_ACCESS_TOKEN").ok()
}

fn init(ctx: &PluginContext) -> Result<&aether_plugin_sdk::Init, SdkError> {
    ctx.init()
        .ok_or_else(|| SdkError::Protocol("baidupan command before Init".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fs_id() {
        assert_eq!(parse_fs_id("baidupan://123456").as_deref(), Some("123456"));
        assert!(parse_fs_id("https://pan.baidu.com/s/abc").is_none());
    }

    #[test]
    fn appends_access_token() {
        assert_eq!(
            with_token("https://d.pcs.baidu.com/file/x?a=1", "T"),
            "https://d.pcs.baidu.com/file/x?a=1&access_token=T"
        );
    }

    #[test]
    fn redacts_access_token_in_query_string() {
        let text = "error sending request for url (https://pan.baidu.com/rest/2.0/xpan/multimedia?method=filemetas&access_token=SECRET123&fsids=%5B123%5D&dlink=1)";
        let clean = redact_secrets(text);
        assert!(!clean.contains("SECRET123"));
        assert!(clean.contains("access_token=REDACTED"));
        assert!(clean.contains("fsids=%5B123%5D&dlink=1"));
    }

    #[test]
    fn redacts_reqwest_style_error() {
        let text = "error sending request for url (https://example.test/api?access_token=SECRET)";
        let clean = redact_secrets(text);
        assert!(!clean.contains("SECRET"));
        assert_eq!(
            clean,
            "error sending request for url (https://example.test/api?access_token=REDACTED)"
        );
    }

    #[test]
    fn redacts_multiple_sensitive_params() {
        let text =
            "https://x.test/cb?access_token=AAA&sign=BBB&nonce=CCC&password=DDD&keep=visible";
        let clean = redact_secrets(text);
        for secret in ["AAA", "BBB", "CCC", "DDD"] {
            assert!(!clean.contains(secret), "leaked {secret} in {clean}");
        }
        assert!(clean.contains("access_token=REDACTED"));
        assert!(clean.contains("sign=REDACTED"));
        assert!(clean.contains("nonce=REDACTED"));
        assert!(clean.contains("password=REDACTED"));
        assert!(clean.contains("keep=visible"));
    }

    #[test]
    fn leaves_text_without_secrets_unchanged() {
        let plain = "Baidu API returned no file";
        assert_eq!(redact_secrets(plain), plain);
        let url = "https://pan.baidu.com/rest/2.0/xpan/multimedia?method=filemetas&fsids=%5B1%5D";
        assert_eq!(redact_secrets(url), url);
        // A non-sensitive name containing a sensitive substring must not be touched.
        assert_eq!(
            redact_secrets("mytoken=value-with-no-boundary"),
            "mytoken=value-with-no-boundary"
        );
        // `code` is not in the sensitive list; normal prose stays intact.
        assert_eq!(redact_secrets("error code=5"), "error code=5");
    }

    // --- budget regression: the daemon-supplied budget must be stored on the
    // task record and shared with the download worker, so a later SetBudget
    // updates the live throttle instead of being silently dropped.

    fn budget(connections: u32, download_bps: u64) -> Budget {
        Budget {
            connections,
            per_host_connections: 2,
            download_bps,
            upload_bps: 0,
        }
    }

    #[test]
    fn start_record_holds_command_budget_not_default() {
        // The old code discarded the command's budget and handed
        // `Budget::default()` (download_bps=0, i.e. unlimited) to the worker.
        let from_daemon = budget(2, 100_000);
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
        let worker_budget = Arc::new(Mutex::new(budget(3, 40_000)));
        let mut tasks = HashMap::new();
        insert_task_record(
            &mut tasks,
            "t1".into(),
            Arc::new(TaskControl::new()),
            shared_progress(),
            worker_budget.clone(),
        );

        let updated = budget(1, 250_000);
        update_task_budget(&tasks, "t1", updated);
        assert_eq!(*worker_budget.lock().unwrap(), updated);
        assert_eq!(worker_budget.lock().unwrap().download_bps, 250_000);

        // Unknown task IDs are a no-op and must not alter other tasks.
        update_task_budget(&tasks, "missing", budget(9, 999_999));
        assert_eq!(*worker_budget.lock().unwrap(), updated);
    }
}
