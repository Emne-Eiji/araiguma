//! Typed desktop IPC error contract (WO-10 Stage A1, WP1; document 04 §9).
//!
//! A command failure is surfaced as a small, closed set of stable codes —
//! `invalidRequest`, `internalError`, and `shutdownInProgress` — matching the
//! approved contract. This is a TRANSPORT/admission error type only:
//! **observation outcomes are not IPC errors.** A provider that is
//! unavailable, unsupported, or failed is recorded inside the observation
//! document (`SectionResult`), never as an `IpcError`. Keeping the two
//! vocabularies separate is the binding rule from document 04 §9.
//!
//! Privacy: `message` and `detail` must never carry raw monitor or provider
//! errors, D-Bus errors or object paths, connection identifiers, UUIDs,
//! SSIDs, MAC addresses, credentials, or other sensitive network details.
//! The bounded D-Bus error representation in `araiguma-provider-dbus` is
//! unchanged and is not re-exposed here; monitor-health `reason` text is
//! deliberately dropped rather than copied into a user-visible message.

use serde::{Deserialize, Serialize};

/// The stable, closed set of IPC error codes (document 04 §9). Unknown codes
/// on the wire are handled defensively by the frontend, never crashed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IpcErrorCode {
    /// The request was malformed or rejected at the shared document boundary.
    InvalidRequest,
    /// A transport/internal failure that is not an observation outcome.
    InternalError,
    /// The desktop session is shutting down and rejects new work.
    ShutdownInProgress,
}

/// A structured IPC command failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IpcError {
    /// The stable category.
    pub code: IpcErrorCode,
    /// A safe, user-displayable sentence. Never raw internals.
    pub message: String,
    /// Optional safe validation context (for example a document-validation
    /// path). Never a general-purpose diagnostic channel; omitted when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl IpcError {
    /// A rejected request with a safe, caller-facing message.
    pub fn invalid_request(message: impl Into<String>) -> Self {
        IpcError {
            code: IpcErrorCode::InvalidRequest,
            message: message.into(),
            detail: None,
        }
    }

    /// A rejected request carrying safe validation context in `detail`.
    pub fn invalid_request_with_detail(
        message: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        IpcError {
            code: IpcErrorCode::InvalidRequest,
            message: message.into(),
            detail: Some(detail.into()),
        }
    }

    /// A caller-supplied observation document rejected at the shared document
    /// boundary.
    ///
    /// The boundary message (`araiguma_core::parse_snapshot_document`) can
    /// embed caller-supplied fragments — a rejected static note, a rejected
    /// error code, or a serde type error that echoes the offending value — so
    /// it is never copied into `detail`. Only a leading JSON path (punctuation
    /// and indices only) or a fixed category survives (Stage A1 follow-up
    /// A1-6).
    pub fn rejected_document(raw: &str) -> Self {
        Self::invalid_request_with_detail(
            "The supplied snapshot document was rejected at the document boundary.",
            safe_validation_detail(raw),
        )
    }

    /// A generic internal failure with a safe message.
    pub fn internal_error() -> Self {
        IpcError {
            code: IpcErrorCode::InternalError,
            message: "The Araiguma desktop could not complete the request.".to_string(),
            detail: None,
        }
    }

    /// The session is shutting down; no new work is admitted.
    pub fn shutdown_in_progress() -> Self {
        IpcError {
            code: IpcErrorCode::ShutdownInProgress,
            message: "The Araiguma desktop session is shutting down.".to_string(),
            detail: None,
        }
    }

    /// A live subscription cannot be admitted yet because monitoring has not
    /// finished starting. One-shot observation is unaffected.
    pub fn monitoring_starting() -> Self {
        IpcError {
            code: IpcErrorCode::InternalError,
            message: "Live monitoring is still starting, so a live subscription cannot start yet. \
                      One-shot snapshot observation remains available."
                .to_string(),
            detail: None,
        }
    }

    /// A live subscription cannot be admitted while the monitor is degraded.
    /// One-shot observation is unaffected.
    pub fn monitoring_degraded() -> Self {
        IpcError {
            code: IpcErrorCode::InternalError,
            message: "Live monitoring is temporarily degraded, so a live subscription cannot \
                      start. One-shot snapshot observation remains available."
                .to_string(),
            detail: None,
        }
    }

    /// A live subscription cannot be admitted because monitoring is
    /// unavailable. One-shot observation is unaffected.
    pub fn monitoring_unavailable() -> Self {
        IpcError {
            code: IpcErrorCode::InternalError,
            message: "Live monitoring is unavailable, so a live subscription cannot start. \
                      One-shot snapshot observation remains available."
                .to_string(),
            detail: None,
        }
    }

    /// Map a legacy engine/state boundary string onto a code. The engine keeps
    /// its `Result<_, String>` API (shared with the CLI); only the desktop
    /// boundary translates. Any unrecognized string becomes a safe
    /// `internalError` — the raw text is never echoed to the frontend.
    pub fn from_boundary(raw: &str) -> Self {
        if raw.starts_with("shutdownInProgress:") {
            Self::shutdown_in_progress()
        } else if raw.starts_with("invalidRequest:") {
            // The trailing boundary text is engine/caller controlled and is
            // not safe validation context, so it is dropped rather than copied
            // into `detail` (Stage A1 follow-up A1-6).
            Self::invalid_request("The request was rejected.")
        } else {
            Self::internal_error()
        }
    }
}

/// Reduce a raw document-boundary rejection to a safe `detail` string.
///
/// Derives `detail` only from a leading JSON path (fixed punctuation and
/// indices) or a fixed category, so a rejected document can never echo
/// caller-controlled text back through IPC (Stage A1 follow-up A1-6).
fn safe_validation_detail(raw: &str) -> String {
    // Provenance/validation messages arrive prefixed by
    // `parse_snapshot_document`; strip it so a path-led message is recognized.
    let message = raw
        .strip_prefix("invalid snapshot document: ")
        .unwrap_or(raw)
        .trim();
    if let Some(path) = leading_json_path(message) {
        return format!("{path} was rejected");
    }
    if message.starts_with("schemaVersion ")
        || message.starts_with("unsupported snapshot schemaVersion ")
    {
        return "schemaVersion is missing, unsupported, or invalid".to_string();
    }
    // Anything else (notably serde errors, which can print caller values) is
    // reported without any of the raw text.
    "the document did not satisfy the snapshot schema".to_string()
}

/// The leading JSON path of a validation message, if it begins with one.
///
/// Only `$`, `.identifier`, and `[digits]` segments are accepted, so the
/// returned slice contains fixed punctuation and indices but no
/// caller-supplied values. Returns `None` when no complete segment is present.
fn leading_json_path(message: &str) -> Option<&str> {
    let bytes = message.as_bytes();
    if bytes.first() != Some(&b'$') {
        return None;
    }
    let mut index = 1;
    loop {
        match bytes.get(index) {
            Some(b'.') => {
                let start = index + 1;
                let mut end = start;
                while let Some(byte) = bytes.get(end) {
                    if byte.is_ascii_alphanumeric() || *byte == b'_' {
                        end += 1;
                    } else {
                        break;
                    }
                }
                if end == start {
                    break;
                }
                index = end;
            }
            Some(b'[') => {
                let start = index + 1;
                let mut end = start;
                while let Some(byte) = bytes.get(end) {
                    if byte.is_ascii_digit() {
                        end += 1;
                    } else {
                        break;
                    }
                }
                if end == start || bytes.get(end) != Some(&b']') {
                    break;
                }
                index = end + 1;
            }
            _ => break,
        }
    }
    if index == 1 {
        None
    } else {
        Some(&message[..index])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_codes_serialize_to_the_contract_strings() {
        let value = serde_json::to_value(IpcError::invalid_request("bad request")).unwrap();
        assert_eq!(value["code"], "invalidRequest");
        assert_eq!(value["message"], "bad request");
        assert!(value.get("detail").is_none());

        let value = serde_json::to_value(IpcError::internal_error()).unwrap();
        assert_eq!(value["code"], "internalError");

        let value = serde_json::to_value(IpcError::shutdown_in_progress()).unwrap();
        assert_eq!(value["code"], "shutdownInProgress");
    }

    #[test]
    fn detail_is_serialized_only_when_present() {
        let value = serde_json::to_value(IpcError::invalid_request_with_detail(
            "rejected",
            "$.x is empty",
        ))
        .unwrap();
        assert_eq!(value["detail"], "$.x is empty");
    }

    #[test]
    fn boundary_strings_map_to_the_three_categories() {
        assert_eq!(
            IpcError::from_boundary("shutdownInProgress: the engine is shutting down").code,
            IpcErrorCode::ShutdownInProgress
        );
        let invalid =
            IpcError::from_boundary("invalidRequest: unknown subscription id araiguma-sub-9");
        assert_eq!(invalid.code, IpcErrorCode::InvalidRequest);
        // The caller-supplied boundary text is dropped, not copied to detail.
        assert!(invalid.detail.is_none());
        assert_eq!(
            IpcError::from_boundary("internalError: something").code,
            IpcErrorCode::InternalError
        );
    }

    #[test]
    fn an_unrecognized_boundary_string_does_not_leak_its_text() {
        let error = IpcError::from_boundary("netlink multicast socket: Operation not permitted");
        assert_eq!(error.code, IpcErrorCode::InternalError);
        assert!(!error.message.contains("netlink"));
        assert!(error.detail.is_none());
    }

    #[test]
    fn monitoring_messages_are_safe_and_truthful_about_snapshot_availability() {
        for error in [
            IpcError::monitoring_starting(),
            IpcError::monitoring_degraded(),
            IpcError::monitoring_unavailable(),
        ] {
            assert_eq!(error.code, IpcErrorCode::InternalError);
            assert!(error
                .message
                .contains("One-shot snapshot observation remains available"));
            assert!(error.detail.is_none());
            // No raw monitor/provider vocabulary leaks into the message.
            for banned in ["netlink", "dbus", "D-Bus", "/org/", "/sys/", "reason"] {
                assert!(
                    !error.message.contains(banned),
                    "message leaked {banned}: {}",
                    error.message
                );
            }
        }
    }

    #[test]
    fn rejected_documents_keep_only_a_safe_path_in_detail() {
        let error = IpcError::rejected_document(
            "$.interfaces[0].sources is empty — every observation must name at least one \
             provider that actually supplied it",
        );
        assert_eq!(error.code, IpcErrorCode::InvalidRequest);
        assert_eq!(
            error.detail.as_deref(),
            Some("$.interfaces[0].sources was rejected")
        );
    }

    #[test]
    fn rejected_notes_do_not_echo_the_caller_supplied_note() {
        // `validate_notes` prints the offending note with `{note:?}`.
        let secret = "caller-supplied-secret-note";
        let raw = format!("$.providers[0].notes[2] is not a permitted static note: {secret:?}");
        let error = IpcError::rejected_document(&raw);
        let detail = error.detail.as_deref().unwrap_or_default();
        assert_eq!(detail, "$.providers[0].notes[2] was rejected");
        assert!(!detail.contains(secret));
        assert!(!error.message.contains(secret));
    }

    #[test]
    fn rejected_error_codes_do_not_echo_the_caller_supplied_code() {
        // `validate_failed_codes` prints the offending error with `{error:?}`.
        let secret = "leaked-dbus-error-text";
        let raw = format!(
            "$.providers[0].sections[3].outcome.error is not a permitted sanitized code: {secret:?}"
        );
        let error = IpcError::rejected_document(&raw);
        let detail = error.detail.as_deref().unwrap_or_default();
        assert_eq!(
            detail,
            "$.providers[0].sections[3].outcome.error was rejected"
        );
        assert!(!detail.contains(secret));
        assert!(!error.message.contains(secret));
    }

    #[test]
    fn a_serde_type_error_never_echoes_the_rejected_value() {
        // serde_json renders the offending value (for example a caller MAC or
        // SSID string supplied where a sequence was expected).
        let secret = "52:54:00:aa:bb:cc";
        let raw = format!(
            "invalid snapshot document: invalid type: string {secret:?}, expected a sequence \
             at line 1 column 42"
        );
        let error = IpcError::rejected_document(&raw);
        let detail = error.detail.as_deref().unwrap_or_default();
        assert_eq!(detail, "the document did not satisfy the snapshot schema");
        assert!(!detail.contains(secret));
        assert!(!error.message.contains(secret));
    }

    #[test]
    fn an_unsupported_schema_version_is_reported_without_the_supplied_number() {
        let error = IpcError::rejected_document(
            "unsupported snapshot schemaVersion 9999 (this build reads 4 documents)",
        );
        assert_eq!(
            error.detail.as_deref(),
            Some("schemaVersion is missing, unsupported, or invalid")
        );
    }

    #[test]
    fn a_missing_schema_version_uses_the_fixed_category() {
        let error = IpcError::rejected_document(
            "invalid snapshot document: schemaVersion must be a non-negative integer",
        );
        assert_eq!(
            error.detail.as_deref(),
            Some("schemaVersion is missing, unsupported, or invalid")
        );
    }

    #[test]
    fn a_non_path_led_message_falls_back_to_a_fixed_category() {
        // The v1 ambiguity message is not path-led; it must not be echoed.
        let error = IpcError::rejected_document(
            "invalid snapshot at $.interfaces[0].macAddress: null is ambiguous in schema v1",
        );
        assert_eq!(
            error.detail.as_deref(),
            Some("the document did not satisfy the snapshot schema")
        );
    }

    #[test]
    fn a_lone_root_has_no_useful_path() {
        assert!(leading_json_path("$").is_none());
        assert!(leading_json_path("$.").is_none());
        assert!(leading_json_path("not a path").is_none());
        assert_eq!(leading_json_path("$.a[10].b rest"), Some("$.a[10].b"));
        assert_eq!(leading_json_path("$.is"), Some("$.is"));
        assert_eq!(leading_json_path("$[0]"), Some("$[0]"));
    }
}
