//! Staging state for S3 resume validation.
//!
//! A single state file lives next to the staged object in the task's staging
//! directory. It records the source URL, the object's opaque ETag, its size and
//! the target filename. A staged prefix is only trusted when the current HEAD
//! response still matches all four fields, including a present ETag.

use std::fs;
use std::io;
use std::path::Path;

use serde_json::{json, Value};

pub const STATE_FILE: &str = ".aether-s3-state.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    pub url: String,
    /// Opaque token from the HEAD response, stored verbatim (quotes included).
    pub etag: Option<String>,
    pub size: Option<u64>,
    pub filename: String,
}

impl ResumeState {
    /// Load a state file. A missing, malformed or incomplete file is treated
    /// as "no state", which makes the caller fall back to a full download.
    pub fn read(staging: &Path) -> Option<Self> {
        let text = fs::read_to_string(staging.join(STATE_FILE)).ok()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        let url = value.get("url")?.as_str()?.to_owned();
        let filename = value.get("filename")?.as_str()?.to_owned();
        let etag = value
            .get("etag")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let size = value.get("size").and_then(Value::as_u64);
        Some(Self {
            url,
            etag,
            size,
            filename,
        })
    }

    pub fn write(
        staging: &Path,
        url: &str,
        etag: Option<&str>,
        size: Option<u64>,
        filename: &str,
    ) -> io::Result<()> {
        let value = json!({
            "url": url,
            "etag": etag,
            "size": size,
            "filename": filename,
        });
        fs::write(staging.join(STATE_FILE), value.to_string())
    }

    pub fn remove(staging: &Path) {
        let _ = fs::remove_file(staging.join(STATE_FILE));
    }

    /// Whether the staged prefix was produced from the same object version.
    ///
    /// The ETag is only ever compared as an opaque string. A missing/empty
    /// token on either side means "cannot verify", so no resume is allowed.
    /// Multipart/SSE ETags are not content hashes; that is fine here because
    /// this is an equality check, not integrity verification.
    pub fn matches(
        &self,
        url: &str,
        etag: Option<&str>,
        size: Option<u64>,
        filename: &str,
    ) -> bool {
        let (Some(saved), Some(current)) = (self.etag.as_deref(), etag) else {
            return false;
        };
        if saved.is_empty() || current.is_empty() {
            return false;
        }
        self.url == url && saved == current && self.size == size && self.filename == filename
    }
}
