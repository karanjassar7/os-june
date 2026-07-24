//! Lease-bound desktop execution for approved server-owned device actions.
//!
//! The server remains the execution authority. This client can only poll while
//! the exact C7.1 presence fence is live, claim one approved transcription
//! action, ask the user to select one audio file, upload that file through the
//! existing governed transcription route, and settle the exact durable action.

use crate::{
    company_os,
    company_os_device_action_runtime::{
        self as action_runtime, selected_audio_binding_sha256, selected_canonical_path_sha256,
        selected_lexical_path_sha256, DeviceActionControl, DeviceActionJournalEntry,
        DeviceActionRuntime, DeviceActionUiPhase, DeviceActionUiStatus, JournalActionIdentity,
        JournalStage, SelectedAudioReference, SelectedFileIdentity, SelectedPathIdentity,
    },
};
use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tauri::Manager;
use tauri_plugin_dialog::DialogExt;
use tokio::{
    io::AsyncReadExt,
    sync::{watch, Mutex},
};
use uuid::Uuid;
use zeroize::Zeroizing;

pub(crate) const ACTION_POLL_CADENCE: Duration = Duration::from_secs(5);
const ACTION_KIND: &str = "audio.capture_upload.server_transcription";
const SELECTION_MODE: &str = "user_selected_audio_file";
const NEXT_ACTION_PATH: &str = "/api/ext/v2/device-actions/next";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const SAFE_RETRY_DELAY: Duration = Duration::from_millis(250);
const CLAIM_RENEWAL_CADENCE: Duration = Duration::from_secs(20);
const CLAIM_RETRY_CADENCE: Duration = Duration::from_secs(2);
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
    pub(crate) fn action_id(&self) -> Uuid {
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
    Indeterminate,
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
    indeterminate_reason: Option<DeviceActionIndeterminateReason>,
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
    RunCancelled,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
enum DeviceActionIndeterminateReason {
    #[serde(rename = "transcription_reserved")]
    Reserved,
    #[serde(rename = "transcription_running")]
    Running,
    #[serde(rename = "transcription_indeterminate")]
    Indeterminate,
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
struct RenewActionRequest<'a> {
    process_owner_id: Uuid,
    lease_generation: u64,
    manifest_digest: &'a str,
    payload_digest: &'a str,
    claim_generation: u64,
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
    path: PathBuf,
    filename: String,
    mime_type: &'static str,
    sha256: String,
    file_identity: Option<SelectedFileIdentity>,
    path_identity: Option<SelectedPathIdentity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedAudioRecoveryError {
    UnboundSelection,
    IdentityChanged,
    ContentChanged,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryFailureDisposition {
    AbandonWithoutExternalEffect,
    SettleUnavailable,
}

fn recovery_failure_disposition(error: SelectedAudioRecoveryError) -> RecoveryFailureDisposition {
    match error {
        SelectedAudioRecoveryError::UnboundSelection
        | SelectedAudioRecoveryError::IdentityChanged
        | SelectedAudioRecoveryError::ContentChanged => {
            RecoveryFailureDisposition::AbandonWithoutExternalEffect
        }
        SelectedAudioRecoveryError::Unavailable => RecoveryFailureDisposition::SettleUnavailable,
    }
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
    recovery_entries: &[DeviceActionJournalEntry],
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
    let recovery = recovery_entries
        .iter()
        .find(|entry| entry.identity.action_id == candidate.action_id);
    if candidate.status == DeviceActionStatus::Claimed
        && candidate.claim.as_ref().is_some_and(|claim| {
            claim_matches_fence(claim, &fence) && claim.expires_at > Utc::now()
        })
        && recovery.is_some_and(|entry| entry.stage.provider_effect_may_exist())
    {
        // A provider request may already have crossed the edge. Do not replay
        // while the same claim remains live; the server either returns the
        // existing invocation or terminalizes it through recovery.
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
    let runtime = app.state::<DeviceActionRuntime>();
    if !live_fence_matches(&fence_receiver, &claimed.fence) {
        return DeviceActionExecutionOutcome::Abandoned(action_id);
    }
    let recovered =
        match action_runtime::record_claimed(&app, &runtime, journal_identity(&claimed.action))
            .await
        {
            Ok(entry) => entry,
            Err(_) => {
                set_action_status(
                    &app,
                    &runtime,
                    DeviceActionUiPhase::Failed,
                    Some(action_id),
                    "Desktop audio recovery could not be saved safely.",
                    false,
                    None,
                );
                return DeviceActionExecutionOutcome::Abandoned(action_id);
            }
        };
    let mut control = match runtime.begin_action(action_id) {
        Some(control) => control,
        None => return DeviceActionExecutionOutcome::Abandoned(action_id),
    };
    if matches!(
        recovered.stage,
        JournalStage::UploadSucceeded
            | JournalStage::Completing
            | JournalStage::AwaitingServerRecovery
    ) {
        set_action_status(
            &app,
            &runtime,
            DeviceActionUiPhase::Recovering,
            Some(action_id),
            "The server is reconciling an earlier desktop transcription attempt.",
            false,
            recovered
                .selected_audio
                .as_ref()
                .map(|audio| audio.file_name.clone()),
        );
        runtime.finish_action(action_id);
        return DeviceActionExecutionOutcome::Abandoned(action_id);
    }
    let claimed = Arc::new(Mutex::new(claimed));
    let work = perform_claimed_action(
        &app,
        &runtime,
        client,
        base_url,
        &token,
        Arc::clone(&claimed),
        fence_receiver.clone(),
        &mut control,
        recovered,
    );
    let renewal = renew_claim_until_failure(client, base_url, Arc::clone(&claimed), fence_receiver);
    tokio::pin!(work);
    tokio::pin!(renewal);
    let outcome = tokio::select! {
        outcome = &mut work => outcome,
        _ = &mut renewal => {
            let _ = action_runtime::record_stage(
                &app,
                &runtime,
                action_id,
                JournalStage::AwaitingServerRecovery,
                None,
            ).await;
            set_action_status(
                &app,
                &runtime,
                DeviceActionUiPhase::AuthorityLost,
                Some(action_id),
                "This Mac lost authority while the audio action was active. The server will recover it safely.",
                false,
                None,
            );
            DeviceActionExecutionOutcome::Abandoned(action_id)
        }
    };
    runtime.finish_action(action_id);
    outcome
}

async fn renew_claim_until_failure(
    client: &reqwest::Client,
    base_url: &str,
    claimed: Arc<Mutex<ClaimedDeviceAction>>,
    mut fence_receiver: watch::Receiver<Option<LiveDeviceActionFence>>,
) {
    let mut delay = CLAIM_RENEWAL_CADENCE;
    loop {
        let expected_fence = claimed.lock().await.fence.clone();
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            changed = fence_receiver.changed() => {
                if changed.is_err() || !live_fence_matches(&fence_receiver, &expected_fence) {
                    return;
                }
                continue;
            }
        }

        let snapshot = claimed.lock().await.clone();
        if !live_fence_matches(&fence_receiver, &snapshot.fence)
            || Instant::now() >= snapshot.claim_deadline
        {
            return;
        }
        let Ok((token, metadata)) = company_os::conversation_credential().await else {
            return;
        };
        if metadata.token_prefix != snapshot.fence.token_prefix
            || metadata.device_id != snapshot.fence.device_id.to_string()
        {
            return;
        }
        let Some(claim) = snapshot.action.claim.as_ref() else {
            return;
        };
        let request = RenewActionRequest {
            process_owner_id: snapshot.fence.process_owner_id,
            lease_generation: snapshot.fence.lease_generation,
            manifest_digest: snapshot.fence.manifest_digest,
            payload_digest: &snapshot.action.payload_digest,
            claim_generation: claim.claim_generation,
        };
        let path = format!(
            "/api/ext/v2/device-actions/{}/renew",
            snapshot.action.action_id
        );
        let operation_started = Instant::now();
        let renewed = post_action_with_one_safe_retry(
            client,
            base_url,
            &token,
            &path,
            &request,
            snapshot.claim_deadline,
        )
        .await;
        let renewed = match renewed {
            Ok(renewed) => renewed,
            Err(ActionClientError::Retryable)
                if Instant::now() + CLAIM_RETRY_CADENCE < snapshot.claim_deadline =>
            {
                delay = CLAIM_RETRY_CADENCE;
                continue;
            }
            Err(_) => return,
        };
        let current_fence_deadline = fence_receiver
            .borrow()
            .as_ref()
            .filter(|fence| fence.same_authority(&snapshot.fence))
            .map(|fence| fence.expires_at)
            .unwrap_or(operation_started);
        let Ok(new_deadline) = validate_renewed_action(
            &snapshot,
            &renewed,
            operation_started,
            current_fence_deadline,
        ) else {
            return;
        };
        let mut current = claimed.lock().await;
        if !same_action_identity(&current.action, &snapshot.action)
            || current.action.claim != snapshot.action.claim
        {
            return;
        }
        current.action = renewed;
        current.claim_deadline = new_deadline;
        delay = CLAIM_RENEWAL_CADENCE;
    }
}

#[allow(clippy::too_many_arguments)]
async fn perform_claimed_action(
    app: &tauri::AppHandle,
    runtime: &DeviceActionRuntime,
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    claimed: Arc<Mutex<ClaimedDeviceAction>>,
    mut fence_receiver: watch::Receiver<Option<LiveDeviceActionFence>>,
    control: &mut watch::Receiver<DeviceActionControl>,
    recovered: DeviceActionJournalEntry,
) -> DeviceActionExecutionOutcome {
    let action_id = recovered.identity.action_id;
    let selected = if let Some(reference) = recovered
        .selected_audio
        .as_ref()
        .filter(|_| recovered.stage.may_resume_file())
    {
        set_action_status(
            app,
            runtime,
            DeviceActionUiPhase::Recovering,
            Some(action_id),
            "Recovering the selected audio file without repeating completed work.",
            true,
            Some(reference.file_name.clone()),
        );
        match read_selected_audio_reference(reference, &recovered.identity).await {
            Ok(audio) => audio,
            Err(error)
                if recovery_failure_disposition(error)
                    == RecoveryFailureDisposition::AbandonWithoutExternalEffect =>
            {
                // A changed local selection has no authority to cause an
                // upload or settlement. Leave the exact server action to its
                // durable recovery path without crossing another edge.
                return abandon_for_recovery(
                    app,
                    runtime,
                    action_id,
                    match error {
                        SelectedAudioRecoveryError::UnboundSelection => {
                            "This audio selection was saved by an older desktop version and must be selected again."
                        }
                        _ => "The selected audio file changed or is no longer available.",
                    },
                )
                .await;
            }
            Err(_) => {
                return settle_and_present_failure(
                    app,
                    runtime,
                    client,
                    base_url,
                    token,
                    &claimed,
                    &fence_receiver,
                    DeviceActionFailureCode::AudioUnavailable,
                    "The selected audio file is no longer available.",
                )
                .await;
            }
        }
    } else {
        set_action_status(
            app,
            runtime,
            DeviceActionUiPhase::WaitingForFile,
            Some(action_id),
            "Choose one audio file for the approved transcription.",
            true,
            None,
        );
        let expected_fence = claimed.lock().await.fence.clone();
        let selection = await_action_future(
            pick_one_audio_file(app),
            control,
            &mut fence_receiver,
            &expected_fence,
        )
        .await;
        let path = match selection {
            AwaitedAction::Completed(Ok(Some(path))) => path,
            AwaitedAction::Completed(Ok(None)) | AwaitedAction::Cancelled => {
                return settle_and_present_failure(
                    app,
                    runtime,
                    client,
                    base_url,
                    token,
                    &claimed,
                    &fence_receiver,
                    DeviceActionFailureCode::UserCancelled,
                    "Desktop audio transcription was cancelled.",
                )
                .await;
            }
            AwaitedAction::Completed(Err(())) => {
                return settle_and_present_failure(
                    app,
                    runtime,
                    client,
                    base_url,
                    token,
                    &claimed,
                    &fence_receiver,
                    DeviceActionFailureCode::AudioUnavailable,
                    "Company OS could not open the audio picker.",
                )
                .await;
            }
            AwaitedAction::AuthorityLost => {
                return abandon_for_recovery(
                    app,
                    runtime,
                    action_id,
                    "This Mac lost authority before the file was selected.",
                )
                .await;
            }
        };
        set_action_status(
            app,
            runtime,
            DeviceActionUiPhase::ValidatingFile,
            Some(action_id),
            "Checking the selected audio file.",
            true,
            path.file_name()
                .and_then(|value| value.to_str())
                .map(str::to_string),
        );
        let audio = match read_selected_audio(&path).await {
            Ok(audio) => audio,
            Err(()) => {
                return settle_and_present_failure(
                    app,
                    runtime,
                    client,
                    base_url,
                    token,
                    &claimed,
                    &fence_receiver,
                    DeviceActionFailureCode::AudioUnavailable,
                    "The selected file is not a supported audio file.",
                )
                .await;
            }
        };
        if action_runtime::record_selected_audio(
            app,
            runtime,
            action_id,
            audio.reference(&recovered.identity),
        )
        .await
        .is_err()
        {
            return abandon_for_recovery(
                app,
                runtime,
                action_id,
                "The selected file could not be recorded for safe recovery.",
            )
            .await;
        }
        audio
    };

    if action_runtime::record_stage(app, runtime, action_id, JournalStage::UploadStarted, None)
        .await
        .is_err()
    {
        return abandon_for_recovery(
            app,
            runtime,
            action_id,
            "The upload could not be staged for safe recovery.",
        )
        .await;
    }
    set_action_status(
        app,
        runtime,
        DeviceActionUiPhase::Uploading,
        Some(action_id),
        "Uploading the approved audio for server transcription.",
        true,
        Some(selected.filename.clone()),
    );
    let expected_fence = claimed.lock().await.fence.clone();
    let upload_fence_receiver = fence_receiver.clone();
    let upload = await_action_future(
        transcribe_with_one_safe_retry(
            client,
            base_url,
            token,
            &claimed,
            &upload_fence_receiver,
            &selected,
        ),
        control,
        &mut fence_receiver,
        &expected_fence,
    )
    .await;
    let transcription = match upload {
        AwaitedAction::Completed(Ok(result)) => result,
        AwaitedAction::Cancelled => {
            return settle_and_present_failure(
                app,
                runtime,
                client,
                base_url,
                token,
                &claimed,
                &fence_receiver,
                DeviceActionFailureCode::UserCancelled,
                "Desktop audio transcription was cancelled.",
            )
            .await;
        }
        AwaitedAction::Completed(Err(())) => {
            return settle_and_present_failure(
                app,
                runtime,
                client,
                base_url,
                token,
                &claimed,
                &fence_receiver,
                DeviceActionFailureCode::UploadFailed,
                "The audio upload did not finish. The server will reconcile any in-flight transcription.",
            )
            .await;
        }
        AwaitedAction::AuthorityLost => {
            return abandon_for_recovery(
                app,
                runtime,
                action_id,
                "This Mac lost authority during upload. The server will recover the action safely.",
            )
            .await;
        }
    };
    let invocation_id = match Uuid::parse_str(&transcription.invocation_id) {
        Ok(invocation_id) => invocation_id,
        Err(_) => {
            return settle_and_present_failure(
                app,
                runtime,
                client,
                base_url,
                token,
                &claimed,
                &fence_receiver,
                DeviceActionFailureCode::UploadFailed,
                "Company OS returned an invalid transcription receipt.",
            )
            .await;
        }
    };
    if action_runtime::record_stage(
        app,
        runtime,
        action_id,
        JournalStage::UploadSucceeded,
        Some(invocation_id),
    )
    .await
    .is_err()
    {
        return abandon_for_recovery(
            app,
            runtime,
            action_id,
            "The transcription receipt could not be staged for recovery.",
        )
        .await;
    }
    set_action_status(
        app,
        runtime,
        DeviceActionUiPhase::Completing,
        Some(action_id),
        "Finishing the approved transcription action.",
        false,
        Some(selected.filename),
    );
    let _ = action_runtime::record_stage(
        app,
        runtime,
        action_id,
        JournalStage::Completing,
        Some(invocation_id),
    )
    .await;
    let snapshot = claimed.lock().await.clone();
    let Some(claim) = snapshot.action.claim.as_ref() else {
        return abandon_for_recovery(
            app,
            runtime,
            action_id,
            "The server claim receipt is unavailable.",
        )
        .await;
    };
    let request = CompleteActionRequest {
        process_owner_id: snapshot.fence.process_owner_id,
        lease_generation: snapshot.fence.lease_generation,
        manifest_digest: snapshot.fence.manifest_digest,
        payload_digest: &snapshot.action.payload_digest,
        claim_generation: claim.claim_generation,
        transcription_invocation_id: invocation_id,
    };
    let path = format!("/api/ext/v2/device-actions/{action_id}/complete");
    match post_action_with_one_safe_retry(
        client,
        base_url,
        token,
        &path,
        &request,
        snapshot.claim_deadline,
    )
    .await
    .and_then(|completed| {
        validate_completed_action(&snapshot.action, completed, invocation_id)
    }) {
        Ok(()) => {
            let _ = action_runtime::clear_entry(app, runtime, action_id).await;
            set_action_status(
                app,
                runtime,
                DeviceActionUiPhase::Completed,
                Some(action_id),
                "The audio was transcribed and returned to the original job.",
                false,
                None,
            );
            DeviceActionExecutionOutcome::Settled
        }
        Err(_) => {
            abandon_for_recovery(
                app,
                runtime,
                action_id,
                "The transcription finished, but its completion receipt is being recovered by the server.",
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn settle_and_present_failure(
    app: &tauri::AppHandle,
    runtime: &DeviceActionRuntime,
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    claimed: &Arc<Mutex<ClaimedDeviceAction>>,
    fence_receiver: &watch::Receiver<Option<LiveDeviceActionFence>>,
    failure_code: DeviceActionFailureCode,
    fallback_message: &str,
) -> DeviceActionExecutionOutcome {
    let snapshot = claimed.lock().await.clone();
    let action_id = snapshot.action_id();
    let result = settle_failure(
        client,
        base_url,
        token,
        &snapshot,
        fence_receiver,
        failure_code,
    )
    .await;
    match result {
        Ok(DeviceActionStatus::Completed) => {
            let _ = action_runtime::clear_entry(app, runtime, action_id).await;
            set_action_status(
                app,
                runtime,
                DeviceActionUiPhase::Completed,
                Some(action_id),
                "The server completed the transcription while the client was recovering.",
                false,
                None,
            );
            DeviceActionExecutionOutcome::Settled
        }
        Ok(DeviceActionStatus::Failed) => {
            let _ = action_runtime::clear_entry(app, runtime, action_id).await;
            let phase = if failure_code == DeviceActionFailureCode::UserCancelled {
                DeviceActionUiPhase::Cancelled
            } else {
                DeviceActionUiPhase::Failed
            };
            set_action_status(
                app,
                runtime,
                phase,
                Some(action_id),
                fallback_message,
                false,
                None,
            );
            DeviceActionExecutionOutcome::Settled
        }
        Ok(DeviceActionStatus::Indeterminate) | Err(_) => {
            abandon_for_recovery(app, runtime, action_id, fallback_message).await
        }
        Ok(_) => abandon_for_recovery(app, runtime, action_id, fallback_message).await,
    }
}

async fn settle_failure(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    claimed: &ClaimedDeviceAction,
    fence_receiver: &watch::Receiver<Option<LiveDeviceActionFence>>,
    failure_code: DeviceActionFailureCode,
) -> Result<DeviceActionStatus, ActionClientError> {
    let action_id = claimed.action_id();
    if !action_authority_is_live(token, claimed, fence_receiver).await {
        return Err(ActionClientError::FenceTerminal);
    }
    let claim = claimed
        .action
        .claim
        .as_ref()
        .ok_or(ActionClientError::Contract)?;
    let request = FailActionRequest {
        process_owner_id: claimed.fence.process_owner_id,
        lease_generation: claimed.fence.lease_generation,
        manifest_digest: claimed.fence.manifest_digest,
        payload_digest: &claimed.action.payload_digest,
        claim_generation: claim.claim_generation,
        failure_code,
    };
    let path = format!("/api/ext/v2/device-actions/{action_id}/fail");
    let settled = post_action_with_one_safe_retry(
        client,
        base_url,
        token,
        &path,
        &request,
        claimed.claim_deadline,
    )
    .await?;
    validate_failure_settlement(&claimed.action, &settled, failure_code)?;
    Ok(settled.status)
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

async fn abandon_for_recovery(
    app: &tauri::AppHandle,
    runtime: &DeviceActionRuntime,
    action_id: Uuid,
    message: &str,
) -> DeviceActionExecutionOutcome {
    let _ = action_runtime::record_stage(
        app,
        runtime,
        action_id,
        JournalStage::AwaitingServerRecovery,
        None,
    )
    .await;
    set_action_status(
        app,
        runtime,
        DeviceActionUiPhase::Recovering,
        Some(action_id),
        message,
        false,
        None,
    );
    DeviceActionExecutionOutcome::Abandoned(action_id)
}

fn set_action_status(
    app: &tauri::AppHandle,
    runtime: &DeviceActionRuntime,
    phase: DeviceActionUiPhase,
    action_id: Option<Uuid>,
    message: &str,
    cancellable: bool,
    file_name: Option<String>,
) {
    runtime.set_status(
        app,
        DeviceActionUiStatus {
            phase,
            action_id,
            message: message.to_string(),
            cancellable,
            file_name,
        },
    );
}

enum AwaitedAction<T> {
    Completed(T),
    Cancelled,
    AuthorityLost,
}

async fn await_action_future<T>(
    future: impl std::future::Future<Output = T>,
    control: &mut watch::Receiver<DeviceActionControl>,
    fence_receiver: &mut watch::Receiver<Option<LiveDeviceActionFence>>,
    expected_fence: &LiveDeviceActionFence,
) -> AwaitedAction<T> {
    tokio::pin!(future);
    loop {
        tokio::select! {
            result = &mut future => return AwaitedAction::Completed(result),
            changed = control.changed() => {
                if changed.is_err() || *control.borrow_and_update() == DeviceActionControl::CancelRequested {
                    return AwaitedAction::Cancelled;
                }
            }
            changed = fence_receiver.changed() => {
                if changed.is_err() || !live_fence_matches(fence_receiver, expected_fence) {
                    return AwaitedAction::AuthorityLost;
                }
            }
        }
    }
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
        if claim.claim_generation == 0
            || claim.lease_generation == 0
            || !is_manifest_digest(&claim.manifest_digest)
            || claim.expires_at <= claim.claimed_at
            || claim.claimed_at < action.requested_at
            || claim.expires_at > action.expires_at
        {
            return Err(ActionClientError::Contract);
        }
    }
    let claim_required = matches!(
        action.status,
        DeviceActionStatus::Claimed
            | DeviceActionStatus::Completed
            | DeviceActionStatus::Indeterminate
    ) || (action.status == DeviceActionStatus::Failed
        && action.failure_code != Some(DeviceActionFailureCode::RunCancelled));
    let claim_forbidden = matches!(
        action.status,
        DeviceActionStatus::Prepared | DeviceActionStatus::Pending
    );
    if (claim_required && action.claim.is_none()) || (claim_forbidden && action.claim.is_some()) {
        return Err(ActionClientError::Contract);
    }
    let completed = action.status == DeviceActionStatus::Completed;
    let indeterminate = action.status == DeviceActionStatus::Indeterminate;
    let has_valid_transcription = action.transcription_invocation_id.is_some()
        && action
            .transcript_digest
            .as_ref()
            .is_some_and(|digest| is_sha256_hex(digest));
    let has_indeterminate_binding = action.transcription_invocation_id.is_some()
        && action.transcript_digest.is_none()
        && action.indeterminate_reason.is_some();
    if (completed && (!has_valid_transcription || action.indeterminate_reason.is_some()))
        || (indeterminate && !has_indeterminate_binding)
        || (!completed
            && !indeterminate
            && (action.transcription_invocation_id.is_some()
                || action.transcript_digest.is_some()
                || action.indeterminate_reason.is_some()))
    {
        return Err(ActionClientError::Contract);
    }
    let failed = action.status == DeviceActionStatus::Failed;
    if failed != action.failure_code.is_some() {
        return Err(ActionClientError::Contract);
    }
    let terminal = matches!(
        action.status,
        DeviceActionStatus::Completed
            | DeviceActionStatus::Failed
            | DeviceActionStatus::Expired
            | DeviceActionStatus::Indeterminate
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
        let idempotent_live_claim = candidate.status == DeviceActionStatus::Claimed
            && previous.process_owner_id == fence.process_owner_id
            && previous.lease_generation == fence.lease_generation
            && previous.manifest_digest == fence.manifest_digest
            && previous.expires_at > Utc::now();
        if idempotent_live_claim {
            if claim != previous {
                return Err(ActionClientError::FenceTerminal);
            }
        } else if claim.claim_generation <= previous.claim_generation {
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

fn validate_renewed_action(
    original: &ClaimedDeviceAction,
    renewed: &DeviceActionDto,
    operation_started: Instant,
    current_fence_deadline: Instant,
) -> Result<Instant, ActionClientError> {
    validate_action(renewed, original.fence.device_id)?;
    if !same_action_identity(&original.action, renewed)
        || renewed.status != DeviceActionStatus::Claimed
    {
        return Err(ActionClientError::Contract);
    }
    let prior = original
        .action
        .claim
        .as_ref()
        .ok_or(ActionClientError::Contract)?;
    let next = renewed.claim.as_ref().ok_or(ActionClientError::Contract)?;
    if next.process_owner_id != prior.process_owner_id
        || next.lease_generation != prior.lease_generation
        || next.manifest_digest != prior.manifest_digest
        || next.claim_generation != prior.claim_generation
        || next.claimed_at != prior.claimed_at
        || next.expires_at < prior.expires_at
    {
        return Err(ActionClientError::FenceTerminal);
    }
    let extension = next
        .expires_at
        .signed_duration_since(prior.expires_at)
        .to_std()
        .map_err(|_| ActionClientError::Contract)?;
    if extension > MAX_CLAIM_TTL {
        return Err(ActionClientError::Contract);
    }
    let deadline = original
        .claim_deadline
        .checked_add(extension)
        .unwrap_or(current_fence_deadline)
        .min(current_fence_deadline);
    if deadline <= operation_started {
        return Err(ActionClientError::FenceTerminal);
    }
    Ok(deadline)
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
        || !settlement_claim_matches(original.claim.as_ref(), completed.claim.as_ref())
    {
        return Err(ActionClientError::Contract);
    }
    Ok(())
}

fn validate_failure_settlement(
    original: &DeviceActionDto,
    settled: &DeviceActionDto,
    failure_code: DeviceActionFailureCode,
) -> Result<(), ActionClientError> {
    validate_action(settled, original.payload.device_id)?;
    if !same_action_identity(original, settled)
        || !settlement_claim_matches(original.claim.as_ref(), settled.claim.as_ref())
    {
        return Err(ActionClientError::Contract);
    }
    match settled.status {
        DeviceActionStatus::Failed
            if settled.failure_code == Some(failure_code)
                || settled.failure_code == Some(DeviceActionFailureCode::RunCancelled) => {}
        DeviceActionStatus::Completed | DeviceActionStatus::Indeterminate => {}
        _ => return Err(ActionClientError::Contract),
    }
    Ok(())
}

fn settlement_claim_matches(
    original: Option<&DeviceActionClaim>,
    settled: Option<&DeviceActionClaim>,
) -> bool {
    match (original, settled) {
        (None, None) => true,
        (Some(original), Some(settled)) => {
            settled.process_owner_id == original.process_owner_id
                && settled.lease_generation == original.lease_generation
                && settled.manifest_digest == original.manifest_digest
                && settled.claim_generation == original.claim_generation
                && settled.claimed_at == original.claimed_at
                && settled.expires_at >= original.expires_at
        }
        _ => false,
    }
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
    read_selected_audio_with_identity(path, None, None)
        .await
        .map_err(|_| ())
}

async fn read_selected_audio_with_identity(
    path: &Path,
    expected_identity: Option<&SelectedFileIdentity>,
    expected_path_identity: Option<&SelectedPathIdentity>,
) -> Result<SelectedAudio, SelectedAudioRecoveryError> {
    if !path.is_absolute() {
        return Err(SelectedAudioRecoveryError::IdentityChanged);
    }
    if expected_path_identity
        .is_some_and(|identity| identity.lexical_path_sha256 != selected_lexical_path_sha256(path))
    {
        return Err(SelectedAudioRecoveryError::IdentityChanged);
    }
    let link_metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| SelectedAudioRecoveryError::Unavailable)?;
    if link_metadata.file_type().is_symlink() || !link_metadata.is_file() {
        return Err(if expected_path_identity.is_some() {
            SelectedAudioRecoveryError::IdentityChanged
        } else {
            SelectedAudioRecoveryError::Unavailable
        });
    }
    let canonical_path = tokio::fs::canonicalize(path)
        .await
        .map_err(|_| SelectedAudioRecoveryError::Unavailable)?;
    if expected_path_identity.is_some_and(|identity| {
        identity.canonical_path_sha256 != selected_canonical_path_sha256(&canonical_path)
    }) {
        return Err(SelectedAudioRecoveryError::IdentityChanged);
    }
    let canonical_parent = canonical_path
        .parent()
        .ok_or(SelectedAudioRecoveryError::IdentityChanged)?;
    let parent_metadata = tokio::fs::metadata(canonical_parent)
        .await
        .map_err(|_| SelectedAudioRecoveryError::Unavailable)?;
    let parent_identity = selected_file_identity(&parent_metadata);
    if expected_path_identity
        .is_some_and(|identity| parent_identity.as_ref() != Some(&identity.parent_identity))
    {
        return Err(SelectedAudioRecoveryError::IdentityChanged);
    }
    let mime_type = mime_type_for_path(path).ok_or(SelectedAudioRecoveryError::IdentityChanged)?;
    let filename = path
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty() && value.chars().count() <= 240)
        .ok_or(SelectedAudioRecoveryError::IdentityChanged)?
        .to_string();
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options
        .open(path)
        .await
        .map_err(|_| SelectedAudioRecoveryError::Unavailable)?;
    let metadata = file
        .metadata()
        .await
        .map_err(|_| SelectedAudioRecoveryError::Unavailable)?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_AUDIO_BYTES {
        return Err(SelectedAudioRecoveryError::Unavailable);
    }
    let file_identity = selected_file_identity(&metadata);
    if expected_identity.is_some() && file_identity.as_ref() != expected_identity {
        return Err(SelectedAudioRecoveryError::IdentityChanged);
    }
    if expected_path_identity
        .is_some_and(|identity| file_identity.as_ref() != Some(&identity.file_identity))
    {
        return Err(SelectedAudioRecoveryError::IdentityChanged);
    }

    // Recheck the pathname after opening but before reading any content. The
    // descriptor protects the bytes; these checks protect the user-approved
    // lexical name and its parent/file identity from path substitution.
    let current_link_metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| SelectedAudioRecoveryError::IdentityChanged)?;
    if current_link_metadata.file_type().is_symlink() || !current_link_metadata.is_file() {
        return Err(SelectedAudioRecoveryError::IdentityChanged);
    }
    let current_path_metadata = tokio::fs::metadata(path)
        .await
        .map_err(|_| SelectedAudioRecoveryError::IdentityChanged)?;
    if selected_file_identity(&current_path_metadata) != file_identity {
        return Err(SelectedAudioRecoveryError::IdentityChanged);
    }
    let current_canonical_path = tokio::fs::canonicalize(path)
        .await
        .map_err(|_| SelectedAudioRecoveryError::IdentityChanged)?;
    if current_canonical_path != canonical_path {
        return Err(SelectedAudioRecoveryError::IdentityChanged);
    }
    let current_parent_metadata = tokio::fs::metadata(canonical_parent)
        .await
        .map_err(|_| SelectedAudioRecoveryError::IdentityChanged)?;
    if selected_file_identity(&current_parent_metadata) != parent_identity {
        return Err(SelectedAudioRecoveryError::IdentityChanged);
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_AUDIO_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| SelectedAudioRecoveryError::Unavailable)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_AUDIO_BYTES {
        return Err(SelectedAudioRecoveryError::Unavailable);
    }
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    let path_identity = match (parent_identity.clone(), file_identity.clone()) {
        (Some(parent_identity), Some(file_identity)) => Some(SelectedPathIdentity {
            lexical_path_sha256: selected_lexical_path_sha256(path),
            canonical_path_sha256: selected_canonical_path_sha256(&canonical_path),
            parent_identity,
            file_identity,
        }),
        _ => None,
    };
    Ok(SelectedAudio {
        bytes,
        path: path.to_path_buf(),
        filename,
        mime_type,
        sha256,
        file_identity,
        path_identity,
    })
}

#[cfg(unix)]
fn selected_file_identity(metadata: &std::fs::Metadata) -> Option<SelectedFileIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some(SelectedFileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(not(unix))]
fn selected_file_identity(_metadata: &std::fs::Metadata) -> Option<SelectedFileIdentity> {
    None
}

impl SelectedAudio {
    fn reference(&self, action: &JournalActionIdentity) -> SelectedAudioReference {
        let mut reference = SelectedAudioReference {
            path: self.path.clone(),
            file_name: self.filename.clone(),
            mime_type: self.mime_type.to_string(),
            byte_length: self.bytes.len() as u64,
            sha256: self.sha256.clone(),
            file_identity: self.file_identity.clone(),
            path_identity: self.path_identity.clone(),
            selection_binding_sha256: None,
        };
        reference.selection_binding_sha256 = selected_audio_binding_sha256(action, &reference);
        reference
    }
}

async fn read_selected_audio_reference(
    reference: &SelectedAudioReference,
    action: &JournalActionIdentity,
) -> Result<SelectedAudio, SelectedAudioRecoveryError> {
    match (
        reference.path_identity.as_ref(),
        reference.selection_binding_sha256.as_ref(),
    ) {
        (Some(path_identity), Some(binding))
            if path_identity.lexical_path_sha256
                == selected_lexical_path_sha256(&reference.path)
                && selected_audio_binding_sha256(action, reference).as_ref() == Some(binding) => {}
        // Keep the legacy journal shape deserializable, but never recover file
        // authority that predates the path/action binding. The caller
        // quarantines this entry without reading or crossing an external edge.
        (None, None) => return Err(SelectedAudioRecoveryError::UnboundSelection),
        _ => return Err(SelectedAudioRecoveryError::IdentityChanged),
    }
    let selected = read_selected_audio_with_identity(
        &reference.path,
        reference.file_identity.as_ref(),
        reference.path_identity.as_ref(),
    )
    .await?;
    if selected.filename != reference.file_name
        || selected.mime_type != reference.mime_type
        || selected.bytes.len() as u64 != reference.byte_length
        || selected.sha256 != reference.sha256
    {
        return Err(SelectedAudioRecoveryError::ContentChanged);
    }
    Ok(selected)
}

fn journal_identity(action: &DeviceActionDto) -> JournalActionIdentity {
    JournalActionIdentity {
        action_id: action.action_id,
        device_id: action.payload.device_id,
        payload_digest: action.payload_digest.clone(),
        transcription_idempotency_key: action.transcription_idempotency_key,
        requested_at: action.requested_at,
        expires_at: action.expires_at,
    }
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
    claimed: &Arc<Mutex<ClaimedDeviceAction>>,
    fence_receiver: &watch::Receiver<Option<LiveDeviceActionFence>>,
    selected: &SelectedAudio,
) -> Result<company_os::TranscriptionResult, ()> {
    for attempt in 0..2 {
        let snapshot = claimed.lock().await.clone();
        if !live_fence_matches(fence_receiver, &snapshot.fence)
            || Instant::now() >= snapshot.claim_deadline
        {
            return Err(());
        }
        let remaining = snapshot
            .claim_deadline
            .saturating_duration_since(Instant::now());
        let claim = snapshot.action.claim.as_ref().ok_or(())?;
        let idempotency_key = snapshot.action.transcription_idempotency_key.to_string();
        let authority = company_os::DeviceActionTranscriptionAuthority {
            action_id: snapshot.action.action_id,
            payload_digest: snapshot.action.payload_digest.clone(),
            claim_generation: claim.claim_generation,
            process_owner_id: snapshot.fence.process_owner_id,
            lease_generation: snapshot.fence.lease_generation,
            manifest_digest: snapshot.fence.manifest_digest.to_string(),
        };
        let request = company_os::transcribe_audio_at(
            client,
            base_url,
            token,
            selected.bytes.clone(),
            &selected.filename,
            selected.mime_type,
            snapshot.action.payload.language.as_deref(),
            snapshot.action.payload.context.as_deref(),
            &idempotency_key,
            Some(&authority),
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
            indeterminate_reason: None,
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

    fn live_claimed_action(generation: u64) -> DeviceActionDto {
        let now = Utc::now();
        let mut action = action(DeviceActionStatus::Claimed, None);
        action.requested_at = now - chrono::Duration::minutes(1);
        action.expires_at = now + chrono::Duration::minutes(9);
        action.claim = Some(DeviceActionClaim {
            process_owner_id: Uuid::parse_str(OWNER).unwrap(),
            lease_generation: 7,
            manifest_digest: MANIFEST.to_string(),
            claim_generation: generation,
            claimed_at: now - chrono::Duration::seconds(5),
            expires_at: now + chrono::Duration::seconds(85),
        });
        action
    }

    fn recovery_entry(action: &DeviceActionDto, stage: JournalStage) -> DeviceActionJournalEntry {
        DeviceActionJournalEntry {
            identity: journal_identity(action),
            stage,
            selected_audio: stage.may_resume_file().then(|| SelectedAudioReference {
                path: PathBuf::from("/tmp/issue.wav"),
                file_name: "issue.wav".to_string(),
                mime_type: "audio/wav".to_string(),
                byte_length: 5,
                sha256: "b".repeat(64),
                file_identity: None,
                path_identity: None,
                selection_binding_sha256: None,
            }),
            transcription_invocation_id: matches!(
                stage,
                JournalStage::UploadSucceeded | JournalStage::Completing
            )
            .then(|| Uuid::parse_str(INVOCATION).unwrap()),
            updated_at: Utc::now(),
        }
    }

    fn selected_audio(bytes: &[u8]) -> SelectedAudio {
        SelectedAudio {
            bytes: bytes.to_vec(),
            path: PathBuf::from("/tmp/issue.wav"),
            filename: "issue.wav".to_string(),
            mime_type: "audio/wav",
            sha256: format!("{:x}", Sha256::digest(bytes)),
            file_identity: None,
            path_identity: None,
        }
    }

    fn request_body(request: &[u8]) -> &[u8] {
        let start = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("fixture request has headers")
            + 4;
        &request[start..]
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
                &[],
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
            poll_and_claim_if_live(&reqwest::Client::new(), &base_url, TOKEN, &rx, &[]).await,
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
    async fn provider_edge_journal_suppresses_a_live_claim_until_server_recovery() {
        let already_claimed = live_claimed_action(1);
        let (base_url, mut requests) = fixture_server(vec![ResponseSpec {
            status: "200 OK",
            body: json!({"data":{"action":action_json(&already_claimed)}}),
        }])
        .await;
        let (_tx, rx) = watch::channel(Some(fence()));
        let recovery = recovery_entry(&already_claimed, JournalStage::UploadStarted);
        assert!(matches!(
            poll_and_claim_if_live(
                &reqwest::Client::new(),
                &base_url,
                TOKEN,
                &rx,
                &[recovery],
            )
            .await,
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
            poll_and_claim_if_live(&reqwest::Client::new(), &base_url, TOKEN, &rx, &[]).await,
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
        let selected = selected_audio(b"exact-audio-payload");
        let claimed_action = Arc::new(Mutex::new(claimed_action));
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
        let first_text = String::from_utf8_lossy(&first).to_ascii_lowercase();
        let second_text = String::from_utf8_lossy(&second).to_ascii_lowercase();
        for request in [&first_text, &second_text] {
            assert!(request.starts_with("post /api/ext/v2/voice/transcribe "));
            assert!(request.contains(&format!("idempotency-key: {IDEMPOTENCY}")));
            assert!(request.contains(&format!("x-company-os-device-action-id: {ACTION}")));
            assert!(request.contains(&format!(
                "x-company-os-device-action-payload-digest: {}",
                hash_payload(&payload())
            )));
            assert!(request.contains("x-company-os-device-action-claim-generation: 1"));
            assert!(request.contains(&format!(
                "x-company-os-device-action-process-owner-id: {OWNER}"
            )));
            assert!(request.contains("x-company-os-device-action-lease-generation: 7"));
            assert!(request.contains(&format!(
                "x-company-os-device-action-manifest-digest: {MANIFEST}"
            )));
            assert!(request.contains("exact-audio-payload"));
        }
        assert_eq!(request_body(&first), request_body(&second));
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
            let selected = selected_audio(b"one-attempt");
            let claimed_action = Arc::new(Mutex::new(claimed_action));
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
                poll_and_claim_if_live(&reqwest::Client::new(), &base_url, TOKEN, &rx, &[])
                    .await
                    .is_err()
            );
            requests.recv().await.unwrap();
            requests.recv().await.unwrap();
            assert!(requests.try_recv().is_err());
        }
    }

    #[test]
    fn renewal_accepts_server_extension_without_changing_the_claim_fence() {
        let original_action = live_claimed_action(3);
        let original_deadline = Instant::now() + Duration::from_secs(70);
        let original = ClaimedDeviceAction {
            action: original_action.clone(),
            fence: fence(),
            claim_deadline: original_deadline,
        };
        let mut renewed = original_action;
        renewed.claim.as_mut().unwrap().expires_at += chrono::Duration::seconds(30);

        let fence_deadline = Instant::now() + Duration::from_secs(120);
        let renewed_deadline =
            validate_renewed_action(&original, &renewed, Instant::now(), fence_deadline)
                .expect("the server may extend the same fenced claim");
        assert!(renewed_deadline > original_deadline);
        assert!(renewed_deadline <= fence_deadline);

        renewed.claim.as_mut().unwrap().claim_generation += 1;
        assert_eq!(
            validate_renewed_action(&original, &renewed, Instant::now(), fence_deadline),
            Err(ActionClientError::FenceTerminal)
        );
    }

    #[test]
    fn failure_settlement_accepts_only_bound_terminal_server_outcomes() {
        let original = live_claimed_action(2);
        let mut failed = original.clone();
        failed.status = DeviceActionStatus::Failed;
        failed.failure_code = Some(DeviceActionFailureCode::RunCancelled);
        failed.finished_at = Some(Utc::now());
        assert!(validate_failure_settlement(
            &original,
            &failed,
            DeviceActionFailureCode::UploadFailed,
        )
        .is_ok());

        let mut completed = original.clone();
        completed.status = DeviceActionStatus::Completed;
        completed.transcription_invocation_id = Some(Uuid::parse_str(INVOCATION).unwrap());
        completed.transcript_digest = Some("c".repeat(64));
        completed.finished_at = Some(Utc::now());
        completed.claim.as_mut().unwrap().expires_at += chrono::Duration::seconds(20);
        assert!(validate_failure_settlement(
            &original,
            &completed,
            DeviceActionFailureCode::UserCancelled,
        )
        .is_ok());

        completed.claim.as_mut().unwrap().lease_generation += 1;
        assert_eq!(
            validate_failure_settlement(
                &original,
                &completed,
                DeviceActionFailureCode::UserCancelled,
            ),
            Err(ActionClientError::Contract)
        );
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

    #[cfg(unix)]
    #[tokio::test]
    async fn selected_file_recovery_rejects_hard_link_path_substitution_without_external_effect() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().unwrap();
        let selected_path = directory.path().join("selected.wav");
        tokio::fs::write(&selected_path, b"selected-file-contents")
            .await
            .unwrap();
        let action_identity = journal_identity(&action(DeviceActionStatus::Pending, None));
        let selected = read_selected_audio(&selected_path).await.unwrap();
        let reference = selected.reference(&action_identity);
        let hard_link_path = directory.path().join("same-inode.wav");
        std::fs::hard_link(&selected_path, &hard_link_path).unwrap();
        assert_eq!(
            std::fs::metadata(&selected_path).unwrap().ino(),
            std::fs::metadata(&hard_link_path).unwrap().ino()
        );

        let mut changed_reference = reference.clone();
        changed_reference.path = hard_link_path;
        let error = read_selected_audio_reference(&changed_reference, &action_identity)
            .await
            .unwrap_err();
        assert_eq!(error, SelectedAudioRecoveryError::IdentityChanged);
        assert_eq!(
            recovery_failure_disposition(error),
            RecoveryFailureDisposition::AbandonWithoutExternalEffect
        );

        let production = include_str!("company_os_device_action.rs")
            .split("match read_selected_audio_reference(reference, &recovered.identity).await")
            .nth(1)
            .unwrap()
            .split("Err(_) =>")
            .next()
            .unwrap();
        assert!(production.contains("abandon_for_recovery"));
        assert!(!production.contains("settle_and_present_failure"));
        assert!(!production.contains("transcribe_with_one_safe_retry"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn selected_file_recovery_rejects_rename_and_replaced_inode() {
        let directory = tempfile::tempdir().unwrap();
        let selected_path = directory.path().join("selected.wav");
        tokio::fs::write(&selected_path, b"selected-file-contents")
            .await
            .unwrap();
        let action_identity = journal_identity(&action(DeviceActionStatus::Pending, None));
        let reference = read_selected_audio(&selected_path)
            .await
            .unwrap()
            .reference(&action_identity);

        let renamed_path = directory.path().join("renamed.wav");
        tokio::fs::rename(&selected_path, &renamed_path)
            .await
            .unwrap();
        let mut renamed_reference = reference.clone();
        renamed_reference.path = renamed_path;
        assert_eq!(
            read_selected_audio_reference(&renamed_reference, &action_identity)
                .await
                .unwrap_err(),
            SelectedAudioRecoveryError::IdentityChanged
        );

        tokio::fs::rename(&renamed_reference.path, &selected_path)
            .await
            .unwrap();
        tokio::fs::remove_file(&selected_path).await.unwrap();
        tokio::fs::write(&selected_path, b"selected-file-contents")
            .await
            .unwrap();
        assert_eq!(
            read_selected_audio_reference(&reference, &action_identity)
                .await
                .unwrap_err(),
            SelectedAudioRecoveryError::IdentityChanged
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn selected_file_recovery_rejects_parent_substitution_even_with_rebound_path_hashes() {
        let directory = tempfile::tempdir().unwrap();
        let approved_parent = directory.path().join("approved");
        let changed_parent = directory.path().join("changed");
        tokio::fs::create_dir_all(&approved_parent).await.unwrap();
        tokio::fs::create_dir_all(&changed_parent).await.unwrap();
        let selected_path = approved_parent.join("selected.wav");
        let changed_path = changed_parent.join("selected.wav");
        tokio::fs::write(&selected_path, b"selected-file-contents")
            .await
            .unwrap();
        std::fs::hard_link(&selected_path, &changed_path).unwrap();
        let action_identity = journal_identity(&action(DeviceActionStatus::Pending, None));
        let mut reference = read_selected_audio(&selected_path)
            .await
            .unwrap()
            .reference(&action_identity);

        reference.path = changed_path.clone();
        let path_identity = reference.path_identity.as_mut().unwrap();
        path_identity.lexical_path_sha256 = selected_lexical_path_sha256(&changed_path);
        path_identity.canonical_path_sha256 =
            selected_canonical_path_sha256(&tokio::fs::canonicalize(&changed_path).await.unwrap());
        reference.selection_binding_sha256 =
            selected_audio_binding_sha256(&action_identity, &reference);
        assert_eq!(
            read_selected_audio_reference(&reference, &action_identity)
                .await
                .unwrap_err(),
            SelectedAudioRecoveryError::IdentityChanged
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn selected_file_recovery_rejects_symlink_substitution() {
        let directory = tempfile::tempdir().unwrap();
        let selected_path = directory.path().join("selected.wav");
        let replacement_path = directory.path().join("replacement.wav");
        tokio::fs::write(&selected_path, b"selected-file-contents")
            .await
            .unwrap();
        tokio::fs::write(&replacement_path, b"selected-file-contents")
            .await
            .unwrap();
        let action_identity = journal_identity(&action(DeviceActionStatus::Pending, None));
        let reference = read_selected_audio(&selected_path)
            .await
            .unwrap()
            .reference(&action_identity);

        tokio::fs::remove_file(&selected_path).await.unwrap();
        std::os::unix::fs::symlink(&replacement_path, &selected_path).unwrap();
        assert_eq!(
            read_selected_audio_reference(&reference, &action_identity)
                .await
                .unwrap_err(),
            SelectedAudioRecoveryError::IdentityChanged
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn selected_file_recovery_rejects_changed_content_and_resumes_unchanged_file() {
        let directory = tempfile::tempdir().unwrap();
        let selected_path = directory.path().join("selected.wav");
        tokio::fs::write(&selected_path, b"selected-file-contents")
            .await
            .unwrap();
        let action_identity = journal_identity(&action(DeviceActionStatus::Pending, None));
        let reference = read_selected_audio(&selected_path)
            .await
            .unwrap()
            .reference(&action_identity);

        let recovered = read_selected_audio_reference(&reference, &action_identity)
            .await
            .expect("unchanged selected file resumes");
        assert_eq!(recovered.sha256, reference.sha256);

        tokio::fs::write(&selected_path, b"changed-file-contents!")
            .await
            .unwrap();
        assert_eq!(
            read_selected_audio_reference(&reference, &action_identity)
                .await
                .unwrap_err(),
            SelectedAudioRecoveryError::ContentChanged
        );
    }

    #[tokio::test]
    async fn legacy_unbound_selected_file_requires_reselection_without_external_effect() {
        let directory = tempfile::tempdir().unwrap();
        let selected_path = directory.path().join("selected.wav");
        tokio::fs::write(&selected_path, b"selected-file-contents")
            .await
            .unwrap();
        let action_identity = journal_identity(&action(DeviceActionStatus::Pending, None));
        let selected = read_selected_audio(&selected_path).await.unwrap();
        let mut legacy_reference = selected.reference(&action_identity);
        legacy_reference.file_identity = None;
        legacy_reference.path_identity = None;
        legacy_reference.selection_binding_sha256 = None;

        let hard_link_path = directory.path().join("legacy-hard-link.wav");
        std::fs::hard_link(&selected_path, &hard_link_path).unwrap();
        legacy_reference.path = hard_link_path;

        let error = read_selected_audio_reference(&legacy_reference, &action_identity)
            .await
            .unwrap_err();
        assert_eq!(error, SelectedAudioRecoveryError::UnboundSelection);
        assert_eq!(
            recovery_failure_disposition(error),
            RecoveryFailureDisposition::AbandonWithoutExternalEffect
        );
        std::fs::remove_file(&legacy_reference.path).unwrap();
        assert_eq!(
            read_selected_audio_reference(&legacy_reference, &action_identity)
                .await
                .unwrap_err(),
            SelectedAudioRecoveryError::UnboundSelection
        );

        let production = include_str!("company_os_device_action.rs")
            .split("match read_selected_audio_reference(reference, &recovered.identity).await")
            .nth(1)
            .unwrap()
            .split("Err(_) =>")
            .next()
            .unwrap();
        assert!(production.contains("must be selected again"));
        assert!(production.contains("abandon_for_recovery"));
        assert!(!production.contains("settle_and_present_failure"));
        assert!(!production.contains("transcribe_with_one_safe_retry"));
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
        assert!(presence.contains("let task = tokio::spawn"));
        assert!(presence.contains("ActiveDeviceActionExecution"));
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
