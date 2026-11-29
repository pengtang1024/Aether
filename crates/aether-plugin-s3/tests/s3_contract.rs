//! S3 plugin test against a local unsigned object server.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_plugin_sdk::checksum::sha256_bytes;
use aether_plugin_sdk::{
    current_platform_key, Budget, Checksum, ChecksumAlgorithm, Init, LogLevel, PluginEvent,
    PluginManifest, PluginProcess, ProxyConfig, TaskPaths, TaskSpec, API_VERSION,
};

const FILE_SIZE: usize = 128 * 1024;
const MULTIPART_SIZE: usize = 6 * 1024 * 1024 + 4096;
const RESUME_SIZE: usize = 10 * 1024 * 1024 + 13;
const CANCEL_SIZE: usize = 24 * 1024 * 1024;

fn test_data() -> Vec<u8> {
    (0..FILE_SIZE).map(|index| (index % 223) as u8).collect()
}

fn patterned(size: usize) -> Vec<u8> {
    (0..size).map(|index| (index % 251) as u8).collect()
}

const STATE_FILE: &str = ".aether-s3-state.json";

struct TestServer {
    addr: SocketAddr,
    authorizations: Arc<Mutex<Vec<String>>>,
    /// `(start, end_exclusive)` for every ranged GET.
    range_requests: Arc<Mutex<Vec<(usize, usize)>>>,
    requests: Arc<AtomicUsize>,
    /// Request targets as received. Through a forward proxy these are
    /// absolute URLs, which proves the proxy was actually used.
    targets: Arc<Mutex<Vec<String>>>,
    /// Mutable object body: lets a test replace the served bytes at the same
    /// URL to simulate a same-size remote replacement.
    data: Arc<Mutex<Vec<u8>>>,
    /// Cached opaque ETag for the current body. Computed once on setup/swap so
    /// serving a HEAD never hashes the body on the request path.
    etag: Arc<Mutex<String>>,
}

impl TestServer {
    fn swap_data(&self, data: Vec<u8>) {
        *self.etag.lock().unwrap() = TestServer::etag(&data);
        *self.data.lock().unwrap() = data;
    }

    /// The mock returns an opaque ETag derived from the current bytes, so a
    /// data swap also changes the token returned by HEAD.
    fn etag(data: &[u8]) -> String {
        format!("\"{}\"", sha256_bytes(data))
    }
}

fn write_state(staging: &Path, value: serde_json::Value) {
    fs::write(staging.join(STATE_FILE), value.to_string()).unwrap();
}

fn state_for(addr: SocketAddr, etag: Option<&str>, size: usize) -> serde_json::Value {
    serde_json::json!({
        "url": format!("http://{addr}/bucket/path/file.bin"),
        "etag": etag,
        "size": size,
        "filename": "file.bin",
    })
}

fn start_server(data: Vec<u8>) -> TestServer {
    start_server_with(data, Duration::ZERO)
}

fn start_server_with(data: Vec<u8>, delay: Duration) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let etag_value = TestServer::etag(&data);
    let data = Arc::new(Mutex::new(data));
    let etag = Arc::new(Mutex::new(etag_value));
    let authorizations = Arc::new(Mutex::new(Vec::new()));
    let range_requests = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::new(AtomicUsize::new(0));
    let targets = Arc::new(Mutex::new(Vec::new()));
    let auths = authorizations.clone();
    let ranges = range_requests.clone();
    let count = requests.clone();
    let server_targets = targets.clone();
    let server_data = data.clone();
    let server_etag = etag.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let data = server_data.clone();
            let etag = server_etag.clone();
            let auths = auths.clone();
            let ranges = ranges.clone();
            let count = count.clone();
            let targets = server_targets.clone();
            thread::spawn(move || {
                handle(
                    stream, &data, &etag, &auths, &ranges, &count, &targets, delay,
                )
            });
        }
    });
    TestServer {
        addr,
        authorizations,
        range_requests,
        requests,
        targets,
        data,
        etag,
    }
}

fn handle(
    mut stream: TcpStream,
    data: &Mutex<Vec<u8>>,
    etag: &Mutex<String>,
    auths: &Mutex<Vec<String>>,
    ranges: &Mutex<Vec<(usize, usize)>>,
    requests: &AtomicUsize,
    targets: &Mutex<Vec<String>>,
    delay: Duration,
) {
    requests.fetch_add(1, Ordering::SeqCst);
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
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    targets.lock().unwrap().push(target);
    let mut range = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("range") {
                range = value.trim().strip_prefix("bytes=");
            }
            if name.eq_ignore_ascii_case("authorization") {
                auths.lock().unwrap().push(value.trim().to_string());
            }
        }
    }

    let data = data.lock().unwrap();
    let (status, body, content_range) = if let Some(range) = range {
        let (start, end) = range.split_once('-').unwrap_or(("0", ""));
        let start: usize = start.parse().unwrap_or(0);
        let end = end
            .parse::<usize>()
            .unwrap_or(data.len() - 1)
            .min(data.len() - 1);
        if start > end || start >= data.len() {
            ("416 Range Not Satisfiable", Vec::new(), None)
        } else {
            ranges.lock().unwrap().push((start, end + 1));
            (
                "206 Partial Content",
                data[start..=end].to_vec(),
                Some(format!("bytes {start}-{end}/{}", data.len())),
            )
        }
    } else {
        ("200 OK", data.to_vec(), None)
    };

    let body_len = if method == "HEAD" {
        data.len()
    } else {
        body.len()
    };
    let etag = etag.lock().unwrap().clone();
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {body_len}\r\nContent-Type: application/octet-stream\r\nETag: {etag}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n"
    );
    if let Some(content_range) = content_range {
        response.push_str(&format!("Content-Range: {content_range}\r\n"));
    }
    response.push_str("\r\n");
    let _ = stream.write_all(response.as_bytes());
    if method != "HEAD" {
        if delay.is_zero() {
            let _ = stream.write_all(&body);
        } else {
            // Slow drip so a cancel can land while the body is in flight.
            for chunk in body.chunks(32 * 1024) {
                if stream.write_all(chunk).is_err() {
                    return;
                }
                thread::sleep(delay);
            }
        }
    }
    let _ = stream.flush();
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("aether-s3-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest() -> PluginManifest {
    let mut manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "id": "s3",
        "name": "S3 plugin",
        "version": "0.1.0",
        "api": API_VERSION,
        "protocols": ["s3"],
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
    init_with_proxy(data_dir, None)
}

fn init_with_proxy(data_dir: &Path, proxy: Option<ProxyConfig>) -> Init {
    Init {
        network: None,
        host_version: "0.2.0".into(),
        data_dir: data_dir.to_string_lossy().into_owned(),
        log_level: LogLevel::Debug,
        proxy,
        limits: Default::default(),
    }
}

fn executable() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aether-plugin-s3"))
}

fn settings(addr: SocketAddr) -> serde_json::Value {
    serde_json::json!({
        "access_key": "AKIDEXAMPLE",
        "secret_key": "secret",
        "region": "us-east-1",
        "endpoint": format!("http://{addr}"),
        "path_style": true
    })
}

fn task_spec(task_id: &str, url: &str, addr: SocketAddr, checksum: Option<&[u8]>) -> TaskSpec {
    task_spec_with_proxy(task_id, url, addr, checksum, None)
}

fn task_spec_with_proxy(
    task_id: &str,
    url: &str,
    addr: SocketAddr,
    checksum: Option<&[u8]>,
    proxy: Option<ProxyConfig>,
) -> TaskSpec {
    TaskSpec {
        task_id: task_id.into(),
        url: url.into(),
        filename: None,
        settings: settings(addr),
        plugin_state: None,
        expected_size: None,
        checksum: checksum.map(|data| Checksum {
            algorithm: ChecksumAlgorithm::Sha256,
            value: sha256_bytes(data),
        }),
        proxy,
    }
}

fn task_paths(staging: &Path) -> TaskPaths {
    TaskPaths {
        staging: staging.to_path_buf(),
        final_dir: PathBuf::from("/tmp/aether-final"),
    }
}

fn wait_for_completion(plugin: &mut PluginProcess, task_id: &str) {
    wait_for_completion_with_logs(plugin, task_id);
}

/// Same as `wait_for_completion`, but keeps the Warn log messages emitted by
/// the plugin so tests can assert that an unsafe resume was discarded.
fn wait_for_completion_with_logs(plugin: &mut PluginProcess, task_id: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    for _ in 0..200 {
        match plugin.recv_event(Duration::from_secs(2)) {
            Ok(PluginEvent::Completed { task_id: id, .. }) if id == task_id => return warnings,
            Ok(PluginEvent::Failed { task_id: id, error }) if id == task_id => {
                panic!("task failed: {error:?}")
            }
            Ok(PluginEvent::Log {
                level: LogLevel::Warn,
                message,
                ..
            }) => warnings.push(message),
            Ok(_) => {}
            Err(error) => panic!("event error: {error:?}"),
        }
    }
    panic!("task {task_id} did not complete");
}

fn proxy_config(addr: SocketAddr) -> ProxyConfig {
    ProxyConfig::parse(&format!("http://{addr}")).unwrap()
}

/// `on_command(Probe)` builds its S3 config from an empty settings object, so
/// credentials/endpoint come from the `AWS_*` environment. Set them once for
/// all proxy tests: downloads pass explicit settings and are unaffected.
const PROXY_ENDPOINT: &str = "http://aether-s3-proxy-test.invalid:9000";

fn enable_probe_env() {
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret");
    std::env::set_var("AWS_REGION", "us-east-1");
    std::env::set_var("AWS_ENDPOINT_URL", PROXY_ENDPOINT);
}

fn assert_absolute_targets(server: &TestServer, label: &str) {
    let targets = server.targets.lock().unwrap().clone();
    assert!(!targets.is_empty(), "{label} proxy saw no requests");
    assert!(
        targets
            .iter()
            .all(|target| target == &format!("{PROXY_ENDPOINT}/bucket/path/file.bin")),
        "{label}: expected absolute-form proxy targets, got {targets:?}"
    );
}

/// A forward proxy sees absolute-form request targets; the endpoint host is
/// deliberately unresolvable, so the only way this test can pass is through
/// the proxy. Verify both the Probe (HEAD) and the download (GET) take that
/// route and keep the SigV4 Authorization header.
#[test]
fn probes_and_downloads_through_init_proxy() {
    enable_probe_env();
    let data = test_data();
    let proxy = start_server(data.clone());
    let root = temp_dir("init-proxy");
    let url = "s3://bucket/path/file.bin";
    let mut settings = settings(proxy.addr);
    settings["endpoint"] = serde_json::json!(PROXY_ENDPOINT);

    let mut plugin = PluginProcess::spawn(
        manifest(),
        &executable(),
        init_with_proxy(&root, Some(proxy_config(proxy.addr))),
    )
    .unwrap();
    let probe = plugin.probe(url).unwrap();
    assert!(
        probe.supported && probe.reason.is_none(),
        "Init-proxy probe failed: {probe:?}"
    );

    let staging = root.join("staging");
    let mut task = task_spec("task-init-proxy", url, proxy.addr, Some(&data));
    task.settings = settings;
    plugin
        .start_task(task, task_paths(&staging), Budget::default())
        .unwrap();
    wait_for_completion(&mut plugin, "task-init-proxy");

    assert_eq!(fs::read(staging.join("file.bin")).unwrap(), data);
    assert_absolute_targets(&proxy, "Init proxy");
    let auths = proxy.authorizations.lock().unwrap();
    assert!(
        auths
            .iter()
            .any(|auth| auth.contains("Credential=AKIDEXAMPLE")),
        "SigV4 Authorization header missing through Init proxy: {auths:?}"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// The Host resolves a per-task (PAC) proxy for this input; it must be used
/// for Probe and download even when Init carries no proxy at all.
#[test]
fn probes_and_downloads_through_task_proxy() {
    enable_probe_env();
    let data = test_data();
    let proxy = start_server(data.clone());
    let root = temp_dir("task-proxy");
    let url = "s3://bucket/path/file.bin";
    let task_proxy = Some(proxy_config(proxy.addr));
    let mut settings = settings(proxy.addr);
    settings["endpoint"] = serde_json::json!(PROXY_ENDPOINT);

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    let probe = plugin.probe_with_proxy(url, task_proxy.clone()).unwrap();
    assert!(
        probe.supported && probe.reason.is_none(),
        "task-proxy probe failed: {probe:?}"
    );

    let staging = root.join("staging");
    let mut task =
        task_spec_with_proxy("task-task-proxy", url, proxy.addr, Some(&data), task_proxy);
    task.settings = settings;
    plugin
        .start_task(task, task_paths(&staging), Budget::default())
        .unwrap();
    wait_for_completion(&mut plugin, "task-task-proxy");

    assert_eq!(fs::read(staging.join("file.bin")).unwrap(), data);
    assert_absolute_targets(&proxy, "task proxy");
    let auths = proxy.authorizations.lock().unwrap();
    assert!(
        auths
            .iter()
            .any(|auth| auth.contains("Credential=AKIDEXAMPLE")),
        "SigV4 Authorization header missing through task proxy: {auths:?}"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// A Host-resolved task proxy wins over a dead Init proxy: if the plugin
/// still used Init.proxy, both probe and download would fail to connect.
#[test]
fn task_proxy_overrides_a_dead_init_proxy() {
    enable_probe_env();
    let data = test_data();
    let proxy = start_server(data.clone());
    let root = temp_dir("proxy-precedence");
    let url = "s3://bucket/path/file.bin";
    let task_proxy = Some(proxy_config(proxy.addr));
    let dead = SocketAddr::from(([127, 0, 0, 1], 1));
    let mut settings = settings(dead);
    settings["endpoint"] = serde_json::json!(PROXY_ENDPOINT);

    let mut plugin = PluginProcess::spawn(
        manifest(),
        &executable(),
        init_with_proxy(&root, Some(proxy_config(dead))),
    )
    .unwrap();
    let probe = plugin.probe_with_proxy(url, task_proxy.clone()).unwrap();
    assert!(
        probe.supported && probe.reason.is_none(),
        "task proxy did not override dead Init proxy: {probe:?}"
    );

    let staging = root.join("staging");
    let mut task = task_spec_with_proxy("task-precedence", url, dead, Some(&data), task_proxy);
    task.settings = settings;
    plugin
        .start_task(task, task_paths(&staging), Budget::default())
        .unwrap();
    wait_for_completion(&mut plugin, "task-precedence");

    assert_eq!(fs::read(staging.join("file.bin")).unwrap(), data);
    assert_absolute_targets(&proxy, "precedence task proxy");

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

#[test]
fn manifest_file_is_valid() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.json");
    let manifest = PluginManifest::from_path(&path).unwrap();
    manifest.validate().unwrap();
}

#[test]
fn downloads_s3_object_with_sigv4_headers() {
    let data = test_data();
    let server = start_server(data.clone());
    let root = temp_dir("download");
    let url = "s3://bucket/path/file.bin".to_string();

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    let probe = plugin.probe(&url).unwrap();
    assert!(probe.supported);

    let staging = root.join("staging");
    plugin
        .start_task(
            task_spec("task-1", &url, server.addr, Some(&data)),
            task_paths(&staging),
            Budget::default(),
        )
        .unwrap();

    wait_for_completion(&mut plugin, "task-1");
    assert_eq!(fs::read(staging.join("file.bin")).unwrap(), data);
    let auths = server.authorizations.lock().unwrap();
    assert!(!auths.is_empty());
    assert!(auths
        .iter()
        .all(|auth| auth.contains("Credential=AKIDEXAMPLE")));

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

#[test]
fn downloads_large_object_with_concurrent_ranges() {
    let data = patterned(MULTIPART_SIZE);
    let server = start_server(data.clone());
    let root = temp_dir("multipart");
    let url = "s3://bucket/path/file.bin";

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    let staging = root.join("staging");
    plugin
        .start_task(
            task_spec("task-multipart", url, server.addr, Some(&data)),
            task_paths(&staging),
            Budget {
                connections: 4,
                ..Default::default()
            },
        )
        .unwrap();

    wait_for_completion(&mut plugin, "task-multipart");
    assert_eq!(fs::read(staging.join("file.bin")).unwrap(), data);

    let ranges = server.range_requests.lock().unwrap().clone();
    assert!(
        ranges.len() >= 2,
        "expected multiple ranged GETs, got {ranges:?}"
    );
    let mut sorted = ranges.clone();
    sorted.sort_unstable();
    let mut expected_start = 0;
    for (start, end) in &sorted {
        assert_eq!(*start, expected_start, "range gap in {sorted:?}");
        expected_start = *end;
    }
    assert_eq!(
        expected_start,
        data.len(),
        "ranges did not cover the object"
    );
    assert!(server.requests.load(Ordering::SeqCst) > ranges.len());

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

#[test]
fn resume_requests_only_missing_ranges() {
    let data = patterned(RESUME_SIZE);
    let server = start_server(data.clone());
    let root = temp_dir("resume");
    let url = "s3://bucket/path/file.bin";
    let staging = root.join("staging");
    fs::create_dir_all(&staging).unwrap();
    let prefix = 2 * 1024 * 1024 + 7;
    fs::write(staging.join("file.bin"), &data[..prefix]).unwrap();
    write_state(
        &staging,
        state_for(server.addr, Some(&TestServer::etag(&data)), data.len()),
    );

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin
        .start_task(
            task_spec("task-resume", url, server.addr, Some(&data)),
            task_paths(&staging),
            Budget {
                connections: 4,
                ..Default::default()
            },
        )
        .unwrap();

    wait_for_completion(&mut plugin, "task-resume");
    assert_eq!(fs::read(staging.join("file.bin")).unwrap(), data);

    let ranges = server.range_requests.lock().unwrap().clone();
    assert!(!ranges.is_empty(), "resume sent no ranged GETs");
    assert!(
        ranges.iter().all(|(start, _)| *start >= prefix),
        "resume re-requested completed bytes: {ranges:?}"
    );
    let covered: usize = ranges.iter().map(|(start, end)| end - start).sum();
    assert_eq!(covered, data.len() - prefix, "resume coverage: {ranges:?}");

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// A same-size object replacement changes the ETag. The staged prefix belongs
/// to the old object, so resuming from its length would splice old and new
/// bytes. The plugin must discard the prefix and re-download from byte zero.
#[test]
fn same_size_etag_change_redownloads_from_zero() {
    let a = patterned(RESUME_SIZE);
    let b: Vec<u8> = a.iter().map(|byte| byte.wrapping_add(1)).collect();
    assert_eq!(a.len(), b.len());
    assert_ne!(a, b);
    assert_ne!(a[..64], b[..64]);

    let server = start_server(a.clone());
    let root = temp_dir("etag-change");
    let url = "s3://bucket/path/file.bin";
    let staging = root.join("staging");
    fs::create_dir_all(&staging).unwrap();
    let prefix = 2 * 1024 * 1024 + 7;
    fs::write(staging.join("file.bin"), &a[..prefix]).unwrap();
    write_state(
        &staging,
        state_for(server.addr, Some(&TestServer::etag(&a)), a.len()),
    );
    // Remote object replaced in place with a different payload of the same
    // length; the HEAD ETag now differs from the one in the old state.
    server.swap_data(b.clone());

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin
        .start_task(
            task_spec("task-etag-change", url, server.addr, None),
            task_paths(&staging),
            Budget {
                connections: 4,
                ..Default::default()
            },
        )
        .unwrap();

    let warnings = wait_for_completion_with_logs(&mut plugin, "task-etag-change");
    assert_eq!(
        fs::read(staging.join("file.bin")).unwrap(),
        b,
        "result must be the new object, not old bytes spliced with new"
    );
    let ranges = server.range_requests.lock().unwrap().clone();
    assert!(!ranges.is_empty(), "expected ranged GETs");
    assert!(
        ranges.iter().any(|(start, _)| *start == 0),
        "resume must restart from byte zero, got {ranges:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|message| message.contains("resume") && message.contains("ETag")),
        "expected a Warn log about discarding stale ETag resume, got {warnings:?}"
    );
    assert!(
        !staging.join(STATE_FILE).exists(),
        "stale resume state must be cleared"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// An ETag that stays the same must keep the existing resume behaviour.
/// This guards against an over-eager reset that always re-downloads.
#[test]
fn unchanged_etag_keeps_resuming_from_staged_prefix() {
    let data = patterned(RESUME_SIZE);
    let server = start_server(data.clone());
    let root = temp_dir("etag-same");
    let url = "s3://bucket/path/file.bin";
    let staging = root.join("staging");
    fs::create_dir_all(&staging).unwrap();
    let prefix = 2 * 1024 * 1024 + 7;
    fs::write(staging.join("file.bin"), &data[..prefix]).unwrap();
    write_state(
        &staging,
        state_for(server.addr, Some(&TestServer::etag(&data)), data.len()),
    );

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin
        .start_task(
            task_spec("task-etag-same", url, server.addr, None),
            task_paths(&staging),
            Budget {
                connections: 4,
                ..Default::default()
            },
        )
        .unwrap();

    wait_for_completion(&mut plugin, "task-etag-same");
    assert_eq!(fs::read(staging.join("file.bin")).unwrap(), data);
    let ranges = server.range_requests.lock().unwrap().clone();
    assert!(
        ranges.iter().all(|(start, _)| *start >= prefix),
        "unchanged ETag must still resume from the prefix: {ranges:?}"
    );
    assert!(
        ranges.iter().all(|(start, _)| *start > 0),
        "unchanged ETag must not re-request byte zero: {ranges:?}"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

/// A legacy state file without the ETag token cannot be verified, so the
/// plugin must safely fall back to a full download without panicking.
#[test]
fn state_without_etag_falls_back_to_full_download() {
    let data = patterned(RESUME_SIZE);
    let server = start_server(data.clone());
    let root = temp_dir("legacy-state");
    let url = "s3://bucket/path/file.bin";
    let staging = root.join("staging");
    fs::create_dir_all(&staging).unwrap();
    let prefix = 2 * 1024 * 1024 + 7;
    fs::write(staging.join("file.bin"), &data[..prefix]).unwrap();
    // No "etag" field in this state file.
    write_state(
        &staging,
        serde_json::json!({
            "url": format!("http://{}/bucket/path/file.bin", server.addr),
            "size": data.len(),
            "filename": "file.bin",
        }),
    );

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin
        .start_task(
            task_spec("task-legacy-state", url, server.addr, None),
            task_paths(&staging),
            Budget {
                connections: 4,
                ..Default::default()
            },
        )
        .unwrap();

    let warnings = wait_for_completion_with_logs(&mut plugin, "task-legacy-state");
    assert_eq!(fs::read(staging.join("file.bin")).unwrap(), data);
    let ranges = server.range_requests.lock().unwrap().clone();
    assert!(
        ranges.iter().any(|(start, _)| *start == 0),
        "state without ETag must not resume: {ranges:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|message| message.contains("resume") && message.contains("ETag")),
        "expected a Warn log about unverifiable ETag, got {warnings:?}"
    );

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}

#[test]
fn cancel_stops_ranged_downloads_without_completing() {
    let data = patterned(CANCEL_SIZE);
    let server = start_server_with(data.clone(), Duration::from_millis(4));
    let root = temp_dir("cancel");
    let url = "s3://bucket/path/file.bin";
    let staging = root.join("staging");

    let mut plugin = PluginProcess::spawn(manifest(), &executable(), init(&root)).unwrap();
    plugin
        .start_task(
            task_spec("task-cancel", url, server.addr, None),
            task_paths(&staging),
            Budget {
                connections: 4,
                ..Default::default()
            },
        )
        .unwrap();

    let mut saw_progress = false;
    let progress_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < progress_deadline {
        match plugin.recv_event(Duration::from_millis(200)) {
            Ok(PluginEvent::Progress { task_id, .. }) if task_id == "task-cancel" => {
                saw_progress = true;
                break;
            }
            Ok(_) => {}
            Err(error) => panic!("event error: {error:?}"),
        }
    }
    assert!(saw_progress, "no progress before cancel");
    plugin.cancel("task-cancel").unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut completed = false;
    while Instant::now() < deadline {
        match plugin.recv_event(Duration::from_millis(200)) {
            Ok(PluginEvent::Completed { task_id, .. }) if task_id == "task-cancel" => {
                completed = true;
                break;
            }
            Ok(PluginEvent::Failed { task_id, error }) if task_id == "task-cancel" => {
                panic!("canceled task reported failure: {error:?}")
            }
            Ok(_) | Err(_) => {}
        }
    }
    assert!(!completed, "task completed after cancel");
    assert!(staging.join("file.bin").exists());

    let after_cancel = server.requests.load(Ordering::SeqCst);
    thread::sleep(Duration::from_millis(700));
    assert_eq!(
        server.requests.load(Ordering::SeqCst),
        after_cancel,
        "canceled task kept issuing requests"
    );

    // The plugin loop is still healthy after the worker stopped.
    let probe = plugin.probe(url).unwrap();
    assert!(probe.supported);

    plugin.shutdown().unwrap();
    fs::remove_dir_all(root).ok();
}
