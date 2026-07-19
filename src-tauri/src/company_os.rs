//! Company OS desktop authentication and API boundary.
//!
//! The browser mints a restricted external-API token for the signed-in user,
//! hands it back through the `companyos://connect` deep link, and this module
//! stores it in macOS Keychain. The webview receives status metadata only;
//! bearer tokens never cross the Tauri command boundary.

use crate::domain::types::AppError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::RngCore;
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use std::{sync::OnceLock, time::Duration};
use tokio::sync::mpsc;

const KEYCHAIN_SERVICE: &str = "ai.goodads.companyos.desktop";
const KEYCHAIN_USER: &str = "external-api-token";
const DEFAULT_COMPANY_OS_URL: &str = "http://127.0.0.1:3000";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(300);
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);
const TOKEN_PREFIX: &str = "coext_";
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HealthUser {
    id: String,
    email: String,
}

#[derive(Debug, Deserialize)]
pub struct TranscriptionResult {
    pub text: String,
    pub provider: String,
    pub language: Option<String>,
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
    flow: tauri::State<'_, ConnectFlow>,
) -> Result<AccountStatus, AppError> {
    let state = random_b64url(24);
    let redirect = format!("companyos://connect?state={}", urlencoding::encode(&state));
    let login_url = format!(
        "{}/settings/extension-connect?client=desktop&redirect_uri={}",
        web_url(),
        urlencoding::encode(&redirect),
    );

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
        result = tokio::time::timeout(CONNECT_TIMEOUT, await_token(&mut callback_rx, &state)) => {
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

    let token = outcome?;
    store_token(token.clone()).await?;
    fetch_status(&token).await
}

#[tauri::command]
pub fn company_os_cancel_connect(flow: tauri::State<'_, ConnectFlow>) -> Result<(), AppError> {
    clear_flow(&flow);
    Ok(())
}

#[tauri::command]
pub async fn company_os_disconnect() -> Result<(), AppError> {
    delete_token().await
}

pub async fn access_token() -> Result<String, AppError> {
    load_token().await?.ok_or_else(|| {
        AppError::new(
            "company_os_not_connected",
            "Connect Company OS before using dictation.",
        )
    })
}

pub async fn transcribe_audio(
    audio: Vec<u8>,
    filename: &str,
    mime_type: &str,
    language: Option<&str>,
    context: Option<&str>,
) -> Result<TranscriptionResult, AppError> {
    let token = access_token().await?;
    let part = Part::bytes(audio)
        .file_name(filename.to_string())
        .mime_str(mime_type)
        .map_err(|error| AppError::new("company_os_request_failed", error.to_string()))?;
    let mut form = Form::new().part("audio", part);
    if let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) {
        form = form.text("language", language.to_string());
    }
    if let Some(context) = context.map(str::trim).filter(|value| !value.is_empty()) {
        form = form.text("context", context.to_string());
    }
    let response = http_client()
        .post(format!("{}/api/ext/v2/voice/transcribe", api_url()))
        .bearer_auth(&token)
        .multipart(form)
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

pub fn setup_deep_link(app: &tauri::App) {
    use tauri::Manager;
    use tauri_plugin_deep_link::DeepLinkExt;

    let app_handle = app.app_handle().clone();
    app.deep_link().on_open_url(move |event| {
        for url in event.urls() {
            if url.scheme() != "companyos" || url.host_str() != Some("connect") || url.path() != ""
            {
                continue;
            }
            let Some(flow) = app_handle.try_state::<ConnectFlow>() else {
                return;
            };
            let sender = flow
                .callback
                .lock()
                .ok()
                .and_then(|slot| slot.as_ref().cloned());
            if let Some(sender) = sender {
                let _ = sender.send(url.to_string());
            }
        }
    });
}

async fn await_token(
    callbacks: &mut mpsc::UnboundedReceiver<String>,
    expected_state: &str,
) -> Result<String, AppError> {
    while let Some(callback) = callbacks.recv().await {
        if let Some(token) = parse_callback_url(&callback, expected_state)? {
            return Ok(token);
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
    let state_matches = url
        .query_pairs()
        .any(|(key, value)| key == "state" && value == expected_state);
    if !state_matches {
        return Ok(None);
    }
    let token = url
        .fragment()
        .and_then(|fragment| {
            fragment.split('&').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                (key == "token").then_some(value)
            })
        })
        .and_then(|value| urlencoding::decode(value).ok())
        .map(|value| value.into_owned())
        .filter(|value| valid_token(value))
        .ok_or_else(|| {
            AppError::new(
                "company_os_connect_invalid",
                "Company OS returned an invalid connection token.",
            )
        })?;
    Ok(Some(token))
}

fn valid_token(token: &str) -> bool {
    let Some(body) = token.strip_prefix(TOKEN_PREFIX) else {
        return false;
    };
    body.len() == 43
        && body
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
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
            delete_token().await?;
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

async fn parse_response<T: for<'de> Deserialize<'de>>(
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

fn api_url() -> String {
    configured_url("COMPANY_OS_API_URL", BUILD_COMPANY_OS_API_URL)
}

fn configured_url(key: &str, build_value: Option<&str>) -> String {
    crate::os_accounts::load_local_env();
    std::env::var(key)
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            build_value
                .map(|value| value.trim().trim_end_matches('/').to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| {
            if cfg!(debug_assertions) {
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

fn http_client() -> &'static reqwest::Client {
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

async fn store_token(token: String) -> Result<(), AppError> {
    tokio::task::spawn_blocking(move || {
        keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)
            .and_then(|entry| entry.set_password(&token))
    })
    .await
    .map_err(|error| AppError::new("company_os_keychain_write_failed", error.to_string()))?
    .map_err(|error| AppError::new("company_os_keychain_write_failed", error.to_string()))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> String {
        format!("{TOKEN_PREFIX}{}", "A".repeat(43))
    }

    #[test]
    fn accepts_exact_state_and_scoped_token_from_deep_link() {
        let parsed = parse_callback_url(
            &format!("companyos://connect?state=expected#token={}", token()),
            "expected",
        )
        .expect("valid callback");
        assert_eq!(parsed, Some(token()));
    }

    #[test]
    fn ignores_wrong_state_without_draining_the_real_callback() {
        let parsed = parse_callback_url(
            &format!("companyos://connect?state=attacker#token={}", token()),
            "expected",
        )
        .expect("wrong-state callback is ignored");
        assert_eq!(parsed, None);
    }

    #[test]
    fn rejects_non_company_os_token() {
        let error = parse_callback_url(
            "companyos://connect?state=expected#token=not-a-company-token",
            "expected",
        )
        .expect_err("foreign token must fail");
        assert_eq!(error.code, "company_os_connect_invalid");
    }

    #[test]
    fn configured_url_normalizes_runtime_or_build_values() {
        assert_eq!(
            configured_url("COMPANY_OS_TEST_URL_MISSING", Some("https://company.test/")),
            "https://company.test"
        );
    }
}
