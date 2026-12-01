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
        } else if let Some(detail) = raw.strip_prefix("invalidRequest:") {
            Self::invalid_request_with_detail("The request was rejected.", detail.trim())
        } else {
            Self::internal_error()
        }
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
        assert_eq!(
            invalid.detail.as_deref(),
            Some("unknown subscription id araiguma-sub-9")
        );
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
}
