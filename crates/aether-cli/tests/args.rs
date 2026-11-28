//! Option parsing must reject missing values and flags used as values.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-cli-args-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_aether-cli"))
}

#[test]
fn missing_value_at_end_is_an_error() {
    // `--plugins` at the end used to silently fall back to the default
    // plugin directory and exit 0.
    let output = cli().args(["list", "--plugins"]).output().unwrap();
    assert!(!output.status.success(), "missing value must exit non-zero");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("aether-cli:") && stderr.contains("--plugins needs a value"),
        "stderr: {stderr:?}"
    );

    // Same for `--dir` on a download command.
    let output = cli()
        .args(["download", "https://example.com/x.bin", "--dir"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--dir needs a value"), "stderr: {stderr:?}");
}

#[test]
fn flag_in_value_position_is_an_error_and_creates_no_weird_dir() {
    let root = temp_dir("flag-value");
    // Previously `--dir` swallowed `--plugin` as its value, creating a
    // directory literally named `--plugin` in the working directory.
    let output = cli()
        .args([
            "download",
            "https://example.com/x.bin",
            "--dir",
            "--plugin",
            "http",
        ])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "swallowed flag must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("aether-cli:")
            && stderr.contains("--dir needs a value")
            && stderr.contains("--plugin"),
        "stderr: {stderr:?}"
    );
    assert!(
        !root.join("--plugin").exists(),
        "no directory named after a flag should be created"
    );
    fs::remove_dir_all(&root).ok();
}

#[test]
fn normal_option_values_are_still_accepted() {
    // Guard against over-rejection: a value beginning with a single dash
    // (e.g. a negative number) is not a flag and must pass through.
    let root = temp_dir("normal");
    let output = cli()
        .args(["logs", "t1", "--dir"])
        .arg(&root)
        .args(["--limit", "1"])
        .output()
        .unwrap();
    // The task does not exist, but the command must get past argument
    // parsing (i.e. fail with "task ... not found", not "needs a value").
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("task t1 not found"),
        "normal --dir/--limit values must be accepted, stderr: {stderr:?}"
    );
    fs::remove_dir_all(&root).ok();
}
