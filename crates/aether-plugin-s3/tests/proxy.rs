//! Regression tests for defect 6: per-task / PAC proxy and Init.proxy must be
//! honored by the S3 plugin.
//!
//! A reqwest client does not expose its resolved proxy, so instead of starting
//! a real network service we verify the pure decision function
//! [`aether_plugin_s3::effective_proxy`] that `S3Plugin::client_for` is wired
//! to. Given `init.proxy` and the Host-resolved task proxy, it returns the
//! proxy the client will actually be built with.

use aether_plugin_s3::effective_proxy;
use aether_plugin_sdk::{ProxyConfig, ProxyMode};

fn custom(url: &str) -> ProxyConfig {
    ProxyConfig {
        mode: ProxyMode::Custom,
        url: Some(url.to_string()),
        username: None,
        password: None,
    }
}

#[test]
fn no_task_proxy_keeps_process_default() {
    let init = custom("http://init-proxy:8080");
    assert_eq!(effective_proxy(Some(&init), None), Some(init));

    // A Direct process default is preserved when the task carries no proxy.
    let direct = ProxyConfig::direct();
    assert_eq!(effective_proxy(Some(&direct), None), Some(direct));

    assert_eq!(
        effective_proxy(None, None),
        None,
        "no proxy anywhere stays None"
    );
}

#[test]
fn task_proxy_overrides_process_default() {
    let init = ProxyConfig::direct();
    let task = custom("http://pac-proxy:3128");
    // The bug scenario: Init is Direct but the Host resolved a Custom proxy
    // for this URL. Old code built the client from Init, bypassing `task`.
    assert_eq!(effective_proxy(Some(&init), Some(&task)), Some(task));
}

#[test]
fn task_proxy_is_used_when_process_has_no_proxy() {
    let task = custom("http://socks.example:1080");
    assert_eq!(effective_proxy(None, Some(&task)), Some(task));
}

#[test]
fn task_direct_overrides_init_custom() {
    let init = custom("http://init-custom:8080");
    let direct = ProxyConfig::direct();
    // A Host-resolved Direct explicitly bypasses the process-level Custom
    // proxy for this URL; it is not the same as "no task proxy".
    assert_eq!(effective_proxy(Some(&init), Some(&direct)), Some(direct));
}

#[test]
fn identical_proxies_are_stable() {
    let proxy = custom("http://same-proxy:8080");
    assert_eq!(
        effective_proxy(Some(&proxy), Some(&proxy)),
        Some(proxy.clone())
    );
    // Direct-vs-Direct must not accidentally turn into "no proxy".
    let direct = ProxyConfig::direct();
    assert_eq!(
        effective_proxy(Some(&direct), Some(&direct)),
        Some(direct)
    );
}

#[test]
fn credentials_on_task_proxy_are_preserved() {
    let task = ProxyConfig {
        mode: ProxyMode::Custom,
        url: Some("http://auth-proxy:8080".to_string()),
        username: Some("user".to_string()),
        password: Some("pass".to_string()),
    };
    let resolved = effective_proxy(Some(&ProxyConfig::direct()), Some(&task));
    assert_eq!(resolved, Some(task));
}

#[test]
fn system_proxy_is_honoured_as_task_override() {
    let task = ProxyConfig::system();
    let init = custom("http://init-only:8080");
    assert_eq!(effective_proxy(Some(&init), Some(&task)), Some(task));
}
