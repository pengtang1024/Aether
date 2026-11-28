#![cfg(unix)]
//! `aether-cli remote watch` must not spin forever when the daemon goes away.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aether_daemon::{run, Client, DaemonConfig};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-cli-watch-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_daemon(root: &Path) -> PathBuf {
    let socket = root.join("daemon.sock");
    let config = DaemonConfig {
        download_dir: root.join("downloads"),
        plugins_dir: root.join("plugins"),
        socket: socket.clone(),
        host_version: "0.2.0".into(),
        update_url: None,
        update_public_key: None,
        update_appimage: None,
        max_concurrent: 1,
        max_speed_bps: None,
        retry_max: 0,
        retry_base_secs: 30,
        proxy: None,
        pac_url: None,
        rpc_listen: None,
    };
    thread::spawn(move || {
        let _ = run(config);
    });
    // Wait until the socket accepts a connection (the daemon is up).
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if Client::connect(&socket).is_ok() {
            return socket;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("daemon did not come up at {}", socket.display());
}

/// Spawn watch with stderr captured to a pipe; the returned Child owns both
/// stdout and stderr pipes so output never fills up and blocks the child.
fn spawn_watch(socket: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_aether-cli"))
        .args(["remote", "watch", "--socket"])
        .arg(socket)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Wait for `child` to exit, with a hard deadline: if it is still alive the
/// test kills it and panics instead of hanging forever.
fn wait_bounded(child: &mut Child, limit: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait().unwrap() {
            Some(status) => return status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "watch did not exit within {:?} after daemon disconnect",
                    limit
                );
            }
            None => thread::sleep(Duration::from_millis(25)),
        }
    }
}

#[test]
fn watch_exits_with_diagnostic_when_daemon_disconnects() {
    let root = temp_dir("disconnect");
    let socket = spawn_daemon(&root);
    let mut watch = spawn_watch(&socket);
    // Give watch time to subscribe before the daemon is shut down.
    thread::sleep(Duration::from_millis(400));

    // Gracefully stop the daemon: the event channel closes, so the watch
    // subscription's `recv_timeout` returns Err immediately (not after 30s).
    let mut client = Client::connect(&socket).unwrap();
    client.shutdown().unwrap();
    drop(client);

    let status = wait_bounded(&mut watch, Duration::from_secs(5));
    assert!(!status.success(), "watch must fail after a disconnection");

    let output = watch.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("aether-cli:") && stderr.contains("event stream disconnected"),
        "expected a diagnostic on stderr, got: {stderr:?}"
    );
    fs::remove_dir_all(&root).ok();
}

#[test]
fn watch_on_unreachable_socket_fails_fast() {
    let root = temp_dir("nodemon");
    let socket = root.join("missing.sock");
    let mut watch = spawn_watch(&socket);

    // `Client::connect` fails immediately when no daemon is listening; watch
    // must return non-zero instead of hanging or burning CPU.
    let status = wait_bounded(&mut watch, Duration::from_secs(5));
    assert!(!status.success(), "watch on a missing socket must fail");

    let output = watch.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot reach the daemon"),
        "expected a connection diagnostic on stderr, got: {stderr:?}"
    );
    fs::remove_dir_all(&root).ok();
}
