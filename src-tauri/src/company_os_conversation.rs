//! Trusted Company OS conversation client for the desktop shell.
//!
//! The webview can invoke only the fixed operations below. It never chooses an
//! origin, route, bearer, device id, execution profile, packet digest, or
//! server attempt id. Prepared and completion-pending turns are written to a
//! private atomic outbox before local execution or network acknowledgement so
//! a dropped response can be replayed without another model call.

use crate::{company_os, domain::types::AppError};
use reqwest::{Method, StatusCode};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tauri::{AppHandle, Manager, State};
use tokio::sync::Mutex;

const OUTBOX_VERSION: &str = "company-os.desktop-conversation-outbox.v1";
const LOCAL_TURN_CONTRACT: &str = "company-os.desktop-local-turn.v1";
const LOCAL_EXECUTION_PROFILE: &str = "company-os.hermes-text-no-tools.v1";
const CLIENT_PROFILE: &str = "conversation-v1";
const MAX_TEXT_BYTES: usize = 16_000;
const MAX_MANAGED_TEXT_UNITS: usize = 8_000;
const MAX_RETAINED_TERMINAL_ENTRIES: usize = 100;
const MAX_PENDING_SUBMISSIONS: usize = 32;

#[derive(Default)]
pub struct ConversationOutboxState {
    io: Mutex<()>,
    submission: Mutex<()>,
    execution: Mutex<()>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotSession {
    id: String,
    title: Option<String>,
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
    status: Option<String>,
    revision: Option<u64>,
    created_at: String,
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateSessionInput {
    title: Option<String>,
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
#[serde(rename_all = "camelCase")]
struct OutboxEntry {
    session_id: String,
    turn_id: String,
    client_event_id: String,
    stage: String,
    turn: DesktopLocalTurn,
    runtime_binding: Option<RuntimeBindingInput>,
    pending_completion: Option<ServerCompleteRequest>,
    updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubmissionIntent {
    session_id: String,
    client_event_id: String,
    text: String,
    client_created_at: String,
    updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConversationOutbox {
    version: String,
    #[serde(default)]
    managed_submissions: Vec<SubmissionIntent>,
    #[serde(default)]
    submissions: Vec<SubmissionIntent>,
    entries: Vec<OutboxEntry>,
}

impl Default for ConversationOutbox {
    fn default() -> Self {
        Self {
            version: OUTBOX_VERSION.to_string(),
            managed_submissions: Vec::new(),
            submissions: Vec::new(),
            entries: Vec::new(),
        }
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
pub async fn company_os_copilot_register_device() -> Result<Value, AppError> {
    let (_, metadata) = credential().await?;
    post_data(
        "/api/copilot/sync/devices",
        serde_json::json!({
            "deviceId": metadata.device_id,
            "clientKind": "desktop",
            "displayName": "Company OS Mac",
        }),
    )
    .await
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
        {
            return Err(invalid_response());
        }
    }
    Ok(messages)
}

/// Persists the managed-chat request identity before crossing the network,
/// then admits the turn through the canonical server-owned Agent Work route.
/// This path never prepares or executes a desktop-local model turn.
#[tauri::command]
pub async fn company_os_copilot_submit_message(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
    input: SubmitTurnInput,
) -> Result<ManagedConversationTurn, AppError> {
    let _submission_guard = state.submission.lock().await;
    let submission = stage_managed_submission(&app, &state, input).await?;
    submit_staged_managed_message(&app, &state, &submission).await
}

#[tauri::command]
pub async fn company_os_copilot_resume_managed_messages(
    app: AppHandle,
    state: State<'_, ConversationOutboxState>,
) -> Result<Vec<ManagedConversationTurn>, AppError> {
    let _submission_guard = state.submission.lock().await;
    let submissions = {
        let _io_guard = state.io.lock().await;
        read_outbox(&outbox_path(&app)?)?.managed_submissions
    };
    let mut turns = Vec::with_capacity(submissions.len());
    for submission in submissions {
        turns.push(submit_staged_managed_message(&app, &state, &submission).await?);
    }
    Ok(turns)
}

async fn submit_staged_managed_message(
    app: &AppHandle,
    state: &ConversationOutboxState,
    submission: &SubmissionIntent,
) -> Result<ManagedConversationTurn, AppError> {
    let turn: ManagedConversationTurn = post_typed(
        &format!("/api/copilot/sessions/{}/messages", submission.session_id),
        serde_json::json!({
            "text": submission.text,
            "intent": "auto",
            "requestId": submission.client_event_id,
        }),
    )
    .await?;
    validate_managed_turn(&turn, submission)?;
    finish_managed_submission(app, state, submission).await?;
    Ok(turn)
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
/// A dropped response or app restart therefore reuses the same server
/// idempotency key instead of appending the user's message a second time.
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
        read_outbox(&outbox_path(&app)?)?.submissions
    };
    let mut turns = Vec::with_capacity(submissions.len());
    for submission in submissions {
        turns.push(prepare_staged_submission(&app, &state, &submission).await?);
    }
    Ok(turns)
}

async fn prepare_staged_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    submission: &SubmissionIntent,
) -> Result<DesktopLocalTurn, AppError> {
    let input = PrepareTurnInput {
        session_id: submission.session_id.clone(),
        client_event_id: submission.client_event_id.clone(),
        text: submission.text.clone(),
        client_created_at: Some(submission.client_created_at.clone()),
    };
    let turn = prepare_remote_turn(&input).await?;
    persist_turn_and_finish_submission(app, state, turn.clone(), submission).await?;
    Ok(turn)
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
    let mut outbox = read_outbox(&path)?;
    let entry = find_entry_mut(&mut outbox, &input.session_id, &input.turn_id)?;
    if let Some(existing) = &entry.runtime_binding {
        if existing != &input {
            return Err(conflict(
                "Runtime binding cannot change after execution starts.",
            ));
        }
    } else {
        entry.runtime_binding = Some(input);
        entry.stage = "runtime_bound".to_string();
        entry.updated_at = now();
        write_outbox(&path, &mut outbox)?;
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
        let outbox = read_outbox(&outbox_path(&app)?)?;
        find_entry(&outbox, &input.session_id, &input.turn_id)?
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
        let outbox = read_outbox(&outbox_path(app)?)?;
        find_entry(&outbox, session_id, turn_id)?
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
    let outbox = read_outbox(&outbox_path(&app)?)?;
    outbox
        .entries
        .into_iter()
        .filter(|entry| !matches!(entry.stage.as_str(), "completed" | "failed"))
        .map(|entry| serde_json::to_value(entry).map_err(|_| invalid_response()))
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
    if let Some(request) = entry.pending_completion {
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
    if refreshed_entry.runtime_binding.is_some() {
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
    let outbox = read_outbox(&outbox_path(app)?)?;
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
    let mut outbox = read_outbox(&path)?;
    let entry = find_entry_mut(&mut outbox, &input.session_id, &input.turn_id)?;
    validate_output(&entry.turn, entry.runtime_binding.as_ref(), &input.output)?;
    let attempt_id = entry
        .turn
        .execution_attempt_id
        .clone()
        .ok_or_else(|| conflict("The local turn has not been claimed."))?;
    let request = ServerCompleteRequest {
        device_id: metadata.device_id,
        execution_attempt_id: attempt_id,
        completion_event_id: input.completion_event_id.clone(),
        packet_sha256: entry.turn.packet_sha256.clone(),
        compiled_messages_sha256: entry.turn.compiled_messages_sha256.clone(),
        execution_profile_sha256: entry.turn.execution_profile_sha256.clone(),
        output: input.output.clone(),
    };
    if let Some(existing) = &entry.pending_completion {
        if existing != &request {
            return Err(conflict(
                "A different completion is already waiting for acknowledgement.",
            ));
        }
    } else {
        entry.pending_completion = Some(request.clone());
    }
    entry.stage = "completion_pending".to_string();
    entry.updated_at = now();
    write_outbox(&path, &mut outbox)?;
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
    let mut outbox = read_outbox(&path)?;
    upsert_turn(&mut outbox, turn)?;
    write_outbox(&path, &mut outbox)
}

async fn persist_turn_and_finish_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    turn: DesktopLocalTurn,
    submission: &SubmissionIntent,
) -> Result<(), AppError> {
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path)?;
    finish_submission(&mut outbox, turn, submission)?;
    write_outbox(&path, &mut outbox)
}

async fn finish_managed_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    submission: &SubmissionIntent,
) -> Result<(), AppError> {
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path)?;
    finish_managed_submission_in_outbox(&mut outbox, submission)?;
    write_outbox(&path, &mut outbox)
}

fn finish_managed_submission_in_outbox(
    outbox: &mut ConversationOutbox,
    submission: &SubmissionIntent,
) -> Result<(), AppError> {
    if !outbox
        .managed_submissions
        .iter()
        .any(|candidate| candidate == submission)
    {
        return Err(conflict(
            "Durable managed-message intent changed before the server acknowledged it.",
        ));
    }
    outbox
        .managed_submissions
        .retain(|candidate| candidate != submission);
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
        .any(|candidate| candidate == submission)
    {
        return Err(conflict(
            "Durable submission intent changed before the server acknowledged it.",
        ));
    }
    upsert_turn(outbox, turn)?;
    outbox
        .submissions
        .retain(|candidate| candidate != submission);
    Ok(())
}

fn upsert_turn(outbox: &mut ConversationOutbox, turn: DesktopLocalTurn) -> Result<(), AppError> {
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
        entry.turn = turn;
        entry.updated_at = now();
    } else {
        outbox.entries.push(OutboxEntry {
            session_id: turn.session_id.clone(),
            turn_id: turn.id.clone(),
            client_event_id: turn.client_event_id.clone(),
            stage,
            turn,
            runtime_binding: None,
            pending_completion: None,
            updated_at: now(),
        });
    }
    Ok(())
}

async fn stage_submission(
    app: &AppHandle,
    state: &ConversationOutboxState,
    input: SubmitTurnInput,
) -> Result<SubmissionIntent, AppError> {
    let prepared = validate_prepare_input(PrepareTurnInput {
        session_id: input.session_id,
        client_event_id: uuid::Uuid::new_v4().to_string(),
        text: input.text,
        client_created_at: Some(input.client_created_at.unwrap_or_else(now)),
    })?;
    let _guard = state.io.lock().await;
    let path = outbox_path(app)?;
    let mut outbox = read_outbox(&path)?;
    let submission = insert_or_reuse_submission(
        &mut outbox,
        SubmissionIntent {
            session_id: prepared.session_id,
            client_event_id: prepared.client_event_id,
            text: prepared.text,
            client_created_at: prepared.client_created_at.ok_or_else(invalid_response)?,
            updated_at: now(),
        },
    )?;
    write_outbox(&path, &mut outbox)?;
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
    let mut outbox = read_outbox(&path)?;
    let submission = insert_or_reuse_managed_submission(
        &mut outbox,
        SubmissionIntent {
            session_id: prepared.session_id,
            client_event_id: prepared.client_event_id,
            text: prepared.text,
            client_created_at: prepared.client_created_at.ok_or_else(invalid_response)?,
            updated_at: now(),
        },
    )?;
    write_outbox(&path, &mut outbox)?;
    Ok(submission)
}

fn validate_managed_submit_input(mut input: SubmitTurnInput) -> Result<PrepareTurnInput, AppError> {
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
    Ok(PrepareTurnInput {
        session_id: input.session_id,
        client_event_id: uuid::Uuid::new_v4().to_string(),
        text: input.text,
        client_created_at: Some(client_created_at),
    })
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
        if existing.text == candidate.text {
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
        if existing.text == candidate.text {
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
    if turn.request_id != submission.client_event_id || !turn.pending {
        return Err(invalid_response());
    }
    require_uuid(&turn.run_id, "run id").map_err(|_| invalid_response())?;
    require_uuid(&turn.context_snapshot_id, "context snapshot id")
        .map_err(|_| invalid_response())?;
    if turn.messages.len() != 2
        || turn.messages[0].role != "user"
        || turn.messages[1].role != "assistant"
        || turn.messages[0].content.as_deref() != Some(submission.text.as_str())
    {
        return Err(invalid_response());
    }
    for message in &turn.messages {
        require_uuid(&message.id, "message id").map_err(|_| invalid_response())?;
        if message.session_id != submission.session_id
            || chrono::DateTime::parse_from_rfc3339(&message.created_at).is_err()
        {
            return Err(invalid_response());
        }
    }
    Ok(())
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

async fn post_data(path: &str, body: Value) -> Result<Value, AppError> {
    post_typed(path, body).await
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

fn read_outbox(path: &Path) -> Result<ConversationOutbox, AppError> {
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
    let outbox = serde_json::from_slice::<ConversationOutbox>(&bytes).map_err(|_| {
        AppError::new(
            "company_os_outbox_invalid",
            "Conversation recovery data is invalid.",
        )
    })?;
    if outbox.version != OUTBOX_VERSION {
        return Err(AppError::new(
            "company_os_outbox_invalid",
            "Conversation recovery data has an unsupported version.",
        ));
    }
    Ok(outbox)
}

fn write_outbox(path: &Path, outbox: &mut ConversationOutbox) -> Result<(), AppError> {
    prune_terminal_entries(outbox);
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
    let bytes = serde_json::to_vec(outbox)
        .map_err(|error| AppError::new("company_os_outbox_unavailable", error.to_string()))?;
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

fn prune_terminal_entries(outbox: &mut ConversationOutbox) {
    let terminal = outbox
        .entries
        .iter()
        .filter(|entry| matches!(entry.stage.as_str(), "completed" | "failed"))
        .count();
    if terminal <= MAX_RETAINED_TERMINAL_ENTRIES {
        return;
    }
    let mut remove = terminal - MAX_RETAINED_TERMINAL_ENTRIES;
    outbox
        .entries
        .sort_by(|left, right| left.updated_at.cmp(&right.updated_at));
    outbox.entries.retain(|entry| {
        if remove > 0 && matches!(entry.stage.as_str(), "completed" | "failed") {
            remove -= 1;
            false
        } else {
            true
        }
    });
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

    fn submission(turn: &DesktopLocalTurn, text: &str) -> SubmissionIntent {
        SubmissionIntent {
            session_id: turn.session_id.clone(),
            client_event_id: turn.client_event_id.clone(),
            text: text.to_string(),
            client_created_at: "2026-07-20T00:00:00.000Z".to_string(),
            updated_at: "2026-07-20T00:00:00.000Z".to_string(),
        }
    }

    fn managed_turn(submission: &SubmissionIntent) -> ManagedConversationTurn {
        ManagedConversationTurn {
            messages: vec![
                CopilotMessage {
                    id: "123e4567-e89b-42d3-a456-426614174080".to_string(),
                    session_id: submission.session_id.clone(),
                    role: "user".to_string(),
                    content: Some(submission.text.clone()),
                    status: Some("active".to_string()),
                    revision: Some(1),
                    created_at: "2026-07-20T00:00:00.000Z".to_string(),
                },
                CopilotMessage {
                    id: "123e4567-e89b-42d3-a456-426614174081".to_string(),
                    session_id: submission.session_id.clone(),
                    role: "assistant".to_string(),
                    content: Some("Working on it...".to_string()),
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
        let turn = turn();
        let mut outbox = ConversationOutbox {
            version: OUTBOX_VERSION.to_string(),
            managed_submissions: Vec::new(),
            submissions: Vec::new(),
            entries: vec![OutboxEntry {
                session_id: turn.session_id.clone(),
                turn_id: turn.id.clone(),
                client_event_id: turn.client_event_id.clone(),
                stage: "running".to_string(),
                turn,
                runtime_binding: None,
                pending_completion: None,
                updated_at: now(),
            }],
        };
        write_outbox(&path, &mut outbox).expect("atomic write");
        let loaded = read_outbox(&path).expect("read back");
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
    fn managed_submission_reuses_request_identity_and_never_enters_local_turn_entries() {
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

        let result = managed_turn(&original);
        validate_managed_turn(&result, &original).expect("canonical managed result");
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
    fn managed_input_matches_the_server_utf16_text_limit() {
        let accepted = validate_managed_submit_input(SubmitTurnInput {
            session_id: "123e4567-e89b-42d3-a456-426614174000".to_string(),
            text: "界".repeat(MAX_MANAGED_TEXT_UNITS),
            client_created_at: Some("2026-07-24T00:00:00.000Z".to_string()),
        })
        .expect("8,000 server text units remain valid independent of UTF-8 byte length");
        assert_eq!(accepted.text.encode_utf16().count(), MAX_MANAGED_TEXT_UNITS);

        let rejected = validate_managed_submit_input(SubmitTurnInput {
            session_id: "123e4567-e89b-42d3-a456-426614174000".to_string(),
            text: "界".repeat(MAX_MANAGED_TEXT_UNITS + 1),
            client_created_at: None,
        })
        .expect_err("8,001 server text units must fail locally");
        assert_eq!(rejected.code, "company_os_bad_request");
    }

    #[test]
    fn legacy_outbox_without_submissions_remains_readable() {
        let legacy = serde_json::json!({
            "version": OUTBOX_VERSION,
            "entries": [],
        });
        let parsed: ConversationOutbox =
            serde_json::from_value(legacy).expect("backward-compatible outbox");
        assert!(parsed.managed_submissions.is_empty());
        assert!(parsed.submissions.is_empty());
    }
}
