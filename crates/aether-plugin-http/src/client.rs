//! HTTP client construction, probing and filename handling.

use std::sync::Arc;
use std::time::Duration;

use crate::dns;
use aether_plugin_sdk::fsutil::sanitize_filename;
use aether_plugin_sdk::{Init, ProxyMode};
use percent_encoding::percent_decode_str;
use reqwest::blocking::{Client, Response};
use reqwest::header::{
    ACCEPT_RANGES, CONNECTION, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    COOKIE, ETAG, HOST, RANGE, REFERER, TE, TRANSFER_ENCODING, UPGRADE, USER_AGENT,
};
use reqwest::StatusCode;
use thiserror::Error;

/// Shorthand for the reqwest header map type.
pub type HeaderMap = reqwest::header::HeaderMap;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("http client: {0}")]
    Reqwest(#[from] reqwest::Error),

    #[error("invalid proxy configuration: {0}")]
    Proxy(String),

    #[error("invalid DNS configuration: {0}")]
    Resolver(String),
}

#[derive(Debug, Clone)]
pub struct ProbeInfo {
    pub supported: bool,
    pub protocol: Option<String>,
    /// Negotiated HTTP version (`h2`, `http/1.1`, …) as reported by reqwest.
    pub http_version: Option<String>,
    pub final_url: String,
    pub size: Option<u64>,
    pub etag: Option<String>,
    pub content_type: Option<String>,
    pub filename: Option<String>,
    pub accept_ranges: bool,
    pub reason: Option<String>,
}

impl ProbeInfo {
    fn unsupported(url: &str, reason: impl Into<String>) -> Self {
        Self {
            supported: false,
            protocol: None,
            http_version: None,
            final_url: url.to_string(),
            size: None,
            etag: None,
            content_type: None,
            filename: None,
            accept_ranges: false,
            reason: Some(reason.into()),
        }
    }
}

/// Which HTTP version a client is allowed to negotiate.
///
/// With h2 the whole task shares one connection pool and reqwest multiplexes
/// every range onto the first TCP connection, so per-connection limits on the
/// origin cap the *task*, not the connection. Segmented downloads therefore
/// ask for HTTP/1.1, where each concurrent request necessarily gets its own
/// TCP connection. `Auto` stays the default for single-connection tasks and
/// is the fallback for h2-only origins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpVersion {
    Auto,
    Http1Only,
}

pub fn build_client(init: &Init) -> Result<Client, ClientError> {
    build_client_with_auth(init, None)
}

/// Build a client with an optional HTTP Basic Authorization header.
pub fn build_client_with_auth(
    init: &Init,
    auth: Option<(&str, &str)>,
) -> Result<Client, ClientError> {
    build_client_custom(init, None, auth)
}

/// Build a client with a custom User-Agent and optional Basic auth.
///
/// Precedence for the user agent: the explicit per-call one (task/plugin
/// specific) wins, then the daemon-wide user agent from `Init::network`, then
/// the built-in `Aether/<version>` default.
pub fn build_client_custom(
    init: &Init,
    user_agent: Option<&str>,
    auth: Option<(&str, &str)>,
) -> Result<Client, ClientError> {
    build_client_with_protocol(init, user_agent, auth, HttpVersion::Auto)
}

/// Same as [`build_client_custom`] but pins (or leaves free) the negotiated
/// HTTP version.
pub fn build_client_with_protocol(
    init: &Init,
    user_agent: Option<&str>,
    auth: Option<(&str, &str)>,
    version: HttpVersion,
) -> Result<Client, ClientError> {
    let network = init.network.as_ref();
    let user_agent = user_agent
        .map(ToOwned::to_owned)
        .or_else(|| network.and_then(|config| config.user_agent.clone()))
        .unwrap_or_else(|| {
            format!(
                "Aether/{} (+https://github.com/pengtang1024/Aether)",
                init.host_version
            )
        });

    let mut headers = reqwest::header::HeaderMap::new();
    if let Some((username, password)) = auth {
        let encoded = base64_encode(format!("{username}:{password}").as_bytes());
        let value = reqwest::header::HeaderValue::from_str(&format!("Basic {encoded}"))
            .map_err(|error| ClientError::Proxy(format!("invalid Basic auth header: {error}")))?;
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    // Daemon-wide default headers; a per-task header of the same name
    // overrides these because `apply_headers` inserts per request.
    if let Some(defaults) = network.and_then(|config| config.default_headers.as_ref()) {
        for (name, value) in defaults {
            let Ok(name) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) else {
                eprintln!("aether-plugin-http: skipping invalid header name {name:?}");
                continue;
            };
            let Ok(value) = reqwest::header::HeaderValue::from_str(value) else {
                eprintln!("aether-plugin-http: skipping invalid value for header {name:?}");
                continue;
            };
            headers.insert(name, value);
        }
    }

    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .default_headers(headers)
        .user_agent(user_agent);

    if version == HttpVersion::Http1Only {
        // One concurrent request per TCP connection: no h2 multiplexing, so
        // the origin's per-connection limits apply per shard as intended.
        builder = builder.http1_only();
    }

    if let Some(config) = network {
        // Binding a wildcard address restricts connections to one family; the
        // resolver applies the same filter for resolved hostnames.
        if let Some(local_address) = config.local_address() {
            builder = builder.local_address(local_address);
        }
        if config
            .dns
            .as_ref()
            .is_some_and(|servers| !servers.is_empty())
        {
            let resolver = dns::custom_resolver(config).map_err(ClientError::Resolver)?;
            builder = builder.dns_resolver(Arc::new(resolver));
        }
    }

    if let Some(proxy) = &init.proxy {
        match proxy.mode {
            ProxyMode::Direct => {
                builder = builder.no_proxy();
            }
            ProxyMode::System => {}
            ProxyMode::Custom => {
                let url = proxy
                    .url
                    .as_deref()
                    .ok_or_else(|| ClientError::Proxy("custom proxy requires a URL".into()))?;
                let mut configured = reqwest::Proxy::all(url)?;
                if let (Some(username), Some(password)) = (&proxy.username, &proxy.password) {
                    configured = configured.basic_auth(username, password);
                }
                builder = builder.proxy(configured);
            }
        }
    }

    Ok(builder.build()?)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let value = (b0 << 16) | (b1 << 8) | b2;
        output.push(TABLE[((value >> 18) & 0x3f) as usize] as char);
        output.push(TABLE[((value >> 12) & 0x3f) as usize] as char);
        output.push(if chunk.len() > 1 {
            TABLE[((value >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            TABLE[(value & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    output
}

/// Probe an HTTP(S) URL. Network errors are returned as `supported: false`
/// with a reason so the Host can try another plugin.
/// Header names that must not be overridden from task settings: the download
/// engine owns them (or they break the HTTP connection semantics).
const FORBIDDEN_SETTING_HEADERS: &[reqwest::header::HeaderName] = &[
    RANGE,
    HOST,
    CONTENT_LENGTH,
    CONNECTION,
    TRANSFER_ENCODING,
    TE,
    UPGRADE,
];

/// Build extra per-request headers from task settings.
///
/// Recognized keys: `referrer`, `user_agent`, `cookies` (string or object) and
/// `headers` (object). Control headers inside `headers` are rejected so they
/// cannot break segmented downloads; `COOKIE`/`REFERER`/`USER_AGENT` given
/// through their dedicated keys take precedence over the `headers` object.
pub fn headers_from_settings(settings: &serde_json::Value) -> Result<HeaderMap, ClientError> {
    let mut headers = HeaderMap::new();

    if let Some(map) = settings
        .get("headers")
        .and_then(serde_json::Value::as_object)
    {
        for (name, value) in map {
            let Some(value) = value.as_str() else {
                return Err(ClientError::Proxy(format!(
                    "header {name} must be a string"
                )));
            };
            let name =
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                    ClientError::Proxy(format!("invalid header name {name}: {error}"))
                })?;
            if FORBIDDEN_SETTING_HEADERS.contains(&name) {
                return Err(ClientError::Proxy(format!(
                    "header {name} is managed by the download engine"
                )));
            }
            let value = reqwest::header::HeaderValue::from_str(value).map_err(|error| {
                ClientError::Proxy(format!("invalid value for header {name}: {error}"))
            })?;
            headers.insert(name, value);
        }
    }

    if let Some(referrer) = settings.get("referrer").and_then(serde_json::Value::as_str) {
        let value = reqwest::header::HeaderValue::from_str(referrer)
            .map_err(|error| ClientError::Proxy(format!("invalid referrer: {error}")))?;
        headers.insert(REFERER, value);
    }

    if let Some(agent) = settings
        .get("user_agent")
        .and_then(serde_json::Value::as_str)
    {
        let value = reqwest::header::HeaderValue::from_str(agent)
            .map_err(|error| ClientError::Proxy(format!("invalid user_agent: {error}")))?;
        headers.insert(USER_AGENT, value);
    }

    match settings.get("cookies") {
        Some(serde_json::Value::String(raw)) => {
            let value = reqwest::header::HeaderValue::from_str(raw)
                .map_err(|error| ClientError::Proxy(format!("invalid cookies: {error}")))?;
            headers.insert(COOKIE, value);
        }
        Some(serde_json::Value::Object(map)) => {
            let pairs = map
                .iter()
                .map(|(name, value)| {
                    let value = value.as_str().ok_or_else(|| {
                        ClientError::Proxy(format!("cookie {name} must be a string"))
                    })?;
                    Ok(format!("{name}={value}"))
                })
                .collect::<Result<Vec<_>, ClientError>>()?;
            let raw = pairs.join("; ");
            let value = reqwest::header::HeaderValue::from_str(&raw)
                .map_err(|error| ClientError::Proxy(format!("invalid cookies: {error}")))?;
            headers.insert(COOKIE, value);
        }
        _ => {}
    }

    Ok(headers)
}

/// Apply the extra headers to a request builder.
pub fn apply_headers(
    request: reqwest::blocking::RequestBuilder,
    headers: &HeaderMap,
) -> reqwest::blocking::RequestBuilder {
    request.headers(headers.clone())
}

/// Default wall-clock ceiling for one probe request. The client itself only
/// has a *connect* timeout: a mirror accepting TCP but never answering would
/// otherwise block until the daemon's stall watchdog. Request-level
/// `.timeout()` is applied per probe, never on the shared client, so large
/// downloads keep their unlimited body timeout.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

pub fn probe(client: &Client, input: &str) -> ProbeInfo {
    probe_with(client, input, &HeaderMap::new())
}

/// Probe a URL with extra per-request headers (referrer-based hotlink
/// protection needs them to see the real response).
pub fn probe_with(client: &Client, input: &str, extra: &HeaderMap) -> ProbeInfo {
    probe_with_timeout(client, input, extra, DEFAULT_PROBE_TIMEOUT)
}

/// Same as [`probe_with`] but bounds every probe request by `timeout`, so a
/// hung mirror cannot stall the whole task. Kept as an internal variant so the
/// public probe API is unchanged.
pub fn probe_with_timeout(
    client: &Client,
    input: &str,
    extra: &HeaderMap,
    timeout: Duration,
) -> ProbeInfo {
    let url = match reqwest::Url::parse(input) {
        Ok(url) => url,
        Err(error) => return ProbeInfo::unsupported(input, format!("invalid URL: {error}")),
    };
    if !matches!(url.scheme(), "http" | "https") {
        return ProbeInfo::unsupported(input, "not an http(s) URL");
    }

    if let Ok(response) = apply_headers(client.head(url.clone()).timeout(timeout), extra).send() {
        if response.status().is_success() {
            let mut info = inspect(response, url.as_str(), false);
            verify_ranges(client, &url, extra, &mut info, false, timeout);
            return info;
        }
    }

    // Some servers reject HEAD. A one-byte GET still gives us the headers.
    let request = apply_headers(
        client
            .get(url.clone())
            .header(reqwest::header::RANGE, "bytes=0-0")
            .timeout(timeout),
        extra,
    );
    match request.send() {
        Ok(response) if response.status().is_success() => {
            let mut info = inspect(response, url.as_str(), true);
            verify_ranges(client, &url, extra, &mut info, true, timeout);
            info
        }
        Ok(response) => ProbeInfo {
            supported: true,
            protocol: Some(url.scheme().to_string()),
            http_version: version_label(response.version()),
            final_url: response.url().to_string(),
            size: content_length(&response),
            etag: header(&response, ETAG),
            content_type: header(&response, CONTENT_TYPE),
            filename: filename_from_response(&response, &url),
            accept_ranges: header(&response, ACCEPT_RANGES)
                .is_some_and(|value| value.eq_ignore_ascii_case("bytes")),
            reason: Some(format!("HTTP {}", response.status())),
        },
        Err(error) => ProbeInfo {
            // The URL looked valid; keep it addable so the download attempt
            // surfaces a retryable error instead of "no plugin supports this".
            supported: true,
            protocol: Some(url.scheme().to_string()),
            http_version: None,
            final_url: url.to_string(),
            size: None,
            etag: None,
            content_type: None,
            filename: filename_from_url(&url),
            accept_ranges: false,
            reason: Some(format!("probe failed: {error}")),
        },
    }
}

fn inspect(response: Response, requested_url: &str, ranged_request: bool) -> ProbeInfo {
    let url = reqwest::Url::parse(requested_url).ok();
    let final_url = response.url().clone();
    let status = response.status();
    let total = content_range_total(&response).or_else(|| content_length(&response));
    let accept_ranges = (ranged_request && status == StatusCode::PARTIAL_CONTENT)
        || header(&response, ACCEPT_RANGES)
            .is_some_and(|value| value.eq_ignore_ascii_case("bytes"));

    ProbeInfo {
        supported: true,
        protocol: url.as_ref().map(|url| url.scheme().to_string()),
        http_version: version_label(response.version()),
        final_url: final_url.to_string(),
        size: total,
        etag: header(&response, ETAG),
        content_type: header(&response, CONTENT_TYPE),
        filename: filename_from_response(&response, &final_url),
        accept_ranges,
        reason: (!status.is_success()).then(|| format!("HTTP {status}")),
    }
}

/// Short label for the negotiated version, used in logs and probe results.
fn version_label(version: reqwest::Version) -> Option<String> {
    let label = match version {
        reqwest::Version::HTTP_09 => "http/0.9",
        reqwest::Version::HTTP_10 => "http/1.0",
        reqwest::Version::HTTP_11 => "http/1.1",
        reqwest::Version::HTTP_2 => "h2",
        reqwest::Version::HTTP_3 => "h3",
        _ => return None,
    };
    Some(label.to_string())
}

/// `Accept-Ranges: bytes` is a promise some servers do not keep. Verify with
/// a real one-byte Range request before enabling segmented downloads.
fn verify_ranges(
    client: &Client,
    url: &reqwest::Url,
    extra: &HeaderMap,
    info: &mut ProbeInfo,
    already_ranged: bool,
    timeout: Duration,
) {
    if !info.accept_ranges || already_ranged {
        return;
    }
    let request = apply_headers(
        client
            .get(url.clone())
            .header(RANGE, "bytes=0-0")
            .timeout(timeout),
        extra,
    );
    match request.send() {
        Ok(response) if response.status() == StatusCode::PARTIAL_CONTENT => {}
        _ => info.accept_ranges = false,
    }
}

fn header(response: &Response, name: reqwest::header::HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}

fn content_length(response: &Response) -> Option<u64> {
    header(response, CONTENT_LENGTH)?.parse().ok()
}

fn content_range_total(response: &Response) -> Option<u64> {
    let value = header(response, CONTENT_RANGE)?;
    value.rsplit_once('/')?.1.parse().ok()
}

fn filename_from_response(response: &Response, url: &reqwest::Url) -> Option<String> {
    header(response, CONTENT_DISPOSITION)
        .and_then(|value| filename_from_disposition(&value))
        .or_else(|| filename_from_url(url))
}

pub fn filename_from_url(url: &reqwest::Url) -> Option<String> {
    let last = url.path_segments()?.next_back()?;
    let decoded = percent_decode_str(last).decode_utf8_lossy();
    sanitize_filename(&decoded)
}

/// Split a `Content-Disposition` value on `;` while honoring quoted strings.
///
/// RFC 6266 quoted-string values may themselves contain `;` (for example
/// `filename="report;final.zip"`), so a bare `str::split(';')` truncates them.
/// Backslash escapes inside quotes are tracked as well so an escaped quote
/// cannot accidentally end the quoted region.
fn split_disposition_params(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;

    for (index, ch) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&value[start..index]);
                // `;` is a single ASCII byte, so this is a char boundary.
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&value[start..]);
    parts
}

/// Strip the optional surrounding quotes from a parameter value.
fn unquote_param_value(raw: &str) -> &str {
    let raw = raw.trim();
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

/// Decode an RFC 5987 extended value: `charset'language'percent-encoded-value`.
///
/// `language` may be empty (`UTF-8''name`) or present (`UTF-8'en'name`); the
/// filename is always the third field. Malformed values fall back to decoding
/// the whole string, preserving the previous best-effort behavior.
fn decode_rfc5987(raw: &str) -> String {
    let encoded = raw.splitn(3, '\'').nth(2).unwrap_or(raw);
    percent_decode_str(encoded).decode_utf8_lossy().into_owned()
}

pub fn filename_from_disposition(value: &str) -> Option<String> {
    let mut extended = None;
    let mut plain = None;

    for part in split_disposition_params(value) {
        let Some((name, raw_value)) = part.trim().split_once('=') else {
            continue;
        };
        let raw_value = unquote_param_value(raw_value);
        let name = name.trim();

        // Parameter names are case-insensitive per RFC 2045/6266.
        if name.eq_ignore_ascii_case("filename*") {
            if extended.is_none() {
                extended = Some(raw_value);
            }
        } else if name.eq_ignore_ascii_case("filename") {
            if plain.is_none() {
                plain = Some(raw_value);
            }
        }
    }

    // RFC 6266: filename* (RFC 5987) takes precedence over filename, no
    // matter which order the two parameters appear in the header.
    extended
        .map(decode_rfc5987)
        .and_then(|name| sanitize_filename(&name))
        .or_else(|| {
            plain
                .map(|raw| percent_decode_str(raw).decode_utf8_lossy())
                .and_then(|name| sanitize_filename(&name))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_disposition() {
        assert_eq!(
            filename_from_disposition("attachment; filename=\"report.pdf\"").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            filename_from_disposition("attachment; filename*=UTF-8''na%C3%AFve.txt").as_deref(),
            Some("naïve.txt")
        );
    }

    #[test]
    fn disposition_keeps_semicolon_inside_quotes() {
        // sanitize_filename only replaces < > : " | ? * and control chars;
        // ';' is left untouched, so the full quoted name survives.
        assert_eq!(
            filename_from_disposition("attachment; filename=\"report;final.zip\"").as_deref(),
            Some("report;final.zip")
        );
    }

    #[test]
    fn disposition_parameter_names_are_case_insensitive() {
        assert_eq!(
            filename_from_disposition("attachment; Filename=\"a.txt\"").as_deref(),
            Some("a.txt")
        );
        assert_eq!(
            filename_from_disposition("attachment; FILENAME=\"b.txt\"").as_deref(),
            Some("b.txt")
        );
        assert_eq!(
            filename_from_disposition("attachment; FILENAME*=UTF-8''c.txt").as_deref(),
            Some("c.txt")
        );
    }

    #[test]
    fn disposition_prefers_extended_filename_in_either_order() {
        let plain_first = "attachment; filename=old.txt; filename*=UTF-8''new%20name.txt";
        let extended_first = "attachment; filename*=UTF-8''new%20name.txt; filename=old.txt";
        assert_eq!(
            filename_from_disposition(plain_first).as_deref(),
            Some("new name.txt")
        );
        assert_eq!(
            filename_from_disposition(extended_first).as_deref(),
            Some("new name.txt")
        );
        // Mixed case on the extended parameter name as well.
        assert_eq!(
            filename_from_disposition(
                "attachment; FileName*=UTF-8''new%20name.txt; filename=old.txt"
            )
            .as_deref(),
            Some("new name.txt")
        );
    }

    #[test]
    fn disposition_decodes_rfc5987_utf8() {
        // sanitize_filename keeps non-ASCII characters as-is.
        assert_eq!(
            filename_from_disposition("attachment; filename*=UTF-8''%E4%B8%AD%E6%96%87.txt")
                .as_deref(),
            Some("中文.txt")
        );
    }

    #[test]
    fn disposition_without_filename_returns_none() {
        assert_eq!(filename_from_disposition("attachment"), None);
        assert_eq!(filename_from_disposition("attachment; size=42"), None);
    }

    #[test]
    fn extracts_filename_from_url() {
        let url = reqwest::Url::parse("https://example.com/files/hello%20world.bin?x=1").unwrap();
        assert_eq!(filename_from_url(&url).as_deref(), Some("hello world.bin"));
    }
}
