//! `install_plugin` / `rescan_plugins` end-to-end (ROADMAP 4.6a).
//!
//! Cross-platform: the daemon endpoint helper mirrors tests/rpc.rs (socket
//! file on Unix, pipe name on Windows). Signatures are built in-process with
//! the same canonical API the daemon verifies against — the signing *tool*
//! has its own roundtrip coverage in aether-update/tests/plugin_sign.rs.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aether_daemon::{Client, DaemonConfig};
use aether_plugin_sdk::manifest::current_platform_key;
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};

fn temp_root(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-install-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(dir.join("plugins")).unwrap();
    dir
}

/// The daemon's local endpoint: socket file on Unix, unique pipe on Windows.
fn endpoint(label: &str, root: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        let _ = label;
        root.join("daemon.sock")
    }
    #[cfg(windows)]
    {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let _ = root;
        PathBuf::from(format!(
            r"\\.\pipe\aether-install-{label}-{}-{nanos}",
            std::process::id()
        ))
    }
}

struct Daemon {
    root: PathBuf,
    socket: PathBuf,
    handle: Option<thread::JoinHandle<Result<(), aether_daemon::DaemonError>>>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(mut client) = Client::connect(&self.socket) {
            let _ = client.shutdown();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        fs::remove_dir_all(&self.root).ok();
    }
}

fn spawn(label: &str, public_key: Option<String>) -> (Daemon, Client) {
    spawn_at(label, temp_root(label), public_key)
}

fn spawn_at(label: &str, root: PathBuf, public_key: Option<String>) -> (Daemon, Client) {
    let socket = endpoint(label, &root);
    let config = DaemonConfig {
        download_dir: root.join("downloads"),
        plugins_dir: root.join("plugins"),
        socket: socket.clone(),
        host_version: "0.2.0".into(),
        update_url: None,
        update_public_key: public_key,
        update_appimage: None,
        max_concurrent: 1,
        max_speed_bps: None,
        retry_max: 0,
        retry_base_secs: 1,
        proxy: None,
        pac_url: None,
        rpc_listen: None,
    };
    let handle = thread::spawn(move || aether_daemon::run(config));
    let daemon = Daemon {
        root,
        socket: socket.clone(),
        handle: Some(handle),
    };
    let mut client = None;
    for _ in 0..100 {
        if let Ok(connected) = Client::connect(&socket) {
            client = Some(connected);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    (daemon, client.expect("daemon never became reachable"))
}

/// A minimal installable package: manifest for the current platform + a
/// dummy executable. The "binary" only needs to exist — install verifies
/// hashes, not whether it runs (running it is the supervisor's job).
fn write_package(dir: &Path, id: &str) -> PathBuf {
    write_package_with_capabilities(dir, id, json!(["network"]))
}

fn write_package_with_capabilities(dir: &Path, id: &str, capabilities: Value) -> PathBuf {
    let package = dir.join(id);
    fs::create_dir_all(package.join("bin")).unwrap();
    fs::write(package.join("bin").join("plugin"), b"fake plugin binary").unwrap();
    let manifest = json!({
        "id": id,
        "name": format!("Test plugin {id}"),
        "version": "1.0.0",
        "api": 2,
        "protocols": ["test"],
        "capabilities": capabilities,
        "executable": { current_platform_key(): "bin/plugin" },
    });
    fs::write(
        package.join("plugin.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    package
}

fn set_version(package: &Path, version: &str) {
    let manifest_path = package.join("plugin.json");
    let mut manifest: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["version"] = Value::String(version.into());
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

fn set_api(package: &Path, api: u16) {
    let manifest_path = package.join("plugin.json");
    let mut manifest: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["api"] = json!(api);
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

fn plugin_field<'a>(
    plugins: &'a [aether_daemon::PluginInfo],
    id: &str,
) -> Option<&'a aether_daemon::PluginInfo> {
    plugins.iter().find(|plugin| plugin.id == id)
}

/// In-process stand-in for `aether-plugin-sign`: files map + canonical
/// bytes + Ed25519, exactly the contract the daemon verifies.
fn sign_package(package: &Path, seed: [u8; 32]) {
    let manifest_path = package.join("plugin.json");
    let mut manifest: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    let hash =
        aether_plugin_sdk::checksum::sha256_file(&package.join("bin").join("plugin")).unwrap();
    manifest["files"] = json!({ "bin/plugin": hash });
    manifest.as_object_mut().unwrap().remove("signature");
    let canonical = aether_update::canonical_manifest_bytes(&manifest);
    let signature = SigningKey::from_bytes(&seed).sign(&canonical);
    manifest["signature"] =
        Value::String(base64::engine::general_purpose::STANDARD.encode(signature.to_bytes()));
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

fn pubkey(seed: [u8; 32]) -> String {
    base64::engine::general_purpose::STANDARD
        .encode(SigningKey::from_bytes(&seed).verifying_key().as_bytes())
}

/// Find a plugin's enabled flag in the `plugins()` array.
fn contains(plugins: &Value, id: &str) -> Option<bool> {
    plugins
        .as_array()?
        .iter()
        .find(|plugin| plugin["id"] == id)
        .map(|plugin| plugin["enabled"].as_bool().unwrap_or(false))
}

#[test]
fn unsigned_install_needs_the_explicit_dev_opt_in() {
    let (daemon, mut client) = spawn("unsigned", None);
    let package = write_package(&daemon.root, "demo-unsigned");

    let error = client
        .install_plugin(package.to_str().unwrap())
        .expect_err("unsigned install without a key must fail");
    let text = error.to_string();
    assert!(
        text.contains("unsigned plugins need AETHER_ALLOW_UNSIGNED_PLUGINS=1 (development only)"),
        "unexpected message: {text}"
    );
    assert!(
        !text.contains("  "),
        "user-facing error must not contain runs of spaces: {text:?}"
    );

    // Dev escape hatch: requested per install, so the daemon-side check is
    // what the test exercises (env is read at request time).
    std::env::set_var("AETHER_ALLOW_UNSIGNED_PLUGINS", "1");
    let installed = client
        .install_plugin(package.to_str().unwrap())
        .expect("unsigned install with the dev flag");
    std::env::remove_var("AETHER_ALLOW_UNSIGNED_PLUGINS");
    assert_eq!(installed["plugin_id"], "demo-unsigned");
    assert_eq!(installed["replaced"], false);

    // The package really landed in plugins_dir and the registry sees it.
    assert!(daemon
        .root
        .join("plugins/demo-unsigned/plugin.json")
        .is_file());
    let plugins = serde_json::to_value(client.plugins().unwrap()).unwrap();
    assert_eq!(contains(&plugins, "demo-unsigned"), Some(true));

    client.shutdown().unwrap();
}

#[test]
fn signed_install_verifies_signature_then_file_hashes() {
    let (daemon, mut client) = spawn("signed", Some(pubkey([7; 32])));
    let package = write_package(&daemon.root, "demo-signed");

    // Unsigned package against a keyed daemon: refused before any copy.
    let error = client
        .install_plugin(package.to_str().unwrap())
        .expect_err("unsigned package against a keyed daemon");
    assert!(error.to_string().contains("signature"), "{error}");
    assert!(!daemon.root.join("plugins/demo-signed").exists());

    // Signed with a *different* key: refused.
    sign_package(&package, [9; 32]);
    let error = client
        .install_plugin(package.to_str().unwrap())
        .expect_err("wrong signing key");
    assert!(error.to_string().contains("signature"), "{error}");

    // Correct key: installs.
    sign_package(&package, [7; 32]);
    let installed = client
        .install_plugin(package.to_str().unwrap())
        .expect("valid signed package");
    assert_eq!(installed["plugin_id"], "demo-signed");

    // Tampered binary after signing: manifest signature still holds, but
    // the files map catches the swap.
    fs::write(package.join("bin").join("plugin"), b"evil bytes").unwrap();
    let error = client
        .install_plugin(package.to_str().unwrap())
        .expect_err("tampered package");
    assert!(error.to_string().contains("integrity"), "{error}");

    // Re-installing over the installed copy replaces it (no running tasks).
    sign_package(&package, [7; 32]);
    let again = client
        .install_plugin(package.to_str().unwrap())
        .expect("reinstall");
    assert_eq!(again["replaced"], true);

    client.shutdown().unwrap();
}

#[test]
fn rescan_registers_dropped_packages_and_keeps_disabled_state() {
    let (daemon, mut client) = spawn("rescan", None);

    // Simulate a dev dropping a package straight into plugins_dir.
    let dropped = daemon.root.join("plugins");
    let _alpha = write_package(&dropped, "alpha");
    let _beta = write_package(&dropped, "beta");

    let value = client.rescan_plugins().unwrap();
    assert_eq!(value["plugins"], 2, "{value}");

    // Disable alpha, drop nothing new, rescan again: the persisted disable
    // list must survive the registry swap.
    client.set_plugin_enabled("alpha", false).unwrap();
    let plugins = serde_json::to_value(client.plugins().unwrap()).unwrap();
    assert_eq!(contains(&plugins, "alpha"), Some(false));

    client.rescan_plugins().unwrap();
    let plugins = serde_json::to_value(client.plugins().unwrap()).unwrap();
    assert_eq!(
        contains(&plugins, "alpha"),
        Some(false),
        "rescan must re-apply the disabled list"
    );
    assert_eq!(contains(&plugins, "beta"), Some(true));

    client.shutdown().unwrap();
}

#[test]
fn rollback_restores_the_retained_previous_version() {
    let (daemon, mut client) = spawn("rollback", Some(pubkey([7; 32])));
    let package = write_package(&daemon.root, "demo-rollback");
    sign_package(&package, [7; 32]);
    client
        .install_plugin(package.to_str().unwrap())
        .expect("install 1.0.0");
    let plugins = client.plugins().unwrap();
    let installed = plugin_field(&plugins, "demo-rollback").expect("installed");
    assert_eq!(installed.version, "1.0.0");
    assert!(
        !installed.has_backup,
        "first install has no previous version"
    );

    // Upgrade: the old copy becomes the rollback target.
    set_version(&package, "1.1.0");
    sign_package(&package, [7; 32]);
    client
        .install_plugin(package.to_str().unwrap())
        .expect("install 1.1.0");
    let plugins = client.plugins().unwrap();
    let installed = plugin_field(&plugins, "demo-rollback").expect("installed");
    assert_eq!(installed.version, "1.1.0");
    assert!(installed.has_backup, "upgrade retains the previous version");
    assert!(
        installed.rollback_available,
        "a signed backup can be reinstalled"
    );
    assert_eq!(installed.rollback_unavailable_reason, None);

    // Rollback goes through the verified install path and swaps again, so a
    // second rollback returns to 1.1.0 instead of deleting either copy.
    let rolled = client.rollback_plugin("demo-rollback").expect("rollback");
    assert_eq!(rolled["version"], "1.0.0");
    assert_eq!(rolled["rolled_back"], true);
    let plugins = client.plugins().unwrap();
    assert_eq!(
        plugin_field(&plugins, "demo-rollback").unwrap().version,
        "1.0.0"
    );

    let again = client
        .rollback_plugin("demo-rollback")
        .expect("second rollback");
    assert_eq!(again["version"], "1.1.0");

    // Uninstall removes the package and the retained copy.
    let removed = client.uninstall_plugin("demo-rollback").expect("uninstall");
    assert_eq!(removed["removed"], true);
    assert!(!daemon.root.join("plugins/demo-rollback").exists());
    assert!(!daemon.root.join("plugin-backups/demo-rollback").exists());
    assert!(client
        .plugins()
        .unwrap()
        .iter()
        .all(|p| p.id != "demo-rollback"));
    let error = client
        .uninstall_plugin("demo-rollback")
        .expect_err("already uninstalled");
    assert!(error.to_string().contains("not installed"), "{error}");

    client.shutdown().unwrap();
}

#[test]
fn unsigned_backup_is_not_advertised_as_rollbackable() {
    // Deb-installed plugins ship no manifest signature. After an update
    // replaces one, the retained copy can never pass the release-key check,
    // so the daemon must not advertise a rollback that always fails: report
    // `has_backup` (retained) separately from `rollback_available` (usable).
    let root = temp_root("deb-rollback");
    let _deb = write_package(&root.join("plugins"), "deb-plugin");
    let (daemon, mut client) = spawn_at("deb-rollback", root, Some(pubkey([7; 32])));

    let plugins = client.plugins().unwrap();
    let installed = plugin_field(&plugins, "deb-plugin").expect("installed");
    assert_eq!(installed.version, "1.0.0");
    assert!(
        !installed.has_backup,
        "first install has no previous version"
    );
    // A signed release replaces the unsigned deb copy; that copy is retained.
    let package = write_package(&daemon.root, "deb-plugin");
    set_version(&package, "1.1.0");
    sign_package(&package, [7; 32]);
    client
        .install_plugin(package.to_str().unwrap())
        .expect("signed upgrade");

    let plugins = client.plugins().unwrap();
    let installed = plugin_field(&plugins, "deb-plugin").expect("installed");
    assert_eq!(installed.version, "1.1.0");
    assert!(installed.has_backup, "the deb copy is still retained");
    assert!(
        !installed.rollback_available,
        "an unsigned backup cannot be reinstalled"
    );
    let reason = installed
        .rollback_unavailable_reason
        .as_deref()
        .expect("reason for the unusable backup");
    assert!(reason.contains("signature"), "{reason}");

    // The RPC refuses up front with that reason, and the install stays put.
    let error = client
        .rollback_plugin("deb-plugin")
        .expect_err("unsigned backup must not roll back");
    assert!(
        error.to_string().contains("cannot be rolled back"),
        "{error}"
    );
    assert!(error.to_string().contains("signature"), "{error}");
    let version = plugin_field(&client.plugins().unwrap(), "deb-plugin")
        .expect("installed")
        .version
        .clone();
    assert_eq!(
        version, "1.1.0",
        "a refused rollback must not touch the install"
    );

    client.shutdown().unwrap();
}

#[test]
fn external_process_policy_is_reported_per_plugin() {
    let (daemon, mut client) = spawn("policy", Some(pubkey([7; 32])));
    let plain = write_package(&daemon.root, "plain");
    sign_package(&plain, [7; 32]);
    client.install_plugin(plain.to_str().unwrap()).unwrap();
    let spawner = write_package_with_capabilities(
        &daemon.root,
        "spawner",
        json!(["network", "external-process"]),
    );
    sign_package(&spawner, [7; 32]);
    client.install_plugin(spawner.to_str().unwrap()).unwrap();

    let plugins = client.plugins().unwrap();
    assert!(!plugin_field(&plugins, "spawner").unwrap().blocked);
    assert!(!plugin_field(&plugins, "plain").unwrap().blocked);

    client
        .call(
            "set_settings",
            None,
            None,
            None,
            None,
            json!({ "plugin_external_process": false }),
        )
        .unwrap();

    let plugins = client.plugins().unwrap();
    assert!(
        plugin_field(&plugins, "spawner").unwrap().blocked,
        "external-process plugin must report the policy block"
    );
    assert!(!plugin_field(&plugins, "plain").unwrap().blocked);

    // Turning it back on unblocks without a restart.
    client
        .call(
            "set_settings",
            None,
            None,
            None,
            None,
            json!({ "plugin_external_process": true }),
        )
        .unwrap();
    let plugins = client.plugins().unwrap();
    assert!(!plugin_field(&plugins, "spawner").unwrap().blocked);

    client.shutdown().unwrap();
}

/// A package the Host refuses (SDK api drift) must not vanish silently: the
/// `plugins` report lists it with the reason, which is what `aether-cli diag`
/// turns into user-visible diagnostics.
#[test]
fn plugins_report_lists_manifests_the_host_skipped() {
    let root = temp_root("skipped");
    let stale = write_package(&root.join("plugins"), "stale");
    set_api(&stale, 1);
    let (_daemon, mut client) = spawn_at("skipped", root, None);

    let report = client
        .call("plugins", None, None, None, None, json!({}))
        .unwrap();
    let skipped = report["skipped_plugins"]
        .as_array()
        .expect("plugins report carries skipped_plugins");
    assert_eq!(skipped.len(), 1, "one refused manifest: {skipped:?}");
    assert_eq!(
        skipped[0]["path"].as_str().unwrap(),
        stale.join("plugin.json").to_string_lossy()
    );
    assert!(
        skipped[0]["error"]
            .as_str()
            .unwrap()
            .contains("does not match SDK api"),
        "the skip reason must name the version drift: {skipped:?}"
    );
    // It is skipped, not silently registered with a broken manifest.
    assert!(client
        .plugins()
        .unwrap()
        .iter()
        .all(|plugin| plugin.id != "stale"));

    client.shutdown().unwrap();
}
