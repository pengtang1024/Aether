//! Protocol-level regression for the `self.client_for(ctx, proxy)` wiring
//! call sites in the cloud plugin (`Start` and all three `Probe` branches).
//!
//! `tests/proxy.rs` only exercises the pure `effective_proxy` decision helper:
//! its own header admits "a reqwest client does not expose its resolved
//! proxy". Mutating any call site to ignore its argument (passing `&None` or
//! `&ctx.proxy`) leaves those tests green — the exact false-green hole found
//! in Round 33.
//!
//! This file drives the real SDK process protocol against two loopback mock
//! proxies and observes *which proxy received the request*:
//!
//! - `Init.proxy = Custom(A)`; the per-task / Host proxy is `Custom(B)`.
//! - `client_for` resolves `task_proxy.or(init_proxy)`; with the wiring
//!   intact the request goes through B, so `proxy_b_hits > 0` and
//!   `proxy_a_hits == 0`.
//! - Mutating a call site to drop its proxy argument makes the client fall
//!   back to `Init.proxy` (A), so `proxy_a_hits > 0` and this suite goes RED.
//!
//! Cloud target URLs are hard-coded `https://` endpoints, so a Custom proxy
//! receives a `CONNECT` first. Recording a hit on accept is enough: the mock
//! never completes a TLS tunnel, and reqwest's probe still reports the URL as
//! supported while having sent the request through the chosen proxy.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_plugin_sdk::{
    current_platform_key, Budget, Init, LogLevel, PluginEvent, PluginManifest, PluginProcess,
    ProxyConfig, ProxyMode, SdkError, TaskPaths, TaskSpec, API_VERSION,
};

const TASK_ID: &str = "proxy-wiring-cloud-task";
const FILE_ID: &str = "PROXYWIRINGFILEID";
const ONEDRIVE_INPUT: &str = "https://1drv.ms/f/s!PROXYWIRING";

/// Each test owns its own proxy ports; the lock keeps the whole suite
/// deterministic when cargo runs tests in parallel (no shared global state,
/// but serialized execution keeps timing assertions crisp).
static TEST_LOCK: Mutex<()> = Mutex::new(());

struct ProxyServer {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
}

impl ProxyServer {
    fn proxy_hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

/// Start a loopback listener. `token_body`, when set, makes the mock answer a
/// token refresh POST with a JSON token — needed to seed `cached_token` for
/// the `:509` Probe branch. Every accepted connection is one proxy hit.
fn start_proxy(token_body: Option<&'static str>) -> ProxyServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            counter.fetch_add(1, Ordering::SeqCst);
            thread::spawn(move || handle(stream, token_body));
        }
    });
    ProxyServer { addr, hits }
}

fn handle(mut stream: TcpStream, token_body: Option<&'static str>) {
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
    // CONNECT or any other target: no real upstream. A 502 makes reqwest
    // fail fast (probe still reports supported, download emits Failed).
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
        "aether-cloud-proxy-wiring-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest(id: &str, protocol: &str) -> PluginManifest {
    let mut manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "id": id,
        "name": "cloud proxy wiring test",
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

/// Init forces Custom(A); only a correctly wired per-task / Host proxy can
/// make requests reach Custom(B).
fn init(data_dir: &Path, proxy_a: &str) -> Init {
    Init {
        network: None,
        host_version: "0.2.0".into(),
        data_dir: data_dir.to_string_lossy().into_owned(),
        log_level: LogLevel::Info,
        proxy: Some(custom(proxy_a)),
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

fn onedrive_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aether-plugin-onedrive"))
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

/// Wait until a condition holds or `seconds` elapse, draining plugin events
/// so the event channel never blocks the child process.
fn wait_for<F: FnMut() -> bool>(plugin: &mut PluginProcess, seconds: u64, mut done: F) -> bool {
    let started = Instant::now();
    while !done() && started.elapsed() < Duration::from_secs(seconds) {
        match plugin.recv_event(Duration::from_millis(100)) {
            Ok(_) => {}
            Err(SdkError::Timeout(_)) => {}
            Err(error) => panic!("recv while waiting for proxy hit: {error:?}"),
        }
    }
    done()
}

/// Start (lib.rs:290): the per-task proxy must reach the client handed to the
/// download worker. Changing the call site to `&ctx.proxy` / `&None` sends the
/// request through Init.proxy (A), leaving `proxy_a_hits > 0` and B empty.
#[test]
fn start_wires_task_proxy_into_download_client() {
    // Recover from a poisoned lock: one test's assertion panic must not turn
    // the other tests' results into PoisonError false failures — each test
    // needs to reach its own proxy assertion to prove that call site is wired.
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let proxy_a = start_proxy(None);
    let proxy_b = start_proxy(None);
    let root = temp_dir("start");
    let url_a = format!("http://{}", proxy_a.addr);
    let url_b = format!("http://{}", proxy_b.addr);

    let mut plugin = PluginProcess::spawn(
        manifest("gdrive", "gdrive"),
        &gdrive_exe(),
        init(&root, &url_a),
    )
    .unwrap();
    plugin
        .start_task(
            TaskSpec {
                task_id: TASK_ID.into(),
                // gdrive://<id> skips domain validation and resolves to a
                // hard-coded https://drive.google.com/uc?... download.
                url: format!("gdrive://{FILE_ID}"),
                filename: None,
                settings: serde_json::json!({}),
                plugin_state: None,
                expected_size: None,
                checksum: None,
                proxy: Some(custom(&url_b)),
            },
            paths(&root),
            unlimited_budget(),
        )
        .unwrap();

    let reached = wait_for(&mut plugin, 15, || proxy_b.proxy_hits() > 0);
    assert!(
        reached,
        "Start ignored the per-task proxy: proxy_b_hits=0 after 15s \
         (client_for(ctx, &task.proxy) must win over Init.proxy)"
    );
    assert_eq!(
        proxy_a.proxy_hits(),
        0,
        "Start used Init.proxy instead of the per-task proxy: \
         proxy_a_hits>0 means the call site dropped task.proxy"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// Probe, public branch (lib.rs:494): `probe_with_proxy` supplies the Host
/// proxy. OneDrive resolves `https://1drv.ms/...` to a hard-coded
/// `https://api.onedrive.com/...` URL, so the Custom proxy sees a CONNECT.
#[test]
fn probe_public_wires_host_proxy_into_probe_client() {
    // Recover from a poisoned lock: one test's assertion panic must not turn
    // the other tests' results into PoisonError false failures — each test
    // needs to reach its own proxy assertion to prove that call site is wired.
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let proxy_a = start_proxy(None);
    let proxy_b = start_proxy(None);
    let root = temp_dir("probe-public");
    let url_a = format!("http://{}", proxy_a.addr);
    let url_b = format!("http://{}", proxy_b.addr);

    let mut plugin = PluginProcess::spawn(
        manifest("onedrive", "onedrive"),
        &onedrive_exe(),
        init(&root, &url_a),
    )
    .unwrap();
    let result = plugin
        .probe_with_proxy(ONEDRIVE_INPUT, Some(custom(&url_b)))
        .unwrap();

    assert!(
        result.supported,
        "probe was not supported: {:?}",
        result.reason
    );
    assert!(
        proxy_b.proxy_hits() > 0,
        "Probe(public) ignored the Host-resolved proxy: proxy_b_hits=0"
    );
    assert_eq!(
        proxy_a.proxy_hits(),
        0,
        "Probe(public) used Init.proxy instead of the Host proxy: \
         proxy_a_hits>0 means client_for(ctx, proxy) dropped its argument"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// Probe, GDrive-without-token branch (lib.rs:500): a fresh process has no
/// cached token, so `gdrive://<id>` probes `gdrive_uc_url(id)` through the
/// Host proxy.
#[test]
fn probe_gdrive_without_token_wires_host_proxy() {
    // Recover from a poisoned lock: one test's assertion panic must not turn
    // the other tests' results into PoisonError false failures — each test
    // needs to reach its own proxy assertion to prove that call site is wired.
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let proxy_a = start_proxy(None);
    let proxy_b = start_proxy(None);
    let root = temp_dir("probe-gdrive");
    let url_a = format!("http://{}", proxy_a.addr);
    let url_b = format!("http://{}", proxy_b.addr);

    let mut plugin = PluginProcess::spawn(
        manifest("gdrive", "gdrive"),
        &gdrive_exe(),
        init(&root, &url_a),
    )
    .unwrap();
    let result = plugin
        .probe_with_proxy(&format!("gdrive://{FILE_ID}"), Some(custom(&url_b)))
        .unwrap();

    assert!(
        result.supported,
        "probe was not supported: {:?}",
        result.reason
    );
    assert!(
        proxy_b.proxy_hits() > 0,
        "Probe(gdrive, no token) ignored the Host proxy: proxy_b_hits=0"
    );
    assert_eq!(
        proxy_a.proxy_hits(),
        0,
        "Probe(gdrive, no token) used Init.proxy instead of the Host proxy"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// Probe, token branch (lib.rs:509): seed `cached_token` via a Start whose
/// refresh grant resolves against the mock proxy, then assert the follow-up
/// Probe reaches the Host proxy and not Init.proxy.
#[test]
fn probe_with_cached_token_wires_host_proxy() {
    // Recover from a poisoned lock: one test's assertion panic must not turn
    // the other tests' results into PoisonError false failures — each test
    // needs to reach its own proxy assertion to prove that call site is wired.
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    const TOKEN_BODY: &str = r#"{"access_token":"wiring-token","expires_in":3600}"#;
    let proxy_a = start_proxy(Some(TOKEN_BODY));
    let proxy_b = start_proxy(Some(TOKEN_BODY));
    let root = temp_dir("probe-token");
    let url_a = format!("http://{}", proxy_a.addr);
    let url_b = format!("http://{}", proxy_b.addr);

    let mut plugin = PluginProcess::spawn(
        manifest("gdrive", "gdrive"),
        &gdrive_exe(),
        init(&root, &url_a),
    )
    .unwrap();

    // Both proxies can answer the token POST, so the token cache is seeded
    // regardless of which proxy the Start path picks. That isolates this
    // test's assertion to the Probe call site.
    plugin
        .start_task(
            TaskSpec {
                task_id: TASK_ID.into(),
                url: format!("gdrive://{FILE_ID}"),
                filename: None,
                settings: serde_json::json!({
                    "oauth_refresh_token": "RT",
                    "oauth_client_id": "CID",
                    "oauth_client_secret": "CS",
                    "oauth_token_url": format!("{url_b}/token"),
                }),
                plugin_state: None,
                expected_size: None,
                checksum: None,
                proxy: Some(custom(&url_b)),
            },
            paths(&root),
            unlimited_budget(),
        )
        .unwrap();

    // The token is cached before the download worker emits its terminal
    // event; waiting for that event makes the cache state deterministic.
    let started = Instant::now();
    let mut worker_done = false;
    while started.elapsed() < Duration::from_secs(15) {
        match plugin.recv_event(Duration::from_millis(100)) {
            Ok(PluginEvent::Failed { task_id, .. }) if task_id == TASK_ID => {
                worker_done = true;
                break;
            }
            Ok(PluginEvent::Completed { task_id, .. }) if task_id == TASK_ID => {
                worker_done = true;
                break;
            }
            Ok(_) => {}
            Err(SdkError::Timeout(_)) => {}
            Err(error) => panic!("recv while starting token task: {error:?}"),
        }
    }
    assert!(
        worker_done,
        "Start with refresh token did not finish in 15s"
    );

    let baseline_a = proxy_a.proxy_hits();
    let baseline_b = proxy_b.proxy_hits();
    let result = plugin
        .probe_with_proxy(&format!("gdrive://{FILE_ID}"), Some(custom(&url_b)))
        .unwrap();

    assert!(
        result.supported,
        "probe was not supported: {:?}",
        result.reason
    );
    assert!(
        proxy_b.proxy_hits() > baseline_b,
        "Probe(cached token) ignored the Host proxy: proxy_b_hits did not grow \
         ({baseline_b} -> {}); client_for(ctx, proxy) must win",
        proxy_b.proxy_hits()
    );
    assert_eq!(
        proxy_a.proxy_hits(),
        baseline_a,
        "Probe(cached token) used Init.proxy instead of the Host proxy: \
         proxy_a_hits grew from {baseline_a} to {}",
        proxy_a.proxy_hits()
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}
