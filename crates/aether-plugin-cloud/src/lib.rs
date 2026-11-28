//! Cloud-drive plugins with public share-link and private-file support.
//!
//! GDrive / OneDrive / Dropbox resolve public share links to direct HTTP
//! downloads and reuse the HTTP engine. Private files (`gdrive://`,
//! `onedrive://`, `dropbox://` or an authenticated Drive file link) use the
//! official APIs when OAuth credentials are supplied through the task
//! settings; without credentials they keep the existing share-link behaviour.
//! Baidu Pan / Aliyun Drive require separate official API applications and are
//! deliberately not implemented as shared-link scrapers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aether_plugin_sdk::task::{shared_progress, SharedProgress, TaskControl};
use aether_plugin_sdk::{
    Budget, Capability, ErrorKind, HostCommand, Metadata, Plugin, PluginContext, PluginError,
    PluginEvent, ProxyConfig, SdkError, TaskSpec,
};
use base64::Engine;
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use serde_json::Value;
use url::Url;

mod oauth;
#[cfg(test)]
mod testserver;

const CAPABILITIES: &[Capability] = &[Capability::Network, Capability::FilesystemTask];

/// Shown when a private resource is used without any OAuth credentials.
const PRIVATE_NEEDS_TOKEN: &str = "private file needs an access token";

/// Conservative lifetime for a token whose provider supplied no `expires_in`.
///
/// A user-supplied static `access_token` has no declared lifetime.  The old
/// `is_none_or` check read that as "valid forever", so a revoked or rotated
/// token kept authenticating probes for the whole process.  Five minutes is
/// long enough to cover the short burst of `Start` + `Probe` activity after a
/// task is configured, but bounds the misuse window after revocation to a few
/// minutes.  It applies **only** when `expires_in` is absent; refresh grants
/// keep their provider-declared lifetime (minus a safety margin) and are never
/// shortened by this constant.  Static tokens are additionally kept out of the
/// process-wide cache entirely (see `cache_token`), so this TTL is a
/// defence-in-depth bound, not the primary fix.
const STATIC_TOKEN_TTL: Duration = Duration::from_secs(5 * 60);

/// Provider API roots. Tests pass their own values through [`Endpoints`].
pub const GDRIVE_API_BASE: &str = "https://www.googleapis.com";
pub const ONEDRIVE_GRAPH_BASE: &str = "https://graph.microsoft.com";
pub const DROPBOX_API_BASE: &str = "https://api.dropboxapi.com";

const GDRIVE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const ONEDRIVE_TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const DROPBOX_TOKEN_URL: &str = "https://api.dropboxapi.com/oauth2/token";

#[derive(Debug, Clone, Copy)]
pub enum Provider {
    GDrive,
    OneDrive,
    Dropbox,
}

impl Provider {
    fn id(self) -> &'static str {
        match self {
            Self::GDrive => "gdrive",
            Self::OneDrive => "onedrive",
            Self::Dropbox => "dropbox",
        }
    }

    fn token_url(self) -> &'static str {
        match self {
            Self::GDrive => GDRIVE_TOKEN_URL,
            Self::OneDrive => ONEDRIVE_TOKEN_URL,
            Self::Dropbox => DROPBOX_TOKEN_URL,
        }
    }
}

/// Provider API roots, injectable so tests can point at a local mock server.
#[derive(Debug, Clone, Copy)]
struct Endpoints<'a> {
    gdrive_api: &'a str,
    onedrive_graph: &'a str,
    dropbox_api: &'a str,
}

const DEFAULT_ENDPOINTS: Endpoints<'static> = Endpoints {
    gdrive_api: GDRIVE_API_BASE,
    onedrive_graph: ONEDRIVE_GRAPH_BASE,
    dropbox_api: DROPBOX_API_BASE,
};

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

pub struct CloudPlugin {
    provider: Provider,
    tasks: HashMap<String, TaskRecord>,
    /// Last refresh-derived token obtained by a task. `Probe` carries no
    /// settings, so this is the only way a later probe can authenticate a
    /// private URL. Static user-supplied tokens are intentionally excluded
    /// (see [`cache_token`]) to avoid cross-account credential reuse.
    token: Arc<Mutex<Option<CachedToken>>>,
}

struct TaskRecord {
    control: Arc<TaskControl>,
    progress: SharedProgress,
    /// Shared with the download thread so `SetBudget` updates the live
    /// throttle without restarting the task (same pattern as the HTTP plugin).
    budget: Arc<Mutex<Budget>>,
}

#[derive(Debug, Clone)]
struct CachedToken {
    token: String,
    expires_at: Option<Instant>,
}

impl CachedToken {
    /// Build a cache entry from a resolved token.
    ///
    /// A provider-declared `expires_in` is honoured (minus a short safety
    /// margin).  A token with no declared expiry is *not* treated as
    /// everlasting: it receives the conservative [`STATIC_TOKEN_TTL`] so that
    /// even if such a token ever reaches the cache it cannot be reused
    /// indefinitely after revocation or rotation.
    fn new(token: &oauth::AccessToken) -> Self {
        let expires_at = match token.expires_in {
            Some(seconds) => {
                Instant::now() + Duration::from_secs(seconds.saturating_sub(60).max(1))
            }
            None => Instant::now() + STATIC_TOKEN_TTL,
        };
        Self {
            token: token.token.clone(),
            expires_at: Some(expires_at),
        }
    }

    /// A cache entry is usable only while it carries a *future* deadline.
    /// `None` is explicitly invalid: absence of an expiry must never mean
    /// "valid forever" (the old `is_none_or` behaviour did exactly that).
    fn is_valid(&self) -> bool {
        match self.expires_at {
            Some(expires_at) => expires_at > Instant::now(),
            None => false,
        }
    }
}

impl CloudPlugin {
    pub fn new(provider: Provider) -> Self {
        Self {
            provider,
            tasks: HashMap::new(),
            token: Arc::new(Mutex::new(None)),
        }
    }

    fn cached_token(&self) -> Option<String> {
        let guard = self.token.lock().unwrap();
        guard
            .as_ref()
            .filter(|cached| cached.is_valid())
            .map(|cached| cached.token.clone())
    }

    /// Build the client used by every cloud network request (probe, OAuth
    /// refresh, provider APIs, Dropbox temp links, download).
    ///
    /// A Host-resolved per-task / PAC proxy wins over the process-level
    /// `Init.proxy`, mirroring `aether_plugin_http::plugin::HttpPlugin::client_with`:
    /// when the effective proxy differs from the process default we clone
    /// `Init`, replace its proxy and build from the clone. `init()` is a pure
    /// accessor on `PluginContext`, so reading it here and in the caller is
    /// safe and has no side effects.
    fn client_for(
        &self,
        ctx: &PluginContext,
        proxy: &Option<ProxyConfig>,
    ) -> Result<Client, SdkError> {
        let init = init(ctx)?;
        let effective = effective_proxy(init.proxy.as_ref(), proxy.as_ref());
        let build = if effective.as_ref() == init.proxy.as_ref() {
            aether_plugin_http::client::build_client(init)
        } else {
            let mut overridden = init.clone();
            overridden.proxy = effective;
            aether_plugin_http::client::build_client(&overridden)
        };
        build.map_err(|error| SdkError::Protocol(error.to_string()))
    }
}

/// Pure proxy-decision helper: the Host-resolved per-task (PAC) proxy wins,
/// otherwise the process-level `Init.proxy` remains the default.
///
/// Exposed publicly so `tests/proxy.rs` can verify the override logic without
/// a network service or observable client internals.
pub fn effective_proxy(
    init_proxy: Option<&ProxyConfig>,
    task_proxy: Option<&ProxyConfig>,
) -> Option<ProxyConfig> {
    task_proxy.cloned().or_else(|| init_proxy.cloned())
}

impl Plugin for CloudPlugin {
    fn id(&self) -> &str {
        self.provider.id()
    }

    fn version(&self) -> &str {
        "0.1.0"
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
                let outcome = self.probe(ctx, &input, &proxy)?;
                ctx.send(&PluginEvent::ProbeResult {
                    request_id,
                    supported: outcome.supported,
                    protocol: outcome.supported.then(|| self.provider.id().to_string()),
                    priority: 45,
                    metadata: outcome.metadata(),
                    suggested_filename: outcome.filename,
                    reason: outcome.reason,
                })?;
            }
            HostCommand::Start {
                task,
                paths,
                budget,
                ..
            } => {
                let target = match classify(self.provider, &task.url) {
                    Ok(target) => target,
                    Err(_) => {
                        ctx.send(&PluginEvent::Failed {
                            task_id: task.task_id.clone(),
                            error: PluginError::new(
                                ErrorKind::Protocol,
                                "unsupported cloud share link",
                            ),
                        })?;
                        return Ok(());
                    }
                };
                let client = self.client_for(ctx, &task.proxy)?;
                let record_id = task.task_id.clone();
                let thread_task_id = task.task_id.clone();
                let sender = ctx.sender();
                let control = Arc::new(TaskControl::new());
                let progress = shared_progress();
                let thread_control = control.clone();
                let thread_progress = progress.clone();
                // Share the daemon-supplied budget with the worker so a
                // `SetBudget` command changes the throttle while it runs.
                // `run_with_budget` re-reads `download_bps` from this mutex on
                // every read chunk instead of freezing it at start time.
                let budget = Arc::new(Mutex::new(budget));
                let thread_budget = budget.clone();
                let provider = self.provider;
                let cache = self.token.clone();
                std::thread::spawn(move || {
                    let prepared =
                        match prepare_task(&client, provider, target, task, DEFAULT_ENDPOINTS) {
                            Ok(prepared) => prepared,
                            Err(error) => {
                                let _ = sender.send(&PluginEvent::Failed {
                                    task_id: thread_task_id,
                                    error: plugin_error_for(
                                        error.kind,
                                        &error.message,
                                        error.http_status,
                                    ),
                                });
                                return;
                            }
                        };
                    if let Some(token) = prepared.token.as_ref() {
                        cache_token(&cache, token);
                    }
                    aether_plugin_http::download::run_with_budget(
                        sender,
                        client,
                        None,
                        Arc::new(aether_plugin_http::gate::HostGate::default()),
                        prepared.task,
                        paths,
                        thread_budget,
                        thread_control,
                        thread_progress,
                    );
                });
                insert_task_record(&mut self.tasks, record_id, control, progress, budget);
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

/// Everything the `Probe` command learns about a candidate URL.
///
/// The old representation was a 4-tuple that silently threw away the size,
/// ETag and content type returned by `probe_with`, so the daemon's disk-space
/// pre-check never fired for cloud tasks. Keeping the fields together here
/// makes that loss impossible by construction.
#[derive(Debug, Clone)]
struct ProbeOutcome {
    supported: bool,
    filename: Option<String>,
    reason: Option<String>,
    size: Option<u64>,
    etag: Option<String>,
    content_type: Option<String>,
    final_url: String,
}

impl ProbeOutcome {
    /// An unsupported URL carries no metadata (the SDK/Host convention).
    fn unsupported(reason: impl Into<String>) -> Self {
        Self {
            supported: false,
            filename: None,
            reason: Some(reason.into()),
            size: None,
            etag: None,
            content_type: None,
            final_url: String::new(),
        }
    }

    /// A URL we still consider addable, but for which no network probe ran
    /// (private file without token, bearer-header or resolve error).
    /// `final_url` is the URL we already have, not a redirection result.
    fn without_probe(final_url: impl Into<String>, reason: Option<String>) -> Self {
        Self {
            supported: true,
            filename: None,
            reason,
            size: None,
            etag: None,
            content_type: None,
            final_url: final_url.into(),
        }
    }

    /// Build the SDK `Metadata` only for supported URLs; preserve the
    /// `supported == false => metadata == None` contract expected by the Host.
    fn metadata(&self) -> Option<Metadata> {
        self.supported.then(|| Metadata {
            final_url: self.final_url.clone(),
            size: self.size,
            etag: self.etag.clone(),
            content_type: self.content_type.clone(),
            files: vec![],
        })
    }
}

/// Copy the fields of an HTTP probe result that interest the daemon/UI.
///
/// Kept as a small pure helper so the network-free mapping is directly
/// testable, and wired into [`direct_probe`] below.
fn metadata_from_probe(probe: &aether_plugin_http::client::ProbeInfo) -> ProbeOutcome {
    ProbeOutcome {
        supported: probe.supported,
        filename: probe.filename.clone(),
        reason: probe.reason.clone(),
        size: probe.size,
        etag: probe.etag.clone(),
        content_type: probe.content_type.clone(),
        // The redirect-resolved address, never the URL we requested.
        final_url: probe.final_url.clone(),
    }
}

impl CloudPlugin {
    fn probe(
        &self,
        ctx: &PluginContext,
        input: &str,
        proxy: &Option<ProxyConfig>,
    ) -> Result<ProbeOutcome, SdkError> {
        let target = match classify(self.provider, input) {
            Ok(target) => target,
            Err(error) => return Ok(ProbeOutcome::unsupported(error)),
        };

        if let Target::Public(url) = target {
            let client = self.client_for(ctx, proxy)?;
            return Ok(direct_probe(&client, &url, &HeaderMap::new()));
        }

        let Some(token) = self.cached_token() else {
            if let Target::GDriveFile(id) = &target {
                let client = self.client_for(ctx, proxy)?;
                return Ok(direct_probe(&client, &gdrive_uc_url(id), &HeaderMap::new()));
            }
            return Ok(ProbeOutcome::without_probe(
                input,
                Some(PRIVATE_NEEDS_TOKEN.to_string()),
            ));
        };

        let client = self.client_for(ctx, proxy)?;
        match resolve_private(&client, &target, &token, DEFAULT_ENDPOINTS) {
            Ok(resolved) => {
                let headers = if resolved.bearer {
                    match bearer_headers(&token) {
                        Ok(headers) => headers,
                        Err(error) => return Ok(ProbeOutcome::without_probe(input, Some(error))),
                    }
                } else {
                    HeaderMap::new()
                };
                Ok(direct_probe(&client, &resolved.url, &headers))
            }
            // A stale or revoked token must not make the URL look unsupported.
            Err(error) => Ok(ProbeOutcome::without_probe(input, Some(error))),
        }
    }
}

fn init(ctx: &PluginContext) -> Result<&aether_plugin_sdk::Init, SdkError> {
    ctx.init()
        .ok_or_else(|| SdkError::Protocol("cloud command before Init".into()))
}

fn direct_probe(client: &Client, url: &str, headers: &HeaderMap) -> ProbeOutcome {
    let probe = aether_plugin_http::client::probe_with(client, url, headers);
    metadata_from_probe(&probe)
}

/// What the user gave us before any network access.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// A public share link already rewritten to a direct HTTP URL.
    Public(String),
    /// Google Drive file id: API with a token, `uc?export=download` without.
    GDriveFile(String),
    /// OneDrive drive item id (Graph API only).
    OneDriveItem(String),
    /// Dropbox path (Dropbox API only).
    DropboxPath(String),
}

fn classify(provider: Provider, input: &str) -> Result<Target, String> {
    match provider {
        Provider::GDrive => {
            if let Some(raw) = protocol_arg(input, "gdrive://") {
                let id = raw.trim_matches('/');
                if id.is_empty() || id.contains('/') {
                    return Err("gdrive:// needs a single file id".into());
                }
                return Ok(Target::GDriveFile(id.to_string()));
            }
            let url = Url::parse(input).map_err(|error| error.to_string())?;
            if !url
                .host_str()
                .is_some_and(|host| host.contains("drive.google.com"))
            {
                return Err("not a Google Drive link".into());
            }
            gdrive_file_id(&url)
                .map(Target::GDriveFile)
                .ok_or_else(|| "Google Drive link has no file id".to_string())
        }
        Provider::OneDrive => {
            if let Some(raw) = protocol_arg(input, "onedrive://") {
                let id = raw.trim_matches('/');
                if id.is_empty() || id.contains('/') {
                    return Err("onedrive:// needs a single item id".into());
                }
                return Ok(Target::OneDriveItem(id.to_string()));
            }
            resolve_onedrive(input).map(Target::Public)
        }
        Provider::Dropbox => {
            if let Some(raw) = protocol_arg(input, "dropbox://") {
                let trimmed = raw.trim_matches('/');
                if trimmed.is_empty() {
                    return Err("dropbox:// needs a file path".into());
                }
                return Ok(Target::DropboxPath(format!("/{trimmed}")));
            }
            resolve_dropbox(input).map(Target::Public)
        }
    }
}

fn protocol_arg<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let trimmed = input.trim();
    if trimmed.len() < prefix.len() {
        return None;
    }
    if !trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    Some(&trimmed[prefix.len()..])
}

/// Public share-link resolution, unchanged from the shared-link-only plugin.
pub fn resolve(provider: Provider, input: &str) -> Result<String, String> {
    match provider {
        Provider::GDrive => resolve_gdrive(input),
        Provider::OneDrive => resolve_onedrive(input),
        Provider::Dropbox => resolve_dropbox(input),
    }
}

fn resolve_gdrive(input: &str) -> Result<String, String> {
    let url = Url::parse(input).map_err(|error| error.to_string())?;
    if !url
        .host_str()
        .is_some_and(|host| host.contains("drive.google.com"))
    {
        return Err("not a Google Drive link".into());
    }
    let id = gdrive_file_id(&url).ok_or_else(|| "Google Drive link has no file id".to_string())?;
    Ok(gdrive_uc_url(&id))
}

fn gdrive_file_id(url: &Url) -> Option<String> {
    url.path_segments()
        .and_then(|segments| {
            let segments = segments.collect::<Vec<_>>();
            segments
                .iter()
                .position(|part| *part == "d")
                .and_then(|index| segments.get(index + 1))
                .map(|value| (*value).to_string())
        })
        .or_else(|| {
            url.query_pairs()
                .find(|(key, _)| key == "id")
                .map(|(_, value)| value.into_owned())
        })
}

fn gdrive_uc_url(id: &str) -> String {
    format!(
        "https://drive.google.com/uc?export=download&id={}",
        encode_segment(id)
    )
}

fn resolve_onedrive(input: &str) -> Result<String, String> {
    let url = Url::parse(input).map_err(|error| error.to_string())?;
    if !matches!(url.host_str(), Some("1drv.ms") | Some("onedrive.live.com")) {
        return Err("not a OneDrive share link".into());
    }
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(url.as_str());
    Ok(format!(
        "https://api.onedrive.com/v1.0/shares/u!{encoded}/root/content"
    ))
}

fn resolve_dropbox(input: &str) -> Result<String, String> {
    let mut url = Url::parse(input).map_err(|error| error.to_string())?;
    if !url
        .host_str()
        .is_some_and(|host| host.contains("dropbox.com"))
    {
        return Err("not a Dropbox share link".into());
    }
    url.set_host(Some("dl.dropboxusercontent.com"))
        .map_err(|_| "cannot rewrite Dropbox host".to_string())?;
    let mut pairs = url.query_pairs_mut();
    pairs.clear();
    pairs.append_pair("dl", "1");
    drop(pairs);
    Ok(url.to_string())
}

/// Google Drive media endpoint (`alt=media`).
fn gdrive_media_url(base: &str, id: &str) -> String {
    format!(
        "{}/drive/v3/files/{}?alt=media",
        base.trim_end_matches('/'),
        encode_segment(id)
    )
}

/// OneDrive/Graph item content endpoint.
fn onedrive_content_url(base: &str, id: &str) -> String {
    format!(
        "{}/v1.0/me/drive/items/{}:/content",
        base.trim_end_matches('/'),
        encode_segment(id)
    )
}

/// Ask Dropbox for a short-lived direct link to `path`.
fn dropbox_temporary_link(
    client: &Client,
    base: &str,
    token: &str,
    path: &str,
) -> Result<String, String> {
    let url = format!("{}/2/files/get_temporary_link", base.trim_end_matches('/'));
    let body = serde_json::json!({ "path": path }).to_string();
    let response = client
        .post(&url)
        .timeout(oauth::DEFAULT_TIMEOUT)
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(body)
        .send()
        .map_err(|error| format!("dropbox temporary link request failed: {error}"))?;

    let status = response.status();
    let body = response
        .text()
        .map_err(|error| format!("dropbox temporary link response failed: {error}"))?;
    if !status.is_success() {
        let detail = oauth::sanitize_detail(&body, &[token]);
        return Err(format!(
            "dropbox temporary link returned HTTP {status}: {detail}"
        ));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|_| "dropbox temporary link returned invalid JSON".to_string())?;
    value
        .get("link")
        .and_then(Value::as_str)
        .filter(|link| link.starts_with("https://") || link.starts_with("http://"))
        .map(ToOwned::to_owned)
        .ok_or_else(|| "dropbox temporary link response has no download link".to_string())
}

fn encode_segment(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char)
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

fn bearer_headers(token: &str) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    let value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| "access token cannot be used as a header".to_string())?;
    headers.insert(AUTHORIZATION, value);
    Ok(headers)
}

/// Resolve a private target into a direct URL plus whether it needs a bearer.
struct ResolvedUrl {
    url: String,
    bearer: bool,
}

fn resolve_private(
    client: &Client,
    target: &Target,
    token: &str,
    endpoints: Endpoints<'_>,
) -> Result<ResolvedUrl, String> {
    match target {
        Target::GDriveFile(id) => Ok(ResolvedUrl {
            url: gdrive_media_url(endpoints.gdrive_api, id),
            bearer: true,
        }),
        Target::OneDriveItem(id) => Ok(ResolvedUrl {
            url: onedrive_content_url(endpoints.onedrive_graph, id),
            bearer: true,
        }),
        Target::DropboxPath(path) => Ok(ResolvedUrl {
            url: dropbox_temporary_link(client, endpoints.dropbox_api, token, path)?,
            bearer: false,
        }),
        Target::Public(url) => Ok(ResolvedUrl {
            url: url.clone(),
            bearer: false,
        }),
    }
}

/// Attach `Authorization: Bearer` to the task settings consumed by the HTTP
/// engine. Any user-supplied Authorization header is replaced.
fn with_bearer(task: &mut TaskSpec, token: &str) {
    if !task.settings.is_object() {
        task.settings = Value::Object(Default::default());
    }
    let settings = task.settings.as_object_mut().expect("settings object");
    let headers = settings
        .entry("headers")
        .or_insert_with(|| Value::Object(Default::default()));
    if !headers.is_object() {
        *headers = Value::Object(Default::default());
    }
    let headers = headers.as_object_mut().expect("headers object");
    headers.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
    headers.insert(
        "Authorization".to_string(),
        Value::String(format!("Bearer {token}")),
    );
}

/// Remove OAuth material once it has been consumed. The download worker never
/// needs the refresh token or client secret, so keeping them would only widen
/// the exposure window.
fn strip_credentials(settings: &mut Value) {
    let Some(settings) = settings.as_object_mut() else {
        return;
    };
    for key in [
        "access_token",
        "oauth_client_id",
        "oauth_client_secret",
        "oauth_refresh_token",
        "oauth_token_url",
    ] {
        settings.remove(key);
    }
}

/// Publish a resolved token for later `Probe` calls.
///
/// Only tokens with a provider-declared expiry (i.e. OAuth refresh grants) are
/// cached: `Probe` carries no settings, so a cached token is the sole way a
/// later probe of a private URL can authenticate.  A static user-supplied
/// `access_token` (`expires_in == None`) is deliberately NOT put in this
/// process-wide cache.  Static credentials belong to the settings of the task
/// that supplied them; caching one here would let any later, account-less
/// Probe borrow another account's token and send it to an unrelated private
/// file ID.  When a static token is encountered we clear any prior entry so a
/// stale token cannot linger.  This is a deliberate security-first behaviour
/// change: probing a private link that has only a static token will no longer
/// find that token in the cache (Probe has no settings to supply it either),
/// so such a probe will fail rather than authenticate with somebody else's
/// credential.
fn cache_token(cache: &Mutex<Option<CachedToken>>, token: &oauth::AccessToken) {
    let mut guard = cache.lock().unwrap();
    if token.expires_in.is_none() {
        // Static token: keep it out of the shared cache and drop any stale
        // entry it might otherwise silently inherit.
        *guard = None;
        return;
    }
    *guard = Some(CachedToken::new(token));
}

#[derive(Debug)]
struct PreparedTask {
    task: TaskSpec,
    token: Option<oauth::AccessToken>,
}

#[derive(Debug)]
struct PrepareError {
    kind: ErrorKind,
    message: String,
    /// Structured HTTP status, when the source error carries one (OAuth
    /// `Provider` responses do). Dropbox temp-link failures only produce text,
    /// so their status is recovered by the text fallback in `plugin_error_for`.
    http_status: Option<u16>,
}

impl PrepareError {
    fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            http_status: None,
        }
    }

    fn with_status(kind: ErrorKind, message: impl Into<String>, status: u16) -> Self {
        Self {
            kind,
            message: message.into(),
            http_status: Some(status),
        }
    }
}

/// Mirrors `aether_plugin_http::download::retryable_status`: transient rate
/// limits and server-side failures are worth another attempt; 4xx (except the
/// retryable 408/425) are deterministic.
fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500..=599)
}

/// Recover an HTTP status from a message when the source error had no
/// structured field. Both error texts produced here use the shape
/// `... returned HTTP <status>: ...`; scanning for the word `HTTP` followed by
/// a number avoids matching arbitrary digits in a provider detail string.
fn status_from_message(message: &str) -> Option<u16> {
    let mut words = message.split_whitespace();
    while let Some(word) = words.next() {
        if word.eq_ignore_ascii_case("HTTP") {
            if let Some(status) = words
                .next()
                .and_then(|next| next.trim_end_matches(':').parse().ok())
            {
                return Some(status);
            }
        }
    }
    None
}

fn message_mentions_timeout(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("timed out") || lower.contains("timeout")
}

/// Pure classification used by the `Start` failure path.
///
/// Structured status wins. When the source only gives us text (Dropbox temp
/// links), we parse `HTTP <status>` and treat timeout wording as a transport
/// failure. This is the same kind of text fallback aria2 uses for its
/// `is_transport_error`: it is deliberately narrow, so a provider detail that
/// merely mentions a number cannot mark a deterministic error retryable.
pub fn plugin_error_for(kind: ErrorKind, message: &str, http_status: Option<u16>) -> PluginError {
    let status = http_status.or_else(|| status_from_message(message));
    let retryable = match status {
        Some(status) => is_retryable_status(status),
        None => kind == ErrorKind::Timeout || message_mentions_timeout(message),
    };
    let error = PluginError::new(kind, message).retryable(retryable);
    match status {
        Some(status) => error.with_status(status),
        None => error,
    }
}

fn prepare_task(
    client: &Client,
    provider: Provider,
    target: Target,
    mut task: TaskSpec,
    endpoints: Endpoints<'_>,
) -> Result<PreparedTask, PrepareError> {
    if let Target::Public(url) = &target {
        task.url = url.clone();
        strip_credentials(&mut task.settings);
        return Ok(PreparedTask { task, token: None });
    }

    let token = oauth::access_token(
        client,
        &task.settings,
        provider.token_url(),
        oauth::DEFAULT_TIMEOUT,
    )
    .map_err(|error| {
        let kind = oauth_kind(&error);
        let message = error.to_string();
        // `Provider` carries a structured status; keep it so the Start path
        // can mark 429/5xx retryable and preserve the status code.
        let status = match &error {
            oauth::OAuthError::Provider { status, .. } => Some(*status),
            _ => None,
        };
        match status {
            Some(status) => PrepareError::with_status(kind, message, status),
            None => PrepareError::new(kind, message),
        }
    })?;

    let Some(token) = token else {
        if let Target::GDriveFile(id) = &target {
            task.url = gdrive_uc_url(id);
            return Ok(PreparedTask { task, token: None });
        }
        return Err(PrepareError::auth(PRIVATE_NEEDS_TOKEN));
    };

    let resolved = resolve_private(client, &target, &token.token, endpoints)
        .map_err(|error| PrepareError::new(ErrorKind::Protocol, error))?;
    task.url = resolved.url;
    if resolved.bearer {
        with_bearer(&mut task, &token.token);
    }
    strip_credentials(&mut task.settings);
    Ok(PreparedTask {
        task,
        token: Some(token),
    })
}

fn oauth_kind(error: &oauth::OAuthError) -> ErrorKind {
    match error {
        oauth::OAuthError::Timeout => ErrorKind::Timeout,
        oauth::OAuthError::InvalidSettings(_) | oauth::OAuthError::Provider { .. } => {
            ErrorKind::Auth
        }
        oauth::OAuthError::Request(_) => ErrorKind::Connect,
        oauth::OAuthError::Malformed(_) => ErrorKind::Protocol,
    }
}

impl PrepareError {
    fn auth(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Auth, message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::{Response, Server};
    use serde_json::json;

    fn task(url: &str, settings: Value) -> TaskSpec {
        TaskSpec {
            task_id: "t1".into(),
            url: url.into(),
            filename: None,
            settings,
            plugin_state: None,
            expected_size: None,
            checksum: None,
            proxy: None,
        }
    }

    fn client() -> Client {
        Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("test client")
    }

    fn authorization(task: &TaskSpec) -> Option<String> {
        aether_plugin_http::client::headers_from_settings(&task.settings)
            .expect("settings headers")
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned)
    }

    #[test]
    fn resolves_gdrive_file_links() {
        assert_eq!(
            resolve(
                Provider::GDrive,
                "https://drive.google.com/file/d/ABC123/view?usp=sharing"
            )
            .unwrap(),
            "https://drive.google.com/uc?export=download&id=ABC123"
        );
    }

    #[test]
    fn resolves_onedrive_share_links() {
        let resolved = resolve(Provider::OneDrive, "https://1drv.ms/u/s!abc").unwrap();
        assert!(resolved.starts_with("https://api.onedrive.com/v1.0/shares/u!"));
        assert!(resolved.ends_with("/root/content"));
    }

    #[test]
    fn resolves_dropbox_links() {
        let resolved = resolve(
            Provider::Dropbox,
            "https://www.dropbox.com/s/abc/file.bin?dl=0",
        )
        .unwrap();
        assert!(resolved.starts_with("https://dl.dropboxusercontent.com/s/abc/file.bin?"));
        assert!(resolved.contains("dl=1"));
    }

    #[test]
    fn classifies_private_schemes() {
        assert_eq!(
            classify(Provider::GDrive, "gdrive://ABC123").unwrap(),
            Target::GDriveFile("ABC123".into())
        );
        assert_eq!(
            classify(Provider::OneDrive, "onedrive://ITEM-1").unwrap(),
            Target::OneDriveItem("ITEM-1".into())
        );
        assert_eq!(
            classify(Provider::Dropbox, "dropbox:///folder/file.bin").unwrap(),
            Target::DropboxPath("/folder/file.bin".into())
        );
        assert_eq!(
            classify(
                Provider::GDrive,
                "https://drive.google.com/file/d/XYZ/view?usp=sharing"
            )
            .unwrap(),
            Target::GDriveFile("XYZ".into())
        );
        assert!(classify(Provider::Dropbox, "dropbox://").is_err());
        assert!(classify(Provider::GDrive, "gdrive://a/b").is_err());
    }

    #[test]
    fn builds_provider_api_urls() {
        assert_eq!(
            gdrive_media_url("https://api.example", "A B"),
            "https://api.example/drive/v3/files/A%20B?alt=media"
        );
        assert_eq!(
            onedrive_content_url("https://graph.example/", "ITEM"),
            "https://graph.example/v1.0/me/drive/items/ITEM:/content"
        );
    }

    #[test]
    fn gdrive_without_token_falls_back_to_public_link() {
        let prepared = prepare_task(
            &client(),
            Provider::GDrive,
            Target::GDriveFile("ABC123".into()),
            task("gdrive://ABC123", json!({})),
            DEFAULT_ENDPOINTS,
        )
        .unwrap();

        assert_eq!(
            prepared.task.url,
            "https://drive.google.com/uc?export=download&id=ABC123"
        );
        assert_eq!(authorization(&prepared.task), None);
    }

    #[test]
    fn gdrive_token_uses_api_and_strips_credentials() {
        let prepared = prepare_task(
            &client(),
            Provider::GDrive,
            Target::GDriveFile("ABC123".into()),
            task(
                "gdrive://ABC123",
                json!({
                    "access_token": "tok-123",
                    "oauth_client_secret": "secret-value",
                    "oauth_refresh_token": "refresh-value",
                }),
            ),
            DEFAULT_ENDPOINTS,
        )
        .unwrap();

        assert_eq!(
            prepared.task.url,
            "https://www.googleapis.com/drive/v3/files/ABC123?alt=media"
        );
        assert_eq!(
            authorization(&prepared.task).as_deref(),
            Some("Bearer tok-123")
        );
        for key in [
            "access_token",
            "oauth_client_secret",
            "oauth_refresh_token",
            "oauth_client_id",
            "oauth_token_url",
        ] {
            assert!(prepared.task.settings.get(key).is_none(), "{key} leaked");
        }
    }

    #[test]
    fn onedrive_without_token_keeps_private_url_supported_with_reason() {
        let error = prepare_task(
            &client(),
            Provider::OneDrive,
            Target::OneDriveItem("ITEM".into()),
            task("onedrive://ITEM", json!({})),
            DEFAULT_ENDPOINTS,
        )
        .unwrap_err();

        assert_eq!(error.kind, ErrorKind::Auth);
        assert_eq!(error.message, PRIVATE_NEEDS_TOKEN);
    }

    #[test]
    fn gdrive_private_request_targets_mock_with_bearer() {
        let server = Server::start(|_| Response::binary(Vec::new()));
        let prepared = prepare_task(
            &client(),
            Provider::GDrive,
            Target::GDriveFile("ABC123".into()),
            task("gdrive://ABC123", json!({ "access_token": "tok-gdrive" })),
            Endpoints {
                gdrive_api: &server.base(),
                onedrive_graph: &server.base(),
                dropbox_api: &server.base(),
            },
        )
        .unwrap();

        let headers = aether_plugin_http::client::headers_from_settings(&prepared.task.settings)
            .expect("settings headers");
        let probe = aether_plugin_http::client::probe_with(&client(), &prepared.task.url, &headers);
        assert!(probe.supported, "{probe:?}");

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "HEAD");
        assert_eq!(requests[0].path, "/drive/v3/files/ABC123?alt=media");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer tok-gdrive")
        );
    }

    #[test]
    fn onedrive_private_request_targets_graph_with_bearer() {
        let server = Server::start(|_| Response::binary(Vec::new()));
        let prepared = prepare_task(
            &client(),
            Provider::OneDrive,
            Target::OneDriveItem("ITEM!42".into()),
            task(
                "onedrive://ITEM!42",
                json!({ "access_token": "tok-onedrive" }),
            ),
            Endpoints {
                gdrive_api: &server.base(),
                onedrive_graph: &server.base(),
                dropbox_api: &server.base(),
            },
        )
        .unwrap();

        assert_eq!(
            prepared.task.url,
            format!("{}/v1.0/me/drive/items/ITEM%2142:/content", server.base())
        );

        let headers = aether_plugin_http::client::headers_from_settings(&prepared.task.settings)
            .expect("settings headers");
        let probe = aether_plugin_http::client::probe_with(&client(), &prepared.task.url, &headers);
        assert!(probe.supported, "{probe:?}");

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/v1.0/me/drive/items/ITEM%2142:/content");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer tok-onedrive")
        );
    }

    #[test]
    fn dropbox_private_requests_temporary_link() {
        let server =
            Server::start(|_| Response::json(r#"{"link":"https://dl.example/temp/file.bin"}"#));
        let prepared = prepare_task(
            &client(),
            Provider::Dropbox,
            Target::DropboxPath("/folder/file.bin".into()),
            task(
                "dropbox:///folder/file.bin",
                json!({ "access_token": "tok-dropbox" }),
            ),
            Endpoints {
                gdrive_api: &server.base(),
                onedrive_graph: &server.base(),
                dropbox_api: &server.base(),
            },
        )
        .unwrap();

        assert_eq!(prepared.task.url, "https://dl.example/temp/file.bin");
        assert_eq!(authorization(&prepared.task), None);

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/2/files/get_temporary_link");
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer tok-dropbox")
        );
        assert_eq!(
            requests[0].headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body, json!({ "path": "/folder/file.bin" }));
    }

    // --- P2 retryable-error regression tests (缺陷 4) -----------------------

    #[test]
    fn prepare_task_preserves_structured_oauth_status_for_retry() {
        // OAuth Provider errors carry `status` as a structured field. Assert
        // prepare_task keeps it, then feed the exact tuple the Start worker
        // sends to `plugin_error_for`: 429 must come back retryable with the
        // status intact.
        let server =
            Server::start(|_| Response::json(r#"{"error":"rate_limited"}"#).with_status(429));
        let error = prepare_task(
            &client(),
            Provider::GDrive,
            Target::GDriveFile("ABC123".into()),
            task(
                "gdrive://ABC123",
                json!({
                    "oauth_client_id": "cid",
                    "oauth_client_secret": "secret",
                    "oauth_refresh_token": "refresh",
                    "oauth_token_url": server.url("/token"),
                }),
            ),
            DEFAULT_ENDPOINTS,
        )
        .unwrap_err();

        assert_eq!(error.http_status, Some(429));
        let plugin_error = plugin_error_for(error.kind, &error.message, error.http_status);
        assert!(plugin_error.retryable);
        assert_eq!(plugin_error.http_status, Some(429));
    }

    #[test]
    fn dropbox_temp_link_429_is_recovered_from_message_text() {
        // Dropbox temp-link failures have no structured status; the classifier
        // must recover it from the `returned HTTP <status>` message text.
        let server = Server::start(|_| Response::binary(Vec::new()).with_status(503));
        let error = prepare_task(
            &client(),
            Provider::Dropbox,
            Target::DropboxPath("/folder/file.bin".into()),
            task(
                "dropbox:///folder/file.bin",
                json!({ "access_token": "tok-dropbox" }),
            ),
            Endpoints {
                gdrive_api: &server.base(),
                onedrive_graph: &server.base(),
                dropbox_api: &server.base(),
            },
        )
        .unwrap_err();

        assert_eq!(error.http_status, None, "Dropbox path is text-only");
        let plugin_error = plugin_error_for(error.kind, &error.message, error.http_status);
        assert!(plugin_error.retryable);
        assert_eq!(plugin_error.http_status, Some(503));
    }

    #[test]
    fn public_targets_ignore_oauth_settings() {
        let target = classify(
            Provider::Dropbox,
            "https://www.dropbox.com/s/abc/file.bin?dl=0",
        )
        .unwrap();
        let prepared = prepare_task(
            &client(),
            Provider::Dropbox,
            target,
            task(
                "https://www.dropbox.com/s/abc/file.bin?dl=0",
                json!({ "access_token": "tok" }),
            ),
            DEFAULT_ENDPOINTS,
        )
        .unwrap();

        assert!(prepared
            .task
            .url
            .starts_with("https://dl.dropboxusercontent.com/"));
        assert!(prepared.token.is_none());
        assert_eq!(authorization(&prepared.task), None);
        assert!(prepared.task.settings.get("access_token").is_none());
    }

    // --- P1 token-cache regression tests (缺陷 1 / 缺陷 2) -------------------

    fn token(value: &str, expires_in: Option<u64>) -> oauth::AccessToken {
        oauth::AccessToken {
            token: value.into(),
            expires_in,
        }
    }

    #[test]
    fn cached_token_with_no_expiry_is_never_everlasting() {
        // The old `is_none_or` made a None deadline valid forever. Build an
        // entry the way the production constructor does (conservative TTL)
        // and assert it has a finite lifetime.
        let cached = CachedToken::new(&token("static", None));
        let expires_at = cached.expires_at.expect("static token gets a TTL");
        assert!(expires_at <= Instant::now() + STATIC_TOKEN_TTL);
        assert!(expires_at > Instant::now());
        // "Valid forever" is no longer expressible: even a manually created
        // entry with no deadline is rejected by is_valid (test below), and
        // every constructor path yields a concrete deadline.
        assert!(cached.is_valid());
    }

    #[test]
    fn is_valid_rejects_missing_expiry() {
        // None must mean invalid, never "valid forever".
        let expired_or_none = CachedToken {
            token: "no-expiry".into(),
            expires_at: None,
        };
        assert!(!expired_or_none.is_valid());
    }

    #[test]
    fn is_valid_rejects_past_expiry() {
        let already_expired = CachedToken {
            token: "old".into(),
            expires_at: Some(Instant::now() - Duration::from_secs(1)),
        };
        assert!(!already_expired.is_valid());
        let still_valid = CachedToken {
            token: "fresh".into(),
            expires_at: Some(Instant::now() + Duration::from_secs(60)),
        };
        assert!(still_valid.is_valid());
    }

    #[test]
    fn refresh_token_still_caches_and_is_readable() {
        let cache = Mutex::new(None);
        cache_token(&cache, &token("refresh-derived", Some(3600)));
        let guard = cache.lock().unwrap();
        let cached = guard.as_ref().expect("refresh token is cached");
        assert_eq!(cached.token, "refresh-derived");
        assert!(cached.is_valid());
        // Provider-declared lifetime is honoured (minus the safety margin),
        // not clamped to the short static-token TTL.
        assert!(cached.expires_at.unwrap() > Instant::now() + STATIC_TOKEN_TTL);
    }

    #[test]
    fn static_token_is_not_written_to_shared_cache() {
        let cache = Mutex::new(None);
        // Start from a legitimate cached refresh token, then feed a static
        // token: the shared cache must end up empty, never holding the static
        // credential that Probe could borrow across accounts.
        cache_token(&cache, &token("refresh-derived", Some(3600)));
        assert!(cache.lock().unwrap().is_some());

        cache_token(&cache, &token("static-secret", None));
        let guard = cache.lock().unwrap();
        assert!(guard.is_none(), "static token leaked into shared cache");

        // Simulate the Probe-side reader: no token may be returned.
        let readable = guard
            .as_ref()
            .filter(|cached| cached.is_valid())
            .map(|cached| cached.token.clone());
        assert_eq!(readable, None);
    }

    // --- P2 budget regression tests (缺陷 5) --------------------------------

    fn budget(connections: u32, download_bps: u64) -> Budget {
        Budget {
            connections,
            per_host_connections: 2,
            download_bps,
            upload_bps: 0,
        }
    }

    #[test]
    fn start_record_holds_the_command_budget_not_default() {
        // Call the exact helper `Start` uses. The old code discarded the
        // command's budget and passed `Budget::default()` (connections=4,
        // download_bps=0) to the worker, making the global limit a no-op.
        let from_daemon = budget(2, 150_000);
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
        assert_eq!(record.budget.lock().unwrap().download_bps, 150_000);
        // The worker's clone points at the same value.
        assert_eq!(*worker_budget.lock().unwrap(), from_daemon);
    }

    #[test]
    fn set_budget_replaces_shared_value_seen_by_worker() {
        // Call the exact helper `SetBudget` uses. It writes through the same
        // Arc the worker holds, so the live throttle sees the new value.
        let worker_budget = Arc::new(Mutex::new(budget(3, 40_000)));
        let mut tasks = HashMap::new();
        insert_task_record(
            &mut tasks,
            "t1".into(),
            Arc::new(TaskControl::new()),
            shared_progress(),
            worker_budget.clone(),
        );

        let updated = budget(1, 320_000);
        update_task_budget(&tasks, "t1", updated);
        assert_eq!(*worker_budget.lock().unwrap(), updated);
        assert_eq!(worker_budget.lock().unwrap().download_bps, 320_000);

        // Unknown task IDs are a no-op and must not panic or alter others.
        update_task_budget(&tasks, "missing", budget(9, 999_999));
        assert_eq!(*worker_budget.lock().unwrap(), updated);
    }

    // --- P2 probe-metadata regression tests (缺陷 7) --------------------------

    /// Minimal inline HEAD server: `/start` redirects to `/final`, which
    /// answers with `Content-Length`, `ETag` and `Content-Type`. Reqwest
    /// follows the redirect, so `probe_with` reports `/final` as final URL.
    fn probe_server_with_metadata() -> (String, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind probe server");
        let addr = listener.local_addr().expect("probe server address");
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("probe request");
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                reader.read_line(&mut request_line).expect("request line");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).expect("request header") == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                }
                let response = if request_line.contains("/start") {
                    "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 4096\r\nETag: \"etag-pdf\"\r\nConnection: close\r\n\r\n"
                };
                stream
                    .write_all(response.as_bytes())
                    .expect("write response");
                stream.flush().expect("flush response");
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn direct_probe_carries_full_probe_metadata() {
        // The old 4-tuple dropped size/etag/content_type and used the request
        // URL as final_url. Assert every field survives into `Metadata`.
        let (base, handle) = probe_server_with_metadata();
        let outcome = direct_probe(&client(), &format!("{base}/start"), &HeaderMap::new());

        assert!(outcome.supported, "{outcome:?}");
        let metadata = outcome.metadata().expect("supported probe has metadata");
        assert_eq!(metadata.size, Some(4096));
        assert_eq!(metadata.etag.as_deref(), Some("\"etag-pdf\""));
        assert_eq!(metadata.content_type.as_deref(), Some("application/pdf"));
        assert_eq!(metadata.final_url, format!("{base}/final"));
        assert_ne!(metadata.final_url, format!("{base}/start"));
        handle.join().expect("probe server thread");
    }

    #[test]
    fn metadata_from_probe_maps_all_fields_including_final_url() {
        // Pure mapping test: no server needed. Covers the exact helper that
        // `direct_probe` calls, so the redirect URL comes from `ProbeInfo`.
        let probe = aether_plugin_http::client::ProbeInfo {
            supported: true,
            protocol: Some("http".into()),
            http_version: Some("http/1.1".into()),
            final_url: "https://cdn.example/resolved.bin".into(),
            size: Some(12_345),
            etag: Some("W/\"v2\"".into()),
            content_type: Some("video/mp4".into()),
            filename: Some("resolved.bin".into()),
            accept_ranges: true,
            reason: None,
        };
        let outcome = metadata_from_probe(&probe);
        assert_eq!(outcome.filename.as_deref(), Some("resolved.bin"));
        assert_eq!(outcome.reason, None);
        assert_eq!(outcome.size, Some(12_345));
        assert_eq!(outcome.etag.as_deref(), Some("W/\"v2\""));
        assert_eq!(outcome.content_type.as_deref(), Some("video/mp4"));
        let metadata = outcome.metadata().expect("supported probe has metadata");
        assert_eq!(metadata.final_url, "https://cdn.example/resolved.bin");
        assert_eq!(metadata.size, Some(12_345));
        assert_eq!(metadata.etag.as_deref(), Some("W/\"v2\""));
        assert_eq!(metadata.content_type.as_deref(), Some("video/mp4"));
    }

    #[test]
    fn probe_paths_without_network_probe_have_no_metadata_fields() {
        // classify failure keeps the SDK's supported=false => metadata=None
        // contract; private-file fallback stays supported with empty fields.
        let unsupported = ProbeOutcome::unsupported("not a Google Drive link");
        assert!(!unsupported.supported);
        assert!(unsupported.metadata().is_none());

        let private =
            ProbeOutcome::without_probe("onedrive://ITEM", Some(PRIVATE_NEEDS_TOKEN.to_string()));
        assert!(private.supported);
        let metadata = private.metadata().expect("private URL stays supported");
        assert_eq!(metadata.final_url, "onedrive://ITEM");
        assert_eq!(metadata.size, None);
        assert_eq!(metadata.etag, None);
        assert_eq!(metadata.content_type, None);
        assert!(metadata.files.is_empty());
    }
}

#[cfg(test)]
mod manifest_tests {
    use aether_plugin_sdk::PluginManifest;

    #[test]
    fn provider_manifests_are_valid() {
        for provider in ["gdrive", "onedrive", "dropbox"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("plugins")
                .join(provider)
                .join("plugin.json");
            let manifest = PluginManifest::from_path(&path).unwrap();
            assert_eq!(manifest.id, provider);
            manifest.validate().unwrap();
        }
    }
}
