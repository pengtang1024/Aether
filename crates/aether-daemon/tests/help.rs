//! `aether-daemon --help` must document the encoding it actually accepts:
//! `--update-key` is decoded as standard base64 (32-byte Ed25519 key), not hex.

use std::process::Command;

#[test]
fn help_names_the_update_key_encoding() {
    let output = Command::new(env!("CARGO_BIN_EXE_aether-daemon"))
        .arg("--help")
        .output()
        .expect("run aether-daemon --help");
    assert!(output.status.success(), "--help failed: {output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("--update-key <BASE64>"),
        "help must document the base64 encoding: {text}"
    );
    assert!(
        text.contains("32-byte key"),
        "help should state the expected key size: {text}"
    );
    assert!(
        !text.contains("--update-key <HEX>"),
        "help must not advertise hex: {text}"
    );
}
