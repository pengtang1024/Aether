//! Surface guard for the daemon's RPC dispatch table.
//!
//! Every method the CLI, the desktop UI and the aria2 compatibility layer can
//! call is one arm of the `match` in `mod.rs`. That list is a public contract:
//! renaming, adding or deleting a method silently breaks old clients, so the
//! expected surface is pinned here. A deliberate change must update
//! `EXPECTED` in the same commit — the failing assertion is the confirmation
//! step, not an accident to paper over.
//!
//! The table is scanned as text on purpose: it keeps this test independent of
//! how each arm is implemented and fails loudly if a method is moved behind a
//! helper without keeping the literal method name in the `match`.

/// The dispatch table this guard protects. Kept in sync by hand.
const EXPECTED: [&str; 35] = [
    "add",
    "backup",
    "cancel",
    "db_check",
    "delete",
    "get",
    "get_peers",
    "get_plugin_settings",
    "get_settings",
    "install_plugin",
    "list",
    "logs",
    "pause",
    "ping",
    "plugin_update_all",
    "plugin_updates",
    "plugins",
    "probe",
    "queued_order",
    "reorder_queue",
    "rescan_plugins",
    "resolve_proxy",
    "resume",
    "rollback_plugin",
    "save_session",
    "set_plugin_enabled",
    "set_plugin_settings",
    "set_settings",
    "set_task_limit",
    "shutdown",
    "stats",
    "task_summary",
    "uninstall_plugin",
    "update_check",
    "update_status",
];

const SOURCE: &str = include_str!("mod.rs");

/// Method names of the literal arms in the dispatch table, in source order.
///
/// An arm looks like `"add" => add_task(state, request),`: a line whose first
/// non-space character is a quote, whose next quote closes the name, and where
/// what follows is `=>`. JSON object keys inside arm bodies (`"ok": true`)
/// are skipped because a colon follows them, not an arrow.
fn method_arms() -> Vec<&'static str> {
    let mut names = Vec::new();
    for line in SOURCE.lines() {
        let line = line.trim_start();
        let Some(rest) = line.strip_prefix('"') else {
            continue;
        };
        let Some(end) = rest.find('"') else {
            continue;
        };
        if rest[end + 1..].trim_start().starts_with("=>") {
            names.push(&rest[..end]);
        }
    }
    names
}

#[test]
fn dispatch_surface_is_stable() {
    let names = method_arms();
    assert_eq!(
        names.len(),
        35,
        "the dispatch table has {} method arms, expected 35; \
         adding or removing an RPC must update EXPECTED deliberately",
        names.len()
    );

    let unique: std::collections::BTreeSet<&str> = names.iter().copied().collect();
    assert_eq!(
        unique.len(),
        names.len(),
        "the dispatch table declares a method twice; shadowed arms are unreachable"
    );

    let mut sorted = names;
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        EXPECTED.to_vec(),
        "the RPC surface changed; update EXPECTED if the change is intentional"
    );
}

#[test]
fn unknown_method_falls_back_to_protocol_error() {
    assert!(
        SOURCE.contains("unknown method"),
        "an unknown method must fail loudly instead of silently succeeding"
    );

    // The catch-all has to stay last: an arm added after it would be
    // unreachable, and this arm would stop being the fallback.
    let last_arm = SOURCE
        .trim_end()
        .lines()
        .rev()
        .find(|line| line.contains("=>"))
        .expect("the dispatch table must have at least one arm")
        .trim();

    assert!(
        last_arm.starts_with("other =>"),
        "the catch-all arm must be the last arm, found: {last_arm}"
    );
    assert!(
        last_arm.contains("DaemonError::Protocol") && last_arm.contains("unknown method"),
        "the catch-all must return a protocol error naming the method, found: {last_arm}"
    );
}
