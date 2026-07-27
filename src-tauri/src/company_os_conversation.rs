//! Trusted Company OS conversation client for the desktop shell.
//!
//! The webview can invoke only the fixed operations below. It never chooses an
//! origin, route, bearer, device id, execution profile, packet digest, or
//! server attempt id. Sensitive request and completion payloads use the OS
//! protected credential store; the private atomic recovery file stores only
//! durable identities, digests, and bounded retry state.

use crate::{company_os, domain::types::AppError};
use reqwest::{Method, StatusCode};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashSet},
    fs,
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};
use tauri::{AppHandle, Manager, State};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

const LEGACY_OUTBOX_VERSION: &str = "company-os.desktop-conversation-outbox.v1";
const OUTBOX_VERSION: &str = "company-os.desktop-conversation-outbox.v2";
const LEGACY_SUBMISSION_PAYLOAD_VERSION: &str =
    "company-os.desktop-conversation-submission-payload.v2";
const SUBMISSION_PAYLOAD_VERSION: &str = "company-os.desktop-conversation-submission-payload.v3";
const TURN_PAYLOAD_VERSION: &str = "company-os.desktop-conversation-turn-payload.v2";
const MANAGED_PAYLOAD_KIND: &str = "managed-submission";
const LOCAL_SUBMISSION_PAYLOAD_KIND: &str = "local-submission";
const LOCAL_TURN_PAYLOAD_KIND: &str = "local-turn";
const LOCAL_TURN_CONTRACT: &str = "company-os.desktop-local-turn.v1";
const LOCAL_EXECUTION_PROFILE: &str = "company-os.hermes-text-no-tools.v1";
const CLIENT_PROFILE: &str = "conversation-v1";
const MAX_TEXT_BYTES: usize = 16_000;
const MAX_MANAGED_TEXT_UNITS: usize = 8_000;
const MAX_RETAINED_TERMINAL_ENTRIES: usize = 100;
const MAX_PENDING_SUBMISSIONS: usize = 32;
const MAX_OUTBOX_FILE_BYTES: usize = 1024 * 1024;
const MAX_LEGACY_OUTBOX_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROTECTED_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const OUTBOX_PROTECTED_SERVICE: &str = "ai.goodads.companyos.desktop.conversation-outbox";
const SYNC_STATE_VERSION: &str = "company-os.desktop-conversation-sync.v1";
const SYNC_PAGE_LIMIT: usize = 50;
const MAX_SYNC_PAGES: usize = 100;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MODEL_CHOICES_SCHEMA_VERSION: &str = "company-os.copilot-model-choices.v1";
const MODEL_SELECTION_HISTORY_SCHEMA_VERSION: &str =
    "company-os.copilot-model-selection-history.v1";
const GEMMA_MODEL_KEY: &str = "company.gemma-31b-local";
const KIMI_MODEL_KEY: &str = "company.kimi-k3.openrouter";

trait ProtectedPayloadStore: Send + Sync {
    fn load(&self, account: &str) -> Result<Option<Zeroizing<String>>, AppError>;
    fn store(&self, account: &str, payload: &str) -> Result<(), AppError>;
    fn delete(&self, account: &str) -> Result<(), AppError>;
}

struct OsProtectedPayloadStore;

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl ProtectedPayloadStore for OsProtectedPayloadStore {
    fn load(&self, account: &str) -> Result<Option<Zeroizing<String>>, AppError> {
        let entry = keyring::Entry::new(OUTBOX_PROTECTED_SERVICE, account)
            .map_err(|_| outbox_protection_unavailable())?;
        match entry.get_password() {
            Ok(payload) => Ok(Some(Zeroizing::new(payload))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(outbox_protection_unavailable()),
        }
    }

    fn store(&self, account: &str, payload: &str) -> Result<(), AppError> {
        keyring::Entry::new(OUTBOX_PROTECTED_SERVICE, account)
            .and_then(|entry| entry.set_password(payload))
            .map_err(|_| outbox_protection_unavailable())
    }

    fn delete(&self, account: &str) -> Result<(), AppError> {
        match keyring::Entry::new(OUTBOX_PROTECTED_SERVICE, account)
            .and_then(|entry| entry.delete_credential())
        {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(outbox_protection_unavailable()),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
impl ProtectedPayloadStore for OsProtectedPayloadStore {
    fn load(&self, _account: &str) -> Result<Option<Zeroizing<String>>, AppError> {
        Err(outbox_protection_unavailable())
    }

    fn store(&self, _account: &str, _payload: &str) -> Result<(), AppError> {
        Err(outbox_protection_unavailable())
    }

    fn delete(&self, _account: &str) -> Result<(), AppError> {
        Err(outbox_protection_unavailable())
    }
}

pub struct ConversationOutboxState {
    io: Mutex<()>,
    submission: Mutex<()>,
    execution: Mutex<()>,
    sync: Mutex<()>,
    protected_payloads: Arc<dyn ProtectedPayloadStore>,
}

impl Default for ConversationOutboxState {
    fn default() -> Self {
        Self {
            io: Mutex::new(()),
            submission: Mutex::new(()),
            execution: Mutex::new(()),
            sync: Mutex::new(()),
            protected_payloads: Arc::new(OsProtectedPayloadStore),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SyncDevice {
    device_id: String,
    client_kind: String,
    display_name: Option<String>,
    last_ack_cursor: String,
    last_delivered_cursor: String,
    registered_at: String,
    last_seen_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SyncCitation {
    id: String,
    source_kind: String,
    label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SyncDraftVariant {
    label: String,
    text: String,
    model: Option<String>,
    tone: Option<String>,
    latency_ms: Option<f64>,
    cost_usd: Option<f64>,
    candidate_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SyncCopilotTurn {
    kind: String,
    text: Option<String>,
    options: Option<Vec<String>>,
    variants: Option<Vec<SyncDraftVariant>>,
    title: Option<String>,
    lines: Option<Vec<String>>,
    proposed_action_id: Option<String>,
    data: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SyncedMessage {
    id: String,
    session_id: String,
    role: String,
    content: Option<String>,
    turn: Option<SyncCopilotTurn>,
    llm_call_id: Option<String>,
    parent_message_id: Option<String>,
    request_id: Option<String>,
    agent_run_id: Option<String>,
    token_estimate: Option<i64>,
    context_snapshot_id: Option<String>,
    status: String,
    revision: u64,
    source_device_id: Option<String>,
    source_event_id: Option<String>,
    producer_kind: String,
    client_created_at: Option<String>,
    edited_at: Option<String>,
    deleted_at: Option<String>,
    tombstone_reason: Option<String>,
    citations: Vec<SyncCitation>,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SyncArtifactDerivative {
    id: String,
    kind: String,
    media_type: String,
    byte_size: u64,
    content_sha256: String,
    extractor_key: String,
    extractor_version: String,
    extractor_digest: String,
    truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "lifecycleState", rename_all = "snake_case", deny_unknown_fields)]
enum SyncAttachment {
    Available {
        id: String,
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "messageRevision")]
        message_revision: u64,
        #[serde(rename = "artifactObjectId")]
        artifact_object_id: String,
        position: u8,
        #[serde(rename = "attachedAt")]
        attached_at: String,
        #[serde(rename = "displayName")]
        display_name: String,
        #[serde(rename = "mediaType")]
        media_type: String,
        #[serde(rename = "byteSize")]
        byte_size: u64,
        #[serde(rename = "contentSha256")]
        content_sha256: String,
        derivatives: Vec<SyncArtifactDerivative>,
    },
    Unavailable {
        id: String,
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "messageRevision")]
        message_revision: u64,
        #[serde(rename = "artifactObjectId")]
        artifact_object_id: String,
        position: u8,
        #[serde(rename = "attachedAt")]
        attached_at: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SyncedSessionTitle {
    id: String,
    title: Option<String>,
    title_revision: u64,
    updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "eventType", deny_unknown_fields)]
enum ConversationSyncEvent {
    #[serde(rename = "message.appended")]
    MessageAppended {
        cursor: String,
        id: String,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "entityId")]
        entity_id: String,
        #[serde(rename = "entityRevision")]
        entity_revision: u64,
        #[serde(rename = "actorKind")]
        actor_kind: String,
        #[serde(rename = "sourceDeviceId")]
        source_device_id: Option<String>,
        #[serde(rename = "idempotencyKey")]
        idempotency_key: String,
        #[serde(rename = "inputSha256")]
        input_sha256: Option<String>,
        #[serde(rename = "occurredAt")]
        occurred_at: String,
        #[serde(rename = "recordedAt")]
        recorded_at: String,
        #[serde(rename = "entityType")]
        entity_type: String,
        message: SyncedMessage,
    },
    #[serde(rename = "message.revised")]
    MessageRevised {
        cursor: String,
        id: String,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "entityId")]
        entity_id: String,
        #[serde(rename = "entityRevision")]
        entity_revision: u64,
        #[serde(rename = "actorKind")]
        actor_kind: String,
        #[serde(rename = "sourceDeviceId")]
        source_device_id: Option<String>,
        #[serde(rename = "idempotencyKey")]
        idempotency_key: String,
        #[serde(rename = "inputSha256")]
        input_sha256: Option<String>,
        #[serde(rename = "occurredAt")]
        occurred_at: String,
        #[serde(rename = "recordedAt")]
        recorded_at: String,
        #[serde(rename = "entityType")]
        entity_type: String,
        message: SyncedMessage,
    },
    #[serde(rename = "message.tombstoned")]
    MessageTombstoned {
        cursor: String,
        id: String,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "entityId")]
        entity_id: String,
        #[serde(rename = "entityRevision")]
        entity_revision: u64,
        #[serde(rename = "actorKind")]
        actor_kind: String,
        #[serde(rename = "sourceDeviceId")]
        source_device_id: Option<String>,
        #[serde(rename = "idempotencyKey")]
        idempotency_key: String,
        #[serde(rename = "inputSha256")]
        input_sha256: Option<String>,
        #[serde(rename = "occurredAt")]
        occurred_at: String,
        #[serde(rename = "recordedAt")]
        recorded_at: String,
        #[serde(rename = "entityType")]
        entity_type: String,
        message: SyncedMessage,
    },
    #[serde(rename = "message.attachment_attached")]
    MessageAttachmentAttached {
        cursor: String,
        id: String,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "entityId")]
        entity_id: String,
        #[serde(rename = "entityRevision")]
        entity_revision: u64,
        #[serde(rename = "actorKind")]
        actor_kind: String,
        #[serde(rename = "sourceDeviceId")]
        source_device_id: Option<String>,
        #[serde(rename = "idempotencyKey")]
        idempotency_key: String,
        #[serde(rename = "inputSha256")]
        input_sha256: Option<String>,
        #[serde(rename = "occurredAt")]
        occurred_at: String,
        #[serde(rename = "recordedAt")]
        recorded_at: String,
        #[serde(rename = "entityType")]
        entity_type: String,
        attachment: SyncAttachment,
    },
    #[serde(rename = "session.title_revised")]
    SessionTitleRevised {
        cursor: String,
        id: String,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "entityId")]
        entity_id: String,
        #[serde(rename = "entityRevision")]
        entity_revision: u64,
        #[serde(rename = "actorKind")]
        actor_kind: String,
        #[serde(rename = "sourceDeviceId")]
        source_device_id: Option<String>,
        #[serde(rename = "idempotencyKey")]
        idempotency_key: String,
        #[serde(rename = "inputSha256")]
        input_sha256: Option<String>,
        #[serde(rename = "occurredAt")]
        occurred_at: String,
        #[serde(rename = "recordedAt")]
        recorded_at: String,
        #[serde(rename = "entityType")]
        entity_type: String,
        session: SyncedSessionTitle,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PullSyncEvents {
    events: Vec<ConversationSyncEvent>,
    next_cursor: String,
    has_more: bool,
    authority_digest: String,
    canonical_refresh_required: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotConvergenceResult {
    through_cursor: String,
    authority_digest: String,
    canonical_refresh_required: bool,
    event_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConversationSyncState {
    version: String,
    device_id: String,
    through_cursor: String,
    authority_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotSession {
    id: String,
    title: Option<String>,
    title_revision: u64,
    summary: Option<String>,
    status: String,
    last_message_at: Option<String>,
    created_at: String,
    updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotSessionList {
    data: Vec<CopilotSession>,
    next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotMessage {
    id: String,
    session_id: String,
    role: String,
    content: Option<String>,
    turn: Option<CopilotTurn>,
    parent_message_id: Option<String>,
    status: Option<String>,
    revision: Option<u64>,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotTurn {
    kind: String,
    text: Option<String>,
    options: Option<Vec<String>>,
    variants: Option<Vec<Value>>,
    title: Option<String>,
    lines: Option<Vec<String>>,
    proposed_action_id: Option<String>,
    data: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedConversationTurn {
    messages: Vec<CopilotMessage>,
    request_id: String,
    run_id: String,
    context_snapshot_id: String,
    pending: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConversationModelSelection {
    Automatic {
        #[serde(rename = "expectedPolicyLockVersion")]
        expected_policy_lock_version: u64,
    },
    Specific {
        #[serde(rename = "modelKey")]
        model_key: String,
        #[serde(rename = "expectedPolicyLockVersion")]
        expected_policy_lock_version: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CopilotModelChoiceImpact {
    speed: String,
    privacy: String,
    cost: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CopilotModelChoice {
    kind: String,
    model_key: String,
    label: String,
    explanation: String,
    impact: CopilotModelChoiceImpact,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CopilotModelChoices {
    schema_version: String,
    session_id: String,
    policy_id: String,
    policy_version: u64,
    policy_lock_version: u64,
    policy_digest: String,
    override_allowed: bool,
    default_model_key: String,
    selectable_model_keys: Vec<String>,
    explanation: String,
    choices: Vec<CopilotModelChoice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CopilotModelSelectionHistoryEntry {
    selection_id: String,
    selection_digest: String,
    user_message_id: String,
    run_id: String,
    request_kind: String,
    decision_source: String,
    policy_version: u64,
    policy_lock_version: u64,
    model_key: String,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CopilotModelSelectionHistory {
    schema_version: String,
    session_id: String,
    selections: Vec<CopilotModelSelectionHistoryEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateSessionInput {
    title: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "eventType", deny_unknown_fields)]
pub enum ConversationLifecycleInput {
    #[serde(rename = "session.title_revised")]
    SessionTitleRevised {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "expectedRevision")]
        expected_revision: u64,
        title: Option<String>,
    },
    #[serde(rename = "message.revised")]
    MessageRevised {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "expectedRevision")]
        expected_revision: u64,
        content: String,
    },
    #[serde(rename = "message.tombstoned")]
    MessageTombstoned {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "expectedRevision")]
        expected_revision: u64,
        reason: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApplyConversationLifecycleResponse {
    replayed: bool,
    event: ConversationSyncEvent,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationLifecycleMutationResult {
    replayed: bool,
    event_type: String,
    session_id: String,
    entity_id: String,
    revision: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrepareTurnInput {
    session_id: String,
    client_event_id: String,
    text: String,
    client_created_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubmitTurnInput {
    session_id: String,
    text: String,
    answer: Option<String>,
    question_message_id: Option<String>,
    model_selection: Option<ConversationModelSelection>,
    client_created_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TurnIdentityInput {
    session_id: String,
    turn_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopLocalTurnUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    total_tokens: Option<u64>,
    cost_usd: Option<f64>,
    latency_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopLocalRuntimeAttestation {
    runtime: String,
    runtime_version: String,
    runtime_session_id: String,
    runtime_turn_id: String,
    enabled_toolsets: Vec<Value>,
    tool_call_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopLocalOutput {
    text: String,
    provider_id: String,
    model_id: String,
    provider_request_id: Option<String>,
    usage: DesktopLocalTurnUsage,
    runtime: DesktopLocalRuntimeAttestation,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CompleteTurnInput {
    session_id: String,
    turn_id: String,
    completion_event_id: String,
    output: DesktopLocalOutput,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FailTurnInput {
    session_id: String,
    turn_id: String,
    error_code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeBindingInput {
    session_id: String,
    turn_id: String,
    runtime_session_id: String,
    runtime_stored_session_id: String,
    runtime_turn_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelMessage {
    role: String,
    content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteProfile {
    provider_id: String,
    model_id: String,
    reasoning_effort: Option<String>,
    max_output_tokens: u64,
    route_profile_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContextProfile {
    snapshot_id: String,
    packet_sha256: String,
    context_policy_sha256: String,
    active_summary_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeProfile {
    engine: String,
    session_mode: String,
    tool_policy: String,
    enabled_toolsets: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecutionProfile {
    contract_version: String,
    profile: String,
    task_key: String,
    route: RouteProfile,
    context: ContextProfile,
    runtime: RuntimeProfile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopLocalTurn {
    id: String,
    session_id: String,
    device_id: String,
    client_event_id: String,
    completion_event_id: Option<String>,
    status: String,
    replayed: bool,
    contract_version: String,
    execution_profile: ExecutionProfile,
    execution_profile_sha256: String,
    context_snapshot_id: String,
    packet_sha256: String,
    compiled_messages: Vec<ModelMessage>,
    compiled_messages_sha256: String,
    user_message_id: String,
    assistant_message_id: Option<String>,
    execution_attempt_id: Option<String>,
    lease_expires_at: Option<String>,
    output_sha256: Option<String>,
    error_code: Option<String>,
    created_at: String,
    updated_at: String,
    completed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct ServerCompleteRequest {
    device_id: String,
    execution_attempt_id: String,
    completion_event_id: String,
    packet_sha256: String,
    compiled_messages_sha256: String,
    execution_profile_sha256: String,
    output: DesktopLocalOutput,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OutboxEntryPayload {
    version: String,
    turn: DesktopLocalTurn,
    runtime_binding: Option<RuntimeBindingInput>,
    pending_completion: Option<ServerCompleteRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OutboxEntry {
    session_id: String,
    turn_id: String,
    client_event_id: String,
    stage: String,
    payload_sha256: String,
    updated_at: String,
    #[serde(skip)]
    payload: Option<OutboxEntryPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubmissionPayload {
    version: String,
    text: String,
    answer: Option<String>,
    question_message_id: Option<String>,
    model_selection: Option<ConversationModelSelection>,
    client_created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubmissionIntent {
    session_id: String,
    client_event_id: String,
    stage: String,
    request_sha256: String,
    payload_sha256: String,
    attempt_count: u32,
    updated_at: String,
    #[serde(skip)]
    payload: Option<SubmissionPayload>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ManagedMessageRequest<'a> {
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    question_message_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_selection: Option<&'a ConversationModelSelection>,
    intent: &'static str,
    request_id: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ManagedSubmissionQuarantine {
    session_id: String,
    client_event_id: String,
    request_sha256: String,
    failure_code: String,
    attempt_count: u32,
    quarantined_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProtectedPayloadRef {
    kind: String,
    owner_id: String,
    payload_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConversationOutbox {
    version: String,
    #[serde(default)]
    managed_submissions: Vec<SubmissionIntent>,
    #[serde(default)]
    managed_quarantine: Vec<ManagedSubmissionQuarantine>,
    #[serde(default)]
    submissions: Vec<SubmissionIntent>,
    #[serde(default)]
    entries: Vec<OutboxEntry>,
    #[serde(default)]
    retired_payloads: Vec<ProtectedPayloadRef>,
}

impl Default for ConversationOutbox {
    fn default() -> Self {
        Self {
            version: OUTBOX_VERSION.to_string(),
            managed_submissions: Vec::new(),
            managed_quarantine: Vec::new(),
            submissions: Vec::new(),
            entries: Vec::new(),
            retired_payloads: Vec::new(),
        }
    }
}

impl SubmissionIntent {
    fn payload(&self) -> Result<&SubmissionPayload, AppError> {
        self.payload.as_ref().ok_or_else(invalid_protected_payload)
    }

    fn protected_ref(&self, kind: &str) -> ProtectedPayloadRef {
        ProtectedPayloadRef {
            kind: kind.to_string(),
            owner_id: self.client_event_id.clone(),
            payload_sha256: self.payload_sha256.clone(),
        }
    }
}

impl OutboxEntry {
    fn payload(&self) -> Result<&OutboxEntryPayload, AppError> {
        self.payload.as_ref().ok_or_else(invalid_protected_payload)
    }

    fn payload_mut(&mut self) -> Result<&mut OutboxEntryPayload, AppError> {
        self.payload.as_mut().ok_or_else(invalid_protected_payload)
    }

    fn protected_ref(&self) -> ProtectedPayloadRef {
        ProtectedPayloadRef {
            kind: LOCAL_TURN_PAYLOAD_KIND.to_string(),
            owner_id: self.turn_id.clone(),
            payload_sha256: self.payload_sha256.clone(),
        }
    }

    fn refresh_payload_sha256(&mut self) -> Result<(), AppError> {
        self.payload_sha256 = protected_payload_digest(self.payload()?)?;
        Ok(())
    }

    fn public_value(&self) -> Result<Value, AppError> {
        let payload = self.payload()?;
        Ok(serde_json::json!({
            "sessionId": &self.session_id,
            "turnId": &self.turn_id,
            "clientEventId": &self.client_event_id,
            "stage": &self.stage,
            "turn": &payload.turn,
            "runtimeBinding": &payload.runtime_binding,
            "pendingCompletion": &payload.pending_completion,
            "updatedAt": &self.updated_at,
        }))
    }
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope<T> {
    data: Option<T>,
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
struct ApiListEnvelope<T> {
    data: Option<Vec<T>>,
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    code: String,
    message: String,
}

#[tauri::command]
pub async fn company_os_copilot_register_device() -> Result<SyncDevice, AppError> {
    let (_, metadata) = credential().await?;
    register_sync_device(&metadata).await
}

#[tauri::command]
pub async fn company_os_copilot_converge(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
) -> Result<CopilotConvergenceResult, AppError> {
    let _sync_guard = state.sync.lock().await;
    let (_, metadata) = credential().await?;
    let device = register_sync_device(&metadata).await?;
    validate_sync_device(&device, &metadata.device_id)?;

    let sync_path = sync_state_path(&app)?;
    let saved = read_sync_state(&sync_path).await?;
    let mut authority_digest = saved
        .filter(|saved| saved.device_id == metadata.device_id)
        .map(|saved| saved.authority_digest);
    let mut cursor = device.last_ack_cursor.clone();
    let mut stable_authority: Option<String> = None;
    let mut canonical_refresh_required = false;
    let mut event_count = 0usize;

    for page_index in 0..MAX_SYNC_PAGES {
        let mut path = format!(
            "/api/copilot/sync/events?deviceId={}&after={}&limit={SYNC_PAGE_LIMIT}",
            urlencoding::encode(&metadata.device_id),
            urlencoding::encode(&cursor),
        );
        if let Some(known) = authority_digest.as_deref() {
            path.push_str("&knownAuthorityDigest=");
            path.push_str(&urlencoding::encode(known));
        }
        let page: PullSyncEvents = get_typed(&path).await?;
        validate_sync_page(&page, &cursor, authority_digest.as_deref())?;
        if stable_authority
            .as_deref()
            .is_some_and(|stable| stable != page.authority_digest)
        {
            return Err(AppError::new(
                "company_os_conversation_authority_changed",
                "Conversation access changed during sync. Refresh again.",
            ));
        }
        stable_authority = Some(page.authority_digest.clone());
        authority_digest = Some(page.authority_digest.clone());
        canonical_refresh_required |= page.canonical_refresh_required;
        event_count = event_count
            .checked_add(page.events.len())
            .ok_or_else(invalid_response)?;
        cursor = page.next_cursor;
        if !page.has_more {
            break;
        }
        if page_index + 1 == MAX_SYNC_PAGES {
            return Err(AppError::new(
                "company_os_conversation_sync_incomplete",
                "Conversation sync needs another refresh.",
            ));
        }
    }

    let acknowledged: SyncDevice = post_typed(
        "/api/copilot/sync/ack",
        serde_json::json!({
            "deviceId": metadata.device_id,
            "throughCursor": cursor,
        }),
    )
    .await?;
    validate_sync_device(&acknowledged, &metadata.device_id)?;
    if acknowledged.last_ack_cursor != cursor {
        return Err(invalid_response());
    }

    let authority_digest = stable_authority.ok_or_else(invalid_response)?;
    write_sync_state(
        &sync_path,
        ConversationSyncState {
            version: SYNC_STATE_VERSION.to_string(),
            device_id: metadata.device_id,
            through_cursor: cursor.clone(),
            authority_digest: authority_digest.clone(),
        },
    )
    .await?;

    Ok(CopilotConvergenceResult {
        through_cursor: cursor,
        authority_digest,
        canonical_refresh_required,
        event_count,
    })
}

async fn register_sync_device(
    metadata: &company_os::ConnectionMetadata,
) -> Result<SyncDevice, AppError> {
    let device: SyncDevice = post_typed(
        "/api/copilot/sync/devices",
        serde_json::json!({
            "deviceId": metadata.device_id,
            "clientKind": "desktop",
            "displayName": "Company OS Mac",
        }),
    )
    .await?;
    validate_sync_device(&device, &metadata.device_id)?;
    Ok(device)
}

#[tauri::command]
pub async fn company_os_copilot_list_sessions(
    limit: Option<u16>,
) -> Result<CopilotSessionList, AppError> {
    let limit = limit.unwrap_or(50).clamp(1, 100);
    let path = format!("/api/copilot/sessions?status=active&limit={limit}");
    let response: ApiListEnvelope<CopilotSession> = send(Method::GET, &path, None).await?;
    if let Some(error) = response.error {
        return Err(api_error(StatusCode::INTERNAL_SERVER_ERROR, error));
    }
    let data = response.data.ok_or_else(invalid_response)?;
    for session in &data {
        require_uuid(&session.id, "session id")?;
        if session.status != "active" {
            return Err(invalid_response());
        }
    }
    Ok(CopilotSessionList {
        data,
        next_cursor: response.next_cursor,
    })
}

#[tauri::command]
pub async fn company_os_copilot_create_session(
    input: CreateSessionInput,
) -> Result<CopilotSession, AppError> {
    let title = input
        .title
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if title
        .as_ref()
        .is_some_and(|value| value.chars().count() > 200)
    {
        return Err(invalid_request("Session title is too long."));
    }
    let session: CopilotSession = post_typed(
        "/api/copilot/sessions",
        serde_json::json!({ "scope": "company", "title": title }),
    )
    .await?;
    require_uuid(&session.id, "session id")?;
    if session.status != "active" {
        return Err(invalid_response());
    }
    Ok(session)
}

#[tauri::command]
pub async fn company_os_copilot_apply_lifecycle(
    input: ConversationLifecycleInput,
) -> Result<ConversationLifecycleMutationResult, AppError> {
    let (_, metadata) = credential().await?;
    let client_event_id = uuid::Uuid::new_v4().to_string();
    let (session_id, expected_revision, event_type, entity_id, body) = match &input {
        ConversationLifecycleInput::SessionTitleRevised {
            session_id,
            expected_revision,
            title,
        } => {
            require_uuid(session_id, "session id")?;
            require_positive_revision(*expected_revision)?;
            if title.as_deref().is_some_and(|value| {
                value.trim().is_empty() || value.chars().count() > 200
            }) {
                return Err(invalid_request("Session title is invalid."));
            }
            (
                session_id,
                *expected_revision,
                "session.title_revised",
                session_id,
                serde_json::json!({
                    "deviceId": metadata.device_id,
                    "clientEventId": client_event_id,
                    "eventType": "session.title_revised",
                    "expectedRevision": expected_revision,
                    "title": title,
                }),
            )
        }
        ConversationLifecycleInput::MessageRevised {
            session_id,
            message_id,
            expected_revision,
            content,
        } => {
            require_uuid(session_id, "session id")?;
            require_uuid(message_id, "message id")?;
            require_positive_revision(*expected_revision)?;
            if content.is_empty() || content.chars().count() > 16_000 {
                return Err(invalid_request("Message correction is invalid."));
            }
            (
                session_id,
                *expected_revision,
                "message.revised",
                message_id,
                serde_json::json!({
                    "deviceId": metadata.device_id,
                    "clientEventId": client_event_id,
                    "eventType": "message.revised",
                    "messageId": message_id,
                    "expectedRevision": expected_revision,
                    "content": content,
                }),
            )
        }
        ConversationLifecycleInput::MessageTombstoned {
            session_id,
            message_id,
            expected_revision,
            reason,
        } => {
            require_uuid(session_id, "session id")?;
            require_uuid(message_id, "message id")?;
            require_positive_revision(*expected_revision)?;
            if reason.trim().is_empty() || reason.chars().count() > 200 {
                return Err(invalid_request("Message deletion reason is invalid."));
            }
            (
                session_id,
                *expected_revision,
                "message.tombstoned",
                message_id,
                serde_json::json!({
                    "deviceId": metadata.device_id,
                    "clientEventId": client_event_id,
                    "eventType": "message.tombstoned",
                    "messageId": message_id,
                    "expectedRevision": expected_revision,
                    "reason": reason.trim(),
                }),
            )
        }
    };
    let response: ApplyConversationLifecycleResponse = post_typed(
        &format!("/api/copilot/sessions/{session_id}/sync/lifecycle"),
        body,
    )
    .await?;
    validate_lifecycle_mutation_response(
        &response,
        event_type,
        session_id,
        entity_id,
        expected_revision,
        &metadata.device_id,
        &client_event_id,
    )?;
    Ok(ConversationLifecycleMutationResult {
        replayed: response.replayed,
        event_type: event_type.to_string(),
        session_id: session_id.to_string(),
        entity_id: entity_id.to_string(),
        revision: expected_revision + 1,
    })
}

#[tauri::command]
pub async fn company_os_copilot_list_messages(
    session_id: String,
) -> Result<Vec<CopilotMessage>, AppError> {
    require_uuid(&session_id, "session id")?;
    let messages: Vec<CopilotMessage> =
        get_typed(&format!("/api/copilot/sessions/{session_id}/messages")).await?;
    for message in &messages {
        require_uuid(&message.id, "message id")?;
        if message.session_id != session_id
            || !matches!(
                message.role.as_str(),
                "user" | "assistant" | "system" | "tool"
            )
            || message
                .parent_message_id
                .as_deref()
                .is_some_and(|value| uuid::Uuid::parse_str(value).is_err())
            || message
                .turn
                .as_ref()
                .is_some_and(|turn| !valid_copilot_turn(turn))
        {
            return Err(invalid_response());
        }
    }
    Ok(messages)
}

#[tauri::command]
pub async fn company_os_copilot_model_choices(
    session_id: String,
) -> Result<CopilotModelChoices, AppError> {
    require_uuid(&session_id, "session id")?;
    let report: CopilotModelChoices =
        get_typed(&format!("/api/copilot/sessions/{session_id}/model-choices")).await?;
    validate_model_choices(&report, &session_id)?;
    Ok(report)
}

#[tauri::command]
pub async fn company_os_copilot_model_selection_history(
    session_id: String,
) -> Result<CopilotModelSelectionHistory, AppError> {
    require_uuid(&session_id, "session id")?;
    let history: CopilotModelSelectionHistory =
        get_typed(&format!("/api/copilot/sessions/{session_id}/model-selections")).await?;
    validate_model_selection_history(&history, &session_id)?;
    Ok(history)
}

/// Stages the request identity before admitting the turn through the canonical
/// server-owned Agent Work route. Embedded desktop runtimes are not consulted.
#[tauri::command]
pub async fn company_os_copilot_submit_message(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: SubmitTurnInput,
) -> Result<ManagedConversationTurn, AppError> {
    let _submission_guard = state.submission.lock().await;
    let submission = stage_managed_submission(&app, &state, input).await?;
    submit_staged_managed_message(&app, &state, submission).await
}

#[tauri::command]
pub async fn company_os_copilot_resume_managed_messages(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
) -> Result<Vec<ManagedConversationTurn>, AppError> {
    let _submission_guard = state.submission.lock().await;
    let submissions = {
        let _io_guard = state.io.lock().await;
        let path = outbox_path(&app)?;
        read_outbox(&path, &state).await?.managed_submissions
    };
    recover_managed_submissions(submissions, |submission| {
        submit_staged_managed_message(&app, &state, submission)
    })
    .await
}

async fn submit_staged_managed_message(
    app: &AppHandle,
    state: &ConversationOutboxState,
    submission: SubmissionIntent,
) -> Result<ManagedConversationTurn, AppError> {
    let submission = match begin_managed_submission_attempt(app, state, &submission).await {
        Ok(submission) => submission,
        Err(error) => {
            if is_permanent_managed_submission_error(&error) {
                quarantine_managed_submission(app, state, &submission, &error).await?;
            }
            return Err(error);
        }
    };
    let request = match managed_submission_request(&submission) {
        Ok(request) => request,
        Err(error) => {
            if is_permanent_managed_submission_error(&error) {
                quarantine_managed_submission(app, state, &submission, &error).await?;
            }
            return Err(error);
        }
    };
    let turn: ManagedConversationTurn = match post_typed(
        &format!("/api/copilot/sessions/{}/messages", submission.session_id),
        request,
    )
    .await
    {
        Ok(turn) => turn,
        Err(error) => {
            if is_permanent_managed_submission_error(&error) {
                quarantine_managed_submission(app, state, &submission, &error).await?;
            }
            return Err(error);
        }
    };
    validate_managed_turn(&turn, &submission)?;
    finish_managed_submission(app, state, &submission).await?;
    Ok(turn)
}

async fn recover_managed_submissions<F, Fut>(
    submissions: Vec<SubmissionIntent>,
    mut submit: F,
) -> Result<Vec<ManagedConversationTurn>, AppError>
where
    F: FnMut(SubmissionIntent) -> Fut,
    Fut: Future<Output = Result<ManagedConversationTurn, AppError>>,
{
    let mut turns = Vec::with_capacity(submissions.len());
    let mut first_error = None;
    let mut blocked_conversations = HashSet::new();
    for submission in submissions {
        if blocked_conversations.contains(&submission.session_id) {
            continue;
        }
        let session_id = submission.session_id.clone();
        match submit(submission).await {
            Ok(turn) => turns.push(turn),
            Err(error) => {
                blocked_conversations.insert(session_id);
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(turns),
    }
}

#[tauri::command]
pub async fn company_os_copilot_prepare_turn(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: PrepareTurnInput,
) -> Result<DesktopLocalTurn, AppError> {
    let input = validate_prepare_input(input)?;
    let turn = prepare_remote_turn(&input).await?;
    persist_turn(&app, &state, turn.clone()).await?;
    Ok(turn)
}

/// Stages a user submission before the first HTTP byte leaves the process.
/// A dropped response or restart therefore reuses the protected payload and
/// stable server idempotency identity. Missing protected payloads require review.
#[tauri::command]
pub async fn company_os_copilot_submit_turn(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: SubmitTurnInput,
) -> Result<DesktopLocalTurn, AppError> {
    let _submission_guard = state.submission.lock().await;
    let submission = stage_submission(&app, &state, input).await?;
    prepare_staged_submission(&app, &state, &submission).await
}

#[tauri::command]
pub async fn company_os_copilot_resume_submissions(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
) -> Result<Vec<DesktopLocalTurn>, AppError> {
    let _submission_guard = state.submission.lock().await;
    let submissions = {
        let _io_guard = state.io.lock().await;
        let path = outbox_path(&app)?;
        read_outbox(&path, &state).await?.submissions
    };
    let mut turns = Vec::with_capacity(submissions.len());
    let mut first_error = None;
    for submission in submissions {
        match prepare_staged_submission(&app, &state, &submission).await {
            Ok(turn) => turns.push(turn),
            Err(error) => {
                if is_permanent_managed_submission_error(&error) {
                    terminalize_local_submission(&app, &state, &submission).await?;
                }
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    Ok(turns)
}

async fn prepare_staged_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    submission: &SubmissionIntent,
) -> Result<DesktopLocalTurn, AppError> {
    let payload = submission.payload()?;
    let input = PrepareTurnInput {
        session_id: submission.session_id.clone(),
        client_event_id: submission.client_event_id.clone(),
        text: payload.text.clone(),
        client_created_at: Some(payload.client_created_at.clone()),
    };
    let turn = prepare_remote_turn(&input).await?;
    persist_turn_and_finish_submission(app, state, turn.clone(), submission).await?;
    Ok(turn)
}

async fn terminalize_local_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    submission: &SubmissionIntent,
) -> Result<(), AppError> {
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path, state).await?;
    outbox
        .submissions
        .retain(|candidate| !same_submission_identity(candidate, submission));
    write_outbox(&path, &mut outbox, state).await
}

async fn prepare_remote_turn(input: &PrepareTurnInput) -> Result<DesktopLocalTurn, AppError> {
    let (_, metadata) = credential().await?;
    let turn: DesktopLocalTurn = post_typed(
        &format!("/api/copilot/sessions/{}/local-turns", input.session_id),
        serde_json::json!({
            "deviceId": metadata.device_id,
            "clientEventId": input.client_event_id,
            "text": input.text,
            "clientCreatedAt": input.client_created_at,
        }),
    )
    .await?;
    validate_turn(&turn, &input.session_id, &metadata.device_id)?;
    if turn.client_event_id != input.client_event_id {
        return Err(invalid_response());
    }
    Ok(turn)
}

#[tauri::command]
pub async fn company_os_copilot_get_turn(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: TurnIdentityInput,
) -> Result<DesktopLocalTurn, AppError> {
    let (_, metadata) = credential().await?;
    validate_turn_identity(&input)?;
    let turn: DesktopLocalTurn = get_typed(&format!(
        "/api/copilot/sessions/{}/local-turns/{}?deviceId={}",
        input.session_id, input.turn_id, metadata.device_id
    ))
    .await?;
    validate_turn(&turn, &input.session_id, &metadata.device_id)?;
    persist_turn(&app, &state, turn.clone()).await?;
    Ok(turn)
}

#[tauri::command]
pub async fn company_os_copilot_claim_turn(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: TurnIdentityInput,
) -> Result<DesktopLocalTurn, AppError> {
    claim_turn(&app, &state, &input).await
}

async fn claim_turn(
    app: &AppHandle,
    state: &ConversationOutboxState,
    input: &TurnIdentityInput,
) -> Result<DesktopLocalTurn, AppError> {
    let (_, metadata) = credential().await?;
    validate_turn_identity(input)?;
    let turn: DesktopLocalTurn = post_typed(
        &format!(
            "/api/copilot/sessions/{}/local-turns/{}/claim",
            input.session_id, input.turn_id
        ),
        serde_json::json!({ "deviceId": metadata.device_id }),
    )
    .await?;
    validate_turn(&turn, &input.session_id, &metadata.device_id)?;
    if turn.status == "running" && turn.execution_attempt_id.is_none() {
        return Err(invalid_response());
    }
    persist_turn(app, state, turn.clone()).await?;
    Ok(turn)
}

#[tauri::command]
pub async fn company_os_copilot_record_runtime(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: RuntimeBindingInput,
) -> Result<(), AppError> {
    record_runtime_binding(&app, &state, input).await
}

async fn record_runtime_binding(
    app: &AppHandle,
    state: &ConversationOutboxState,
    input: RuntimeBindingInput,
) -> Result<(), AppError> {
    require_uuid(&input.session_id, "session id")?;
    require_uuid(&input.turn_id, "turn id")?;
    require_nonempty(&input.runtime_session_id, "runtime session id")?;
    require_nonempty(
        &input.runtime_stored_session_id,
        "runtime stored session id",
    )?;
    require_nonempty(&input.runtime_turn_id, "runtime turn id")?;
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path, state).await?;
    let entry = find_entry_mut(&mut outbox, &input.session_id, &input.turn_id)?;
    if let Some(existing) = &entry.payload()?.runtime_binding {
        if existing != &input {
            return Err(conflict(
                "Runtime binding cannot change after execution starts.",
            ));
        }
    } else {
        entry.payload_mut()?.runtime_binding = Some(input);
        entry.stage = "runtime_bound".to_string();
        entry.updated_at = now();
        entry.refresh_payload_sha256()?;
        write_outbox(&path, &mut outbox, state).await?;
    }
    Ok(())
}

#[tauri::command]
pub async fn company_os_copilot_complete_turn(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: CompleteTurnInput,
) -> Result<DesktopLocalTurn, AppError> {
    let request = stage_completion(&app, &state, &input).await?;
    send_staged_completion(&app, &state, &input.session_id, &input.turn_id, request).await
}

#[tauri::command]
pub async fn company_os_copilot_replay_completion(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: TurnIdentityInput,
) -> Result<DesktopLocalTurn, AppError> {
    validate_turn_identity(&input)?;
    let request = {
        let _guard = state.io.lock().await;
        let path = outbox_path(&app)?;
        let outbox = read_outbox(&path, &state).await?;
        find_entry(&outbox, &input.session_id, &input.turn_id)?
            .payload()?
            .pending_completion
            .clone()
            .ok_or_else(|| conflict("No completion is waiting to be replayed."))?
    };
    send_staged_completion(&app, &state, &input.session_id, &input.turn_id, request).await
}

#[tauri::command]
pub async fn company_os_copilot_fail_turn(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: FailTurnInput,
) -> Result<DesktopLocalTurn, AppError> {
    require_uuid(&input.session_id, "session id")?;
    require_uuid(&input.turn_id, "turn id")?;
    if !matches!(
        input.error_code.as_str(),
        "runtime_failed" | "runtime_unavailable" | "local_model_unavailable" | "cancelled"
    ) {
        return Err(invalid_request("Unsupported local execution failure code."));
    }
    fail_turn(
        &app,
        &state,
        &input.session_id,
        &input.turn_id,
        &input.error_code,
    )
    .await
}

async fn fail_turn(
    app: &AppHandle,
    state: &ConversationOutboxState,
    session_id: &str,
    turn_id: &str,
    error_code: &str,
) -> Result<DesktopLocalTurn, AppError> {
    let (_, metadata) = credential().await?;
    let attempt_id = {
        let _guard = state.io.lock().await;
        let path = outbox_path(app)?;
        let outbox = read_outbox(&path, state).await?;
        find_entry(&outbox, session_id, turn_id)?
            .payload()?
            .turn
            .execution_attempt_id
            .clone()
            .ok_or_else(|| conflict("The local turn has no execution attempt."))?
    };
    let turn: DesktopLocalTurn = post_typed(
        &format!(
            "/api/copilot/sessions/{}/local-turns/{}/fail",
            session_id, turn_id
        ),
        serde_json::json!({
            "deviceId": metadata.device_id,
            "executionAttemptId": attempt_id,
            "errorCode": error_code,
        }),
    )
    .await?;
    validate_turn(&turn, session_id, &metadata.device_id)?;
    persist_turn(app, state, turn.clone()).await?;
    Ok(turn)
}

#[tauri::command]
pub async fn company_os_copilot_pending_turns(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
) -> Result<Vec<Value>, AppError> {
    let _guard = state.io.lock().await;
    let path = outbox_path(&app)?;
    let outbox = read_outbox(&path, &state).await?;
    outbox
        .entries
        .into_iter()
        .filter(|entry| !matches!(entry.stage.as_str(), "completed" | "failed"))
        .map(|entry| entry.public_value())
        .collect()
}

/// Owns the entire local execution boundary after a turn has been prepared.
/// React cannot select a model endpoint, send the Hermes capability, forge
/// runtime evidence, or acknowledge a completion before it is durably staged.
#[tauri::command]
pub async fn company_os_copilot_execute_turn(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: TurnIdentityInput,
) -> Result<DesktopLocalTurn, AppError> {
    validate_turn_identity(&input)?;
    let _execution_guard = state.execution.lock().await;

    let entry = outbox_entry(&app, &state, &input.session_id, &input.turn_id).await?;
    if let Some(request) = entry.payload()?.pending_completion.clone() {
        return send_staged_completion(&app, &state, &input.session_id, &input.turn_id, request)
            .await;
    }

    let (_, metadata) = credential().await?;
    let mut turn: DesktopLocalTurn = get_typed(&format!(
        "/api/copilot/sessions/{}/local-turns/{}?deviceId={}",
        input.session_id, input.turn_id, metadata.device_id
    ))
    .await?;
    validate_turn(&turn, &input.session_id, &metadata.device_id)?;
    persist_turn(&app, &state, turn.clone()).await?;

    if matches!(turn.status.as_str(), "completed" | "failed") {
        return Ok(turn);
    }

    let refreshed_entry = outbox_entry(&app, &state, &input.session_id, &input.turn_id).await?;
    if refreshed_entry.payload()?.runtime_binding.is_some() {
        return fail_turn(
            &app,
            &state,
            &input.session_id,
            &input.turn_id,
            "runtime_failed",
        )
        .await;
    }

    if turn.status == "prepared" {
        turn = claim_turn(&app, &state, &input).await?;
    }
    if turn.status != "running" || turn.execution_attempt_id.is_none() {
        return Err(conflict("The local turn is not ready to execute."));
    }

    let hermes_request = crate::hermes_bridge::ContainedHermesTurnRequest {
        messages: turn
            .compiled_messages
            .iter()
            .map(|message| crate::hermes_bridge::ContainedHermesMessage {
                role: message.role.clone(),
                content: message.content.clone(),
            })
            .collect(),
        route_provider: turn.execution_profile.route.provider_id.clone(),
        route_model: turn.execution_profile.route.model_id.clone(),
        reasoning_effort: turn.execution_profile.route.reasoning_effort.clone(),
        max_output_tokens: turn.execution_profile.route.max_output_tokens,
    };
    let binding_app = app.clone();
    let binding_state: &ConversationOutboxState = &state;
    let binding_session_id = input.session_id.clone();
    let binding_turn_id = input.turn_id.clone();
    let result = crate::hermes_bridge::run_contained_hermes_turn(
        &app,
        hermes_request,
        move |binding| async move {
            record_runtime_binding(
                &binding_app,
                binding_state,
                RuntimeBindingInput {
                    session_id: binding_session_id,
                    turn_id: binding_turn_id,
                    runtime_session_id: binding.runtime_session_id,
                    runtime_stored_session_id: binding.runtime_stored_session_id,
                    runtime_turn_id: binding.runtime_turn_id,
                },
            )
            .await
        },
    )
    .await;

    let result = match result {
        Ok(result) => result,
        Err(error) => {
            let failure_code = if matches!(
                error.code.as_str(),
                "company_os_local_model_route_mismatch" | "company_os_local_model_invalid"
            ) {
                "local_model_unavailable"
            } else if error.code == "company_os_local_runtime_unavailable" {
                "runtime_unavailable"
            } else {
                "runtime_failed"
            };
            let _ = fail_turn(
                &app,
                &state,
                &input.session_id,
                &input.turn_id,
                failure_code,
            )
            .await;
            return Err(error);
        }
    };

    let completion = CompleteTurnInput {
        session_id: input.session_id.clone(),
        turn_id: input.turn_id.clone(),
        completion_event_id: uuid::Uuid::new_v4().to_string(),
        output: DesktopLocalOutput {
            text: result.text,
            provider_id: result.provider_id,
            model_id: result.model_id,
            provider_request_id: result.provider_request_id,
            usage: DesktopLocalTurnUsage {
                input_tokens: result.usage.input_tokens,
                output_tokens: result.usage.output_tokens,
                cache_read_tokens: result.usage.cache_read_tokens,
                cache_write_tokens: result.usage.cache_write_tokens,
                total_tokens: result.usage.total_tokens,
                cost_usd: result.usage.cost_usd,
                latency_ms: result.latency_ms,
            },
            runtime: DesktopLocalRuntimeAttestation {
                runtime: "hermes".to_string(),
                runtime_version: result.runtime_version,
                runtime_session_id: result.runtime_session_id,
                runtime_turn_id: result.runtime_turn_id,
                enabled_toolsets: Vec::new(),
                tool_call_count: 0,
            },
        },
    };
    let request = stage_completion(&app, &state, &completion).await?;
    send_staged_completion(&app, &state, &input.session_id, &input.turn_id, request).await
}

async fn outbox_entry(
    app: &AppHandle,
    state: &ConversationOutboxState,
    session_id: &str,
    turn_id: &str,
) -> Result<OutboxEntry, AppError> {
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let outbox = read_outbox(&path, state).await?;
    find_entry(&outbox, session_id, turn_id).cloned()
}

async fn stage_completion(
    app: &AppHandle,
    state: &ConversationOutboxState,
    input: &CompleteTurnInput,
) -> Result<ServerCompleteRequest, AppError> {
    require_uuid(&input.session_id, "session id")?;
    require_uuid(&input.turn_id, "turn id")?;
    require_uuid(&input.completion_event_id, "completion event id")?;
    let (_, metadata) = credential().await?;
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path, state).await?;
    let entry = find_entry_mut(&mut outbox, &input.session_id, &input.turn_id)?;
    let request = {
        let payload = entry.payload()?;
        validate_output(
            &payload.turn,
            payload.runtime_binding.as_ref(),
            &input.output,
        )?;
        let attempt_id = payload
            .turn
            .execution_attempt_id
            .clone()
            .ok_or_else(|| conflict("The local turn has not been claimed."))?;
        ServerCompleteRequest {
            device_id: metadata.device_id,
            execution_attempt_id: attempt_id,
            completion_event_id: input.completion_event_id.clone(),
            packet_sha256: payload.turn.packet_sha256.clone(),
            compiled_messages_sha256: payload.turn.compiled_messages_sha256.clone(),
            execution_profile_sha256: payload.turn.execution_profile_sha256.clone(),
            output: input.output.clone(),
        }
    };
    if let Some(existing) = &entry.payload()?.pending_completion {
        if existing != &request {
            return Err(conflict(
                "A different completion is already waiting for acknowledgement.",
            ));
        }
    } else {
        entry.payload_mut()?.pending_completion = Some(request.clone());
    }
    entry.stage = "completion_pending".to_string();
    entry.updated_at = now();
    entry.refresh_payload_sha256()?;
    write_outbox(&path, &mut outbox, state).await?;
    Ok(request)
}

async fn send_staged_completion(
    app: &AppHandle,
    state: &ConversationOutboxState,
    session_id: &str,
    turn_id: &str,
    request: ServerCompleteRequest,
) -> Result<DesktopLocalTurn, AppError> {
    let (_, metadata) = credential().await?;
    if request.device_id != metadata.device_id {
        return Err(conflict(
            "The pending completion belongs to another desktop device.",
        ));
    }
    let turn: DesktopLocalTurn = post_typed(
        &format!("/api/copilot/sessions/{session_id}/local-turns/{turn_id}/complete"),
        serde_json::to_value(&request).map_err(|_| invalid_response())?,
    )
    .await?;
    validate_turn(&turn, session_id, &metadata.device_id)?;
    if turn.status != "completed" || turn.assistant_message_id.is_none() {
        return Err(invalid_response());
    }
    persist_turn(app, state, turn.clone()).await?;
    Ok(turn)
}

async fn persist_turn(
    app: &AppHandle,
    state: &ConversationOutboxState,
    turn: DesktopLocalTurn,
) -> Result<(), AppError> {
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path, state).await?;
    upsert_turn(&mut outbox, turn)?;
    write_outbox(&path, &mut outbox, state).await
}

async fn persist_turn_and_finish_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    turn: DesktopLocalTurn,
    submission: &SubmissionIntent,
) -> Result<(), AppError> {
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path, state).await?;
    finish_submission(&mut outbox, turn, submission)?;
    write_outbox(&path, &mut outbox, state).await
}

async fn finish_managed_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    submission: &SubmissionIntent,
) -> Result<(), AppError> {
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path, state).await?;
    finish_managed_submission_in_outbox(&mut outbox, submission)?;
    write_outbox(&path, &mut outbox, state).await
}

fn finish_managed_submission_in_outbox(
    outbox: &mut ConversationOutbox,
    submission: &SubmissionIntent,
) -> Result<(), AppError> {
    if !outbox
        .managed_submissions
        .iter()
        .any(|candidate| same_submission_identity(candidate, submission))
    {
        return Err(conflict(
            "Durable managed-message intent changed before the server acknowledged it.",
        ));
    }
    outbox
        .managed_submissions
        .retain(|candidate| !same_submission_identity(candidate, submission));
    Ok(())
}

fn finish_submission(
    outbox: &mut ConversationOutbox,
    turn: DesktopLocalTurn,
    submission: &SubmissionIntent,
) -> Result<(), AppError> {
    if turn.session_id != submission.session_id
        || turn.client_event_id != submission.client_event_id
    {
        return Err(conflict(
            "Prepared turn does not match its durable submission intent.",
        ));
    }
    if !outbox
        .submissions
        .iter()
        .any(|candidate| same_submission_identity(candidate, submission))
    {
        return Err(conflict(
            "Durable submission intent changed before the server acknowledged it.",
        ));
    }
    upsert_turn(outbox, turn)?;
    outbox
        .submissions
        .retain(|candidate| !same_submission_identity(candidate, submission));
    Ok(())
}

fn upsert_turn(outbox: &mut ConversationOutbox, turn: DesktopLocalTurn) -> Result<(), AppError> {
    if matches!(turn.status.as_str(), "completed" | "failed") {
        outbox.entries.retain(|entry| entry.turn_id != turn.id);
        return Ok(());
    }
    let stage = turn.status.clone();
    if let Some(entry) = outbox
        .entries
        .iter_mut()
        .find(|entry| entry.turn_id == turn.id)
    {
        if entry.session_id != turn.session_id || entry.client_event_id != turn.client_event_id {
            return Err(conflict("Local turn identity changed during replay."));
        }
        entry.stage = stage;
        entry.payload_mut()?.turn = turn;
        entry.updated_at = now();
        entry.refresh_payload_sha256()?;
    } else {
        let payload = OutboxEntryPayload {
            version: TURN_PAYLOAD_VERSION.to_string(),
            turn,
            runtime_binding: None,
            pending_completion: None,
        };
        let payload_sha256 = protected_payload_digest(&payload)?;
        outbox.entries.push(OutboxEntry {
            session_id: payload.turn.session_id.clone(),
            turn_id: payload.turn.id.clone(),
            client_event_id: payload.turn.client_event_id.clone(),
            stage,
            payload_sha256,
            updated_at: now(),
            payload: Some(payload),
        });
    }
    Ok(())
}

async fn stage_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    input: SubmitTurnInput,
) -> Result<SubmissionIntent, AppError> {
    if input.answer.is_some()
        || input.question_message_id.is_some()
        || input.model_selection.is_some()
    {
        return Err(invalid_request(
            "Typed server interactions cannot use the compatibility-only local turn path.",
        ));
    }
    let prepared = validate_prepare_input(PrepareTurnInput {
        session_id: input.session_id,
        client_event_id: uuid::Uuid::new_v4().to_string(),
        text: input.text,
        client_created_at: Some(input.client_created_at.unwrap_or_else(now)),
    })?;
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path, state).await?;
    let payload = SubmissionPayload {
        version: SUBMISSION_PAYLOAD_VERSION.to_string(),
        text: prepared.text,
        answer: None,
        question_message_id: None,
        model_selection: None,
        client_created_at: prepared.client_created_at.ok_or_else(invalid_response)?,
    };
    let payload_sha256 = protected_payload_digest(&payload)?;
    let submission = insert_or_reuse_submission(
        &mut outbox,
        SubmissionIntent {
            session_id: prepared.session_id,
            client_event_id: prepared.client_event_id,
            stage: "pending".to_string(),
            request_sha256: payload_sha256.clone(),
            payload_sha256,
            attempt_count: 0,
            updated_at: now(),
            payload: Some(payload),
        },
    )?;
    write_outbox(&path, &mut outbox, state).await?;
    Ok(submission)
}

async fn stage_managed_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    input: SubmitTurnInput,
) -> Result<SubmissionIntent, AppError> {
    let prepared = validate_managed_submit_input(input)?;
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path, state).await?;
    let submission = insert_or_reuse_managed_submission(&mut outbox, prepared)?;
    write_outbox(&path, &mut outbox, state).await?;
    Ok(submission)
}

async fn begin_managed_submission_attempt(
    app: &AppHandle,
    state: &ConversationOutboxState,
    submission: &SubmissionIntent,
) -> Result<SubmissionIntent, AppError> {
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path, state).await?;
    let current = outbox
        .managed_submissions
        .iter_mut()
        .find(|candidate| same_submission_identity(candidate, submission))
        .ok_or_else(|| conflict("Managed-message recovery intent was not found."))?;
    current.attempt_count = current
        .attempt_count
        .checked_add(1)
        .ok_or_else(|| conflict("Managed-message recovery attempt limit was exceeded."))?;
    current.updated_at = now();
    let attempted = current.clone();
    write_outbox(&path, &mut outbox, state).await?;
    Ok(attempted)
}

async fn quarantine_managed_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    submission: &SubmissionIntent,
    error: &AppError,
) -> Result<(), AppError> {
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path, state).await?;
    quarantine_managed_submission_in_outbox(&mut outbox, submission, error)?;
    write_outbox(&path, &mut outbox, state).await
}

fn quarantine_managed_submission_in_outbox(
    outbox: &mut ConversationOutbox,
    submission: &SubmissionIntent,
    error: &AppError,
) -> Result<(), AppError> {
    if !outbox
        .managed_submissions
        .iter()
        .any(|candidate| same_submission_identity(candidate, submission))
    {
        return Err(conflict(
            "Managed-message recovery intent changed before quarantine.",
        ));
    }
    outbox
        .managed_submissions
        .retain(|candidate| !same_submission_identity(candidate, submission));
    outbox.managed_quarantine.push(ManagedSubmissionQuarantine {
        session_id: submission.session_id.clone(),
        client_event_id: submission.client_event_id.clone(),
        request_sha256: submission.request_sha256.clone(),
        failure_code: error.code.clone(),
        attempt_count: submission.attempt_count,
        quarantined_at: now(),
    });
    if outbox.managed_quarantine.len() > MAX_RETAINED_TERMINAL_ENTRIES {
        let remove = outbox.managed_quarantine.len() - MAX_RETAINED_TERMINAL_ENTRIES;
        outbox.managed_quarantine.drain(0..remove);
    }
    Ok(())
}

fn is_permanent_managed_submission_error(error: &AppError) -> bool {
    matches!(
        error.code.as_str(),
        "company_os_bad_request"
            | "company_os_forbidden"
            | "company_os_not_found"
            | "company_os_conflict"
            | "company_os_unprocessable"
            | "company_os_recovery_review_required"
    )
}

fn managed_submission_request(submission: &SubmissionIntent) -> Result<Value, AppError> {
    let payload = submission.payload()?;
    serde_json::to_value(ManagedMessageRequest {
        text: &payload.text,
        answer: payload.answer.as_deref(),
        question_message_id: payload.question_message_id.as_deref(),
        model_selection: payload.model_selection.as_ref(),
        intent: "auto",
        request_id: &submission.client_event_id,
    })
    .map_err(|_| invalid_response())
}

fn managed_submission_digest(submission: &SubmissionIntent) -> Result<String, AppError> {
    let request = managed_submission_request(submission)?;
    let bytes = serde_json::to_vec(&request).map_err(|_| invalid_response())?;
    Ok(sha256_hex(&bytes))
}

fn same_submission_identity(left: &SubmissionIntent, right: &SubmissionIntent) -> bool {
    left.session_id == right.session_id
        && left.client_event_id == right.client_event_id
        && left.request_sha256 == right.request_sha256
        && left.payload_sha256 == right.payload_sha256
}

fn same_submission_payload(
    left: &SubmissionIntent,
    right: &SubmissionIntent,
) -> Result<bool, AppError> {
    let left = left.payload()?;
    let right = right.payload()?;
    Ok(left.text == right.text
        && left.answer == right.answer
        && left.question_message_id == right.question_message_id
        && left.model_selection == right.model_selection)
}

fn validate_managed_submit_input(mut input: SubmitTurnInput) -> Result<SubmissionIntent, AppError> {
    require_uuid(&input.session_id, "session id")?;
    input.text = input.text.trim().to_string();
    if input.text.is_empty() || input.text.encode_utf16().count() > MAX_MANAGED_TEXT_UNITS {
        return Err(invalid_request(
            "Managed messages must contain between 1 and 8,000 text units.",
        ));
    }
    let client_created_at = input.client_created_at.unwrap_or_else(now);
    if chrono::DateTime::parse_from_rfc3339(&client_created_at).is_err() {
        return Err(invalid_request("Client timestamp is invalid."));
    }
    input.answer = input.answer.map(|answer| answer.trim().to_string());
    match (&input.answer, &input.question_message_id) {
        (None, None) => {
            let selection = input.model_selection.as_ref().ok_or_else(|| {
                invalid_request("Choose a current organization model policy before sending.")
            })?;
            validate_model_selection(selection)?;
        }
        (Some(answer), Some(question_message_id)) => {
            if input.model_selection.is_some() {
                return Err(invalid_request(
                    "A parked interaction cannot change its frozen model selection.",
                ));
            }
            if answer.is_empty()
                || answer.encode_utf16().count() > MAX_MANAGED_TEXT_UNITS
                || answer != &input.text
            {
                return Err(invalid_request(
                    "A typed interaction answer must exactly match the submitted text.",
                ));
            }
            require_uuid(question_message_id, "question message id")?;
        }
        _ => {
            return Err(invalid_request(
                "A typed interaction requires both an answer and its question message id.",
            ))
        }
    }
    let payload = SubmissionPayload {
        version: SUBMISSION_PAYLOAD_VERSION.to_string(),
        text: input.text,
        answer: input.answer,
        question_message_id: input.question_message_id,
        model_selection: input.model_selection,
        client_created_at,
    };
    let payload_sha256 = protected_payload_digest(&payload)?;
    let mut submission = SubmissionIntent {
        session_id: input.session_id,
        client_event_id: uuid::Uuid::new_v4().to_string(),
        stage: "pending".to_string(),
        request_sha256: String::new(),
        payload_sha256,
        attempt_count: 0,
        updated_at: now(),
        payload: Some(payload),
    };
    submission.request_sha256 = managed_submission_digest(&submission)?;
    Ok(submission)
}

fn insert_or_reuse_managed_submission(
    outbox: &mut ConversationOutbox,
    candidate: SubmissionIntent,
) -> Result<SubmissionIntent, AppError> {
    if let Some(existing) = outbox
        .managed_submissions
        .iter()
        .find(|submission| submission.session_id == candidate.session_id)
    {
        if same_submission_payload(existing, &candidate)? {
            return Ok(existing.clone());
        }
        return Err(conflict(
            "A previous managed message for this conversation is still waiting to be recovered.",
        ));
    }
    if outbox.managed_submissions.len() >= MAX_PENDING_SUBMISSIONS {
        return Err(conflict(
            "Too many managed messages are waiting for connection recovery.",
        ));
    }
    outbox.managed_submissions.push(candidate.clone());
    Ok(candidate)
}

fn insert_or_reuse_submission(
    outbox: &mut ConversationOutbox,
    candidate: SubmissionIntent,
) -> Result<SubmissionIntent, AppError> {
    if let Some(existing) = outbox
        .submissions
        .iter()
        .find(|submission| submission.session_id == candidate.session_id)
    {
        if same_submission_payload(existing, &candidate)? {
            return Ok(existing.clone());
        }
        return Err(conflict(
            "A previous message for this conversation is still waiting to be recovered.",
        ));
    }
    if outbox.submissions.len() >= MAX_PENDING_SUBMISSIONS {
        return Err(conflict(
            "Too many messages are waiting for connection recovery.",
        ));
    }
    outbox.submissions.push(candidate.clone());
    Ok(candidate)
}

fn validate_prepare_input(mut input: PrepareTurnInput) -> Result<PrepareTurnInput, AppError> {
    require_uuid(&input.session_id, "session id")?;
    require_uuid(&input.client_event_id, "client event id")?;
    input.text = input.text.trim().to_string();
    if input.text.is_empty() || input.text.len() > MAX_TEXT_BYTES {
        return Err(invalid_request(
            "Message must contain between 1 and 16,000 bytes.",
        ));
    }
    if input
        .client_created_at
        .as_ref()
        .is_some_and(|value| chrono::DateTime::parse_from_rfc3339(value).is_err())
    {
        return Err(invalid_request("Client timestamp is invalid."));
    }
    Ok(input)
}

fn validate_managed_turn(
    turn: &ManagedConversationTurn,
    submission: &SubmissionIntent,
) -> Result<(), AppError> {
    let payload = submission.payload()?;
    if turn.request_id != submission.client_event_id || !turn.pending {
        return Err(invalid_response());
    }
    require_uuid(&turn.run_id, "run id").map_err(|_| invalid_response())?;
    require_uuid(&turn.context_snapshot_id, "context snapshot id")
        .map_err(|_| invalid_response())?;
    if let Some(question_message_id) = &payload.question_message_id {
        if turn.messages.len() != 1
            || turn.messages[0].role != "user"
            || turn.messages[0].content.as_deref() != payload.answer.as_deref()
            || turn.messages[0].parent_message_id.as_deref() != Some(question_message_id.as_str())
        {
            return Err(invalid_response());
        }
    } else if turn.messages.len() != 2
        || turn.messages[0].role != "user"
        || turn.messages[1].role != "assistant"
        || turn.messages[0].content.as_deref() != Some(payload.text.as_str())
    {
        return Err(invalid_response());
    }
    for message in &turn.messages {
        require_uuid(&message.id, "message id").map_err(|_| invalid_response())?;
        if message.session_id != submission.session_id
            || chrono::DateTime::parse_from_rfc3339(&message.created_at).is_err()
            || message
                .parent_message_id
                .as_deref()
                .is_some_and(|value| uuid::Uuid::parse_str(value).is_err())
            || message
                .turn
                .as_ref()
                .is_some_and(|turn| !valid_copilot_turn(turn))
        {
            return Err(invalid_response());
        }
    }
    Ok(())
}

fn valid_copilot_turn(turn: &CopilotTurn) -> bool {
    matches!(
        turn.kind.as_str(),
        "message"
            | "question"
            | "method"
            | "voice"
            | "typer"
            | "draft-edit"
            | "variants"
            | "result"
    ) && turn.options.as_ref().map_or(true, |options| {
        options.len() <= 100 && options.iter().all(|option| !option.is_empty())
    })
}

fn validate_turn(
    turn: &DesktopLocalTurn,
    expected_session_id: &str,
    expected_device_id: &str,
) -> Result<(), AppError> {
    for (value, label) in [
        (&turn.id, "turn id"),
        (&turn.session_id, "session id"),
        (&turn.device_id, "device id"),
        (&turn.client_event_id, "client event id"),
        (&turn.context_snapshot_id, "context snapshot id"),
        (&turn.user_message_id, "user message id"),
    ] {
        require_uuid(value, label)?;
    }
    if let Some(value) = &turn.assistant_message_id {
        require_uuid(value, "assistant message id")?;
    }
    if let Some(value) = &turn.execution_attempt_id {
        require_uuid(value, "execution attempt id")?;
    }
    if turn.session_id != expected_session_id
        || turn.device_id != expected_device_id
        || turn.contract_version != LOCAL_TURN_CONTRACT
        || !matches!(
            turn.status.as_str(),
            "prepared" | "running" | "completed" | "failed"
        )
        || turn.execution_profile.contract_version != LOCAL_TURN_CONTRACT
        || turn.execution_profile.profile != LOCAL_EXECUTION_PROFILE
        || turn.execution_profile.task_key != "brain.synthesize"
        || turn.execution_profile.runtime.engine != "hermes"
        || turn.execution_profile.runtime.session_mode != "fresh-contained-session"
        || turn.execution_profile.runtime.tool_policy != "none"
        || !turn.execution_profile.runtime.enabled_toolsets.is_empty()
        || turn.execution_profile.route.provider_id.trim().is_empty()
        || turn.execution_profile.route.model_id.trim().is_empty()
        || turn.execution_profile.route.max_output_tokens == 0
        || !valid_sha256_prefixed(&turn.execution_profile.route.route_profile_sha256)
        || !valid_sha256_hex(&turn.packet_sha256)
        || !valid_sha256_prefixed(&turn.execution_profile.context.context_policy_sha256)
        || turn.execution_profile.context.packet_sha256 != turn.packet_sha256
        || turn.execution_profile.context.snapshot_id != turn.context_snapshot_id
        || !valid_sha256_prefixed(&turn.execution_profile_sha256)
        || !valid_sha256_hex(&turn.compiled_messages_sha256)
        || turn.compiled_messages.len() < 2
        || turn
            .compiled_messages
            .last()
            .map_or(true, |message| message.role != "user")
        || turn.compiled_messages.iter().any(|message| {
            !matches!(message.role.as_str(), "system" | "user" | "assistant")
                || message.content.is_empty()
        })
    {
        return Err(invalid_response());
    }
    Ok(())
}

fn validate_output(
    turn: &DesktopLocalTurn,
    binding: Option<&RuntimeBindingInput>,
    output: &DesktopLocalOutput,
) -> Result<(), AppError> {
    if output.text.trim().is_empty()
        || output.text.len() > MAX_TEXT_BYTES
        || output.provider_id != turn.execution_profile.route.provider_id
        || output.model_id != turn.execution_profile.route.model_id
        || output.runtime.runtime != "hermes"
        || output.runtime.runtime_version.trim().is_empty()
        || output.runtime.runtime_session_id.trim().is_empty()
        || output.runtime.runtime_turn_id.trim().is_empty()
        || !output.runtime.enabled_toolsets.is_empty()
        || output.runtime.tool_call_count != 0
        || binding.is_some_and(|binding| {
            binding.runtime_session_id != output.runtime.runtime_session_id
                || binding.runtime_turn_id != output.runtime.runtime_turn_id
        })
    {
        return Err(conflict(
            "Hermes output does not match the frozen local execution profile.",
        ));
    }
    Ok(())
}

fn validate_sync_device(device: &SyncDevice, expected_device_id: &str) -> Result<(), AppError> {
    require_uuid(&device.device_id, "sync device id")?;
    if device.device_id != expected_device_id
        || device.client_kind != "desktop"
        || device
            .display_name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty() || name.chars().count() > 100)
        || parse_sync_cursor(&device.last_ack_cursor)?
            > parse_sync_cursor(&device.last_delivered_cursor)?
        || !valid_timestamp(&device.registered_at)
        || !valid_timestamp(&device.last_seen_at)
    {
        return Err(invalid_response());
    }
    Ok(())
}

fn validate_sync_page(
    page: &PullSyncEvents,
    previous_cursor: &str,
    known_authority_digest: Option<&str>,
) -> Result<(), AppError> {
    if page.events.len() > SYNC_PAGE_LIMIT || !valid_sha256_prefixed(&page.authority_digest) {
        return Err(invalid_response());
    }
    let previous_sequence = parse_sync_cursor(previous_cursor)?;
    let next_sequence = parse_sync_cursor(&page.next_cursor)?;
    if next_sequence < previous_sequence || (page.has_more && next_sequence == previous_sequence) {
        return Err(AppError::new(
            "company_os_conversation_sync_invalid_cursor",
            "Company OS returned a nonadvancing conversation sync cursor.",
        ));
    }
    match known_authority_digest {
        Some(known) if known == page.authority_digest && page.canonical_refresh_required => {
            return Err(invalid_response())
        }
        Some(known) if known != page.authority_digest && !page.canonical_refresh_required => {
            return Err(invalid_response())
        }
        None if page.canonical_refresh_required => return Err(invalid_response()),
        _ => {}
    }

    let mut event_sequence = previous_sequence;
    for event in &page.events {
        let fields = sync_event_fields(event);
        let sequence = parse_sync_cursor(fields.cursor)?;
        if sequence <= event_sequence || sequence > next_sequence {
            return Err(invalid_response());
        }
        event_sequence = sequence;
        require_uuid(fields.id, "sync event id")?;
        require_uuid(fields.session_id, "sync session id")?;
        require_uuid(fields.entity_id, "sync entity id")?;
        require_uuid(fields.idempotency_key, "sync idempotency key")?;
        if fields.entity_revision == 0
            || !matches!(
                fields.actor_kind,
                "user_input"
                    | "server_agent"
                    | "client_user"
                    | "client_local_agent"
                    | "legacy_unknown"
            )
            || fields
                .source_device_id
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_err())
            || fields
                .input_sha256
                .is_some_and(|digest| !valid_sha256_hex(digest))
            || !valid_timestamp(fields.occurred_at)
            || !valid_timestamp(fields.recorded_at)
            || !valid_sync_event_payload(event)
        {
            return Err(invalid_response());
        }
    }
    Ok(())
}

struct SyncEventFields<'a> {
    cursor: &'a str,
    id: &'a str,
    session_id: &'a str,
    entity_id: &'a str,
    entity_revision: u64,
    actor_kind: &'a str,
    source_device_id: Option<&'a str>,
    idempotency_key: &'a str,
    input_sha256: Option<&'a str>,
    occurred_at: &'a str,
    recorded_at: &'a str,
}

fn sync_event_fields(event: &ConversationSyncEvent) -> SyncEventFields<'_> {
    macro_rules! fields {
        ($cursor:expr, $id:expr, $session_id:expr, $entity_id:expr, $entity_revision:expr,
         $actor_kind:expr, $source_device_id:expr, $idempotency_key:expr, $input_sha256:expr,
         $occurred_at:expr, $recorded_at:expr) => {
            SyncEventFields {
                cursor: $cursor,
                id: $id,
                session_id: $session_id,
                entity_id: $entity_id,
                entity_revision: *$entity_revision,
                actor_kind: $actor_kind,
                source_device_id: $source_device_id.as_deref(),
                idempotency_key: $idempotency_key,
                input_sha256: $input_sha256.as_deref(),
                occurred_at: $occurred_at,
                recorded_at: $recorded_at,
            }
        };
    }
    match event {
        ConversationSyncEvent::MessageAppended {
            cursor, id, session_id, entity_id, entity_revision, actor_kind,
            source_device_id, idempotency_key, input_sha256, occurred_at, recorded_at, ..
        }
        | ConversationSyncEvent::MessageRevised {
            cursor, id, session_id, entity_id, entity_revision, actor_kind,
            source_device_id, idempotency_key, input_sha256, occurred_at, recorded_at, ..
        }
        | ConversationSyncEvent::MessageTombstoned {
            cursor, id, session_id, entity_id, entity_revision, actor_kind,
            source_device_id, idempotency_key, input_sha256, occurred_at, recorded_at, ..
        }
        | ConversationSyncEvent::MessageAttachmentAttached {
            cursor, id, session_id, entity_id, entity_revision, actor_kind,
            source_device_id, idempotency_key, input_sha256, occurred_at, recorded_at, ..
        }
        | ConversationSyncEvent::SessionTitleRevised {
            cursor, id, session_id, entity_id, entity_revision, actor_kind,
            source_device_id, idempotency_key, input_sha256, occurred_at, recorded_at, ..
        } => fields!(
            cursor, id, session_id, entity_id, entity_revision, actor_kind, source_device_id,
            idempotency_key, input_sha256, occurred_at, recorded_at
        ),
    }
}

fn valid_sync_event_payload(event: &ConversationSyncEvent) -> bool {
    match event {
        ConversationSyncEvent::MessageAppended {
            entity_type,
            entity_id,
            entity_revision,
            session_id,
            message,
            ..
        }
        | ConversationSyncEvent::MessageRevised {
            entity_type,
            entity_id,
            entity_revision,
            session_id,
            message,
            ..
        }
        | ConversationSyncEvent::MessageTombstoned {
            entity_type,
            entity_id,
            entity_revision,
            session_id,
            message,
            ..
        } => {
            entity_type == "message"
                && message.id.as_str() == entity_id.as_str()
                && message.session_id.as_str() == session_id.as_str()
                && message.revision == *entity_revision
                && valid_synced_message(message)
        }
        ConversationSyncEvent::MessageAttachmentAttached {
            entity_type,
            entity_id,
            entity_revision,
            attachment,
            ..
        } => {
            let (id, revision) = match attachment {
                SyncAttachment::Available { id, message_revision, .. }
                | SyncAttachment::Unavailable { id, message_revision, .. } => {
                    (id, message_revision)
                }
            };
            entity_type == "attachment" && id == entity_id && revision == entity_revision
                && valid_sync_attachment(attachment)
        }
        ConversationSyncEvent::SessionTitleRevised {
            entity_type,
            entity_id,
            entity_revision,
            session_id,
            session,
            ..
        } => {
            entity_type == "session"
                && session.id.as_str() == entity_id.as_str()
                && session.id.as_str() == session_id.as_str()
                && session.title_revision == *entity_revision
                && uuid::Uuid::parse_str(&session.id).is_ok()
                && session
                    .title
                    .as_deref()
                    .map_or(true, |title| !title.trim().is_empty() && title.chars().count() <= 200)
                && valid_timestamp(&session.updated_at)
        }
    }
}

fn valid_synced_message(message: &SyncedMessage) -> bool {
    uuid::Uuid::parse_str(&message.id).is_ok()
        && uuid::Uuid::parse_str(&message.session_id).is_ok()
        && matches!(message.role.as_str(), "user" | "assistant" | "system" | "tool")
        && matches!(message.status.as_str(), "active" | "deleted")
        && matches!(
            message.producer_kind.as_str(),
            "user_input" | "server_agent" | "client_user" | "client_local_agent" | "legacy_unknown"
        )
        && message.revision > 0
        && message
            .parent_message_id
            .as_deref()
            .map_or(true, |id| uuid::Uuid::parse_str(id).is_ok())
        && message
            .agent_run_id
            .as_deref()
            .map_or(true, |id| uuid::Uuid::parse_str(id).is_ok())
        && message
            .context_snapshot_id
            .as_deref()
            .map_or(true, |id| uuid::Uuid::parse_str(id).is_ok())
        && message
            .source_device_id
            .as_deref()
            .map_or(true, |id| uuid::Uuid::parse_str(id).is_ok())
        && message
            .source_event_id
            .as_deref()
            .map_or(true, |id| uuid::Uuid::parse_str(id).is_ok())
        && message
            .tombstone_reason
            .as_deref()
            .map_or(true, |reason| !reason.trim().is_empty() && reason.chars().count() <= 200)
        && message.citations.len() <= 50
        && message.citations.iter().all(|citation| {
            citation.id.starts_with("cite_")
                && citation.id.len() == 21
                && citation.id[5..].bytes().all(|byte| byte.is_ascii_hexdigit())
                && !citation.source_kind.trim().is_empty()
                && citation.source_kind.chars().count() <= 100
                && !citation.label.trim().is_empty()
                && citation.label.chars().count() <= 240
        })
        && valid_timestamp(&message.created_at)
        && message.turn.as_ref().map_or(true, valid_sync_turn)
}

fn valid_sync_turn(turn: &SyncCopilotTurn) -> bool {
    matches!(
        turn.kind.as_str(),
        "message" | "question" | "method" | "voice" | "typer" | "draft-edit" | "variants" | "result"
    )
}

fn valid_model_key(value: &str) -> bool {
    matches!(value, GEMMA_MODEL_KEY | KIMI_MODEL_KEY)
}

fn valid_bounded_text(value: &str, max_chars: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= max_chars
}

fn validate_model_selection(selection: &ConversationModelSelection) -> Result<(), AppError> {
    let valid = match selection {
        ConversationModelSelection::Automatic {
            expected_policy_lock_version,
        } => (1..=MAX_SAFE_INTEGER).contains(expected_policy_lock_version),
        ConversationModelSelection::Specific {
            model_key,
            expected_policy_lock_version,
        } => {
            (1..=MAX_SAFE_INTEGER).contains(expected_policy_lock_version)
                && valid_model_key(model_key)
        }
    };
    if valid {
        Ok(())
    } else {
        Err(invalid_request(
            "The selected organization model policy is invalid.",
        ))
    }
}

fn validate_model_choices(
    report: &CopilotModelChoices,
    expected_session_id: &str,
) -> Result<(), AppError> {
    let automatic = report
        .choices
        .iter()
        .filter(|choice| choice.kind == "automatic")
        .collect::<Vec<_>>();
    let specific = report
        .choices
        .iter()
        .filter(|choice| choice.kind == "specific")
        .collect::<Vec<_>>();
    let specific_keys = specific
        .iter()
        .map(|choice| choice.model_key.as_str())
        .collect::<Vec<_>>();
    let unique_specific = specific_keys.iter().copied().collect::<HashSet<_>>();
    let valid_choice_text = report.choices.iter().all(|choice| {
        matches!(choice.kind.as_str(), "automatic" | "specific")
            && valid_model_key(&choice.model_key)
            && valid_bounded_text(&choice.label, 100)
            && valid_bounded_text(&choice.explanation, 300)
            && valid_bounded_text(&choice.impact.speed, 200)
            && valid_bounded_text(&choice.impact.privacy, 300)
            && valid_bounded_text(&choice.impact.cost, 200)
    });
    let valid = report.schema_version == MODEL_CHOICES_SCHEMA_VERSION
        && report.session_id == expected_session_id
        && uuid::Uuid::parse_str(&report.session_id).is_ok()
        && uuid::Uuid::parse_str(&report.policy_id).is_ok()
        && (1..=MAX_SAFE_INTEGER).contains(&report.policy_version)
        && (1..=MAX_SAFE_INTEGER).contains(&report.policy_lock_version)
        && valid_sha256_hex(&report.policy_digest)
        && valid_model_key(&report.default_model_key)
        && report.selectable_model_keys.len() <= 2
        && report.selectable_model_keys.iter().all(|key| valid_model_key(key))
        && valid_bounded_text(&report.explanation, 300)
        && (1..=3).contains(&report.choices.len())
        && valid_choice_text
        && automatic.len() == 1
        && automatic[0].model_key == report.default_model_key
        && unique_specific.len() == specific_keys.len()
        && report
            .selectable_model_keys
            .iter()
            .map(String::as_str)
            .eq(specific_keys.iter().copied())
        && if report.override_allowed {
            !specific.is_empty() && specific_keys.contains(&report.default_model_key.as_str())
        } else {
            specific.is_empty() && report.selectable_model_keys.is_empty()
        };
    if valid {
        Ok(())
    } else {
        Err(invalid_response())
    }
}

fn validate_model_selection_history(
    history: &CopilotModelSelectionHistory,
    expected_session_id: &str,
) -> Result<(), AppError> {
    let mut selection_ids = HashSet::new();
    let mut message_ids = HashSet::new();
    let valid = history.schema_version == MODEL_SELECTION_HISTORY_SCHEMA_VERSION
        && history.session_id == expected_session_id
        && uuid::Uuid::parse_str(&history.session_id).is_ok()
        && history.selections.iter().all(|selection| {
            selection_ids.insert(selection.selection_id.as_str())
                && message_ids.insert(selection.user_message_id.as_str())
                && uuid::Uuid::parse_str(&selection.selection_id).is_ok()
                && valid_sha256_hex(&selection.selection_digest)
                && uuid::Uuid::parse_str(&selection.user_message_id).is_ok()
                && uuid::Uuid::parse_str(&selection.run_id).is_ok()
                && matches!(selection.request_kind.as_str(), "automatic" | "specific")
                && matches!(
                    selection.decision_source.as_str(),
                    "organization_default" | "user_override"
                )
                && (selection.request_kind == "automatic")
                    == (selection.decision_source == "organization_default")
                && (1..=MAX_SAFE_INTEGER).contains(&selection.policy_version)
                && (1..=MAX_SAFE_INTEGER).contains(&selection.policy_lock_version)
                && valid_model_key(&selection.model_key)
                && valid_timestamp(&selection.created_at)
        });
    if valid {
        Ok(())
    } else {
        Err(invalid_response())
    }
}

fn valid_sync_attachment(attachment: &SyncAttachment) -> bool {
    let (id, message_id, revision, artifact_id, position, attached_at) = match attachment {
        SyncAttachment::Available {
            id, message_id, message_revision, artifact_object_id, position, attached_at,
            display_name, media_type, byte_size, content_sha256, derivatives,
        } => {
            if display_name.is_empty()
                || display_name.chars().count() > 240
                || media_type.len() < 3
                || media_type.len() > 255
                || *byte_size == 0
                || !valid_sha256_hex(content_sha256)
                || derivatives.len() > 10
                || derivatives.iter().any(|item| {
                    uuid::Uuid::parse_str(&item.id).is_err()
                        || item.kind != "text_extraction"
                        || item.media_type != "text/plain"
                        || item.byte_size == 0
                        || item.byte_size > 262_144
                        || !valid_sha256_hex(&item.content_sha256)
                        || item.extractor_key.is_empty()
                        || item.extractor_key.len() > 100
                        || item.extractor_version.is_empty()
                        || item.extractor_version.len() > 100
                        || !valid_sha256_hex(&item.extractor_digest)
                })
            {
                return false;
            }
            (id, message_id, message_revision, artifact_object_id, position, attached_at)
        }
        SyncAttachment::Unavailable {
            id, message_id, message_revision, artifact_object_id, position, attached_at,
        } => (id, message_id, message_revision, artifact_object_id, position, attached_at),
    };
    uuid::Uuid::parse_str(id).is_ok()
        && uuid::Uuid::parse_str(message_id).is_ok()
        && *revision > 0
        && uuid::Uuid::parse_str(artifact_id).is_ok()
        && *position <= 19
        && valid_timestamp(attached_at)
}

fn parse_sync_cursor(cursor: &str) -> Result<u64, AppError> {
    let encoded = cursor.strip_prefix("c1_").ok_or_else(invalid_response)?;
    if encoded.len() < 2
        || encoded.len() > 96
        || !encoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(invalid_response());
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| invalid_response())?;
    let decoded = std::str::from_utf8(&decoded).map_err(|_| invalid_response())?;
    if decoded != "0"
        && (decoded.starts_with('0') || !decoded.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(invalid_response());
    }
    let sequence = decoded.parse::<u64>().map_err(|_| invalid_response())?;
    if sequence > i64::MAX as u64 || URL_SAFE_NO_PAD.encode(decoded.as_bytes()) != encoded {
        return Err(invalid_response());
    }
    Ok(sequence)
}

fn valid_timestamp(value: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

fn sync_state_path(app: &AppHandle) -> Result<PathBuf, AppError> {
    app.path()
        .app_data_dir()
        .map(|path| path.join("company-os").join("conversation-sync-v1.json"))
        .map_err(|error| AppError::new("company_os_sync_state_unavailable", error.to_string()))
}

async fn read_sync_state(path: &Path) -> Result<Option<ConversationSyncState>, AppError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(AppError::new(
                    "company_os_sync_state_unavailable",
                    error.to_string(),
                ))
            }
        };
        if bytes.len() > 1024 {
            return Err(invalid_sync_state());
        }
        let state: ConversationSyncState =
            serde_json::from_slice(&bytes).map_err(|_| invalid_sync_state())?;
        validate_sync_state(&state)?;
        Ok(Some(state))
    })
    .await
    .map_err(|_| invalid_sync_state())?
}

async fn write_sync_state(path: &Path, state: ConversationSyncState) -> Result<(), AppError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        validate_sync_state(&state)?;
        let parent = path.parent().ok_or_else(invalid_sync_state)?;
        fs::create_dir_all(parent).map_err(|error| {
            AppError::new("company_os_sync_state_unavailable", error.to_string())
        })?;
        set_private_directory(parent)?;
        let temporary = parent.join(format!(".conversation-sync-{}.tmp", uuid::Uuid::new_v4()));
        let bytes = serde_json::to_vec(&state).map_err(|_| invalid_sync_state())?;
        let result = (|| -> Result<(), std::io::Error> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            set_private_file(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &path)?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&temporary);
            return Err(AppError::new(
                "company_os_sync_state_unavailable",
                error.to_string(),
            ));
        }
        Ok(())
    })
    .await
    .map_err(|_| invalid_sync_state())?
}

fn validate_sync_state(state: &ConversationSyncState) -> Result<(), AppError> {
    if state.version != SYNC_STATE_VERSION
        || uuid::Uuid::parse_str(&state.device_id).is_err()
        || parse_sync_cursor(&state.through_cursor).is_err()
        || !valid_sha256_prefixed(&state.authority_digest)
    {
        return Err(invalid_sync_state());
    }
    Ok(())
}

fn invalid_sync_state() -> AppError {
    AppError::new(
        "company_os_sync_state_invalid",
        "Conversation sync state on this Mac is invalid. Reconnect Company OS.",
    )
}

async fn credential() -> Result<(String, company_os::ConnectionMetadata), AppError> {
    let token = company_os::access_token().await?;
    let metadata = company_os::load_connection_metadata()
        .await?
        .ok_or_else(|| {
            AppError::new(
                "company_os_conversation_reconnect_required",
                "Reconnect Company OS to enable synced conversations on this Mac.",
            )
        })?;
    if metadata.client_profile != CLIENT_PROFILE
        || metadata
            .scopes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            != ["ext.voice", "copilot.use"]
    {
        return Err(AppError::new(
            "company_os_conversation_reconnect_required",
            "Reconnect Company OS to enable synced conversations on this Mac.",
        ));
    }
    Ok((token, metadata))
}

async fn get_typed<T: DeserializeOwned>(path: &str) -> Result<T, AppError> {
    let envelope: ApiEnvelope<T> = send(Method::GET, path, None).await?;
    envelope_data(envelope)
}

async fn post_typed<T: DeserializeOwned>(path: &str, body: Value) -> Result<T, AppError> {
    let envelope: ApiEnvelope<T> = send(Method::POST, path, Some(body)).await?;
    envelope_data(envelope)
}

fn envelope_data<T>(envelope: ApiEnvelope<T>) -> Result<T, AppError> {
    if let Some(error) = envelope.error {
        return Err(api_error(StatusCode::INTERNAL_SERVER_ERROR, error));
    }
    envelope.data.ok_or_else(invalid_response)
}

async fn send<T: DeserializeOwned>(
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<T, AppError> {
    if !path.starts_with("/api/copilot/") {
        return Err(invalid_request("Unsupported Company OS API path."));
    }
    let (token, _) = credential().await?;
    let base_url = company_os::api_url();
    if base_url.is_empty() {
        return Err(AppError::new(
            "company_os_not_configured",
            "Company OS is not configured for this build.",
        ));
    }
    let mut request = company_os::http_client()
        .request(method, format!("{base_url}{path}"))
        .bearer_auth(&token)
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| AppError::new("company_os_unavailable", error.to_string()))?;
    let status = response.status();
    let parsed = response
        .json::<Value>()
        .await
        .map_err(|_| invalid_response())?;
    if status == StatusCode::UNAUTHORIZED {
        let _ = company_os::delete_credential().await;
        return Err(AppError::new(
            "company_os_unauthorized",
            "Company OS connection expired. Reconnect this Mac.",
        ));
    }
    if !status.is_success() {
        let error = parsed
            .get("error")
            .cloned()
            .and_then(|value| serde_json::from_value::<ApiError>(value).ok())
            .unwrap_or(ApiError {
                code: "unknown".to_string(),
                message: format!("Company OS request failed with status {}.", status.as_u16()),
            });
        return Err(api_error(status, error));
    }
    serde_json::from_value(parsed).map_err(|_| invalid_response())
}

fn api_error(status: StatusCode, error: ApiError) -> AppError {
    let code = match status {
        StatusCode::BAD_REQUEST => "bad_request",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::CONFLICT => "conflict",
        StatusCode::UNPROCESSABLE_ENTITY => "unprocessable",
        StatusCode::TOO_MANY_REQUESTS => "rate_limited",
        StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        _ => error.code.as_str(),
    };
    AppError::new(format!("company_os_{code}"), error.message)
}

fn validate_turn_identity(input: &TurnIdentityInput) -> Result<(), AppError> {
    require_uuid(&input.session_id, "session id")?;
    require_uuid(&input.turn_id, "turn id")
}

fn require_uuid(value: &str, label: &str) -> Result<(), AppError> {
    uuid::Uuid::parse_str(value)
        .map(|_| ())
        .map_err(|_| invalid_request(&format!("Invalid {label}.")))
}

fn require_positive_revision(value: u64) -> Result<(), AppError> {
    if value == 0 || value > i32::MAX as u64 {
        Err(invalid_request("Invalid conversation revision."))
    } else {
        Ok(())
    }
}

fn validate_lifecycle_mutation_response(
    response: &ApplyConversationLifecycleResponse,
    expected_event_type: &str,
    expected_session_id: &str,
    expected_entity_id: &str,
    expected_revision: u64,
    expected_device_id: &str,
    expected_client_event_id: &str,
) -> Result<(), AppError> {
    let fields = sync_event_fields(&response.event);
    let event_type = match &response.event {
        ConversationSyncEvent::SessionTitleRevised { .. } => "session.title_revised",
        ConversationSyncEvent::MessageRevised { .. } => "message.revised",
        ConversationSyncEvent::MessageTombstoned { .. } => "message.tombstoned",
        _ => return Err(invalid_response()),
    };
    if event_type != expected_event_type
        || fields.session_id != expected_session_id
        || fields.entity_id != expected_entity_id
        || fields.entity_revision != expected_revision + 1
        || fields.actor_kind != "client_user"
        || fields.source_device_id != Some(expected_device_id)
        || fields.idempotency_key != expected_client_event_id
        || fields
            .input_sha256
            .map_or(true, |digest| !valid_sha256_hex(digest))
        || parse_sync_cursor(fields.cursor).is_err()
        || !valid_timestamp(fields.occurred_at)
        || !valid_timestamp(fields.recorded_at)
        || !valid_sync_event_payload(&response.event)
    {
        return Err(invalid_response());
    }
    require_uuid(fields.id, "sync event id")
}

fn require_nonempty(value: &str, label: &str) -> Result<(), AppError> {
    if value.trim().is_empty() || value.len() > 500 {
        Err(invalid_request(&format!("Invalid {label}.")))
    } else {
        Ok(())
    }
}

fn valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_sha256_prefixed(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(valid_sha256_hex)
}

fn outbox_path(app: &AppHandle) -> Result<PathBuf, AppError> {
    app.path()
        .app_data_dir()
        .map(|path| path.join("company-os").join("conversation-outbox-v1.json"))
        .map_err(|error| AppError::new("company_os_outbox_unavailable", error.to_string()))
}

async fn read_outbox(
    path: &Path,
    state: &ConversationOutboxState,
) -> Result<ConversationOutbox, AppError> {
    let path = path.to_path_buf();
    let protected_payloads = Arc::clone(&state.protected_payloads);
    tokio::task::spawn_blocking(move || read_outbox_blocking(&path, protected_payloads.as_ref()))
        .await
        .map_err(|_| outbox_protection_unavailable())?
}

async fn write_outbox(
    path: &Path,
    outbox: &mut ConversationOutbox,
    state: &ConversationOutboxState,
) -> Result<(), AppError> {
    let path = path.to_path_buf();
    let protected_payloads = Arc::clone(&state.protected_payloads);
    let mut owned = outbox.clone();
    let (result, written) = tokio::task::spawn_blocking(move || {
        let result = write_outbox_blocking(&path, &mut owned, protected_payloads.as_ref());
        (result, owned)
    })
    .await
    .map_err(|_| outbox_protection_unavailable())?;
    *outbox = written;
    result
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacySubmissionIntent {
    session_id: String,
    client_event_id: String,
    text: String,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    question_message_id: Option<String>,
    client_created_at: String,
    updated_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyOutboxEntry {
    session_id: String,
    turn_id: String,
    client_event_id: String,
    stage: String,
    turn: DesktopLocalTurn,
    runtime_binding: Option<RuntimeBindingInput>,
    pending_completion: Option<ServerCompleteRequest>,
    updated_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyConversationOutbox {
    version: String,
    #[serde(default)]
    managed_submissions: Vec<Value>,
    #[serde(default)]
    submissions: Vec<Value>,
    #[serde(default)]
    entries: Vec<Value>,
}

fn read_outbox_blocking(
    path: &Path,
    protected_payloads: &dyn ProtectedPayloadStore,
) -> Result<ConversationOutbox, AppError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ConversationOutbox::default())
        }
        Err(error) => {
            return Err(AppError::new(
                "company_os_outbox_unavailable",
                error.to_string(),
            ))
        }
    };
    if bytes.len() > MAX_LEGACY_OUTBOX_FILE_BYTES {
        return Err(invalid_outbox());
    }
    let version = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| value.get("version")?.as_str().map(str::to_string))
        .ok_or_else(invalid_outbox)?;
    if version == LEGACY_OUTBOX_VERSION {
        let legacy = serde_json::from_slice::<LegacyConversationOutbox>(&bytes)
            .map_err(|_| invalid_outbox())?;
        let mut migrated = migrate_legacy_outbox(legacy)?;
        write_outbox_blocking(path, &mut migrated, protected_payloads)?;
        return Ok(migrated);
    }
    if version != OUTBOX_VERSION || bytes.len() > MAX_OUTBOX_FILE_BYTES {
        return Err(invalid_outbox());
    }
    let mut outbox =
        serde_json::from_slice::<ConversationOutbox>(&bytes).map_err(|_| invalid_outbox())?;
    validate_outbox_metadata(&outbox)?;
    if !outbox.retired_payloads.is_empty() {
        retire_protected_payloads(&outbox.retired_payloads, protected_payloads)?;
        outbox.retired_payloads.clear();
        write_outbox_journal(path, &outbox)?;
    }
    hydrate_outbox(&mut outbox, protected_payloads)?;
    validate_outbox_payload(&outbox)?;
    Ok(outbox)
}

fn write_outbox_blocking(
    path: &Path,
    outbox: &mut ConversationOutbox,
    protected_payloads: &dyn ProtectedPayloadStore,
) -> Result<(), AppError> {
    outbox.version = OUTBOX_VERSION.to_string();
    outbox
        .entries
        .retain(|entry| !matches!(entry.stage.as_str(), "completed" | "failed"));
    validate_outbox_payload(outbox)?;

    let previous = read_existing_outbox_metadata(path)?;
    let previous_refs = active_payload_refs(&previous)?;
    let current_refs = active_payload_refs(outbox)?;
    let mut stored_refs = Vec::new();
    if let Err(error) =
        store_active_payloads(outbox, &previous_refs, protected_payloads, &mut stored_refs)
    {
        let _ = retire_protected_payloads(&stored_refs, protected_payloads);
        return Err(error);
    }

    let mut retired = previous
        .retired_payloads
        .into_iter()
        .collect::<BTreeSet<_>>();
    retired.extend(previous_refs.difference(&current_refs).cloned());
    for active in &current_refs {
        retired.remove(active);
    }
    outbox.retired_payloads = retired.into_iter().collect();

    if let Err(error) = write_outbox_journal(path, outbox) {
        let _ = retire_protected_payloads(&stored_refs, protected_payloads);
        return Err(error);
    }
    if !outbox.retired_payloads.is_empty() {
        retire_protected_payloads(&outbox.retired_payloads, protected_payloads)?;
        outbox.retired_payloads.clear();
        write_outbox_journal(path, outbox)?;
    }
    Ok(())
}

fn read_existing_outbox_metadata(path: &Path) -> Result<ConversationOutbox, AppError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ConversationOutbox::default())
        }
        Err(error) => {
            return Err(AppError::new(
                "company_os_outbox_unavailable",
                error.to_string(),
            ))
        }
    };
    let version = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| value.get("version")?.as_str().map(str::to_string))
        .ok_or_else(invalid_outbox)?;
    if version == LEGACY_OUTBOX_VERSION {
        return Ok(ConversationOutbox::default());
    }
    if version != OUTBOX_VERSION {
        return Err(invalid_outbox());
    }
    let outbox =
        serde_json::from_slice::<ConversationOutbox>(&bytes).map_err(|_| invalid_outbox())?;
    validate_outbox_metadata(&outbox)?;
    Ok(outbox)
}

fn write_outbox_journal(path: &Path, outbox: &ConversationOutbox) -> Result<(), AppError> {
    let has_retry_state = !outbox.managed_submissions.is_empty()
        || !outbox.managed_quarantine.is_empty()
        || !outbox.submissions.is_empty()
        || !outbox.entries.is_empty()
        || !outbox.retired_payloads.is_empty();
    if !has_retry_state {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AppError::new(
                "company_os_outbox_unavailable",
                error.to_string(),
            )),
        };
    }
    let parent = path.parent().ok_or_else(|| {
        AppError::new(
            "company_os_outbox_unavailable",
            "Conversation data path is invalid.",
        )
    })?;
    fs::create_dir_all(parent)
        .map_err(|error| AppError::new("company_os_outbox_unavailable", error.to_string()))?;
    set_private_directory(parent)?;
    let temporary = parent.join(format!(".conversation-outbox-{}.tmp", uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec(outbox).map_err(|_| invalid_outbox())?;
    if bytes.len() > MAX_OUTBOX_FILE_BYTES {
        return Err(invalid_outbox());
    }
    let result = (|| -> Result<(), std::io::Error> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        set_private_file(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(AppError::new(
            "company_os_outbox_unavailable",
            error.to_string(),
        ));
    }
    Ok(())
}

fn store_active_payloads(
    outbox: &ConversationOutbox,
    previous_refs: &BTreeSet<ProtectedPayloadRef>,
    protected_payloads: &dyn ProtectedPayloadStore,
    stored_refs: &mut Vec<ProtectedPayloadRef>,
) -> Result<(), AppError> {
    for submission in &outbox.managed_submissions {
        store_submission_payload(
            submission,
            MANAGED_PAYLOAD_KIND,
            previous_refs,
            protected_payloads,
            stored_refs,
        )?;
    }
    for submission in &outbox.submissions {
        store_submission_payload(
            submission,
            LOCAL_SUBMISSION_PAYLOAD_KIND,
            previous_refs,
            protected_payloads,
            stored_refs,
        )?;
    }
    for entry in &outbox.entries {
        let reference = entry.protected_ref();
        if previous_refs.contains(&reference) {
            continue;
        }
        let Some(payload) = entry.payload.as_ref() else {
            continue;
        };
        let payload = protected_payload_json(payload)?;
        protected_payloads.store(&protected_payload_account(&reference)?, &payload)?;
        stored_refs.push(reference);
    }
    Ok(())
}

fn store_submission_payload(
    submission: &SubmissionIntent,
    kind: &str,
    previous_refs: &BTreeSet<ProtectedPayloadRef>,
    protected_payloads: &dyn ProtectedPayloadStore,
    stored_refs: &mut Vec<ProtectedPayloadRef>,
) -> Result<(), AppError> {
    let reference = submission.protected_ref(kind);
    if previous_refs.contains(&reference) {
        return Ok(());
    }
    let Some(payload) = submission.payload.as_ref() else {
        return Ok(());
    };
    let payload = protected_payload_json(payload)?;
    protected_payloads.store(&protected_payload_account(&reference)?, &payload)?;
    stored_refs.push(reference);
    Ok(())
}

fn hydrate_outbox(
    outbox: &mut ConversationOutbox,
    protected_payloads: &dyn ProtectedPayloadStore,
) -> Result<(), AppError> {
    for submission in &mut outbox.managed_submissions {
        hydrate_submission_payload(submission, MANAGED_PAYLOAD_KIND, protected_payloads)?;
    }
    for submission in &mut outbox.submissions {
        hydrate_submission_payload(
            submission,
            LOCAL_SUBMISSION_PAYLOAD_KIND,
            protected_payloads,
        )?;
    }
    for entry in &mut outbox.entries {
        let reference = entry.protected_ref();
        entry.payload =
            load_protected_payload::<OutboxEntryPayload>(&reference, protected_payloads)?;
    }
    Ok(())
}

fn hydrate_submission_payload(
    submission: &mut SubmissionIntent,
    kind: &str,
    protected_payloads: &dyn ProtectedPayloadStore,
) -> Result<(), AppError> {
    submission.payload = load_protected_payload::<SubmissionPayload>(
        &submission.protected_ref(kind),
        protected_payloads,
    )?;
    Ok(())
}

fn load_protected_payload<T: DeserializeOwned>(
    reference: &ProtectedPayloadRef,
    protected_payloads: &dyn ProtectedPayloadStore,
) -> Result<Option<T>, AppError> {
    let account = protected_payload_account(reference)?;
    let Some(payload) = protected_payloads.load(&account)? else {
        return Ok(None);
    };
    if payload.len() > MAX_PROTECTED_PAYLOAD_BYTES
        || sha256_hex(payload.as_bytes()) != reference.payload_sha256
    {
        return Ok(None);
    }
    Ok(serde_json::from_str(&payload).ok())
}

fn retire_protected_payloads(
    references: &[ProtectedPayloadRef],
    protected_payloads: &dyn ProtectedPayloadStore,
) -> Result<(), AppError> {
    for reference in references {
        protected_payloads.delete(&protected_payload_account(reference)?)?;
    }
    Ok(())
}

fn active_payload_refs(
    outbox: &ConversationOutbox,
) -> Result<BTreeSet<ProtectedPayloadRef>, AppError> {
    let mut references = BTreeSet::new();
    for submission in &outbox.managed_submissions {
        references.insert(submission.protected_ref(MANAGED_PAYLOAD_KIND));
    }
    for submission in &outbox.submissions {
        references.insert(submission.protected_ref(LOCAL_SUBMISSION_PAYLOAD_KIND));
    }
    for entry in &outbox.entries {
        references.insert(entry.protected_ref());
    }
    for reference in &references {
        validate_protected_payload_ref(reference)?;
    }
    Ok(references)
}

fn protected_payload_account(reference: &ProtectedPayloadRef) -> Result<String, AppError> {
    validate_protected_payload_ref(reference)?;
    Ok(format!(
        "v2:{}:{}:{}",
        reference.kind, reference.owner_id, reference.payload_sha256
    ))
}

fn validate_protected_payload_ref(reference: &ProtectedPayloadRef) -> Result<(), AppError> {
    if !matches!(
        reference.kind.as_str(),
        MANAGED_PAYLOAD_KIND | LOCAL_SUBMISSION_PAYLOAD_KIND | LOCAL_TURN_PAYLOAD_KIND
    ) || uuid::Uuid::parse_str(&reference.owner_id).is_err()
        || !valid_sha256_hex(&reference.payload_sha256)
    {
        return Err(invalid_outbox());
    }
    Ok(())
}

fn protected_payload_json<T: Serialize>(payload: &T) -> Result<Zeroizing<String>, AppError> {
    let payload = Zeroizing::new(serde_json::to_string(payload).map_err(|_| invalid_outbox())?);
    if payload.len() > MAX_PROTECTED_PAYLOAD_BYTES {
        return Err(invalid_outbox());
    }
    Ok(payload)
}

fn protected_payload_digest<T: Serialize>(payload: &T) -> Result<String, AppError> {
    Ok(sha256_hex(protected_payload_json(payload)?.as_bytes()))
}

fn migrate_legacy_outbox(legacy: LegacyConversationOutbox) -> Result<ConversationOutbox, AppError> {
    if legacy.version != LEGACY_OUTBOX_VERSION {
        return Err(invalid_outbox());
    }
    let mut outbox = ConversationOutbox::default();
    for value in legacy.managed_submissions {
        let Ok(legacy) = serde_json::from_value::<LegacySubmissionIntent>(value) else {
            continue;
        };
        let payload = legacy_submission_payload(&legacy);
        let payload_sha256 = protected_payload_digest(&payload)?;
        let mut submission = SubmissionIntent {
            session_id: legacy.session_id,
            client_event_id: legacy.client_event_id,
            stage: "pending".to_string(),
            request_sha256: String::new(),
            payload_sha256,
            attempt_count: 0,
            updated_at: legacy.updated_at,
            payload: Some(payload),
        };
        submission.request_sha256 = managed_submission_digest(&submission)?;
        outbox.managed_submissions.push(submission);
    }
    for value in legacy.submissions {
        let Ok(legacy) = serde_json::from_value::<LegacySubmissionIntent>(value) else {
            continue;
        };
        let payload = legacy_submission_payload(&legacy);
        let payload_sha256 = protected_payload_digest(&payload)?;
        outbox.submissions.push(SubmissionIntent {
            session_id: legacy.session_id,
            client_event_id: legacy.client_event_id,
            stage: "pending".to_string(),
            request_sha256: payload_sha256.clone(),
            payload_sha256,
            attempt_count: 0,
            updated_at: legacy.updated_at,
            payload: Some(payload),
        });
    }
    for value in legacy.entries {
        let Ok(legacy) = serde_json::from_value::<LegacyOutboxEntry>(value) else {
            continue;
        };
        if matches!(legacy.stage.as_str(), "completed" | "failed")
            || matches!(legacy.turn.status.as_str(), "completed" | "failed")
        {
            continue;
        }
        let payload = OutboxEntryPayload {
            version: TURN_PAYLOAD_VERSION.to_string(),
            turn: legacy.turn,
            runtime_binding: legacy.runtime_binding,
            pending_completion: legacy.pending_completion,
        };
        let payload_sha256 = protected_payload_digest(&payload)?;
        outbox.entries.push(OutboxEntry {
            session_id: legacy.session_id,
            turn_id: legacy.turn_id,
            client_event_id: legacy.client_event_id,
            stage: legacy.stage,
            payload_sha256,
            updated_at: legacy.updated_at,
            payload: Some(payload),
        });
    }
    validate_outbox_payload(&outbox)?;
    Ok(outbox)
}

fn legacy_submission_payload(legacy: &LegacySubmissionIntent) -> SubmissionPayload {
    SubmissionPayload {
        version: LEGACY_SUBMISSION_PAYLOAD_VERSION.to_string(),
        text: legacy.text.clone(),
        answer: legacy.answer.clone(),
        question_message_id: legacy.question_message_id.clone(),
        model_selection: None,
        client_created_at: legacy.client_created_at.clone(),
    }
}

fn validate_outbox_metadata(outbox: &ConversationOutbox) -> Result<(), AppError> {
    if outbox.version != OUTBOX_VERSION
        || outbox.managed_submissions.len() > MAX_PENDING_SUBMISSIONS
        || outbox.submissions.len() > MAX_PENDING_SUBMISSIONS
        || outbox.entries.len() > MAX_PENDING_SUBMISSIONS
        || outbox.managed_quarantine.len() > MAX_RETAINED_TERMINAL_ENTRIES
        || outbox.retired_payloads.len() > MAX_RETAINED_TERMINAL_ENTRIES * 4
    {
        return Err(invalid_outbox());
    }
    validate_submission_metadata(&outbox.managed_submissions)?;
    validate_submission_metadata(&outbox.submissions)?;
    for (index, submission) in outbox.managed_submissions.iter().enumerate() {
        if outbox.managed_submissions[..index]
            .iter()
            .any(|prior| prior.session_id == submission.session_id)
        {
            return Err(invalid_outbox());
        }
    }
    for entry in &outbox.entries {
        if require_uuid(&entry.session_id, "session id").is_err()
            || require_uuid(&entry.turn_id, "turn id").is_err()
            || require_uuid(&entry.client_event_id, "client event id").is_err()
            || !matches!(
                entry.stage.as_str(),
                "prepared" | "running" | "runtime_bound" | "completion_pending"
            )
            || !valid_sha256_hex(&entry.payload_sha256)
            || chrono::DateTime::parse_from_rfc3339(&entry.updated_at).is_err()
        {
            return Err(invalid_outbox());
        }
    }
    for quarantine in &outbox.managed_quarantine {
        if require_uuid(&quarantine.session_id, "session id").is_err()
            || require_uuid(&quarantine.client_event_id, "client event id").is_err()
            || !valid_sha256_hex(&quarantine.request_sha256)
            || quarantine.failure_code.trim().is_empty()
            || quarantine.failure_code.len() > 100
            || chrono::DateTime::parse_from_rfc3339(&quarantine.quarantined_at).is_err()
        {
            return Err(invalid_outbox());
        }
    }
    for reference in &outbox.retired_payloads {
        validate_protected_payload_ref(reference)?;
    }
    Ok(())
}

fn validate_submission_metadata(submissions: &[SubmissionIntent]) -> Result<(), AppError> {
    for submission in submissions {
        if require_uuid(&submission.session_id, "session id").is_err()
            || require_uuid(&submission.client_event_id, "client event id").is_err()
            || submission.stage != "pending"
            || !valid_sha256_hex(&submission.request_sha256)
            || !valid_sha256_hex(&submission.payload_sha256)
            || chrono::DateTime::parse_from_rfc3339(&submission.updated_at).is_err()
        {
            return Err(invalid_outbox());
        }
    }
    Ok(())
}

fn validate_outbox_payload(outbox: &ConversationOutbox) -> Result<(), AppError> {
    validate_outbox_metadata(outbox)?;
    for submission in &outbox.managed_submissions {
        if let Some(payload) = submission.payload.as_ref() {
            validate_submission_payload(payload, true)?;
            if protected_payload_digest(payload)? != submission.payload_sha256
                || managed_submission_digest(submission)? != submission.request_sha256
            {
                return Err(invalid_protected_payload());
            }
        }
    }
    for submission in &outbox.submissions {
        if let Some(payload) = submission.payload.as_ref() {
            validate_submission_payload(payload, false)?;
            if protected_payload_digest(payload)? != submission.payload_sha256
                || submission.request_sha256 != submission.payload_sha256
            {
                return Err(invalid_protected_payload());
            }
        }
    }
    for entry in &outbox.entries {
        if let Some(payload) = entry.payload.as_ref() {
            if payload.version != TURN_PAYLOAD_VERSION
                || protected_payload_digest(payload)? != entry.payload_sha256
                || payload.turn.id != entry.turn_id
                || payload.turn.session_id != entry.session_id
                || payload.turn.client_event_id != entry.client_event_id
            {
                return Err(invalid_protected_payload());
            }
        }
    }
    Ok(())
}

fn validate_submission_payload(
    payload: &SubmissionPayload,
    allow_interaction: bool,
) -> Result<(), AppError> {
    if !matches!(
        payload.version.as_str(),
        LEGACY_SUBMISSION_PAYLOAD_VERSION | SUBMISSION_PAYLOAD_VERSION
    )
        || payload.text.trim() != payload.text
        || payload.text.is_empty()
        || if allow_interaction {
            payload.text.encode_utf16().count() > MAX_MANAGED_TEXT_UNITS
        } else {
            payload.text.len() > MAX_TEXT_BYTES
        }
        || chrono::DateTime::parse_from_rfc3339(&payload.client_created_at).is_err()
    {
        return Err(invalid_protected_payload());
    }
    match (
        &payload.answer,
        &payload.question_message_id,
        &payload.model_selection,
    ) {
        (None, None, None) if !allow_interaction => Ok(()),
        (None, None, selection) => {
            if payload.version == LEGACY_SUBMISSION_PAYLOAD_VERSION && selection.is_none() {
                return Ok(());
            }
            selection
                .as_ref()
                .ok_or_else(invalid_protected_payload)
                .and_then(|selection| {
                    validate_model_selection(selection).map_err(|_| invalid_protected_payload())
                })
        }
        (Some(answer), Some(question_message_id), None)
            if allow_interaction
                && answer == &payload.text
                && uuid::Uuid::parse_str(question_message_id).is_ok() =>
        {
            Ok(())
        }
        _ => Err(invalid_protected_payload()),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn invalid_outbox() -> AppError {
    AppError::new(
        "company_os_outbox_invalid",
        "Conversation recovery metadata is invalid.",
    )
}

fn invalid_protected_payload() -> AppError {
    AppError::new(
        "company_os_recovery_review_required",
        "A previous conversation request cannot be retried safely. Review the conversation and send it again if needed.",
    )
}

fn outbox_protection_unavailable() -> AppError {
    AppError::new(
        "company_os_recovery_unavailable",
        "Conversation recovery is temporarily unavailable. Try again.",
    )
}

#[cfg(unix)]
fn set_private_directory(path: &Path) -> Result<(), AppError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| AppError::new("company_os_outbox_unavailable", error.to_string()))
}

#[cfg(not(unix))]
fn set_private_directory(_path: &Path) -> Result<(), AppError> {
    Ok(())
}

#[cfg(unix)]
fn set_private_file(path: &Path) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private_file(_path: &Path) -> Result<(), std::io::Error> {
    Ok(())
}

fn find_entry<'a>(
    outbox: &'a ConversationOutbox,
    session_id: &str,
    turn_id: &str,
) -> Result<&'a OutboxEntry, AppError> {
    outbox
        .entries
        .iter()
        .find(|entry| entry.session_id == session_id && entry.turn_id == turn_id)
        .ok_or_else(|| conflict("Local turn recovery record was not found."))
}

fn find_entry_mut<'a>(
    outbox: &'a mut ConversationOutbox,
    session_id: &str,
    turn_id: &str,
) -> Result<&'a mut OutboxEntry, AppError> {
    outbox
        .entries
        .iter_mut()
        .find(|entry| entry.session_id == session_id && entry.turn_id == turn_id)
        .ok_or_else(|| conflict("Local turn recovery record was not found."))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn invalid_request(message: &str) -> AppError {
    AppError::new("company_os_bad_request", message)
}

fn conflict(message: &str) -> AppError {
    AppError::new("company_os_conflict", message)
}

fn invalid_response() -> AppError {
    AppError::new(
        "company_os_response_invalid",
        "Company OS returned an invalid conversation response.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, sync::Mutex as StdMutex};

    #[derive(Default)]
    struct MemoryProtectedPayloadStore {
        values: StdMutex<BTreeMap<String, Zeroizing<String>>>,
    }

    impl ProtectedPayloadStore for MemoryProtectedPayloadStore {
        fn load(&self, account: &str) -> Result<Option<Zeroizing<String>>, AppError> {
            Ok(self.values.lock().unwrap().get(account).cloned())
        }

        fn store(&self, account: &str, payload: &str) -> Result<(), AppError> {
            self.values
                .lock()
                .unwrap()
                .insert(account.to_string(), Zeroizing::new(payload.to_string()));
            Ok(())
        }

        fn delete(&self, account: &str) -> Result<(), AppError> {
            self.values.lock().unwrap().remove(account);
            Ok(())
        }
    }

    impl MemoryProtectedPayloadStore {
        fn payload_count(&self) -> usize {
            self.values.lock().unwrap().len()
        }

        fn replace(&self, account: &str, payload: &str) {
            self.values
                .lock()
                .unwrap()
                .insert(account.to_string(), Zeroizing::new(payload.to_string()));
        }
    }

    fn turn() -> DesktopLocalTurn {
        let digest = "a".repeat(64);
        DesktopLocalTurn {
            id: "123e4567-e89b-42d3-a456-426614174001".to_string(),
            session_id: "123e4567-e89b-42d3-a456-426614174002".to_string(),
            device_id: "123e4567-e89b-42d3-a456-426614174003".to_string(),
            client_event_id: "123e4567-e89b-42d3-a456-426614174004".to_string(),
            completion_event_id: None,
            status: "running".to_string(),
            replayed: false,
            contract_version: LOCAL_TURN_CONTRACT.to_string(),
            execution_profile: ExecutionProfile {
                contract_version: LOCAL_TURN_CONTRACT.to_string(),
                profile: LOCAL_EXECUTION_PROFILE.to_string(),
                task_key: "brain.synthesize".to_string(),
                route: RouteProfile {
                    provider_id: "local_openai_compat".to_string(),
                    model_id: "local/gemma".to_string(),
                    reasoning_effort: None,
                    max_output_tokens: 1024,
                    route_profile_sha256: format!("sha256:{digest}"),
                },
                context: ContextProfile {
                    snapshot_id: "123e4567-e89b-42d3-a456-426614174005".to_string(),
                    packet_sha256: digest.clone(),
                    context_policy_sha256: format!("sha256:{digest}"),
                    active_summary_id: None,
                },
                runtime: RuntimeProfile {
                    engine: "hermes".to_string(),
                    session_mode: "fresh-contained-session".to_string(),
                    tool_policy: "none".to_string(),
                    enabled_toolsets: Vec::new(),
                },
            },
            execution_profile_sha256: format!("sha256:{digest}"),
            context_snapshot_id: "123e4567-e89b-42d3-a456-426614174005".to_string(),
            packet_sha256: digest.clone(),
            compiled_messages: vec![
                ModelMessage {
                    role: "system".to_string(),
                    content: "policy".to_string(),
                },
                ModelMessage {
                    role: "user".to_string(),
                    content: "question".to_string(),
                },
            ],
            compiled_messages_sha256: digest,
            user_message_id: "123e4567-e89b-42d3-a456-426614174006".to_string(),
            assistant_message_id: None,
            execution_attempt_id: Some("123e4567-e89b-42d3-a456-426614174007".to_string()),
            lease_expires_at: Some("2099-01-01T00:00:00Z".to_string()),
            output_sha256: None,
            error_code: None,
            created_at: "2026-07-20T00:00:00Z".to_string(),
            updated_at: "2026-07-20T00:00:00Z".to_string(),
            completed_at: None,
        }
    }

    fn local_output(text: &str) -> DesktopLocalOutput {
        DesktopLocalOutput {
            text: text.to_string(),
            provider_id: "local_openai_compat".to_string(),
            model_id: "local/gemma".to_string(),
            provider_request_id: Some("provider-request-canary".to_string()),
            usage: DesktopLocalTurnUsage {
                input_tokens: Some(12),
                output_tokens: Some(3),
                cache_read_tokens: Some(0),
                cache_write_tokens: Some(0),
                total_tokens: Some(15),
                cost_usd: Some(0.0),
                latency_ms: 20,
            },
            runtime: DesktopLocalRuntimeAttestation {
                runtime: "hermes".to_string(),
                runtime_version: "v2026.6.19".to_string(),
                runtime_session_id: "runtime-1".to_string(),
                runtime_turn_id: "runtime-turn-1".to_string(),
                enabled_toolsets: Vec::new(),
                tool_call_count: 0,
            },
        }
    }

    fn submission(turn: &DesktopLocalTurn, text: &str) -> SubmissionIntent {
        let payload = SubmissionPayload {
            version: SUBMISSION_PAYLOAD_VERSION.to_string(),
            text: text.to_string(),
            answer: None,
            question_message_id: None,
            model_selection: Some(ConversationModelSelection::Automatic {
                expected_policy_lock_version: 7,
            }),
            client_created_at: "2026-07-20T00:00:00.000Z".to_string(),
        };
        let mut submission = SubmissionIntent {
            session_id: turn.session_id.clone(),
            client_event_id: turn.client_event_id.clone(),
            stage: "pending".to_string(),
            request_sha256: String::new(),
            payload_sha256: protected_payload_digest(&payload).expect("payload digest"),
            attempt_count: 0,
            updated_at: "2026-07-20T00:00:00.000Z".to_string(),
            payload: Some(payload),
        };
        submission.request_sha256 = managed_submission_digest(&submission).expect("request digest");
        submission
    }

    fn managed_turn(submission: &SubmissionIntent) -> ManagedConversationTurn {
        let text = submission
            .payload()
            .expect("submission payload")
            .text
            .clone();
        ManagedConversationTurn {
            messages: vec![
                CopilotMessage {
                    id: "123e4567-e89b-42d3-a456-426614174080".to_string(),
                    session_id: submission.session_id.clone(),
                    role: "user".to_string(),
                    content: Some(text),
                    turn: None,
                    parent_message_id: None,
                    status: Some("active".to_string()),
                    revision: Some(1),
                    created_at: "2026-07-20T00:00:00.000Z".to_string(),
                },
                CopilotMessage {
                    id: "123e4567-e89b-42d3-a456-426614174081".to_string(),
                    session_id: submission.session_id.clone(),
                    role: "assistant".to_string(),
                    content: Some("Working on it...".to_string()),
                    turn: Some(CopilotTurn {
                        kind: "message".to_string(),
                        text: Some("Working on it...".to_string()),
                        options: None,
                        variants: None,
                        title: None,
                        lines: None,
                        proposed_action_id: None,
                        data: None,
                    }),
                    parent_message_id: Some("123e4567-e89b-42d3-a456-426614174080".to_string()),
                    status: Some("active".to_string()),
                    revision: Some(1),
                    created_at: "2026-07-20T00:00:00.001Z".to_string(),
                },
            ],
            request_id: submission.client_event_id.clone(),
            run_id: "123e4567-e89b-42d3-a456-426614174082".to_string(),
            context_snapshot_id: "123e4567-e89b-42d3-a456-426614174083".to_string(),
            pending: true,
        }
    }

    #[test]
    fn prepared_turn_requires_exact_no_tools_profile() {
        let turn = turn();
        validate_turn(&turn, &turn.session_id, &turn.device_id).expect("exact profile");

        let mut with_tools = turn.clone();
        with_tools.execution_profile.runtime.enabled_toolsets = vec![Value::String("file".into())];
        assert_eq!(
            validate_turn(&with_tools, &with_tools.session_id, &with_tools.device_id)
                .expect_err("tools must fail closed")
                .code,
            "company_os_response_invalid"
        );
    }

    #[test]
    fn completion_must_match_route_and_runtime_binding() {
        let turn = turn();
        let binding = RuntimeBindingInput {
            session_id: turn.session_id.clone(),
            turn_id: turn.id.clone(),
            runtime_session_id: "runtime-1".to_string(),
            runtime_stored_session_id: "stored-1".to_string(),
            runtime_turn_id: "runtime-turn-1".to_string(),
        };
        let output = DesktopLocalOutput {
            text: "answer".to_string(),
            provider_id: "local_openai_compat".to_string(),
            model_id: "local/gemma".to_string(),
            provider_request_id: None,
            usage: DesktopLocalTurnUsage {
                input_tokens: Some(12),
                output_tokens: Some(3),
                cache_read_tokens: Some(0),
                cache_write_tokens: Some(0),
                total_tokens: Some(15),
                cost_usd: Some(0.0),
                latency_ms: 20,
            },
            runtime: DesktopLocalRuntimeAttestation {
                runtime: "hermes".to_string(),
                runtime_version: "v2026.6.19".to_string(),
                runtime_session_id: "runtime-1".to_string(),
                runtime_turn_id: "runtime-turn-1".to_string(),
                enabled_toolsets: Vec::new(),
                tool_call_count: 0,
            },
        };
        validate_output(&turn, Some(&binding), &output).expect("exact output");

        let mut wrong_model = output.clone();
        wrong_model.model_id = "caller-selected".to_string();
        assert_eq!(
            validate_output(&turn, Some(&binding), &wrong_model)
                .expect_err("model drift must fail")
                .code,
            "company_os_conflict"
        );
    }

    #[test]
    fn outbox_is_private_atomic_and_preserves_pending_entries() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("nested").join("outbox.json");
        let protected = MemoryProtectedPayloadStore::default();
        let turn = turn();
        let payload = OutboxEntryPayload {
            version: TURN_PAYLOAD_VERSION.to_string(),
            turn: turn.clone(),
            runtime_binding: None,
            pending_completion: None,
        };
        let mut outbox = ConversationOutbox {
            version: OUTBOX_VERSION.to_string(),
            managed_submissions: Vec::new(),
            managed_quarantine: Vec::new(),
            submissions: Vec::new(),
            entries: vec![OutboxEntry {
                session_id: turn.session_id.clone(),
                turn_id: turn.id.clone(),
                client_event_id: turn.client_event_id.clone(),
                stage: "running".to_string(),
                payload_sha256: protected_payload_digest(&payload).expect("payload digest"),
                updated_at: now(),
                payload: Some(payload),
            }],
            retired_payloads: Vec::new(),
        };
        write_outbox_blocking(&path, &mut outbox, &protected).expect("atomic write");
        let raw = fs::read_to_string(&path).expect("metadata journal");
        assert!(raw.contains(OUTBOX_VERSION));
        assert!(raw.contains("payloadSha256"));
        assert!(!raw.contains("question"));
        assert!(!raw.contains("local/gemma"));
        let mut loaded = read_outbox_blocking(&path, &protected).expect("read back");
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].stage, "running");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }

        let mut completed = turn;
        completed.status = "completed".to_string();
        upsert_turn(&mut loaded, completed).expect("remove completed local payload");
        write_outbox_blocking(&path, &mut loaded, &protected).expect("retire local payload");
        assert_eq!(protected.payload_count(), 0);
        assert!(!path.exists());
    }

    #[test]
    fn submission_retry_reuses_the_original_event_and_rejects_changed_text() {
        let turn = turn();
        let mut outbox = ConversationOutbox::default();
        let original = submission(&turn, "Do this once");
        let inserted =
            insert_or_reuse_submission(&mut outbox, original.clone()).expect("first submission");
        assert_eq!(inserted, original);

        let mut replay = original.clone();
        replay.client_event_id = "123e4567-e89b-42d3-a456-426614174099".to_string();
        replay.updated_at = "2026-07-20T00:01:00.000Z".to_string();
        let retained = insert_or_reuse_submission(&mut outbox, replay)
            .expect("same text must reuse the durable event");
        assert_eq!(retained.client_event_id, original.client_event_id);
        assert_eq!(outbox.submissions.len(), 1);

        let changed = submission(&turn, "A different message");
        assert_eq!(
            insert_or_reuse_submission(&mut outbox, changed)
                .expect_err("changed text must not replace a pending message")
                .code,
            "company_os_conflict"
        );
    }

    #[test]
    fn acknowledged_submission_and_prepared_turn_commit_together() {
        let turn = turn();
        let pending = submission(&turn, "question");
        let mut outbox = ConversationOutbox::default();
        outbox.submissions.push(pending.clone());

        finish_submission(&mut outbox, turn.clone(), &pending).expect("atomic finish");
        assert!(outbox.submissions.is_empty());
        assert_eq!(outbox.entries.len(), 1);
        assert_eq!(outbox.entries[0].turn_id, turn.id);

        let mut wrong = turn;
        wrong.client_event_id = "123e4567-e89b-42d3-a456-426614174098".to_string();
        outbox.submissions.push(pending.clone());
        assert_eq!(
            finish_submission(&mut outbox, wrong, &pending)
                .expect_err("mismatched acknowledgement must fail")
                .code,
            "company_os_conflict"
        );
    }

    #[test]
    fn managed_submission_reuses_identity_and_never_enters_local_runtime_outbox() {
        let turn = turn();
        let original = submission(&turn, "Run on the server");
        let mut outbox = ConversationOutbox::default();
        let inserted = insert_or_reuse_managed_submission(&mut outbox, original.clone())
            .expect("first managed submission");
        assert_eq!(inserted, original);

        let mut replay = original.clone();
        replay.client_event_id = "123e4567-e89b-42d3-a456-426614174099".to_string();
        let retained = insert_or_reuse_managed_submission(&mut outbox, replay)
            .expect("managed retry reuses request identity");
        assert_eq!(retained.client_event_id, original.client_event_id);
        assert!(outbox.entries.is_empty());
        assert!(outbox.submissions.is_empty());

        validate_managed_turn(&managed_turn(&original), &original)
            .expect("canonical managed result");
        finish_managed_submission_in_outbox(&mut outbox, &original)
            .expect("managed acknowledgement");
        assert!(outbox.managed_submissions.is_empty());
        assert!(outbox.entries.is_empty());
    }

    #[test]
    fn managed_result_fails_closed_on_request_session_or_role_drift() {
        let turn = turn();
        let pending = submission(&turn, "Run on the server");
        let mut wrong_request = managed_turn(&pending);
        wrong_request.request_id = "123e4567-e89b-42d3-a456-426614174099".to_string();
        assert_eq!(
            validate_managed_turn(&wrong_request, &pending)
                .expect_err("request drift must fail")
                .code,
            "company_os_response_invalid"
        );

        let mut wrong_session = managed_turn(&pending);
        wrong_session.messages[0].session_id = "123e4567-e89b-42d3-a456-426614174099".to_string();
        assert_eq!(
            validate_managed_turn(&wrong_session, &pending)
                .expect_err("session drift must fail")
                .code,
            "company_os_response_invalid"
        );

        let mut wrong_role = managed_turn(&pending);
        wrong_role.messages[1].role = "tool".to_string();
        assert_eq!(
            validate_managed_turn(&wrong_role, &pending)
                .expect_err("role drift must fail")
                .code,
            "company_os_response_invalid"
        );
    }

    #[test]
    fn typed_pending_projection_preserves_lifecycle_data_and_parent_identity() {
        let message: CopilotMessage = serde_json::from_value(serde_json::json!({
            "id": "123e4567-e89b-42d3-a456-426614174090",
            "sessionId": "123e4567-e89b-42d3-a456-426614174002",
            "role": "assistant",
            "content": "Create one account note for Acme.",
            "turn": {
                "kind": "question",
                "text": "Create the account note?",
                "options": ["Approve once", "Deny"],
                "data": {
                    "lifecycle": "donna_approval",
                    "proposedAction": { "kind": "hubspot_note" }
                }
            },
            "parentMessageId": "123e4567-e89b-42d3-a456-426614174080",
            "status": "active",
            "revision": 1,
            "createdAt": "2026-07-24T00:00:00.000Z"
        }))
        .expect("typed projection");

        let projected = serde_json::to_value(message).expect("desktop projection");
        assert_eq!(projected["turn"]["data"]["lifecycle"], "donna_approval");
        assert_eq!(
            projected["turn"]["data"]["proposedAction"]["kind"],
            "hubspot_note"
        );
        assert_eq!(
            projected["parentMessageId"],
            "123e4567-e89b-42d3-a456-426614174080"
        );
    }

    #[test]
    fn typed_interaction_preserves_exact_server_request_and_parent_identity() {
        let question_id = "123e4567-e89b-42d3-a456-426614174090";
        let submission = validate_managed_submit_input(SubmitTurnInput {
            session_id: "123e4567-e89b-42d3-a456-426614174002".to_string(),
            text: "Approve once".to_string(),
            answer: Some("Approve once".to_string()),
            question_message_id: Some(question_id.to_string()),
            model_selection: None,
            client_created_at: Some("2026-07-24T00:00:00.000Z".to_string()),
        })
        .expect("typed interaction");
        let request = managed_submission_request(&submission).expect("request body");
        assert_eq!(
            request,
            serde_json::json!({
                "text": "Approve once",
                "answer": "Approve once",
                "questionMessageId": question_id,
                "intent": "auto",
                "requestId": submission.client_event_id,
            })
        );
        assert!(request.get("model").is_none());
        assert!(request.get("provider").is_none());
        assert!(request.get("hermes").is_none());

        let payload = submission.payload().expect("protected interaction payload");
        let turn = ManagedConversationTurn {
            messages: vec![CopilotMessage {
                id: "123e4567-e89b-42d3-a456-426614174091".to_string(),
                session_id: submission.session_id.clone(),
                role: "user".to_string(),
                content: payload.answer.clone(),
                turn: None,
                parent_message_id: payload.question_message_id.clone(),
                status: Some("active".to_string()),
                revision: Some(1),
                created_at: "2026-07-24T00:00:01.000Z".to_string(),
            }],
            request_id: submission.client_event_id.clone(),
            run_id: "123e4567-e89b-42d3-a456-426614174092".to_string(),
            context_snapshot_id: "123e4567-e89b-42d3-a456-426614174093".to_string(),
            pending: true,
        };
        validate_managed_turn(&turn, &submission).expect("parked run response");

        let mut wrong_parent = turn;
        wrong_parent.messages[0].parent_message_id = None;
        assert_eq!(
            validate_managed_turn(&wrong_parent, &submission)
                .expect_err("missing question binding must fail")
                .code,
            "company_os_response_invalid"
        );
    }

    #[test]
    fn managed_model_selection_is_frozen_in_the_protected_retry_payload() {
        let input = SubmitTurnInput {
            session_id: "123e4567-e89b-42d3-a456-426614174002".to_string(),
            text: "Use the local model once".to_string(),
            answer: None,
            question_message_id: None,
            model_selection: Some(ConversationModelSelection::Specific {
                model_key: GEMMA_MODEL_KEY.to_string(),
                expected_policy_lock_version: 7,
            }),
            client_created_at: Some("2026-07-24T00:00:00.000Z".to_string()),
        };
        let submission = validate_managed_submit_input(input).expect("governed selection");
        let request = managed_submission_request(&submission).expect("request body");
        assert_eq!(
            request["modelSelection"],
            serde_json::json!({
                "kind": "specific",
                "modelKey": GEMMA_MODEL_KEY,
                "expectedPolicyLockVersion": 7,
            })
        );
        let payload = submission.payload().expect("protected retry payload");
        assert_eq!(
            payload.model_selection,
            Some(ConversationModelSelection::Specific {
                model_key: GEMMA_MODEL_KEY.to_string(),
                expected_policy_lock_version: 7,
            })
        );
        assert_eq!(
            managed_submission_request(&submission).expect("same retry request"),
            request
        );
    }

    #[test]
    fn model_selection_cannot_change_a_parked_interaction() {
        let error = validate_managed_submit_input(SubmitTurnInput {
            session_id: "123e4567-e89b-42d3-a456-426614174002".to_string(),
            text: "Approve once".to_string(),
            answer: Some("Approve once".to_string()),
            question_message_id: Some(
                "123e4567-e89b-42d3-a456-426614174090".to_string(),
            ),
            model_selection: Some(ConversationModelSelection::Automatic {
                expected_policy_lock_version: 7,
            }),
            client_created_at: Some("2026-07-24T00:00:00.000Z".to_string()),
        })
        .expect_err("parked run model must remain frozen");
        assert_eq!(error.code, "company_os_bad_request");
    }

    #[test]
    fn stale_policy_lock_is_quarantined_instead_of_retried_forever() {
        assert!(is_permanent_managed_submission_error(&AppError::new(
            "company_os_conflict",
            "The organization model policy changed.",
        )));
    }

    #[test]
    fn model_choice_and_history_projections_fail_closed_on_authority_drift() {
        let session_id = "123e4567-e89b-42d3-a456-426614174002";
        let report: CopilotModelChoices = serde_json::from_value(serde_json::json!({
            "schemaVersion": MODEL_CHOICES_SCHEMA_VERSION,
            "sessionId": session_id,
            "policyId": "123e4567-e89b-42d3-a456-426614174080",
            "policyVersion": 3,
            "policyLockVersion": 7,
            "policyDigest": "a".repeat(64),
            "overrideAllowed": true,
            "defaultModelKey": KIMI_MODEL_KEY,
            "selectableModelKeys": [GEMMA_MODEL_KEY, KIMI_MODEL_KEY],
            "explanation": "Choose for this message only. No model is substituted silently.",
            "choices": [
                {
                    "kind": "automatic",
                    "modelKey": KIMI_MODEL_KEY,
                    "label": "Kimi K3",
                    "explanation": "Uses the organization default.",
                    "impact": {
                        "speed": "Standard speed.",
                        "privacy": "Approved remote route.",
                        "cost": "Standard cost."
                    }
                },
                {
                    "kind": "specific",
                    "modelKey": GEMMA_MODEL_KEY,
                    "label": "Gemma 4 31B",
                    "explanation": "Uses the approved local route.",
                    "impact": {
                        "speed": "May be slower.",
                        "privacy": "Approved local infrastructure.",
                        "cost": "No remote inference cost."
                    }
                },
                {
                    "kind": "specific",
                    "modelKey": KIMI_MODEL_KEY,
                    "label": "Kimi K3",
                    "explanation": "Uses the approved remote route.",
                    "impact": {
                        "speed": "Standard speed.",
                        "privacy": "Approved remote route.",
                        "cost": "Standard cost."
                    }
                }
            ]
        }))
        .expect("strict choices projection");
        validate_model_choices(&report, session_id).expect("matching authority");
        assert_eq!(
            validate_model_choices(
                &report,
                "123e4567-e89b-42d3-a456-426614174099"
            )
            .expect_err("wrong-session choices must fail")
            .code,
            "company_os_response_invalid"
        );

        let mut duplicate_history: CopilotModelSelectionHistory =
            serde_json::from_value(serde_json::json!({
                "schemaVersion": MODEL_SELECTION_HISTORY_SCHEMA_VERSION,
                "sessionId": session_id,
                "selections": [{
                    "selectionId": "123e4567-e89b-42d3-a456-426614174081",
                    "selectionDigest": "b".repeat(64),
                    "userMessageId": "123e4567-e89b-42d3-a456-426614174082",
                    "runId": "123e4567-e89b-42d3-a456-426614174083",
                    "requestKind": "specific",
                    "decisionSource": "user_override",
                    "policyVersion": 3,
                    "policyLockVersion": 7,
                    "modelKey": GEMMA_MODEL_KEY,
                    "createdAt": "2026-07-24T00:00:00.000Z"
                }]
            }))
            .expect("strict history projection");
        validate_model_selection_history(&duplicate_history, session_id)
            .expect("matching history");
        duplicate_history
            .selections
            .push(duplicate_history.selections[0].clone());
        assert_eq!(
            validate_model_selection_history(&duplicate_history, session_id)
                .expect_err("duplicate immutable lineage must fail")
                .code,
            "company_os_response_invalid"
        );
    }

    #[test]
    fn journal_contains_only_retry_metadata_and_damaged_protected_payload_fails_closed() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("outbox.json");
        let protected = MemoryProtectedPayloadStore::default();
        let turn = turn();
        let mut outbox = ConversationOutbox::default();
        let pending = submission(&turn, "PRIVATE TRANSCRIPT CANARY");
        outbox.managed_submissions.push(pending.clone());
        let entry_payload = OutboxEntryPayload {
            version: TURN_PAYLOAD_VERSION.to_string(),
            turn: turn.clone(),
            runtime_binding: None,
            pending_completion: Some(ServerCompleteRequest {
                device_id: turn.device_id.clone(),
                execution_attempt_id: turn.execution_attempt_id.clone().expect("attempt"),
                completion_event_id: "123e4567-e89b-42d3-a456-426614174088".to_string(),
                packet_sha256: turn.packet_sha256.clone(),
                compiled_messages_sha256: turn.compiled_messages_sha256.clone(),
                execution_profile_sha256: turn.execution_profile_sha256.clone(),
                output: local_output("PRIVATE COMPLETION CANARY"),
            }),
        };
        outbox.entries.push(OutboxEntry {
            session_id: turn.session_id.clone(),
            turn_id: turn.id.clone(),
            client_event_id: turn.client_event_id.clone(),
            stage: "completion_pending".to_string(),
            payload_sha256: protected_payload_digest(&entry_payload).expect("entry digest"),
            updated_at: now(),
            payload: Some(entry_payload),
        });
        write_outbox_blocking(&path, &mut outbox, &protected).expect("metadata write");
        let raw = fs::read_to_string(&path).expect("journal bytes");
        for prohibited in [
            "PRIVATE TRANSCRIPT CANARY",
            "PRIVATE COMPLETION CANARY",
            "policy",
            "question",
            "local_openai_compat",
            "local/gemma",
            "provider-request-canary",
            "\"text\"",
            "\"answer\"",
            "questionMessageId",
            "compiledMessages",
            "providerId",
            "modelId",
            "pendingCompletion",
            "\"output\"",
        ] {
            assert!(!raw.contains(prohibited), "journal leaked {prohibited}");
        }
        let metadata: Value = serde_json::from_str(&raw).expect("journal json");
        assert_eq!(metadata["version"], OUTBOX_VERSION);
        assert_eq!(metadata["managedSubmissions"][0]["stage"], "pending");
        let loaded = read_outbox_blocking(&path, &protected).expect("protected read");
        assert_eq!(
            loaded.managed_submissions[0].client_event_id,
            pending.client_event_id
        );
        assert_eq!(
            loaded.managed_submissions[0].request_sha256,
            pending.request_sha256
        );

        let reference = pending.protected_ref(MANAGED_PAYLOAD_KIND);
        let account = protected_payload_account(&reference).expect("protected account");
        protected.replace(&account, "damaged protected payload");
        let damaged = read_outbox_blocking(&path, &protected)
            .expect("damaged entry remains isolated metadata");
        assert_eq!(
            managed_submission_request(&damaged.managed_submissions[0])
                .expect_err("damaged protected payload must not be submitted")
                .code,
            "company_os_recovery_review_required"
        );
        let mut isolated = damaged;
        quarantine_managed_submission_in_outbox(
            &mut isolated,
            &pending,
            &invalid_protected_payload(),
        )
        .expect("isolate damaged protected payload");
        write_outbox_blocking(&path, &mut isolated, &protected).expect("retire damaged payload");
        assert!(protected.load(&account).expect("payload lookup").is_none());
    }

    #[test]
    fn dropped_response_retry_preserves_request_identity_and_deletes_completed_payload() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("outbox.json");
        let protected = MemoryProtectedPayloadStore::default();
        let turn = turn();
        let pending = submission(&turn, "Recover exactly once");
        let original_request = managed_submission_request(&pending).expect("original request");
        let mut outbox = ConversationOutbox::default();
        outbox.managed_submissions.push(pending.clone());
        write_outbox_blocking(&path, &mut outbox, &protected).expect("stage intent");
        assert_eq!(protected.payload_count(), 1);

        let mut recovered = read_outbox_blocking(&path, &protected).expect("recover intent");
        recovered.managed_submissions[0].attempt_count += 1;
        recovered.managed_submissions[0].updated_at = now();
        let replay = recovered.managed_submissions[0].clone();
        write_outbox_blocking(&path, &mut recovered, &protected).expect("persist attempt");
        assert_eq!(
            managed_submission_request(&replay).expect("replay request"),
            original_request
        );
        assert_eq!(replay.client_event_id, pending.client_event_id);
        assert_eq!(replay.request_sha256, pending.request_sha256);

        finish_managed_submission_in_outbox(&mut recovered, &pending)
            .expect("server acknowledgement");
        write_outbox_blocking(&path, &mut recovered, &protected).expect("retire payload");
        assert_eq!(protected.payload_count(), 0);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn missing_restart_payload_surfaces_review_and_later_valid_entry_continues() {
        use std::sync::Arc;

        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("outbox.json");
        let initial_store = MemoryProtectedPayloadStore::default();
        let base = turn();
        let first = submission(&base, "Unavailable after restart");
        let mut second = submission(&base, "Still reconstructable");
        second.session_id = "123e4567-e89b-42d3-a456-426614174120".to_string();
        second.client_event_id = "123e4567-e89b-42d3-a456-426614174121".to_string();
        second.request_sha256 = managed_submission_digest(&second).expect("second digest");
        let mut outbox = ConversationOutbox {
            managed_submissions: vec![first.clone(), second.clone()],
            ..ConversationOutbox::default()
        };
        write_outbox_blocking(&path, &mut outbox, &initial_store).expect("metadata write");

        let restarted_store = MemoryProtectedPayloadStore::default();
        let second_reference = second.protected_ref(MANAGED_PAYLOAD_KIND);
        let second_account =
            protected_payload_account(&second_reference).expect("second payload account");
        let second_payload = protected_payload_json(second.payload().expect("second payload"))
            .expect("payload json");
        restarted_store
            .store(&second_account, &second_payload)
            .expect("restore only later payload");

        let restarted =
            read_outbox_blocking(&path, &restarted_store).expect("metadata-only restart read");
        assert!(restarted.managed_submissions[0].payload.is_none());
        assert!(restarted.managed_submissions[1].payload.is_some());

        let recover_inputs = restarted.managed_submissions.clone();
        let mut isolated = restarted.clone();
        quarantine_managed_submission_in_outbox(
            &mut isolated,
            &first,
            &invalid_protected_payload(),
        )
        .expect("isolate missing protected payload");
        write_outbox_blocking(&path, &mut isolated, &restarted_store)
            .expect("persist isolated retry state");
        let remaining =
            read_outbox_blocking(&path, &restarted_store).expect("read later valid entry");
        assert_eq!(remaining.managed_submissions, vec![second.clone()]);

        let attempted = Arc::new(StdMutex::new(Vec::new()));
        let succeeded = Arc::new(StdMutex::new(Vec::new()));
        let observed_attempts = Arc::clone(&attempted);
        let observed_successes = Arc::clone(&succeeded);
        let result = recover_managed_submissions(recover_inputs, move |submission| {
            let observed_attempts = Arc::clone(&observed_attempts);
            let observed_successes = Arc::clone(&observed_successes);
            async move {
                observed_attempts
                    .lock()
                    .unwrap()
                    .push(submission.client_event_id.clone());
                managed_submission_request(&submission)?;
                observed_successes
                    .lock()
                    .unwrap()
                    .push(submission.client_event_id.clone());
                Ok(managed_turn(&submission))
            }
        })
        .await;

        assert_eq!(
            result.expect_err("missing payload requires review").code,
            "company_os_recovery_review_required"
        );
        assert_eq!(
            attempted.lock().unwrap().as_slice(),
            [
                first.client_event_id.as_str(),
                second.client_event_id.as_str()
            ]
        );
        assert_eq!(
            succeeded.lock().unwrap().as_slice(),
            [second.client_event_id.as_str()]
        );
    }

    #[tokio::test]
    async fn permanent_failure_isolated_from_other_conversations_and_preserves_session_order() {
        use std::sync::{Arc, Mutex as StdMutex};

        let first_turn = turn();
        let first = submission(&first_turn, "Deleted conversation");
        let mut same_conversation = submission(&first_turn, "Later in deleted conversation");
        same_conversation.client_event_id = "123e4567-e89b-42d3-a456-426614174122".to_string();
        same_conversation.request_sha256 =
            managed_submission_digest(&same_conversation).expect("same-session digest");
        let mut second = submission(&first_turn, "Valid later message");
        second.session_id = "123e4567-e89b-42d3-a456-426614174120".to_string();
        second.client_event_id = "123e4567-e89b-42d3-a456-426614174121".to_string();
        second.request_sha256 = managed_submission_digest(&second).expect("second digest");
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let observed = Arc::clone(&calls);
        let first_id = first.client_event_id.clone();
        let result = recover_managed_submissions(
            vec![first.clone(), same_conversation, second.clone()],
            move |item| {
                let observed = Arc::clone(&observed);
                let first_id = first_id.clone();
                async move {
                    observed.lock().unwrap().push(item.client_event_id.clone());
                    if item.client_event_id == first_id {
                        Err(AppError::new(
                            "company_os_not_found",
                            "Session no longer exists.",
                        ))
                    } else {
                        Ok(managed_turn(&item))
                    }
                }
            },
        )
        .await;
        assert_eq!(
            result.expect_err("first failure remains visible").code,
            "company_os_not_found"
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                first.client_event_id.as_str(),
                second.client_event_id.as_str()
            ]
        );

        let mut outbox = ConversationOutbox {
            managed_submissions: vec![first.clone(), second.clone()],
            ..ConversationOutbox::default()
        };
        quarantine_managed_submission_in_outbox(
            &mut outbox,
            &first,
            &AppError::new("company_os_not_found", "Session no longer exists."),
        )
        .expect("quarantine permanent failure");
        assert_eq!(outbox.managed_submissions, vec![second]);
        assert_eq!(outbox.managed_quarantine.len(), 1);
        let quarantine = &outbox.managed_quarantine[0];
        assert_eq!(quarantine.client_event_id, first.client_event_id);
        assert_eq!(quarantine.request_sha256, first.request_sha256);
    }

    #[tokio::test]
    async fn transient_failure_blocks_only_later_entries_in_the_same_conversation() {
        use std::sync::Arc;

        let base = turn();
        let first = submission(&base, "First in conversation A");
        let mut same_conversation = submission(&base, "Second in conversation A");
        same_conversation.client_event_id = "123e4567-e89b-42d3-a456-426614174130".to_string();
        same_conversation.request_sha256 =
            managed_submission_digest(&same_conversation).expect("same-session digest");
        let mut other_conversation = submission(&base, "Conversation B");
        other_conversation.session_id = "123e4567-e89b-42d3-a456-426614174131".to_string();
        other_conversation.client_event_id = "123e4567-e89b-42d3-a456-426614174132".to_string();
        other_conversation.request_sha256 =
            managed_submission_digest(&other_conversation).expect("other-session digest");

        let calls = Arc::new(StdMutex::new(Vec::new()));
        let observed = Arc::clone(&calls);
        let first_id = first.client_event_id.clone();
        let result = recover_managed_submissions(
            vec![
                first.clone(),
                same_conversation.clone(),
                other_conversation.clone(),
            ],
            move |item| {
                let observed = Arc::clone(&observed);
                let first_id = first_id.clone();
                async move {
                    observed.lock().unwrap().push(item.client_event_id.clone());
                    if item.client_event_id == first_id {
                        Err(AppError::new(
                            "company_os_unavailable",
                            "Temporary network failure.",
                        ))
                    } else {
                        Ok(managed_turn(&item))
                    }
                }
            },
        )
        .await;

        assert_eq!(
            result.expect_err("temporary failure remains visible").code,
            "company_os_unavailable"
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                first.client_event_id.as_str(),
                other_conversation.client_event_id.as_str(),
            ]
        );
    }

    #[test]
    fn managed_input_matches_server_utf16_text_limit() {
        let accepted = validate_managed_submit_input(SubmitTurnInput {
            session_id: "123e4567-e89b-42d3-a456-426614174000".to_string(),
            text: "x".repeat(MAX_MANAGED_TEXT_UNITS),
            answer: None,
            question_message_id: None,
            model_selection: Some(ConversationModelSelection::Automatic {
                expected_policy_lock_version: 7,
            }),
            client_created_at: Some("2026-07-24T00:00:00.000Z".to_string()),
        })
        .expect("8,000 server text units remain valid");
        assert_eq!(
            accepted
                .payload()
                .expect("protected payload")
                .text
                .encode_utf16()
                .count(),
            MAX_MANAGED_TEXT_UNITS
        );

        let rejected = validate_managed_submit_input(SubmitTurnInput {
            session_id: "123e4567-e89b-42d3-a456-426614174000".to_string(),
            text: "x".repeat(MAX_MANAGED_TEXT_UNITS + 1),
            answer: None,
            question_message_id: None,
            model_selection: Some(ConversationModelSelection::Automatic {
                expected_policy_lock_version: 7,
            }),
            client_created_at: None,
        })
        .expect_err("8,001 server text units must fail locally");
        assert_eq!(rejected.code, "company_os_bad_request");
    }

    #[test]
    fn legacy_migration_skips_bad_older_entry_and_scrubs_later_plaintext() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("outbox.json");
        let protected = MemoryProtectedPayloadStore::default();
        let legacy = serde_json::json!({
            "version": LEGACY_OUTBOX_VERSION,
            "managedSubmissions": [
                { "sessionId": "permanently-unrecoverable" },
                {
                    "sessionId": "123e4567-e89b-42d3-a456-426614174002",
                    "clientEventId": "123e4567-e89b-42d3-a456-426614174004",
                    "text": "LEGACY PRIVATE MESSAGE",
                    "clientCreatedAt": "2026-07-20T00:00:00.000Z",
                    "updatedAt": "2026-07-20T00:00:00.000Z"
                }
            ],
            "entries": [],
        });
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).expect("legacy journal");

        let migrated = read_outbox_blocking(&path, &protected).expect("legacy migration");
        assert_eq!(migrated.managed_submissions.len(), 1);
        assert_eq!(protected.payload_count(), 1);
        let raw = fs::read_to_string(&path).expect("metadata journal");
        assert!(raw.contains(OUTBOX_VERSION));
        assert!(!raw.contains("LEGACY PRIVATE MESSAGE"));
    }
}
