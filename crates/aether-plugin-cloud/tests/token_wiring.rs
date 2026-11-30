//! Protocol-level regression for the static-token cache wiring in the cloud
//! plugin: `lib.rs:323` (Start writes/clears `cache_token`) and `lib.rs:498`
//! (Probe reads `cached_token`).
//!
//! The inline tests in `src/lib.rs` call `cache_token` / `CachedToken::new`
//! directly, so deleting either wiring call site leaves them green. This file
//! drives the real SDK process protocol instead:
//!
//! - A refresh-grant Start seeds the process-wide token cache through `:323`.
//! - A follow-up Probe reads it through `:498`.
//! - A static-token Start (settings `access_token`, `expires_in: None`) clears
//!   that same cache through `:323`.
//!
//! ## The observable signal (the whole point)
//!
//! The Authorization header lives inside TLS and is invisible to a proxy. But
//! the source maps *token presence* deterministically onto the CONNECT target:
//!
//! - token present -> `resolve_private` -> `https://www.googleapis.com/...`
//!   (`lib.rs:769-772`, `lib.rs:680-686`, `GDRIVE_API_BASE` at `lib.rs:50`);
//! - token absent -> `gdrive_uc_url` -> `https://drive.google.com/uc?...`
//!   (`lib.rs:499-501`, `lib.rs:644-649`).
//!
//! A Custom proxy sees the CONNECT line in cleartext before any TLS tunnel is
//! built (`proxy_wiring.rs:92-94`), so recording CONNECT hosts is enough.
//!
//! ## Anti-false-green discipline
//!
//! - `probe` reports `supported: true` even when the request failed
//!   (`aether-plugin-http/src/client.rs:388-401`), so this suite NEVER asserts
//!   on `supported`; it asserts on the CONNECT host only.
//! - A Start's own download also emits CONNECTs, so every assertion uses the
//!   *increment* after a baseline snapshot taken at the Start terminal event,
//!   never absolute host presence.
//! - Mutation delete `:323` -> refresh Probe falls back to `drive.google.com`
//!   -> RED. Mutation break `:498` -> Probe ignores/keeps the wrong token state
//!   -> RED.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_plugin_sdk::{
    current_platform_key, Budget, Init, LogLevel, PluginEvent, PluginManifest, PluginProcess,
    ProxyConfig, ProxyMode, SdkError, TaskPaths, TaskSpec, API_VERSION,
};

const SEED_TASK_ID: &str = "token-wiring-seed";
const STATIC_TASK_ID: &str = "token-wiring-static";
const FILE_ID: &str = "TOKENWIRINGFILEID";
const TOKEN_BODY: &str = r#"{"access_token":"wiring-token","expires_in":3600}"#;

/// Each test owns its own proxy port; a poisoned lock from one test's panic
/// must not turn another test into a false failure, so recover the guard.
static TEST_LOCK: Mutex<()> = Mutex::new(());

struct ProxyServer {
    addr: SocketAddr,
    connect_hosts: Arc<Mutex<Vec<String>>>,
}

impl ProxyServer {
    /// Snapshot every CONNECT authority seen so far (e.g. `www.googleapis.com:443`).
    fn connect_hosts(&self) -> Vec<String> {
        self.connect_hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Loopback mock proxy. `token_body`, when set, answers the refresh POST so
/// Start can seed the cache. Every CONNECT authority is recorded in order.
fn start_proxy(token_body: Option<&'static str>) -> ProxyServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let connect_hosts = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&connect_hosts);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let recorder = Arc::clone(&recorder);
            thread::spawn(move || handle(stream, token_body, recorder));
        }
    });
    ProxyServer {
        addr,
        connect_hosts,
    }
}

fn handle(
    mut stream: TcpStream,
    token_body: Option<&'static str>,
    recorder: Arc<Mutex<Vec<String>>>,
) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 2048];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }

    let text = String::from_utf8_lossy(&request);
    let first_line = text.lines().next().unwrap_or("");

    // The proxy sees CONNECT in cleartext before TLS. Record the authority so
    // a test can tell which host the plugin chose for this request.
    if first_line.starts_with("CONNECT ") {
        let authority = first_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .to_string();
        if !authority.is_empty() {
            recorder
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(authority);
        }
    }

    if first_line.contains("/token") {
        if let Some(body) = token_body {
            // Drain the form body so the client's write completes cleanly.
            let header_end = request
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|pos| pos + 4)
                .unwrap_or(request.len());
            let content_len = text
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
                .and_then(|line| line.split_once(':'))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut have = request.len().saturating_sub(header_end);
            let mut scratch = [0_u8; 2048];
            while have < content_len {
                match stream.read(&mut scratch) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => have += read,
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            return;
        }
    }

    // No real upstream: a 502 makes the download fail fast and the probe still
    // report supported (why we assert on host, never on `supported`).
    let _ = stream
        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.flush();
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-cloud-token-wiring-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest(id: &str, protocol: &str) -> PluginManifest {
    let mut manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "id": id,
        "name": "cloud token wiring test",
        "version": "0.1.0",
        "api": API_VERSION,
        "protocols": [protocol],
        "capabilities": ["network", "filesystem:task"],
        "executable": {}
    }))
    .unwrap();
    manifest
        .executable
        .insert(current_platform_key().into(), "unused".into());
    manifest
}

fn init(data_dir: &Path, proxy: &str) -> Init {
    Init {
        network: None,
        host_version: "0.2.0".into(),
        data_dir: data_dir.to_string_lossy().into_owned(),
        log_level: LogLevel::Info,
        proxy: Some(custom(proxy)),
        limits: Default::default(),
    }
}

fn custom(url: &str) -> ProxyConfig {
    ProxyConfig {
        mode: ProxyMode::Custom,
        url: Some(url.to_string()),
        username: None,
        password: None,
    }
}

fn gdrive_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aether-plugin-gdrive"))
}

fn unlimited_budget() -> Budget {
    Budget {
        connections: 1,
        per_host_connections: 1,
        download_bps: 0,
        upload_bps: 0,
    }
}

fn paths(root: &Path) -> TaskPaths {
    TaskPaths {
        staging: root.join("staging"),
        final_dir: root.join("final"),
    }
}

/// Wait for a Start worker's terminal event. The token cache is written/cleared
/// at `lib.rs:323` before `run_with_budget`, so terminal means cache state is
/// deterministic before we take a baseline.
fn wait_for_terminal(plugin: &mut PluginProcess, task_id: &str, seconds: u64) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(seconds) {
        match plugin.recv_event(Duration::from_millis(100)) {
            Ok(PluginEvent::Failed { task_id: id, .. }) if id == task_id => return true,
            Ok(PluginEvent::Completed { task_id: id, .. }) if id == task_id => return true,
            Ok(_) => {}
            Err(SdkError::Timeout(_)) => {}
            Err(error) => panic!("recv while waiting for terminal event: {error:?}"),
        }
    }
    false
}

/// Poll until a CONNECT whose authority contains `needle` appears after
/// `baseline`. The CONNECT is recorded before the mock replies 502, so a
/// completed probe already covers it; the short wait removes scheduler races.
fn wait_for_new_host(proxy: &ProxyServer, baseline: usize, needle: &str, seconds: u64) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(seconds) {
        let hosts = proxy.connect_hosts();
        if hosts.len() > baseline && hosts[baseline..].iter().any(|h| h.contains(needle)) {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

/// Prove `lib.rs:323` writes the refresh token into the cache and `lib.rs:498`
/// reads it back: after a refresh Start, the Probe must CONNECT to the
/// token-bearing media host, never the no-token host.
#[test]
fn refresh_token_is_cached_and_used_by_probe() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let proxy = start_proxy(Some(TOKEN_BODY));
    let root = temp_dir("refresh-cache");
    let url = format!("http://{}", proxy.addr);

    let mut plugin = PluginProcess::spawn(
        manifest("gdrive", "gdrive"),
        &gdrive_exe(),
        init(&root, &url),
    )
    .unwrap();

    // Refresh grant writes `wiring-token` (expires_in=3600) through :323.
    plugin
        .start_task(
            TaskSpec {
                task_id: SEED_TASK_ID.into(),
                url: format!("gdrive://{FILE_ID}"),
                filename: None,
                settings: serde_json::json!({
                    "oauth_refresh_token": "RT",
                    "oauth_client_id": "CID",
                    "oauth_client_secret": "CS",
                    "oauth_token_url": format!("{url}/token"),
                }),
                plugin_state: None,
                expected_size: None,
                checksum: None,
                proxy: Some(custom(&url)),
            },
            paths(&root),
            unlimited_budget(),
        )
        .unwrap();

    assert!(
        wait_for_terminal(&mut plugin, SEED_TASK_ID, 15),
        "refresh Start did not reach a terminal event in 15s"
    );

    // Only the Probe's CONNECTs count; the Start download's CONNECTs are the
    // baseline. Asserting an increment avoids false green from Start traffic.
    let baseline = proxy.connect_hosts().len();
    let _ = plugin
        .probe_with_proxy(&format!("gdrive://{FILE_ID}"), Some(custom(&url)))
        .unwrap();

    assert!(
        wait_for_new_host(&proxy, baseline, "www.googleapis.com", 10),
        "Probe never CONNECTed to www.googleapis.com after a cached refresh \
         token (`:323` write or `:498` read broken?). All CONNECT hosts: {:?}",
        proxy.connect_hosts()
    );
    // Let any sibling CONNECT from the probe land before the negative check.
    thread::sleep(Duration::from_millis(200));
    let added = proxy.connect_hosts();
    let added = &added[baseline..];
    assert!(
        added.iter().any(|h| h.contains("www.googleapis.com")),
        "Probe with cached token has no www.googleapis.com CONNECT: {added:?}"
    );
    assert!(
        !added.iter().any(|h| h.contains("drive.google.com")),
        "Probe with cached token fell back to the no-token host \
         drive.google.com (`:498` ignored the cached token?): {added:?}"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// Prove the static-token Start clears the cache through `lib.rs:323` and the
/// Probe observes the cleared state through `lib.rs:498`: after a refresh seed
/// followed by a static Start, the Probe must CONNECT to the no-token host.
#[test]
fn static_token_clears_cached_token_before_probe() {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let proxy = start_proxy(Some(TOKEN_BODY));
    let seed_root = temp_dir("seed");
    let static_root = temp_dir("static");
    let url = format!("http://{}", proxy.addr);

    let mut plugin = PluginProcess::spawn(
        manifest("gdrive", "gdrive"),
        &gdrive_exe(),
        init(&seed_root, &url),
    )
    .unwrap();

    // Seed a valid refresh token in the process-wide cache via :323.
    plugin
        .start_task(
            TaskSpec {
                task_id: SEED_TASK_ID.into(),
                url: format!("gdrive://{FILE_ID}"),
                filename: None,
                settings: serde_json::json!({
                    "oauth_refresh_token": "RT",
                    "oauth_client_id": "CID",
                    "oauth_client_secret": "CS",
                    "oauth_token_url": format!("{url}/token"),
                }),
                plugin_state: None,
                expected_size: None,
                checksum: None,
                proxy: Some(custom(&url)),
            },
            paths(&seed_root),
            unlimited_budget(),
        )
        .unwrap();
    assert!(
        wait_for_terminal(&mut plugin, SEED_TASK_ID, 15),
        "seed refresh Start did not reach a terminal event in 15s"
    );

    // Static token: `oauth.rs:73-77` yields `expires_in: None`, so :323 clears
    // the shared cache. Its own CONNECTs go in the baseline snapshot.
    plugin
        .start_task(
            TaskSpec {
                task_id: STATIC_TASK_ID.into(),
                url: format!("gdrive://{FILE_ID}"),
                filename: None,
                settings: serde_json::json!({ "access_token": "STATIC-TOKEN" }),
                plugin_state: None,
                expected_size: None,
                checksum: None,
                proxy: Some(custom(&url)),
            },
            paths(&static_root),
            unlimited_budget(),
        )
        .unwrap();
    assert!(
        wait_for_terminal(&mut plugin, STATIC_TASK_ID, 15),
        "static Start did not reach a terminal event in 15s"
    );

    let baseline = proxy.connect_hosts().len();
    let _ = plugin
        .probe_with_proxy(&format!("gdrive://{FILE_ID}"), Some(custom(&url)))
        .unwrap();

    assert!(
        wait_for_new_host(&proxy, baseline, "drive.google.com", 10),
        "Probe never CONNECTed to drive.google.com after the static Start \
         cleared the cache (`:323` clear or `:498` read broken?). \
         All CONNECT hosts: {:?}",
        proxy.connect_hosts()
    );
    thread::sleep(Duration::from_millis(200));
    let added = proxy.connect_hosts();
    let added = &added[baseline..];
    assert!(
        added.iter().any(|h| h.contains("drive.google.com")),
        "Probe after static clear has no drive.google.com CONNECT: {added:?}"
    );
    assert!(
        !added.iter().any(|h| h.contains("www.googleapis.com")),
        "Probe reused a stale token and CONNECTed to www.googleapis.com \
         (static Start failed to clear the cache?): {added:?}"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(seed_root).ok();
    fs::remove_dir_all(static_root).ok();
}
