//! Shared helpers for the Host integration tests.

use std::path::PathBuf;

/// Locate the `aether-plugin-cdylib-fake` shared library built for the host.
///
/// `cargo test --workspace` *does* build the crate as a `cdylib`, but the
/// artifact only lands in `<target>/<profile>/deps/`; a plain
/// `cargo build -p aether-plugin-cdylib-fake` additionally leaves a hardlink
/// at `<target>/<profile>/`. Both locations are checked, so the ABI tests
/// really load the library in CI instead of skipping while reporting `ok`.
/// (The old fallback to the workspace/CARGO_HOME `target/debug` could pick up
/// a stale library from an unrelated build — never trust those.)
pub fn cdylib_fake() -> Option<PathBuf> {
    let name = format!(
        "{}aether_plugin_cdylib_fake{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let exe = std::env::current_exe().ok()?;
    let profile_dir = exe.parent()?.parent()?;
    [
        profile_dir.join(&name),
        profile_dir.join("deps").join(&name),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

/// Warning printed when [`cdylib_fake`] found nothing, so a skip is visible
/// instead of a bare `ok` that covered nothing.
pub const CDYLIB_MISSING_WARNING: &str = "WARNING: aether_plugin_cdylib_fake is not built; skipping cdylib ABI coverage. Run `cargo test --workspace` (which builds it) or `cargo build -p aether-plugin-cdylib-fake`.";
