//! Desktop IPC surface (document 04 §9, §10).
//!
//! | Command | Request | Response |
//! |---|---|---|
//! | `get_snapshot` | — | `NetworkSnapshot` |
//! | `get_topology` | `{ "source": "current" }` or `{ "snapshot": SnapshotDocument }` | `TopologyDocument` |
//! | `subscribe_watch` | — | `{ "subscriptionId": string }` |
//! | `unsubscribe_watch` | `{ "subscriptionId": string }` | acknowledgement |
//!
//! `get_topology` with a caller-supplied snapshot validates the document at
//! the shared Rust boundary first (document 04 §5) and rejects invalid input
//! with only safe validation context (a JSON path or a fixed category) in
//! `IpcError.detail` — never raw caller values. `unsubscribe_watch` with an
//! unknown id returns an `invalidRequest` error.
//!
//! Command failures use the typed `IpcError { code, message, detail? }`
//! contract (document 04 §9; see the `ipc_error` module). The stable codes are
//! `invalidRequest`, `internalError`, and `shutdownInProgress`. Observation
//! outcomes — an unavailable, unsupported, or failed *provider* — are NOT IPC
//! errors and remain inside the observation documents. The bundled frontend
//! consumes the structured error and, transitionally, still tolerates the
//! legacy string form (WO-10 Stage A1).

use araiguma_core::{build_topology, parse_snapshot_document, NetworkSnapshot, TopologyDocument};
use araiguma_engine::Envelope;
use tauri::{Manager, State, WebviewWindow};

use crate::driver;
use crate::ipc_error::IpcError;
use crate::state::{AppState, MonitoringStatus};

#[tauri::command]
pub async fn get_snapshot(state: State<'_, AppState>) -> Result<NetworkSnapshot, IpcError> {
    state.ensure_running()?;
    state
        .engine
        .lock()
        .await
        .snapshot_document()
        .await
        .map_err(|raw| IpcError::from_boundary(&raw))
}

#[tauri::command]
pub async fn get_topology(
    state: State<'_, AppState>,
    source: Option<String>,
    snapshot: Option<serde_json::Value>,
) -> Result<TopologyDocument, IpcError> {
    state.ensure_running()?;
    validate_source(source.as_deref())?;
    let document = match snapshot {
        Some(value) => {
            parse_snapshot_document(value).map_err(|error| IpcError::rejected_document(&error))?
        }
        None => state
            .engine
            .lock()
            .await
            .snapshot_document()
            .await
            .map_err(|raw| IpcError::from_boundary(&raw))?,
    };
    Ok(build_topology(&document))
}

fn validate_source(source: Option<&str>) -> Result<(), IpcError> {
    match source {
        None | Some("current") => Ok(()),
        Some(other) => Err(IpcError::invalid_request(format!(
            "`source` must be \"current\" when no snapshot is supplied, got {other:?}."
        ))),
    }
}

fn monitoring_readiness_error(status: MonitoringStatus) -> Option<IpcError> {
    match status {
        MonitoringStatus::Running => None,
        MonitoringStatus::Starting => Some(IpcError::monitoring_starting()),
        MonitoringStatus::Degraded(_) => Some(IpcError::monitoring_degraded()),
        MonitoringStatus::Unavailable(_) => Some(IpcError::monitoring_unavailable()),
    }
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeWatchResponse {
    pub subscription_id: String,
}

/// The `unsubscribe_watch` acknowledgement (document 04 §9).
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelledResponse {
    pub subscription_id: String,
}

/// Register a live subscription only when the monitor is ready, re-checking
/// after registration. On any failure the registration is removed again, so a
/// rejected subscription never leaves an active registration or pump.
async fn admit_watch_subscription(
    state: &AppState,
) -> Result<(String, futures::channel::mpsc::UnboundedReceiver<Envelope>), IpcError> {
    state.ensure_running()?;
    state.wait_for_monitoring().await?;
    // Monitoring readiness may have taken long enough for shutdown to begin.
    state.ensure_running()?;
    let (id, rx) = state
        .engine
        .lock()
        .await
        .subscribe_and_snapshot()
        .await
        .map_err(|raw| IpcError::from_boundary(&raw))?;
    recheck_and_abort_on_failure(state, &id).await?;
    Ok((id, rx))
}

/// Re-check admission after registration. If the session has begun shutting
/// down, or monitoring degraded between the readiness wait and registration,
/// the just-created registration is removed so no orphan survives the rejected
/// command (and no delivery task is started).
async fn recheck_and_abort_on_failure(state: &AppState, id: &str) -> Result<(), IpcError> {
    // Shutdown takes precedence over monitor health so a shutdown race reports
    // `shutdownInProgress`, not a monitor-state error.
    let failure = state
        .ensure_running()
        .err()
        .or_else(|| monitoring_readiness_error(state.monitoring_status()));
    if let Some(error) = failure {
        let mut engine = state.engine.lock().await;
        // The id was never returned to a client, so this is not a user
        // cancellation: no terminal event and no session tombstone.
        engine.abort_subscription(id);
        return Err(error);
    }
    Ok(())
}

#[tauri::command]
pub async fn subscribe_watch(window: WebviewWindow) -> Result<SubscribeWatchResponse, IpcError> {
    let state = window.app_handle().state::<AppState>().inner().clone();
    // Hold admission through pump registration: shutdown cannot terminate and
    // drain before this subscription's delivery task has a named owner.
    let _admission = state.admission_guard().await;
    let (id, rx) = admit_watch_subscription(&state).await?;
    // Start forwarding only after admission succeeded: a rejected subscription
    // never spawns a pump.
    let task = driver::pump(window, state.engine.clone(), id.clone(), rx);
    state.set_subscription_task(id.clone(), task);
    Ok(SubscribeWatchResponse {
        subscription_id: id,
    })
}

#[tauri::command]
pub async fn unsubscribe_watch(
    state: State<'_, AppState>,
    subscription_id: String,
) -> Result<CancelledResponse, IpcError> {
    cancel_watch_subscription(state.inner(), &subscription_id).await
}

/// Cancel one subscription through the owned engine. The response carries
/// the id the caller cancelled; a repeated cancellation of the same issued id
/// is idempotent and produces no second terminal event.
async fn cancel_watch_subscription(
    state: &AppState,
    subscription_id: &str,
) -> Result<CancelledResponse, IpcError> {
    state.ensure_running()?;
    state
        .engine
        .lock()
        .await
        .unsubscribe(subscription_id)
        .map_err(|_| {
            IpcError::invalid_request("The subscription id is not valid for this session.")
        })?;
    Ok(CancelledResponse {
        subscription_id: subscription_id.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc_error::IpcErrorCode;
    use crate::paths::XdgPaths;
    use araiguma_engine::Engine;
    use serde_json::json;
    use std::path::PathBuf;

    fn state() -> AppState {
        AppState::new(XdgPaths {
            config_dir: PathBuf::from("/tmp/config/araiguma"),
            state_dir: PathBuf::from("/tmp/state/araiguma"),
        })
    }

    fn state_with_empty_engine() -> AppState {
        AppState::with_engine(
            XdgPaths {
                config_dir: PathBuf::from("/tmp/config/araiguma"),
                state_dir: PathBuf::from("/tmp/state/araiguma"),
            },
            Engine::new(Vec::new()),
        )
    }

    /// The desktop crate does not depend on `uuid`; this validates the wire
    /// shape it must pass through (RFC 4122 version 4, canonical text).
    fn is_uuid_v4(value: &str) -> bool {
        let bytes = value.as_bytes();
        if bytes.len() != 36 {
            return false;
        }
        bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            14 => *byte == b'4',
            19 => matches!(*byte, b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_hexdigit(),
        })
    }

    #[test]
    fn only_current_is_a_valid_source_without_a_snapshot() {
        assert!(validate_source(None).is_ok());
        assert!(validate_source(Some("current")).is_ok());
        let error = validate_source(Some("file")).expect_err("unknown source rejected");
        assert_eq!(error.code, IpcErrorCode::InvalidRequest);
        assert!(error.message.contains("source"));
    }

    #[test]
    fn a_degraded_monitor_is_not_admitted_after_registration() {
        assert!(monitoring_readiness_error(MonitoringStatus::Running).is_none());
        let error = monitoring_readiness_error(MonitoringStatus::Degraded(
            "the event stream disconnected".to_string(),
        ))
        .expect("degraded monitoring rejects the registration");
        assert_eq!(error.code, IpcErrorCode::InternalError);
        assert!(error.message.contains("degraded"));
        // The raw monitor reason is not surfaced.
        assert!(!error.message.contains("event stream disconnected"));
    }

    #[tokio::test]
    async fn a_degraded_monitor_rejects_a_watch_without_registering_a_subscriber() {
        let state = state();
        state.set_monitoring_status(MonitoringStatus::Degraded(
            "the netlink event stream disconnected".to_string(),
        ));

        let error = admit_watch_subscription(&state)
            .await
            .expect_err("degraded monitoring rejects the watch");

        assert_eq!(error.code, IpcErrorCode::InternalError);
        assert!(error.message.contains("degraded"));
        assert_eq!(
            state.engine.lock().await.subscriber_count(),
            0,
            "a rejected subscription must not leave a registration behind"
        );
    }

    #[tokio::test]
    async fn an_unavailable_monitor_rejects_a_watch_without_registering_a_subscriber() {
        let state = state();
        state.set_monitoring_status(MonitoringStatus::Unavailable(
            "the netlink monitor could not start".to_string(),
        ));

        let error = admit_watch_subscription(&state)
            .await
            .expect_err("unavailable monitoring rejects the watch");

        assert_eq!(error.code, IpcErrorCode::InternalError);
        assert!(error.message.contains("unavailable"));
        assert_eq!(state.engine.lock().await.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn a_shutting_down_session_rejects_a_watch_without_registering() {
        let state = state();
        state.set_monitoring_status(MonitoringStatus::Running);
        state.begin_shutdown();

        let error = admit_watch_subscription(&state)
            .await
            .expect_err("shutdown rejects the watch");

        assert_eq!(error.code, IpcErrorCode::ShutdownInProgress);
        assert_eq!(state.engine.lock().await.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn a_post_registration_degradation_removes_the_registration() {
        let state = state();
        state.set_monitoring_status(MonitoringStatus::Running);
        // Register as the command does, then let the monitor degrade before
        // the command's post-registration readiness re-check.
        let (id, _rx) = state
            .engine
            .lock()
            .await
            .subscribe_and_snapshot()
            .await
            .expect("register");
        assert_eq!(state.engine.lock().await.subscriber_count(), 1);

        state.set_monitoring_status(MonitoringStatus::Degraded(
            "the netlink event stream disconnected".to_string(),
        ));
        let error = recheck_and_abort_on_failure(&state, &id)
            .await
            .expect_err("degraded monitoring aborts the registration");

        assert_eq!(error.code, IpcErrorCode::InternalError);
        assert_eq!(
            state.engine.lock().await.subscriber_count(),
            0,
            "a rejected subscription must not leave a registration behind"
        );
        assert_eq!(
            state.subscription_task_count(),
            0,
            "a rejected subscription must not leave a pump behind"
        );
    }

    #[tokio::test]
    async fn a_ready_monitor_admits_a_watch() {
        let state = state_with_empty_engine();
        state.set_monitoring_status(MonitoringStatus::Running);

        let (id, mut rx) = admit_watch_subscription(&state)
            .await
            .expect("ready monitoring admits the watch");

        assert!(is_uuid_v4(&id), "subscription id is not a UUID v4: {id}");
        let opening = rx.recv().await.expect("opening snapshot");
        assert_eq!(opening.event, araiguma_engine::EnvelopeKind::Snapshot);
        assert_eq!(opening.subscription_id.as_deref(), Some(id.as_str()));
        assert_eq!(state.engine.lock().await.subscriber_count(), 1);
    }

    #[tokio::test]
    async fn cancelling_a_watch_returns_the_contract_acknowledgement() {
        let state = state_with_empty_engine();
        state.set_monitoring_status(MonitoringStatus::Running);
        let (id, mut rx) = admit_watch_subscription(&state)
            .await
            .expect("admitted watch");
        while rx.try_recv().is_ok() {}

        let response = cancel_watch_subscription(&state, &id)
            .await
            .expect("cancelled");
        assert_eq!(response.subscription_id, id);
        let value = serde_json::to_value(&response).expect("serialize response");
        assert_eq!(value, json!({ "subscriptionId": id }));

        let terminal = rx.recv().await.expect("terminal event");
        assert_eq!(terminal.event, araiguma_engine::EnvelopeKind::Ended);
        assert_eq!(terminal.subscription_id.as_deref(), Some(id.as_str()));

        let repeated = cancel_watch_subscription(&state, &id)
            .await
            .expect("repeated cancellation is idempotent");
        assert_eq!(repeated.subscription_id, id);
        assert!(
            rx.try_recv().is_err(),
            "a repeated cancellation must not queue a second terminal event"
        );
        assert_eq!(state.engine.lock().await.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn cancelling_unknown_or_malformed_ids_is_an_invalid_request() {
        let state = state_with_empty_engine();

        let error = cancel_watch_subscription(&state, "11111111-1111-4111-8111-111111111111")
            .await
            .expect_err("never-issued id rejected");
        assert_eq!(error.code, IpcErrorCode::InvalidRequest);

        let error = cancel_watch_subscription(&state, "araiguma-sub-1")
            .await
            .expect_err("malformed id rejected");
        assert_eq!(error.code, IpcErrorCode::InvalidRequest);
    }

    #[test]
    fn subscribe_response_uses_the_contract_camel_case_field() {
        let response = SubscribeWatchResponse {
            subscription_id: "subscription-1".to_string(),
        };
        let value = serde_json::to_value(response).expect("serialize response");
        assert_eq!(value["subscriptionId"], "subscription-1");
        assert!(value.get("subscription_id").is_none());
    }

    #[test]
    fn caller_supplied_snapshots_use_the_shared_document_boundary() {
        let invalid = json!({
            "schemaVersion": 3,
            "timestampMs": 1,
            "interfaces": [{
                "ifindex": 2,
                "name": "eth0",
                "kind": "ethernet",
                "macAddress": "52:54:00:aa:bb:cc",
                "sources": [],
                "notes": []
            }],
            "addresses": [],
            "routes": [],
            "providers": []
        });
        let error = parse_snapshot_document(invalid).expect_err("empty provenance rejected");
        assert!(error.contains("$.interfaces[0].sources is empty"));

        let valid = json!({
            "schemaVersion": 3,
            "timestampMs": 1,
            "interfaces": [],
            "addresses": [],
            "routes": [],
            "providers": []
        });
        let snapshot = parse_snapshot_document(valid).expect("valid snapshot");
        let topology = build_topology(&snapshot);
        assert!(topology.nodes.is_empty());
    }

    #[test]
    fn rejected_documents_carry_safe_validation_detail() {
        // Mirrors the `get_topology` mapping without a live Tauri State.
        let invalid = json!({
            "schemaVersion": 3,
            "timestampMs": 1,
            "interfaces": [{
                "ifindex": 2,
                "name": "eth0",
                "kind": "ethernet",
                "macAddress": "52:54:00:aa:bb:cc",
                "sources": [],
                "notes": []
            }],
            "addresses": [],
            "routes": [],
            "providers": []
        });
        let reason = parse_snapshot_document(invalid).expect_err("empty provenance rejected");
        let error = IpcError::rejected_document(&reason);
        assert_eq!(error.code, IpcErrorCode::InvalidRequest);
        assert_eq!(
            error.detail.as_deref(),
            Some("$.interfaces[0].sources was rejected")
        );
    }

    #[test]
    fn rejected_documents_never_echo_caller_values_through_ipc() {
        // A v4 document whose NetworkManager report carries an unpermitted,
        // caller-chosen note must be rejected without echoing that value in
        // the error's `message` or `detail` (A1-6).
        let secret = "caller-supplied-secret-note";
        let invalid = json!({
            "schemaVersion": 4,
            "timestampMs": 1,
            "interfaces": [],
            "addresses": [],
            "routes": [],
            "providers": [{
                "provider": "networkManager",
                "state": "available",
                "sections": [
                    {"section": "interfaces", "outcome": {"kind": "unsupported"}},
                    {"section": "addressesV4", "outcome": {"kind": "unsupported"}},
                    {"section": "addressesV6", "outcome": {"kind": "unsupported"}},
                    {"section": "routesV4", "outcome": {"kind": "unsupported"}},
                    {"section": "routesV6", "outcome": {"kind": "unsupported"}},
                    {"section": "dns", "outcome": {"kind": "unsupported"}},
                    {"section": "connections", "outcome": {"kind": "observed", "count": 0}}
                ],
                "notes": [secret]
            }]
        });
        let reason = parse_snapshot_document(invalid).expect_err("unpermitted note rejected");
        // Sanity: the raw boundary message does embed the caller value.
        assert!(
            reason.contains(secret),
            "boundary message did not include the note"
        );

        let error = IpcError::rejected_document(&reason);
        assert_eq!(error.code, IpcErrorCode::InvalidRequest);
        assert_eq!(
            error.detail.as_deref(),
            Some("$.providers[0].notes[0] was rejected")
        );

        // The serialized payload must not carry the caller value in *any*
        // field, not merely in `detail`.
        let serialized = serde_json::to_string(&error).expect("serialize error");
        assert!(
            !serialized.contains(secret),
            "serialized IPC error leaked the caller value: {serialized}"
        );
    }

    #[test]
    fn adversarial_serde_input_is_not_echoed() {
        // A caller string supplied where a sequence is expected makes serde
        // print the offending value; the sanitized detail must not carry it.
        let secret = "52:54:00:de:ad:be";
        let invalid = json!({
            "schemaVersion": 4,
            "timestampMs": 1,
            "interfaces": secret,
            "addresses": [],
            "routes": [],
            "providers": []
        });
        let reason = parse_snapshot_document(invalid).expect_err("wrong interface type rejected");
        let error = IpcError::rejected_document(&reason);
        let serialized = serde_json::to_string(&error).expect("serialize error");
        assert!(
            !serialized.contains(secret),
            "serialized IPC error leaked the caller value: {serialized}"
        );
    }
}
