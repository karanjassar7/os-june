//! Durable local recovery and user-visible state for server-owned device actions.
//!
//! This store never contains a bearer, raw audio, transcript, model input, or
//! server authority beyond immutable public identifiers and digests. A selected
//! file path is retained only while its exact action remains recoverable.

use crate::domain::types::AppError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex as StdMutex,
};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::{watch, Mutex};
use uuid::Uuid;

pub const DEVICE_ACTION_STATUS_EVENT: &str = "company-os://device-action-status";
const JOURNAL_VERSION: &str = "company-os.desktop-device-action-journal.v1";
const MAX_JOURNAL_ENTRIES: usize = 16;
const EXPIRED_JOURNAL_GRACE_MINUTES: i64 = 15;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeviceActionUiPhase {
    Idle,
    Recovering,
    WaitingForFile,
    ValidatingFile,
    Uploading,
    Completing,
    Cancelling,
    Completed,
    Cancelled,
    Failed,
    AuthorityLost,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceActionUiStatus {
    pub phase: DeviceActionUiPhase,
    pub action_id: Option<Uuid>,
    pub message: String,
    pub cancellable: bool,
    pub file_name: Option<String>,
}

impl Default for DeviceActionUiStatus {
    fn default() -> Self {
        Self {
            phase: DeviceActionUiPhase::Idle,
            action_id: None,
            message: "No desktop audio action is active.".to_string(),
            cancellable: false,
            file_name: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceActionControl {
    Live,
    CancelRequested,
}

struct ActiveControl {
    action_id: Uuid,
    sender: watch::Sender<DeviceActionControl>,
}

pub struct DeviceActionRuntime {
    io: Mutex<()>,
    status: StdMutex<DeviceActionUiStatus>,
    active: StdMutex<Option<ActiveControl>>,
}

impl Default for DeviceActionRuntime {
    fn default() -> Self {
        Self {
            io: Mutex::new(()),
            status: StdMutex::new(DeviceActionUiStatus::default()),
            active: StdMutex::new(None),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JournalStage {
    Claimed,
    FileSelected,
    UploadStarted,
    UploadSucceeded,
    Completing,
    AwaitingServerRecovery,
}

impl JournalStage {
    pub fn may_resume_file(self) -> bool {
        matches!(self, Self::FileSelected | Self::UploadStarted)
    }

    pub fn provider_effect_may_exist(self) -> bool {
        matches!(
            self,
            Self::UploadStarted
                | Self::UploadSucceeded
                | Self::Completing
                | Self::AwaitingServerRecovery
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JournalActionIdentity {
    pub action_id: Uuid,
    pub device_id: Uuid,
    pub payload_digest: String,
    pub transcription_idempotency_key: Uuid,
    pub requested_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SelectedFileIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SelectedPathIdentity {
    pub lexical_path_sha256: String,
    pub canonical_path_sha256: String,
    pub parent_identity: SelectedFileIdentity,
    pub file_identity: SelectedFileIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SelectedAudioReference {
    pub path: PathBuf,
    pub file_name: String,
    pub mime_type: String,
    pub byte_length: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_identity: Option<SelectedFileIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_identity: Option<SelectedPathIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_binding_sha256: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SelectedAudioBinding<'a> {
    version: &'static str,
    action: &'a JournalActionIdentity,
    path_identity: &'a SelectedPathIdentity,
    file_name: &'a str,
    mime_type: &'a str,
    byte_length: u64,
    sha256: &'a str,
}

pub fn selected_lexical_path_sha256(path: &Path) -> String {
    selected_path_sha256(b"company-os.desktop-selected-lexical-path.v1\0", path)
}

pub fn selected_canonical_path_sha256(path: &Path) -> String {
    selected_path_sha256(b"company-os.desktop-selected-canonical-path.v1\0", path)
}

fn selected_path_sha256(domain: &[u8], path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    #[cfg(not(unix))]
    {
        let encoded = path.to_string_lossy();
        let bytes = encoded.as_bytes();
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    format!("{:x}", hasher.finalize())
}

pub fn selected_audio_binding_sha256(
    action: &JournalActionIdentity,
    audio: &SelectedAudioReference,
) -> Option<String> {
    let path_identity = audio.path_identity.as_ref()?;
    let binding = SelectedAudioBinding {
        version: "company-os.desktop-selected-audio-binding.v1",
        action,
        path_identity,
        file_name: &audio.file_name,
        mime_type: &audio.mime_type,
        byte_length: audio.byte_length,
        sha256: &audio.sha256,
    };
    let bytes = serde_json::to_vec(&binding).expect("selected audio binding is serializable");
    Some(format!("{:x}", Sha256::digest(bytes)))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceActionJournalEntry {
    #[serde(flatten)]
    pub identity: JournalActionIdentity,
    pub stage: JournalStage,
    pub selected_audio: Option<SelectedAudioReference>,
    pub transcription_invocation_id: Option<Uuid>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeviceActionJournal {
    version: String,
    entries: Vec<DeviceActionJournalEntry>,
}

impl Default for DeviceActionJournal {
    fn default() -> Self {
        Self {
            version: JOURNAL_VERSION.to_string(),
            entries: Vec::new(),
        }
    }
}

pub fn setup(app: &mut tauri::App) {
    let status = match journal_path(app.handle()).and_then(|path| read_journal(&path)) {
        Ok(journal) if !journal.entries.is_empty() => DeviceActionUiStatus {
            phase: DeviceActionUiPhase::Recovering,
            action_id: journal
                .entries
                .first()
                .map(|entry| entry.identity.action_id),
            message: "Recovering an interrupted desktop audio action.".to_string(),
            cancellable: false,
            file_name: journal
                .entries
                .first()
                .and_then(|entry| entry.selected_audio.as_ref())
                .map(|audio| audio.file_name.clone()),
        },
        Ok(_) => DeviceActionUiStatus::default(),
        Err(_) => DeviceActionUiStatus {
            phase: DeviceActionUiPhase::Failed,
            action_id: None,
            message: "Desktop audio recovery data could not be read safely.".to_string(),
            cancellable: false,
            file_name: None,
        },
    };
    app.state::<DeviceActionRuntime>()
        .set_status(app.handle(), status);
}

impl DeviceActionRuntime {
    pub fn set_status(&self, app: &AppHandle, status: DeviceActionUiStatus) {
        if let Ok(mut current) = self.status.lock() {
            *current = status.clone();
        }
        let _ = app.emit(DEVICE_ACTION_STATUS_EVENT, status);
    }

    pub fn begin_action(&self, action_id: Uuid) -> Option<watch::Receiver<DeviceActionControl>> {
        let mut active = self.active.lock().ok()?;
        if active
            .as_ref()
            .is_some_and(|existing| existing.action_id != action_id)
        {
            return None;
        }
        let (sender, receiver) = watch::channel(DeviceActionControl::Live);
        *active = Some(ActiveControl { action_id, sender });
        Some(receiver)
    }

    pub fn finish_action(&self, action_id: Uuid) {
        if let Ok(mut active) = self.active.lock() {
            if active
                .as_ref()
                .is_some_and(|existing| existing.action_id == action_id)
            {
                *active = None;
            }
        }
    }

    fn request_cancel(&self) -> bool {
        let Ok(active) = self.active.lock() else {
            return false;
        };
        active.as_ref().is_some_and(|active| {
            active
                .sender
                .send(DeviceActionControl::CancelRequested)
                .is_ok()
        })
    }

    fn current_status(&self) -> DeviceActionUiStatus {
        self.status
            .lock()
            .map(|status| status.clone())
            .unwrap_or_else(|_| DeviceActionUiStatus {
                phase: DeviceActionUiPhase::Failed,
                action_id: None,
                message: "Desktop audio status is unavailable.".to_string(),
                cancellable: false,
                file_name: None,
            })
    }
}

#[tauri::command]
pub fn company_os_device_action_status(
    state: State<'_, DeviceActionRuntime>,
) -> DeviceActionUiStatus {
    state.current_status()
}

#[tauri::command]
pub fn company_os_device_action_cancel(
    app: AppHandle,
    state: State<'_, DeviceActionRuntime>,
) -> Result<bool, AppError> {
    let cancelled = state.request_cancel();
    if cancelled {
        let current = state.current_status();
        state.set_status(
            &app,
            DeviceActionUiStatus {
                phase: DeviceActionUiPhase::Cancelling,
                action_id: current.action_id,
                message: "Cancelling the desktop audio action.".to_string(),
                cancellable: false,
                file_name: current.file_name,
            },
        );
    }
    Ok(cancelled)
}

pub async fn journal_entries(
    app: &AppHandle,
    state: &DeviceActionRuntime,
) -> Result<Vec<DeviceActionJournalEntry>, AppError> {
    let _guard = state.io.lock().await;
    Ok(read_journal(&journal_path(app)?)?.entries)
}

pub async fn record_claimed(
    app: &AppHandle,
    state: &DeviceActionRuntime,
    identity: JournalActionIdentity,
) -> Result<DeviceActionJournalEntry, AppError> {
    let _guard = state.io.lock().await;
    let path = journal_path(app)?;
    let mut journal = read_journal(&path)?;
    if let Some(entry) = journal
        .entries
        .iter_mut()
        .find(|entry| entry.identity.action_id == identity.action_id)
    {
        if entry.identity != identity {
            return Err(journal_invalid("Device action recovery identity changed."));
        }
        entry.updated_at = Utc::now();
        let result = entry.clone();
        write_journal(&path, &mut journal)?;
        return Ok(result);
    }
    if journal.entries.len() >= MAX_JOURNAL_ENTRIES {
        return Err(journal_invalid(
            "Too many desktop audio actions are waiting for recovery.",
        ));
    }
    let entry = DeviceActionJournalEntry {
        identity,
        stage: JournalStage::Claimed,
        selected_audio: None,
        transcription_invocation_id: None,
        updated_at: Utc::now(),
    };
    journal.entries.push(entry.clone());
    write_journal(&path, &mut journal)?;
    Ok(entry)
}

pub async fn record_selected_audio(
    app: &AppHandle,
    state: &DeviceActionRuntime,
    action_id: Uuid,
    selected_audio: SelectedAudioReference,
) -> Result<(), AppError> {
    update_entry(app, state, action_id, |entry| {
        entry.stage = JournalStage::FileSelected;
        entry.selected_audio = Some(selected_audio);
        entry.transcription_invocation_id = None;
        Ok(())
    })
    .await
}

pub async fn record_stage(
    app: &AppHandle,
    state: &DeviceActionRuntime,
    action_id: Uuid,
    stage: JournalStage,
    invocation_id: Option<Uuid>,
) -> Result<(), AppError> {
    update_entry(app, state, action_id, |entry| {
        if matches!(stage, JournalStage::UploadStarted) && entry.selected_audio.is_none() {
            return Err(journal_invalid(
                "Desktop audio recovery lost the selected file authority.",
            ));
        }
        entry.stage = stage;
        entry.transcription_invocation_id = match stage {
            JournalStage::AwaitingServerRecovery => {
                invocation_id.or(entry.transcription_invocation_id)
            }
            _ => invocation_id,
        };
        Ok(())
    })
    .await
}

pub async fn prune_expired_entries(
    app: &AppHandle,
    state: &DeviceActionRuntime,
    now: DateTime<Utc>,
) -> Result<usize, AppError> {
    let _guard = state.io.lock().await;
    let path = journal_path(app)?;
    let mut journal = read_journal(&path)?;
    let before = journal.entries.len();
    journal.entries.retain(|entry| {
        entry.identity.expires_at + chrono::Duration::minutes(EXPIRED_JOURNAL_GRACE_MINUTES) > now
    });
    let removed = before.saturating_sub(journal.entries.len());
    if removed > 0 {
        write_journal(&path, &mut journal)?;
    }
    Ok(removed)
}

pub async fn clear_entry(
    app: &AppHandle,
    state: &DeviceActionRuntime,
    action_id: Uuid,
) -> Result<(), AppError> {
    let _guard = state.io.lock().await;
    let path = journal_path(app)?;
    let mut journal = read_journal(&path)?;
    journal
        .entries
        .retain(|entry| entry.identity.action_id != action_id);
    write_journal(&path, &mut journal)
}

async fn update_entry(
    app: &AppHandle,
    state: &DeviceActionRuntime,
    action_id: Uuid,
    update: impl FnOnce(&mut DeviceActionJournalEntry) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let _guard = state.io.lock().await;
    let path = journal_path(app)?;
    let mut journal = read_journal(&path)?;
    let entry = journal
        .entries
        .iter_mut()
        .find(|entry| entry.identity.action_id == action_id)
        .ok_or_else(|| journal_invalid("Desktop audio recovery entry was not found."))?;
    update(entry)?;
    entry.updated_at = Utc::now();
    write_journal(&path, &mut journal)
}

fn journal_path(app: &AppHandle) -> Result<PathBuf, AppError> {
    app.path()
        .app_data_dir()
        .map(|path| {
            path.join("company-os")
                .join("device-action-journal-v1.json")
        })
        .map_err(|error| {
            AppError::new(
                "company_os_device_action_store_unavailable",
                error.to_string(),
            )
        })
}

fn read_journal(path: &Path) -> Result<DeviceActionJournal, AppError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DeviceActionJournal::default())
        }
        Err(error) => {
            return Err(AppError::new(
                "company_os_device_action_store_unavailable",
                error.to_string(),
            ))
        }
    };
    let journal = serde_json::from_slice::<DeviceActionJournal>(&bytes)
        .map_err(|_| journal_invalid("Desktop audio recovery data is invalid."))?;
    validate_journal(&journal)?;
    Ok(journal)
}

fn validate_journal(journal: &DeviceActionJournal) -> Result<(), AppError> {
    if journal.version != JOURNAL_VERSION || journal.entries.len() > MAX_JOURNAL_ENTRIES {
        return Err(journal_invalid(
            "Desktop audio recovery data has an unsupported shape.",
        ));
    }
    let mut action_ids = HashSet::new();
    for entry in &journal.entries {
        if !action_ids.insert(entry.identity.action_id)
            || !valid_sha256(&entry.identity.payload_digest)
            || entry.identity.requested_at >= entry.identity.expires_at
            || entry
                .selected_audio
                .as_ref()
                .is_some_and(|audio| !valid_selected_audio_reference(&entry.identity, audio))
            || (entry.stage.may_resume_file() && entry.selected_audio.is_none())
            || (matches!(
                entry.stage,
                JournalStage::UploadSucceeded | JournalStage::Completing
            ) != entry.transcription_invocation_id.is_some())
        {
            return Err(journal_invalid("Desktop audio recovery data is invalid."));
        }
    }
    Ok(())
}

fn valid_selected_audio_reference(
    action: &JournalActionIdentity,
    audio: &SelectedAudioReference,
) -> bool {
    if !audio.path.is_absolute()
        || audio.file_name.is_empty()
        || audio.file_name.chars().count() > 240
        || !matches!(
            audio.mime_type.as_str(),
            "audio/wav"
                | "audio/mpeg"
                | "audio/flac"
                | "audio/x-m4a"
                | "audio/mp4"
                | "audio/ogg"
                | "audio/webm"
        )
        || audio.byte_length == 0
        || !valid_sha256(&audio.sha256)
        || audio
            .file_identity
            .as_ref()
            .is_some_and(|identity| !valid_file_identity(identity))
    {
        return false;
    }

    match (
        audio.path_identity.as_ref(),
        audio.selection_binding_sha256.as_ref(),
    ) {
        (None, None) => true,
        (Some(path_identity), Some(binding)) => {
            valid_sha256(&path_identity.lexical_path_sha256)
                && valid_sha256(&path_identity.canonical_path_sha256)
                && valid_file_identity(&path_identity.parent_identity)
                && valid_file_identity(&path_identity.file_identity)
                && audio.file_identity.as_ref() == Some(&path_identity.file_identity)
                && path_identity.lexical_path_sha256 == selected_lexical_path_sha256(&audio.path)
                && valid_sha256(binding)
                && selected_audio_binding_sha256(action, audio).as_ref() == Some(binding)
        }
        _ => false,
    }
}

fn valid_file_identity(identity: &SelectedFileIdentity) -> bool {
    identity.device != 0 && identity.inode != 0
}

fn write_journal(path: &Path, journal: &mut DeviceActionJournal) -> Result<(), AppError> {
    validate_journal(journal)?;
    let parent = path
        .parent()
        .ok_or_else(|| journal_invalid("Desktop audio recovery path is invalid."))?;
    fs::create_dir_all(parent).map_err(store_unavailable)?;
    set_private_directory(parent)?;
    let temporary = parent.join(format!(".device-action-{}.tmp", Uuid::new_v4()));
    let bytes = serde_json::to_vec(journal).map_err(store_unavailable)?;
    let result = (|| -> Result<(), std::io::Error> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        set_private_file(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        set_private_file(path)?;
        let directory = fs::File::open(parent)?;
        directory.sync_all()?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(store_unavailable(error));
    }
    Ok(())
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn journal_invalid(message: &str) -> AppError {
    AppError::new("company_os_device_action_store_invalid", message)
}

fn store_unavailable(error: impl std::fmt::Display) -> AppError {
    AppError::new(
        "company_os_device_action_store_unavailable",
        error.to_string(),
    )
}

#[cfg(unix)]
fn set_private_directory(path: &Path) -> Result<(), AppError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(store_unavailable)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> JournalActionIdentity {
        JournalActionIdentity {
            action_id: Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap(),
            device_id: Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap(),
            payload_digest: "a".repeat(64),
            transcription_idempotency_key: Uuid::parse_str("33333333-3333-4333-8333-333333333333")
                .unwrap(),
            requested_at: "2026-07-24T00:00:00Z".parse().unwrap(),
            expires_at: "2026-07-24T00:10:00Z".parse().unwrap(),
        }
    }

    fn bound_reference(path: PathBuf) -> SelectedAudioReference {
        let file_identity = SelectedFileIdentity {
            device: 7,
            inode: 11,
        };
        let mut reference = SelectedAudioReference {
            path: path.clone(),
            file_name: path.file_name().unwrap().to_string_lossy().into_owned(),
            mime_type: "audio/wav".to_string(),
            byte_length: 4,
            sha256: "b".repeat(64),
            file_identity: Some(file_identity.clone()),
            path_identity: Some(SelectedPathIdentity {
                lexical_path_sha256: selected_lexical_path_sha256(&path),
                canonical_path_sha256: "c".repeat(64),
                parent_identity: SelectedFileIdentity {
                    device: 7,
                    inode: 10,
                },
                file_identity,
            }),
            selection_binding_sha256: None,
        };
        reference.selection_binding_sha256 = selected_audio_binding_sha256(&identity(), &reference);
        reference
    }

    #[test]
    fn private_atomic_journal_round_trip_contains_no_credentials_or_audio() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("private").join("journal.json");
        let mut journal = DeviceActionJournal {
            version: JOURNAL_VERSION.to_string(),
            entries: vec![DeviceActionJournalEntry {
                identity: identity(),
                stage: JournalStage::FileSelected,
                selected_audio: Some(bound_reference(PathBuf::from("/tmp/customer-call.wav"))),
                transcription_invocation_id: None,
                updated_at: "2026-07-24T00:01:00Z".parse().unwrap(),
            }],
        };
        write_journal(&path, &mut journal).unwrap();
        assert_eq!(read_journal(&path).unwrap(), journal);
        let bytes = fs::read(&path).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let value = serde_json::from_str::<serde_json::Value>(&text).unwrap();
        assert!(!text.contains("coext_credential_canary"));
        assert!(!text.contains("private local audio words canary"));
        assert!(!text.contains("rawAudio"));
        assert!(!text.contains("transcriptText"));
        assert!(value["entries"][0]["transcriptionInvocationId"].is_null());
        let selected = value["entries"][0]["selectedAudio"].as_object().unwrap();
        let keys = selected.keys().map(String::as_str).collect::<HashSet<_>>();
        assert_eq!(
            keys,
            HashSet::from([
                "path",
                "fileName",
                "mimeType",
                "byteLength",
                "sha256",
                "fileIdentity",
                "pathIdentity",
                "selectionBindingSha256",
            ])
        );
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
    fn legacy_journal_without_file_identity_remains_readable() {
        let journal = serde_json::json!({
            "version": JOURNAL_VERSION,
            "entries": [{
                "actionId": "11111111-1111-4111-8111-111111111111",
                "deviceId": "22222222-2222-4222-8222-222222222222",
                "payloadDigest": "a".repeat(64),
                "transcriptionIdempotencyKey": "33333333-3333-4333-8333-333333333333",
                "requestedAt": "2026-07-24T00:00:00Z",
                "expiresAt": "2026-07-24T00:10:00Z",
                "stage": "file_selected",
                "selectedAudio": {
                    "path": "/tmp/customer-call.wav",
                    "fileName": "customer-call.wav",
                    "mimeType": "audio/wav",
                    "byteLength": 4,
                    "sha256": "b".repeat(64),
                },
                "transcriptionInvocationId": null,
                "updatedAt": "2026-07-24T00:01:00Z",
            }],
        });
        let parsed: DeviceActionJournal = serde_json::from_value(journal).unwrap();
        validate_journal(&parsed).unwrap();
        assert!(parsed.entries[0]
            .selected_audio
            .as_ref()
            .unwrap()
            .file_identity
            .is_none());
        assert!(parsed.entries[0]
            .selected_audio
            .as_ref()
            .unwrap()
            .path_identity
            .is_none());
    }

    #[test]
    fn bound_selected_path_rejects_path_or_action_identity_tampering() {
        let action = identity();
        let reference = bound_reference(PathBuf::from("/tmp/customer-call.wav"));
        assert!(valid_selected_audio_reference(&action, &reference));

        let mut changed_path = reference.clone();
        changed_path.path = PathBuf::from("/tmp/customer-call-hard-link.wav");
        assert!(!valid_selected_audio_reference(&action, &changed_path));

        let mut changed_action = action.clone();
        changed_action.action_id = Uuid::new_v4();
        assert!(!valid_selected_audio_reference(&changed_action, &reference));

        let mut missing_binding = reference;
        missing_binding.selection_binding_sha256 = None;
        assert!(!valid_selected_audio_reference(&action, &missing_binding));
    }

    #[test]
    fn journal_rejects_duplicate_identity_missing_file_and_stage_drift() {
        let base = DeviceActionJournalEntry {
            identity: identity(),
            stage: JournalStage::Claimed,
            selected_audio: None,
            transcription_invocation_id: None,
            updated_at: Utc::now(),
        };
        let duplicate = DeviceActionJournal {
            version: JOURNAL_VERSION.to_string(),
            entries: vec![base.clone(), base.clone()],
        };
        assert!(validate_journal(&duplicate).is_err());

        let missing_file = DeviceActionJournal {
            version: JOURNAL_VERSION.to_string(),
            entries: vec![DeviceActionJournalEntry {
                stage: JournalStage::FileSelected,
                ..base.clone()
            }],
        };
        assert!(validate_journal(&missing_file).is_err());

        let missing_invocation = DeviceActionJournal {
            version: JOURNAL_VERSION.to_string(),
            entries: vec![DeviceActionJournalEntry {
                stage: JournalStage::Completing,
                selected_audio: Some(SelectedAudioReference {
                    path: PathBuf::from("/tmp/audio.wav"),
                    file_name: "audio.wav".to_string(),
                    mime_type: "audio/wav".to_string(),
                    byte_length: 1,
                    sha256: "c".repeat(64),
                    file_identity: None,
                    path_identity: None,
                    selection_binding_sha256: None,
                }),
                ..base
            }],
        };
        assert!(validate_journal(&missing_invocation).is_err());
    }

    #[test]
    fn cancellation_targets_only_the_current_action() {
        let runtime = DeviceActionRuntime::default();
        let action = identity().action_id;
        let mut receiver = runtime.begin_action(action).unwrap();
        assert!(runtime.request_cancel());
        assert!(receiver.has_changed().unwrap());
        assert_eq!(
            *receiver.borrow_and_update(),
            DeviceActionControl::CancelRequested
        );
        runtime.finish_action(Uuid::new_v4());
        assert!(runtime.request_cancel());
        runtime.finish_action(action);
        assert!(!runtime.request_cancel());
    }
}
