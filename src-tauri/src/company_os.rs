//! Company OS desktop authentication and API boundary.
//!
//! The browser mints a short-lived, single-use authorization code for the
//! signed-in user and hands it back through the `companyos://connect` deep
//! link. This module proves possession of the PKCE verifier, redeems the code
//! for a server-selected desktop profile, and stores the bearer plus its safe
//! device-binding metadata in separate macOS Keychain entries. The browser and
//! webview never receive the bearer; the webview receives status metadata only.

use crate::domain::types::AppError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{sync::OnceLock, time::Duration};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

const KEYCHAIN_SERVICE: &str = "ai.goodads.companyos.desktop";
const KEYCHAIN_USER: &str = "external-api-token";
const KEYCHAIN_METADATA_USER: &str = "connection-metadata-v1";
const KEYCHAIN_PROBE_SERVICE: &str = "ai.goodads.companyos.desktop.availability";
const KEYCHAIN_PROBE_USER: &str = "preflight";
const DEFAULT_COMPANY_OS_URL: &str = "http://127.0.0.1:3000";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(300);
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const REDEEM_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(20);
const REDEEM_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(1)];
const REDEEM_RATE_LIMIT_DELAY: Duration = Duration::from_secs(60);
const AUTHORIZATION_CODE_PREFIX: &str = "coauth_";
const TOKEN_PREFIX: &str = "coext_";
const CONVERSATION_CLIENT_PROFILE: &str = "conversation-v1";
const CONVERSATION_SCOPES: [&str; 2] = ["ext.voice", "copilot.use"];
const DEVICE_ACTION_ID_HEADER: &str = "x-company-os-device-action-id";
const DEVICE_ACTION_PAYLOAD_DIGEST_HEADER: &str = "x-company-os-device-action-payload-digest";
const DEVICE_ACTION_CLAIM_GENERATION_HEADER: &str = "x-company-os-device-action-claim-generation";
const DEVICE_ACTION_PROCESS_OWNER_HEADER: &str = "x-company-os-device-action-process-owner-id";
const DEVICE_ACTION_LEASE_GENERATION_HEADER: &str = "x-company-os-device-action-lease-generation";
const DEVICE_ACTION_MANIFEST_DIGEST_HEADER: &str = "x-company-os-device-action-manifest-digest";
const STATE_RANDOM_BYTES: usize = 24;
const PKCE_RANDOM_BYTES: usize = 32;
const BUILD_COMPANY_OS_WEB_URL: Option<&str> = option_env!("COMPANY_OS_WEB_URL");
const BUILD_COMPANY_OS_API_URL: Option<&str> = option_env!("COMPANY_OS_API_URL");

static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

#[derive(Default)]
pub struct ConnectFlow {
    cancel: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    callback: std::sync::Mutex<Option<mpsc::UnboundedSender<String>>>,
}

#[derive(Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AccountStatus {
    signed_in: bool,
    configured: bool,
    company_os: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<AccountUser>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountUser {
    id: String,
    handle: String,
    email: String,
    display_name: String,
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope<T> {
    data: Option<T>,
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    code: String,
    message: String,
}

#[derive(Debug, Deserialize)]
struct HealthData {
    user: HealthUser,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RedeemRequest<'a> {
    authorization_code: &'a str,
    code_verifier: &'a str,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RedeemData {
    token: String,
    token_prefix: String,
    expires_at: String,
    scopes: Vec<String>,
    client_profile: String,
    device_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RevokeData {
    revoked: bool,
    token_prefix: String,
    revoked_at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionMetadata {
    pub token_prefix: String,
    pub expires_at: String,
    pub scopes: Vec<String>,
    pub client_profile: String,
    pub device_id: String,
}

struct PkceAttempt {
    state: String,
    verifier: Zeroizing<String>,
    challenge: String,
}

impl PkceAttempt {
    fn new() -> Self {
        let verifier = Zeroizing::new(random_b64url(PKCE_RANDOM_BYTES));
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self {
            state: random_b64url(STATE_RANDOM_BYTES),
            verifier,
            challenge,
        }
    }

    fn redirect_uri(&self) -> String {
        format!(
            "companyos://connect?state={}",
            urlencoding::encode(&self.state)
        )
    }

    fn browser_url(&self) -> String {
        format!(
            "{}/settings/extension-connect?client=desktop&client_profile={}&redirect_uri={}&code_challenge={}",
            web_url(),
            CONVERSATION_CLIENT_PROFILE,
            urlencoding::encode(&self.redirect_uri()),
            urlencoding::encode(&self.challenge),
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HealthUser {
    id: String,
    email: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptionResult {
    pub invocation_id: String,
    pub text: String,
    pub provider: String,
    pub language: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeviceActionTranscriptionAuthority {
    pub action_id: uuid::Uuid,
    pub payload_digest: String,
    pub claim_generation: u64,
    pub process_owner_id: uuid::Uuid,
    pub lease_generation: u64,
    pub manifest_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreparedTranscriptionMultipart {
    content_type: String,
    body: Vec<u8>,
}

#[tauri::command]
pub async fn company_os_status_local() -> Result<AccountStatus, AppError> {
    Ok(local_status(load_token().await?))
}

#[tauri::command]
pub async fn company_os_status() -> Result<AccountStatus, AppError> {
    let Some(token) = load_token().await? else {
        return Ok(local_status(None));
    };
    fetch_status(&token).await
}

#[tauri::command]
pub async fn company_os_connect(
    app: tauri::AppHandle,
    flow: tauri::State<'_, ConnectFlow>,
) -> Result<AccountStatus, AppError> {
    // Prove the credential store can accept and remove an item before the
    // browser can mint a reusable bearer. Otherwise a locked Keychain leaves
    // an orphaned server token that the desktop can neither retain nor revoke.
    ensure_keychain_writable().await?;
    let attempt = PkceAttempt::new();
    let login_url = attempt.browser_url();

    let (callback_tx, mut callback_rx) = mpsc::unbounded_channel::<String>();
    if let Ok(mut slot) = flow.callback.lock() {
        *slot = Some(callback_tx);
    }
    if let Err(error) = crate::os_accounts::open_in_browser(&login_url) {
        clear_flow(&flow);
        return Err(error);
    }

    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    if let Ok(mut slot) = flow.cancel.lock() {
        *slot = Some(cancel_tx);
    }
    let outcome = tokio::select! {
        result = tokio::time::timeout(
            CONNECT_TIMEOUT,
            await_authorization_code(&mut callback_rx, &attempt.state),
        ) => {
            result.unwrap_or_else(|_| Err(AppError::new(
                "company_os_connect_timed_out",
                "Company OS connection timed out. Please try again.",
            )))
        }
        _ = cancel_rx => Err(AppError::new(
            "company_os_connect_canceled",
            "Company OS connection canceled.",
        )),
    };
    clear_flow(&flow);

    let authorization_code = Zeroizing::new(outcome?);
    let credential = redeem_authorization_code(&authorization_code, &attempt.verifier).await?;
    let token = Zeroizing::new(credential.token.clone());
    store_credential(&credential).await?;
    let status = fetch_status(&token).await?;
    crate::company_os_presence::resume(&app);
    Ok(status)
}

#[tauri::command]
pub fn company_os_cancel_connect(flow: tauri::State<'_, ConnectFlow>) -> Result<(), AppError> {
    clear_flow(&flow);
    Ok(())
}

#[tauri::command]
pub async fn company_os_disconnect(app: tauri::AppHandle) -> Result<(), AppError> {
    crate::company_os_presence::pause(&app).await;
    let token = match load_token().await {
        Ok(token) => token,
        Err(error) => {
            crate::company_os_presence::resume(&app);
            return Err(error);
        }
    };
    let Some(token) = token else {
        return delete_credential().await;
    };
    if let Err(error) = revoke_token_at(http_client(), &api_url(), &token).await {
        // Revocation did not take effect and the existing Keychain credential
        // is still authoritative, so restore presence rather than leaving a
        // connected desktop silently paused.
        crate::company_os_presence::resume(&app);
        return Err(error);
    }
    delete_credential().await
}

#[tauri::command]
pub async fn company_os_connection_metadata() -> Result<Option<ConnectionMetadata>, AppError> {
    load_connection_metadata().await
}

pub async fn access_token() -> Result<String, AppError> {
    load_token().await?.ok_or_else(|| {
        AppError::new(
            "company_os_not_connected",
            "Connect Company OS before using dictation.",
        )
    })
}

/// Reads the existing PKCE-issued conversation credential through the native
/// credential boundary. The bearer exists only in zeroizing request memory;
/// callers must never retain it in managed application state.
pub(crate) async fn conversation_credential(
) -> Result<(Zeroizing<String>, ConnectionMetadata), AppError> {
    let token = Zeroizing::new(access_token().await?);
    let metadata = load_connection_metadata().await?.ok_or_else(|| {
        AppError::new(
            "company_os_reconnect_required",
            "Reconnect Company OS on this Mac.",
        )
    })?;
    if metadata.client_profile != CONVERSATION_CLIENT_PROFILE
        || metadata
            .scopes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            != CONVERSATION_SCOPES
        || !token.starts_with(&metadata.token_prefix)
    {
        return Err(AppError::new(
            "company_os_reconnect_required",
            "Reconnect Company OS on this Mac.",
        ));
    }
    Ok((token, metadata))
}

pub async fn transcribe_audio(
    audio: Vec<u8>,
    filename: &str,
    mime_type: &str,
    language: Option<&str>,
    context: Option<&str>,
    idempotency_key: &str,
) -> Result<TranscriptionResult, AppError> {
    let token = access_token().await?;
    transcribe_audio_at(
        http_client(),
        &api_url(),
        &token,
        audio,
        filename,
        mime_type,
        language,
        context,
        idempotency_key,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn transcribe_audio_at(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    audio: Vec<u8>,
    filename: &str,
    mime_type: &str,
    language: Option<&str>,
    context: Option<&str>,
    idempotency_key: &str,
    device_action: Option<&DeviceActionTranscriptionAuthority>,
) -> Result<TranscriptionResult, AppError> {
    let idempotency_key = uuid::Uuid::parse_str(idempotency_key)
        .map_err(|_| {
            AppError::new(
                "company_os_request_invalid",
                "Transcription request identity must be a UUID.",
            )
        })?
        .to_string();
    let prepared = prepare_transcription_multipart(
        &audio,
        filename,
        mime_type,
        language,
        context,
        &idempotency_key,
    )?;
    let mut request = client
        .post(format!(
            "{}/api/ext/v2/voice/transcribe",
            base_url.trim_end_matches('/')
        ))
        .bearer_auth(token)
        .header("Idempotency-Key", &idempotency_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, prepared.content_type)
        .header(reqwest::header::CACHE_CONTROL, "no-store")
        .body(prepared.body);
    if let Some(authority) = device_action {
        validate_device_action_transcription_authority(authority)?;
        request = request
            .header(DEVICE_ACTION_ID_HEADER, authority.action_id.to_string())
            .header(
                DEVICE_ACTION_PAYLOAD_DIGEST_HEADER,
                &authority.payload_digest,
            )
            .header(
                DEVICE_ACTION_CLAIM_GENERATION_HEADER,
                authority.claim_generation,
            )
            .header(
                DEVICE_ACTION_PROCESS_OWNER_HEADER,
                authority.process_owner_id.to_string(),
            )
            .header(
                DEVICE_ACTION_LEASE_GENERATION_HEADER,
                authority.lease_generation,
            )
            .header(
                DEVICE_ACTION_MANIFEST_DIGEST_HEADER,
                &authority.manifest_digest,
            );
    }
    let response = request
        .send()
        .await
        .map_err(|error| AppError::new("company_os_unavailable", error.to_string()))?;
    match parse_response(response).await {
        Err(error) if error.code == "company_os_unauthorized" => {
            delete_token().await?;
            Err(error)
        }
        result => result,
    }
}

fn validate_device_action_transcription_authority(
    authority: &DeviceActionTranscriptionAuthority,
) -> Result<(), AppError> {
    let digest_is_valid = authority.payload_digest.len() == 64
        && authority
            .payload_digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    let manifest_is_valid = authority
        .manifest_digest
        .strip_prefix("sha256:")
        .is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
    if authority.claim_generation == 0
        || authority.lease_generation == 0
        || !digest_is_valid
        || !manifest_is_valid
    {
        return Err(AppError::new(
            "company_os_request_invalid",
            "Device transcription authority is invalid.",
        ));
    }
    Ok(())
}

fn prepare_transcription_multipart(
    audio: &[u8],
    filename: &str,
    mime_type: &str,
    language: Option<&str>,
    context: Option<&str>,
    idempotency_key: &str,
) -> Result<PreparedTranscriptionMultipart, AppError> {
    let filename = safe_multipart_filename(filename);
    let language = language.map(str::trim).filter(|value| !value.is_empty());
    let context = context.map(str::trim).filter(|value| !value.is_empty());
    if !matches!(
        mime_type,
        "audio/flac"
            | "audio/mp4"
            | "audio/mpeg"
            | "audio/ogg"
            | "audio/wav"
            | "audio/webm"
            | "audio/x-m4a"
    ) || language.is_some_and(|value| value.contains('\0'))
        || context.is_some_and(|value| value.contains('\0'))
    {
        return Err(AppError::new(
            "company_os_request_invalid",
            "Transcription multipart input is invalid.",
        ));
    }

    let boundary = deterministic_multipart_boundary(
        audio,
        language.unwrap_or_default().as_bytes(),
        context.unwrap_or_default().as_bytes(),
        idempotency_key,
    )?;
    let mut body = Vec::with_capacity(
        audio.len() + language.map_or(0, str::len) + context.map_or(0, str::len) + 1_024,
    );
    append_multipart_header(
        &mut body,
        &boundary,
        &format!(
            "Content-Disposition: form-data; name=\"audio\"; filename=\"{filename}\"\r\nContent-Type: {mime_type}\r\n\r\n"
        ),
    );
    body.extend_from_slice(audio);
    body.extend_from_slice(b"\r\n");
    if let Some(language) = language {
        append_multipart_text(&mut body, &boundary, "language", language);
    }
    if let Some(context) = context {
        append_multipart_text(&mut body, &boundary, "context", context);
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Ok(PreparedTranscriptionMultipart {
        content_type: format!("multipart/form-data; boundary={boundary}"),
        body,
    })
}

fn append_multipart_header(body: &mut Vec<u8>, boundary: &str, header: &str) {
    body.extend_from_slice(format!("--{boundary}\r\n{header}").as_bytes());
}

fn append_multipart_text(body: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    append_multipart_header(
        body,
        boundary,
        &format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n"),
    );
    body.extend_from_slice(value.as_bytes());
    body.extend_from_slice(b"\r\n");
}

fn deterministic_multipart_boundary(
    audio: &[u8],
    language: &[u8],
    context: &[u8],
    idempotency_key: &str,
) -> Result<String, AppError> {
    for counter in 0_u16..=u16::MAX {
        let mut digest = Sha256::new();
        digest.update(b"company-os.desktop.transcription-multipart.v1\0");
        digest.update(idempotency_key.as_bytes());
        digest.update(counter.to_be_bytes());
        let boundary = format!("company-os-{:x}", digest.finalize());
        let boundary_bytes = boundary.as_bytes();
        if !contains_bytes(audio, boundary_bytes)
            && !contains_bytes(language, boundary_bytes)
            && !contains_bytes(context, boundary_bytes)
        {
            return Ok(boundary);
        }
    }
    Err(AppError::new(
        "company_os_request_invalid",
        "Could not construct a safe transcription request.",
    ))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn safe_multipart_filename(filename: &str) -> String {
    let basename = std::path::Path::new(filename)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("audio.bin");
    let mut safe = basename
        .chars()
        .take(120)
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if safe.is_empty() || safe == "." || safe == ".." {
        safe = "audio.bin".to_string();
    }
    safe
}

pub fn setup_deep_link(app: &tauri::App) {
    use tauri_plugin_deep_link::DeepLinkExt;

    let app_handle = app.handle().clone();
    app.deep_link().on_open_url(move |event| {
        for url in event.urls() {
            dispatch_deep_link(&app_handle, &url);
        }
    });
}

/// Forward a parsed Company OS callback to the in-flight PKCE exchange.
///
/// This is also called explicitly from the single-instance callback. Some
/// packaged macOS launches deliver the URL only in the second process argv;
/// relying exclusively on the deep-link plugin's forwarded event leaves the
/// authorization minted but permanently unredeemed in that case.
pub fn dispatch_deep_link(app: &tauri::AppHandle, url: &reqwest::Url) -> bool {
    use tauri::Manager;

    if !is_connect_callback(url) {
        return false;
    }
    let Some(flow) = app.try_state::<ConnectFlow>() else {
        return false;
    };
    let sender = flow
        .callback
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().cloned());
    sender.is_some_and(|sender| sender.send(url.to_string()).is_ok())
}

fn is_connect_callback(url: &reqwest::Url) -> bool {
    url.scheme() == "companyos" && url.host_str() == Some("connect") && url.path().is_empty()
}

async fn await_authorization_code(
    callbacks: &mut mpsc::UnboundedReceiver<String>,
    expected_state: &str,
) -> Result<String, AppError> {
    while let Some(callback) = callbacks.recv().await {
        if let Some(code) = parse_callback_url(&callback, expected_state)? {
            return Ok(code);
        }
    }
    Err(AppError::new(
        "company_os_connect_interrupted",
        "Company OS connection was interrupted.",
    ))
}

fn parse_callback_url(input: &str, expected_state: &str) -> Result<Option<String>, AppError> {
    let Ok(url) = reqwest::Url::parse(input) else {
        return Ok(None);
    };
    if url.scheme() != "companyos" || url.host_str() != Some("connect") || url.path() != "" {
        return Ok(None);
    }
    let query_pairs = url.query_pairs().collect::<Vec<_>>();
    if query_pairs.iter().any(|(key, _)| key == "token") {
        return Err(AppError::new(
            "company_os_connect_invalid",
            "Company OS returned an unsafe connection callback.",
        ));
    }
    let states = query_pairs
        .iter()
        .filter_map(|(key, value)| (key == "state").then_some(value.as_ref()))
        .collect::<Vec<_>>();
    if states.as_slice() != [expected_state] {
        return Ok(None);
    }
    let fragment = url.fragment().unwrap_or_default();
    if fragment
        .split('&')
        .any(|pair| pair.split_once('=').is_some_and(|(key, _)| key == "token"))
    {
        return Err(AppError::new(
            "company_os_connect_invalid",
            "Company OS returned an unsafe connection callback.",
        ));
    }
    let code = fragment
        .split('&')
        .find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == "code").then_some(value)
        })
        .and_then(|value| urlencoding::decode(value).ok())
        .map(|value| value.into_owned())
        .filter(|value| valid_authorization_code(value))
        .ok_or_else(|| {
            AppError::new(
                "company_os_connect_invalid",
                "Company OS returned an invalid authorization code.",
            )
        })?;
    Ok(Some(code))
}

fn valid_authorization_code(code: &str) -> bool {
    valid_prefixed_b64url(code, AUTHORIZATION_CODE_PREFIX)
}

fn valid_token(token: &str) -> bool {
    valid_prefixed_b64url(token, TOKEN_PREFIX)
}

fn valid_prefixed_b64url(value: &str, prefix: &str) -> bool {
    let Some(body) = value.strip_prefix(prefix) else {
        return false;
    };
    body.len() == 43
        && body
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

async fn redeem_authorization_code(code: &str, verifier: &str) -> Result<RedeemData, AppError> {
    redeem_authorization_code_at(http_client(), &api_url(), code, verifier).await
}

async fn redeem_authorization_code_at(
    client: &reqwest::Client,
    base_url: &str,
    code: &str,
    verifier: &str,
) -> Result<RedeemData, AppError> {
    redeem_authorization_code_at_with_delays(client, base_url, code, verifier, &REDEEM_RETRY_DELAYS)
        .await
}

async fn redeem_authorization_code_at_with_delays(
    client: &reqwest::Client,
    base_url: &str,
    code: &str,
    verifier: &str,
    retry_delays: &[Duration],
) -> Result<RedeemData, AppError> {
    redeem_authorization_code_at_with_retry_policy(
        client,
        base_url,
        code,
        verifier,
        retry_delays,
        REDEEM_RATE_LIMIT_DELAY,
    )
    .await
}

async fn redeem_authorization_code_at_with_retry_policy(
    client: &reqwest::Client,
    base_url: &str,
    code: &str,
    verifier: &str,
    retry_delays: &[Duration],
    rate_limit_fallback: Duration,
) -> Result<RedeemData, AppError> {
    let endpoint = format!(
        "{}/api/ext/v1/connections/desktop/redeem",
        base_url.trim_end_matches('/')
    );
    let mut rate_limit_retried = false;
    for attempt in 0..=retry_delays.len() {
        let response = client
            .post(&endpoint)
            .timeout(REDEEM_ATTEMPT_TIMEOUT)
            .json(&RedeemRequest {
                authorization_code: code,
                code_verifier: verifier,
            })
            .send()
            .await;
        match response {
            Ok(response)
                if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                    && attempt < retry_delays.len()
                    && !rate_limit_retried =>
            {
                rate_limit_retried = true;
                let delay = retry_after_delay(response.headers(), rate_limit_fallback);
                tokio::time::sleep(delay).await;
            }
            Ok(response)
                if response.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE
                    && attempt < retry_delays.len() =>
            {
                tokio::time::sleep(retry_delays[attempt]).await;
            }
            Ok(response) => {
                let data: RedeemData = parse_response(response).await?;
                return validate_redeem_data(data);
            }
            Err(_) if attempt < retry_delays.len() => {
                tokio::time::sleep(retry_delays[attempt]).await;
            }
            Err(error) => {
                return Err(AppError::new("company_os_unavailable", error.to_string()));
            }
        }
    }
    unreachable!("the bounded redemption loop always returns on its final attempt")
}

fn retry_after_delay(headers: &reqwest::header::HeaderMap, fallback: Duration) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        // The authorization code has a three-minute lifetime. A server must
        // not suspend this recovery attempt beyond the accepted 60-second
        // capacity window.
        .map(|delay| delay.min(REDEEM_RATE_LIMIT_DELAY))
        .unwrap_or(fallback)
}

fn validate_redeem_data(data: RedeemData) -> Result<RedeemData, AppError> {
    let valid_prefix = data.token_prefix.chars().count() == 14
        && data.token.starts_with(&data.token_prefix)
        && data
            .token_prefix
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'));
    let valid_expiry = chrono::DateTime::parse_from_rfc3339(&data.expires_at)
        .is_ok_and(|expires_at| expires_at > chrono::Utc::now());
    let valid_device_id = uuid::Uuid::parse_str(&data.device_id).is_ok();
    if !valid_token(&data.token)
        || !valid_prefix
        || !valid_expiry
        || !valid_device_id
        || data.client_profile != CONVERSATION_CLIENT_PROFILE
        || data.scopes.iter().map(String::as_str).collect::<Vec<_>>() != CONVERSATION_SCOPES
    {
        return Err(AppError::new(
            "company_os_response_invalid",
            "Company OS returned invalid connection credentials.",
        ));
    }
    Ok(data)
}

async fn revoke_token_at(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Result<(), AppError> {
    let response = client
        .post(format!(
            "{}/api/ext/v2/token/revoke",
            base_url.trim_end_matches('/')
        ))
        .timeout(REDEEM_ATTEMPT_TIMEOUT)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| AppError::new("company_os_unavailable", error.to_string()))?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        // The token is already expired, revoked, or otherwise unusable. There is
        // no remaining server authority to preserve for another revocation try.
        return Ok(());
    }
    let data: RevokeData = parse_response(response).await?;
    let expected_prefix = token.chars().take(14).collect::<String>();
    let valid_revocation_time = chrono::DateTime::parse_from_rfc3339(&data.revoked_at).is_ok();
    if !data.revoked || data.token_prefix != expected_prefix || !valid_revocation_time {
        return Err(AppError::new(
            "company_os_response_invalid",
            "Company OS returned an invalid token revocation response.",
        ));
    }
    Ok(())
}

async fn fetch_status(token: &str) -> Result<AccountStatus, AppError> {
    let response = http_client()
        .get(format!("{}/api/ext/v2/health", api_url()))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| AppError::new("company_os_unavailable", error.to_string()))?;
    let health: HealthData = match parse_response(response).await {
        Ok(health) => health,
        Err(error) if error.code == "company_os_unauthorized" => {
            delete_credential().await?;
            return Ok(local_status(None));
        }
        Err(error) => return Err(error),
    };
    let handle = health
        .user
        .email
        .split('@')
        .next()
        .unwrap_or("company-os")
        .to_string();
    Ok(AccountStatus {
        signed_in: true,
        configured: configured(),
        company_os: true,
        user: Some(AccountUser {
            id: health.user.id,
            handle,
            display_name: health.user.email.clone(),
            email: health.user.email,
        }),
    })
}

pub(crate) async fn parse_response<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
) -> Result<T, AppError> {
    let status = response.status();
    let envelope = response
        .json::<ApiEnvelope<T>>()
        .await
        .map_err(|error| AppError::new("company_os_response_invalid", error.to_string()))?;
    if status.is_success() {
        return envelope.data.ok_or_else(|| {
            AppError::new(
                "company_os_response_invalid",
                "Company OS returned no response data.",
            )
        });
    }
    let error = envelope.error.unwrap_or(ApiError {
        code: "unknown".to_string(),
        message: format!("Company OS request failed with status {}.", status.as_u16()),
    });
    let code = if status == reqwest::StatusCode::UNAUTHORIZED {
        "company_os_unauthorized".to_string()
    } else {
        format!("company_os_{}", error.code)
    };
    Err(AppError::new(code, error.message))
}

fn local_status(token: Option<String>) -> AccountStatus {
    AccountStatus {
        signed_in: token.is_some(),
        configured: configured(),
        company_os: true,
        user: None,
    }
}

fn configured() -> bool {
    !web_url().is_empty() && !api_url().is_empty()
}

fn web_url() -> String {
    configured_url("COMPANY_OS_WEB_URL", BUILD_COMPANY_OS_WEB_URL)
}

pub(crate) fn api_url() -> String {
    configured_url("COMPANY_OS_API_URL", BUILD_COMPANY_OS_API_URL)
}

fn configured_url(key: &str, build_value: Option<&str>) -> String {
    crate::os_accounts::load_local_env();
    let runtime_value = std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty());
    select_configured_url(
        runtime_value.as_deref(),
        build_value,
        cfg!(debug_assertions),
    )
}

fn select_configured_url(
    runtime_value: Option<&str>,
    build_value: Option<&str>,
    debug_build: bool,
) -> String {
    let normalize = |value: &str| value.trim().trim_end_matches('/').to_string();
    let runtime_value = runtime_value
        .map(normalize)
        .filter(|value| !value.is_empty());
    let build_value = build_value.map(normalize).filter(|value| !value.is_empty());

    if debug_build {
        runtime_value.or(build_value)
    } else {
        // A release artifact is qualified against its baked endpoint. Do not
        // let a launcher or inherited shell environment silently redirect it.
        build_value.or(runtime_value)
    }
    .unwrap_or_else(|| {
        if debug_build {
            DEFAULT_COMPANY_OS_URL.to_string()
        } else {
            String::new()
        }
    })
}

fn random_b64url(bytes: usize) -> String {
    let mut buffer = vec![0_u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    URL_SAFE_NO_PAD.encode(buffer)
}

pub(crate) fn http_client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .user_agent("company-os-desktop/0.1")
            .build()
            .expect("Company OS HTTP client")
    })
}

fn clear_flow(flow: &tauri::State<'_, ConnectFlow>) {
    if let Ok(mut slot) = flow.cancel.lock() {
        if let Some(sender) = slot.take() {
            let _ = sender.send(());
        }
    }
    if let Ok(mut slot) = flow.callback.lock() {
        slot.take();
    }
}

async fn store_token(token: &str) -> Result<(), AppError> {
    validate_keychain_token(token)?;
    let token = token.to_string();
    tokio::task::spawn_blocking(move || {
        keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)
            .and_then(|entry| entry.set_password(&token))
    })
    .await
    .map_err(|error| AppError::new("company_os_keychain_write_failed", error.to_string()))?
    .map_err(|error| AppError::new("company_os_keychain_write_failed", error.to_string()))
}

async fn store_connection_metadata(metadata: &ConnectionMetadata) -> Result<(), AppError> {
    validate_connection_metadata(metadata)?;
    let encoded = serde_json::to_string(metadata)
        .map_err(|error| AppError::new("company_os_keychain_write_failed", error.to_string()))?;
    tokio::task::spawn_blocking(move || {
        keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_METADATA_USER)
            .and_then(|entry| entry.set_password(&encoded))
    })
    .await
    .map_err(|error| AppError::new("company_os_keychain_write_failed", error.to_string()))?
    .map_err(|error| AppError::new("company_os_keychain_write_failed", error.to_string()))
}

async fn store_credential(credential: &RedeemData) -> Result<(), AppError> {
    let metadata = ConnectionMetadata {
        token_prefix: credential.token_prefix.clone(),
        expires_at: credential.expires_at.clone(),
        scopes: credential.scopes.clone(),
        client_profile: credential.client_profile.clone(),
        device_id: credential.device_id.clone(),
    };
    store_token(&credential.token).await?;
    if let Err(error) = store_connection_metadata(&metadata).await {
        let _ = delete_token().await;
        return Err(error);
    }
    Ok(())
}

async fn ensure_keychain_writable() -> Result<(), AppError> {
    let probe = random_b64url(STATE_RANDOM_BYTES);
    tokio::task::spawn_blocking(move || -> Result<(), keyring::Error> {
        let entry = keyring::Entry::new(KEYCHAIN_PROBE_SERVICE, KEYCHAIN_PROBE_USER)?;
        entry.set_password(&probe)?;
        entry.delete_credential()
    })
    .await
    .map_err(|_| keychain_unavailable_error())?
    .map_err(|_| keychain_unavailable_error())
}

fn keychain_unavailable_error() -> AppError {
    AppError::new(
        "company_os_keychain_unavailable",
        "macOS Keychain is unavailable. Unlock your login Keychain and try again.",
    )
}

fn validate_keychain_token(token: &str) -> Result<(), AppError> {
    if valid_token(token) {
        Ok(())
    } else {
        Err(AppError::new(
            "company_os_keychain_write_failed",
            "Only a valid Company OS external bearer can be stored.",
        ))
    }
}

fn validate_connection_metadata(metadata: &ConnectionMetadata) -> Result<(), AppError> {
    let valid_prefix = metadata.token_prefix.chars().count() == 14
        && metadata
            .token_prefix
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'));
    let valid_expiry = chrono::DateTime::parse_from_rfc3339(&metadata.expires_at)
        .is_ok_and(|expires_at| expires_at > chrono::Utc::now());
    let valid_scopes = metadata
        .scopes
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        == CONVERSATION_SCOPES;
    if valid_prefix
        && valid_expiry
        && valid_scopes
        && metadata.client_profile == CONVERSATION_CLIENT_PROFILE
        && uuid::Uuid::parse_str(&metadata.device_id).is_ok()
    {
        Ok(())
    } else {
        Err(AppError::new(
            "company_os_keychain_read_failed",
            "Stored Company OS connection metadata is invalid.",
        ))
    }
}

async fn load_token() -> Result<Option<String>, AppError> {
    if cfg!(debug_assertions) {
        crate::os_accounts::load_local_env();
        if let Some(token) = std::env::var("COMPANY_OS_LOCAL_DEV_BEARER_TOKEN")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| valid_token(value))
        {
            return Ok(Some(token));
        }
    }
    tokio::task::spawn_blocking(|| {
        match keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)
            .and_then(|entry| entry.get_password())
        {
            Ok(token) if valid_token(&token) => Ok(Some(token)),
            Ok(_) => Err(AppError::new(
                "company_os_keychain_read_failed",
                "Stored Company OS credentials are invalid.",
            )),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(AppError::new(
                "company_os_keychain_read_failed",
                error.to_string(),
            )),
        }
    })
    .await
    .map_err(|error| AppError::new("company_os_keychain_read_failed", error.to_string()))?
}

pub(crate) async fn load_connection_metadata() -> Result<Option<ConnectionMetadata>, AppError> {
    tokio::task::spawn_blocking(|| {
        match keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_METADATA_USER)
            .and_then(|entry| entry.get_password())
        {
            Ok(encoded) => {
                let metadata =
                    serde_json::from_str::<ConnectionMetadata>(&encoded).map_err(|_| {
                        AppError::new(
                            "company_os_keychain_read_failed",
                            "Stored Company OS connection metadata is invalid.",
                        )
                    })?;
                validate_connection_metadata(&metadata)?;
                Ok(Some(metadata))
            }
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(AppError::new(
                "company_os_keychain_read_failed",
                error.to_string(),
            )),
        }
    })
    .await
    .map_err(|error| AppError::new("company_os_keychain_read_failed", error.to_string()))?
}

async fn delete_token() -> Result<(), AppError> {
    tokio::task::spawn_blocking(|| {
        match keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)
            .and_then(|entry| entry.delete_credential())
        {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(AppError::new(
                "company_os_keychain_delete_failed",
                error.to_string(),
            )),
        }
    })
    .await
    .map_err(|error| AppError::new("company_os_keychain_delete_failed", error.to_string()))?
}

async fn delete_connection_metadata() -> Result<(), AppError> {
    tokio::task::spawn_blocking(|| {
        match keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_METADATA_USER)
            .and_then(|entry| entry.delete_credential())
        {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(AppError::new(
                "company_os_keychain_delete_failed",
                error.to_string(),
            )),
        }
    })
    .await
    .map_err(|error| AppError::new("company_os_keychain_delete_failed", error.to_string()))?
}

pub(crate) async fn delete_credential() -> Result<(), AppError> {
    let token_result = delete_token().await;
    let metadata_result = delete_connection_metadata().await;
    token_result.and(metadata_result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn token() -> String {
        format!("{TOKEN_PREFIX}{}", "A".repeat(43))
    }

    fn authorization_code() -> String {
        format!("{AUTHORIZATION_CODE_PREFIX}{}", "B".repeat(43))
    }

    fn redeem_success_body() -> String {
        format!(
            r#"{{"data":{{"token":"{}","tokenPrefix":"{}","expiresAt":"2099-07-19T23:59:59Z","scopes":["ext.voice","copilot.use"],"clientProfile":"conversation-v1","deviceId":"123e4567-e89b-42d3-a456-426614174000"}}}}"#,
            token(),
            token().chars().take(14).collect::<String>()
        )
    }

    fn revoke_success_body() -> String {
        format!(
            r#"{{"data":{{"revoked":true,"tokenPrefix":"{}","revokedAt":"2026-07-20T18:00:00.000Z"}}}}"#,
            token().chars().take(14).collect::<String>()
        )
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut request = vec![0_u8; 8192];
        let count = stream.read(&mut request).await.expect("read request");
        String::from_utf8_lossy(&request[..count]).into_owned()
    }

    async fn write_json_response(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
        write_json_response_with_headers(stream, status, body, "").await;
    }

    async fn write_json_response_with_headers(
        stream: &mut tokio::net::TcpStream,
        status: &str,
        body: &str,
        headers: &str,
    ) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("write response");
    }

    #[test]
    fn pkce_attempt_uses_32_char_state_and_s256() {
        let attempt = PkceAttempt::new();
        assert_eq!(attempt.state.len(), 32);
        assert_eq!(attempt.verifier.len(), 43);
        assert_eq!(attempt.challenge.len(), 43);
        assert_eq!(
            attempt.challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(attempt.verifier.as_bytes()))
        );

        let browser_url = reqwest::Url::parse(&attempt.browser_url()).expect("browser URL");
        let query = browser_url
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            query.get("client").map(|value| value.as_ref()),
            Some("desktop")
        );
        assert_eq!(
            query.get("client_profile").map(|value| value.as_ref()),
            Some(CONVERSATION_CLIENT_PROFILE)
        );
        assert_eq!(
            query.get("redirect_uri").map(|value| value.as_ref()),
            Some(attempt.redirect_uri().as_str())
        );
        assert_eq!(
            query.get("code_challenge").map(|value| value.as_ref()),
            Some(attempt.challenge.as_str())
        );
        assert!(!attempt.browser_url().contains("token="));
    }

    #[test]
    fn accepts_exact_state_and_authorization_code_from_deep_link() {
        let parsed = parse_callback_url(
            &format!(
                "companyos://connect?state=expected#code={}",
                authorization_code()
            ),
            "expected",
        )
        .expect("valid callback");
        assert_eq!(parsed, Some(authorization_code()));
    }

    #[test]
    fn ignores_wrong_state_without_draining_the_real_callback() {
        let parsed = parse_callback_url(
            &format!(
                "companyos://connect?state=attacker#code={}",
                authorization_code()
            ),
            "expected",
        )
        .expect("wrong-state callback is ignored");
        assert_eq!(parsed, None);
    }

    #[test]
    fn rejects_bearer_token_in_callback() {
        for callback in [
            format!("companyos://connect?state=expected#token={}", token()),
            format!(
                "companyos://connect?state=expected&token={}#code={}",
                token(),
                authorization_code()
            ),
        ] {
            let error = parse_callback_url(&callback, "expected")
                .expect_err("bearer in callback must fail");
            assert_eq!(error.code, "company_os_connect_invalid");
        }
    }

    #[test]
    fn duplicate_state_does_not_satisfy_callback() {
        let parsed = parse_callback_url(
            &format!(
                "companyos://connect?state=expected&state=attacker#code={}",
                authorization_code()
            ),
            "expected",
        )
        .expect("duplicate state is ignored without draining the real callback");
        assert_eq!(parsed, None);
    }

    #[test]
    fn keychain_boundary_accepts_bearer_and_rejects_authorization_code() {
        validate_keychain_token(&token()).expect("ext.voice bearer is keychain material");
        let error = validate_keychain_token(&authorization_code())
            .expect_err("authorization code must never enter keychain");
        assert_eq!(error.code, "company_os_keychain_write_failed");
    }

    #[test]
    fn locked_keychain_has_a_stable_actionable_error() {
        let error = keychain_unavailable_error();
        assert_eq!(error.code, "company_os_keychain_unavailable");
        assert_eq!(
            error.message,
            "macOS Keychain is unavailable. Unlock your login Keychain and try again."
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    #[ignore = "live macOS Keychain qualification; run explicitly on a release test host"]
    async fn live_keychain_preflight_uses_the_production_credential_store() {
        let result = ensure_keychain_writable().await;
        if std::env::var_os("COMPANY_OS_EXPECT_KEYCHAIN_UNAVAILABLE").is_some() {
            let error = result.expect_err("the locked Keychain break-wire must fail closed");
            assert_eq!(error.code, "company_os_keychain_unavailable");
        } else {
            result.expect("an unlocked Keychain must accept and remove the preflight item");
        }
    }

    #[tokio::test]
    async fn wrong_verifier_redemption_maps_to_generic_unauthorized_without_retry() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture address");
        let fixture = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("one request");
            let mut request = vec![0_u8; 8192];
            let count = stream.read(&mut request).await.expect("read request");
            let request = String::from_utf8_lossy(&request[..count]).into_owned();
            let body = r#"{"error":{"code":"unauthorized","message":"Authorization code is invalid or expired."}}"#;
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            request
        });

        let verifier = "C".repeat(43);
        let error = redeem_authorization_code_at(
            &reqwest::Client::new(),
            &format!("http://{address}"),
            &authorization_code(),
            &verifier,
        )
        .await
        .expect_err("wrong verifier must fail");
        assert_eq!(error.code, "company_os_unauthorized");
        let request = fixture.await.expect("fixture result");
        assert!(request.starts_with("POST /api/ext/v1/connections/desktop/redeem "));
        assert!(request.contains(&format!(
            r#""authorizationCode":"{}""#,
            authorization_code()
        )));
        assert!(request.contains(&format!(r#""codeVerifier":"{verifier}""#)));
        assert_eq!(
            request
                .matches("POST /api/ext/v1/connections/desktop/redeem ")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn transcription_posts_required_idempotency_key_through_ext_v2() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture address");
        let fixture = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("transcription request");
            let request = read_http_request(&mut stream).await;
            write_json_response(
                &mut stream,
                "200 OK",
                r#"{"data":{"invocationId":"123e4567-e89b-42d3-a456-426614174001","text":"hello from Company OS","provider":"qualified-fixture","model":"fixture-transcribe-v1","configDigest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","durationMs":12,"inputBytes":4,"inputAudioSeconds":1,"replayed":false,"createdAt":"2026-07-24T00:00:00.000Z","finishedAt":"2026-07-24T00:00:00.012Z"}}"#,
            )
            .await;
            request
        });

        let idempotency_key = "123e4567-e89b-42d3-a456-426614174000";
        let result = transcribe_audio_at(
            &reqwest::Client::new(),
            &format!("http://{address}"),
            &token(),
            vec![1, 2, 3, 4],
            "dictation.wav",
            "audio/wav",
            Some("en"),
            Some("customer names"),
            idempotency_key,
            None,
        )
        .await
        .expect("transcription response");
        assert_eq!(result.invocation_id, "123e4567-e89b-42d3-a456-426614174001");
        assert_eq!(result.text, "hello from Company OS");
        assert_eq!(result.provider, "qualified-fixture");

        let request = fixture.await.expect("fixture result");
        assert!(request.starts_with("POST /api/ext/v2/voice/transcribe "));
        assert!(request
            .to_ascii_lowercase()
            .contains(&format!("idempotency-key: {idempotency_key}")));
        assert!(request.contains("name=\"audio\""));
        assert!(request.contains("name=\"language\""));
        assert!(request.contains("name=\"context\""));
    }

    #[tokio::test]
    async fn transcription_rejects_non_uuid_identity_before_network() {
        let error = transcribe_audio_at(
            &reqwest::Client::new(),
            "http://127.0.0.1:1",
            &token(),
            vec![1],
            "dictation.wav",
            "audio/wav",
            None,
            None,
            "not-a-uuid",
            None,
        )
        .await
        .expect_err("invalid request identity must fail closed");
        assert_eq!(error.code, "company_os_request_invalid");
    }

    #[tokio::test]
    async fn transcription_rejects_unapproved_mime_before_network() {
        let error = transcribe_audio_at(
            &reqwest::Client::new(),
            "http://127.0.0.1:1",
            &token(),
            vec![1],
            "dictation.txt",
            "text/plain",
            None,
            None,
            "123e4567-e89b-42d3-a456-426614174000",
            None,
        )
        .await
        .expect_err("unapproved MIME must fail before network");
        assert_eq!(error.code, "company_os_request_invalid");
    }

    #[tokio::test]
    async fn redemption_retries_503_with_the_identical_payload() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture address");
        let fixture = tokio::spawn(async move {
            let mut requests = Vec::new();
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.expect("redeem request");
                requests.push(read_http_request(&mut stream).await);
                if attempt == 0 {
                    write_json_response(
                        &mut stream,
                        "503 Service Unavailable",
                        r#"{"error":{"code":"internal","message":"Temporarily unavailable."}}"#,
                    )
                    .await;
                } else {
                    write_json_response(&mut stream, "200 OK", &redeem_success_body()).await;
                }
            }
            requests
        });

        let verifier = "C".repeat(43);
        let redeemed = redeem_authorization_code_at_with_delays(
            &reqwest::Client::new(),
            &format!("http://{address}"),
            &authorization_code(),
            &verifier,
            &[Duration::ZERO],
        )
        .await
        .expect("503 recovery should return the bearer");
        assert_eq!(redeemed.token, token());
        assert_eq!(redeemed.client_profile, CONVERSATION_CLIENT_PROFILE);

        let requests = fixture.await.expect("fixture result");
        assert_eq!(requests.len(), 2);
        let bodies = requests
            .iter()
            .map(|request| request.split("\r\n\r\n").nth(1).expect("request body"))
            .collect::<Vec<_>>();
        assert_eq!(bodies[0], bodies[1], "retry payload must be byte-identical");
        assert!(bodies[0].contains(&format!(
            r#""authorizationCode":"{}""#,
            authorization_code()
        )));
        assert!(bodies[0].contains(&format!(r#""codeVerifier":"{verifier}""#)));
    }

    #[test]
    fn retry_after_honors_the_accepted_sixty_second_capacity_window() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "60".parse().unwrap());
        assert_eq!(
            retry_after_delay(&headers, Duration::from_secs(1)),
            Duration::from_secs(60)
        );
    }

    #[tokio::test]
    async fn redemption_retries_429_with_the_identical_payload() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture address");
        let fixture = tokio::spawn(async move {
            let mut requests = Vec::new();
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.expect("redeem request");
                requests.push(read_http_request(&mut stream).await);
                if attempt == 0 {
                    write_json_response_with_headers(
                        &mut stream,
                        "429 Too Many Requests",
                        r#"{"error":{"code":"internal","message":"Capacity is temporarily exhausted."}}"#,
                        "Retry-After: 0\r\n",
                    )
                    .await;
                } else {
                    write_json_response(&mut stream, "200 OK", &redeem_success_body()).await;
                }
            }
            requests
        });

        let verifier = "C".repeat(43);
        let redeemed = redeem_authorization_code_at_with_retry_policy(
            &reqwest::Client::new(),
            &format!("http://{address}"),
            &authorization_code(),
            &verifier,
            &[Duration::ZERO],
            Duration::ZERO,
        )
        .await
        .expect("429 recovery should return the bearer");
        assert_eq!(redeemed.token, token());
        assert_eq!(redeemed.scopes, CONVERSATION_SCOPES);

        let requests = fixture.await.expect("fixture result");
        let bodies = requests
            .iter()
            .map(|request| request.split("\r\n\r\n").nth(1).expect("request body"))
            .collect::<Vec<_>>();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0], bodies[1], "retry payload must be byte-identical");
        assert!(bodies[0].contains(&format!(
            r#""authorizationCode":"{}""#,
            authorization_code()
        )));
        assert!(bodies[0].contains(&format!(r#""codeVerifier":"{verifier}""#)));
    }

    #[tokio::test]
    async fn redemption_retries_429_only_once_within_the_code_lifetime() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture address");
        let fixture = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.expect("redeem request");
                requests.push(read_http_request(&mut stream).await);
                write_json_response_with_headers(
                    &mut stream,
                    "429 Too Many Requests",
                    r#"{"error":{"code":"internal","message":"Capacity is temporarily exhausted."}}"#,
                    "Retry-After: 0\r\n",
                )
                .await;
            }
            requests
        });

        let error = redeem_authorization_code_at_with_retry_policy(
            &reqwest::Client::new(),
            &format!("http://{address}"),
            &authorization_code(),
            &"C".repeat(43),
            &[Duration::ZERO, Duration::ZERO],
            Duration::ZERO,
        )
        .await
        .expect_err("a repeated 429 must restart authorization instead of waiting again");
        assert_eq!(error.code, "company_os_internal");
        assert_eq!(fixture.await.expect("fixture result").len(), 2);
    }

    #[tokio::test]
    async fn redemption_retries_transport_loss_with_the_identical_payload() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture address");
        let fixture = tokio::spawn(async move {
            let (mut lost_stream, _) = listener.accept().await.expect("lost request");
            let first = read_http_request(&mut lost_stream).await;
            drop(lost_stream);

            let (mut recovery_stream, _) = listener.accept().await.expect("recovery request");
            let second = read_http_request(&mut recovery_stream).await;
            write_json_response(&mut recovery_stream, "200 OK", &redeem_success_body()).await;
            vec![first, second]
        });

        let verifier = "C".repeat(43);
        let redeemed = redeem_authorization_code_at_with_delays(
            &reqwest::Client::new(),
            &format!("http://{address}"),
            &authorization_code(),
            &verifier,
            &[Duration::ZERO],
        )
        .await
        .expect("transport recovery should return the bearer");
        assert_eq!(redeemed.token, token());

        let requests = fixture.await.expect("fixture result");
        let bodies = requests
            .iter()
            .map(|request| request.split("\r\n\r\n").nth(1).expect("request body"))
            .collect::<Vec<_>>();
        assert_eq!(bodies[0], bodies[1], "retry payload must be byte-identical");
    }

    #[tokio::test]
    async fn redemption_does_not_retry_terminal_403_or_422() {
        for (status, error_code, expected_code) in [
            ("403 Forbidden", "forbidden", "company_os_forbidden"),
            (
                "422 Unprocessable Entity",
                "unprocessable",
                "company_os_unprocessable",
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("fixture bind");
            let address = listener.local_addr().expect("fixture address");
            let status = status.to_string();
            let error_code = error_code.to_string();
            let fixture = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("one request");
                let request = read_http_request(&mut stream).await;
                let body = format!(
                    r#"{{"error":{{"code":"{error_code}","message":"Terminal redemption error."}}}}"#
                );
                write_json_response(&mut stream, &status, &body).await;
                request
            });

            let error = redeem_authorization_code_at_with_delays(
                &reqwest::Client::new(),
                &format!("http://{address}"),
                &authorization_code(),
                &"C".repeat(43),
                &[Duration::ZERO, Duration::ZERO],
            )
            .await
            .expect_err("terminal response must not be retried");
            assert_eq!(error.code, expected_code);
            let request = fixture.await.expect("fixture result");
            assert_eq!(
                request
                    .matches("POST /api/ext/v1/connections/desktop/redeem ")
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn disconnect_revokes_the_exact_bearer_through_the_public_route() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture address");
        let fixture = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("revoke request");
            let request = read_http_request(&mut stream).await;
            write_json_response(&mut stream, "200 OK", &revoke_success_body()).await;
            request
        });

        revoke_token_at(
            &reqwest::Client::new(),
            &format!("http://{address}"),
            &token(),
        )
        .await
        .expect("revocation should succeed");

        let request = fixture.await.expect("fixture result");
        assert!(request.starts_with("POST /api/ext/v2/token/revoke "));
        assert!(request.to_ascii_lowercase().contains(&format!(
            "authorization: bearer {}",
            token().to_ascii_lowercase()
        )));
        assert_eq!(request.matches("POST /api/ext/v2/token/revoke ").count(), 1);
    }

    #[tokio::test]
    async fn disconnect_treats_an_already_invalid_bearer_as_revoked() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture address");
        let fixture = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("revoke request");
            let request = read_http_request(&mut stream).await;
            write_json_response(
                &mut stream,
                "401 Unauthorized",
                r#"{"error":{"code":"unauthorized","message":"Invalid, expired, or revoked bearer token"}}"#,
            )
            .await;
            request
        });

        revoke_token_at(
            &reqwest::Client::new(),
            &format!("http://{address}"),
            &token(),
        )
        .await
        .expect("an unusable bearer has no live server authority");
        assert!(fixture
            .await
            .expect("fixture result")
            .starts_with("POST /api/ext/v2/token/revoke "));
    }

    #[tokio::test]
    async fn disconnect_fails_closed_when_the_revocation_wire_is_broken() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture address");
        let fixture = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("revoke request");
            let request = read_http_request(&mut stream).await;
            write_json_response(
                &mut stream,
                "404 Not Found",
                r#"{"error":{"code":"not_found","message":"Revocation route is missing."}}"#,
            )
            .await;
            request
        });

        let error = revoke_token_at(
            &reqwest::Client::new(),
            &format!("http://{address}"),
            &token(),
        )
        .await
        .expect_err("a missing revocation route must block local disconnect");
        assert_eq!(error.code, "company_os_not_found");
        assert!(fixture
            .await
            .expect("fixture result")
            .starts_with("POST /api/ext/v2/token/revoke "));
    }

    #[tokio::test]
    async fn disconnect_rejects_a_mismatched_revocation_receipt() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture bind");
        let address = listener.local_addr().expect("fixture address");
        let fixture = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("revoke request");
            let request = read_http_request(&mut stream).await;
            write_json_response(
                &mut stream,
                "200 OK",
                r#"{"data":{"revoked":true,"tokenPrefix":"coext_ATTACKER","revokedAt":"2026-07-20T18:00:00.000Z"}}"#,
            )
            .await;
            request
        });

        let error = revoke_token_at(
            &reqwest::Client::new(),
            &format!("http://{address}"),
            &token(),
        )
        .await
        .expect_err("the receipt must bind to the presented token prefix");
        assert_eq!(error.code, "company_os_response_invalid");
        fixture.await.expect("fixture result");
    }

    #[test]
    fn redemption_accepts_only_exact_conversation_contract() {
        let accepted = validate_redeem_data(RedeemData {
            token: token(),
            token_prefix: token().chars().take(14).collect(),
            expires_at: "2099-07-19T23:59:59Z".to_string(),
            scopes: CONVERSATION_SCOPES.map(str::to_string).to_vec(),
            client_profile: CONVERSATION_CLIENT_PROFILE.to_string(),
            device_id: "123e4567-e89b-42d3-a456-426614174000".to_string(),
        })
        .expect("exact response contract");
        assert_eq!(accepted.token, token());

        let error = validate_redeem_data(RedeemData {
            token: token(),
            token_prefix: token().chars().take(14).collect(),
            expires_at: "2099-07-19T23:59:59Z".to_string(),
            scopes: vec!["ext.voice".to_string()],
            client_profile: CONVERSATION_CLIENT_PROFILE.to_string(),
            device_id: "123e4567-e89b-42d3-a456-426614174000".to_string(),
        })
        .expect_err("narrower or broader scopes must fail closed");
        assert_eq!(error.code, "company_os_response_invalid");
    }

    #[test]
    fn conversation_metadata_rejects_wrong_profile_or_device() {
        let metadata = ConnectionMetadata {
            token_prefix: token().chars().take(14).collect(),
            expires_at: "2099-07-19T23:59:59Z".to_string(),
            scopes: CONVERSATION_SCOPES.map(str::to_string).to_vec(),
            client_profile: CONVERSATION_CLIENT_PROFILE.to_string(),
            device_id: "123e4567-e89b-42d3-a456-426614174000".to_string(),
        };
        validate_connection_metadata(&metadata).expect("exact metadata");

        let mut wrong_profile = metadata.clone();
        wrong_profile.client_profile = "voice-v1".to_string();
        assert!(validate_connection_metadata(&wrong_profile).is_err());

        let mut wrong_device = metadata;
        wrong_device.device_id = "caller-selected".to_string();
        assert!(validate_connection_metadata(&wrong_device).is_err());
    }

    #[test]
    fn configured_url_normalizes_runtime_or_build_values() {
        assert_eq!(
            configured_url("COMPANY_OS_TEST_URL_MISSING", Some("https://company.test/")),
            "https://company.test"
        );
    }

    #[test]
    fn release_url_ignores_an_inherited_override_when_build_is_pinned() {
        assert_eq!(
            select_configured_url(
                Some("http://localhost:43177/"),
                Some("http://127.0.0.1:3000/"),
                false,
            ),
            "http://127.0.0.1:3000"
        );
    }

    #[test]
    fn debug_url_keeps_runtime_override_for_local_development() {
        assert_eq!(
            select_configured_url(
                Some("http://localhost:43177/"),
                Some("http://127.0.0.1:3000/"),
                true,
            ),
            "http://localhost:43177"
        );
    }
}
