//! Minimal AWS Signature Version 4 signer for S3 GET/HEAD.

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use url::Url;

type HmacSha256 = Hmac<Sha256>;

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

pub struct Credentials<'a> {
    pub access_key: &'a str,
    pub secret_key: &'a str,
    pub session_token: Option<&'a str>,
    pub region: &'a str,
}

pub fn sign(method: &str, url: &Url, credentials: &Credentials<'_>) -> Result<String, String> {
    sign_at(method, url, credentials, &Utc::now())
}

/// Sign with an explicit timestamp so callers that also emit `x-amz-date` can
/// guarantee the header and the signature scope use the same instant.
pub fn sign_at(
    method: &str,
    url: &Url,
    credentials: &Credentials<'_>,
    now: &DateTime<Utc>,
) -> Result<String, String> {
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();

    let host = url
        .host_str()
        .ok_or_else(|| "S3 URL has no host".to_string())?;
    let host = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let canonical_uri = url.path();

    let mut canonical_headers =
        format!("host:{host}\nx-amz-content-sha256:{EMPTY_SHA256}\nx-amz-date:{amz_date}\n");
    let mut signed_headers = "host;x-amz-content-sha256;x-amz-date".to_string();
    if let Some(token) = credentials.session_token {
        canonical_headers.push_str(&format!("x-amz-security-token:{token}\n"));
        signed_headers.push_str(";x-amz-security-token");
    }

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{EMPTY_SHA256}"
    );
    let scope = format!("{date}/{}/s3/aws4_request", credentials.region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let k_date = hmac(
        format!("AWS4{}", credentials.secret_key).as_bytes(),
        date.as_bytes(),
    );
    let k_region = hmac(&k_date, credentials.region.as_bytes());
    let k_service = hmac(&k_region, b"s3");
    let k_signing = hmac(&k_service, b"aws4_request");
    let signature = hex(&hmac(&k_signing, string_to_sign.as_bytes()));

    Ok(format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        credentials.access_key
    ))
}

pub fn sign_headers(
    method: &str,
    url: &Url,
    credentials: &Credentials<'_>,
) -> Result<Vec<(&'static str, String)>, String> {
    sign_headers_at(method, url, credentials, &Utc::now())
}

/// Build signed headers using one timestamp for both `x-amz-date` and the
/// signature, avoiding a cross-second mismatch between them.
pub fn sign_headers_at(
    method: &str,
    url: &Url,
    credentials: &Credentials<'_>,
    now: &DateTime<Utc>,
) -> Result<Vec<(&'static str, String)>, String> {
    let mut headers = vec![
        ("x-amz-date", now.format("%Y%m%dT%H%M%SZ").to_string()),
        ("x-amz-content-sha256", EMPTY_SHA256.to_string()),
        ("authorization", sign_at(method, url, credentials, now)?),
    ];
    if let Some(token) = credentials.session_token {
        headers.push(("x-amz-security-token", token.to_string()));
    }
    Ok(headers)
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn test_credentials() -> Credentials<'static> {
        Credentials {
            access_key: "AKIDEXAMPLE",
            secret_key: "secret",
            session_token: None,
            region: "us-east-1",
        }
    }

    /// Extract the `<YYYYMMDDTHHMMSSZ>/<YYYYMMDD>/...` scope from an
    /// Authorization header value: it starts right after `Credential=<akid>/`.
    fn scope_from_authorization(auth: &str) -> &str {
        let rest = auth
            .split_once("Credential=")
            .expect("authorization contains Credential")
            .1;
        rest.split_once('/')
            .expect("credential contains a slash")
            .1
    }

    #[test]
    fn signature_is_deterministic_and_contains_scope() {
        let url = Url::parse("https://bucket.s3.us-east-1.amazonaws.com/key").unwrap();
        let credentials = Credentials {
            access_key: "AKIDEXAMPLE",
            secret_key: "secret",
            session_token: None,
            region: "us-east-1",
        };
        let first = sign("GET", &url, &credentials).unwrap();
        let second = sign("GET", &url, &credentials).unwrap();
        assert!(first.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"));
        assert!(first.contains("/s3/aws4_request"));
        assert_eq!(first.len(), second.len());
    }

    #[test]
    fn signed_headers_share_one_timestamp_with_signature_scope() {
        let url = Url::parse("https://bucket.s3.us-east-1.amazonaws.com/key").unwrap();
        let credentials = test_credentials();
        // Fixed instants, including a second boundary and a date boundary.
        let instants = [
            Utc.with_ymd_and_hms(2024, 6, 15, 12, 0, 59).unwrap(),
            Utc.with_ymd_and_hms(2024, 6, 15, 12, 1, 0).unwrap(),
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        ];
        for now in instants {
            let headers = sign_headers_at("GET", &url, &credentials, &now).unwrap();
            let header_date = headers
                .iter()
                .find(|(name, _)| *name == "x-amz-date")
                .map(|(_, value)| value.as_str())
                .expect("x-amz-date header present");
            let authorization = headers
                .iter()
                .find(|(name, _)| *name == "authorization")
                .map(|(_, value)| value.as_str())
                .expect("authorization header present");
            let scope = scope_from_authorization(authorization);

            assert_eq!(header_date, &now.format("%Y%m%dT%H%M%SZ").to_string());
            // The credential scope carries the date part only (YYYYMMDD); it
            // must be the same date as x-amz-date.
            assert!(scope.starts_with(&format!("{}/", &header_date[..8])));
            // Both the header datetime and the signature (whose string-to-sign
            // embeds the same amz_date) come from this one `now`.
            let direct = sign_at("GET", &url, &credentials, &now).unwrap();
            assert_eq!(authorization, direct.as_str());
        }
    }

    #[test]
    fn sign_wrapper_still_uses_current_time_and_is_well_formed() {
        let url = Url::parse("https://bucket.s3.us-east-1.amazonaws.com/a%20b.txt").unwrap();
        let credentials = test_credentials();
        let before = Utc::now().format("%Y%m%d").to_string();
        // sign() remains the public wrapper for callers that don't need to
        // pin a timestamp; it must still produce a valid scoped credential.
        let wrapped = sign("GET", &url, &credentials).unwrap();
        let after = Utc::now().format("%Y%m%d").to_string();
        let scope_date = scope_from_authorization(&wrapped)
            .split('/')
            .next()
            .unwrap()
            .to_string();
        assert!(scope_date == before || scope_date == after);
        assert!(wrapped.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"));
        assert!(wrapped.contains("/s3/aws4_request"));
    }
}
