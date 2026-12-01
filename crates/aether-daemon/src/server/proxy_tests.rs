//! `resolve_proxy` must answer with the proxy a download will actually use, and
//! a proxy change must reach every path a plugin reads it from.
//!
//! Regression for the VM report "set-settings accepts the proxy, but every
//! download still goes direct": the tests drive the RPC entry point
//! (`handle_request`), so dispatch, the settings write and the resolver are
//! exercised together instead of only the helpers in isolation.

use crate::server::*;

use serde_json::json;

/// One decoded request, in the shape the transport hands to `handle_request`.
fn request(method: &str, url: Option<&str>, settings: Value) -> Request {
    Request {
        id: 1,
        method: method.to_string(),
        url: url.map(str::to_string),
        plugin: None,
        dir: None,
        task_id: None,
        priority: None,
        settings,
    }
}

/// Boot a state with no plugins and its own download/socket directory, so the
/// tests never touch the user's settings or desktop proxy cache file.
fn state(label: &str) -> (State, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "aether-proxy-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let plugins_dir = root.join("plugins");
    let download_dir = root.join("downloads");
    std::fs::create_dir_all(&plugins_dir).unwrap();
    std::fs::create_dir_all(&download_dir).unwrap();
    let config = DaemonConfig {
        download_dir,
        plugins_dir,
        socket: root.join("daemon.sock"),
        host_version: "0.2.0".to_string(),
        update_url: None,
        update_public_key: None,
        update_appimage: None,
        max_concurrent: 1,
        max_speed_bps: None,
        retry_max: 0,
        retry_base_secs: 1,
        rpc_listen: None,
        proxy: None,
        pac_url: None,
    };
    let state = State::bootstrap(&config).expect("bootstrap state");
    (state, root)
}

fn cleanup(state: State, root: std::path::PathBuf) {
    drop(state);
    std::fs::remove_dir_all(root).ok();
}

fn set_settings(state: &mut State, proxy: Value) {
    let reply = handle_request(
        state,
        request("set_settings", None, json!({ "proxy": proxy })),
    )
    .expect("set_settings must accept the proxy");
    assert_eq!(reply["settings"]["proxy"], proxy);
}

fn resolve_proxy(state: &mut State, url: &str) -> Value {
    handle_request(state, request("resolve_proxy", Some(url), json!({})))
        .expect("resolve_proxy must answer")
}

#[test]
fn resolve_proxy_reports_the_configured_custom_proxy() {
    let (mut state, root) = state("custom");
    let custom = json!({"mode": "custom", "url": "http://127.0.0.1:8888"});
    set_settings(&mut state, custom.clone());

    let resolved = resolve_proxy(&mut state, "http://aether-src.test:8096/c.bin");
    assert_eq!(resolved["pac"], json!(false));
    assert_eq!(resolved["pac_error"], json!(null));
    assert_eq!(
        resolved["proxy"], custom,
        "resolve_proxy must report the proxy downloads will use, not null"
    );

    cleanup(state, root);
}

#[test]
fn resolve_proxy_keeps_explicit_direct_mode_empty() {
    let (mut state, root) = state("direct");
    set_settings(&mut state, json!({ "mode": "none" }));

    // `none` means "never use a proxy", so there is nothing to report — and
    // the desktop setting must not be consulted either (`mode: "system"` is
    // the only mode that follows it).
    let resolved = resolve_proxy(&mut state, "http://aether-src.test:8096/c.bin");
    assert_eq!(resolved["proxy"], json!(null));
    assert_eq!(resolved["pac"], json!(false));

    cleanup(state, root);
}

#[test]
fn clearing_the_proxy_drops_the_reported_and_delivered_value() {
    let (mut state, root) = state("cleared");
    let custom = json!({"mode": "custom", "url": "http://127.0.0.1:8888"});
    set_settings(&mut state, custom.clone());
    set_settings(&mut state, json!(null));

    assert!(state.settings.proxy.is_none());
    assert!(state.manager.proxy().is_none());
    let resolved = resolve_proxy(&mut state, "http://aether-src.test:8096/c.bin");
    assert_ne!(
        resolved["proxy"], custom,
        "a cleared proxy must not survive in resolve_proxy"
    );

    cleanup(state, root);
}

#[test]
fn a_proxy_change_reaches_both_plugin_delivery_paths() {
    let (mut state, root) = state("paths");
    let custom = json!({
        "mode": "custom",
        "url": "socks5h://127.0.0.1:1080",
        "username": "u",
        "password": "p",
    });
    set_settings(&mut state, custom.clone());

    // Per task: what `add` and `start_from_record` put into `TaskSpec.proxy`,
    // which wins over the process-level `Init.proxy` in the plugins.
    let task_proxy = resolve_task_proxy(&mut state, "http://aether-src.test:8096/c.bin", false)
        .expect("an explicit custom proxy must reach the task spec");
    assert_eq!(serde_json::to_value(task_proxy).unwrap(), custom);

    // At spawn: what the next plugin process receives as `Init.proxy`
    // (`set_settings` retires idle processes so a respawn happens).
    let init = state
        .manager
        .proxy()
        .expect("the manager must carry the proxy for the next spawn");
    assert_eq!(serde_json::to_value(init).unwrap(), custom);

    cleanup(state, root);
}
