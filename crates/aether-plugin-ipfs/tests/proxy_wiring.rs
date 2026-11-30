//! Protocol-level regression for the two host-proxy wiring call sites in the
//! IPFS plugin (`HostCommand::Probe` and `HostCommand::Start`).
//!
//! `tests/proxy.rs` only exercises the pure `effective_proxy` decision helper:
//! mutating either call site to ignore the Host-resolved proxy (e.g. passing
//! `None`) leaves those tests green. This file drives the real SDK process
//! protocol against two loopback servers and observes *which server received
//! the request*:
//!
//! - `Init.proxy = Some(Direct)` makes the client call `builder.no_proxy()`, so
//!   without the per-task override requests go straight to the loopback
//!   "gateway" server and the "proxy" server records zero hits.
//! - With the wiring intact, the Host-resolved `Some(Custom(proxy_addr))`
//!   overrides Init, requests are sent to the proxy server (absolute-form),
//!   and `proxy_hits > 0`.
//!
//! Mutating either `init_for(ctx, &proxy)` / `init_for(ctx, &task.proxy)` call
//! site to ignore its argument therefore turns the corresponding test RED.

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

const FILE_SIZE: usize = 64 * 1024;
const TASK_ID: &str = "proxy-wiring-task";
const INPUT: &str = "ipfs://bafy-proxy-wiring/file.bin";
const GATEWAY_ENV: &str = "AETHER_IPFS_GATEWAY";

/// Probe reads the gateway from the environment (its settings are `Value::Null`),
/// so the two tests must not race over that global variable.
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn test_data() -> Vec<u8> {
    (0..FILE_SIZE).map(|index| (index % 251) as u8).collect()
}

struct TestServer {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
}

fn start_server(data: Vec<u8>) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let data = Arc::new(data);
    let counter = Arc::clone(&hits);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            counter.fetch_add(1, Ordering::SeqCst);
            let data = Arc::clone(&data);
            thread::spawn(move || handle(stream, &data));
        }
    });
    TestServer { addr, hits }
}

impl TestServer {
    fn proxy_hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

/// Serve a valid HTTP response for both HEAD probes and ranged GET chunks so
/// the real HTTP download engine can finish against loopback.
fn handle(mut stream: TcpStream, data: &[u8]) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        let read = match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&request);
    let mut lines = text.lines();
    let method = lines
        .next()
        .and_then(|line| line.split_whitespace().next())
        .unwrap_or("GET")
        .to_string();
    let mut range = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("range") {
                range = value.trim().strip_prefix("bytes=");
            }
        }
    }
    let (status, body, content_range) = if let Some(range) = range {
        let (start, end) = range.split_once('-').unwrap_or(("0", ""));
        let start: usize = start.parse().unwrap_or(0);
        let end = end
            .parse::<usize>()
            .unwrap_or(data.len() - 1)
            .min(data.len() - 1);
        (
            "206 Partial Content",
            data[start..=end].to_vec(),
            Some(format!("bytes {start}-{end}/{}", data.len())),
        )
    } else {
        ("200 OK", data.to_vec(), None)
    };
    let body_len = if method == "HEAD" {
        data.len()
    } else {
        body.len()
    };
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {body_len}\r\nContent-Type: application/octet-stream\r\nETag: \"proxy-wiring-test\"\r\nConnection: close\r\n"
    );
    if let Some(content_range) = content_range {
        response.push_str(&format!("Content-Range: {content_range}\r\n"));
    }
    response.push_str("\r\n");
    let _ = stream.write_all(response.as_bytes());
    if method != "HEAD" {
        let _ = stream.write_all(&body);
    }
    let _ = stream.flush();
}

struct EnvGuard {
    key: &'static str,
    old: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: String) -> Self {
        let old = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-ipfs-proxy-wiring-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest() -> PluginManifest {
    let mut manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "id": "ipfs",
        "name": "IPFS plugin",
        "version": "0.1.0",
        "api": API_VERSION,
        "protocols": ["ipfs", "ipns"],
        "capabilities": ["network", "filesystem:task"],
        "executable": {}
    }))
    .unwrap();
    manifest
        .executable
        .insert(current_platform_key().into(), "unused".into());
    manifest
}

/// Init forces Direct so the *only* way a request can reach the proxy server
/// is through the Host-resolved per-task proxy.
fn init(data_dir: &Path) -> Init {
    Init {
        network: None,
        host_version: "0.2.0".into(),
        data_dir: data_dir.to_string_lossy().into_owned(),
        log_level: LogLevel::Info,
        proxy: Some(ProxyConfig::direct()),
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

fn executable() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aether-plugin-ipfs"))
}

fn unlimited_budget() -> Budget {
    Budget {
        connections: 1,
        per_host_connections: 1,
        download_bps: 0,
        upload_bps: 0,
    }
}

/// Start: the per-task proxy must reach the client used by the download
/// engine. Mutating `init_for(ctx, &task.proxy)` to ignore `task.proxy` makes
/// the download go Direct to the gateway, leaving `proxy_hits == 0` (RED).
#[test]
fn start_wires_task_proxy_into_download_client() {
    let _guard = TEST_LOCK.lock().unwrap();
    let data = test_data();
    let proxy = start_server(data.clone());
    let gateway = start_server(data.clone());
    let root = temp_dir("start");
    let gateway_url = format!("http://{}", gateway.addr);
    let proxy_url = format!("http://{}", proxy.addr);

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin
        .start_task(
            TaskSpec {
                task_id: TASK_ID.into(),
                url: INPUT.into(),
                filename: None,
                settings: serde_json::json!({ "gateway": gateway_url }),
                plugin_state: None,
                expected_size: None,
                checksum: None,
                proxy: Some(custom(&proxy_url)),
            },
            TaskPaths {
                staging: root.join("staging"),
                final_dir: root.join("final"),
            },
            unlimited_budget(),
        )
        .unwrap();

    let started = Instant::now();
    let mut completed = false;
    while started.elapsed() < Duration::from_secs(15) {
        match plugin.recv_event(Duration::from_millis(200)) {
            Ok(PluginEvent::Completed { task_id, .. }) if task_id == TASK_ID => {
                completed = true;
                break;
            }
            Ok(PluginEvent::Failed { task_id, error }) if task_id == TASK_ID => {
                panic!("Start task failed: {error:?}")
            }
            Ok(_) => {}
            Err(SdkError::Timeout(_)) => {}
            Err(error) => panic!("recv during Start: {error:?}"),
        }
    }
    assert!(completed, "Start task did not complete within 15s");

    assert!(
        proxy.proxy_hits() > 0,
        "Start ignored the per-task proxy: proxy_hits=0 \
         (download went Direct to the gateway because Init.proxy=Direct)"
    );
    assert_eq!(
        fs::read(root.join("staging").join("file.bin")).unwrap(),
        data
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// Probe: `probe_with_proxy` supplies the Host-resolved proxy. Probe's gateway
/// is read from `AETHER_IPFS_GATEWAY` (settings are always `Value::Null` here),
/// so point it at the loopback gateway to keep the test fully offline.
/// Mutating `init_for(ctx, &proxy)` to drop the argument leaves `proxy_hits=0`
/// and the probe goes Direct to the gateway (RED).
#[test]
fn probe_wires_host_proxy_into_probe_client() {
    let _guard = TEST_LOCK.lock().unwrap();
    let data = test_data();
    let proxy = start_server(data.clone());
    let gateway = start_server(data.clone());
    let root = temp_dir("probe");

    let _env = EnvGuard::set(GATEWAY_ENV, format!("http://{}", gateway.addr));

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    let result = plugin
        .probe_with_proxy(INPUT, Some(custom(&format!("http://{}", proxy.addr))))
        .unwrap();

    assert!(
        result.supported,
        "probe was not supported: {:?}",
        result.reason
    );
    assert!(
        proxy.proxy_hits() > 0,
        "Probe ignored the Host-resolved proxy: proxy_hits=0 \
         (probe went Direct to the gateway because Init.proxy=Direct)"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}
