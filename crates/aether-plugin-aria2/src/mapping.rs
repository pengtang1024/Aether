//! Translation helpers between Aether task records and aria2 status objects.

use std::path::Path;

use serde_json::{json, Map, Value};

/// aria2 sends sizes as strings with optional `K`/`M`/`G` suffixes.
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, scale) = match text.chars().last()? {
        'k' | 'K' => (&text[..text.len() - 1], 1024_u64),
        'm' | 'M' => (&text[..text.len() - 1], 1024_u64.pow(2)),
        'g' | 'G' => (&text[..text.len() - 1], 1024_u64.pow(3)),
        _ => (text, 1),
    };
    let value = number.parse::<f64>().ok()?;
    (value >= 0.0).then_some((value * scale as f64) as u64)
}

/// Strip `user:password@` from a URI before it is echoed back to a client.
/// Task URIs are returned verbatim by aria2; credentials embedded in a URL
/// must not leak through `tellStopped`/`getUris`/`getServers`.
pub fn redact_uri(uri: &str) -> String {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return uri.to_string();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let Some(at) = rest[..authority_end].rfind('@') else {
        return uri.to_string();
    };
    format!("{scheme}://{}", &rest[at + 1..])
}

/// Aether task ids are `task-<nanoseconds>`; aria2 GIDs are 16 hex chars.
/// The suffix fits a u64, so the mapping is stable and reversible.
pub fn gid(task_id: &str) -> String {
    if let Some(suffix) = task_id.strip_prefix("task-") {
        if let Ok(value) = suffix.parse::<u64>() {
            return format!("{value:016x}");
        }
    }
    format!("{:016x}", fnv1a(task_id.as_bytes()))
}

pub fn task_id_from_gid(gid: &str) -> Option<String> {
    u64::from_str_radix(gid, 16)
        .ok()
        .map(|value| format!("task-{value}"))
}

pub fn status(state: &str) -> &'static str {
    match state {
        "running" => "active",
        "queued" => "waiting",
        "paused" => "paused",
        "completed" => "complete",
        "failed" => "error",
        "canceled" => "removed",
        _ => "waiting",
    }
}

/// Spread a task-level downloaded byte count over its files by size weight.
///
/// Each file gets `floor(downloaded * size / total)`, computed in `u128` so a
/// large torrent cannot overflow. A file never reports more than its own
/// length, and an unknown/zero total yields all zeros.
pub fn apportion_completed(downloaded: u64, total: u64, sizes: &[u64]) -> Vec<u64> {
    if total == 0 {
        return vec![0; sizes.len()];
    }
    let downloaded = downloaded.min(total);
    let total = u128::from(total);
    sizes
        .iter()
        .map(|&size| {
            let share = u128::from(size) * u128::from(downloaded) / total;
            share.min(u128::from(size)) as u64
        })
        .collect()
}

/// Classify a bridge reply as a transport failure worth dropping the cached
/// daemon connection for.
///
/// `bridge::handle` flattens both JSON-RPC business errors and
/// `DaemonClient::call` transport failures into the same `error` object. The
/// transport strings are the only distinguishing signal available here;
/// daemon business errors carry their own message and must keep the client.
pub fn is_transport_error(reply: &Value) -> bool {
    let Some(message) = reply
        .get("error")
        .and_then(Value::as_object)
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    const TRANSPORT_PREFIXES: &[&str] = &[
        "cannot reach the daemon at",
        "daemon write failed:",
        "daemon read failed:",
        "daemon closed the connection",
        "daemon reply:",
    ];
    TRANSPORT_PREFIXES
        .iter()
        .any(|prefix| message.starts_with(prefix))
}

/// Build the aria2 `tellStatus`-shaped object. `keys` matches aria2's
/// projection parameter: absent means the full object.
pub fn task_object(task: &Value, keys: Option<&[String]>, download_dir: &str) -> Value {
    let id = task.get("id").and_then(Value::as_str).unwrap_or_default();
    let state = task
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("queued");
    let filename = task
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let dir = task
        .get("target_dir")
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty())
        .unwrap_or(download_dir);
    let files = task.get("files").and_then(Value::as_array);
    let total = task
        .get("total")
        .and_then(Value::as_u64)
        .or_else(|| {
            files.map(|files| {
                files
                    .iter()
                    .map(|file| file.get("size").and_then(Value::as_u64).unwrap_or(0))
                    .sum()
            })
        })
        .unwrap_or(0);
    let completed = task.get("downloaded").and_then(Value::as_u64).unwrap_or(0);
    let url = task.get("url").and_then(Value::as_str).unwrap_or_default();
    let url = redact_uri(url);
    let completed_state = state == "completed";

    let file_objects = match files {
        Some(files) if !files.is_empty() => {
            let sizes = files
                .iter()
                .map(|file| file.get("size").and_then(Value::as_u64).unwrap_or(0))
                .collect::<Vec<_>>();
            let shares = if completed_state {
                sizes.clone()
            } else {
                apportion_completed(completed, total, &sizes)
            };
            files
                .iter()
                .enumerate()
                .map(|(index, file)| {
                    let relative = file
                        .get("relative_path")
                        .and_then(Value::as_str)
                        .unwrap_or(filename);
                    let size = sizes[index];
                    json!({
                        "index": (index + 1).to_string(),
                        "path": Path::new(dir).join(relative).to_string_lossy(),
                        "length": size.to_string(),
                        "completedLength": shares[index].min(size).to_string(),
                        "selected": "true",
                        "uris": [{ "uri": url, "status": "used" }],
                    })
                })
                .collect::<Vec<_>>()
        }
        _ => vec![json!({
            "index": "1",
            "path": Path::new(dir).join(filename).to_string_lossy(),
            "length": total.to_string(),
            "completedLength": completed.to_string(),
            "selected": "true",
            "uris": [{ "uri": url, "status": "used" }],
        })],
    };

    let mut object = Map::new();
    object.insert("gid".into(), json!(gid(id)));
    object.insert("status".into(), json!(status(state)));
    object.insert("totalLength".into(), json!(total.to_string()));
    object.insert("completedLength".into(), json!(completed.to_string()));
    object.insert("uploadLength".into(), json!("0"));
    object.insert(
        "downloadSpeed".into(),
        json!(task
            .get("speed_bps")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .to_string()),
    );
    object.insert("uploadSpeed".into(), json!("0"));
    object.insert(
        "connections".into(),
        json!(task
            .get("settings")
            .and_then(|settings| settings.get("connections"))
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .to_string()),
    );
    object.insert("numSeeders".into(), json!("0"));
    object.insert("seeder".into(), json!("false"));
    object.insert("pieceLength".into(), json!("0"));
    object.insert("numPieces".into(), json!("0"));
    object.insert("bitfield".into(), json!(""));
    object.insert("dir".into(), json!(dir));
    object.insert("files".into(), Value::Array(file_objects));
    object.insert("followedBy".into(), json!([]));
    object.insert("following".into(), json!(""));
    object.insert("belongsTo".into(), json!(""));

    if let Some(message) = task.get("error_message").and_then(Value::as_str) {
        if !message.is_empty() {
            object.insert("errorCode".into(), json!("1"));
            object.insert("errorMessage".into(), json!(message));
        }
    }
    if task.get("plugin_id").and_then(Value::as_str) == Some("bt") {
        object.insert(
            "bittorrent".into(),
            json!({
                "announceList": [],
                "comment": "",
                "creationDate": "0",
                "mode": "multi",
                "info": { "name": filename },
            }),
        );
    }

    match keys {
        Some(keys) => {
            let wanted = keys
                .iter()
                .map(String::as_str)
                .collect::<std::collections::HashSet<_>>();
            Value::Object(
                object
                    .into_iter()
                    .filter(|(key, _)| wanted.contains(key.as_str()))
                    .collect(),
            )
        }
        None => Value::Object(object),
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_uri_credentials() {
        assert_eq!(
            redact_uri("http://alice:s3cretpass@example.test/x.bin"),
            "http://example.test/x.bin"
        );
        assert_eq!(
            redact_uri("https://user@example.test:8443/a?b=1"),
            "https://example.test:8443/a?b=1"
        );
        // Nothing to redact stays byte-identical.
        assert_eq!(
            redact_uri("https://example.test/x.bin"),
            "https://example.test/x.bin"
        );
        assert_eq!(redact_uri("not a uri"), "not a uri");
    }

    fn bt_task(state: &str, downloaded: u64) -> Value {
        json!({
            "id": "task-1",
            "state": state,
            "filename": "bundle",
            "target_dir": "/tmp/dl",
            "total": 1000,
            "downloaded": downloaded,
            "files": [
                { "relative_path": "a.bin", "size": 200 },
                { "relative_path": "b.bin", "size": 300 },
                { "relative_path": "c.bin", "size": 500 },
            ],
        })
    }

    fn file_completed(object: &Value) -> Vec<u64> {
        object["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["completedLength"].as_str().unwrap().parse().unwrap())
            .collect()
    }

    #[test]
    fn multi_file_progress_is_apportioned_by_size() {
        let object = task_object(&bt_task("running", 300), None, "/fallback");
        let completed = file_completed(&object);
        assert_eq!(completed, vec![60, 90, 150]);
        assert!(completed.iter().any(|&value| value > 0));
        for (&value, length) in completed.iter().zip([200, 300, 500]) {
            assert!(value <= length);
        }
    }

    #[test]
    fn multi_file_completed_state_reports_full_length() {
        let object = task_object(&bt_task("completed", 1000), None, "/fallback");
        assert_eq!(file_completed(&object), vec![200, 300, 500]);
    }

    #[test]
    fn unknown_or_zero_total_yields_zero_progress() {
        let mut task = bt_task("running", 500);
        task["total"] = json!(0);
        assert_eq!(
            file_completed(&task_object(&task, None, "/fallback")),
            vec![0, 0, 0]
        );
    }

    #[test]
    fn apportion_never_exceeds_length_after_rounding() {
        let shares = apportion_completed(999, 1000, &[1, 1, 998]);
        assert!(shares.iter().zip([1, 1, 998]).all(|(&c, len)| c <= len));
        assert_eq!(
            apportion_completed(1000, 1000, &[1, 1, 998]),
            vec![1, 1, 998]
        );
    }

    #[test]
    fn single_file_branch_keeps_raw_downloaded() {
        let task = json!({
            "id": "task-2", "state": "running", "filename": "one.bin",
            "total": 100, "downloaded": 40,
        });
        let object = task_object(&task, None, "/fallback");
        assert_eq!(object["files"][0]["completedLength"], json!("40"));
    }

    #[test]
    fn transport_errors_are_distinguished_from_business_errors() {
        let business = json!({"error": {"code": 1, "message": "GID abc not found"}});
        assert!(!is_transport_error(&business));
        assert!(!is_transport_error(&json!({
            "error": {"code": -32601, "message": "method not found: nope"}
        })));
        assert!(!is_transport_error(&json!({"result": "OK"})));
        for message in [
            "cannot reach the daemon at /tmp/x.sock",
            "daemon write failed: broken pipe",
            "daemon read failed: connection reset",
            "daemon closed the connection",
            "daemon reply: expected value",
        ] {
            assert!(is_transport_error(
                &json!({"error": {"code": 1, "message": message}})
            ));
        }
    }
}
