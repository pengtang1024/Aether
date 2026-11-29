//! Filesystem helpers shared by plugins.

use std::fs::File;
use std::io;

/// Write all bytes at an absolute offset, retrying short writes.
#[cfg(unix)]
pub fn write_all_at(file: &File, mut buffer: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buffer.is_empty() {
        let written = file.write_at(buffer, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write file chunk",
            ));
        }
        buffer = &buffer[written..];
        offset += written as u64;
    }
    Ok(())
}

#[cfg(windows)]
pub fn write_all_at(file: &File, mut buffer: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buffer.is_empty() {
        let written = file.seek_write(buffer, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write file chunk",
            ));
        }
        buffer = &buffer[written..];
        offset += written as u64;
    }
    Ok(())
}

/// Sanitize a remote filename for use inside a task's staging directory.
///
/// Drops directory components, control characters, Windows-reserved characters
/// and reserved device names. Returns `None` for empty, `.` or `..`.
pub fn sanitize_filename(name: &str) -> Option<String> {
    let name = name.rsplit(['/', '\\']).next()?.trim();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }

    let mut filtered: String = name
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect();

    if filtered.len() > 200 {
        // Back off to the nearest valid UTF-8 boundary before truncating:
        // `String::truncate` asserts that its argument is a char boundary.
        let mut end = 200;
        while !filtered.is_char_boundary(end) {
            end -= 1;
        }
        filtered.truncate(end);
    }

    // Win32 silently drops trailing dots when creating a file, so a recorded
    // filename like "report." would land on disk as "report" and later lookups
    // (finalize / reveal / resume) would miss it. Trim them after truncation so
    // a truncation that ends on a dot cannot reintroduce the mismatch.
    let trimmed = filtered.trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    filtered = trimmed.to_owned();

    let stem = filtered
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit())
    {
        filtered.insert(0, '_');
    }

    Some(filtered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_paths_and_reserved_names() {
        assert_eq!(sanitize_filename("a/b.txt").as_deref(), Some("b.txt"));
        assert_eq!(sanitize_filename("..").as_deref(), None);
        assert_eq!(sanitize_filename("CON").as_deref(), Some("_CON"));
        assert_eq!(sanitize_filename("a?b.txt").as_deref(), Some("a_b.txt"));
    }

    #[test]
    fn truncates_multibyte_filename_on_char_boundary_without_panic() {
        let result = sanitize_filename(&"中".repeat(100)).expect("filename should be sanitized");
        assert!(result.len() <= 200, "byte length must be capped at 200");
        // Result must still be well-formed UTF-8 and walkable via chars(),
        // with truncation landing on a character boundary (66 full chars).
        assert!(std::str::from_utf8(result.as_bytes()).is_ok());
        for (offset, _) in result.char_indices() {
            assert!(result.is_char_boundary(offset));
        }
        assert!(result.is_char_boundary(result.len()));
        assert_eq!(result.chars().count(), 66);
        assert_eq!(result, "中".repeat(66));
    }

    #[test]
    fn trims_trailing_dots() {
        assert_eq!(sanitize_filename("report.").as_deref(), Some("report"));
        assert_eq!(sanitize_filename("report...").as_deref(), Some("report"));
        assert_eq!(sanitize_filename("file.txt.").as_deref(), Some("file.txt"));
        // Trimming can create a brand new empty / dot-only name.
        assert_eq!(sanitize_filename("...").as_deref(), None);
        assert_eq!(sanitize_filename(".").as_deref(), None);
    }

    #[test]
    fn trims_trailing_dot_before_reserved_device_check() {
        // "CON." becomes "CON", so it must still get the leading underscore.
        assert_eq!(sanitize_filename("CON.").as_deref(), Some("_CON"));
        assert_eq!(sanitize_filename("com1.").as_deref(), Some("_com1"));
    }

    #[test]
    fn trims_trailing_dot_after_multibyte_truncation_without_panic() {
        // 100 Chinese chars = 300 bytes plus a trailing dot; truncation cuts
        // to 66 chars (198 bytes). Must not panic and must not end with a dot.
        let result = sanitize_filename(&("中".repeat(100) + "."))
            .expect("filename should be sanitized");
        assert!(result.len() <= 200, "byte length must be capped at 200");
        assert!(!result.ends_with('.'), "trailing dot must be trimmed");
        assert!(std::str::from_utf8(result.as_bytes()).is_ok());
        assert_eq!(result, "中".repeat(66));
        for (offset, _) in result.char_indices() {
            assert!(result.is_char_boundary(offset));
        }
        assert!(result.is_char_boundary(result.len()));
    }

    #[test]
    fn truncates_ascii_filename_to_200_bytes() {
        let result = sanitize_filename(&"a".repeat(250)).expect("filename should be sanitized");
        assert_eq!(result.len(), 200);
        assert_eq!(result, "a".repeat(200));
    }

    #[test]
    fn trims_dot_reintroduced_by_truncation() {
        // The 201st byte is a '.', so truncation leaves a trailing dot that
        // must also be removed: trim runs after truncation, not before.
        let name = "a".repeat(200) + "." + "b";
        let result = sanitize_filename(&name).expect("filename should be sanitized");
        assert_eq!(result, "a".repeat(200));
        assert!(!result.ends_with('.'));
    }

    #[test]
    fn truncates_exact_and_near_byte_boundary_without_panic() {
        // 66 Chinese chars = 198 bytes; adding "ab" lands exactly on 200.
        let exact = "中".repeat(66) + "ab";
        let result = sanitize_filename(&exact).expect("filename should be sanitized");
        assert_eq!(result.len(), 200);
        assert_eq!(result, exact);

        // 66 Chinese chars = 198 bytes; adding "abc" makes 201 bytes, so the
        // last ASCII byte is dropped and the result is still a valid boundary.
        let over = "中".repeat(66) + "abc";
        let result = sanitize_filename(&over).expect("filename should be sanitized");
        assert_eq!(result.len(), 200);
        assert_eq!(result, "中".repeat(66) + "ab");
        assert!(std::str::from_utf8(result.as_bytes()).is_ok());
        for (offset, _) in result.char_indices() {
            assert!(result.is_char_boundary(offset));
        }
        assert!(result.is_char_boundary(result.len()));
        assert_eq!(result.chars().count(), 68);
    }
}
