//! Integration-test entry point.
//!
//! `aether-plugin-aria2` is a binary-only crate (no `[lib]` target), so an
//! external integration test cannot import its modules. The behavioral
//! regression cases live in `#[cfg(test)]` modules inside `mapping.rs`,
//! `query.rs` and `main.rs`; this file exists as the required integration
//! test target and asserts the binary's `--version` smoke contract.

use std::process::Command;

#[test]
fn binary_reports_its_version() {
    let exe = env!("CARGO_BIN_EXE_aether-plugin-aria2");
    let output = Command::new(exe).arg("--version").output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("aether-plugin-aria2"));
}
