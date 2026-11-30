//! Protocol-level regression tests for the baidupan secret-redaction wiring.
//!
//! These tests drive a real `PluginProcess` against a loopback mock Baidu API
//! that returns an `errno != 0` response whose body embeds a credential-bearing
//! string. They assert on externally visible text only (probe reason and the
//! `Failed` event's `error.message`), never on the internal pure `redact_secrets`
//! helper. Mutating either reporting outlet to drop `redact_secrets(...)` must
//! turn the corresponding test red.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aether_plugin_sdk::{
    current_platform_key, Budget, Init, LogLevel, PluginEvent, PluginManifest, PluginProcess,
    TaskPaths, TaskSpec, API_VERSION,
};

/// Canary that the mock API embeds in its error body. It is deliberately
/// different from the access token used to authenticate the request, so a
/// leak can only come from the error text that the outlets must redact.
const SECRET: &str = "SECRET_LEAK_CANARY_7d2b";
const TOKEN: &str = "test-token";

// Both tests live in this one integration-test binary (its own process), so
// the process-wide BAIDU_* env used by probe is isolated from other test
// binaries. Serialize the two tests here so they cannot race each other.
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct ErrorServer {
    addr: SocketAddr,
}

/// Mock the official-API endpoint: always answer with an error JSON whose
/// message contains `access_token=<SECRET>`. `resolve` takes its `errno != 0`
/// branch and formats the raw JSON into the error string handed to the probe /
/// Failed outlets.
fn start_error_server() -> ErrorServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            thread::spawn(move || serve_error(&mut stream));
        }
    });
    ErrorServer { addr }
}

fn serve_error(stream: &mut TcpStream) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 2048];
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
    let body = format!("{{\"errno\":31000,\"msg\":\"invalid access_token={SECRET} in request\"}}");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
        "aether-baidu-redact-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest() -> PluginManifest {
    let mut manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "id": "baidupan",
        "name": "Baidu plugin",
        "version": "0.1.0",
        "api": API_VERSION,
        "protocols": ["baidupan"],
        "capabilities": ["network", "filesystem:task"],
        "executable": {}
    }))
    .unwrap();
    manifest
        .executable
        .insert(current_platform_key().into(), "unused".into());
    manifest
}

fn init(data_dir: &Path) -> Init {
    Init {
        network: None,
        host_version: "0.2.0".into(),
        data_dir: data_dir.to_string_lossy().into_owned(),
        log_level: LogLevel::Debug,
        proxy: None,
        limits: Default::default(),
    }
}

fn executable() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aether-plugin-baidupan"))
}

/// Probe reason outlet (src/lib.rs:112): a resolve failure whose error text
/// carries `access_token=<SECRET>` must be redacted before it reaches the host.
#[test]
fn probe_reason_redacts_credential_from_resolve_error() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = start_error_server();
    let root = temp_dir("probe");
    std::env::set_var("BAIDU_ACCESS_TOKEN", TOKEN);
    std::env::set_var("BAIDU_API_BASE", format!("http://{}/api", server.addr));

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    let probe = plugin.probe("baidupan://123456").unwrap();
    let reason = probe
        .reason
        .expect("resolve failure should surface a probe reason");

    assert!(
        !reason.contains(SECRET),
        "probe reason leaked the credential: {reason}"
    );
    assert!(
        reason.contains("REDACTED"),
        "probe reason lost the redaction marker: {reason}"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// Failed event outlet (src/lib.rs:189): a Start whose resolve fails with a
/// credential-bearing error string must emit a `PluginEvent::Failed` whose
/// `error.message` is redacted before it reaches the host.
#[test]
fn failed_event_redacts_credential_from_resolve_error() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = start_error_server();
    let root = temp_dir("failed");
    let api = format!("http://{}/api", server.addr);

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin
        .start_task(
            TaskSpec {
                task_id: "task-redact".into(),
                url: "baidupan://123456".into(),
                filename: None,
                settings: serde_json::json!({
                    "access_token": TOKEN,
                    "api_base": api,
                }),
                plugin_state: None,
                expected_size: None,
                checksum: None,
                proxy: None,
            },
            TaskPaths {
                staging: root.join("staging"),
                final_dir: root.join("final"),
            },
            Budget::default(),
        )
        .unwrap();

    let mut message: Option<String> = None;
    for _ in 0..50 {
        match plugin.recv_event(Duration::from_secs(2)).unwrap() {
            PluginEvent::Failed { task_id, error } if task_id == "task-redact" => {
                message = Some(error.message);
                break;
            }
            _ => {}
        }
    }
    let message = message.expect("expected a Failed event from the resolve error");

    assert!(
        !message.contains(SECRET),
        "Failed event leaked the credential: {message}"
    );
    assert!(
        message.contains("REDACTED"),
        "Failed event lost the redaction marker: {message}"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}
