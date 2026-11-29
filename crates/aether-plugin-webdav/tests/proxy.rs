//! Regression tests for the WebDAV proxy defect: the Host-resolved per-task /
//! PAC proxy must win over the process-level `Init::proxy` for probes and
//! downloads.
//!
//! A reqwest client does not expose its resolved proxy, so the pure decision
//! function [`aether_plugin_webdav::effective_proxy`] that
//! `WebdavPlugin::client_for` is wired to is tested directly. Given
//! `init.proxy` and the Host-resolved task proxy, it returns the proxy the
//! client will actually be built with.

use aether_plugin_sdk::{ProxyConfig, ProxyMode};
use aether_plugin_webdav::effective_proxy;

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
fn task_direct_overrides_process_custom() {
    // Decisive rule: Some(Direct) from the task must override an Init Custom.
    let init = custom("http://init-proxy:8080");
    let task_direct = ProxyConfig::direct();
    assert_eq!(
        effective_proxy(Some(&init), Some(&task_direct)),
        Some(task_direct)
    );
}

#[test]
fn identical_proxies_are_stable() {
    let proxy = custom("http://same-proxy:8080");
    assert_eq!(
        effective_proxy(Some(&proxy), Some(&proxy)),
        Some(proxy.clone())
    );
    let direct = ProxyConfig::direct();
    assert_eq!(effective_proxy(Some(&direct), Some(&direct)), Some(direct));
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
