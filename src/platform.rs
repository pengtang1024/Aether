//! OS integration: open files/URLs, desktop notifications, theme.

use std::path::{Path, PathBuf};
use std::process::Command;

/// What happened when the task list's "open" button was pressed. Keeping the
/// outcome explicit lets the caller report success only when the desktop
/// opener actually accepted the path.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RevealOutcome {
    Opened(PathBuf),
    Failed(PathBuf),
    NoPath,
}

/// Pick the path to hand to the desktop opener for a task's "open" button.
/// `dir` is the landed directory (`StoredTask::target_dir` or the daemon's
/// download dir); `file` is supplied only for completed tasks. On Linux we
/// reveal the directory: `xdg-open` on a file can fail when no handler is
/// installed, while a folder always opens the file manager with the file
/// visible. On macOS/Windows the file itself is passed to Finder/Explorer's
/// default handler, which reveals it.
pub(crate) fn reveal_task_path(dir: &str, file: Option<&str>) -> Option<PathBuf> {
    let dir = dir.trim();
    if dir.is_empty() {
        return None;
    }
    let base = PathBuf::from(dir);
    #[cfg(target_os = "linux")]
    {
        let _ = file;
        Some(base)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Some(match file {
            Some(file) if !file.trim().is_empty() => base.join(file.trim()),
            _ => base,
        })
    }
}

/// Try `open` on the chosen path, preserving failure as a distinct outcome so
/// the UI never claims success when the desktop refused the request. The
/// opener is injected to keep this logic testable on a headless runner.
pub(crate) fn reveal_task<F>(path: Option<PathBuf>, open: F) -> RevealOutcome
where
    F: FnOnce(&Path) -> bool,
{
    let Some(path) = path else {
        return RevealOutcome::NoPath;
    };
    if open(&path) {
        RevealOutcome::Opened(path)
    } else {
        RevealOutcome::Failed(path)
    }
}

/// Arguments for the macOS Finder reveal command: `open -R <path>` selects
/// and highlights the item in Finder, unlike plain `open <path>` which opens
/// it with its default application. Kept pure so the argument construction is
/// testable on a non-macOS host.
#[cfg(any(target_os = "macos", test))]
fn reveal_args(path: &Path) -> [&std::ffi::OsStr; 2] {
    use std::ffi::OsStr;
    [OsStr::new("-R"), path.as_os_str()]
}

/// Spawn an opener command with all standard streams detached. `false` means
/// no process could be started, so callers never claim a successful reveal.
fn spawn_detached(command: &mut Command) -> bool {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

/// Reveal a path in the desktop file manager: on macOS select it in Finder,
/// elsewhere hand it to the platform's default opener (Linux intentionally
/// passes a directory to `xdg-open`). This is what the task list's "open"
/// button and the after-download actions use.
pub(crate) fn open_path(path: &std::path::Path) -> bool {
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(path);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.args(reveal_args(path));
        command
    };
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("cmd");
        command.args(["/c", "start", ""]);
        command.arg(path);
        command
    };
    spawn_detached(&mut command)
}

/// Open an http(s) address with the desktop's default handler. Used by the
/// About panel; returns false when no opener could be started. Deliberately
/// does not use [`open_path`]: that function reveals files in the file
/// manager (`open -R` on macOS), which is not how a URL should be opened.
pub(crate) fn open_url(url: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        // Plain `open <url>` -> the default browser; never `open -R`.
        let mut command = Command::new("open");
        command.arg(url);
        spawn_detached(&mut command)
    }
    #[cfg(not(target_os = "macos"))]
    {
        open_path(Path::new(url))
    }
}

/// Escape a string for use inside an AppleScript double-quoted literal.
/// Backslashes and quotes are escaped first; newlines are then expressed as
/// `" & return & "` string concatenation, because a bare newline inside the
/// literal makes `osascript -e` fail to parse and silently drops the notice.
/// Pure so the generated script can be checked without running osascript.
#[cfg(any(target_os = "macos", test))]
fn escape_applescript(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\" & return & \"")
}

/// Build the AppleScript for a notification. Pure for the same reason as
/// [`escape_applescript`].
#[cfg(any(target_os = "macos", test))]
fn notification_script(title: &str, body: &str) -> String {
    format!(
        "display notification \"{}\" with title \"Aether {}\"",
        escape_applescript(body),
        escape_applescript(title)
    )
}

/// Best-effort desktop notification. Linux uses `notify-send` (libnotify),
/// macOS a one-line AppleScript, Windows a WinRT toast through notify-rust
/// (the one platform whose toast API is not reachable via an external
/// command). Every path tolerates refusal: at most one log line, no panic.
pub(crate) fn send_notification(title: &str, body: &str) {
    #[cfg(windows)]
    {
        let mut notification = notify_rust::Notification::new();
        notification.summary(title).body(body);
        // Toasts are keyed by an AppUserModelID. Register ours under HKCU
        // on first use and attribute the toast to Aether; if registration
        // is refused, leave notify-rust's own fallback in place —
        // misattributed beats missing.
        if ensure_app_id() {
            notification.app_id(AUMID);
        }
        if let Err(error) = notification.show() {
            use std::sync::atomic::{AtomicBool, Ordering};
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                eprintln!("aether: windows toast failed ({error})");
            }
        }
        return;
    }
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "linux")]
        let mut command = {
            let mut command = Command::new("notify-send");
            command.arg("Aether").arg(title).arg(body);
            command
        };
        #[cfg(target_os = "macos")]
        let mut command = {
            // Backslash/quote escaping plus newline -> AppleScript `return`
            // concatenation, so multi-line plugin errors produce valid source.
            let script = notification_script(title, body);
            let mut command = Command::new("osascript");
            command.args(["-e", &script]);
            command
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let _ = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

/// AppUserModelID Windows toasts are attributed to. Registered under HKCU
/// on first use (see [`ensure_app_id`]) — no installer step, no admin.
#[cfg(windows)]
const AUMID: &str = "com.pengtang1024.Aether";

/// Register [`AUMID`] once per process; `true` = Aether attribution is
/// available. `reg add` creates the key itself, and HKCU needs no admin —
/// the same external-command philosophy as notify-send/osascript above.
/// A refusal is cached too: notifications keep working (notify-rust falls
/// back to its own registered id) without re-running reg every toast.
#[cfg(windows)]
pub(crate) fn ensure_app_id() -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    /// 0 = untried, 1 = registered, 2 = refused.
    static STATE: AtomicU8 = AtomicU8::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => return true,
        2 => return false,
        _ => {}
    }
    let key = format!(r"HKCU\Software\Classes\AppUserModelId\{AUMID}");
    let registered = reg_add(&key, "DisplayName", "Aether");
    if registered {
        // Icon beside the exe when packaged; cosmetic, so a failure (or a
        // dev tree without logo.ico) changes nothing.
        if let Ok(icon) = std::env::current_exe().map(|exe| exe.with_file_name("logo.ico")) {
            if icon.is_file() {
                let _ = reg_add(&key, "IconUri", &icon.to_string_lossy());
            }
        }
    }
    STATE.store(if registered { 1 } else { 2 }, Ordering::Relaxed);
    registered
}

/// One `reg add` write; `false` when reg.exe is unavailable or refuses.
#[cfg(windows)]
pub(crate) fn reg_add(key: &str, value: &str, data: &str) -> bool {
    std::process::Command::new("reg")
        .args(["add", key, "/v", value, "/t", "REG_SZ", "/d", data, "/f"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Resolve the desktop's light/dark preference without pulling in a
/// platform-specific theme crate. Unknown systems fall back to light.
pub(crate) fn system_is_dark() -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Ok(output) = Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "color-scheme"])
            .output()
        {
            let value = String::from_utf8_lossy(&output.stdout).to_lowercase();
            if value.contains("prefer-dark") {
                return true;
            }
            if value.contains("prefer-light") {
                return false;
            }
            if value.contains("default") {
                if let Ok(theme) = Command::new("gsettings")
                    .args(["get", "org.gnome.desktop.interface", "gtk-theme"])
                    .output()
                {
                    return String::from_utf8_lossy(&theme.stdout)
                        .to_lowercase()
                        .contains("dark");
                }
            }
        }
        if let Ok(theme) = std::env::var("GTK_THEME") {
            return theme.to_lowercase().contains("dark");
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(output) = Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                "/v",
                "AppsUseLightTheme",
            ])
            .output()
        {
            return String::from_utf8_lossy(&output.stdout).contains("0x0");
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
        {
            return String::from_utf8_lossy(&output.stdout).contains("Dark");
        }
    }

    false
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "macos", test))]
    use super::{escape_applescript, notification_script};
    use super::{reveal_task, reveal_task_path, RevealOutcome};

    /// The macOS reveal branch builds its command from `reveal_args`, so a
    /// pure check of those arguments pins the `open -R` contract on any host
    /// (the real `open` binary is never invoked here).
    #[test]
    fn macos_reveal_args_are_open_minus_r_then_path() {
        let path = std::path::Path::new("/downloads/movie.mp4");
        let args = super::reveal_args(path);
        assert_eq!(args.len(), 2, "reveal needs exactly -R and the path");
        assert_eq!(args[0], std::ffi::OsStr::new("-R"));
        assert_eq!(args[1], std::ffi::OsStr::new("/downloads/movie.mp4"));
    }

    /// A multi-line error notification must not leave a bare newline inside
    /// the AppleScript string literal; it becomes `" & return & "`, and the
    /// backslash/quote escaping must still be applied first.
    #[test]
    fn applescript_escape_replaces_newlines_with_return_concatenation() {
        let escaped = escape_applescript("line one\nline \"two\"\\tail");
        assert!(
            !escaped.contains('\n'),
            "no raw newline may survive: {escaped}"
        );
        assert!(
            escaped.contains("\" & return & \""),
            "must join lines with AppleScript return: {escaped}"
        );
        assert!(escaped.contains("\\\""), "quotes still escaped: {escaped}");
        assert!(
            escaped.contains("\\\\"),
            "backslashes still escaped: {escaped}"
        );
        assert_eq!(escaped, "line one\" & return & \"line \\\"two\\\"\\\\tail");
    }

    #[test]
    fn notification_script_has_no_bare_newlines_in_its_literal() {
        let script = notification_script("失败\n第二行", "「x」下载失败：err\nline2");
        assert!(
            !script.contains('\n'),
            "script must be a single line: {script}"
        );
        assert!(script.contains(" & return & "));
        assert!(script.starts_with("display notification \""));
        assert!(script.contains(" with title \"Aether "));
    }

    #[test]
    fn reveal_path_selects_a_directory_or_a_file() {
        let chosen = reveal_task_path("/downloads", Some("movie.mp4"));
        #[cfg(target_os = "linux")]
        assert_eq!(chosen, Some(std::path::PathBuf::from("/downloads")));
        #[cfg(not(target_os = "linux"))]
        assert_eq!(
            chosen,
            Some(std::path::PathBuf::from("/downloads/movie.mp4"))
        );
        // No directory means no path at all; an empty file name falls back to
        // the directory so a non-completed task still opens something useful.
        assert_eq!(reveal_task_path("  ", Some("movie.mp4")), None);
        #[cfg(target_os = "linux")]
        assert_eq!(
            reveal_task_path("/downloads", None),
            Some(std::path::PathBuf::from("/downloads"))
        );
        #[cfg(not(target_os = "linux"))]
        assert_eq!(
            reveal_task_path("/downloads", None),
            Some(std::path::PathBuf::from("/downloads"))
        );
    }

    #[test]
    fn reveal_never_claims_success_when_the_opener_fails() {
        let path = std::path::PathBuf::from("/downloads/movie.mp4");
        let outcome = reveal_task(Some(path.clone()), |_| false);
        assert_eq!(outcome, RevealOutcome::Failed(path.clone()));
        let outcome = reveal_task(Some(path.clone()), |_| true);
        assert_eq!(outcome, RevealOutcome::Opened(path));
        let outcome = reveal_task(None, |_| true);
        assert_eq!(outcome, RevealOutcome::NoPath);
    }

    /// CI runs this on a headless runner: the HKCU registration must really
    /// land in the registry (that part needs no desktop), the toast itself
    /// is best-effort — a session without a shell can refuse it — and the
    /// whole path must never panic.
    #[cfg(windows)]
    #[test]
    fn toast_registers_the_aumid_and_never_panics() {
        super::send_notification("Aether test", "hello from CI");
        let key = format!(r"HKCU\Software\Classes\AppUserModelId\{}", super::AUMID);
        let status = std::process::Command::new("reg")
            .args(["query", &key, "/v", "DisplayName"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("reg query must run");
        assert!(status.success(), "AUMID must be registered under HKCU");
    }
}
