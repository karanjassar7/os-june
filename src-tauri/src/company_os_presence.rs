//! Token-bound desktop presence for the server-owned Copilot runtime.
//!
//! This module advertises one narrowly defined capture/upload capability. It
//! does not invoke Hermes, transcribe locally, select models, or acquire any
//! local agent authority. The server derives device and token identity from
//! the existing conversation-v1 bearer.

use crate::{
    company_os,
    company_os_device_action::{
        self, DeviceActionExecutionOutcome, DeviceActionPoll, LiveDeviceActionFence,
    },
    company_os_device_action_runtime::{
        self as action_runtime, DeviceActionRuntime, DeviceActionUiPhase, DeviceActionUiStatus,
    },
};
use chrono::{DateTime, Utc};
use reqwest::{header::RETRY_AFTER, Method, StatusCode};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tauri::Manager;
use tokio::sync::{watch, Mutex};
use uuid::Uuid;

const PRESENCE_PATH: &str = "/api/copilot/devices/presence";
const CAPABILITY: &str = "audio.capture_upload.server_transcription";
const MANIFEST_DIGEST: &str =
    "sha256:61f5514bf5c00c809c68d0dd19cf9eccffab70aba8f089c011cdf59054a8f05d";
const RENEWAL_CADENCE: Duration = Duration::from_secs(30);
const EXPECTED_LEASE_TTL: Duration = Duration::from_secs(90);
const AUTH_POLL_CADENCE: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct DevicePresenceManager {
    inner: Arc<PresenceInner>,
}

struct PresenceInner {
    process_owner_id: Uuid,
    lease: Mutex<Option<LeaseState>>,
    operation: Mutex<()>,
    control: watch::Sender<PresenceControl>,
    action_fence: watch::Sender<Option<LiveDeviceActionFence>>,
    started: AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PresenceControl {
    enabled: bool,
    exiting: bool,
}

#[derive(Debug, Clone)]
struct LeaseState {
    lease_generation: u64,
    expires_at: Instant,
    manifest_digest: &'static str,
}

impl Default for DevicePresenceManager {
    fn default() -> Self {
        let (control, _) = watch::channel(PresenceControl {
            enabled: false,
            exiting: false,
        });
        let (action_fence, _) = watch::channel(None);
        Self {
            inner: Arc::new(PresenceInner {
                process_owner_id: Uuid::new_v4(),
                lease: Mutex::new(None),
                operation: Mutex::new(()),
                control,
                action_fence,
                started: AtomicBool::new(false),
            }),
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct AcquireRequest<'a> {
    process_owner_id: Uuid,
    capabilities: [&'a str; 1],
    manifest_digest: &'a str,
    client_version: &'a str,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct FenceRequest<'a> {
    process_owner_id: Uuid,
    lease_generation: u64,
    manifest_digest: &'a str,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuccessEnvelope<T> {
    data: T,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorEnvelope {
    error: ApiError,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiError {
    code: String,
    message: String,
    #[serde(default)]
    details: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DevicePresenceDto {
    device_id: Uuid,
    display_name: Option<String>,
    client_kind: String,
    status: String,
    client_version: Option<String>,
    approved_capabilities: Vec<ApprovedCapability>,
    lease: Option<PresenceLeaseDto>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApprovedCapability {
    id: String,
    label: String,
    client_action: String,
    execution_authority: String,
    server_outcome: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PresenceLeaseDto {
    process_owner_id: Uuid,
    lease_generation: u64,
    manifest_digest: String,
    acquired_at: String,
    last_seen_at: String,
    expires_at: String,
    closed_at: Option<String>,
}

#[derive(Debug)]
enum AttemptError {
    AuthTerminal,
    Conflict,
    Contract,
    Interrupted,
    Retryable { retry_after: Option<Duration> },
}

#[derive(Debug, Clone, Copy)]
enum GenerationExpectation {
    HigherThan(Option<u64>),
    Exact(u64),
}

pub fn setup(app: &mut tauri::App) {
    let manager = app.state::<DevicePresenceManager>().inner().clone();
    let client_version = app.package_info().version.to_string();
    manager.start(client_version, app.handle().clone());
    manager.resume();
}

pub async fn shutdown(app: &tauri::AppHandle) {
    let manager = app.state::<DevicePresenceManager>().inner().clone();
    manager.pause_and_close(true).await;
}

pub fn resume(app: &tauri::AppHandle) {
    app.state::<DevicePresenceManager>().inner().resume();
}

pub async fn pause(app: &tauri::AppHandle) {
    app.state::<DevicePresenceManager>()
        .inner()
        .pause_and_close(false)
        .await;
}

impl DevicePresenceManager {
    fn start(&self, client_version: String, app: tauri::AppHandle) {
        if !claim_loop_start(&self.inner.started) {
            return;
        }
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            manager.run(client_version, app).await;
        });
    }

    fn resume(&self) {
        if !self.inner.control.borrow().exiting {
            self.inner.control.send_replace(PresenceControl {
                enabled: true,
                exiting: false,
            });
        }
    }

    async fn run(&self, client_version: String, app: tauri::AppHandle) {
        let mut control = self.inner.control.subscribe();
        let mut rejected_token_prefix: Option<String> = None;
        let mut prior_generation = None;
        let mut generation_device_id: Option<String> = None;

        loop {
            match wait_until_enabled(&mut control).await {
                Wake::Exit => return,
                Wake::Paused | Wake::Elapsed => {}
            }
            let (token, metadata) = match company_os::conversation_credential().await {
                Ok(credential) => credential,
                Err(error) if error.code == "company_os_not_connected" => {
                    match wait_control(AUTH_POLL_CADENCE, &mut control).await {
                        Wake::Exit => return,
                        Wake::Paused | Wake::Elapsed => continue,
                    }
                }
                // Fail closed while this credential is invalid, but let a
                // normal Keychain replacement recover the one existing loop.
                Err(_) => match wait_control(AUTH_POLL_CADENCE, &mut control).await {
                    Wake::Exit => return,
                    Wake::Paused | Wake::Elapsed => continue,
                },
            };
            if rejected_token_prefix.as_deref() == Some(&metadata.token_prefix) {
                drop(token);
                match wait_control(AUTH_POLL_CADENCE, &mut control).await {
                    Wake::Exit => return,
                    Wake::Paused | Wake::Elapsed => continue,
                }
            }
            if rejected_token_prefix.is_some() {
                rejected_token_prefix = None;
            }

            let request = AcquireRequest {
                process_owner_id: self.inner.process_owner_id,
                capabilities: [CAPABILITY],
                manifest_digest: MANIFEST_DIGEST,
                client_version: &client_version,
            };
            let _operation = self.inner.operation.lock().await;
            if !control.borrow().enabled || control.borrow().exiting {
                continue;
            }
            let operation_started = Instant::now();
            let acquired = send_with_retries(
                company_os::http_client(),
                &company_os::api_url(),
                Method::POST,
                &token,
                &request,
                None,
                &mut control,
            )
            .await;
            drop(token);
            let expected_device_id = match Uuid::parse_str(&metadata.device_id) {
                Ok(device_id) => device_id,
                Err(_) => continue,
            };
            let previous_on_device = previous_generation_for_device(
                generation_device_id.as_deref(),
                &metadata.device_id,
                prior_generation,
            );
            let lease = match acquired {
                Ok(dto) => match validate_presence(
                    dto,
                    expected_device_id,
                    self.inner.process_owner_id,
                    &client_version,
                    GenerationExpectation::HigherThan(previous_on_device),
                    operation_started,
                ) {
                    Ok(lease) => lease,
                    Err(_) => return,
                },
                Err(AttemptError::AuthTerminal) => {
                    rejected_token_prefix = Some(metadata.token_prefix);
                    continue;
                }
                Err(AttemptError::Retryable { .. }) => {
                    drop(_operation);
                    match wait_control(AUTH_POLL_CADENCE, &mut control).await {
                        Wake::Exit => return,
                        Wake::Paused | Wake::Elapsed => {}
                    }
                    continue;
                }
                Err(AttemptError::Interrupted) => continue,
                Err(AttemptError::Conflict | AttemptError::Contract) => return,
            };
            prior_generation = Some(lease.lease_generation);
            generation_device_id = Some(metadata.device_id.clone());
            // Preserve the exact returned fence even if pause/Exit arrived
            // during POST. pause_and_close waits on `operation`, then consumes
            // this lease and sends the bounded DELETE.
            *self.inner.lease.lock().await = Some(lease.clone());
            self.inner
                .action_fence
                .send_replace(Some(LiveDeviceActionFence {
                    process_owner_id: self.inner.process_owner_id,
                    lease_generation: lease.lease_generation,
                    manifest_digest: lease.manifest_digest,
                    device_id: expected_device_id,
                    token_prefix: metadata.token_prefix.clone(),
                    expires_at: lease.expires_at,
                }));
            drop(_operation);

            let mut next_renewal = Instant::now() + RENEWAL_CADENCE;
            let mut next_action_poll = Instant::now();
            let mut action_execution: Option<ActiveDeviceActionExecution> = None;

            'renewal: loop {
                let current = match self.inner.lease.lock().await.clone() {
                    Some(lease) => lease,
                    None => return,
                };
                if Instant::now() >= current.expires_at {
                    *self.inner.lease.lock().await = None;
                    self.inner.action_fence.send_replace(None);
                    break;
                }

                let next_timer = if action_execution.is_some() {
                    next_renewal
                } else {
                    next_renewal.min(next_action_poll)
                };
                let wait = next_timer.saturating_duration_since(Instant::now());
                let event = if let Some(execution) = action_execution.as_mut() {
                    tokio::select! {
                        outcome = &mut execution.task => match outcome {
                            Ok(outcome) => LeaseLoopEvent::Action(outcome),
                            Err(_) => LeaseLoopEvent::ActionTaskFailed(execution.action_id),
                        },
                        wake = wait_control(wait, &mut control) => LeaseLoopEvent::Wake(wake),
                    }
                } else {
                    LeaseLoopEvent::Wake(wait_control(wait, &mut control).await)
                };
                match event {
                    LeaseLoopEvent::Action(DeviceActionExecutionOutcome::Settled) => {
                        action_execution = None;
                        next_action_poll =
                            Instant::now() + company_os_device_action::ACTION_POLL_CADENCE;
                        continue;
                    }
                    LeaseLoopEvent::Action(DeviceActionExecutionOutcome::Abandoned(_)) => {
                        action_execution = None;
                        next_action_poll =
                            Instant::now() + company_os_device_action::ACTION_POLL_CADENCE;
                        continue;
                    }
                    LeaseLoopEvent::ActionTaskFailed(action_id) => {
                        self.inner.action_fence.send_replace(None);
                        app.state::<DeviceActionRuntime>().set_status(
                            &app,
                            DeviceActionUiStatus {
                                phase: DeviceActionUiPhase::AuthorityLost,
                                action_id: Some(action_id),
                                message: "The desktop audio task stopped unexpectedly. The server will recover it safely."
                                    .to_string(),
                                cancellable: false,
                                file_name: None,
                            },
                        );
                        return;
                    }
                    LeaseLoopEvent::Wake(Wake::Exit) => return,
                    LeaseLoopEvent::Wake(Wake::Paused) => break,
                    LeaseLoopEvent::Wake(Wake::Elapsed) => {}
                }

                if action_execution.is_none() && Instant::now() >= next_action_poll {
                    next_action_poll =
                        Instant::now() + company_os_device_action::ACTION_POLL_CADENCE;
                    let (token, current_metadata) =
                        match company_os::conversation_credential().await {
                            Ok(credential) => credential,
                            Err(_) => {
                                *self.inner.lease.lock().await = None;
                                self.inner.action_fence.send_replace(None);
                                break;
                            }
                        };
                    if lease_credential_changed(
                        &metadata.token_prefix,
                        &metadata.device_id,
                        &current_metadata.token_prefix,
                        &current_metadata.device_id,
                    ) {
                        drop(token);
                        *self.inner.lease.lock().await = None;
                        self.inner.action_fence.send_replace(None);
                        break;
                    }
                    let _operation = self.inner.operation.lock().await;
                    if !control.borrow().enabled || control.borrow().exiting {
                        continue;
                    }
                    let action_runtime_state = app.state::<DeviceActionRuntime>();
                    let recovery_entries = match action_runtime::prune_expired_entries(
                        &app,
                        &action_runtime_state,
                        Utc::now(),
                    )
                    .await
                    {
                        Ok(_) => action_runtime::journal_entries(&app, &action_runtime_state).await,
                        Err(error) => Err(error),
                    };
                    let recovery_entries = match recovery_entries {
                        Ok(entries) => entries,
                        Err(_) => {
                            action_runtime_state.set_status(
                                &app,
                                DeviceActionUiStatus {
                                    phase: DeviceActionUiPhase::Failed,
                                    action_id: None,
                                    message: "Desktop audio recovery data is unavailable."
                                        .to_string(),
                                    cancellable: false,
                                    file_name: None,
                                },
                            );
                            self.inner.action_fence.send_replace(None);
                            return;
                        }
                    };
                    let fence_receiver = self.inner.action_fence.subscribe();
                    let action = company_os_device_action::poll_and_claim_if_live(
                        company_os::http_client(),
                        &company_os::api_url(),
                        &token,
                        &fence_receiver,
                        &recovery_entries,
                    )
                    .await;
                    drop(_operation);
                    match action {
                        Ok(DeviceActionPoll::Idle) => {}
                        Ok(DeviceActionPoll::Suppressed(action_id)) => {
                            tracing::debug!(%action_id, "Company OS is waiting for server device-action recovery");
                        }
                        Ok(DeviceActionPoll::Claimed(claimed)) => {
                            let action_id = claimed.action_id();
                            let app = app.clone();
                            let fence_receiver = self.inner.action_fence.subscribe();
                            let base_url = company_os::api_url();
                            let task = tokio::spawn(async move {
                                company_os_device_action::execute_claimed_action(
                                    app,
                                    company_os::http_client(),
                                    &base_url,
                                    token,
                                    *claimed,
                                    fence_receiver,
                                )
                                .await
                            });
                            action_execution =
                                Some(ActiveDeviceActionExecution { action_id, task });
                        }
                        Err(company_os_device_action::ActionClientError::AuthTerminal) => {
                            rejected_token_prefix = Some(current_metadata.token_prefix);
                            *self.inner.lease.lock().await = None;
                            self.inner.action_fence.send_replace(None);
                            break;
                        }
                        Err(company_os_device_action::ActionClientError::Retryable) => {}
                        Err(
                            company_os_device_action::ActionClientError::FenceTerminal
                            | company_os_device_action::ActionClientError::Contract,
                        ) => {
                            self.inner.action_fence.send_replace(None);
                            return;
                        }
                    }
                    continue;
                }

                if Instant::now() < next_renewal {
                    continue;
                }
                let (token, current_metadata) = loop {
                    match company_os::conversation_credential().await {
                        Ok(credential) => break credential,
                        Err(_) if Instant::now() < current.expires_at => {
                            match wait_control(AUTH_POLL_CADENCE, &mut control).await {
                                Wake::Exit => return,
                                Wake::Paused => break 'renewal,
                                Wake::Elapsed => continue,
                            }
                        }
                        Err(_) => {
                            *self.inner.lease.lock().await = None;
                            self.inner.action_fence.send_replace(None);
                            break 'renewal;
                        }
                    }
                };
                if lease_credential_changed(
                    &metadata.token_prefix,
                    &metadata.device_id,
                    &current_metadata.token_prefix,
                    &current_metadata.device_id,
                ) {
                    // Normal reauthentication replaces the token-bound lease
                    // through POST; never PATCH a lease with another token.
                    drop(token);
                    *self.inner.lease.lock().await = None;
                    self.inner.action_fence.send_replace(None);
                    break;
                }
                let request = FenceRequest {
                    process_owner_id: self.inner.process_owner_id,
                    lease_generation: current.lease_generation,
                    manifest_digest: current.manifest_digest,
                };
                let _operation = self.inner.operation.lock().await;
                if !control.borrow().enabled || control.borrow().exiting {
                    break;
                }
                let operation_started = Instant::now();
                let renewed = send_with_retries(
                    company_os::http_client(),
                    &company_os::api_url(),
                    Method::PATCH,
                    &token,
                    &request,
                    Some(current.expires_at),
                    &mut control,
                )
                .await;
                drop(token);
                match renewed {
                    Ok(dto) => {
                        let expected_device_id = match Uuid::parse_str(&current_metadata.device_id)
                        {
                            Ok(device_id) => device_id,
                            Err(_) => return,
                        };
                        let renewed = match validate_presence(
                            dto,
                            expected_device_id,
                            self.inner.process_owner_id,
                            &client_version,
                            GenerationExpectation::Exact(current.lease_generation),
                            operation_started,
                        ) {
                            Ok(lease) => lease,
                            Err(_) => return,
                        };
                        *self.inner.lease.lock().await = Some(renewed.clone());
                        self.inner
                            .action_fence
                            .send_replace(Some(LiveDeviceActionFence {
                                process_owner_id: self.inner.process_owner_id,
                                lease_generation: renewed.lease_generation,
                                manifest_digest: renewed.manifest_digest,
                                device_id: expected_device_id,
                                token_prefix: current_metadata.token_prefix,
                                expires_at: renewed.expires_at,
                            }));
                        next_renewal = Instant::now() + RENEWAL_CADENCE;
                    }
                    Err(AttemptError::AuthTerminal) => {
                        rejected_token_prefix = Some(current_metadata.token_prefix);
                        *self.inner.lease.lock().await = None;
                        self.inner.action_fence.send_replace(None);
                        break;
                    }
                    Err(AttemptError::Retryable { .. }) => {
                        drop(_operation);
                        sleep_until_expiry_or_control(current.expires_at, &mut control).await;
                        *self.inner.lease.lock().await = None;
                        self.inner.action_fence.send_replace(None);
                        break;
                    }
                    Err(AttemptError::Interrupted) => break,
                    // The frozen server exposes no safe 409 subtype. A stale
                    // fence could mean wrong owner/generation, so never turn a
                    // PATCH conflict into a POST acquisition.
                    Err(AttemptError::Conflict | AttemptError::Contract) => return,
                }
            }
        }
    }

    async fn pause_and_close(&self, exiting: bool) {
        self.inner.control.send_replace(PresenceControl {
            enabled: false,
            exiting,
        });
        self.inner.action_fence.send_replace(None);
        let _operation = self.inner.operation.lock().await;
        let Some(lease) = self.inner.lease.lock().await.take() else {
            return;
        };
        if Instant::now() >= lease.expires_at {
            return;
        }
        let Ok((token, metadata)) = company_os::conversation_credential().await else {
            return;
        };
        let request = FenceRequest {
            process_owner_id: self.inner.process_owner_id,
            lease_generation: lease.lease_generation,
            manifest_digest: lease.manifest_digest,
        };
        let closed = send_once::<_, DevicePresenceDto>(
            company_os::http_client(),
            &company_os::api_url(),
            Method::DELETE,
            &token,
            &request,
        )
        .await;
        match closed {
            Ok(dto) => match Uuid::parse_str(&metadata.device_id) {
                Ok(device_id)
                    if validate_closed_presence(
                        dto,
                        device_id,
                        self.inner.process_owner_id,
                        lease.lease_generation,
                    )
                    .is_ok() => {}
                _ => tracing::warn!("Company OS presence close returned a malformed success"),
            },
            Err(_) => tracing::warn!("Company OS presence close was not acknowledged"),
        }
    }
}

fn claim_loop_start(started: &AtomicBool) -> bool {
    !started.swap(true, Ordering::AcqRel)
}

fn previous_generation_for_device(
    previous_device_id: Option<&str>,
    current_device_id: &str,
    previous_generation: Option<u64>,
) -> Option<u64> {
    (previous_device_id == Some(current_device_id))
        .then_some(previous_generation)
        .flatten()
}

fn lease_credential_changed(
    previous_token_prefix: &str,
    previous_device_id: &str,
    current_token_prefix: &str,
    current_device_id: &str,
) -> bool {
    previous_token_prefix != current_token_prefix || previous_device_id != current_device_id
}

async fn send_with_retries<B: Serialize + ?Sized>(
    client: &reqwest::Client,
    base_url: &str,
    method: Method,
    token: &str,
    body: &B,
    lease_deadline: Option<Instant>,
    control: &mut watch::Receiver<PresenceControl>,
) -> Result<DevicePresenceDto, AttemptError> {
    for default_delay in RETRY_DELAYS
        .into_iter()
        .map(Some)
        .chain(std::iter::once(None))
    {
        match send_once(client, base_url, method.clone(), token, body).await {
            Ok(dto) => return Ok(dto),
            Err(AttemptError::Retryable { retry_after }) if default_delay.is_some() => {
                let delay = retry_after
                    .unwrap_or(default_delay.expect("retry delay checked above"))
                    .min(MAX_RETRY_AFTER);
                if lease_deadline.is_some_and(|deadline| {
                    Instant::now()
                        .checked_add(delay)
                        .map_or(true, |next| next >= deadline)
                }) {
                    return Err(AttemptError::Retryable { retry_after });
                }
                if wait_control(delay, control).await != Wake::Elapsed {
                    return Err(AttemptError::Interrupted);
                }
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("bounded presence retry loop returns on its final attempt")
}

async fn send_once<B: Serialize + ?Sized, T: DeserializeOwned>(
    client: &reqwest::Client,
    base_url: &str,
    method: Method,
    token: &str,
    body: &B,
) -> Result<T, AttemptError> {
    if base_url.is_empty() {
        return Err(AttemptError::Contract);
    }
    let response = client
        .request(
            method,
            format!("{}{PRESENCE_PATH}", base_url.trim_end_matches('/')),
        )
        .timeout(REQUEST_TIMEOUT)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .json(body)
        .send()
        .await
        .map_err(|_| AttemptError::Retryable { retry_after: None })?;
    let status = response.status();
    let retry_after = retry_after(response.headers());
    if status.is_success() {
        return response
            .json::<SuccessEnvelope<T>>()
            .await
            .map(|envelope| envelope.data)
            .map_err(|_| AttemptError::Contract);
    }
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err(AttemptError::AuthTerminal);
    }
    if status == StatusCode::CONFLICT {
        return Err(AttemptError::Conflict);
    }
    if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return Err(AttemptError::Retryable { retry_after });
    }
    let error = response
        .json::<ErrorEnvelope>()
        .await
        .map_err(|_| AttemptError::Contract)?;
    let expected_code = match status {
        StatusCode::BAD_REQUEST => "bad_request",
        StatusCode::UNPROCESSABLE_ENTITY => "unprocessable",
        _ => return Err(AttemptError::Contract),
    };
    if error.error.code != expected_code
        || error.error.message.trim().is_empty()
        || error.error.details.is_some_and(|details| details.is_null())
    {
        return Err(AttemptError::Contract);
    }
    Err(AttemptError::Contract)
}

fn validate_presence(
    dto: DevicePresenceDto,
    expected_device_id: Uuid,
    process_owner_id: Uuid,
    client_version: &str,
    generation: GenerationExpectation,
    operation_started: Instant,
) -> Result<LeaseState, AttemptError> {
    let capability = [ApprovedCapability {
        id: CAPABILITY.to_string(),
        label: "Capture and upload audio".to_string(),
        client_action: "audio_capture_and_upload".to_string(),
        execution_authority: "server".to_string(),
        server_outcome: "transcription".to_string(),
    }];
    let _transient_projection = dto.display_name;
    if dto.device_id != expected_device_id
        || dto.client_kind != "desktop"
        || dto.status != "online"
        || dto.client_version.as_deref() != Some(client_version)
        || dto.approved_capabilities.as_slice() != capability
    {
        return Err(AttemptError::Contract);
    }
    let lease = dto.lease.ok_or(AttemptError::Contract)?;
    let acquired_at = parse_time(&lease.acquired_at)?;
    let last_seen_at = parse_time(&lease.last_seen_at)?;
    let expires_at = parse_time(&lease.expires_at)?;
    let ttl = expires_at
        .signed_duration_since(last_seen_at)
        .to_std()
        .map_err(|_| AttemptError::Contract)?;
    let generation_matches = match generation {
        GenerationExpectation::HigherThan(None) => lease.lease_generation > 0,
        GenerationExpectation::HigherThan(Some(previous)) => lease.lease_generation > previous,
        GenerationExpectation::Exact(expected) => lease.lease_generation == expected,
    };
    if lease.process_owner_id != process_owner_id
        || !generation_matches
        || lease.manifest_digest != MANIFEST_DIGEST
        || lease.closed_at.is_some()
        || acquired_at > last_seen_at
        || ttl != EXPECTED_LEASE_TTL
    {
        return Err(AttemptError::Contract);
    }
    let remaining = EXPECTED_LEASE_TTL.saturating_sub(operation_started.elapsed());
    if remaining.is_zero() {
        return Err(AttemptError::Contract);
    }
    Ok(LeaseState {
        lease_generation: lease.lease_generation,
        expires_at: operation_started + EXPECTED_LEASE_TTL,
        manifest_digest: MANIFEST_DIGEST,
    })
}

fn validate_closed_presence(
    dto: DevicePresenceDto,
    expected_device_id: Uuid,
    process_owner_id: Uuid,
    lease_generation: u64,
) -> Result<(), AttemptError> {
    let capability = [ApprovedCapability {
        id: CAPABILITY.to_string(),
        label: "Capture and upload audio".to_string(),
        client_action: "audio_capture_and_upload".to_string(),
        execution_authority: "server".to_string(),
        server_outcome: "transcription".to_string(),
    }];
    let _transient_projection = (dto.display_name, dto.client_version);
    let lease = dto.lease.ok_or(AttemptError::Contract)?;
    if dto.device_id != expected_device_id
        || dto.client_kind != "desktop"
        || dto.status != "offline"
        || dto.approved_capabilities.as_slice() != capability
        || lease.process_owner_id != process_owner_id
        || lease.lease_generation != lease_generation
        || lease.manifest_digest != MANIFEST_DIGEST
        || lease.closed_at.is_none()
    {
        return Err(AttemptError::Contract);
    }
    parse_time(&lease.acquired_at)?;
    parse_time(&lease.last_seen_at)?;
    parse_time(&lease.expires_at)?;
    parse_time(lease.closed_at.as_deref().ok_or(AttemptError::Contract)?)?;
    Ok(())
}

fn parse_time(value: &str) -> Result<DateTime<Utc>, AttemptError> {
    DateTime::parse_from_rfc3339(value)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|_| AttemptError::Contract)
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = DateTime::parse_from_rfc2822(value)
        .ok()?
        .with_timezone(&Utc);
    at.signed_duration_since(Utc::now()).to_std().ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    Elapsed,
    Paused,
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseLoopEvent {
    Wake(Wake),
    Action(DeviceActionExecutionOutcome),
    ActionTaskFailed(Uuid),
}

struct ActiveDeviceActionExecution {
    action_id: Uuid,
    task: tokio::task::JoinHandle<DeviceActionExecutionOutcome>,
}

async fn wait_until_enabled(control: &mut watch::Receiver<PresenceControl>) -> Wake {
    loop {
        let state = *control.borrow();
        if state.exiting {
            return Wake::Exit;
        }
        if state.enabled {
            return Wake::Elapsed;
        }
        if control.changed().await.is_err() {
            return Wake::Exit;
        }
    }
}

async fn wait_control(duration: Duration, control: &mut watch::Receiver<PresenceControl>) -> Wake {
    let sleep = tokio::time::sleep(duration);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return Wake::Elapsed,
            changed = control.changed() => {
                if changed.is_err() || control.borrow().exiting {
                    return Wake::Exit;
                }
                if !control.borrow().enabled {
                    return Wake::Paused;
                }
            }
        }
    }
}

async fn sleep_until_expiry_or_control(
    expiry: Instant,
    control: &mut watch::Receiver<PresenceControl>,
) {
    let remaining = expiry.saturating_duration_since(Instant::now());
    let _ = wait_control(remaining, control).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::atomic::AtomicBool;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::mpsc,
    };

    const OWNER: &str = "11111111-1111-4111-8111-111111111111";
    const DEVICE: &str = "22222222-2222-4222-8222-222222222222";
    const TOKEN: &str = "coext_test-bearer-material";
    const VERSION: &str = "0.0.34";

    #[derive(Clone)]
    struct ResponseSpec {
        status: u16,
        retry_after: Option<&'static str>,
        body: Value,
        delay: Duration,
    }

    async fn fixture_server(
        responses: Vec<ResponseSpec>,
    ) -> (String, mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (captured_tx, captured_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            for spec in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request(&mut stream).await;
                let _ = captured_tx.send(request);
                tokio::time::sleep(spec.delay).await;
                if spec.status == 0 {
                    // Simulate a request accepted by the server whose response
                    // is lost before the client can observe its lease.
                    continue;
                }
                let body = serde_json::to_string(&spec.body).unwrap();
                let reason = match spec.status {
                    200 => "OK",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    409 => "Conflict",
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    503 => "Service Unavailable",
                    _ => "Bad Request",
                };
                let retry = spec
                    .retry_after
                    .map(|value| format!("Retry-After: {value}\r\n"))
                    .unwrap_or_default();
                let response = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    spec.status,
                    reason,
                    retry,
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("http://{address}"), captured_rx)
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            let read = stream.read(&mut buffer).await.unwrap();
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if bytes.len() >= header_end + 4 + content_length {
                break;
            }
        }
        String::from_utf8(bytes).unwrap()
    }

    fn response(owner: Uuid, generation: u64, status: &str, age_seconds: i64) -> Value {
        let received_at = Utc::now();
        let last_seen = received_at - chrono::Duration::seconds(age_seconds);
        let expires = last_seen + chrono::Duration::seconds(90);
        let closed = (status == "offline").then(|| received_at.to_rfc3339());
        json!({
            "data": {
                "deviceId": DEVICE,
                "displayName": "Company OS Mac",
                "clientKind": "desktop",
                "status": status,
                "clientVersion": VERSION,
                "approvedCapabilities": [{
                    "id": CAPABILITY,
                    "label": "Capture and upload audio",
                    "clientAction": "audio_capture_and_upload",
                    "executionAuthority": "server",
                    "serverOutcome": "transcription"
                }],
                "lease": {
                    "processOwnerId": owner,
                    "leaseGeneration": generation,
                    "manifestDigest": MANIFEST_DIGEST,
                    "acquiredAt": last_seen.to_rfc3339(),
                    "lastSeenAt": last_seen.to_rfc3339(),
                    "expiresAt": expires.to_rfc3339(),
                    "closedAt": closed
                }
            }
        })
    }

    fn enabled_control() -> (
        watch::Sender<PresenceControl>,
        watch::Receiver<PresenceControl>,
    ) {
        watch::channel(PresenceControl {
            enabled: true,
            exiting: false,
        })
    }

    #[test]
    fn exact_contract_envelopes_exclude_server_owned_identity() {
        assert_eq!(RENEWAL_CADENCE, Duration::from_secs(30));
        assert_eq!(EXPECTED_LEASE_TTL, Duration::from_secs(90));
        let owner = Uuid::parse_str(OWNER).unwrap();
        let acquire = serde_json::to_value(AcquireRequest {
            process_owner_id: owner,
            capabilities: [CAPABILITY],
            manifest_digest: MANIFEST_DIGEST,
            client_version: VERSION,
        })
        .unwrap();
        assert_eq!(
            acquire,
            json!({
                "processOwnerId": OWNER,
                "capabilities": [CAPABILITY],
                "manifestDigest": MANIFEST_DIGEST,
                "clientVersion": VERSION
            })
        );
        assert!(acquire.get("deviceId").is_none());
        assert!(acquire.get("tokenId").is_none());

        let fence = serde_json::to_value(FenceRequest {
            process_owner_id: owner,
            lease_generation: 7,
            manifest_digest: MANIFEST_DIGEST,
        })
        .unwrap();
        assert_eq!(
            fence,
            json!({
                "processOwnerId": OWNER,
                "leaseGeneration": 7,
                "manifestDigest": MANIFEST_DIGEST
            })
        );
    }

    #[test]
    fn validates_capability_digest_generation_and_conservative_expiry() {
        let owner = Uuid::parse_str(OWNER).unwrap();
        let device = Uuid::parse_str(DEVICE).unwrap();
        let dto: SuccessEnvelope<DevicePresenceDto> =
            serde_json::from_value(response(owner, 4, "online", 10)).unwrap();
        let operation_started = Instant::now() - Duration::from_secs(7);
        let lease = validate_presence(
            dto.data,
            device,
            owner,
            VERSION,
            GenerationExpectation::HigherThan(Some(3)),
            operation_started,
        )
        .unwrap();
        let remaining = lease.expires_at.saturating_duration_since(Instant::now());
        assert!(remaining <= Duration::from_secs(83));
        assert!(remaining > Duration::from_secs(81));

        let equal: SuccessEnvelope<DevicePresenceDto> =
            serde_json::from_value(response(owner, 3, "online", 0)).unwrap();
        assert!(matches!(
            validate_presence(
                equal.data,
                device,
                owner,
                VERSION,
                GenerationExpectation::HigherThan(Some(3)),
                Instant::now(),
            ),
            Err(AttemptError::Contract)
        ));

        let mut bad = response(owner, 4, "online", 0);
        bad["data"]["approvedCapabilities"][0]["executionAuthority"] = json!("client");
        let bad: SuccessEnvelope<DevicePresenceDto> = serde_json::from_value(bad).unwrap();
        assert!(validate_presence(
            bad.data,
            device,
            owner,
            VERSION,
            GenerationExpectation::Exact(4),
            Instant::now(),
        )
        .is_err());

        let mut wrong_device = response(owner, 4, "online", 0);
        wrong_device["data"]["deviceId"] = json!(OWNER);
        let wrong_device: SuccessEnvelope<DevicePresenceDto> =
            serde_json::from_value(wrong_device).unwrap();
        assert!(validate_presence(
            wrong_device.data,
            device,
            owner,
            VERSION,
            GenerationExpectation::Exact(4),
            Instant::now(),
        )
        .is_err());

        // Server wall-clock skew does not change the local monotonic budget;
        // only the exact server-side 90-second timestamp delta is trusted.
        let mut skewed = response(owner, 5, "online", 0);
        let future = Utc::now() + chrono::Duration::days(2);
        skewed["data"]["lease"]["acquiredAt"] = json!(future.to_rfc3339());
        skewed["data"]["lease"]["lastSeenAt"] = json!(future.to_rfc3339());
        skewed["data"]["lease"]["expiresAt"] =
            json!((future + chrono::Duration::seconds(90)).to_rfc3339());
        let skewed: SuccessEnvelope<DevicePresenceDto> = serde_json::from_value(skewed).unwrap();
        let skew_start = Instant::now();
        let skewed = validate_presence(
            skewed.data,
            device,
            owner,
            VERSION,
            GenerationExpectation::HigherThan(Some(4)),
            skew_start,
        )
        .unwrap();
        assert!(skewed.expires_at <= skew_start + EXPECTED_LEASE_TTL);
    }

    #[test]
    fn generation_fence_resets_only_for_a_different_keychain_device() {
        assert_eq!(
            previous_generation_for_device(Some(DEVICE), DEVICE, Some(8)),
            Some(8)
        );
        assert_eq!(
            previous_generation_for_device(
                Some(DEVICE),
                "33333333-3333-4333-8333-333333333333",
                Some(8)
            ),
            None
        );
        assert!(lease_credential_changed(
            "coext_same",
            DEVICE,
            "coext_same",
            "33333333-3333-4333-8333-333333333333"
        ));
        assert!(lease_credential_changed(
            "coext_old",
            DEVICE,
            "coext_new",
            DEVICE
        ));
    }

    #[tokio::test]
    async fn real_http_seam_sends_bearer_only_in_header_and_exact_post() {
        let owner = Uuid::parse_str(OWNER).unwrap();
        let (base_url, mut captured) = fixture_server(vec![ResponseSpec {
            status: 200,
            retry_after: None,
            body: response(owner, 1, "online", 0),
            delay: Duration::ZERO,
        }])
        .await;
        let request = AcquireRequest {
            process_owner_id: owner,
            capabilities: [CAPABILITY],
            manifest_digest: MANIFEST_DIGEST,
            client_version: VERSION,
        };
        let (_control_tx, mut control) = enabled_control();
        let dto = send_with_retries(
            &reqwest::Client::new(),
            &base_url,
            Method::POST,
            TOKEN,
            &request,
            None,
            &mut control,
        )
        .await
        .unwrap();
        validate_presence(
            dto,
            Uuid::parse_str(DEVICE).unwrap(),
            owner,
            VERSION,
            GenerationExpectation::HigherThan(None),
            Instant::now(),
        )
        .unwrap();
        let wire = captured.recv().await.unwrap();
        let (headers, body) = wire.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("POST /api/copilot/devices/presence HTTP/1.1"));
        assert!(headers
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {TOKEN}")));
        assert!(!body.contains(TOKEN));
        assert!(!body.contains("deviceId"));
        assert!(!body.contains("tokenId"));
    }

    #[tokio::test]
    async fn bounded_429_and_5xx_retries_keep_one_process_owner() {
        let owner = Uuid::parse_str(OWNER).unwrap();
        let (base_url, mut captured) = fixture_server(vec![
            ResponseSpec {
                status: 429,
                retry_after: Some("0"),
                body: json!({"error":{"code":"rate_limited","message":"later"}}),
                delay: Duration::ZERO,
            },
            ResponseSpec {
                status: 503,
                retry_after: None,
                body: json!({"error":{"code":"unavailable","message":"later"}}),
                delay: Duration::ZERO,
            },
            ResponseSpec {
                status: 200,
                retry_after: None,
                body: response(owner, 1, "online", 0),
                delay: Duration::ZERO,
            },
        ])
        .await;
        let request = AcquireRequest {
            process_owner_id: owner,
            capabilities: [CAPABILITY],
            manifest_digest: MANIFEST_DIGEST,
            client_version: VERSION,
        };
        let (_control_tx, mut control) = enabled_control();
        send_with_retries(
            &reqwest::Client::new(),
            &base_url,
            Method::POST,
            TOKEN,
            &request,
            None,
            &mut control,
        )
        .await
        .unwrap();
        for _ in 0..3 {
            let wire = captured.recv().await.unwrap();
            assert!(wire.contains(OWNER));
        }
        assert!(captured.try_recv().is_err());
    }

    #[tokio::test]
    async fn lost_response_retry_subtracts_total_monotonic_operation_time() {
        let owner = Uuid::parse_str(OWNER).unwrap();
        let device = Uuid::parse_str(DEVICE).unwrap();
        let (base_url, mut captured) = fixture_server(vec![
            ResponseSpec {
                status: 0,
                retry_after: None,
                body: json!({}),
                delay: Duration::from_millis(100),
            },
            ResponseSpec {
                status: 200,
                retry_after: None,
                body: response(owner, 2, "online", 0),
                delay: Duration::from_millis(100),
            },
        ])
        .await;
        let request = AcquireRequest {
            process_owner_id: owner,
            capabilities: [CAPABILITY],
            manifest_digest: MANIFEST_DIGEST,
            client_version: VERSION,
        };
        let (_control_tx, mut control) = enabled_control();
        let operation_started = Instant::now();
        let dto = send_with_retries(
            &reqwest::Client::new(),
            &base_url,
            Method::POST,
            TOKEN,
            &request,
            None,
            &mut control,
        )
        .await
        .unwrap();
        let elapsed = operation_started.elapsed();
        assert!(elapsed >= Duration::from_millis(1_100));
        let lease = validate_presence(
            dto,
            device,
            owner,
            VERSION,
            GenerationExpectation::HigherThan(Some(1)),
            operation_started,
        )
        .unwrap();
        assert!(lease.expires_at <= operation_started + EXPECTED_LEASE_TTL);
        assert!(
            lease.expires_at.saturating_duration_since(Instant::now())
                < EXPECTED_LEASE_TTL - Duration::from_secs(1)
        );
        let first = captured.recv().await.unwrap();
        let second = captured.recv().await.unwrap();
        assert!(first.contains(OWNER));
        assert!(second.contains(OWNER));
    }

    #[tokio::test]
    async fn retry_after_is_capped_and_pause_interrupts_retry_sleep() {
        let owner = Uuid::parse_str(OWNER).unwrap();
        let (base_url, _) = fixture_server(vec![ResponseSpec {
            status: 429,
            retry_after: Some("9999"),
            body: json!({"error":{"code":"rate_limited","message":"later"}}),
            delay: Duration::ZERO,
        }])
        .await;
        let request = AcquireRequest {
            process_owner_id: owner,
            capabilities: [CAPABILITY],
            manifest_digest: MANIFEST_DIGEST,
            client_version: VERSION,
        };
        let (control_tx, mut control) = enabled_control();
        let client = reqwest::Client::new();
        let future = send_with_retries(
            &client,
            &base_url,
            Method::POST,
            TOKEN,
            &request,
            None,
            &mut control,
        );
        tokio::pin!(future);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(50)) => {
                control_tx.send_replace(PresenceControl { enabled: false, exiting: false });
            }
            result = &mut future => panic!("retry returned before pause: {result:?}"),
        }
        assert!(matches!(future.await, Err(AttemptError::Interrupted)));
    }

    #[tokio::test]
    async fn auth_conflict_transport_and_malformed_responses_fail_closed() {
        let owner = Uuid::parse_str(OWNER).unwrap();
        for (status, expected) in [(401, "auth"), (403, "auth"), (409, "conflict")] {
            let (base_url, _) = fixture_server(vec![ResponseSpec {
                status,
                retry_after: None,
                body: json!({"error":{"code":"forbidden","message":"no"}}),
                delay: Duration::ZERO,
            }])
            .await;
            let result = send_once::<_, DevicePresenceDto>(
                &reqwest::Client::new(),
                &base_url,
                Method::PATCH,
                TOKEN,
                &FenceRequest {
                    process_owner_id: owner,
                    lease_generation: 1,
                    manifest_digest: MANIFEST_DIGEST,
                },
            )
            .await;
            assert!(match expected {
                "auth" => matches!(result, Err(AttemptError::AuthTerminal)),
                _ => matches!(result, Err(AttemptError::Conflict)),
            });
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unreachable = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let transport = send_once::<_, DevicePresenceDto>(
            &reqwest::Client::new(),
            &unreachable,
            Method::POST,
            TOKEN,
            &json!({}),
        )
        .await;
        assert!(matches!(transport, Err(AttemptError::Retryable { .. })));

        let (base_url, _) = fixture_server(vec![ResponseSpec {
            status: 200,
            retry_after: None,
            body: json!({"data": response(owner, 1, "online", 0)["data"].clone(), "extra": true}),
            delay: Duration::ZERO,
        }])
        .await;
        let malformed = send_once::<_, DevicePresenceDto>(
            &reqwest::Client::new(),
            &base_url,
            Method::POST,
            TOKEN,
            &json!({}),
        )
        .await;
        assert!(matches!(malformed, Err(AttemptError::Contract)));
    }

    #[tokio::test]
    async fn exact_delete_closes_fence_and_crash_path_emits_no_delete() {
        let owner = Uuid::parse_str(OWNER).unwrap();
        let (base_url, mut captured) = fixture_server(vec![ResponseSpec {
            status: 200,
            retry_after: None,
            body: response(owner, 9, "offline", 0),
            delay: Duration::ZERO,
        }])
        .await;
        let dto = send_once::<_, DevicePresenceDto>(
            &reqwest::Client::new(),
            &base_url,
            Method::DELETE,
            TOKEN,
            &FenceRequest {
                process_owner_id: owner,
                lease_generation: 9,
                manifest_digest: MANIFEST_DIGEST,
            },
        )
        .await
        .unwrap();
        validate_closed_presence(dto, Uuid::parse_str(DEVICE).unwrap(), owner, 9).unwrap();
        let mut misbound = response(owner, 9, "offline", 0);
        misbound["data"]["deviceId"] = json!(OWNER);
        let misbound: SuccessEnvelope<DevicePresenceDto> =
            serde_json::from_value(misbound).unwrap();
        assert!(validate_closed_presence(
            misbound.data,
            Uuid::parse_str(DEVICE).unwrap(),
            owner,
            9
        )
        .is_err());
        let wire = captured.recv().await.unwrap();
        assert!(wire.starts_with("DELETE /api/copilot/devices/presence HTTP/1.1"));
        let body = wire.split_once("\r\n\r\n").unwrap().1;
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap(),
            json!({
                "processOwnerId": OWNER,
                "leaseGeneration": 9,
                "manifestDigest": MANIFEST_DIGEST
            })
        );
        // LeaseState deliberately has no Drop implementation. An abrupt
        // process loss therefore cannot emit HTTP and relies on server expiry.
        {
            let _crashed_process_lease = LeaseState {
                lease_generation: 9,
                expires_at: Instant::now() + EXPECTED_LEASE_TTL,
                manifest_digest: MANIFEST_DIGEST,
            };
        }
        assert!(captured.try_recv().is_err());
    }

    #[tokio::test]
    async fn lifecycle_is_single_loop_and_failed_disconnect_can_resume() {
        let started = AtomicBool::new(false);
        assert!(claim_loop_start(&started));
        assert!(!claim_loop_start(&started));

        let manager = DevicePresenceManager::default();
        manager.resume();
        assert!(manager.inner.control.borrow().enabled);
        manager
            .inner
            .action_fence
            .send_replace(Some(LiveDeviceActionFence {
                process_owner_id: manager.inner.process_owner_id,
                lease_generation: 1,
                manifest_digest: MANIFEST_DIGEST,
                device_id: Uuid::parse_str(DEVICE).unwrap(),
                token_prefix: "coext_test".to_string(),
                expires_at: Instant::now() + EXPECTED_LEASE_TTL,
            }));
        manager.pause_and_close(false).await;
        assert!(!manager.inner.control.borrow().enabled);
        assert!(manager.inner.action_fence.borrow().is_none());
        // Failed revocation keeps the credential authoritative; the command
        // follows this transition and resumes the existing loop.
        manager.resume();
        assert!(manager.inner.control.borrow().enabled);
        // Successful disconnect does not call resume.
        manager.pause_and_close(false).await;
        assert!(!manager.inner.control.borrow().enabled);
        // Actual app Exit is terminal; later window/reconnect signals cannot
        // create or reactivate another loop.
        manager.pause_and_close(true).await;
        manager.resume();
        assert!(manager.inner.control.borrow().exiting);
        assert!(!manager.inner.control.borrow().enabled);
    }

    #[test]
    fn production_composition_break_wire_contract() {
        let root = include_str!("lib.rs");
        let auth = include_str!("company_os.rs");
        let presence = include_str!("company_os_presence.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let action = include_str!("company_os_device_action.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();

        assert!(root.contains(".manage(company_os_presence::DevicePresenceManager::default())"));
        assert!(root.contains("pub mod company_os_device_action;"));
        assert!(root.contains("company_os_presence::setup(app);"));
        assert!(root.contains("block_on(company_os_presence::shutdown(app))"));
        assert_eq!(
            root.matches("company_os_presence::shutdown(app)").count(),
            1
        );
        assert!(auth.contains("company_os_presence::resume(&app)"));
        assert!(auth.contains("company_os_presence::pause(&app).await"));
        assert!(presence.contains("poll_and_claim_if_live"));
        assert!(presence.contains("DeviceActionPoll::Claimed(claimed)"));
        assert!(presence.contains("execute_claimed_action"));
        assert!(!presence.contains("hermes_bridge::"));
        assert!(!action.contains("hermes_bridge::"));
    }
}
