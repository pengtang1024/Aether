//! SSH host-key verification: deterministic pure-logic tests.
//!
//! These tests exercise the host-key decision layer directly (fingerprinting,
//! explicit pin matching, TOFU persistence, fail-closed semantics and settings
//! parsing) without needing a live SSH server or extra dev-dependencies.

use std::fs;

use aether_plugin_sdk::protocol::ErrorKind;
use aether_plugin_sftp::sftp::{
    fingerprint_from_raw_key, optional_text_setting, sha256_hex_fingerprint, verify_host_key,
    HostKeyVerification, KnownHostStore, PinConfig, AUTH_HOST_KEY_FINGERPRINT_SETTING,
};
use serde_json::json;

fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aether-sftp-hostkey-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn sftp_host_key_fingerprint_is_stable_lowercase_sha256_hex() {
    let key = b"test-host-key-bytes-0123456789";
    let first = fingerprint_from_raw_key(key);
    let second = fingerprint_from_raw_key(key);

    assert_eq!(first, second, "fingerprint must be deterministic");
    assert_eq!(first.len(), 64, "SHA-256 hex is 64 characters");
    assert!(
        first
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "fingerprint must be lowercase hex: {first}"
    );
    assert_eq!(first, sha256_hex_fingerprint(key));
    assert_ne!(first, fingerprint_from_raw_key(b"a-different-key"));
}

#[test]
fn sftp_host_key_pin_accepts_matching_fingerprint() {
    let dir = temp_dir("pin-match");
    let key = b"key-that-matches-the-pin";
    let expected = fingerprint_from_raw_key(key);
    let result = verify_host_key(
        Some(key.as_slice()),
        PinConfig::Pinned(&expected),
        &KnownHostStore::new(dir.join("known-hosts")),
        "example.test",
        22,
    );
    assert_eq!(
        result.unwrap(),
        HostKeyVerification::Trusted {
            fingerprint: expected
        }
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sftp_host_key_pin_mismatch_maps_to_remote_changed_error_with_both_fingerprints() {
    let dir = temp_dir("pin-mismatch");
    let actual_key = b"key-presented-by-the-server";
    let actual = fingerprint_from_raw_key(actual_key);
    let expected = fingerprint_from_raw_key(b"the-operator-pinned-key");
    let result = verify_host_key(
        Some(actual_key.as_slice()),
        PinConfig::Pinned(&expected),
        &KnownHostStore::new(dir.join("known-hosts")),
        "example.test",
        22,
    );
    let Err(error) = result else {
        panic!("a pin mismatch must fail closed");
    };
    let plugin_error = error.to_plugin_error();
    assert_eq!(plugin_error.kind, ErrorKind::RemoteChanged);
    assert!(
        plugin_error.message.contains(&expected),
        "message must show pinned fingerprint: {}",
        plugin_error.message
    );
    assert!(
        plugin_error.message.contains(&actual),
        "message must show actual fingerprint: {}",
        plugin_error.message
    );
    assert!(
        plugin_error.message.contains("sftp_host_key_fingerprint")
            || plugin_error.message.contains("sftp-known-hosts"),
        "message must include remediation guidance: {}",
        plugin_error.message
    );
    assert!(!plugin_error.message.contains("Internal"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sftp_known_hosts_first_use_records_then_verifies_and_detects_change() {
    let dir = temp_dir("tofu");
    let hosts_path = dir.join("sftp-known-hosts");
    let key1 = b"first-use-key";
    let fp1 = fingerprint_from_raw_key(key1);

    let first = verify_host_key(
        Some(key1.as_slice()),
        PinConfig::None,
        &KnownHostStore::new(&hosts_path),
        "example.test",
        2222,
    );
    assert_eq!(
        first.unwrap(),
        HostKeyVerification::FirstTrusted {
            fingerprint: fp1.clone()
        }
    );

    let second = verify_host_key(
        Some(key1.as_slice()),
        PinConfig::None,
        &KnownHostStore::new(&hosts_path),
        "example.test",
        2222,
    );
    assert_eq!(
        second.unwrap(),
        HostKeyVerification::Trusted {
            fingerprint: fp1.clone()
        }
    );

    let key2 = b"key-changed-by-attacker";
    let fp2 = fingerprint_from_raw_key(key2);
    let changed = verify_host_key(
        Some(key2.as_slice()),
        PinConfig::None,
        &KnownHostStore::new(&hosts_path),
        "example.test",
        2222,
    );
    let Err(error) = changed else {
        panic!("changed host key must fail closed");
    };
    let plugin_error = error.to_plugin_error();
    assert_eq!(plugin_error.kind, ErrorKind::RemoteChanged);
    assert!(
        plugin_error.message.contains(&fp1),
        "must show previously-trusted fingerprint: {}",
        plugin_error.message
    );
    assert!(
        plugin_error.message.contains(&fp2),
        "must show newly-presented fingerprint: {}",
        plugin_error.message
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&hosts_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "trust file must be 0600");
    }
    let contents = fs::read_to_string(&hosts_path).unwrap();
    assert!(
        contents.contains("[example.test]:2222"),
        "port-qualified entry: {contents}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sftp_host_key_check_failure_fails_closed() {
    let dir = temp_dir("fail-closed");
    let store = KnownHostStore::new(dir.join("known-hosts"));
    let missing = verify_host_key(None, PinConfig::None, &store, "example.test", 22);
    let Err(error) = missing else {
        panic!("missing host key must fail closed");
    };
    assert_eq!(error.to_plugin_error().kind, ErrorKind::RemoteChanged);
    assert!(
        !dir.join("known-hosts").exists(),
        "must not record a missing key"
    );

    // A corrupt trust file must be fail-closed, not silently trusted.
    let bad_path = dir.join("corrupt-hosts");
    // A single token with no key is an illegal known_hosts line to libssh2.
    fs::write(&bad_path, "garbageline\n").unwrap();
    let corrupt = verify_host_key(
        Some(b"some-key".as_slice()),
        PinConfig::None,
        &KnownHostStore::new(&bad_path),
        "example.test",
        22,
    );
    assert!(corrupt.is_err(), "corrupt trust file must fail closed");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sftp_settings_host_key_fingerprint_parsing() {
    let settings = json!({
        "sftp_host_key_fingerprint": "AB:CD:EF",
        "sftp_key": "/unused",
    });
    assert_eq!(
        optional_text_setting(&settings, AUTH_HOST_KEY_FINGERPRINT_SETTING),
        Some("AB:CD:EF".to_string())
    );

    let empty = json!({"sftp_host_key_fingerprint": ""});
    assert_eq!(
        optional_text_setting(&empty, AUTH_HOST_KEY_FINGERPRINT_SETTING),
        None,
        "blank pin is treated as absent"
    );

    let absent = json!({});
    assert_eq!(
        optional_text_setting(&absent, AUTH_HOST_KEY_FINGERPRINT_SETTING),
        None
    );

    let non_string = json!({"sftp_host_key_fingerprint": 1234});
    assert_eq!(
        optional_text_setting(&non_string, AUTH_HOST_KEY_FINGERPRINT_SETTING),
        None,
        "wrong type must not crash; Host schema validation rejects it"
    );
}
