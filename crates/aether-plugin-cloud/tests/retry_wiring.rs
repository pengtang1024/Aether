//! Protocol-level regression for the `Failed` event wiring at `src/lib.rs:313`.
//!
//! Round 33's mutation-gap audit (缺口 2) found that `tests/retryable.rs` only
//! calls the pure `plugin_error_for` classifier directly: changing the `Start`
//! worker's call site at `lib.rs:313-317` back to a plain `PluginError::new`
//! (dropping `retryable` / `http_status`) leaves that suite green.
//!
//! This file drives the real SDK process protocol. A `gdrive://` private-file
//! task is given an `oauth_token_url` pointing at a loopback mock that answers
//! with a structured HTTP status. `prepare_task` fails with
//! `PrepareError::with_status(...)`, and the real `Start` worker converts it to
//! `PluginEvent::Failed` through the wiring under test. We assert the *event's*
//! `error.retryable` and `error.http_status`:
//!
//! - HTTP 429 -> `retryable == true`, `http_status == Some(429)`.
//! - HTTP 400 -> `retryable == false`, `http_status == Some(400)`.
//!
//! Mutating `:313` to drop the structured fields makes both assertions fail.
//! The two-state check proves the wiring is not merely "always set true".

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_plugin_sdk::{
    current_platform_key, Budget, Init, LogLevel, PluginEvent, PluginManifest, PluginProcess,
    ProxyConfig, ProxyMode, SdkError, TaskPaths, TaskSpec, API_VERSION,
};

const TASK_ID: &str = "retry-wiring-cloud-task";
const FILE_ID: &str = "RETRYWIRINGFILEID";

/// Serialize the suite so timing assertions stay crisp when cargo runs tests
/// in parallel. Poison recovery mirrors `tests/proxy_wiring.rs`: an assertion
/// panic in one case must not turn the other case into a false `PoisonError`.
static TEST_LOCK: Mutex<()> = Mutex::new(());

struct TokenServer {
    addr: SocketAddr,
}

impl TokenServer {
    fn url(&self) -> String {
        format!("http://{}/token", self.addr)
    }
}

/// Loopback OAuth token endpoint that answers every POST with a fixed status
/// and JSON body. The body is drained before responding so reqwest's form
/// write completes cleanly and the failure stays an `OAuthError::Provider`
/// (structured status) rather than a transport error.
fn start_token_server(status: u16, body: &'static str) -> TokenServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            thread::spawn(move || handle(stream, status, body));
        }
    });
    TokenServer { addr }
}

fn handle(mut stream: TcpStream, status: u16, body: &'static str) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 2048];
    let header_end = loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                request.extend_from_slice(&buffer[..read]);
                if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            }
        }
    };
    let text = String::from_utf8_lossy(&request[..header_end]);
    let content_len = text
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|line| line.split_once(':'))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut have = request.len() - header_end;
    while have < content_len {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => have += read,
        }
    }
    let reason = match status {
        400 => "Bad Request",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-cloud-retry-wiring-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest() -> PluginManifest {
    let mut manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "id": "gdrive",
        "name": "cloud retry wiring test",
        "version": "0.1.0",
        "api": API_VERSION,
        "protocols": ["gdrive"],
        "capabilities": ["network", "filesystem:task"],
        "executable": {}
    }))
    .unwrap();
    manifest
        .executable
        .insert(current_platform_key().into(), "unused".into());
    manifest
}

/// Direct mode makes `build_client` call `no_proxy()`, so the OAuth POST goes
/// straight to the loopback mock regardless of any system proxy configuration.
fn init(data_dir: &Path) -> Init {
    Init {
        network: None,
        host_version: "0.2.0".into(),
        data_dir: data_dir.to_string_lossy().into_owned(),
        log_level: LogLevel::Info,
        proxy: Some(ProxyConfig {
            mode: ProxyMode::Direct,
            url: None,
            username: None,
            password: None,
        }),
        limits: Default::default(),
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

/// Drive a real `Start` into a prepare failure and assert the terminal Failed
/// event carries the structured classification produced at `lib.rs:313`.
fn assert_failed_status(status: u16, body: &'static str, expect_retryable: bool) {
    let _guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let server = start_token_server(status, body);
    let root = temp_dir(&format!("status-{status}"));

    let mut plugin = PluginProcess::spawn(manifest(), &gdrive_exe(), init(&root)).unwrap();
    plugin
        .start_task(
            TaskSpec {
                task_id: TASK_ID.into(),
                // `gdrive://<id>` is a private target: prepare_task performs
                // the OAuth refresh grant against our injected token URL.
                url: format!("gdrive://{FILE_ID}"),
                filename: None,
                settings: serde_json::json!({
                    "oauth_client_id": "cid",
                    "oauth_client_secret": "secret",
                    "oauth_refresh_token": "refresh",
                    "oauth_token_url": server.url(),
                }),
                plugin_state: None,
                expected_size: None,
                checksum: None,
                proxy: None,
            },
            paths(&root),
            unlimited_budget(),
        )
        .unwrap();

    // Drain every frame until the terminal event for this task. Logs and
    // heartbeats may interleave; only `Failed { task_id == TASK_ID }` counts.
    let mut failed = None;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(15) {
        match plugin.recv_event(Duration::from_millis(100)) {
            Ok(PluginEvent::Failed { task_id, error }) if task_id == TASK_ID => {
                failed = Some(error);
                break;
            }
            Ok(_) => {}
            Err(SdkError::Timeout(_)) => {}
            Err(error) => panic!("recv while waiting for Failed: {error:?}"),
        }
    }
    let error = failed.unwrap_or_else(|| {
        panic!("no Failed event for HTTP {status} within 15s (Start did not reach :313)")
    });

    assert_eq!(
        error.http_status,
        Some(status),
        "Failed lost http_status from PrepareError (HTTP {status}): {error:?} \
         -- check the plugin_error_for wiring at src/lib.rs:313"
    );
    assert_eq!(
        error.retryable, expect_retryable,
        "Failed lost retryable classification from PrepareError (HTTP {status}): {error:?} \
         -- check the plugin_error_for wiring at src/lib.rs:313"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// Transient rate limit: the structured 429 must survive the Start worker and
/// reach the daemon as `retryable == true` with `http_status == Some(429)`.
#[test]
fn start_failed_event_keeps_retryable_and_status_for_429() {
    assert_failed_status(429, r#"{"error":"rate_limited"}"#, true);
}

/// Deterministic error: the wiring must preserve BOTH states, not just force
/// `retryable = true`. A 400 invalid_grant stays permanent with status intact.
#[test]
fn start_failed_event_keeps_deterministic_status_for_400() {
    assert_failed_status(400, r#"{"error":"invalid_grant"}"#, false);
}
