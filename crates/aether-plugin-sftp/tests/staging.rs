//! Regression tests for SFTP staging cleanup and bounded connect attempts.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_plugin_sdk::{current_platform_key, Init, LogLevel, PluginManifest, PluginProcess};
use aether_plugin_sftp::sftp::{
    cleanup_staging_on_checksum_failure, connect_with_timeout, SftpError,
};

fn temp_dir(label: &str) -> PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "aether-sftp-{label}-{}-{unique}",
        std::process::id()
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

/// A checksum mismatch must leave no resumable staging file behind: otherwise
/// a retry seeks to EOF, re-hashes the same bad bytes and fails instantly.
#[test]
fn checksum_failure_cleanup_removes_corrupt_staging_file() {
    let root = temp_dir("checksum-cleanup");
    let staging = root.join("staging");
    fs::create_dir_all(&staging).unwrap();
    let file_path = staging.join("bad.bin");
    fs::write(&file_path, b"corrupt staged bytes").unwrap();

    cleanup_staging_on_checksum_failure(&file_path).unwrap();

    assert!(!file_path.exists(), "corrupt staging file must be deleted");
    // Idempotent: a second cleanup (e.g. two failure branches) must not error.
    cleanup_staging_on_checksum_failure(&file_path).unwrap();

    fs::remove_dir_all(root).unwrap();
}

/// The helper must not fail when the file is already gone.
#[test]
fn checksum_failure_cleanup_is_idempotent() {
    let root = temp_dir("checksum-scope");
    let missing = root.join("never-created.bin");
    cleanup_staging_on_checksum_failure(&missing).unwrap();
    assert!(!missing.exists());
    fs::remove_dir_all(root).unwrap();
}

/// A connect to a closed loopback port must return Err quickly (RST) instead
/// of blocking. The assertion is deliberately coarse so it is not flaky.
#[test]
fn connect_to_unreachable_port_returns_error_quickly() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener); // nothing is listening now

    let started = Instant::now();
    let result = connect_with_timeout("127.0.0.1", port);
    let elapsed = started.elapsed();

    assert!(
        result.is_err(),
        "expected connection failure, got {result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "connect took {elapsed:?}"
    );
}

/// DNS resolution failures should map to a dedicated error variant instead of
/// being reported as a generic I/O failure.
#[test]
fn unresolvable_host_maps_to_resolve_failed() {
    let error = connect_with_timeout("host.invalid", 22).unwrap_err();
    assert!(matches!(error, SftpError::ResolveFailed(_)), "{error:?}");
    assert!(error.to_string().contains("host.invalid"));
}

fn manifest() -> PluginManifest {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("plugin.json");
    let manifest = PluginManifest::from_path(&path).unwrap();
    assert_eq!(manifest.id, "sftp");
    let mut manifest = manifest;
    manifest
        .executable
        .insert(current_platform_key().into(), "unused".into());
    manifest
}

fn init(data_dir: &Path) -> Init {
    Init {
        host_version: "0.2.0".into(),
        data_dir: data_dir.to_string_lossy().into_owned(),
        log_level: LogLevel::Debug,
        proxy: None,
        limits: Default::default(),
        network: None,
    }
}

/// Integration proof: a probe against a black-holed address must fail within
/// the connect timeout instead of hanging the single-threaded command loop.
/// 10.255.255.1 is in the private 10/8 range: where the network routes it, the
/// connect hangs until the plugin's own 15 s connect timeout, which is longer
/// than the SDK's default 10 s probe deadline. Wait above that here — with the
/// default deadline a black-holed runner (CI) fails the probe for the wrong
/// reason instead of proving the command loop stayed responsive.
#[test]
fn probe_unreachable_host_does_not_hang_command_loop() {
    let root = temp_dir("probe-timeout");
    let mut plugin = PluginProcess::spawn(
        manifest(),
        &PathBuf::from(env!("CARGO_BIN_EXE_aether-plugin-sftp")),
        init(&root),
    )
    .unwrap();
    let url = "sftp://user:pass@10.255.255.1:22/file.bin".to_string();

    let started = Instant::now();
    let result = plugin.probe_with_proxy_timeout(&url, None, Duration::from_secs(25));
    let elapsed = started.elapsed();

    assert!(elapsed < Duration::from_secs(30), "probe took {elapsed:?}");
    assert!(result.is_ok(), "probe transport failed: {result:?}");
    let probe = result.unwrap();
    // `supported` means the sftp:// scheme was recognized; the connection
    // failure is reported through size=None plus a reason.
    assert!(
        probe.metadata.as_ref().and_then(|m| m.size).is_none(),
        "unreachable host must not report a size"
    );
    assert!(probe.reason.is_some(), "probe must report a failure reason");

    plugin.shutdown().ok();
    fs::remove_dir_all(root).ok();
}
