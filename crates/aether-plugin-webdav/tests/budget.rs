//! Protocol-level regression for the deferred `SetBudget` defect (storage #5).
//!
//! The daemon supplies a `Budget` with `Start` and may retune `download_bps`
//! later with `SetBudget`. WebDAV used to discard the Start budget and had an
//! empty `SetBudget` arm, so neither had any effect on the live download.
//!
//! This test drives the plugin through the real SDK process protocol
//! (`PluginProcess` + host command frames) against a loopback WebDAV server —
//! no external network. Value-level assertions (the shared `Arc<Mutex<Budget>>`
//! write-through) live as inline tests in `lib.rs`, mirroring the HTTP engine's
//! own throttle unit test for the token-bucket mechanics.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_plugin_sdk::{
    current_platform_key, Budget, Init, LogLevel, PluginEvent, PluginManifest, PluginProcess,
    SdkError, TaskPaths, TaskSpec, API_VERSION,
};

const TASK_ID: &str = "budget-task";
const FILE_SIZE: usize = 256 * 1024;
const ETAG: &str = "\"budget-etag\"";

fn test_data() -> Vec<u8> {
    (0..FILE_SIZE).map(|index| (index % 251) as u8).collect()
}

struct TestServer {
    addr: SocketAddr,
}

fn start_server(data: Vec<u8>) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let data = Arc::new(data);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let data = data.clone();
            thread::spawn(move || handle(stream, &data));
        }
    });
    TestServer { addr }
}

fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        request.extend_from_slice(&buffer[..read]);
        let Some(position) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..position]).to_string();
        let content_length = headers
            .lines()
            .skip(1)
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while request.len() < position + 4 + content_length {
            let read = stream.read(&mut buffer).ok()?;
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        return Some(headers);
    }
}

fn handle(mut stream: TcpStream, data: &[u8]) {
    let Some(headers) = read_request(&mut stream) else {
        return;
    };
    let mut lines = headers.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let mut range = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("range") {
                range = value.trim().strip_prefix("bytes=").map(ToOwned::to_owned);
            }
        }
    }

    if method == "PROPFIND" {
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/files/file.bin</D:href>
    <D:propstat>
      <D:prop>
        <D:getcontentlength>{FILE_SIZE}</D:getcontentlength>
        <D:getetag>{ETAG}</D:getetag>
        <D:resourcetype></D:resourcetype>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
        );
        let response = format!(
            "HTTP/1.1 207 Multi-Status\r\nContent-Length: {}\r\nContent-Type: application/xml; charset=utf-8\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.write_all(body.as_bytes());
        let _ = stream.flush();
        return;
    }

    let (status, body, content_range) = if let Some(range) = range.as_deref() {
        let (start, end) = range.split_once('-').unwrap_or(("0", ""));
        let start: usize = start.parse().unwrap_or(0);
        let end: usize = end.parse().unwrap_or(data.len() - 1).min(data.len() - 1);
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
        "HTTP/1.1 {status}\r\nContent-Length: {body_len}\r\nContent-Type: application/octet-stream\r\nETag: {ETAG}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n"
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

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-webdav-budget-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest() -> PluginManifest {
    let mut manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "id": "webdav",
        "name": "WebDAV plugin",
        "version": "0.1.0",
        "api": API_VERSION,
        "protocols": ["webdav"],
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
        log_level: LogLevel::Info,
        proxy: None,
        limits: Default::default(),
    }
}

fn executable() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aether-plugin-webdav"))
}

fn budget(download_bps: u64) -> Budget {
    Budget {
        connections: 1,
        per_host_connections: 1,
        download_bps,
        upload_bps: 0,
    }
}

/// Drive one task through the real SDK process protocol. The Start budget is
/// deliberately low: with the fix, the worker reads it every chunk and the
/// download is throttled; the old code passed `Budget::default()` (unlimited)
/// so the whole file finished almost instantly. A later `SetBudget` to zero
/// (unlimited) must write through the shared budget so the remaining bytes
/// finish fast; the old empty `SetBudget` arm left the limit untouched.
#[test]
fn set_budget_retunes_the_live_download_over_protocol() {
    let data = test_data();
    let server = start_server(data.clone());
    let root = temp_dir("live");
    let url = format!("webdav://127.0.0.1:{}/files/file.bin", server.addr.port());
    let staging = root.join("staging");

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin
        .start_task(
            TaskSpec {
                task_id: TASK_ID.into(),
                url,
                filename: None,
                settings: serde_json::json!({}),
                plugin_state: None,
                expected_size: None,
                checksum: None,
                proxy: None,
            },
            TaskPaths {
                staging: staging.clone(),
                final_dir: root.join("final"),
            },
            // ~20 KB/s: throttled download of 256 KB takes several seconds.
            budget(20_000),
        )
        .unwrap();

    // Phase 1: the daemon's Start budget must be honored, so the throttled
    // download must NOT finish within 2 seconds (loopback unlimited finishes
    // in well under a second).
    let started = Instant::now();
    let mut early_completed = false;
    while started.elapsed() < Duration::from_secs(2) {
        match plugin.recv_event(Duration::from_millis(200)) {
            Ok(PluginEvent::Completed { task_id, .. }) if task_id == TASK_ID => {
                early_completed = true;
                break;
            }
            Ok(PluginEvent::Failed { task_id, error }) if task_id == TASK_ID => {
                panic!("task failed before SetBudget: {error:?}")
            }
            Ok(_) => {}
            Err(SdkError::Timeout(_)) => {}
            Err(error) => panic!("recv during phase 1: {error:?}"),
        }
    }
    assert!(
        !early_completed,
        "Start budget was ignored: the download was not throttled"
    );

    // Phase 2: raise the limit to unlimited at runtime. The worker must see
    // the new value through the shared budget and finish promptly.
    plugin.set_budget(TASK_ID, budget(0)).unwrap();
    let raised = Instant::now();
    let mut completed = false;
    while raised.elapsed() < Duration::from_secs(10) {
        match plugin.recv_event(Duration::from_millis(200)) {
            Ok(PluginEvent::Completed { task_id, .. }) if task_id == TASK_ID => {
                completed = true;
                break;
            }
            Ok(PluginEvent::Failed { task_id, error }) if task_id == TASK_ID => {
                panic!("task failed after SetBudget: {error:?}")
            }
            Ok(_) => {}
            Err(SdkError::Timeout(_)) => {}
            Err(error) => panic!("recv during phase 2: {error:?}"),
        }
    }
    assert!(
        completed,
        "SetBudget to unlimited did not retune the live download"
    );
    assert_eq!(fs::read(staging.join("file.bin")).unwrap(), data);

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}
