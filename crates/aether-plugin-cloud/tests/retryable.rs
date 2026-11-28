//! Regression tests for defect 4: transient OAuth/Dropbox failures must be
//! reported to the daemon as retryable, with their HTTP status preserved.
//!
//! The `Start` worker converts a `PrepareError` into the `PluginEvent::Failed`
//! payload through the pure function [`plugin_error_for`]. These tests exercise
//! that classifier directly with the same `(kind, message, status)` inputs the
//! worker supplies; `lib.rs` also has an in-module test proving `prepare_task`
//! carries the structured OAuth status into it.

use aether_plugin_cloud::plugin_error_for;
use aether_plugin_sdk::ErrorKind;

#[test]
fn http_429_is_retryable_and_keeps_status() {
    let error = plugin_error_for(
        ErrorKind::Auth, // oauth_kind maps Provider -> Auth
        "OAuth token endpoint returned HTTP 429: rate limited",
        Some(429),
    );
    assert!(error.retryable, "429 must be retried by the daemon");
    assert_eq!(error.http_status, Some(429));
    assert_eq!(error.kind, ErrorKind::Auth);
}

#[test]
fn http_500_and_503_are_retryable() {
    for status in [500, 502, 503] {
        let error = plugin_error_for(
            ErrorKind::Auth,
            &format!("OAuth token endpoint returned HTTP {status}: upstream error"),
            Some(status),
        );
        assert!(error.retryable, "HTTP {status} must be retried");
        assert_eq!(error.http_status, Some(status));
    }
}

#[test]
fn timeout_is_retryable_even_without_a_status() {
    let error = plugin_error_for(ErrorKind::Timeout, "OAuth token request timed out", None);
    assert!(error.retryable);
    assert_eq!(error.http_status, None);

    // Dropbox request failure text also names the timeout.
    let error = plugin_error_for(
        ErrorKind::Protocol,
        "dropbox temporary link request failed: request timed out",
        None,
    );
    assert!(error.retryable, "timeout wording must be recognised");
    assert_eq!(error.http_status, None);
}

#[test]
fn transient_status_is_recovered_from_text_when_no_structured_field() {
    // Dropbox temp-link errors only carry text; the classifier must still
    // recover the status and mark it retryable.
    let error = plugin_error_for(
        ErrorKind::Protocol,
        "dropbox temporary link returned HTTP 503: Service Unavailable",
        None,
    );
    assert!(error.retryable);
    assert_eq!(
        error.http_status,
        Some(503),
        "status must survive text fallback"
    );
}

#[test]
fn deterministic_errors_stay_permanent() {
    for (status, message) in [
        (400, "OAuth token endpoint returned HTTP 400: invalid_grant"),
        (401, "OAuth token endpoint returned HTTP 401: unauthorized"),
        (403, "dropbox temporary link returned HTTP 403: forbidden"),
        (404, "dropbox temporary link returned HTTP 404: not found"),
    ] {
        let error = plugin_error_for(ErrorKind::Auth, message, Some(status));
        assert!(!error.retryable, "HTTP {status} must stay permanent");
        assert_eq!(error.http_status, Some(status));
    }
}

#[test]
fn malformed_and_settings_errors_are_not_retryable() {
    let error = plugin_error_for(
        ErrorKind::Protocol,
        "OAuth token response is unusable: token response has no access_token",
        None,
    );
    assert!(!error.retryable);
    assert_eq!(error.http_status, None);

    let error = plugin_error_for(
        ErrorKind::Auth,
        "invalid OAuth settings: oauth_client_id is required",
        None,
    );
    assert!(!error.retryable);

    let error = plugin_error_for(ErrorKind::Protocol, "unsupported cloud share link", None);
    assert!(!error.retryable);
}

#[test]
fn numbers_in_provider_detail_do_not_fake_a_status() {
    // The text fallback only matches the literal word `HTTP` followed by a
    // number: an error description containing e.g. "retry 429 times" must not
    // be mistaken for a 429 response.
    let error = plugin_error_for(
        ErrorKind::Protocol,
        "OAuth token response is unusable: quota retry 429 times",
        None,
    );
    assert!(!error.retryable);
    assert_eq!(error.http_status, None);
}
