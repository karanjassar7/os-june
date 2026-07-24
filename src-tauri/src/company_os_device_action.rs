//! Lease-bound desktop execution for approved server-owned device actions.
//!
//! The server remains the execution authority. This client can only poll while
//! the exact C7.1 presence fence is live, claim one approved transcription
//! action, ask the user to select one audio file, upload that file through the
//! existing governed transcription route, and settle the exact durable action.

use crate::company_os;
use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tauri::Manager;
use tauri_plugin_dialog::DialogExt;
use tokio::{io::AsyncReadExt, sync::watch};
use uuid::Uuid;
use zeroize::Zeroizing;

pub(crate) const ACTION_POLL_CADENCE: Duration = Duration::from_secs(5);
const ACTION_KIND: &str = "audio.capture_upload.server_transcription";
const SELECTION_MODE: &str = "user_selected_audio_file";
const NEXT_ACTION_PATH: &str = "/api/ext/v2/device-actions/next";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const SAFE_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_CLAIM_TTL: Duration = Duration::from_secs(90);
const MAX_AUDIO_BYTES: u64 = 8 * 1_024 * 1_024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveDeviceActionFence {
    pub process_owner_id: Uuid,
    pub lease_generation: u64,
    pub manifest_digest: &'static str,
    pub device_id: Uuid,
    pub token_prefix: String,
    pub expires_at: Instant,
}

impl LiveDeviceActionFence {
    fn same_authority(&self, other: &Self) -> bool {
        self.process_owner_id == other.process_owner_id
            && self.lease_generation == other.lease_generation
            && self.manifest_digest == other.manifest_digest
            && self.device_id == other.device_id
            && self.token_prefix == other.token_prefix
    }
}

#[derive(Debug)]
pub(crate) enum DeviceActionPoll {
    Idle,
    Claimed(Box<ClaimedDeviceAction>),
    Suppressed(Uuid),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeviceActionExecutionOutcome {
    Settled,
    Abandoned(Uuid),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActionClientError {
    AuthTerminal,
    FenceTerminal,
    Contract,
    Retryable,
}

#[derive(Debug, Clone)]
pub(crate) struct ClaimedDeviceAction {
    action: DeviceActionDto,
    fence: LiveDeviceActionFence,
    claim_deadline: Instant,
}

impl ClaimedDeviceAction {
    fn action_id(&self) -> Uuid {
        self.action.action_id
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeviceActionPayload {
    device_id: Uuid,
    selection_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<String>,
    max_audio_seconds: u16,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum DeviceActionStatus {
    Prepared,
    Pending,
    Claimed,
    Completed,
    Failed,
    Expired,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeviceActionClaim {
    process_owner_id: Uuid,
    lease_generation: u64,
    manifest_digest: String,
    claim_generation: u64,
    claimed_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeviceActionDto {
    action_id: Uuid,
    action_kind: String,
    payload: DeviceActionPayload,
    payload_digest: String,
    status: DeviceActionStatus,
    transcription_idempotency_key: Uuid,
    claim: Option<DeviceActionClaim>,
    transcription_invocation_id: Option<Uuid>,
    transcript_digest: Option<String>,
    failure_code: Option<DeviceActionFailureCode>,
    requested_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DeviceActionFailureCode {
    UserCancelled,
    AudioUnavailable,
    UploadFailed,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuccessEnvelope<T> {
    data: T,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NextActionData {
    action: Option<DeviceActionDto>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionData {
    action: DeviceActionDto,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ActionFenceRequest<'a> {
    process_owner_id: Uuid,
    lease_generation: u64,
    manifest_digest: &'a str,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ClaimActionRequest<'a> {
    process_owner_id: Uuid,
    lease_generation: u64,
    manifest_digest: &'a str,
    payload_digest: &'a str,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct CompleteActionRequest<'a> {
    process_owner_id: Uuid,
    lease_generation: u64,
    manifest_digest: &'a str,
    payload_digest: &'a str,
    claim_generation: u64,
    transcription_invocation_id: Uuid,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct FailActionRequest<'a> {
    process_owner_id: Uuid,
    lease_generation: u64,
    manifest_digest: &'a str,
    payload_digest: &'a str,
    claim_generation: u64,
    failure_code: DeviceActionFailureCode,
}

#[derive(Debug)]
struct SelectedAudio {
    bytes: Vec<u8>,
    filename: String,
    mime_type: &'static str,
}

pub(crate) fn live_fence_matches(
    receiver: &watch::Receiver<Option<LiveDeviceActionFence>>,
    expected: &LiveDeviceActionFence,
) -> bool {
    receiver.borrow().as_ref().is_some_and(|current| {
        current.same_authority(expected) && Instant::now() < current.expires_at
    })
}

pub(crate) async fn poll_and_claim_if_live(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    fence_receiver: &watch::Receiver<Option<LiveDeviceActionFence>>,
    suppressed_action_id: Option<Uuid>,
) -> Result<DeviceActionPoll, ActionClientError> {
    let fence = fence_receiver
        .borrow()
        .as_ref()
        .filter(|fence| Instant::now() < fence.expires_at)
        .cloned()
        .ok_or(ActionClientError::FenceTerminal)?;
    let candidate = next_action(client, base_url, token, &fence).await?;
    let Some(candidate) = candidate else {
        return Ok(DeviceActionPoll::Idle);
    };
    validate_action(&candidate, fence.device_id)?;
    if suppressed_action_id == Some(candidate.action_id) {
        return Ok(DeviceActionPoll::Suppressed(candidate.action_id));
    }
    if candidate.status == DeviceActionStatus::Claimed
        && candidate
            .claim
            .as_ref()
            .is_some_and(|claim| claim_matches_fence(claim, &fence))
    {
        // A response may have been lost after a previous claim. With no
        // in-memory selected file or upload state, reopening the picker would
        // risk an unintended duplicate. Let the server expire/recover it.
        return Ok(DeviceActionPoll::Suppressed(candidate.action_id));
    }
    if !matches!(
        candidate.status,
        DeviceActionStatus::Pending | DeviceActionStatus::Claimed
    ) {
        return Err(ActionClientError::Contract);
    }

    let operation_started = Instant::now();
    let request = ClaimActionRequest {
        process_owner_id: fence.process_owner_id,
        lease_generation: fence.lease_generation,
        manifest_digest: fence.manifest_digest,
        payload_digest: &candidate.payload_digest,
    };
    let path = format!("/api/ext/v2/device-actions/{}/claim", candidate.action_id);
    let claimed =
        post_action_with_one_safe_retry(client, base_url, token, &path, &request, fence.expires_at)
            .await?;
    let claim_deadline = validate_claim_response(&candidate, &claimed, &fence, operation_started)?;
    Ok(DeviceActionPoll::Claimed(Box::new(ClaimedDeviceAction {
        action: claimed,
        fence,
        claim_deadline,
    })))
}

pub(crate) async fn execute_claimed_action(
    app: tauri::AppHandle,
    client: &reqwest::Client,
    base_url: &str,
    token: Zeroizing<String>,
    claimed: ClaimedDeviceAction,
    fence_receiver: watch::Receiver<Option<LiveDeviceActionFence>>,
) -> DeviceActionExecutionOutcome {
    let action_id = claimed.action_id();
    if !live_fence_matches(&fence_receiver, &claimed.fence)
        || Instant::now() >= claimed.claim_deadline
    {
        return DeviceActionExecutionOutcome::Abandoned(action_id);
    }

    let selection = pick_one_audio_file(&app).await;
    let selected = match selection {
        Ok(Some(path)) => match read_selected_audio(&path).await {
            Ok(audio) => audio,
            Err(()) => {
                return settle_failure(
                    client,
                    base_url,
                    &token,
                    &claimed,
                    &fence_receiver,
                    DeviceActionFailureCode::AudioUnavailable,
                )
                .await;
            }
        },
        Ok(None) => {
            return settle_failure(
                client,
                base_url,
                &token,
                &claimed,
                &fence_receiver,
                DeviceActionFailureCode::UserCancelled,
            )
            .await;
        }
        Err(()) => {
            return settle_failure(
                client,
                base_url,
                &token,
                &claimed,
                &fence_receiver,
                DeviceActionFailureCode::AudioUnavailable,
            )
            .await;
        }
    };

    if !action_authority_is_live(&token, &claimed, &fence_receiver).await {
        return DeviceActionExecutionOutcome::Abandoned(action_id);
    }
    let transcription = match transcribe_with_one_safe_retry(
        client,
        base_url,
        &token,
        &claimed,
        &fence_receiver,
        &selected,
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            return settle_failure(
                client,
                base_url,
                &token,
                &claimed,
                &fence_receiver,
                DeviceActionFailureCode::UploadFailed,
            )
            .await;
        }
    };
    let invocation_id = match Uuid::parse_str(&transcription.invocation_id) {
        Ok(invocation_id) => invocation_id,
        Err(_) => {
            return settle_failure(
                client,
                base_url,
                &token,
                &claimed,
                &fence_receiver,
                DeviceActionFailureCode::UploadFailed,
            )
            .await;
        }
    };
    if !action_authority_is_live(&token, &claimed, &fence_receiver).await {
        return DeviceActionExecutionOutcome::Abandoned(action_id);
    }
    let Some(claim) = claimed.action.claim.as_ref() else {
        return DeviceActionExecutionOutcome::Abandoned(action_id);
    };
    let request = CompleteActionRequest {
        process_owner_id: claimed.fence.process_owner_id,
        lease_generation: claimed.fence.lease_generation,
        manifest_digest: claimed.fence.manifest_digest,
        payload_digest: &claimed.action.payload_digest,
        claim_generation: claim.claim_generation,
        transcription_invocation_id: invocation_id,
    };
    let path = format!("/api/ext/v2/device-actions/{action_id}/complete");
    match post_action_with_one_safe_retry(
        client,
        base_url,
        &token,
        &path,
        &request,
        claimed.claim_deadline,
    )
    .await
    .and_then(|completed| validate_completed_action(&claimed.action, completed, invocation_id))
    {
        Ok(()) => DeviceActionExecutionOutcome::Settled,
        Err(_) => DeviceActionExecutionOutcome::Abandoned(action_id),
    }
}

async fn settle_failure(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    claimed: &ClaimedDeviceAction,
    fence_receiver: &watch::Receiver<Option<LiveDeviceActionFence>>,
    failure_code: DeviceActionFailureCode,
) -> DeviceActionExecutionOutcome {
    let action_id = claimed.action_id();
    if !action_authority_is_live(token, claimed, fence_receiver).await {
        return DeviceActionExecutionOutcome::Abandoned(action_id);
    }
    let Some(claim) = claimed.action.claim.as_ref() else {
        return DeviceActionExecutionOutcome::Abandoned(action_id);
    };
    let request = FailActionRequest {
        process_owner_id: claimed.fence.process_owner_id,
        lease_generation: claimed.fence.lease_generation,
        manifest_digest: claimed.fence.manifest_digest,
        payload_digest: &claimed.action.payload_digest,
        claim_generation: claim.claim_generation,
        failure_code,
    };
    let path = format!("/api/ext/v2/device-actions/{action_id}/fail");
    match post_action_with_one_safe_retry(
        client,
        base_url,
        token,
        &path,
        &request,
        claimed.claim_deadline,
    )
    .await
    .and_then(|failed| validate_failed_action(&claimed.action, failed, failure_code))
    {
        Ok(()) => DeviceActionExecutionOutcome::Settled,
        Err(_) => DeviceActionExecutionOutcome::Abandoned(action_id),
    }
}

async fn action_authority_is_live(
    token: &str,
    claimed: &ClaimedDeviceAction,
    fence_receiver: &watch::Receiver<Option<LiveDeviceActionFence>>,
) -> bool {
    if Instant::now() >= claimed.claim_deadline
        || !live_fence_matches(fence_receiver, &claimed.fence)
    {
        return false;
    }
    matches!(
        company_os::conversation_credential().await,
        Ok((current_token, metadata))
            if current_token.as_str() == token
                && metadata.token_prefix == claimed.fence.token_prefix
                && metadata.device_id == claimed.fence.device_id.to_string()
    )
}

async fn next_action(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    fence: &LiveDeviceActionFence,
) -> Result<Option<DeviceActionDto>, ActionClientError> {
    if base_url.is_empty() || Instant::now() >= fence.expires_at {
        return Err(ActionClientError::FenceTerminal);
    }
    let response = client
        .get(format!(
            "{}{NEXT_ACTION_PATH}",
            base_url.trim_end_matches('/')
        ))
        .query(&ActionFenceRequest {
            process_owner_id: fence.process_owner_id,
            lease_generation: fence.lease_generation,
            manifest_digest: fence.manifest_digest,
        })
        .timeout(REQUEST_TIMEOUT.min(fence.expires_at.saturating_duration_since(Instant::now())))
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CACHE_CONTROL, "no-store")
        .send()
        .await
        .map_err(|_| ActionClientError::Retryable)?;
    parse_response::<NextActionData>(response)
        .await
        .map(|data| data.action)
}

async fn post_action_with_one_safe_retry<B: Serialize + ?Sized>(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    path: &str,
    body: &B,
    deadline: Instant,
) -> Result<DeviceActionDto, ActionClientError> {
    let body = serde_json::to_vec(body).map_err(|_| ActionClientError::Contract)?;
    for attempt in 0..2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ActionClientError::FenceTerminal);
        }
        match send_action_json_once(client, base_url, token, path, &body, remaining).await {
            Ok(action) => return Ok(action),
            Err(ActionClientError::Retryable) if attempt == 0 && remaining > SAFE_RETRY_DELAY => {
                tokio::time::sleep(SAFE_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("bounded action callback retry loop")
}

async fn send_action_json_once(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    path: &str,
    body: &[u8],
    remaining: Duration,
) -> Result<DeviceActionDto, ActionClientError> {
    if base_url.is_empty() {
        return Err(ActionClientError::Contract);
    }
    let response = client
        .request(
            Method::POST,
            format!("{}{}", base_url.trim_end_matches('/'), path),
        )
        .timeout(REQUEST_TIMEOUT.min(remaining))
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_vec())
        .send()
        .await
        .map_err(|_| ActionClientError::Retryable)?;
    parse_response::<ActionData>(response)
        .await
        .map(|data| data.action)
}

async fn parse_response<T: DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, ActionClientError> {
    let status = response.status();
    if status.is_success() {
        return response
            .json::<SuccessEnvelope<T>>()
            .await
            .map(|envelope| envelope.data)
            .map_err(|_| ActionClientError::Contract);
    }
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(ActionClientError::AuthTerminal),
        StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY => {
            Err(ActionClientError::FenceTerminal)
        }
        StatusCode::TOO_MANY_REQUESTS => Err(ActionClientError::Retryable),
        status if status.is_server_error() => Err(ActionClientError::Retryable),
        _ => Err(ActionClientError::Contract),
    }
}

fn validate_action(
    action: &DeviceActionDto,
    expected_device_id: Uuid,
) -> Result<(), ActionClientError> {
    if action.action_kind != ACTION_KIND
        || action.payload.device_id != expected_device_id
        || action.payload.selection_mode != SELECTION_MODE
        || action.payload.max_audio_seconds != 900
        || action.payload.language.as_ref().is_some_and(|language| {
            language.trim() != language || language.is_empty() || language.chars().count() > 32
        })
        || action.payload.context.as_ref().is_some_and(|context| {
            context.trim() != context || context.is_empty() || context.chars().count() > 2_000
        })
        || !is_sha256_hex(&action.payload_digest)
        || hash_payload(&action.payload) != action.payload_digest
        || action.requested_at >= action.expires_at
        || action.expires_at.signed_duration_since(action.requested_at)
            > chrono::Duration::minutes(10)
    {
        return Err(ActionClientError::Contract);
    }
    if let Some(claim) = &action.claim {
        let claim_ttl = claim.expires_at.signed_duration_since(claim.claimed_at);
        if claim.claim_generation == 0
            || claim.lease_generation == 0
            || !is_manifest_digest(&claim.manifest_digest)
            || claim_ttl <= chrono::Duration::zero()
            || claim_ttl > chrono::Duration::seconds(90)
            || claim.claimed_at < action.requested_at
            || claim.expires_at > action.expires_at
        {
            return Err(ActionClientError::Contract);
        }
    }
    let claim_required = matches!(
        action.status,
        DeviceActionStatus::Claimed | DeviceActionStatus::Completed | DeviceActionStatus::Failed
    );
    let claim_forbidden = matches!(
        action.status,
        DeviceActionStatus::Prepared | DeviceActionStatus::Pending
    );
    if (claim_required && action.claim.is_none()) || (claim_forbidden && action.claim.is_some()) {
        return Err(ActionClientError::Contract);
    }
    let completed = action.status == DeviceActionStatus::Completed;
    let has_valid_transcription = action.transcription_invocation_id.is_some()
        && action
            .transcript_digest
            .as_ref()
            .is_some_and(|digest| is_sha256_hex(digest));
    if (completed && !has_valid_transcription)
        || (!completed
            && (action.transcription_invocation_id.is_some() || action.transcript_digest.is_some()))
    {
        return Err(ActionClientError::Contract);
    }
    let failed = action.status == DeviceActionStatus::Failed;
    if failed != action.failure_code.is_some() {
        return Err(ActionClientError::Contract);
    }
    let terminal = matches!(
        action.status,
        DeviceActionStatus::Completed | DeviceActionStatus::Failed | DeviceActionStatus::Expired
    );
    if terminal != action.finished_at.is_some() {
        return Err(ActionClientError::Contract);
    }
    if action
        .finished_at
        .is_some_and(|finished_at| finished_at < action.requested_at)
    {
        return Err(ActionClientError::Contract);
    }
    Ok(())
}

fn validate_claim_response(
    candidate: &DeviceActionDto,
    claimed: &DeviceActionDto,
    fence: &LiveDeviceActionFence,
    operation_started: Instant,
) -> Result<Instant, ActionClientError> {
    validate_action(claimed, fence.device_id)?;
    if !same_action_identity(candidate, claimed) || claimed.status != DeviceActionStatus::Claimed {
        return Err(ActionClientError::Contract);
    }
    let claim = claimed.claim.as_ref().ok_or(ActionClientError::Contract)?;
    if !claim_matches_fence(claim, fence) {
        return Err(ActionClientError::FenceTerminal);
    }
    if let Some(previous) = &candidate.claim {
        if claim.claim_generation <= previous.claim_generation {
            return Err(ActionClientError::FenceTerminal);
        }
    }
    let claim_ttl = claim
        .expires_at
        .signed_duration_since(claim.claimed_at)
        .to_std()
        .map_err(|_| ActionClientError::Contract)?;
    if claim_ttl.is_zero() || claim_ttl > MAX_CLAIM_TTL || operation_started.elapsed() >= claim_ttl
    {
        return Err(ActionClientError::FenceTerminal);
    }
    Ok((operation_started + claim_ttl).min(fence.expires_at))
}

fn validate_completed_action(
    original: &DeviceActionDto,
    completed: DeviceActionDto,
    invocation_id: Uuid,
) -> Result<(), ActionClientError> {
    validate_action(&completed, original.payload.device_id)?;
    if !same_action_identity(original, &completed)
        || completed.status != DeviceActionStatus::Completed
        || completed.transcription_invocation_id != Some(invocation_id)
        || completed.claim != original.claim
    {
        return Err(ActionClientError::Contract);
    }
    Ok(())
}

fn validate_failed_action(
    original: &DeviceActionDto,
    failed: DeviceActionDto,
    failure_code: DeviceActionFailureCode,
) -> Result<(), ActionClientError> {
    validate_action(&failed, original.payload.device_id)?;
    if !same_action_identity(original, &failed)
        || failed.status != DeviceActionStatus::Failed
        || failed.failure_code != Some(failure_code)
        || failed.claim != original.claim
    {
        return Err(ActionClientError::Contract);
    }
    Ok(())
}

fn same_action_identity(left: &DeviceActionDto, right: &DeviceActionDto) -> bool {
    left.action_id == right.action_id
        && left.action_kind == right.action_kind
        && left.payload == right.payload
        && left.payload_digest == right.payload_digest
        && left.transcription_idempotency_key == right.transcription_idempotency_key
        && left.requested_at == right.requested_at
        && left.expires_at == right.expires_at
}

fn claim_matches_fence(claim: &DeviceActionClaim, fence: &LiveDeviceActionFence) -> bool {
    claim.process_owner_id == fence.process_owner_id
        && claim.lease_generation == fence.lease_generation
        && claim.manifest_digest == fence.manifest_digest
}

fn hash_payload(payload: &DeviceActionPayload) -> String {
    let value = serde_json::to_value(payload).expect("device action payload is serializable");
    let mut canonical = String::new();
    canonicalize_json(&value, &mut canonical);
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

fn canonicalize_json(value: &serde_json::Value, output: &mut String) {
    match value {
        serde_json::Value::Null => output.push_str("null"),
        serde_json::Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
        serde_json::Value::Number(value) => output.push_str(&value.to_string()),
        serde_json::Value::String(value) => {
            output.push_str(&serde_json::to_string(value).expect("JSON string is serializable"));
        }
        serde_json::Value::Array(values) => {
            output.push('[');
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                canonicalize_json(value, output);
            }
            output.push(']');
        }
        serde_json::Value::Object(values) => {
            output.push('{');
            let mut keys = values.keys().collect::<Vec<_>>();
            keys.sort();
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                output.push_str(&serde_json::to_string(key).expect("JSON key is serializable"));
                output.push(':');
                canonicalize_json(&values[key], output);
            }
            output.push('}');
        }
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_manifest_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(is_sha256_hex)
}

async fn pick_one_audio_file(app: &tauri::AppHandle) -> Result<Option<PathBuf>, ()> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
    app.dialog()
        .file()
        .set_title("Choose one audio file for Company OS")
        .add_filter(
            "Audio",
            &[
                "wav", "mp3", "flac", "m4a", "mp4", "ogg", "oga", "opus", "webm",
            ],
        )
        .pick_file(move |selection| {
            let path = selection.and_then(|selection| selection.into_path().ok());
            let _ = sender.send(path);
        });
    receiver.await.map_err(|_| ())
}

async fn read_selected_audio(path: &Path) -> Result<SelectedAudio, ()> {
    let link_metadata = tokio::fs::symlink_metadata(path).await.map_err(|_| ())?;
    if link_metadata.file_type().is_symlink() || !link_metadata.is_file() {
        return Err(());
    }
    let mime_type = mime_type_for_path(path).ok_or(())?;
    let filename = path
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty() && value.chars().count() <= 240)
        .ok_or(())?
        .to_string();
    let file = tokio::fs::File::open(path).await.map_err(|_| ())?;
    let metadata = file.metadata().await.map_err(|_| ())?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_AUDIO_BYTES {
        return Err(());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_AUDIO_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| ())?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_AUDIO_BYTES {
        return Err(());
    }
    Ok(SelectedAudio {
        bytes,
        filename,
        mime_type,
    })
}

fn mime_type_for_path(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "wav" => Some("audio/wav"),
        "mp3" => Some("audio/mpeg"),
        "flac" => Some("audio/flac"),
        "m4a" => Some("audio/x-m4a"),
        "mp4" => Some("audio/mp4"),
        "ogg" | "oga" | "opus" => Some("audio/ogg"),
        "webm" => Some("audio/webm"),
        _ => None,
    }
}

async fn transcribe_with_one_safe_retry(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    claimed: &ClaimedDeviceAction,
    fence_receiver: &watch::Receiver<Option<LiveDeviceActionFence>>,
    selected: &SelectedAudio,
) -> Result<company_os::TranscriptionResult, ()> {
    let idempotency_key = claimed.action.transcription_idempotency_key.to_string();
    for attempt in 0..2 {
        if !live_fence_matches(fence_receiver, &claimed.fence)
            || Instant::now() >= claimed.claim_deadline
        {
            return Err(());
        }
        let remaining = claimed
            .claim_deadline
            .saturating_duration_since(Instant::now());
        let request = company_os::transcribe_audio_at(
            client,
            base_url,
            token,
            selected.bytes.clone(),
            &selected.filename,
            selected.mime_type,
            claimed.action.payload.language.as_deref(),
            claimed.action.payload.context.as_deref(),
            &idempotency_key,
        );
        let result = tokio::time::timeout(remaining, request)
            .await
            .map_err(|_| ())?;
        match result {
            Ok(result) => return Ok(result),
            Err(error)
                if attempt == 0
                    && error.code == "company_os_unavailable"
                    && remaining > SAFE_RETRY_DELAY =>
            {
                tokio::time::sleep(SAFE_RETRY_DELAY).await;
            }
            Err(_) => return Err(()),
        }
    }
    unreachable!("bounded transcription retry loop")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::VecDeque;
    use tokio::{io::AsyncWriteExt, net::TcpListener, sync::mpsc};

    const TOKEN: &str = "coext_test-token-that-is-long-enough";
    const DEVICE: &str = "22222222-2222-4222-8222-222222222222";
    const OWNER: &str = "33333333-3333-4333-8333-333333333333";
    const ACTION: &str = "11111111-1111-4111-8111-111111111111";
    const INVOCATION: &str = "44444444-4444-4444-8444-444444444444";
    const IDEMPOTENCY: &str = "55555555-5555-4555-8555-555555555555";
    const MANIFEST: &str =
        "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[derive(Clone)]
    struct ResponseSpec {
        status: &'static str,
        body: serde_json::Value,
    }

    fn payload() -> DeviceActionPayload {
        DeviceActionPayload {
            device_id: Uuid::parse_str(DEVICE).unwrap(),
            selection_mode: SELECTION_MODE.to_string(),
            language: Some("en".to_string()),
            context: Some("Quarterly customer review".to_string()),
            max_audio_seconds: 900,
        }
    }

    fn action(status: DeviceActionStatus, claim: Option<DeviceActionClaim>) -> DeviceActionDto {
        let payload = payload();
        DeviceActionDto {
            action_id: Uuid::parse_str(ACTION).unwrap(),
            action_kind: ACTION_KIND.to_string(),
            payload_digest: hash_payload(&payload),
            payload,
            status,
            transcription_idempotency_key: Uuid::parse_str(IDEMPOTENCY).unwrap(),
            claim,
            transcription_invocation_id: None,
            transcript_digest: None,
            failure_code: None,
            requested_at: DateTime::parse_from_rfc3339("2026-07-24T02:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            expires_at: DateTime::parse_from_rfc3339("2026-07-24T02:10:00Z")
                .unwrap()
                .with_timezone(&Utc),
            finished_at: None,
        }
    }

    fn claim(generation: u64) -> DeviceActionClaim {
        DeviceActionClaim {
            process_owner_id: Uuid::parse_str(OWNER).unwrap(),
            lease_generation: 7,
            manifest_digest: MANIFEST.to_string(),
            claim_generation: generation,
            claimed_at: DateTime::parse_from_rfc3339("2026-07-24T02:01:00Z")
                .unwrap()
                .with_timezone(&Utc),
            expires_at: DateTime::parse_from_rfc3339("2026-07-24T02:02:30Z")
                .unwrap()
                .with_timezone(&Utc),
        }
    }

    fn fence() -> LiveDeviceActionFence {
        LiveDeviceActionFence {
            process_owner_id: Uuid::parse_str(OWNER).unwrap(),
            lease_generation: 7,
            manifest_digest: MANIFEST,
            device_id: Uuid::parse_str(DEVICE).unwrap(),
            token_prefix: "coext_test".to_string(),
            expires_at: Instant::now() + Duration::from_secs(90),
        }
    }

    fn action_json(value: &DeviceActionDto) -> serde_json::Value {
        serde_json::to_value(value).unwrap()
    }

    async fn fixture_server(responses: Vec<ResponseSpec>) -> (String, mpsc::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel(responses.len().max(1));
        tokio::spawn(async move {
            let mut responses = VecDeque::from(responses);
            while let Some(spec) = responses.pop_front() {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let count = stream.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..count]);
                    let Some(header_end) =
                        bytes.windows(4).position(|window| window == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&bytes[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if bytes.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
                let _ = tx.send(bytes).await;
                let body = spec.body.to_string();
                let response = format!(
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    spec.status,
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("http://{address}"), rx)
    }

    #[test]
    fn canonical_payload_digest_matches_server_algorithm_and_rejects_drift() {
        let payload = payload();
        assert_eq!(
            hash_payload(&payload),
            "7845f35739a49b6a2cb7e4eb625b6d745159e97fdb2966b132070121d0a392e5"
        );
        let mut pending = action(DeviceActionStatus::Pending, None);
        assert!(validate_action(&pending, Uuid::parse_str(DEVICE).unwrap()).is_ok());
        pending.payload.context = Some("changed".to_string());
        assert_eq!(
            validate_action(&pending, Uuid::parse_str(DEVICE).unwrap()),
            Err(ActionClientError::Contract)
        );
    }

    #[tokio::test]
    async fn no_live_presence_means_no_action_poll_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (_tx, rx) = watch::channel(None);
        assert!(matches!(
            poll_and_claim_if_live(
                &reqwest::Client::new(),
                &format!("http://{address}"),
                TOKEN,
                &rx,
                None,
            )
            .await,
            Err(ActionClientError::FenceTerminal)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn exact_claim_precedes_any_possible_picker_or_upload() {
        let pending = action(DeviceActionStatus::Pending, None);
        let (base_url, mut requests) = fixture_server(vec![
            ResponseSpec {
                status: "200 OK",
                body: json!({"data":{"action":action_json(&pending)}}),
            },
            ResponseSpec {
                status: "409 Conflict",
                body: json!({"error":{"code":"conflict","message":"stale"}}),
            },
        ])
        .await;
        let (_tx, rx) = watch::channel(Some(fence()));
        assert!(matches!(
            poll_and_claim_if_live(&reqwest::Client::new(), &base_url, TOKEN, &rx, None).await,
            Err(ActionClientError::FenceTerminal)
        ));
        let poll = requests.recv().await.unwrap();
        let claim = requests.recv().await.unwrap();
        assert!(String::from_utf8_lossy(&poll).starts_with("GET /api/ext/v2/device-actions/next?"));
        assert!(String::from_utf8_lossy(&claim)
            .starts_with(&format!("POST /api/ext/v2/device-actions/{ACTION}/claim ")));
        assert!(!String::from_utf8_lossy(&poll).contains("voice/transcribe"));
        assert!(!String::from_utf8_lossy(&claim).contains("voice/transcribe"));
    }

    #[tokio::test]
    async fn an_untracked_same_process_claim_is_suppressed_until_server_recovery() {
        let already_claimed = action(DeviceActionStatus::Claimed, Some(claim(1)));
        let (base_url, mut requests) = fixture_server(vec![ResponseSpec {
            status: "200 OK",
            body: json!({"data":{"action":action_json(&already_claimed)}}),
        }])
        .await;
        let (_tx, rx) = watch::channel(Some(fence()));
        assert!(matches!(
            poll_and_claim_if_live(&reqwest::Client::new(), &base_url, TOKEN, &rx, None).await,
            Ok(DeviceActionPoll::Suppressed(action_id))
                if action_id == Uuid::parse_str(ACTION).unwrap()
        ));
        let request = String::from_utf8_lossy(&requests.recv().await.unwrap()).to_string();
        assert!(request.starts_with("GET /api/ext/v2/device-actions/next?"));
        assert!(!request.contains("/claim"));
        assert!(!request.contains("voice/transcribe"));
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn safe_claim_retry_reuses_byte_identical_fences_and_payload_digest() {
        let pending = action(DeviceActionStatus::Pending, None);
        let mut claimed = action(DeviceActionStatus::Claimed, Some(claim(1)));
        claimed.expires_at = pending.expires_at;
        let (base_url, mut requests) = fixture_server(vec![
            ResponseSpec {
                status: "200 OK",
                body: json!({"data":{"action":action_json(&pending)}}),
            },
            ResponseSpec {
                status: "503 Service Unavailable",
                body: json!({"error":{"code":"unavailable","message":"retry"}}),
            },
            ResponseSpec {
                status: "200 OK",
                body: json!({"data":{"action":action_json(&claimed)}}),
            },
        ])
        .await;
        let (_tx, rx) = watch::channel(Some(fence()));
        assert!(matches!(
            poll_and_claim_if_live(&reqwest::Client::new(), &base_url, TOKEN, &rx, None).await,
            Ok(DeviceActionPoll::Claimed(_))
        ));
        requests.recv().await.unwrap();
        let first = requests.recv().await.unwrap();
        let second = requests.recv().await.unwrap();
        let body_one = first
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let body_two = second
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        assert_eq!(&first[body_one..], &second[body_two..]);
    }

    #[tokio::test]
    async fn safe_upload_retry_reuses_exact_idempotency_key_and_audio_bytes() {
        let claimed_action = ClaimedDeviceAction {
            action: action(DeviceActionStatus::Claimed, Some(claim(1))),
            fence: fence(),
            claim_deadline: Instant::now() + Duration::from_secs(20),
        };
        let (base_url, mut requests) = fixture_server(vec![
            ResponseSpec {
                status: "503 Service Unavailable",
                body: json!({"error":{"code":"unavailable","message":"retry"}}),
            },
            ResponseSpec {
                status: "200 OK",
                body: json!({
                    "data": {
                        "invocationId": INVOCATION,
                        "text": "customer issue",
                        "provider": "qualified-fixture"
                    }
                }),
            },
        ])
        .await;
        let (_tx, rx) = watch::channel(Some(claimed_action.fence.clone()));
        let selected = SelectedAudio {
            bytes: b"exact-audio-payload".to_vec(),
            filename: "issue.wav".to_string(),
            mime_type: "audio/wav",
        };
        let result = transcribe_with_one_safe_retry(
            &reqwest::Client::new(),
            &base_url,
            TOKEN,
            &claimed_action,
            &rx,
            &selected,
        )
        .await
        .expect("safe retry should replay through the production route");
        assert_eq!(result.invocation_id, INVOCATION);

        let first = requests.recv().await.unwrap();
        let second = requests.recv().await.unwrap();
        let first_text = String::from_utf8_lossy(&first);
        let second_text = String::from_utf8_lossy(&second);
        for request in [&first_text, &second_text] {
            assert!(request.starts_with("POST /api/ext/v2/voice/transcribe "));
            assert!(request
                .to_ascii_lowercase()
                .contains(&format!("idempotency-key: {IDEMPOTENCY}")));
            assert!(request.contains("exact-audio-payload"));
        }
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn terminal_upload_errors_do_not_retry_or_change_action_identity() {
        for status in ["403 Forbidden", "409 Conflict", "422 Unprocessable Entity"] {
            let claimed_action = ClaimedDeviceAction {
                action: action(DeviceActionStatus::Claimed, Some(claim(1))),
                fence: fence(),
                claim_deadline: Instant::now() + Duration::from_secs(20),
            };
            let (base_url, mut requests) = fixture_server(vec![ResponseSpec {
                status,
                body: json!({"error":{"code":"terminal","message":"stop"}}),
            }])
            .await;
            let (_tx, rx) = watch::channel(Some(claimed_action.fence.clone()));
            let selected = SelectedAudio {
                bytes: b"one-attempt".to_vec(),
                filename: "issue.wav".to_string(),
                mime_type: "audio/wav",
            };
            assert!(transcribe_with_one_safe_retry(
                &reqwest::Client::new(),
                &base_url,
                TOKEN,
                &claimed_action,
                &rx,
                &selected,
            )
            .await
            .is_err());
            let request = String::from_utf8_lossy(&requests.recv().await.unwrap()).to_string();
            assert!(request
                .to_ascii_lowercase()
                .contains(&format!("idempotency-key: {IDEMPOTENCY}")));
            assert!(requests.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn terminal_claim_errors_are_never_blindly_retried() {
        for status in [
            "401 Unauthorized",
            "403 Forbidden",
            "409 Conflict",
            "422 Unprocessable Entity",
        ] {
            let pending = action(DeviceActionStatus::Pending, None);
            let (base_url, mut requests) = fixture_server(vec![
                ResponseSpec {
                    status: "200 OK",
                    body: json!({"data":{"action":action_json(&pending)}}),
                },
                ResponseSpec {
                    status,
                    body: json!({"error":{"code":"terminal","message":"stop"}}),
                },
            ])
            .await;
            let (_tx, rx) = watch::channel(Some(fence()));
            assert!(
                poll_and_claim_if_live(&reqwest::Client::new(), &base_url, TOKEN, &rx, None,)
                    .await
                    .is_err()
            );
            requests.recv().await.unwrap();
            requests.recv().await.unwrap();
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn picker_accepts_only_supported_single_audio_file_types() {
        for (name, mime) in [
            ("clip.wav", "audio/wav"),
            ("clip.mp3", "audio/mpeg"),
            ("clip.flac", "audio/flac"),
            ("clip.m4a", "audio/x-m4a"),
            ("clip.mp4", "audio/mp4"),
            ("clip.ogg", "audio/ogg"),
            ("clip.opus", "audio/ogg"),
            ("clip.webm", "audio/webm"),
        ] {
            assert_eq!(mime_type_for_path(Path::new(name)), Some(mime));
        }
        assert_eq!(mime_type_for_path(Path::new("notes.txt")), None);
        assert_eq!(mime_type_for_path(Path::new("folder")), None);
        let _ = INVOCATION;
    }

    #[tokio::test]
    async fn selected_file_reader_rejects_directories_symlinks_empty_and_oversized_files() {
        let directory = tempfile::tempdir().unwrap();
        assert!(read_selected_audio(directory.path()).await.is_err());

        let empty = directory.path().join("empty.wav");
        tokio::fs::write(&empty, []).await.unwrap();
        assert!(read_selected_audio(&empty).await.is_err());

        let unsupported = directory.path().join("notes.txt");
        tokio::fs::write(&unsupported, b"not audio").await.unwrap();
        assert!(read_selected_audio(&unsupported).await.is_err());

        let oversized = directory.path().join("large.wav");
        let file = std::fs::File::create(&oversized).unwrap();
        file.set_len(MAX_AUDIO_BYTES + 1).unwrap();
        assert!(read_selected_audio(&oversized).await.is_err());

        #[cfg(unix)]
        {
            let actual = directory.path().join("actual.wav");
            tokio::fs::write(&actual, b"audio").await.unwrap();
            let linked = directory.path().join("linked.wav");
            std::os::unix::fs::symlink(&actual, &linked).unwrap();
            assert!(read_selected_audio(&linked).await.is_err());
        }
    }

    #[test]
    fn production_sequence_has_no_local_reasoning_or_pre_claim_picker_wire() {
        let source = include_str!("company_os_device_action.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let presence = include_str!("company_os_presence.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(presence.contains("poll_and_claim_if_live"));
        assert!(presence.contains("DeviceActionPoll::Claimed(claimed)"));
        assert!(presence.contains("execute_claimed_action"));
        assert!(
            source.find("pick_one_audio_file").unwrap()
                < source.find("transcribe_with_one_safe_retry").unwrap()
        );
        for forbidden in [
            "hermes_bridge::",
            "read_dir(",
            "local transcription",
            "local model",
            "provider selection",
        ] {
            assert!(
                !source.contains(forbidden),
                "forbidden local authority: {forbidden}"
            );
        }
    }
}
