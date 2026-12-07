#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// `--all-targets` also builds this binary as a test harness, where `main()` and the
// Tauri command registration it references are compiled out (`#[cfg(not(test))]`).
// Those items are live in the shipped app; only the test-harness build sees them as dead.
#![cfg_attr(test, allow(dead_code))]

use crate::pseudonym_key_backup::{BackupError, RestoredKeySet};
use crate::sqlite_vault::VaultLimits;
#[cfg(not(test))]
use crate::vault_key::VaultKeyResolver;
use futures::executor::block_on;
use hacienda_backend::{
    Backend, BackendDocument, RedactedXbergDocument, TrustedEditorRevisionIssuer,
};
use hacienda_core::{
    audit::{AuditEntryInput, AuditStore, EntitySource, RedactionAction},
    editor_projection::EditorEnvelope,
    pii::{PiiCategory, PiiPipeline, PipelineConfig},
    redaction::{KeyId, KeyResolver, PseudonymKey, Pseudonymiser, RedactionMode, KEY_BYTES},
    tenancy::TenantId,
    HaciendaConfig,
};
use hacienda_email::native::{
    AccountProjection, EmailSearchHit, EmailSessionService, JobProjection, MailboxProjection,
    MessageProjection, NativeEmailError, NativeMessageViewer, NativeViewerOutcome,
    RegisterAccountRequest, ViewerCapabilityProjection, ViewerOpenResponse,
};
use hacienda_email::pii::PiiEngine;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    env,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
#[cfg(not(test))]
use tauri::Manager;
use tauri::{WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tokio::io::AsyncReadExt;
use zeroize::{Zeroize, Zeroizing};

mod backup_durability;
mod local_dossier;
mod local_vault;
mod pseudonym_key_backup;
mod sqlite_vault;
mod team_email;
mod token_workspace;
mod vault_integration;
mod vault_key;
use local_dossier::{
    is_supported_document, scan as scan_local_dossier, LocalDossierInventory, LocalDossierState,
};
use team_email::{
    TeamAcceptedJob, TeamAuditResponse, TeamEmailClient, TeamEmailError, TeamIngestRequest,
    TeamJobRequest, TeamJobStatusDto, TeamSearchRequest, TeamSearchResponse, TeamSourcesResponse,
    TeamViewerActionRequest, TeamViewerCapabilityDto, TeamViewerCapabilityRequest,
    TeamViewerProjectionDto, TeamViewerRevealResultDto,
};
use vault_integration::VaultIntegration;

use hacienda_client_core::{
    ClaudeDesktopRequest, ClaudeDesktopResponse, ClientError, CodexRequest, CodexResponse,
    GatewayConfig, GatewayProviderTransport, InstallationConfig, OpaqueTokenReference,
    ProviderKind, ProviderRequest, ProviderResponse, ProviderStreamChunk, ProviderTransport,
    RedactedContext, RedactedProviderRequest, RedactionAdapter, RedactionError, SecretReference,
    TokenizedText, TransportError,
};
use hacienda_client_core::{
    ClientSurface, EncryptedLocalVault, GatewayId, LanceDbTopology, LocalFullConfig,
    LocalStorageTopology, ProviderRoute, ServiceEndpoint, StoragePath, TrustBoundary, VaultId,
};
#[cfg(not(test))]
use hacienda_core::audit::{FileAuditStore, NodeId};
use hacienda_rag::{
    LanceDbStore, RagStore, RetrieveMode, RetrieveQuery, TokenOnlyText, TokenTextEmbedder,
    XbergTokenEmbedder,
};

/// Opaque references are resolved inside the desktop process.  The renderer is
/// intentionally unable to send source bytes or extracted content here.
#[derive(Debug, Deserialize)]
struct OpenOriginalRequest {
    document_ref: String,
    version_ref: String,
    original_ref: String,
    viewer_ref: String,
    capability_ref: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyPassphraseRequest {
    passphrase: String,
}

#[derive(Debug, Serialize)]
struct OpenOriginalResponse {
    opened: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct OriginalBinding {
    document_ref: String,
    version_ref: String,
    original_ref: String,
    viewer_ref: String,
    capability_ref: String,
}

#[derive(Debug, Deserialize)]
struct LoadDocumentRequest {
    document_ref: String,
    version_ref: String,
}

#[derive(Debug, Deserialize)]
struct SaveDocumentRequest {
    document_ref: String,
    version_ref: String,
    editor: serde_json::Value,
    #[serde(default)]
    approve: bool,
}

#[derive(Clone, Debug, Serialize)]
struct DocumentSourceResponse {
    mime_type: String,
    original_ref: String,
    viewer_ref: String,
    capability_ref: String,
}

#[derive(Clone, Debug, Serialize)]
struct DocumentProjectionResponse {
    schema_version: String,
    document_id: String,
    version_id: String,
    source: DocumentSourceResponse,
    metadata_token_only: serde_json::Value,
    editor: serde_json::Value,
    search_projection: serde_json::Value,
    provenance: serde_json::Value,
    review_required: bool,
    rag_ready: bool,
}

#[derive(Clone, Debug, Serialize)]
struct SaveDocumentResponse {
    document_id: String,
    version_id: String,
    parent_version_id: String,
    idempotent: bool,
}

#[derive(Debug, Serialize)]
struct SaveDocumentCommandResponse {
    #[serde(flatten)]
    saved: SaveDocumentResponse,
    workspace_revoked: bool,
    workspace_revocation_error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LocalSearchRequest {
    query: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IngestDossierEntryRequest {
    dossier_ref: String,
    entry_ref: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishTokenizedWorkspaceRequest {
    document_ref: String,
    version_ref: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeTokenizedWorkspaceRequest {
    workspace_id: String,
}

#[derive(Debug, Serialize)]
struct LocalSearchResult {
    title_token_only: String,
    content_token_only: String,
    ordinal: u32,
    score: f32,
}

#[derive(Debug, Serialize)]
struct LocalSearchResponse {
    results: Vec<LocalSearchResult>,
}

#[derive(Debug, Serialize)]
struct LocalDocumentSummary {
    document_ref: String,
    version_ref: String,
    title_token_only: String,
}

const LOCAL_KEYRING_SERVICE: &str = "org.hacienda.secrecy-client";
const LOCAL_KEYRING_USER: &str = "local-full-pseudonym-key-v1";
const LOCAL_KEYRING_MANIFEST: &str = "local-full-pseudonym-key-manifest-v1";
const LOCAL_KEYRING_ROTATION_STATE: &str = "local-full-pseudonym-key-rotation-state-v1";
const LOCAL_KEYRING_RESTORE_STATE: &str = "local-full-pseudonym-key-restore-state-v1";
const LOCAL_KEY_INIT_LOCK_FILE: &str = "local-key-initialization.lock";
const LOCAL_KEYRING_MUTATION_LOCK_FILE: &str = "org.hacienda.secrecy-client-keyring.lock";
/// Upper bound on waiting for another launch to release the initialization lock.
/// The wait is polled with `try_lock`, so a stuck holder fails closed instead of
/// blocking the launch forever.
const KEY_INIT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const KEY_INIT_LOCK_POLL: Duration = Duration::from_millis(20);
const NER_MODEL_DIR_ENV: &str = "HACIENDA_NER_MODEL_DIR";
const NER_MODEL_APP_DATA_RELATIVE_DIR: &str = "models/gliner2-pii";
const PINNED_NER_MODEL_ID: &str = "fastino/gliner2-privacy-filter-PII-multi";
const LOCAL_EMBEDDING_PRESET: &str = "multilingual";
const LOCAL_EMBEDDING_VERSION: u32 = 1;
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const ONNXRUNTIME_RESOURCE_TARGET: &str = "macos-x86_64";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const ONNXRUNTIME_RESOURCE_TARGET: &str = "macos-aarch64";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ONNXRUNTIME_RESOURCE_TARGET: &str = "linux-x86_64";
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const ONNXRUNTIME_RESOURCE_TARGET: &str = "linux-aarch64";
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const ONNXRUNTIME_RESOURCE_TARGET: &str = "windows-x86_64";
#[cfg(all(target_os = "windows", target_arch = "aarch64"))]
const ONNXRUNTIME_RESOURCE_TARGET: &str = "windows-aarch64";

#[cfg(target_os = "macos")]
const ONNXRUNTIME_LIBRARY_FILE: &str = "libonnxruntime.dylib";
#[cfg(target_os = "linux")]
const ONNXRUNTIME_LIBRARY_FILE: &str = "libonnxruntime.so";
#[cfg(target_os = "windows")]
const ONNXRUNTIME_LIBRARY_FILE: &str = "onnxruntime.dll";
const LOCAL_EMBEDDING_COLLECTION: &str = "documents-multilingual-v1";

// The asset allowlist now lives in `model-assets/registry.json`, shared with
// Studio's `model-digests.ts` and `hacienda-core`'s native loader through
// `hacienda-model-assets`. Runtime validation deliberately does not trust a
// model-provided manifest; it checks the pinned bytes and then the architecture.

/// Why a local NER model could not be used. Detail stays inside the native
/// process; every host surface maps this to a generic, content-free message.
#[derive(Debug)]
enum NerModelError {
    /// No model directory could be resolved from configuration or app data.
    Unavailable,
    /// The resolved model failed a manifest or architecture check.
    Invalid,
    /// Pinned asset verification failed. Keep the originating error and the
    /// model directory so diagnostics retain operation, path, source and
    /// recovery guidance instead of collapsing to a bare `Invalid`.
    VerificationFailed {
        model_id: &'static str,
        model_dir: PathBuf,
        // Boxed so `NerModelError` stays below clippy's `result_large_err` threshold.
        source: Box<hacienda_model_assets::ModelAssetsError>,
    },
}

impl std::fmt::Display for NerModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => f.write_str("local NER model is unavailable"),
            Self::Invalid => f.write_str("local NER model failed validation"),
            Self::VerificationFailed {
                model_id,
                model_dir,
                source,
            } => write!(
                f,
                "verifying pinned model '{model_id}' at {}: {source}",
                model_dir.display()
            ),
        }
    }
}

impl std::error::Error for NerModelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::VerificationFailed { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

fn resolve_ner_model_dir(app_data_dir: Option<&Path>) -> Result<PathBuf, NerModelError> {
    if let Some(path) = env::var_os(NER_MODEL_DIR_ENV) {
        let path = PathBuf::from(path);
        return (!path.as_os_str().is_empty())
            .then_some(path)
            .ok_or(NerModelError::Unavailable);
    }
    app_data_dir
        .map(|root| root.join(NER_MODEL_APP_DATA_RELATIVE_DIR))
        .ok_or(NerModelError::Unavailable)
}

fn validate_ner_model_assets(model_dir: &Path) -> Result<(), NerModelError> {
    if !model_dir.is_dir() {
        return Err(NerModelError::Unavailable);
    }
    validate_optional_manifest_identity(model_dir)?;
    if let Err(error) = hacienda_model_assets::verify_dir(PINNED_NER_MODEL_ID, model_dir) {
        eprintln!("[ner] pinned model asset verification failed: {error}");
        return Err(NerModelError::VerificationFailed {
            model_id: PINNED_NER_MODEL_ID,
            model_dir: model_dir.to_owned(),
            source: Box::new(error),
        });
    }
    validate_ner_model_architecture(model_dir)
}

fn validate_optional_manifest_identity(model_dir: &Path) -> Result<(), NerModelError> {
    let expected_revision = hacienda_model_assets::model_entry(PINNED_NER_MODEL_ID)
        .and_then(|entry| entry.revision.as_deref())
        .ok_or(NerModelError::Invalid)?;
    let path = model_dir.join("manifest.json");
    if !path.is_file() {
        return Ok(());
    }
    let manifest = serde_json::from_slice::<serde_json::Value>(
        &std::fs::read(path).map_err(|_| NerModelError::Invalid)?,
    )
    .map_err(|_| NerModelError::Invalid)?;
    if manifest.get("model_id").and_then(serde_json::Value::as_str) != Some(PINNED_NER_MODEL_ID)
        || manifest.get("revision").and_then(serde_json::Value::as_str) != Some(expected_revision)
    {
        return Err(NerModelError::Invalid);
    }
    Ok(())
}

fn validate_ner_model_architecture(model_dir: &Path) -> Result<(), NerModelError> {
    let config = read_json_asset(model_dir, "config.json")?;
    if config.get("model_type").and_then(serde_json::Value::as_str) != Some("extractor")
        || config
            .get("counting_layer")
            .and_then(serde_json::Value::as_str)
            != Some("count_lstm")
        || config.get("max_width").and_then(serde_json::Value::as_u64) != Some(8)
        || config
            .get("token_pooling")
            .and_then(serde_json::Value::as_str)
            != Some("first")
        || config.get("model_name").and_then(serde_json::Value::as_str)
            != Some("microsoft/mdeberta-v3-base")
    {
        return Err(NerModelError::Invalid);
    }
    let encoder = read_json_asset(model_dir, "encoder_config/config.json")?;
    if encoder
        .get("model_type")
        .and_then(serde_json::Value::as_str)
        != Some("deberta-v2")
        || encoder
            .get("hidden_size")
            .and_then(serde_json::Value::as_u64)
            != Some(768)
        || encoder
            .get("num_hidden_layers")
            .and_then(serde_json::Value::as_u64)
            != Some(12)
        || encoder
            .get("vocab_size")
            .and_then(serde_json::Value::as_u64)
            != Some(250_112)
    {
        return Err(NerModelError::Invalid);
    }
    let tokenizer = read_json_asset(model_dir, "tokenizer_config.json")?;
    if tokenizer
        .get("tokenizer_class")
        .and_then(serde_json::Value::as_str)
        != Some("DebertaV2Tokenizer")
    {
        return Err(NerModelError::Invalid);
    }
    Ok(())
}

fn read_json_asset(
    model_dir: &Path,
    relative_path: &str,
) -> Result<serde_json::Value, NerModelError> {
    let bytes = std::fs::read(model_dir.join(relative_path)).map_err(|_| NerModelError::Invalid)?;
    serde_json::from_slice(&bytes).map_err(|_| NerModelError::Invalid)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VaultError {
    Locked,
    InvalidKey,
    IncompleteKeySet,
    RandomSourceUnavailable,
    ExistingDataWithoutKey,
    StorageUnavailable,
}

trait LocalPseudonymKeyStore: Send + Sync {
    fn load_or_create(&self) -> Result<LocalPseudonymKeySet, VaultError>;
}

#[derive(Clone)]
struct LocalPseudonymKeySet {
    active: String,
    keys: HashMap<String, Zeroizing<[u8; KEY_BYTES]>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalKeyManifest {
    active: String,
    keys: Vec<String>,
}

impl LocalPseudonymKeySet {
    fn legacy(key: Zeroizing<[u8; KEY_BYTES]>) -> Self {
        Self {
            active: "local".to_owned(),
            keys: HashMap::from([("local".to_owned(), key)]),
        }
    }

    fn retired_ids(&self) -> Result<Vec<KeyId>, VaultError> {
        self.keys
            .keys()
            .filter(|id| id.as_str() != self.active.as_str())
            .map(|id| KeyId::new(id).map_err(|_| VaultError::InvalidKey))
            .collect()
    }

    fn backup_entries(&self) -> Vec<(String, Zeroizing<[u8; KEY_BYTES]>)> {
        self.keys
            .iter()
            .map(|(id, key)| (id.clone(), Zeroizing::new(**key)))
            .collect()
    }
}

/// The OS credential store is the only production source of the LocalFull key.
/// No file, environment variable, renderer state, or provider configuration is used.
struct OsCredentialKeyStore(Option<PathBuf>);

impl LocalPseudonymKeyStore for OsCredentialKeyStore {
    fn load_or_create(&self) -> Result<LocalPseudonymKeySet, VaultError> {
        let _lock = KeyInitializationLock::acquire_keyring()?;
        self.load_or_create_under_keyring_lock()
    }
}

impl OsCredentialKeyStore {
    fn load_or_create_under_keyring_lock(&self) -> Result<LocalPseudonymKeySet, VaultError> {
        let legacy_entry = keyring::Entry::new(LOCAL_KEYRING_SERVICE, LOCAL_KEYRING_USER)
            .map_err(|_| VaultError::Locked)?;
        let manifest_entry = keyring::Entry::new(LOCAL_KEYRING_SERVICE, LOCAL_KEYRING_MANIFEST)
            .map_err(|_| VaultError::Locked)?;
        let legacy_io = || match legacy_entry.get_secret() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(VaultError::Locked),
        };
        let rotation_state_entry =
            keyring::Entry::new(LOCAL_KEYRING_SERVICE, LOCAL_KEYRING_ROTATION_STATE)
                .map_err(|_| VaultError::Locked)?;
        let manifest_io = || match manifest_entry.get_secret() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(VaultError::Locked),
        };
        let rotation_state = match rotation_state_entry.get_secret() {
            Ok(secret) => {
                let active = String::from_utf8(secret).map_err(|_| VaultError::InvalidKey)?;
                KeyId::new(&active).map_err(|_| VaultError::InvalidKey)?;
                Some(active)
            }
            Err(keyring::Error::NoEntry) => None,
            Err(_) => return Err(VaultError::Locked),
        };
        if let Some(raw) = manifest_io()? {
            let manifest: LocalKeyManifest =
                serde_json::from_slice(&raw).map_err(|_| VaultError::InvalidKey)?;
            if !valid_local_key_manifest(&manifest) {
                return Err(VaultError::InvalidKey);
            }
            if rotation_state
                .as_ref()
                .is_some_and(|active| active != &manifest.active)
            {
                return Err(VaultError::IncompleteKeySet);
            }
            if rotation_state.is_none()
                && (manifest.active != "local" || manifest.keys.iter().any(|id| id != "local"))
            {
                self.write_rotation_state(&manifest.active)
                    .map_err(|_| VaultError::IncompleteKeySet)?;
            }
            let mut keys = HashMap::new();
            for id in &manifest.keys {
                let entry = keyring::Entry::new(LOCAL_KEYRING_SERVICE, &keyring_user_for_key(id))
                    .map_err(|_| VaultError::Locked)?;
                let secret = match entry.get_secret() {
                    Ok(secret) => secret,
                    Err(keyring::Error::NoEntry) => return Err(VaultError::ExistingDataWithoutKey),
                    Err(_) => return Err(VaultError::Locked),
                };
                keys.insert(id.clone(), key_from_bytes(secret)?);
            }
            return Ok(LocalPseudonymKeySet {
                active: manifest.active,
                keys,
            });
        }
        manifestless_key_state(rotation_state.as_deref())?;
        let restore_state_entry =
            keyring::Entry::new(LOCAL_KEYRING_SERVICE, LOCAL_KEYRING_RESTORE_STATE)
                .map_err(|_| VaultError::Locked)?;
        match restore_state_entry.get_secret() {
            Ok(_) => return Err(VaultError::IncompleteKeySet),
            Err(keyring::Error::NoEntry) => {}
            Err(_) => return Err(VaultError::Locked),
        }
        let key = load_or_create_key(self.0.as_deref(), legacy_io, |secret| {
            legacy_entry
                .set_secret(secret)
                .map_err(|_| VaultError::Locked)
        })?;
        Ok(LocalPseudonymKeySet::legacy(key))
    }
}

impl OsCredentialKeyStore {
    fn write_rotation_state(&self, active: &str) -> Result<(), KeyLifecycleError> {
        let entry = keyring::Entry::new(LOCAL_KEYRING_SERVICE, LOCAL_KEYRING_ROTATION_STATE)
            .map_err(|_| KeyLifecycleError::Unavailable)?;
        entry
            .set_secret(active.as_bytes())
            .map_err(|_| KeyLifecycleError::ManifestUncertain)?;
        let stored = entry
            .get_secret()
            .map_err(|_| KeyLifecycleError::ManifestUncertain)?;
        if stored != active.as_bytes() {
            return Err(KeyLifecycleError::ManifestUncertain);
        }
        Ok(())
    }

    fn commit_rotation(
        &self,
        next: &LocalPseudonymKeySet,
        expected_active: &str,
        expected_ids: &[String],
    ) -> Result<(), KeyLifecycleError> {
        let _root = self.0.as_deref().ok_or(KeyLifecycleError::Unavailable)?;
        let _lock =
            KeyInitializationLock::acquire_keyring().map_err(|_| KeyLifecycleError::Unavailable)?;
        let keys = self
            .load_or_create_under_keyring_lock()
            .map_err(map_key_lifecycle_vault_error)?;
        let mut current_ids: Vec<_> = keys.keys.keys().cloned().collect();
        current_ids.sort();
        if keys.active != expected_active || current_ids != expected_ids {
            return Err(KeyLifecycleError::StateChanged);
        }
        if next.active == expected_active
            || expected_ids.contains(&next.active)
            || next.keys.len() != keys.keys.len() + 1
            || keys
                .keys
                .iter()
                .any(|(id, key)| next.keys.get(id).map(|next| next.as_ref()) != Some(key.as_ref()))
            || !next.keys.contains_key(&next.active)
        {
            return Err(KeyLifecycleError::CorruptBackup);
        }
        let entry = keyring::Entry::new(LOCAL_KEYRING_SERVICE, &keyring_user_for_key(&next.active))
            .map_err(|_| KeyLifecycleError::Unavailable)?;
        match entry.get_secret() {
            Ok(_) => return Err(KeyLifecycleError::StateChanged),
            Err(keyring::Error::NoEntry) => {}
            Err(_) => return Err(KeyLifecycleError::Unavailable),
        }
        let material = next
            .keys
            .get(&next.active)
            .ok_or(KeyLifecycleError::CorruptBackup)?;
        entry
            .set_secret(material.as_ref())
            .map_err(|_| KeyLifecycleError::Unavailable)?;
        self.write_rotation_state(&next.active)?;
        self.write_manifest(next)
    }

    fn restore(&self, restored: RestoredKeySet) -> Result<(), KeyLifecycleError> {
        let _root = self.0.as_deref().ok_or(KeyLifecycleError::Unavailable)?;
        let _lock =
            KeyInitializationLock::acquire_keyring().map_err(|_| KeyLifecycleError::Unavailable)?;
        let rotation_state_entry =
            keyring::Entry::new(LOCAL_KEYRING_SERVICE, LOCAL_KEYRING_ROTATION_STATE)
                .map_err(|_| KeyLifecycleError::Unavailable)?;
        let rotation_state = match rotation_state_entry.get_secret() {
            Ok(secret) => {
                let active =
                    String::from_utf8(secret).map_err(|_| KeyLifecycleError::CorruptBackup)?;
                KeyId::new(&active).map_err(|_| KeyLifecycleError::CorruptBackup)?;
                Some(active)
            }
            Err(keyring::Error::NoEntry) => None,
            Err(_) => return Err(KeyLifecycleError::Unavailable),
        };
        let restore_state_entry =
            keyring::Entry::new(LOCAL_KEYRING_SERVICE, LOCAL_KEYRING_RESTORE_STATE)
                .map_err(|_| KeyLifecycleError::Unavailable)?;
        match restore_state_entry.get_secret() {
            Ok(_) | Err(keyring::Error::NoEntry) => {}
            Err(_) => return Err(KeyLifecycleError::Unavailable),
        }
        let manifest_entry = keyring::Entry::new(LOCAL_KEYRING_SERVICE, LOCAL_KEYRING_MANIFEST)
            .map_err(|_| KeyLifecycleError::Unavailable)?;
        let current_manifest = match manifest_entry.get_secret() {
            Ok(raw) => {
                let manifest: LocalKeyManifest =
                    serde_json::from_slice(&raw).map_err(|_| KeyLifecycleError::CorruptBackup)?;
                if !valid_local_key_manifest(&manifest) {
                    return Err(KeyLifecycleError::CorruptBackup);
                }
                Some(manifest)
            }
            Err(keyring::Error::NoEntry) => None,
            Err(_) => return Err(KeyLifecycleError::Unavailable),
        };
        let mut current = HashMap::new();
        if let Some(manifest) = &current_manifest {
            for id in &manifest.keys {
                let entry = keyring::Entry::new(LOCAL_KEYRING_SERVICE, &keyring_user_for_key(id))
                    .map_err(|_| KeyLifecycleError::Unavailable)?;
                match entry.get_secret() {
                    Ok(secret) => {
                        current.insert(
                            id.clone(),
                            key_from_bytes(secret).map_err(|_| KeyLifecycleError::CorruptBackup)?,
                        );
                    }
                    Err(keyring::Error::NoEntry) => {}
                    Err(_) => return Err(KeyLifecycleError::Unavailable),
                }
            }
        } else {
            let legacy_entry = keyring::Entry::new(LOCAL_KEYRING_SERVICE, LOCAL_KEYRING_USER)
                .map_err(|_| KeyLifecycleError::Unavailable)?;
            match legacy_entry.get_secret() {
                Ok(secret) => {
                    current.insert(
                        "local".to_owned(),
                        key_from_bytes(secret).map_err(|_| KeyLifecycleError::CorruptBackup)?,
                    );
                }
                Err(keyring::Error::NoEntry) => {}
                Err(_) => return Err(KeyLifecycleError::Unavailable),
            }
        }
        let keys = merge_restored_keys(
            current,
            current_manifest.as_ref(),
            rotation_state.as_deref(),
            restored,
        )?;
        if keys.active != "local" || keys.keys.keys().any(|id| id != "local") {
            if rotation_state.is_none() && current_manifest.is_none() {
                restore_state_entry
                    .set_secret(keys.active.as_bytes())
                    .map_err(|_| KeyLifecycleError::Unavailable)?;
            }
        }
        for (id, key) in &keys.keys {
            let entry = keyring::Entry::new(LOCAL_KEYRING_SERVICE, &keyring_user_for_key(id))
                .map_err(|_| KeyLifecycleError::Unavailable)?;
            match entry.get_secret().map(Zeroizing::new) {
                Ok(existing) if existing.as_slice() == key.as_ref() => continue,
                Ok(_) => return Err(KeyLifecycleError::AlreadyConfigured),
                Err(keyring::Error::NoEntry) => entry
                    .set_secret(key.as_ref())
                    .map_err(|_| KeyLifecycleError::Unavailable)?,
                Err(_) => return Err(KeyLifecycleError::Unavailable),
            }
        }
        self.write_manifest(&keys)?;
        if rotation_state.is_none() && keys.active != "local" {
            self.write_rotation_state(&keys.active)?;
        }
        let _ = restore_state_entry.delete_credential();
        Ok(())
    }

    fn write_manifest(&self, keys: &LocalPseudonymKeySet) -> Result<(), KeyLifecycleError> {
        let mut ids: Vec<_> = keys.keys.keys().cloned().collect();
        ids.sort();
        let manifest = LocalKeyManifest {
            active: keys.active.clone(),
            keys: ids,
        };
        if !valid_local_key_manifest(&manifest) {
            return Err(KeyLifecycleError::CorruptBackup);
        }
        let serialized =
            serde_json::to_vec(&manifest).map_err(|_| KeyLifecycleError::Unavailable)?;
        let entry = keyring::Entry::new(LOCAL_KEYRING_SERVICE, LOCAL_KEYRING_MANIFEST)
            .map_err(|_| KeyLifecycleError::Unavailable)?;
        entry
            .set_secret(&serialized)
            .map_err(|_| KeyLifecycleError::ManifestUncertain)?;
        let raw = entry
            .get_secret()
            .map_err(|_| KeyLifecycleError::ManifestUncertain)?;
        let committed: LocalKeyManifest =
            serde_json::from_slice(&raw).map_err(|_| KeyLifecycleError::ManifestUncertain)?;
        if committed.active != manifest.active || committed.keys != manifest.keys {
            return Err(KeyLifecycleError::ManifestUncertain);
        }
        Ok(())
    }
}

fn merge_restored_keys(
    mut current: HashMap<String, Zeroizing<[u8; KEY_BYTES]>>,
    current_manifest: Option<&LocalKeyManifest>,
    rotation_state: Option<&str>,
    restored: RestoredKeySet,
) -> Result<LocalPseudonymKeySet, KeyLifecycleError> {
    let restored_active = restored.active.clone();
    let expected_active = restore_expected_active(current_manifest, rotation_state);
    if expected_active.is_some_and(|active| active != restored.active) {
        return Err(KeyLifecycleError::StateChanged);
    }
    for (id, key) in restored.keys {
        match current.get(&id) {
            Some(existing) if existing.as_ref() == key.as_ref() => {}
            Some(_) => return Err(KeyLifecycleError::AlreadyConfigured),
            None => {
                current.insert(id, key);
            }
        }
    }
    if current_manifest
        .is_some_and(|manifest| manifest.keys.iter().any(|id| !current.contains_key(id)))
    {
        return Err(KeyLifecycleError::Missing);
    }
    let active = expected_active.map_or(restored_active, str::to_owned);
    if !current.contains_key(&active) {
        return Err(KeyLifecycleError::Missing);
    }
    Ok(LocalPseudonymKeySet {
        active,
        keys: current,
    })
}

fn manifestless_key_state(rotation_state: Option<&str>) -> Result<(), VaultError> {
    if rotation_state.is_some() {
        Err(VaultError::IncompleteKeySet)
    } else {
        Ok(())
    }
}

fn restore_expected_active<'a>(
    current_manifest: Option<&'a LocalKeyManifest>,
    rotation_state: Option<&'a str>,
) -> Option<&'a str> {
    rotation_state.or_else(|| current_manifest.map(|manifest| manifest.active.as_str()))
}

fn rotated_keyset(
    current: &LocalPseudonymKeySet,
) -> Result<LocalPseudonymKeySet, KeyLifecycleError> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|_| KeyLifecycleError::Unavailable)?;
    let encoded = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let id = format!("k{}", &encoded[..15]);
    if current.keys.contains_key(&id) {
        return Err(KeyLifecycleError::StateChanged);
    }
    let mut material = Zeroizing::new([0u8; KEY_BYTES]);
    getrandom::fill(&mut *material).map_err(|_| KeyLifecycleError::Unavailable)?;
    let mut next = current.clone();
    next.active = id.clone();
    next.keys.insert(id, material);
    Ok(next)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyLifecycleError {
    Missing,
    CorruptBackup,
    AlreadyConfigured,
    StateChanged,
    ManifestUncertain,
    Unavailable,
}

fn map_key_lifecycle_vault_error(error: VaultError) -> KeyLifecycleError {
    match error {
        VaultError::ExistingDataWithoutKey => KeyLifecycleError::Missing,
        _ => KeyLifecycleError::Unavailable,
    }
}

fn restore_error_message(error: KeyLifecycleError) -> &'static str {
    match error {
        KeyLifecycleError::AlreadyConfigured => "Backup key material conflicts with an existing key. No existing key was overwritten.",
        KeyLifecycleError::Missing => "The backup does not contain every key required by the current manifest. No active key was changed.",
        KeyLifecycleError::StateChanged => "The backup has a different active key ID than the current keyring. Restore was refused to prevent rollback.",
        KeyLifecycleError::ManifestUncertain => "The keyring may have committed the restored active key, but readback could not confirm it. Restart Hacienda and verify key state before retrying.",
        _ => "The key backup was verified but could not be committed to the OS keyring. No active key was changed.",
    }
}

fn keyring_user_for_key(id: &str) -> String {
    if id == "local" {
        LOCAL_KEYRING_USER.to_owned()
    } else {
        format!("{LOCAL_KEYRING_USER}-{id}")
    }
}

fn valid_local_key_manifest(manifest: &LocalKeyManifest) -> bool {
    !manifest.keys.is_empty()
        && manifest.keys.iter().all(|id| KeyId::new(id).is_ok())
        && manifest.keys.iter().collect::<HashSet<_>>().len() == manifest.keys.len()
        && manifest.keys.contains(&manifest.active)
}

fn local_pseudonym_backup_vault_id(root: &Path) -> Result<String, String> {
    crate::sqlite_vault::SqliteVault::open_existing(
        &root.join("vault.sqlite"),
        None,
        VaultLimits::default(),
    )
    .map(|vault| vault.identity().vault_id.clone())
    .map_err(|_| {
        "The local vault identity is unavailable; no key backup or restoration was performed."
            .to_owned()
    })
}

fn backup_matches_keyset(
    backup: &RestoredKeySet,
    vault_id: &str,
    expected: &LocalPseudonymKeySet,
) -> bool {
    backup.vault_id == vault_id
        && backup.active == expected.active
        && backup.keys.len() == expected.keys.len()
        && expected.keys.iter().all(|(id, key)| {
            backup
                .keys
                .iter()
                .find(|(backup_id, _)| backup_id == id)
                .is_some_and(|(_, backup_key)| backup_key.as_ref() == key.as_ref())
        })
}

/// Exclusive initialization lock for the LocalFull key.
///
/// The OS credential store exposes no compare-and-set primitive: `set_secret`
/// replaces the stored item. Two concurrent first launches would therefore each
/// generate a key, and the launch whose write is overwritten would keep using a key
/// that is no longer the committed one. This guard serialises the whole
/// read/decide/write sequence across processes with an OS advisory lock (`flock` on
/// Unix, `LockFileEx` on Windows) taken on a lock file inside the app data root.
///
/// The lock is held by the kernel, not by the existence of a file: the descriptor is
/// closed — and the lock released — when the process exits or crashes, so a leftover
/// lock file can never block a later launch. Nothing is written to the lock file and
/// no sentinel file is created, so there is no crash state to recover from.
///
/// Initialization uses a lock inside the app-data root. Keyring reads and lifecycle
/// mutations also use one fixed lock in the OS temporary directory, so different
/// Hacienda app-data roots in the same user session serialize access to the shared
/// credential names. The lock does not cover unrelated processes or make the
/// keyring transactional.
///
/// Waiting is bounded: `try_lock` is polled until `KEY_INIT_LOCK_TIMEOUT` elapses,
/// then the launch fails closed with `StorageUnavailable` instead of blocking
/// forever. The no-follow guarantee is limited to the final path component at
/// open time: `O_NOFOLLOW` on Unix fails the open if that component is a link,
/// while `FILE_FLAG_OPEN_REPARSE_POINT` on Windows opens the link itself and is
/// paired with a `symlink_metadata` pre-check that rejects it. Symlinks or
/// reparse points in parent components are not covered, nor is replacing the
/// path after the open: the lock is bound to the descriptor opened here, not to
/// whatever the name resolves to later.
///
/// The keyring lock lives in a private per-user state directory shared by
/// Hacienda processes that use this OS account. Processes with isolated user
/// state directories must not mutate the shared keyring concurrently.
struct KeyInitializationLock {
    file: std::fs::File,
}

impl KeyInitializationLock {
    fn acquire(root: &Path) -> Result<Self, VaultError> {
        Self::acquire_with(root, KEY_INIT_LOCK_TIMEOUT, KEY_INIT_LOCK_POLL)
    }

    /// `timeout` and `poll` are parameters so the bounded wait is testable
    /// without holding a lock for the production timeout.
    fn acquire_with(root: &Path, timeout: Duration, poll: Duration) -> Result<Self, VaultError> {
        Self::acquire_path_with(&root.join(LOCAL_KEY_INIT_LOCK_FILE), timeout, poll)
    }

    fn acquire_keyring() -> Result<Self, VaultError> {
        Self::acquire_keyring_with(KEY_INIT_LOCK_TIMEOUT, KEY_INIT_LOCK_POLL)
    }

    fn acquire_keyring_with(timeout: Duration, poll: Duration) -> Result<Self, VaultError> {
        #[cfg(unix)]
        let parent = env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
            .ok_or(VaultError::StorageUnavailable)?
            .join("hacienda-secrecy-client");
        #[cfg(windows)]
        let parent = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or(VaultError::StorageUnavailable)?
            .join("Hacienda/Secrecy Client");
        #[cfg(not(any(unix, windows)))]
        let parent = env::temp_dir();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&parent)
                .map_err(|_| VaultError::StorageUnavailable)?;
        }
        Self::acquire_path_with(
            &parent.join(LOCAL_KEYRING_MUTATION_LOCK_FILE),
            timeout,
            poll,
        )
    }

    fn acquire_path_with(
        path: &Path,
        timeout: Duration,
        poll: Duration,
    ) -> Result<Self, VaultError> {
        let parent = path.parent().ok_or(VaultError::StorageUnavailable)?;
        std::fs::create_dir_all(parent).map_err(|_| VaultError::StorageUnavailable)?;
        // Reject an existing link before opening it. The OS flags below are the
        // race-safe guarantee; this pre-check gives a clear, fail-closed outcome
        // on Windows too, where OPEN_REPARSE_POINT would open the link itself.
        if std::fs::symlink_metadata(path)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(VaultError::StorageUnavailable);
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW).mode(0o600);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // `FILE_FLAG_OPEN_REPARSE_POINT`; `create(true).truncate(false)` maps
            // to OPEN_ALWAYS, which is compatible (CREATE_ALWAYS is not).
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options
            .open(path)
            .map_err(|_| VaultError::StorageUnavailable)?;
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(VaultError::StorageUnavailable)?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(_)) => return Err(VaultError::StorageUnavailable),
            }
            if Instant::now() >= deadline {
                return Err(VaultError::StorageUnavailable);
            }
            std::thread::sleep(poll);
        }
    }
}

impl Drop for KeyInitializationLock {
    fn drop(&mut self) {
        // Closing the descriptor releases the lock as well; unlocking here makes
        // the hand-off explicit and happens before the file is closed.
        let _ = self.file.unlock();
    }
}

fn load_or_create_key(
    root: Option<&Path>,
    get: impl Fn() -> Result<Option<Vec<u8>>, VaultError>,
    set: impl Fn(&[u8]) -> Result<(), VaultError>,
) -> Result<Zeroizing<[u8; KEY_BYTES]>, VaultError> {
    if let Some(secret) = get()? {
        return key_from_bytes(secret);
    }
    let root = root.ok_or(VaultError::StorageUnavailable)?;
    // The keyring write is an upsert, so the whole initialization is serialized:
    // only one launch may generate and commit the key.
    let _initialization_lock = KeyInitializationLock::acquire(root)?;
    // Re-read under the lock: another launch may have committed the key while this
    // one was waiting for it.
    if let Some(secret) = get()? {
        return key_from_bytes(secret);
    }
    if has_existing_local_data(root)? {
        return Err(VaultError::ExistingDataWithoutKey);
    }
    let mut secret = Zeroizing::new([0_u8; KEY_BYTES]);
    getrandom::fill(&mut *secret).map_err(|_| VaultError::RandomSourceUnavailable)?;
    set(secret.as_ref())?;
    // Re-read so the returned key is the item committed to the OS store.
    key_from_bytes(get()?.ok_or(VaultError::Locked)?)
}

fn has_existing_local_data(root: &Path) -> Result<bool, VaultError> {
    if has_existing_vault_artifacts(root)? {
        return Ok(true);
    }
    let audit = root.join("audit");
    if let Some(nodes) = read_dir_if_exists(&audit)? {
        for node in nodes {
            let node = node.map_err(|_| VaultError::StorageUnavailable)?;
            if !node
                .file_type()
                .map_err(|_| VaultError::StorageUnavailable)?
                .is_dir()
            {
                continue;
            }
            for tenant in
                std::fs::read_dir(node.path()).map_err(|_| VaultError::StorageUnavailable)?
            {
                let tenant = tenant.map_err(|_| VaultError::StorageUnavailable)?;
                if !tenant
                    .file_type()
                    .map_err(|_| VaultError::StorageUnavailable)?
                    .is_dir()
                {
                    continue;
                }
                for artifact in
                    std::fs::read_dir(tenant.path()).map_err(|_| VaultError::StorageUnavailable)?
                {
                    let artifact = artifact.map_err(|_| VaultError::StorageUnavailable)?;
                    let name = artifact.file_name();
                    let name = name.to_string_lossy();
                    if name.ends_with(".seal.json")
                        || (name.ends_with(".jsonl")
                            && artifact
                                .metadata()
                                .map_err(|_| VaultError::StorageUnavailable)?
                                .len()
                                > 0)
                    {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

/// A missing key must never be regenerated when the app root contains local data.
/// The guard does not parse vault formats or catalogue state; any database/sidecar,
/// index, audit record, or entry under `root/vault/` is evidence of prior use.
///
/// Conservative edge cases: a symlinked vault path is evidence and is never followed
/// (`read_dir` would otherwise traverse it); other stat/read failures fail closed as
/// `StorageUnavailable`; and a special-file or symlink *entry* is evidence too, since
/// it occupies the managed vault namespace even though no blob can be read from it.
/// A missing or empty vault directory is not evidence, so a normal first-run
/// initialization is not blocked.
fn has_existing_vault_artifacts(root: &Path) -> Result<bool, VaultError> {
    for name in [
        "vault.sqlite",
        "vault.sqlite-wal",
        "vault.sqlite-shm",
        "vault.sqlite-journal",
    ] {
        match std::fs::symlink_metadata(root.join(name)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(VaultError::StorageUnavailable),
        }
    }

    let vault = root.join("vault");
    match std::fs::symlink_metadata(&vault) {
        Ok(metadata) if metadata.file_type().is_symlink() => return Ok(true),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(VaultError::StorageUnavailable),
    }
    // A directory entry that cannot be yielded is still an entry: treat it as
    // evidence rather than silently deciding the vault is empty.
    Ok(read_dir_if_exists(&vault)?
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false))
}

fn read_dir_if_exists(path: &Path) -> Result<Option<std::fs::ReadDir>, VaultError> {
    match std::fs::read_dir(path) {
        Ok(entries) => Ok(Some(entries)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(VaultError::StorageUnavailable),
    }
}

#[cfg(test)]
mod local_key_store_tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        fs,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Barrier,
        },
    };

    fn test_root() -> PathBuf {
        let root = env::temp_dir().join(format!("hacienda-key-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).expect("create test root");
        root
    }

    #[test]
    fn manifestless_keyring_with_rotation_marker_requires_recovery() {
        assert_eq!(
            manifestless_key_state(Some("k0123456789abcde")),
            Err(VaultError::IncompleteKeySet)
        );
        assert_eq!(manifestless_key_state(None), Ok(()));
    }

    #[test]
    fn restore_requires_the_last_recorded_active_id_when_manifest_is_missing() {
        assert_eq!(
            restore_expected_active(None, Some("k0123456789abcde")),
            Some("k0123456789abcde")
        );
        let stale = RestoredKeySet {
            vault_id: "synthetic-vault".to_owned(),
            active: "local".to_owned(),
            keys: vec![("local".to_owned(), Zeroizing::new([7_u8; KEY_BYTES]))],
        };
        assert!(matches!(
            merge_restored_keys(HashMap::new(), None, Some("k0123456789abcde"), stale),
            Err(KeyLifecycleError::StateChanged)
        ));
    }

    #[test]
    fn incomplete_restore_state_does_not_block_a_new_backup_choice() {
        assert_eq!(restore_expected_active(None, None), None);
        assert_eq!(
            restore_expected_active(None, Some("k1123456789abcde")),
            Some("k1123456789abcde")
        );
    }

    #[test]
    fn search_aliases_include_active_and_retired_key_tokens() {
        let keys = rotated_keyset(&LocalPseudonymKeySet::legacy(Zeroizing::new(
            [7_u8; KEY_BYTES],
        )))
        .unwrap();
        let active = Pseudonymiser::new(
            &LocalKeyResolver(keys.clone()),
            &TenantId::default_tenant(),
            &keys.retired_ids().unwrap(),
        )
        .unwrap()
        .token(&PiiCategory::Email, "synthetic@example.test")
        .unwrap();
        let aliases = local_search_aliases(&keys, "synthetic@example.test", &active).unwrap();
        let retired = Pseudonymiser::with_active(
            &LocalKeyResolver(keys.clone()),
            &TenantId::default_tenant(),
            KeyId::new("local").unwrap(),
            &[],
        )
        .unwrap()
        .token(&PiiCategory::Email, "synthetic@example.test")
        .unwrap();
        assert!(aliases.contains(&active));
        assert!(aliases.contains(&retired));
    }

    #[test]
    fn keyring_mutation_lock_is_shared_across_app_data_roots() {
        let root = test_root();
        let shared_path = root.join(LOCAL_KEYRING_MUTATION_LOCK_FILE);
        let held = KeyInitializationLock::acquire_path_with(
            &shared_path,
            Duration::from_millis(20),
            Duration::from_millis(1),
        )
        .unwrap();
        assert!(KeyInitializationLock::acquire_path_with(
            &shared_path,
            Duration::ZERO,
            Duration::ZERO
        )
        .is_err());
        drop(held);
        assert!(KeyInitializationLock::acquire_path_with(
            &shared_path,
            Duration::from_millis(20),
            Duration::from_millis(1)
        )
        .is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rotating_active_key_keeps_legacy_aliases_revealable() {
        let tenant = TenantId::default_tenant();
        let old = LocalPseudonymKeySet::legacy(Zeroizing::new([7_u8; KEY_BYTES]));
        let old_resolver = LocalKeyResolver(old);
        let before = Pseudonymiser::new(&old_resolver, &tenant, &[]).unwrap();
        let token = before
            .token(&PiiCategory::Email, "synthetic@example.test")
            .unwrap();

        let rotated = rotated_keyset(&LocalPseudonymKeySet::legacy(Zeroizing::new(
            [7_u8; KEY_BYTES],
        )))
        .unwrap();
        let retired = rotated.retired_ids().unwrap();
        let after = Pseudonymiser::new(&LocalKeyResolver(rotated), &tenant, &retired).unwrap();
        assert_eq!(after.reveal(&token).unwrap(), "synthetic@example.test");
        assert_ne!(
            after
                .token(&PiiCategory::Email, "synthetic@example.test")
                .unwrap(),
            token
        );
    }

    #[test]
    fn rotation_backup_round_trip_matches_pending_key_set_and_vault_identity() {
        let current = LocalPseudonymKeySet::legacy(Zeroizing::new([7_u8; KEY_BYTES]));
        let pending = rotated_keyset(&current).unwrap();
        let encrypted = pseudonym_key_backup::encrypt(
            "synthetic-vault",
            &pending.active,
            &pending.backup_entries(),
            "synthetic recovery passphrase",
        )
        .unwrap();
        let backup =
            pseudonym_key_backup::decrypt(&encrypted, "synthetic recovery passphrase").unwrap();
        assert!(backup_matches_keyset(&backup, "synthetic-vault", &pending));
        assert!(!backup_matches_keyset(&backup, "different-vault", &pending));
    }

    #[test]
    fn restore_manifest_readback_failure_is_reported_as_uncertain() {
        let message = restore_error_message(KeyLifecycleError::ManifestUncertain);
        assert!(message.contains("may have committed"));
        assert!(!message.contains("No active key was changed"));
    }

    #[test]
    fn recovery_fills_a_missing_retired_key_without_changing_active_key() {
        let manifest = LocalKeyManifest {
            active: "k2".to_owned(),
            keys: vec!["local".to_owned(), "k1".to_owned(), "k2".to_owned()],
        };
        let current = HashMap::from([
            ("local".to_owned(), Zeroizing::new([7_u8; KEY_BYTES])),
            ("k2".to_owned(), Zeroizing::new([9_u8; KEY_BYTES])),
        ]);
        let restored = RestoredKeySet {
            vault_id: "synthetic-vault".to_owned(),
            active: "k2".to_owned(),
            keys: vec![
                ("local".to_owned(), Zeroizing::new([7_u8; KEY_BYTES])),
                ("k1".to_owned(), Zeroizing::new([8_u8; KEY_BYTES])),
                ("k2".to_owned(), Zeroizing::new([9_u8; KEY_BYTES])),
            ],
        };
        let merged = merge_restored_keys(current, Some(&manifest), None, restored).unwrap();
        assert_eq!(merged.active, "k2");
        assert_eq!(merged.keys.len(), 3);
        assert_eq!(*merged.keys["k1"], [8_u8; KEY_BYTES]);
    }

    #[test]
    fn recovery_refuses_stale_active_key_and_conflicting_material() {
        let manifest = LocalKeyManifest {
            active: "k2".to_owned(),
            keys: vec!["local".to_owned(), "k2".to_owned()],
        };
        let current = HashMap::from([("k2".to_owned(), Zeroizing::new([9_u8; KEY_BYTES]))]);
        let stale = RestoredKeySet {
            vault_id: "synthetic-vault".to_owned(),
            active: "local".to_owned(),
            keys: vec![("local".to_owned(), Zeroizing::new([7_u8; KEY_BYTES]))],
        };
        assert!(matches!(
            merge_restored_keys(current, Some(&manifest), None, stale),
            Err(KeyLifecycleError::StateChanged)
        ));

        let current = HashMap::from([("k2".to_owned(), Zeroizing::new([9_u8; KEY_BYTES]))]);
        let conflicting = RestoredKeySet {
            vault_id: "synthetic-vault".to_owned(),
            active: "k2".to_owned(),
            keys: vec![("k2".to_owned(), Zeroizing::new([1_u8; KEY_BYTES]))],
        };
        assert!(matches!(
            merge_restored_keys(current, Some(&manifest), None, conflicting),
            Err(KeyLifecycleError::AlreadyConfigured)
        ));
    }

    #[test]
    fn recovery_reports_missing_required_key_instead_of_claiming_success() {
        let manifest = LocalKeyManifest {
            active: "k2".to_owned(),
            keys: vec!["local".to_owned(), "k1".to_owned(), "k2".to_owned()],
        };
        let current = HashMap::from([("k2".to_owned(), Zeroizing::new([9_u8; KEY_BYTES]))]);
        let incomplete = RestoredKeySet {
            vault_id: "synthetic-vault".to_owned(),
            active: "k2".to_owned(),
            keys: vec![("k2".to_owned(), Zeroizing::new([9_u8; KEY_BYTES]))],
        };
        assert!(matches!(
            merge_restored_keys(current, Some(&manifest), None, incomplete),
            Err(KeyLifecycleError::Missing)
        ));
    }

    #[test]
    fn fresh_install_creates_key_even_with_model_cache_and_empty_audit() {
        let root = test_root();
        fs::create_dir_all(root.join("models/xberg-embeddings")).unwrap();
        fs::create_dir_all(root.join("audit/node/local-full")).unwrap();
        fs::write(root.join("audit/node/local-full/empty.jsonl"), []).unwrap();
        let stored = RefCell::new(None);
        let sets = Cell::new(0);
        let key = load_or_create_key(
            Some(&root),
            || Ok(stored.borrow().clone()),
            |secret| {
                sets.set(sets.get() + 1);
                *stored.borrow_mut() = Some(secret.to_vec());
                Ok(())
            },
        )
        .expect("fresh installation initializes key");
        assert_eq!(sets.get(), 1);
        assert_eq!(stored.borrow().as_deref(), Some(key.as_ref()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_key_with_existing_document_or_audit_refuses_creation() {
        for artifact in [
            "audit/node/local-full/segment.jsonl",
            "audit/node/local-full/segment.seal.json",
        ] {
            let root = test_root();
            let path = root.join(artifact);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if artifact.ends_with(".jsonl") {
                fs::write(&path, b"synthetic audit entry\n").unwrap();
            } else {
                fs::write(&path, b"synthetic seal").unwrap();
            }
            let sets = Cell::new(0);
            assert_eq!(
                load_or_create_key(
                    Some(&root),
                    || Ok(None),
                    |_| {
                        sets.set(sets.get() + 1);
                        Ok(())
                    }
                )
                .map(|_| ()),
                Err(VaultError::ExistingDataWithoutKey)
            );
            assert_eq!(sets.get(), 0);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn unkeyed_lancedb_data_does_not_block_vault_key_creation() {
        let root = test_root();
        let table = root.join("lancedb/__hacienda_rag_646f6373_documents.lance");
        fs::create_dir_all(&table).unwrap();

        let sets = Cell::new(0);
        let stored = RefCell::new(None);
        load_or_create_key(
            Some(&root),
            || Ok(stored.borrow().clone()),
            |secret| {
                sets.set(sets.get() + 1);
                *stored.borrow_mut() = Some(secret.to_vec());
                Ok(())
            },
        )
        .expect("LanceDB data is not protected by the vault key");
        assert_eq!(sets.get(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    fn assert_no_key_created(root: &Path, expected: VaultError) {
        let sets = Cell::new(0);
        assert_eq!(
            load_or_create_key(
                Some(root),
                || Ok(None),
                |_| {
                    sets.set(sets.get() + 1);
                    Ok(())
                },
            )
            .map(|_| ()),
            Err(expected),
            "a missing key must not be generated"
        );
        assert_eq!(sets.get(), 0, "no key must be written to the OS store");
    }

    #[test]
    fn vault_directory_empty_vs_non_empty_at_first_run() {
        // An empty vault is not proof of prior data: normal first-run initialization
        // must still create the key.
        let root = test_root();
        fs::create_dir(root.join("vault")).unwrap();
        let sets = Cell::new(0);
        let stored = RefCell::new(None);
        let key = load_or_create_key(
            Some(&root),
            || Ok(stored.borrow().clone()),
            |secret| {
                sets.set(sets.get() + 1);
                *stored.borrow_mut() = Some(secret.to_vec());
                Ok(())
            },
        )
        .expect("empty vault does not block first-run initialization");
        assert_eq!(sets.get(), 1);
        assert_eq!(stored.borrow().as_deref(), Some(key.as_ref()));
        fs::remove_dir_all(root).unwrap();

        // Any entry is evidence of a catalog/blob/head or a leftover private temp
        // file. No format parsing is involved, so an unknown artifact cannot be
        // mistaken for emptiness and overwritten with a fresh key.
        for artifact in ["catalog.blob", "head", ".blob.random.tmp"] {
            let root = test_root();
            fs::create_dir(root.join("vault")).unwrap();
            fs::write(
                root.join("vault").join(artifact),
                b"synthetic vault artifact",
            )
            .unwrap();
            assert_no_key_created(&root, VaultError::ExistingDataWithoutKey);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn unreadable_vault_path_fails_closed_without_key_creation() {
        // A vault path that is not a readable directory cannot prove the vault empty.
        let root = test_root();
        fs::write(root.join("vault"), b"not a directory").unwrap();
        assert_no_key_created(&root, VaultError::StorageUnavailable);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_vault_path_fails_closed_without_key_creation() {
        let root = test_root();
        let elsewhere =
            env::temp_dir().join(format!("hacienda-vault-link-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&elsewhere).unwrap();
        // The target is empty, but following a managed-directory symlink could hide
        // artifacts outside the root, so the link itself is sufficient evidence.
        std::os::unix::fs::symlink(&elsewhere, root.join("vault")).unwrap();
        assert_no_key_created(&root, VaultError::ExistingDataWithoutKey);
        fs::remove_dir_all(elsewhere).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_special_entries_in_vault_count_as_artifacts() {
        use std::os::unix::ffi::OsStrExt;

        let root = test_root();
        fs::create_dir(root.join("vault")).unwrap();
        std::os::unix::fs::symlink(
            root.join("vault").join("missing"),
            root.join("vault").join("link"),
        )
        .unwrap();
        assert_no_key_created(&root, VaultError::ExistingDataWithoutKey);
        fs::remove_dir_all(root).unwrap();

        let root = test_root();
        fs::create_dir(root.join("vault")).unwrap();
        let fifo =
            std::ffi::CString::new(root.join("vault").join("fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a live NUL-terminated path inside a private test directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_no_key_created(&root, VaultError::ExistingDataWithoutKey);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn existing_secret_is_loaded_without_storage_probe_or_write() {
        let secret = vec![7; KEY_BYTES];
        let key = load_or_create_key(None, || Ok(Some(secret.clone())), |_| panic!("no write"))
            .expect("existing secret");
        assert_eq!(key.as_ref(), secret.as_slice());
    }

    #[test]
    fn locked_keyring_stays_an_error_without_creation() {
        assert_eq!(
            load_or_create_key(None, || Err(VaultError::Locked), |_| panic!("no write"))
                .map(|_| ()),
            Err(VaultError::Locked)
        );
    }

    /// Race-window widening for the concurrency tests: the read that decides to
    /// create a key is followed by a short pause, so an implementation without the
    /// initialization lock writes more than one key instead of winning by
    /// scheduling luck.
    const CONCURRENCY_WINDOW: Duration = Duration::from_millis(250);

    /// The OS store is replaced on every write, like `keyring::Entry::set_secret`:
    /// there is no compare-and-set, so concurrent launches must be serialized by the
    /// initialization lock instead.
    #[test]
    fn concurrent_first_launch_creates_one_key() {
        let root = test_root();
        let launches = 4;
        let stored = Arc::new(Mutex::new(None::<Vec<u8>>));
        let sets = Arc::new(AtomicUsize::new(0));
        // Every launch reads the empty store before any of them writes, so the race
        // is exercised instead of being decided by scheduling luck.
        let first_reads = Arc::new(Barrier::new(launches));

        let handles: Vec<_> = (0..launches)
            .map(|_| {
                let root = root.clone();
                let stored = Arc::clone(&stored);
                let sets = Arc::clone(&sets);
                let first_reads = Arc::clone(&first_reads);
                std::thread::spawn(move || {
                    let reads = AtomicUsize::new(0);
                    load_or_create_key(
                        Some(&root),
                        || {
                            let current = stored.lock().expect("store lock").clone();
                            let call = reads.fetch_add(1, Ordering::SeqCst);
                            if call == 0 {
                                let _ = first_reads.wait();
                            } else if call == 1 && current.is_none() {
                                // The read that decides to create the key: pause
                                // before the write so that an unprotected launch
                                // writes its own key over the committed one.
                                std::thread::sleep(CONCURRENCY_WINDOW);
                            }
                            Ok(current)
                        },
                        |secret| {
                            sets.fetch_add(1, Ordering::SeqCst);
                            *stored.lock().expect("store lock") = Some(secret.to_vec());
                            Ok(())
                        },
                    )
                    .expect("concurrent first launch initializes the key")
                })
            })
            .collect();

        let keys: Vec<Vec<u8>> = handles
            .into_iter()
            .map(|handle| handle.join().expect("launch thread").to_vec())
            .collect();
        assert_eq!(
            sets.load(Ordering::SeqCst),
            1,
            "only one launch may write the key"
        );
        let committed = stored
            .lock()
            .expect("store lock")
            .clone()
            .expect("committed key");
        for key in &keys {
            assert_eq!(key, &committed, "every launch must use the committed key");
        }
        fs::remove_dir_all(root).unwrap();
    }

    const CHILD_ROOT_ENV: &str = "HACIENDA_KEY_INIT_CHILD_ROOT";
    const CHILD_INDEX_ENV: &str = "HACIENDA_KEY_INIT_CHILD_INDEX";
    const CHILD_LAUNCHES_ENV: &str = "HACIENDA_KEY_INIT_CHILD_LAUNCHES";

    /// Child half of `concurrent_processes_create_one_key`: one independent launch
    /// of the test binary, with the OS keyring replaced by a file that is replaced
    /// on every write (an upsert, like `set_secret`).
    fn run_key_initialization_child(root: &Path, index: usize, launches: usize) {
        let store_path = root.join("keyring-store.bin");
        let reads = AtomicUsize::new(0);
        let key = load_or_create_key(
            Some(root),
            || {
                let current = fs::read(&store_path).ok().filter(|bytes| !bytes.is_empty());
                let call = reads.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    // Signal that this launch has read the store, then wait until
                    // every launch has read it: the writes below then race. The fast
                    // path reads before the lock is taken, so every launch reaches
                    // this point.
                    fs::write(root.join(format!("read-{index}.marker")), b"read")
                        .expect("read marker");
                    wait_for_launch_reads(root, launches);
                } else if call == 1 && current.is_none() {
                    // The read that decides to create the key: pause before the
                    // write so that an unprotected launch writes its own key over
                    // the committed one.
                    std::thread::sleep(CONCURRENCY_WINDOW);
                }
                Ok(current)
            },
            |secret| {
                fs::write(root.join(format!("set-{index}.marker")), b"set").expect("set marker");
                fs::write(&store_path, secret).expect("store write");
                Ok(())
            },
        )
        .expect("child launch initializes the key");
        fs::write(root.join(format!("key-{index}.bin")), key.as_ref()).expect("key output");
    }

    fn wait_for_launch_reads(root: &Path, launches: usize) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let reads = fs::read_dir(root)
                .map(|entries| {
                    entries
                        .filter_map(|entry| entry.ok())
                        .filter(|entry| entry.file_name().to_string_lossy().starts_with("read-"))
                        .count()
                })
                .unwrap_or(0);
            if reads >= launches {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the concurrent launches"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Two application launches are separate processes: the initialization lock has
    /// to hold across them, not only across the threads of one process.
    #[test]
    fn concurrent_processes_create_one_key() {
        use std::process::{Command, Stdio};

        if let Ok(root) = env::var(CHILD_ROOT_ENV) {
            let index = env::var(CHILD_INDEX_ENV)
                .expect("child index")
                .parse()
                .expect("child index");
            let launches = env::var(CHILD_LAUNCHES_ENV)
                .expect("child launches")
                .parse()
                .expect("child launches");
            run_key_initialization_child(&PathBuf::from(root), index, launches);
            return;
        }

        let root = test_root();
        let launches = 4;
        let executable = env::current_exe().expect("test executable");
        let mut children = Vec::new();
        for index in 0..launches {
            children.push(
                Command::new(&executable)
                    .args([
                        "--exact",
                        "local_key_store_tests::concurrent_processes_create_one_key",
                    ])
                    .env(CHILD_ROOT_ENV, &root)
                    .env(CHILD_INDEX_ENV, index.to_string())
                    .env(CHILD_LAUNCHES_ENV, launches.to_string())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("spawn concurrent launch"),
            );
        }
        for child in children {
            let output = child.wait_with_output().expect("wait for launch");
            assert!(
                output.status.success(),
                "concurrent launch failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let sets = fs::read_dir(&root)
            .expect("root listing")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("set-"))
            .count();
        assert_eq!(sets, 1, "only one launch may write the key");
        let committed = fs::read(root.join("keyring-store.bin")).expect("committed key");
        for index in 0..launches {
            let key = fs::read(root.join(format!("key-{index}.bin"))).expect("launch key");
            assert_eq!(key, committed, "every launch must use the committed key");
        }
        fs::remove_dir_all(root).unwrap();
    }

    const LOCK_HOLDER_CHILD_ENV: &str = "HACIENDA_KEY_LOCK_HOLDER_CHILD";
    const LOCK_HOLDER_READY: &str = "holder.ready";

    /// Child half of `key_init_lock_wait_is_bounded`: a separate process holds the
    /// lock so the contention is real on Windows too, where byte-range locks are
    /// associated with a process rather than only with a file descriptor.
    fn run_lock_holder_child(root: &Path) {
        let _holder = KeyInitializationLock::acquire_with(
            root,
            Duration::from_secs(10),
            Duration::from_millis(10),
        )
        .expect("child acquires the lock");
        fs::write(root.join(LOCK_HOLDER_READY), b"ready").expect("ready marker");
        std::thread::sleep(Duration::from_secs(3));
    }

    /// A launch that cannot get the initialization lock must give up after a
    /// bounded delay instead of waiting forever, and must be able to acquire it
    /// once the holder exits.
    #[test]
    fn key_init_lock_wait_is_bounded_across_processes() {
        use std::process::{Command, Stdio};

        if let Ok(root) = env::var(LOCK_HOLDER_CHILD_ENV) {
            run_lock_holder_child(&PathBuf::from(root));
            return;
        }

        let root = test_root();
        let executable = env::current_exe().expect("test executable");
        let child = Command::new(&executable)
            .args([
                "--exact",
                "local_key_store_tests::key_init_lock_wait_is_bounded_across_processes",
            ])
            .env(LOCK_HOLDER_CHILD_ENV, &root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn lock holder");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !root.join(LOCK_HOLDER_READY).exists() {
            assert!(Instant::now() < deadline, "lock holder did not start");
            std::thread::sleep(Duration::from_millis(10));
        }

        let start = Instant::now();
        assert_eq!(
            KeyInitializationLock::acquire_with(
                &root,
                Duration::from_millis(200),
                Duration::from_millis(10),
            )
            .map(|_| ()),
            Err(VaultError::StorageUnavailable),
            "a contended lock must fail closed instead of waiting indefinitely"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "bounded wait took too long: {:?}",
            start.elapsed()
        );

        let output = child.wait_with_output().expect("wait for lock holder");
        assert!(
            output.status.success(),
            "lock holder failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            KeyInitializationLock::acquire_with(
                &root,
                Duration::from_secs(1),
                Duration::from_millis(10),
            )
            .is_ok(),
            "the OS releases the lock when the holder exits"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_lock_file_fails_closed_without_locking_the_target() {
        let root = test_root();
        let target = root.join("unrelated-target");
        fs::write(&target, b"unrelated").unwrap();
        std::os::unix::fs::symlink(&target, root.join(LOCAL_KEY_INIT_LOCK_FILE)).unwrap();
        assert_eq!(
            KeyInitializationLock::acquire(&root).map(|_| ()),
            Err(VaultError::StorageUnavailable)
        );
        // The target was not opened as the lock, so a separate handle can still
        // lock it: nothing was redirected through the symlink.
        let target_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .expect("target is still a plain file");
        target_file.try_lock().expect("target lock is available");
        drop(target_file);
        fs::remove_dir_all(root).unwrap();
    }
}

fn key_from_bytes(secret: Vec<u8>) -> Result<Zeroizing<[u8; KEY_BYTES]>, VaultError> {
    let secret = Zeroizing::new(secret);
    let key: [u8; KEY_BYTES] = secret
        .as_slice()
        .try_into()
        .map_err(|_| VaultError::InvalidKey)?;
    Ok(Zeroizing::new(key))
}

struct LocalKeyResolver(LocalPseudonymKeySet);

impl KeyResolver for LocalKeyResolver {
    fn active(
        &self,
        _tenant: &TenantId,
    ) -> Result<PseudonymKey, hacienda_core::redaction::PseudonymError> {
        let id = KeyId::new(&self.0.active)?;
        let key = self.0.keys.get(id.as_str()).ok_or_else(|| {
            hacienda_core::redaction::PseudonymError::KeyNotFound {
                id: id.as_str().to_owned(),
                variable: "LocalFull OS credential store".to_owned(),
            }
        })?;
        PseudonymKey::from_bytes(id, key.as_ref())
    }

    fn resolve(
        &self,
        _tenant: &TenantId,
        id: &KeyId,
    ) -> Result<PseudonymKey, hacienda_core::redaction::PseudonymError> {
        let key = self.0.keys.get(id.as_str()).ok_or_else(|| {
            hacienda_core::redaction::PseudonymError::KeyNotFound {
                id: id.as_str().to_owned(),
                variable: "LocalFull OS credential store".to_owned(),
            }
        })?;
        PseudonymKey::from_bytes(id.clone(), key.as_ref())
    }
}

fn local_full_profile(lancedb_path: &Path, vault_id: &str) -> InstallationConfig {
    InstallationConfig::LocalFull(LocalFullConfig {
        client: ClientSurface::LocalTauri,
        trust_boundary: TrustBoundary::LocalProcess,
        hacienda: Some(ServiceEndpoint::new("http://127.0.0.1:0")),
        xberg: Some(ServiceEndpoint::new("http://127.0.0.1:0")),
        gateway: Some(GatewayConfig::Local {
            id: GatewayId("local-full".into()),
            endpoint: ServiceEndpoint::new("http://127.0.0.1:0"),
        }),
        storage: LocalStorageTopology {
            vault: Some(EncryptedLocalVault {
                id: VaultId(vault_id.to_owned()),
                path: StoragePath("<native-vault>".into()),
                key_reference: SecretReference("os-keychain:local-full".into()),
            }),
            lancedb: LanceDbTopology::LocalEmbedded {
                path: StoragePath(lancedb_path.to_string_lossy().into_owned()),
            },
        },
        provider_route: ProviderRoute::RedactedViaGateway {
            gateway: GatewayId("local-full".into()),
        },
    })
}

#[cfg(all(feature = "ner-candle", not(target_arch = "wasm32")))]
fn configured_document_runtime(
    keys: &LocalPseudonymKeySet,
    app_data_dir: &Path,
) -> Result<(hacienda_core::HaciendaFacade, TrustedEditorRevisionIssuer), String> {
    let model_dir = resolve_ner_model_dir(Some(app_data_dir))
        .and_then(|path| validate_ner_model_assets(&path).map(|()| path))
        .map_err(|_| "LocalFull PII model is unavailable".to_owned())?;
    let mut pipeline_config = PipelineConfig::default();
    pipeline_config.redaction.mode = RedactionMode::Pseudonymize;
    pipeline_config.model.enabled = true;
    pipeline_config.model.model_dir = Some(model_dir);
    let resolver = Arc::new(LocalKeyResolver(keys.clone()));
    let mut facade_config = HaciendaConfig::default().with_pii(pipeline_config.clone());
    facade_config.review = Some(Default::default());
    facade_config.extraction.ocr = Some(xberg::OcrConfig {
        backend: "tesseract".to_owned(),
        language: vec!["fra".to_owned(), "eng".to_owned()],
        ..Default::default()
    });
    let retired = keys
        .retired_ids()
        .map_err(|_| "LocalFull pseudonym keys are unavailable".to_owned())?;
    let facade = hacienda_core::HaciendaFacade::with_key_resolver(
        facade_config,
        Arc::clone(&resolver) as Arc<dyn KeyResolver>,
        &retired,
    )
    .map_err(|_| "LocalFull Hacienda/Xberg runtime is unavailable".to_owned())?;
    let pseudonymiser = Arc::new(
        Pseudonymiser::new(resolver.as_ref(), &TenantId::default_tenant(), &retired)
            .map_err(|_| "LocalFull pseudonym vault is unavailable".to_owned())?,
    );
    let pipeline = Arc::new(
        PiiPipeline::with_pseudonymiser(pipeline_config, Some(pseudonymiser))
            .map_err(|_| "LocalFull PII pipeline is unavailable".to_owned())?,
    );
    let issuer = TrustedEditorRevisionIssuer::new(pipeline)
        .map_err(|_| "LocalFull editor pipeline is unavailable".to_owned())?;
    Ok((facade, issuer))
}

fn local_search_aliases(
    keys: &LocalPseudonymKeySet,
    query: &str,
    active_alias: &str,
) -> Result<Vec<String>, String> {
    let resolver = LocalKeyResolver(keys.clone());
    let tenant = TenantId::default_tenant();
    let mut ids = keys
        .keys
        .keys()
        .filter(|id| *id != &keys.active)
        .cloned()
        .collect::<Vec<_>>();
    ids.sort();
    let mut aliases = vec![active_alias.to_owned()];
    for id in ids {
        let id =
            KeyId::new(&id).map_err(|_| "LocalFull pseudonym keys are unavailable".to_owned())?;
        let pseudonymiser = Pseudonymiser::with_active(&resolver, &tenant, id, &[])
            .map_err(|_| "LocalFull pseudonym keys are unavailable".to_owned())?;
        for category in [
            PiiCategory::Email,
            PiiCategory::PhoneNumber,
            PiiCategory::Address,
            PiiCategory::Ssn,
            PiiCategory::PassportNumber,
            PiiCategory::DriversLicense,
            PiiCategory::EuVat,
            PiiCategory::FrNir,
            PiiCategory::FrSiren,
            PiiCategory::FrSiret,
            PiiCategory::NationalId,
            PiiCategory::TaxId,
            PiiCategory::CreditCard,
            PiiCategory::Iban,
            PiiCategory::BankAccount,
            PiiCategory::RoutingNumber,
            PiiCategory::SwiftBic,
            PiiCategory::CryptoWallet,
            PiiCategory::MedicalRecordNumber,
            PiiCategory::HealthPlanNumber,
            PiiCategory::Diagnosis,
            PiiCategory::Medication,
            PiiCategory::Username,
            PiiCategory::Password,
            PiiCategory::ApiKey,
            PiiCategory::SecretToken,
            PiiCategory::JwtToken,
            PiiCategory::IpAddress,
            PiiCategory::MacAddress,
            PiiCategory::Url,
            PiiCategory::LicensePlate,
            PiiCategory::VehicleVin,
            PiiCategory::DateOfBirth,
            PiiCategory::FullName,
            PiiCategory::Person,
            PiiCategory::Organization,
            PiiCategory::FirstName,
            PiiCategory::MiddleName,
            PiiCategory::LastName,
            PiiCategory::StreetAddress,
            PiiCategory::City,
            PiiCategory::StateOrRegion,
            PiiCategory::PostalCode,
            PiiCategory::Country,
            PiiCategory::GovernmentId,
            PiiCategory::PaymentCard,
            PiiCategory::CardExpiry,
            PiiCategory::CardCvv,
        ] {
            if !active_alias.contains(&format!("[{}:", category).to_uppercase()) {
                continue;
            }
            if let Ok(alias) = pseudonymiser.token(&category, query) {
                aliases.push(alias);
            }
        }
    }
    aliases.sort();
    aliases.dedup();
    Ok(aliases)
}

fn validate_bundled_tessdata_dir(path: &Path) -> Result<(), String> {
    for language in ["eng", "fra"] {
        if !path.join(format!("{language}.traineddata")).is_file() {
            return Err(format!(
                "Bundled Tesseract language data is missing: {language}"
            ));
        }
    }
    Ok(())
}

#[cfg(not(test))]
fn configure_bundled_tessdata(app: &tauri::App) -> Result<(), String> {
    let tessdata_dir = app
        .path()
        .resource_dir()
        .map_err(|_| "Bundled Tesseract resource directory is unavailable")?
        .join("resources/tessdata");
    validate_bundled_tessdata_dir(&tessdata_dir)?;
    // Xberg's resolver honors TESSDATA_PREFIX before its download/cache fallback.
    env::set_var("TESSDATA_PREFIX", tessdata_dir);
    Ok(())
}

#[cfg(any(not(feature = "ner-candle"), target_arch = "wasm32"))]
fn configured_document_runtime(
    _keys: &LocalPseudonymKeySet,
    _app_data_dir: &Path,
) -> Result<(hacienda_core::HaciendaFacade, TrustedEditorRevisionIssuer), String> {
    Err("LocalFull document ingestion requires the real NER model feature".to_owned())
}

/// The single LocalFull native runtime. Document ingestion, the local viewer
/// and the email session service all consume the SAME facade (built with the
/// OS-keychain `LocalKeyResolver`), the same RAG store and the same audit
/// store. There is no second key and no second PII authority (P0.5).
struct LocalRuntimeParts {
    facade: Arc<hacienda_core::HaciendaFacade>,
    issuer: Arc<TrustedEditorRevisionIssuer>,
    backend: Backend,
    store: Arc<LanceDbStore>,
    keys: LocalPseudonymKeySet,
}

#[derive(Clone)]
struct LocalFullRuntime {
    root: PathBuf,
    parts: Arc<tokio::sync::OnceCell<Arc<LocalRuntimeParts>>>,
}

impl LocalFullRuntime {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            parts: Arc::new(tokio::sync::OnceCell::const_new()),
        }
    }

    async fn parts(&self) -> Result<Arc<LocalRuntimeParts>, String> {
        let root = self.root.clone();
        let parts = self
            .parts
            .get_or_try_init(|| async {
                let runtime_root = root.clone();
                let (facade, issuer, keys) = tokio::task::spawn_blocking(move || {
                    let keys = OsCredentialKeyStore(Some(runtime_root.clone()))
                        .load_or_create()
                        .map_err(|error| match error {
                            VaultError::ExistingDataWithoutKey | VaultError::IncompleteKeySet => "LocalFull key state is incomplete; restore a verified backup matching the last rotation".to_owned(),
                            _ => "LocalFull pseudonym vault is unavailable".to_owned(),
                        })?;
                    let (facade, issuer) = configured_document_runtime(&keys, &runtime_root)?;
                    Ok::<_, String>((facade, issuer, keys))
                })
                .await
                .map_err(|_| "LocalFull document runtime initialization failed".to_owned())??;
                let vault_root = root.clone();
                let vault_id = tokio::task::spawn_blocking(move || {
                    crate::sqlite_vault::SqliteVault::open_existing(
                        &vault_root.join("vault.sqlite"),
                        None,
                        VaultLimits::default(),
                    )
                    .map(|vault| vault.identity().vault_id.clone())
                    .map_err(|_| "LocalFull vault identity is unavailable".to_owned())
                })
                .await
                .map_err(|_| "LocalFull vault identity lookup failed".to_owned())??;
                let profile = local_full_profile(&root.join("lancedb"), &vault_id);
                let (backend, store) = Backend::connect_configured_lancedb(profile)
                    .await
                    .map_err(|_| "LocalFull LanceDB is unavailable".to_owned())?;
                Ok::<Arc<LocalRuntimeParts>, String>(Arc::new(LocalRuntimeParts {
                    facade: Arc::new(facade),
                    issuer: Arc::new(issuer),
                    backend,
                    store: Arc::new(store),
                    keys,
                }))
            })
            .await?;
        Ok(Arc::clone(parts))
    }
}

struct StoredLocalDocument {
    backend_document: BackendDocument,
    binding: OriginalBinding,
    review_required: bool,
}

struct LocalFullDocumentService {
    backend: Backend,
    store: Arc<LanceDbStore>,
    embedding_config: xberg::EmbeddingConfig,
    embedder: Option<XbergTokenEmbedder>,
    embedding_ready: bool,
    audit: Arc<dyn AuditStore>,
    facade: Arc<hacienda_core::HaciendaFacade>,
    keys: LocalPseudonymKeySet,
    issuer: Arc<TrustedEditorRevisionIssuer>,
    vault: Option<Arc<tokio::sync::Mutex<VaultIntegration>>>,
    documents: HashMap<String, StoredLocalDocument>,
}

impl LocalFullDocumentService {
    async fn mark_vault_indexed(
        vault: Arc<tokio::sync::Mutex<VaultIntegration>>,
        version_ref: String,
    ) -> Result<(), String> {
        let mut guard = vault.lock_owned().await;
        tokio::task::spawn_blocking(move || guard.mark_indexed(&version_ref))
            .await
            .map_err(|_| "Local vault indexing worker failed".to_owned())?
            .map_err(|error| format!("Local vault could not acknowledge the RAG index: {error}"))
    }

    async fn new(
        root: &Path,
        audit: Arc<dyn AuditStore>,
        parts: Arc<LocalRuntimeParts>,
        vault: Option<Arc<tokio::sync::Mutex<VaultIntegration>>>,
    ) -> Result<Self, String> {
        let facade = Arc::clone(&parts.facade);
        let keys = parts.keys.clone();
        let issuer = Arc::clone(&parts.issuer);
        let backend = parts.backend.clone();
        let store = Arc::clone(&parts.store);
        let embedding_cache = root.join("models/xberg-embeddings");
        let embedding_cache_available = tokio::fs::create_dir_all(&embedding_cache).await.is_ok();
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        let acceleration = Some(xberg::AccelerationConfig {
            provider: xberg::ExecutionProviderType::Cpu,
            ..Default::default()
        });
        #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
        let acceleration = None;
        let embedding_config = xberg::EmbeddingConfig {
            model: xberg::EmbeddingModelType::Preset {
                name: LOCAL_EMBEDDING_PRESET.to_owned(),
            },
            cache_dir: Some(embedding_cache),
            acceleration,
            ..Default::default()
        };
        let embedder = embedding_cache_available
            .then(|| {
                XbergTokenEmbedder::from_config(embedding_config.clone(), LOCAL_EMBEDDING_VERSION)
            })
            .and_then(Result::ok);
        let mut documents = HashMap::new();
        if let Some(vault) = &vault {
            let guard = Arc::clone(vault).lock_owned().await;
            let restore_backend = backend.clone();
            let restored = tokio::task::spawn_blocking(move || {
                guard
                    .verify_audit_chain()
                    .map_err(|error| format!("Vault audit verification failed: {error}"))?;
                let active_documents = guard
                    .active_documents()
                    .map_err(|error| format!("Vault catalogue restore failed: {error}"))?;
                active_documents
                    .into_iter()
                    .map(|(document_ref, version_ref)| {
                        let record = guard
                            .version_record(&version_ref)
                            .map_err(|error| format!("Vault version restore failed: {error}"))?
                            .ok_or_else(|| "Active vault version is missing".to_owned())?;
                        if record.save_state != "saved" {
                            return Err("Active vault version is not in a saved state".to_owned());
                        }
                        let snapshot = guard
                            .read_projection(&version_ref)
                            .map_err(|error| format!("Vault projection restore failed: {error}"))?;
                        let backend_document = restore_backend
                            .restore_document(&snapshot)
                            .map_err(|error| format!("Vault projection is invalid: {error}"))?;
                        if backend_document.editor().document_ref != document_ref
                            || backend_document.editor().version_ref != version_ref
                        {
                            return Err(
                                "Vault projection references do not match its catalogue".to_owned()
                            );
                        }
                        Ok((
                            document_ref,
                            version_ref,
                            record.approval_state != "approved",
                            backend_document,
                        ))
                    })
                    .collect::<Result<Vec<_>, String>>()
            })
            .await
            .map_err(|_| "Local vault restoration worker failed".to_owned())??;
            for (document_ref, version_ref, review_required, backend_document) in restored {
                documents.insert(
                    document_ref.clone(),
                    StoredLocalDocument {
                        backend_document,
                        binding: OriginalBinding {
                            document_ref,
                            version_ref,
                            original_ref: opaque_reference("orig"),
                            viewer_ref: opaque_reference("viewer"),
                            capability_ref: opaque_reference("cap"),
                        },
                        review_required,
                    },
                );
            }
        }
        Ok(Self {
            backend,
            store,
            embedding_config,
            embedder,
            embedding_ready: false,
            audit,
            facade,
            keys,
            issuer,
            vault,
            documents,
        })
    }

    async fn ingest_path(
        &mut self,
        path: PathBuf,
    ) -> Result<(DocumentProjectionResponse, OriginalBinding), String> {
        if !path.file_name().is_some_and(is_supported_document) {
            return Err("Selected document format is outside the local v1 allowlist".to_owned());
        }
        let filename = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "Selected document filename is invalid".to_owned())?
            .to_owned();
        let expected_mime = xberg::detect_mime_type(filename.clone(), false)
            .map_err(|_| "Selected document format is unsupported by this build".to_owned())?;
        let bytes = read_selected_document(&path).await?;
        self.ingest_bytes(filename, expected_mime, bytes).await
    }

    async fn ingest_open_file(
        &mut self,
        filename: String,
        file: std::fs::File,
    ) -> Result<(DocumentProjectionResponse, OriginalBinding), String> {
        if !is_supported_document(std::ffi::OsStr::new(&filename)) {
            return Err("Selected document format is outside the local v1 allowlist".to_owned());
        }
        let expected_mime = xberg::detect_mime_type(filename.clone(), false)
            .map_err(|_| "Selected document format is unsupported by this build".to_owned())?;
        let bytes = read_selected_file(file).await?;
        self.ingest_bytes(filename, expected_mime, bytes).await
    }

    async fn ingest_bytes(
        &mut self,
        filename: String,
        expected_mime: String,
        bytes: Vec<u8>,
    ) -> Result<(DocumentProjectionResponse, OriginalBinding), String> {
        let detected_mime = xberg::detect_mime_type_from_bytes(&bytes)
            .map_err(|_| "Selected document format could not be identified".to_owned())?;
        if detected_mime != expected_mime && !is_generic_text_mime(&detected_mime, &expected_mime) {
            return Err("File extension does not match the document content".to_owned());
        }
        let result = self
            .facade
            .process(xberg::ExtractInput::from_bytes(
                bytes.clone(), // clone for vault storage
                expected_mime.clone(),
                Some(filename.clone()),
            ))
            .await
            .map_err(|_| "LocalFull extraction or redaction failed closed".to_owned())?;
        ensure_complete_local_extraction(&result.extraction)?;
        let review_required = result.review_submitted > 0;
        let redacted = RedactedXbergDocument::from_hacienda_result(&result, 0)
            .map_err(|_| "LocalFull extraction did not produce a redacted document".to_owned())?;
        let document_ref = opaque_reference("doc");
        let version_ref = opaque_reference("ver");
        let document = self
            .backend
            .project(
                &redacted,
                "local",
                document_ref.clone(),
                version_ref.clone(),
            )
            .map_err(|_| "Token-only document projection failed".to_owned())?;

        // Store the complete token-only backend projection so restart can rebuild this view.
        let projection_json = serde_json::to_string(&document)
            .map_err(|_| "Failed to serialize token-only document projection".to_owned())?;

        // Commit to vault if available
        if let Some(vault) = &self.vault {
            let guard = Arc::clone(vault).lock_owned().await;
            let ingest_bytes = bytes.clone();
            let ingest_projection = projection_json.clone();
            let ingest_document_ref = document_ref.clone();
            let ingest_version_ref = version_ref.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let mut guard = guard;
                guard.ingest_document(crate::vault_integration::VaultIngest {
                    document_bytes: &ingest_bytes,
                    projection: &ingest_projection,
                    document_ref: &ingest_document_ref,
                    version_ref: &ingest_version_ref,
                    parent_version: None,
                    expected_active_version: None,
                    review_required,
                    index_collection: LOCAL_EMBEDDING_COLLECTION,
                })
            })
            .await
            .map_err(|_| "Local vault ingest worker failed".to_owned())?
            .map_err(|error| format!("Vault ingest failed: {error}"))?;

            // Verify the commit
            assert_eq!(outcome.document_ref, document_ref);
            assert_eq!(outcome.version_ref, version_ref);
        }

        if self.embedding_ready && !review_required {
            let indexed = self
                .backend
                .persist_to_with_embedder(
                    self.store.as_ref(),
                    LOCAL_EMBEDDING_COLLECTION,
                    &document,
                    self.embedder.as_ref().expect("ready model has an embedder"),
                )
                .await
                .is_ok();
            if indexed {
                if let Some(vault) = &self.vault {
                    if Self::mark_vault_indexed(Arc::clone(vault), version_ref.clone())
                        .await
                        .is_err()
                    {
                        self.embedding_ready = false;
                    }
                }
            } else {
                self.embedding_ready = false;
            }
        }
        let binding = OriginalBinding {
            document_ref: document_ref.clone(),
            version_ref: version_ref.clone(),
            original_ref: opaque_reference("orig"),
            viewer_ref: opaque_reference("viewer"),
            capability_ref: opaque_reference("cap"),
        };
        let projection = document_projection(
            document.editor(),
            &binding,
            review_required,
            self.embedding_ready,
        )?;
        self.documents.insert(
            document_ref,
            StoredLocalDocument {
                backend_document: document,
                binding: binding.clone(),
                review_required,
            },
        );
        Ok((projection, binding))
    }

    fn list_documents(&self) -> Vec<LocalDocumentSummary> {
        let mut documents = self
            .documents
            .iter()
            .map(|(document_ref, stored)| LocalDocumentSummary {
                document_ref: document_ref.clone(),
                version_ref: stored.backend_document.editor().version_ref.clone(),
                title_token_only: stored
                    .backend_document
                    .rag_document()
                    .title
                    .clone()
                    .unwrap_or_else(|| "Document sans titre".to_owned()),
            })
            .collect::<Vec<_>>();
        documents.sort_by(|left, right| left.document_ref.cmp(&right.document_ref));
        documents
    }

    fn load(
        &mut self,
        request: &LoadDocumentRequest,
    ) -> Result<(DocumentProjectionResponse, OriginalBinding), String> {
        let stored = self
            .documents
            .get_mut(&request.document_ref)
            .ok_or_else(|| "Document is not present in the local vault".to_owned())?;
        if stored.backend_document.editor().version_ref != request.version_ref {
            return Err("Document version is not available".to_owned());
        }
        let binding = OriginalBinding {
            document_ref: request.document_ref.clone(),
            version_ref: request.version_ref.clone(),
            original_ref: opaque_reference("orig"),
            viewer_ref: opaque_reference("viewer"),
            capability_ref: opaque_reference("cap"),
        };
        let projection = document_projection(
            stored.backend_document.editor(),
            &binding,
            stored.review_required,
            self.embedding_ready,
        )?;
        stored.binding = binding.clone();
        Ok((projection, binding))
    }

    fn binding_for(&self, document_ref: &str) -> Result<OriginalBinding, String> {
        let stored = self
            .documents
            .get(document_ref)
            .ok_or_else(|| "Document is not loaded in this LocalFull session".to_owned())?;
        Ok(stored.binding.clone())
    }

    async fn save(&mut self, request: SaveDocumentRequest) -> Result<SaveDocumentResponse, String> {
        let approve = request.approve;
        let base = self
            .documents
            .get(&request.document_ref)
            .ok_or_else(|| "Document is not loaded in this LocalFull session".to_owned())?;
        if base.backend_document.editor().version_ref != request.version_ref {
            return Err("Document version is stale".to_owned());
        }
        if approve && !base.review_required {
            return Err("Document does not require approval".to_owned());
        }
        if base.review_required && !approve {
            return Err("Document requires review before a new version can be saved".to_owned());
        }
        let review_required = base.review_required && !approve;
        let base_document = base.backend_document.clone();
        let revision = self
            .issuer
            .issue(&base_document, &request.editor)
            .await
            .map_err(|_| "Editor save failed closed at the PII pipeline".to_owned())?;
        let version_ref = self
            .backend
            .editor_revision_version_id(&base_document, &revision)
            .map_err(|_| "Editor version reference could not be created".to_owned())?;
        let next_document = self
            .backend
            .document_for_editor_revision(&base_document, &revision, &version_ref)
            .map_err(|_| "Saved version projection failed".to_owned())?;

        let projection_json = serde_json::to_string(&next_document)
            .map_err(|_| "Failed to serialize token-only document projection".to_owned())?;

        // SQLite commits the version before the derived LanceDB index is changed.
        if let Some(vault) = &self.vault {
            let guard = Arc::clone(vault).lock_owned().await;
            let revision_document_ref = request.document_ref.clone();
            let revision_version_ref = version_ref.clone();
            let revision_parent_version = request.version_ref.clone();
            let revision_projection = projection_json.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let mut guard = guard;
                guard.commit_revision(crate::vault_integration::VaultRevision {
                    document_ref: &revision_document_ref,
                    version_ref: &revision_version_ref,
                    parent_version: &revision_parent_version,
                    expected_active_version: &revision_parent_version,
                    projection: &revision_projection,
                    review_required,
                    index_collection: LOCAL_EMBEDDING_COLLECTION,
                })
            })
            .await
            .map_err(|_| "Local vault revision worker failed".to_owned())?
            .map_err(|error| format!("Vault revision commit failed: {error}"))?;

            if outcome.document_ref != request.document_ref
                || outcome.version_ref != version_ref
                || outcome.previous_active_version.as_deref() != Some(request.version_ref.as_str())
                || outcome.active_version != version_ref
            {
                return Err("Vault committed an unexpected document revision".to_owned());
            }

            let indexed = if let Some(embedder) = &self.embedder {
                self.backend
                    .append_editor_revision_with_embedder(
                        self.audit.as_ref(),
                        self.store.as_ref(),
                        LOCAL_EMBEDDING_COLLECTION,
                        &base_document,
                        &revision,
                        embedder,
                    )
                    .await
                    .is_ok()
            } else {
                false
            };
            if indexed {
                if Self::mark_vault_indexed(Arc::clone(vault), version_ref.clone())
                    .await
                    .is_err()
                {
                    self.embedding_ready = false;
                }
            } else {
                self.embedding_ready = false;
            }
        } else {
            self.backend
                .append_editor_revision_with_embedder(
                    self.audit.as_ref(),
                    self.store.as_ref(),
                    LOCAL_EMBEDDING_COLLECTION,
                    &base_document,
                    &revision,
                    self.embedder
                        .as_ref()
                        .ok_or_else(|| "Local retrieval model is unavailable".to_owned())?,
                )
                .await
                .map_err(|_| "Editor version could not be appended".to_owned())?;
        }

        if let Some(stored) = self.documents.get_mut(&request.document_ref) {
            stored.backend_document = next_document;
            stored.review_required = review_required;
            stored.binding.version_ref = version_ref.clone();
            stored.binding.original_ref = opaque_reference("orig");
            stored.binding.viewer_ref = opaque_reference("viewer");
            stored.binding.capability_ref = opaque_reference("cap");
        }
        Ok(SaveDocumentResponse {
            document_id: request.document_ref,
            version_id: version_ref,
            parent_version_id: request.version_ref,
            idempotent: false,
        })
    }

    async fn install_embedding_model(&mut self) -> Result<(), String> {
        if self.embedding_ready {
            return Ok(());
        }
        self.embedding_ready = false;
        let embedder = self
            .embedder
            .as_ref()
            .ok_or_else(|| "LocalFull embedding model configuration is unavailable".to_owned())?;
        let model = self.embedding_config.model.clone();
        let cache_dir = self.embedding_config.cache_dir.clone();
        tokio::task::spawn_blocking(move || xberg::embeddings::warm_model(&model, cache_dir))
            .await
            .map_err(|_| "LocalFull embedding model initialization failed".to_owned())?
            .map_err(|_| "LocalFull multilingual embedding model could not be loaded".to_owned())?;
        let documents: Vec<_> = self
            .documents
            .values()
            .filter(|stored| !stored.review_required)
            .map(|stored| stored.backend_document.clone())
            .collect();
        for document in documents {
            self.backend
                .persist_to_with_embedder(
                    self.store.as_ref(),
                    LOCAL_EMBEDDING_COLLECTION,
                    &document,
                    embedder,
                )
                .await
                .map_err(|_| "Token-only document backfill into local RAG failed".to_owned())?;
            if let Some(vault) = &self.vault {
                Self::mark_vault_indexed(Arc::clone(vault), document.editor().version_ref.clone())
                    .await?;
            }
        }
        self.embedding_ready = true;
        Ok(())
    }

    async fn redact_local_text(&self, text: &str) -> Result<String, String> {
        if text.trim().is_empty() || text.chars().count() > 16_000 {
            return Err("Local search text is empty or exceeds the supported length".to_owned());
        }
        let result = self
            .facade
            .process(xberg::ExtractInput::from_bytes(
                text.as_bytes().to_vec(),
                "text/plain",
                None,
            ))
            .await
            .map_err(|_| "Local search redaction failed closed".to_owned())?;
        if !result.metadata.pii_enabled || result.pii.len() != 1 {
            return Err("Complete local redaction is unavailable for search".to_owned());
        }
        result
            .pii
            .first()
            .map(|pipeline| pipeline.redacted_text.clone())
            .filter(|redacted| !redacted.trim().is_empty())
            .ok_or_else(|| "Local search redaction returned no safe text".to_owned())
    }

    async fn search(&self, request: LocalSearchRequest) -> Result<LocalSearchResponse, String> {
        if !self.embedding_ready {
            return Err("Activate the local multilingual retrieval model first".to_owned());
        }
        let tokenized_query = self.redact_local_text(&request.query).await?;
        let search_queries = local_search_aliases(&self.keys, &request.query, &tokenized_query)?;
        let query_vector = self
            .embedder
            .as_ref()
            .ok_or_else(|| "Local retrieval model is unavailable".to_owned())?
            .embed(&[TokenOnlyText::from_token_only(tokenized_query.clone())])
            .await
            .map_err(|_| "Local search embedding failed closed".to_owned())?
            .into_iter()
            .next()
            .ok_or_else(|| "Local search model returned no vector".to_owned())?;
        let collection = self
            .backend
            .collection_name(LOCAL_EMBEDDING_COLLECTION)
            .map_err(|_| "Local search collection is unavailable".to_owned())?;
        let mut chunks = Vec::new();
        for query_text in search_queries {
            let output = self
                .store
                .retrieve(
                    &collection,
                    &RetrieveQuery {
                        mode: RetrieveMode::Hybrid,
                        query_text: Some(query_text),
                        query_vector: Some(query_vector.clone()),
                        top_k: 8,
                        filter: None,
                        candidate_multiplier: Some(4),
                        group_by_document: true,
                        include_content: true,
                        include_document: true,
                        ..RetrieveQuery::vector(8)
                    },
                )
                .await
                .map_err(|_| "Local hybrid search failed closed".to_owned())?;
            chunks.extend(output.chunks);
        }
        let active_chunk_ids: HashSet<_> = self
            .documents
            .values()
            .flat_map(|stored| stored.backend_document.chunks())
            .filter_map(|chunk| chunk.external_id.as_deref())
            .collect();
        let mut seen = HashSet::new();
        let mut results = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            if !chunk.external_id.as_deref().is_some_and(|external_id| {
                active_chunk_ids.contains(external_id) && seen.insert(external_id.to_owned())
            }) {
                continue;
            }
            let Some(content) = chunk.content else {
                continue;
            };
            // Re-redact data read from LanceDB before it crosses IPC. This guards the
            // renderer and provider path against stale, malformed, or externally altered rows.
            let content_token_only = self.redact_local_text(&content).await?;
            let title = chunk
                .document
                .as_ref()
                .and_then(|document| document.title.as_deref())
                .filter(|title| !title.trim().is_empty())
                .unwrap_or("Document sans titre");
            let title_token_only = self.redact_local_text(title).await?;
            if !chunk.score.is_finite() {
                return Err("Local search returned an invalid score".to_owned());
            }
            results.push(LocalSearchResult {
                title_token_only,
                content_token_only,
                ordinal: chunk.ordinal,
                score: chunk.score,
            });
        }
        Ok(LocalSearchResponse { results })
    }
}

fn ensure_complete_local_extraction(extraction: &xberg::ExtractionResult) -> Result<(), String> {
    if extraction.results.len() == 1
        && extraction.errors.is_empty()
        && extraction.results.iter().all(|document| {
            document
                .ocr_page_failures
                .as_ref()
                .is_none_or(|failures| failures.iter().all(|failure| failure.recovered))
        })
    {
        Ok(())
    } else {
        Err("LocalFull extraction failed closed".to_owned())
    }
}

#[cfg(test)]
mod local_extraction_validation_tests {
    use super::*;

    #[test]
    fn bundled_tessdata_requires_both_configured_languages() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("eng.traineddata"), b"eng").unwrap();
        assert!(validate_bundled_tessdata_dir(dir.path()).is_err());

        std::fs::write(dir.path().join("fra.traineddata"), b"fra").unwrap();
        assert!(validate_bundled_tessdata_dir(dir.path()).is_ok());
    }

    #[test]
    fn bundled_fra_eng_tessdata_ocr_works_without_runtime_download() {
        use std::process::Command;

        const OFFLINE_OCR_CHILD: &str = "HACIENDA_OFFLINE_OCR_TEST_CHILD";
        let tessdata_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/tessdata");
        validate_bundled_tessdata_dir(&tessdata_dir).unwrap();
        let xberg_cache = tempfile::tempdir().expect("isolated Xberg cache");
        let output = Command::new(env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "local_extraction_validation_tests::bundled_fra_eng_tessdata_ocr_child",
                "--nocapture",
            ])
            .env(OFFLINE_OCR_CHILD, "1")
            .env("TESSDATA_PREFIX", &tessdata_dir)
            .env("XBERG_CACHE_DIR", xberg_cache.path())
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("http_proxy", "http://127.0.0.1:9")
            .env("https_proxy", "http://127.0.0.1:9")
            .env("all_proxy", "http://127.0.0.1:9")
            .env("NO_PROXY", "localhost,127.0.0.1,::1")
            .output()
            .expect("run offline OCR child");
        assert!(
            output.status.success(),
            "offline OCR child failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !xberg_cache.path().join("tessdata").exists(),
            "OCR unexpectedly materialized language packs in the Xberg cache"
        );
    }

    #[tokio::test]
    async fn bundled_fra_eng_tessdata_ocr_child() {
        if env::var_os("HACIENDA_OFFLINE_OCR_TEST_CHILD").is_none() {
            return;
        }
        let tessdata_dir = env::var_os("TESSDATA_PREFIX")
            .map(PathBuf::from)
            .expect("parent test must set TESSDATA_PREFIX");
        validate_bundled_tessdata_dir(&tessdata_dir).unwrap();

        let config = xberg::ExtractionConfig {
            force_ocr: true,
            use_cache: false,
            ocr: Some(xberg::OcrConfig {
                backend: "tesseract".to_owned(),
                language: vec!["fra".to_owned(), "eng".to_owned()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let extracted = xberg::extract(
            xberg::ExtractInput::from_bytes(
                include_bytes!("../tests/fixtures/ocr-fra-eng.png").to_vec(),
                "image/png",
                None,
            ),
            &config,
        )
        .await
        .expect("bundled language packs should initialize Tesseract offline");

        assert!(extracted.errors.is_empty(), "{:?}", extracted.errors);
        assert_eq!(extracted.results.len(), 1);
        let text = extracted.results[0].content.to_lowercase();
        assert!(text.contains("bonjour"), "OCR output: {text}");
        assert!(text.contains("hacienda"), "OCR output: {text}");
    }

    #[test]
    fn rejects_missing_multiple_or_partial_extraction_results() {
        assert!(ensure_complete_local_extraction(&xberg::ExtractionResult::default()).is_err());

        let multiple = xberg::ExtractionResult {
            results: vec![Default::default(), Default::default()],
            ..Default::default()
        };
        assert!(ensure_complete_local_extraction(&multiple).is_err());

        let mut partial = xberg::ExtractionResult::default();
        partial.results.push(Default::default());
        partial.errors.push(xberg::ExtractionErrorItem {
            index: 0,
            code: 1,
            error_type: "synthetic_failure".to_owned(),
            source: "synthetic".to_owned(),
            message: "synthetic failure".to_owned(),
        });
        assert!(ensure_complete_local_extraction(&partial).is_err());

        let mut complete = xberg::ExtractionResult::default();
        complete.results.push(Default::default());
        assert!(ensure_complete_local_extraction(&complete).is_ok());
    }
}

async fn read_selected_document(path: &Path) -> Result<Vec<u8>, String> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| "Selected document could not be read".to_owned())?;
    read_selected_tokio_file(file).await
}

async fn read_selected_file(file: std::fs::File) -> Result<Vec<u8>, String> {
    read_selected_tokio_file(tokio::fs::File::from_std(file)).await
}

async fn read_selected_tokio_file(file: tokio::fs::File) -> Result<Vec<u8>, String> {
    let limit = xberg::SecurityLimits::default().max_archive_size;
    let metadata = file
        .metadata()
        .await
        .map_err(|_| "Selected document could not be read".to_owned())?;
    if metadata.len() > limit as u64 {
        return Err("Selected document exceeds the size limit".to_owned());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "Selected document could not be read".to_owned())?;
    if bytes.len() > limit {
        return Err("Selected document exceeds the size limit".to_owned());
    }
    Ok(bytes)
}

fn opaque_reference(prefix: &str) -> String {
    let digest = blake3::hash(format!("{prefix}:{}", uuid::Uuid::new_v4()).as_bytes()).to_hex();
    format!("{prefix}_{}", &digest[..24])
}

fn is_generic_text_mime(detected: &str, expected: &str) -> bool {
    detected == "text/plain"
        && matches!(
            expected,
            "text/plain" | "text/markdown" | "text/csv" | "application/json"
        )
}

fn document_projection(
    editor: &EditorEnvelope,
    binding: &OriginalBinding,
    review_required: bool,
    rag_ready: bool,
) -> Result<DocumentProjectionResponse, String> {
    Ok(DocumentProjectionResponse {
        schema_version: editor.schema.clone(),
        document_id: editor.document_ref.clone(),
        version_id: editor.version_ref.clone(),
        source: DocumentSourceResponse {
            mime_type: editor.metadata.legal.mime_type.clone(),
            original_ref: binding.original_ref.clone(),
            viewer_ref: binding.viewer_ref.clone(),
            capability_ref: binding.capability_ref.clone(),
        },
        metadata_token_only: serde_json::to_value(&editor.metadata)
            .map_err(|_| "Metadata projection is invalid".to_owned())?,
        editor: editor.editor.clone(),
        search_projection: serde_json::to_value(&editor.search)
            .map_err(|_| "Search projection is invalid".to_owned())?,
        provenance: serde_json::to_value(&editor.provenance)
            .map_err(|_| "Provenance projection is invalid".to_owned())?,
        review_required,
        rag_ready,
    })
}

struct LocalFullDocumentState {
    root: PathBuf,
    audit: Option<Arc<dyn AuditStore>>,
    runtime: LocalFullRuntime,
    vault: Option<Arc<tokio::sync::Mutex<VaultIntegration>>>,
    service: tokio::sync::Mutex<Option<LocalFullDocumentService>>,
    token_workspace: token_workspace::TokenWorkspaceState,
}

impl LocalFullDocumentState {
    fn new(
        root: PathBuf,
        audit: Option<Arc<dyn AuditStore>>,
        vault: Option<Arc<tokio::sync::Mutex<VaultIntegration>>>,
    ) -> Self {
        Self {
            runtime: LocalFullRuntime::new(root.clone()),
            root,
            audit,
            vault,
            service: tokio::sync::Mutex::const_new(None),
            token_workspace: token_workspace::TokenWorkspaceState::default(),
        }
    }

    async fn service(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<LocalFullDocumentService>>, String> {
        let mut service = self.service.lock().await;
        if service.is_none() {
            let audit = self
                .audit
                .as_ref()
                .map(Arc::clone)
                .ok_or_else(|| "LocalFull audit store is unavailable".to_owned())?;
            let parts = self.runtime.parts().await?;
            *service = Some(
                LocalFullDocumentService::new(&self.root, audit, parts, self.vault.clone()).await?,
            );
        }
        Ok(service)
    }
}

/// Native destination for an authorized email reveal: the plaintext is used
/// only here to open the original RFC822 in the system viewer. It is never
/// serialized back to the renderer, never logged and dropped immediately.
struct NativeEmailMessageViewer;

impl NativeMessageViewer for NativeEmailMessageViewer {
    fn open_message(
        &self,
        path: &Path,
        revealed: &[(String, Zeroizing<String>)],
    ) -> NativeViewerOutcome {
        // `revealed` lives only in native memory; it is never serialized to the
        // renderer or logged, and the Zeroizing values wipe on drop.
        let _ = revealed;
        // A failed launch means the original was not opened, so the one-shot
        // capability may be released. A successful launch keeps it consumed.
        match DesktopOpener::open(&SystemDesktopOpener, path) {
            Ok(()) => NativeViewerOutcome::Opened,
            Err(_) => NativeViewerOutcome::FailedBeforeOpen(NativeEmailError::Unavailable),
        }
    }
}

/// Tauri-owned state for the LocalFull email session service. It shares the
/// document facade / OS keychain resolver / RAG store through `LocalFullRuntime`.
struct LocalFullEmailState {
    audit: Option<Arc<dyn AuditStore>>,
    runtime: LocalFullRuntime,
    service: tokio::sync::Mutex<Option<EmailSessionService>>,
}

impl LocalFullEmailState {
    fn new(root: PathBuf, audit: Option<Arc<dyn AuditStore>>) -> Self {
        Self {
            audit,
            runtime: LocalFullRuntime::new(root),
            service: tokio::sync::Mutex::const_new(None),
        }
    }

    async fn service(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<EmailSessionService>>, String> {
        let mut service = self.service.lock().await;
        if service.is_none() {
            let audit = self
                .audit
                .as_ref()
                .map(Arc::clone)
                .ok_or_else(|| "LocalFull audit store is unavailable".to_owned())?;
            let parts = self.runtime.parts().await?;
            // The EXACT facade used by document PII and the viewer. No new key,
            // no new facade and no duplicate PII authority for email.
            let pii = PiiEngine::from_facade(Arc::clone(&parts.facade));
            // Coerce the shared concrete store to the trait object the email
            // service consumes; it is the SAME store instance documents use.
            let rag_store: Arc<dyn RagStore> = parts.store.clone();
            let email =
                EmailSessionService::new(pii, rag_store, audit, Arc::new(NativeEmailMessageViewer));
            // Accounts are provisioned by the host (env/config), never by the
            // renderer: no path, OAuth token or password crosses IPC.
            if let Ok(root) = env::var("HACIENDA_LOCAL_EMAIL_MAILDIR") {
                let path = PathBuf::from(root);
                if path.is_dir() {
                    email
                        .register_account(RegisterAccountRequest {
                            tenant: env::var("HACIENDA_LOCAL_EMAIL_TENANT")
                                .unwrap_or_else(|_| "local_full".to_owned()),
                            principal: env::var("HACIENDA_LOCAL_EMAIL_PRINCIPAL")
                                .unwrap_or_else(|_| "local".to_owned()),
                            maildir_root: path,
                            label: env::var("HACIENDA_LOCAL_EMAIL_LABEL")
                                .unwrap_or_else(|_| "local mailbox".to_owned()),
                        })
                        .await
                        .map_err(|_| "LocalFull email account provisioning failed".to_owned())?;
                }
            }
            *service = Some(email);
        }
        Ok(service)
    }
}

/// Tauri-owned state for the TeamOnPremise HTTP client. The gateway endpoint and
/// bearer credential are resolved from the host installation config at startup;
/// no command argument can change, replace, or disclose either one.
struct TeamEmailState {
    client: Option<TeamEmailClient>,
}

impl TeamEmailState {
    fn new(client: Option<TeamEmailClient>) -> Self {
        Self { client }
    }

    fn client(&self) -> Result<&TeamEmailClient, TeamEmailError> {
        self.client.as_ref().ok_or(TeamEmailError::Unavailable)
    }
}

/// Build the TeamOnPremise client from host-owned configuration only. LocalFull
/// installations never get one, so a renderer cannot turn a local session into a
/// gateway session by calling a team command.
fn team_email_client_from_environment() -> Option<TeamEmailClient> {
    let installation = installation_config_from_environment().ok()?;
    if !matches!(installation, InstallationConfig::TeamOnPremise(_)) {
        return None;
    }
    let gateway = provider_gateway_for_installation(&installation).ok()?;
    let credential = gateway_credential(&gateway.authentication).ok()?;
    TeamEmailClient::new(gateway.endpoint, credential).ok()
}

fn require_viewer_window(window: &WebviewWindow) -> Result<(), String> {
    let label = window.label();
    if label.starts_with("local-viewer-") || label.starts_with("email-viewer-") {
        Ok(())
    } else {
        Err("Native viewer access is required".to_owned())
    }
}

const MAIN_WINDOW_LABEL: &str = "main";
fn require_main_window(window: &WebviewWindow) -> Result<(), String> {
    if window.label() == MAIN_WINDOW_LABEL {
        Ok(())
    } else {
        Err("Main window access is required".to_owned())
    }
}
const LOCAL_VIEWER_PREFIX: &str = "local-viewer-";
const VIEWER_SESSION_TTL: Duration = Duration::from_secs(60);
/// Rust-only one-shot authority minted after the caller window, session, and token
/// membership have been checked. It is never serialized or accepted from a renderer.
pub struct ViewerCapability {
    viewer_label: String,
    token: String,
    expires_at: Instant,
    consumed: bool,
}

impl ViewerCapability {
    fn issue(viewer_label: &str, token: &str, expires_at: Instant) -> Self {
        Self {
            viewer_label: viewer_label.to_owned(),
            token: token.to_owned(),
            expires_at,
            consumed: false,
        }
    }

    fn consume(&mut self, viewer_label: &str, token: &str) -> Result<(), RedactionError> {
        if self.consumed
            || Instant::now() >= self.expires_at
            || self.viewer_label != viewer_label
            || self.token != token
        {
            return Err(RedactionError::Rejected);
        }
        self.consumed = true;
        Ok(())
    }
}

/// LocalFull uses Hacienda's authenticated pseudonym tokens. The OS credential store
/// supplies the stable key; failure to open it disables this adapter.
struct HaciendaLocalRedactor {
    pipeline: PiiPipeline,
    pseudonymiser: Arc<Pseudonymiser>,
    pii_detection_complete: bool,
}

impl HaciendaLocalRedactor {
    fn new() -> Result<Self, RedactionError> {
        Self::from_key_store_at(Arc::new(OsCredentialKeyStore(None)), None)
    }

    fn new_with_app_data_dir(app_data_dir: &Path) -> Result<Self, RedactionError> {
        Self::from_key_store_at(
            Arc::new(OsCredentialKeyStore(Some(app_data_dir.to_owned()))),
            Some(app_data_dir),
        )
    }

    /// Test-only compatibility seam for viewer/token tests that do not exercise
    /// provider egress. Production construction goes through `new` and requires
    /// a validated, loaded local model before it can authorize egress.
    #[cfg(test)]
    fn from_key_store(store: Arc<dyn LocalPseudonymKeyStore>) -> Result<Self, RedactionError> {
        Self::from_key_store_without_model(store)
    }

    #[cfg(test)]
    fn from_key_store_without_model(
        store: Arc<dyn LocalPseudonymKeyStore>,
    ) -> Result<Self, RedactionError> {
        let keys = store
            .load_or_create()
            .map_err(|_| RedactionError::Rejected)?;
        let retired = keys.retired_ids().map_err(|_| RedactionError::Rejected)?;
        let resolver = LocalKeyResolver(keys);
        let pseudonymiser = Arc::new(
            Pseudonymiser::new(&resolver, &TenantId::default_tenant(), &retired)
                .map_err(|_| RedactionError::Rejected)?,
        );
        let mut config = PipelineConfig::default();
        config.redaction.mode = RedactionMode::Pseudonymize;
        // This Tauri package does not build the `ner-candle` backend or provision
        // verified GLiNER weights, so regex-only detection can never authorize egress.
        let pii_detection_complete = false;
        let pipeline = PiiPipeline::with_pseudonymiser(config, Some(pseudonymiser.clone()))
            .map_err(|_| RedactionError::Rejected)?;
        Ok(Self {
            pipeline,
            pseudonymiser,
            pii_detection_complete,
        })
    }

    fn from_key_store_at(
        store: Arc<dyn LocalPseudonymKeyStore>,
        app_data_dir: Option<&Path>,
    ) -> Result<Self, RedactionError> {
        let model_dir =
            resolve_ner_model_dir(app_data_dir).map_err(|_| RedactionError::Rejected)?;
        Self::from_key_store_with_runtime(
            store,
            &model_dir,
            validate_ner_model_assets,
            |config, pseudonymiser| PiiPipeline::with_pseudonymiser(config, Some(pseudonymiser)),
        )
    }

    fn from_key_store_with_runtime<Validate, Build>(
        store: Arc<dyn LocalPseudonymKeyStore>,
        model_dir: &Path,
        validate: Validate,
        build: Build,
    ) -> Result<Self, RedactionError>
    where
        Validate: FnOnce(&Path) -> Result<(), NerModelError>,
        Build: FnOnce(
            PipelineConfig,
            Arc<Pseudonymiser>,
        ) -> Result<PiiPipeline, hacienda_core::pii::PiiError>,
    {
        validate(model_dir).map_err(|_| RedactionError::Rejected)?;
        let keys = store
            .load_or_create()
            .map_err(|_| RedactionError::Rejected)?;
        let retired = keys.retired_ids().map_err(|_| RedactionError::Rejected)?;
        let resolver = Arc::new(LocalKeyResolver(keys));
        let pseudonymiser = Arc::new(
            Pseudonymiser::new(resolver.as_ref(), &TenantId::default_tenant(), &retired)
                .map_err(|_| RedactionError::Rejected)?,
        );
        let mut config = PipelineConfig::default();
        config.redaction.mode = RedactionMode::Pseudonymize;
        config.model.enabled = true;
        config.model.model_dir = Some(model_dir.to_owned());
        let pipeline =
            build(config, Arc::clone(&pseudonymiser)).map_err(|_| RedactionError::Rejected)?;
        let ready = pipeline.config().model.enabled
            && pipeline.config().model.model_dir.is_some()
            && pipeline.config().redaction.mode == RedactionMode::Pseudonymize;
        if !ready {
            return Err(RedactionError::Rejected);
        }
        Ok(Self {
            pipeline,
            pseudonymiser,
            pii_detection_complete: true,
        })
    }

    fn tokenize(&self, text: &str) -> Result<TokenizedText, RedactionError> {
        let result = block_on(self.pipeline.process(text)).map_err(|_| RedactionError::Rejected)?;
        let references = emitted_token_references(&result.redacted_text, &self.pseudonymiser);
        Ok(TokenizedText::new(result.redacted_text, references))
    }

    fn reveal(
        &self,
        token: &str,
        viewer_label: &str,
        capability: &mut ViewerCapability,
    ) -> Result<Zeroizing<String>, RedactionError> {
        capability.consume(viewer_label, token)?;
        let revealed = self
            .pseudonymiser
            .reveal(token)
            .map(Zeroizing::new)
            .map_err(|_| RedactionError::Rejected)?;
        Ok(revealed)
    }
}

fn emitted_token_references(
    text: &str,
    pseudonymiser: &Pseudonymiser,
) -> Vec<OpaqueTokenReference> {
    let mut references = Vec::new();
    let mut remaining = text;
    while let Some(start) = remaining.find('[') {
        let candidate = &remaining[start..];
        let Some(end) = candidate.find(']') else {
            break;
        };
        let token = &candidate[..=end];
        let category = token
            .strip_prefix('[')
            .and_then(|body| body.split_once(':'))
            .map(|(category, _)| category);
        let authenticated = pseudonymiser.reveal(token).map(Zeroizing::new);
        if category.is_some() && authenticated.is_ok() {
            let reference = OpaqueTokenReference::new(token, category.unwrap_or_default());
            if !references.contains(&reference) {
                references.push(reference);
            }
        }
        remaining = &candidate[end + 1..];
    }
    references
}

#[derive(Debug, Deserialize)]
struct OpenLocalViewerRequest {
    tokenized: TokenizedText,
    references: Vec<OpaqueTokenReference>,
}

#[derive(Clone, Debug, Serialize)]
struct OpenLocalViewerResponse {
    opened: bool,
}

#[derive(Clone, Debug, Serialize)]
struct LocalViewerContentResponse {
    tokenized: TokenizedText,
    references: Vec<OpaqueTokenReference>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ViewerCommandError {
    Unauthorized,
    InvalidTokenizedPayload,
    InvalidCategory,
    EmptyValue,
    Expired,
    Replayed,
    TokenNotInSession,
    Unavailable,
    WindowOpenFailed,
}

struct ViewerSession {
    tokenized: TokenizedText,
    references: HashSet<OpaqueTokenReference>,
    expires_at: Instant,
    consumed_tokens: HashSet<String>,
}

struct LocalViewerState {
    redactor: Option<Arc<HaciendaLocalRedactor>>,
    sessions: Mutex<HashMap<String, ViewerSession>>,
    audit_store: Option<Arc<dyn AuditStore>>,
    audit_tenant: TenantId,
}

#[derive(Clone, Debug, Serialize)]
struct LocalPiiStatusResponse {
    provider_send_enabled: bool,
    detector: &'static str,
}

impl LocalViewerState {
    fn new(redactor: Option<Arc<HaciendaLocalRedactor>>) -> Self {
        Self {
            redactor,
            sessions: Mutex::new(HashMap::new()),
            audit_store: None,
            audit_tenant: TenantId::new("local-full"),
        }
    }

    fn with_audit_store(mut self, audit_store: Arc<dyn AuditStore>) -> Self {
        self.audit_store = Some(audit_store);
        self
    }

    #[cfg(test)]
    fn fail_closed() -> Self {
        Self::new(None)
    }

    fn pii_status(&self, provider_send_configured: bool) -> LocalPiiStatusResponse {
        let complete = self
            .redactor
            .as_ref()
            .is_some_and(|redactor| redactor.pii_detection_complete);
        LocalPiiStatusResponse {
            provider_send_enabled: complete && provider_send_configured,
            detector: if complete {
                "local_model"
            } else {
                "regex_only"
            },
        }
    }

    fn open_session(
        &self,
        caller_label: &str,
        request: OpenLocalViewerRequest,
    ) -> Result<String, ViewerCommandError> {
        if caller_label != MAIN_WINDOW_LABEL {
            return Err(ViewerCommandError::Unauthorized);
        }
        let redactor = self
            .redactor
            .as_ref()
            .ok_or(ViewerCommandError::Unavailable)?;
        let validated = validate_viewer_payload(redactor, request)?;
        let label = new_viewer_label()?;
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| ViewerCommandError::Unavailable)?;
        sessions.retain(|_, session| session.expires_at > Instant::now());
        sessions.insert(
            label.clone(),
            ViewerSession {
                tokenized: validated.tokenized,
                references: validated.references,
                expires_at: Instant::now() + VIEWER_SESSION_TTL,
                consumed_tokens: HashSet::new(),
            },
        );
        Ok(label)
    }

    #[cfg(test)]
    fn open_expired_session_for_test(
        &self,
        request: OpenLocalViewerRequest,
    ) -> Result<String, ViewerCommandError> {
        let redactor = self
            .redactor
            .as_ref()
            .ok_or(ViewerCommandError::Unavailable)?;
        let validated = validate_viewer_payload(redactor, request)?;
        let label = new_viewer_label()?;
        self.sessions
            .lock()
            .map_err(|_| ViewerCommandError::Unavailable)?
            .insert(
                label.clone(),
                ViewerSession {
                    tokenized: validated.tokenized,
                    references: validated.references,
                    expires_at: Instant::now() - Duration::from_secs(1),
                    consumed_tokens: HashSet::new(),
                },
            );
        Ok(label)
    }

    fn content_for_viewer(
        &self,
        viewer_label: &str,
    ) -> Result<LocalViewerContentResponse, ViewerCommandError> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| ViewerCommandError::Unavailable)?;
        let session = checked_session_mut(&mut sessions, viewer_label)?;
        Ok(LocalViewerContentResponse {
            tokenized: session.tokenized.clone(),
            references: session.references.iter().cloned().collect(),
        })
    }

    async fn reveal_for_viewer(
        &self,
        viewer_label: &str,
        token: &str,
    ) -> Result<Zeroizing<String>, ViewerCommandError> {
        let redactor = self
            .redactor
            .as_ref()
            .ok_or(ViewerCommandError::Unavailable)?;
        let mut capability = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| ViewerCommandError::Unavailable)?;
            let session = checked_session_mut(&mut sessions, viewer_label)?;
            if !session
                .references
                .iter()
                .any(|reference| reference.token == token)
            {
                return Err(ViewerCommandError::TokenNotInSession);
            }
            if !session.consumed_tokens.insert(token.to_owned()) {
                return Err(ViewerCommandError::Replayed);
            }
            ViewerCapability::issue(viewer_label, token, session.expires_at)
        };
        let revealed = redactor
            .reveal(token, viewer_label, &mut capability)
            .map_err(|_| ViewerCommandError::Unavailable)?;
        let class = token
            .strip_prefix('[')
            .and_then(|body| body.split_once(':'))
            .map(|(category, _)| category)
            .unwrap_or("unknown");
        let audit_input = content_free_audit_input(RedactionAction::Reveal, class, &revealed)?;
        self.append_audit_input(audit_input).await?;
        Ok(revealed)
    }

    fn close_session(&self, viewer_label: &str) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(viewer_label);
        }
    }

    async fn pseudonymize_selection(
        &self,
        request: ManualPseudonymRequest,
    ) -> Result<TokenizedText, ViewerCommandError> {
        let value = Zeroizing::new(request.value);
        if value.trim().is_empty() {
            return Err(ViewerCommandError::EmptyValue);
        }
        let category = parse_manual_category(&request.category)?;
        let redactor = self
            .redactor
            .as_ref()
            .ok_or(ViewerCommandError::Unavailable)?;
        let token = redactor
            .pseudonymiser
            .token(&category, value.as_str())
            .map_err(|_| ViewerCommandError::InvalidCategory)?;
        let audit_input = content_free_audit_input(
            RedactionAction::Pseudonymize,
            &category.to_string().to_uppercase(),
            &value,
        )?;
        drop(value);
        self.append_audit_input(audit_input).await?;
        let reference =
            OpaqueTokenReference::new(token.clone(), category.to_string().to_uppercase());
        Ok(TokenizedText::new(token, vec![reference]))
    }

    async fn append_audit_input(&self, input: AuditEntryInput) -> Result<(), ViewerCommandError> {
        let store = self
            .audit_store
            .as_ref()
            .ok_or(ViewerCommandError::Unavailable)?;
        store
            .append(&self.audit_tenant, vec![input])
            .await
            .map_err(|_| ViewerCommandError::Unavailable)?;
        Ok(())
    }
}

fn content_free_audit_input(
    action: RedactionAction,
    category: &str,
    value: &str,
) -> Result<AuditEntryInput, ViewerCommandError> {
    let span_hash = blake3::hash(value.as_bytes()).to_hex().to_string();
    let mut id_nonce = [0_u8; 16];
    getrandom::fill(&mut id_nonce).map_err(|_| ViewerCommandError::Unavailable)?;
    let id = blake3::hash(&id_nonce).to_hex().to_string();
    Ok(AuditEntryInput {
        id,
        category: category.to_owned(),
        action,
        span_hash,
        span_length: u32::try_from(value.len()).unwrap_or(u32::MAX),
        confidence: None,
        source: EntitySource::Manual,
        pipeline_version: "hacienda-secrecy-client-manual-v1".to_owned(),
        config_hash: LOCAL_AUDIT_CONFIG_HASH.to_owned(),
        principal: None,
        vertical: None,
        model: None,
    })
}

const LOCAL_AUDIT_CONFIG_HASH: &str = "hacienda-secrecy-client-local-audit-v1";

struct ValidatedViewerPayload {
    tokenized: TokenizedText,
    references: HashSet<OpaqueTokenReference>,
}

fn validate_viewer_payload(
    redactor: &HaciendaLocalRedactor,
    request: OpenLocalViewerRequest,
) -> Result<ValidatedViewerPayload, ViewerCommandError> {
    let sanitized = redactor
        .tokenize(&request.tokenized.text)
        .map_err(|_| ViewerCommandError::InvalidTokenizedPayload)?;
    let supplied: HashSet<_> = request.references.iter().cloned().collect();
    let annotated: HashSet<_> = request.tokenized.references.iter().cloned().collect();
    let authenticated: HashSet<_> = sanitized.references.iter().cloned().collect();
    if sanitized.text != request.tokenized.text
        || supplied.len() != request.references.len()
        || annotated.len() != request.tokenized.references.len()
        || supplied != annotated
        || supplied != authenticated
    {
        return Err(ViewerCommandError::InvalidTokenizedPayload);
    }
    Ok(ValidatedViewerPayload {
        tokenized: request.tokenized,
        references: supplied,
    })
}

fn checked_session_mut<'a>(
    sessions: &'a mut HashMap<String, ViewerSession>,
    viewer_label: &str,
) -> Result<&'a mut ViewerSession, ViewerCommandError> {
    if !viewer_label.starts_with(LOCAL_VIEWER_PREFIX) {
        return Err(ViewerCommandError::Unauthorized);
    }
    let expired = sessions
        .get(viewer_label)
        .map(|session| session.expires_at <= Instant::now())
        .unwrap_or(false);
    if expired {
        sessions.remove(viewer_label);
        return Err(ViewerCommandError::Expired);
    }
    sessions
        .get_mut(viewer_label)
        .ok_or(ViewerCommandError::Unauthorized)
}

fn new_viewer_label() -> Result<String, ViewerCommandError> {
    let mut nonce = [0_u8; 32];
    getrandom::fill(&mut nonce).map_err(|_| ViewerCommandError::Unavailable)?;
    let mut label = String::with_capacity(LOCAL_VIEWER_PREFIX.len() + nonce.len() * 2);
    label.push_str(LOCAL_VIEWER_PREFIX);
    for byte in nonce {
        use std::fmt::Write as _;
        write!(label, "{byte:02x}").map_err(|_| ViewerCommandError::Unavailable)?;
    }
    Ok(label)
}

#[derive(Deserialize)]
struct ManualPseudonymRequest {
    category: String,
    value: String,
}

fn parse_manual_category(value: &str) -> Result<PiiCategory, ViewerCommandError> {
    if let Some(custom) = value.strip_prefix("custom:") {
        let valid = !custom.is_empty()
            && custom.len() <= 48
            && custom.bytes().enumerate().all(|(index, byte)| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit() && index > 0
                    || byte == b'_' && index > 0
            });
        return valid
            .then(|| PiiCategory::Custom(custom.to_owned()))
            .ok_or(ViewerCommandError::InvalidCategory);
    }
    serde_json::from_value(serde_json::Value::String(value.to_ascii_lowercase()))
        .map_err(|_| ViewerCommandError::InvalidCategory)
}

impl RedactionAdapter for HaciendaLocalRedactor {
    fn redact(&self, request: &ProviderRequest) -> Result<RedactedProviderRequest, RedactionError> {
        let (provider, conversation_id, context_id, prompt, context) = match request {
            ProviderRequest::ClaudeDesktop(request) => (
                ProviderKind::ClaudeDesktop,
                request.conversation_id.clone(),
                request.context_id.clone(),
                request.prompt.as_str(),
                request.context.as_slice(),
            ),
            ProviderRequest::Codex(request) => (
                ProviderKind::Codex,
                request.conversation_id.clone(),
                request.context_id.clone(),
                request.prompt.as_str(),
                request.context.as_slice(),
            ),
        };
        Ok(RedactedProviderRequest {
            provider,
            conversation_id,
            context_id,
            prompt: self.tokenize(prompt)?,
            context: context
                .iter()
                .map(|item| {
                    Ok(RedactedContext {
                        label: self.tokenize(&item.label)?.text,
                        content: self.tokenize(&item.content)?,
                    })
                })
                .collect::<Result<_, RedactionError>>()?,
        })
    }

    fn redact_text(&self, text: &str) -> Result<TokenizedText, RedactionError> {
        self.tokenize(text)
    }
}

struct SharedHaciendaRedactor(Arc<HaciendaLocalRedactor>);

impl RedactionAdapter for SharedHaciendaRedactor {
    fn redact(&self, request: &ProviderRequest) -> Result<RedactedProviderRequest, RedactionError> {
        self.0.redact(request)
    }

    fn redact_text(&self, text: &str) -> Result<TokenizedText, RedactionError> {
        self.0.redact_text(text)
    }
}

impl From<&OpenOriginalRequest> for OriginalBinding {
    fn from(request: &OpenOriginalRequest) -> Self {
        Self {
            document_ref: request.document_ref.clone(),
            version_ref: request.version_ref.clone(),
            original_ref: request.original_ref.clone(),
            viewer_ref: request.viewer_ref.clone(),
            capability_ref: request.capability_ref.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OriginalViewerError {
    Unavailable,
    InvalidRequest,
    Unauthorized,
    OpenFailed,
}

impl std::fmt::Display for OriginalViewerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Unavailable => {
                "original file opening is unavailable until native picker ingestion is configured"
            }
            Self::InvalidRequest => "original viewer request is invalid",
            Self::Unauthorized => "original viewer capability is unavailable",
            Self::OpenFailed => "original viewer could not open the document",
        })
    }
}

trait DesktopOpener: Send + Sync {
    fn open(&self, path: &Path) -> Result<(), ()>;
}

struct SystemDesktopOpener;

impl DesktopOpener for SystemDesktopOpener {
    fn open(&self, path: &Path) -> Result<(), ()> {
        #[cfg(target_os = "macos")]
        let status = std::process::Command::new("open").arg(path).status();
        #[cfg(target_os = "linux")]
        let status = std::process::Command::new("xdg-open").arg(path).status();
        #[cfg(target_os = "windows")]
        let status = std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .status();
        status
            .map(|value| value.success())
            .map_err(|_| ())?
            .then_some(())
            .ok_or(())
    }
}

struct OriginalBindingEntry {
    expires_at: Instant,
    consumed: bool,
}

const ORIGINAL_VIEWER_FILE_RETENTION: Duration = Duration::from_secs(10 * 60);

fn original_file_extension(bytes: &[u8]) -> &'static str {
    match xberg::detect_mime_type_from_bytes(bytes).ok().as_deref() {
        Some("application/pdf") => "pdf",
        Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document") => "docx",
        Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet") => "xlsx",
        Some("application/vnd.openxmlformats-officedocument.presentationml.presentation") => "pptx",
        Some("application/msword") => "doc",
        Some("application/vnd.ms-excel") => "xls",
        Some("application/vnd.ms-powerpoint") => "ppt",
        Some("image/png") => "png",
        Some("image/jpeg") => "jpg",
        Some("image/tiff") => "tiff",
        Some("text/plain") => "txt",
        Some("text/csv") => "csv",
        Some("text/html") => "html",
        _ => "bin",
    }
}

struct PrivateOriginalDirectory(PathBuf);

impl Drop for PrivateOriginalDirectory {
    fn drop(&mut self) {
        for attempt in 0..3 {
            match std::fs::remove_dir_all(&self.0) {
                Ok(()) => return,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) if attempt < 2 => std::thread::sleep(Duration::from_millis(100)),
                Err(error) => {
                    eprintln!(
                        "failed to remove plaintext original directory {}: {error}",
                        self.0.display()
                    );
                    return;
                }
            }
        }
    }
}

fn create_private_original_directory() -> Result<PrivateOriginalDirectory, OriginalViewerError> {
    let path = std::env::temp_dir().join(format!("hacienda-original-{}", uuid::Uuid::new_v4()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder
            .create(&path)
            .map_err(|_| OriginalViewerError::OpenFailed)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir(&path).map_err(|_| OriginalViewerError::OpenFailed)?;
    Ok(PrivateOriginalDirectory(path))
}

fn schedule_original_directory_cleanup(
    directory: PrivateOriginalDirectory,
) -> Result<(), OriginalViewerError> {
    std::thread::Builder::new()
        .name("hacienda-original-cleanup".to_owned())
        .spawn(move || {
            std::thread::sleep(ORIGINAL_VIEWER_FILE_RETENTION);
            drop(directory);
        })
        .map(|_| ())
        .map_err(|_| OriginalViewerError::OpenFailed)
}

struct NativeOriginalViewer {
    bindings: Mutex<HashMap<OriginalBinding, OriginalBindingEntry>>,
    opener: Arc<dyn DesktopOpener>,
    original_content: Arc<OriginalContentReader>,
}

type OriginalContentReader =
    dyn Fn(&str) -> Result<Zeroizing<Vec<u8>>, OriginalViewerError> + Send + Sync;

impl NativeOriginalViewer {
    fn new(
        opener: Arc<dyn DesktopOpener>,
        vault: Arc<tokio::sync::Mutex<VaultIntegration>>,
    ) -> Self {
        Self::with_reader(
            opener,
            Arc::new(move |version_ref| {
                let vault = vault.blocking_lock();
                let mut output = Zeroizing::new(Vec::new());
                vault
                    .read_original(version_ref, &mut output)
                    .map_err(|_| OriginalViewerError::Unavailable)?;
                Ok(output)
            }),
        )
    }

    fn with_reader(
        opener: Arc<dyn DesktopOpener>,
        original_content: Arc<OriginalContentReader>,
    ) -> Self {
        Self {
            bindings: Mutex::new(HashMap::new()),
            opener,
            original_content,
        }
    }

    fn register(&self, binding: OriginalBinding) {
        self.bindings.lock().expect("binding lock").insert(
            binding,
            OriginalBindingEntry {
                expires_at: Instant::now() + Duration::from_secs(300),
                consumed: false,
            },
        );
    }
}

trait OriginalViewerAdapter: Send + Sync {
    fn authorize_original(&self, request: &OpenOriginalRequest) -> Result<(), OriginalViewerError>;
    fn open_original(&self, request: &OpenOriginalRequest) -> Result<(), OriginalViewerError>;
    fn register_original(&self, binding: OriginalBinding);
}

impl OriginalViewerAdapter for NativeOriginalViewer {
    fn authorize_original(&self, request: &OpenOriginalRequest) -> Result<(), OriginalViewerError> {
        let refs = [
            &request.document_ref,
            &request.version_ref,
            &request.original_ref,
            &request.viewer_ref,
            &request.capability_ref,
        ];
        if refs.iter().any(|reference| reference.trim().is_empty()) {
            return Err(OriginalViewerError::InvalidRequest);
        }
        let binding = OriginalBinding::from(request);
        let bindings = self
            .bindings
            .lock()
            .map_err(|_| OriginalViewerError::Unavailable)?;
        bindings
            .get(&binding)
            .filter(|entry| !entry.consumed && entry.expires_at > Instant::now())
            .ok_or(OriginalViewerError::Unauthorized)?;
        Ok(())
    }

    fn open_original(&self, request: &OpenOriginalRequest) -> Result<(), OriginalViewerError> {
        let refs = [
            &request.document_ref,
            &request.version_ref,
            &request.original_ref,
            &request.viewer_ref,
            &request.capability_ref,
        ];
        if refs.iter().any(|reference| reference.trim().is_empty()) {
            return Err(OriginalViewerError::InvalidRequest);
        }
        let binding = OriginalBinding::from(request);
        let mut bindings = self
            .bindings
            .lock()
            .map_err(|_| OriginalViewerError::Unavailable)?;
        let invalid = bindings
            .get(&binding)
            .map(|entry| entry.consumed || entry.expires_at <= Instant::now())
            .unwrap_or(true);
        if invalid {
            bindings.remove(&binding);
            return Err(OriginalViewerError::Unauthorized);
        }
        let entry = bindings
            .get_mut(&binding)
            .ok_or(OriginalViewerError::Unauthorized)?;
        entry.consumed = true;
        drop(bindings);

        // Read the original from the vault and write to a temporary file
        let original_bytes = (self.original_content)(&request.version_ref)?;

        // Keep the original in a private directory long enough for an external
        // viewer to acquire it after the launcher returns. The extension comes
        // from the decrypted bytes, never renderer input or a display filename.
        let temp_dir = create_private_original_directory()?;
        let temp_path = temp_dir.0.join(format!(
            "original.{}",
            original_file_extension(&original_bytes)
        ));
        let mut temp_options = std::fs::OpenOptions::new();
        temp_options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            temp_options.mode(0o600);
        }
        let temp_file = temp_options
            .open(&temp_path)
            .map_err(|_| OriginalViewerError::OpenFailed)?;
        let write_result = {
            use std::io::Write as _;
            let mut temp_file = temp_file;
            temp_file.write_all(original_bytes.as_slice())
        };
        if write_result.is_err() {
            return Err(OriginalViewerError::OpenFailed);
        }

        if self.opener.open(&temp_path).is_err() {
            return Err(OriginalViewerError::OpenFailed);
        }
        schedule_original_directory_cleanup(temp_dir)?;
        Ok(())
    }

    fn register_original(&self, binding: OriginalBinding) {
        self.register(binding);
    }
}

struct FailClosedOriginalViewer;

impl OriginalViewerAdapter for FailClosedOriginalViewer {
    fn authorize_original(
        &self,
        _request: &OpenOriginalRequest,
    ) -> Result<(), OriginalViewerError> {
        Err(OriginalViewerError::Unavailable)
    }

    fn open_original(&self, _request: &OpenOriginalRequest) -> Result<(), OriginalViewerError> {
        Err(OriginalViewerError::Unavailable)
    }

    fn register_original(&self, _binding: OriginalBinding) {}
}

struct OriginalViewerCommandState {
    adapter: Arc<dyn OriginalViewerAdapter>,
    audit_store: Option<Arc<dyn AuditStore>>,
}

impl OriginalViewerCommandState {
    fn fail_closed() -> Self {
        Self {
            adapter: Arc::new(FailClosedOriginalViewer),
            audit_store: None,
        }
    }

    fn native(
        audit_store: Arc<dyn AuditStore>,
        vault: Arc<tokio::sync::Mutex<VaultIntegration>>,
    ) -> Self {
        Self {
            adapter: Arc::new(NativeOriginalViewer::new(
                Arc::new(SystemDesktopOpener),
                vault,
            )),
            audit_store: Some(audit_store),
        }
    }

    fn register_original(&self, binding: OriginalBinding) {
        self.adapter.register_original(binding);
    }
}

#[tauri::command(rename = "open-original")]
async fn open_original(
    window: WebviewWindow,
    state: tauri::State<'_, OriginalViewerCommandState>,
    request: OpenOriginalRequest,
) -> Result<OpenOriginalResponse, String> {
    require_main_window(&window)?;
    let adapter = Arc::clone(&state.adapter);
    let authorization = OpenOriginalRequest {
        document_ref: request.document_ref.clone(),
        version_ref: request.version_ref.clone(),
        original_ref: request.original_ref.clone(),
        viewer_ref: request.viewer_ref.clone(),
        capability_ref: request.capability_ref.clone(),
    };
    let check_adapter = Arc::clone(&adapter);
    tokio::task::spawn_blocking(move || check_adapter.authorize_original(&authorization))
        .await
        .map_err(|_| "Original viewer authorization task failed".to_owned())?
        .map_err(|error| error.to_string())?;
    let audit = state
        .audit_store
        .as_ref()
        .ok_or_else(|| "Original viewer audit failed closed".to_owned())?;
    let digest = blake3::hash(
        format!(
            "{}:{}:{}:{}:{}",
            request.document_ref,
            request.version_ref,
            request.original_ref,
            request.viewer_ref,
            request.capability_ref
        )
        .as_bytes(),
    )
    .to_hex()
    .to_string();
    audit
        .append(
            &TenantId::new("local-full"),
            vec![AuditEntryInput {
                id: opaque_reference("audit"),
                category: "original_viewer".into(),
                action: RedactionAction::Reveal,
                span_hash: digest,
                span_length: 0,
                confidence: None,
                source: EntitySource::Manual,
                pipeline_version: "hacienda-secrecy-client-viewer-v1".into(),
                config_hash: LOCAL_AUDIT_CONFIG_HASH.into(),
                principal: None,
                vertical: None,
                model: None,
            }],
        )
        .await
        .map_err(|_| "Original viewer audit failed closed".to_owned())?;
    tokio::task::spawn_blocking(move || adapter.open_original(&request))
        .await
        .map_err(|_| "Original viewer launch task failed".to_owned())?
        .map_err(|error| error.to_string())?;
    Ok(OpenOriginalResponse { opened: true })
}

/// Tauri state for the transient provider path. Both adapters are injected so
/// production can use a loopback gateway while tests can use a memory seam.
#[derive(Clone)]
pub struct ProviderCommandState {
    transport: Arc<Mutex<Box<dyn ProviderTransport + Send>>>,
    redactor: Arc<Mutex<Option<Box<dyn RedactionAdapter + Send + Sync>>>>,
    pii_detection_ready: bool,
}

impl ProviderCommandState {
    /// Build state with an explicit redaction capability and provider transport.
    /// Omitting the redactor is intentional and fails closed on every request.
    pub fn new<T, R>(transport: T, redactor: Option<R>) -> Self
    where
        T: ProviderTransport + Send + 'static,
        R: RedactionAdapter + Send + Sync + 'static,
    {
        Self {
            transport: Arc::new(Mutex::new(Box::new(transport))),
            redactor: Arc::new(Mutex::new(redactor.map(|redactor| {
                Box::new(redactor) as Box<dyn RedactionAdapter + Send + Sync>
            }))),
            pii_detection_ready: false,
        }
    }

    fn with_complete_pii_detector(mut self) -> Self {
        self.pii_detection_ready = true;
        self
    }

    /// Construct the default desktop state. No provider call is possible until
    /// a real redactor and gateway transport are injected by the host.
    pub fn fail_closed() -> Self {
        Self::new(FailClosedTransport, None::<FailClosedRedactor>)
    }

    /// Build the production path from gateway environment configuration.
    /// Missing or malformed configuration intentionally returns an error so the
    /// caller can install the fail-closed state instead.
    pub fn from_environment() -> Result<Self, String> {
        let redactor = Arc::new(
            HaciendaLocalRedactor::new()
                .map_err(|_| "Hacienda local redactor is unavailable".to_owned())?,
        );
        Self::from_environment_with_redactor(Some(redactor))
    }

    fn from_environment_with_redactor(
        redactor: Option<Arc<HaciendaLocalRedactor>>,
    ) -> Result<Self, String> {
        let installation = installation_config_from_environment()?;
        let gateway = provider_gateway_for_installation(&installation)?;
        let model = env::var("HACIENDA_PROVIDER_MODEL").unwrap_or_else(|_| "hacienda-local".into());
        let max_tokens = env::var("HACIENDA_PROVIDER_MAX_TOKENS")
            .unwrap_or_else(|_| "2048".into())
            .parse::<u32>()
            .map_err(|_| "Hacienda provider token limit is invalid".to_owned())?;
        let credential = gateway_credential(&gateway.authentication)?;
        let transport =
            GatewayProviderTransport::new(hacienda_client_core::ProviderTransportConfig::new(
                gateway.endpoint,
                model,
                max_tokens,
                credential,
            ))
            .map_err(|_| "Hacienda gateway transport is invalid".to_owned())?;
        let redactor =
            redactor.ok_or_else(|| "Hacienda local redactor is unavailable".to_owned())?;
        if !redactor.pii_detection_complete {
            return Err("complete local PII detector is unavailable".to_owned());
        }
        Ok(Self::new(transport, Some(SharedHaciendaRedactor(redactor)))
            .with_complete_pii_detector())
    }

    /// Install the configured runtime when possible, otherwise preserve the
    /// no-egress fail-closed contract.
    pub fn runtime() -> Self {
        Self::from_environment().unwrap_or_else(|_| Self::fail_closed())
    }

    fn runtime_with_viewer(app_data_dir: Option<&Path>) -> (Self, LocalViewerState) {
        let redactor = app_data_dir
            .map(HaciendaLocalRedactor::new_with_app_data_dir)
            .unwrap_or_else(HaciendaLocalRedactor::new)
            .ok()
            .map(Arc::new);
        let viewer = LocalViewerState::new(redactor.clone());
        let provider =
            Self::from_environment_with_redactor(redactor).unwrap_or_else(|_| Self::fail_closed());
        (provider, viewer)
    }

    /// Redact first, then stream through the injected token-only transport.
    pub fn stream(&self, request: &ProviderRequest) -> Result<ProviderResponse, ClientError> {
        if !self.pii_detection_ready {
            return Err(ClientError::RedactionUnavailable);
        }
        let safe_request = {
            let redactor = self
                .redactor
                .lock()
                .map_err(|_| ClientError::RedactionUnavailable)?;
            let redactor = redactor.as_ref().ok_or(ClientError::RedactionUnavailable)?;
            redactor.redact(request)?
        };
        let response = self
            .transport
            .lock()
            .map_err(|_| ClientError::Transport(TransportError::Failed))?
            .stream(&safe_request)?;
        let response = {
            let redactor = self
                .redactor
                .lock()
                .map_err(|_| ClientError::RedactionUnavailable)?;
            let redactor = redactor.as_ref().ok_or(ClientError::RedactionUnavailable)?;
            redact_response(redactor.as_ref(), response)?
        };
        validate_response(request, &response)?;
        Ok(response)
    }
}

const INSTALLATION_CONFIG_ENV: &str = "HACIENDA_INSTALLATION_CONFIG";
const GATEWAY_TOKEN_ENV: &str = "HACIENDA_GATEWAY_TOKEN";
const PROVIDER_CREDENTIAL_ENV: &str = "HACIENDA_PROVIDER_CREDENTIAL";

struct ProviderGateway {
    endpoint: String,
    authentication: Option<SecretReference>,
}

fn installation_config_from_environment() -> Result<InstallationConfig, String> {
    let serialized = env::var(INSTALLATION_CONFIG_ENV)
        .map_err(|_| "Hacienda installation configuration is not configured".to_owned())?;
    let config: InstallationConfig = serde_json::from_str(&serialized)
        .map_err(|_| "Hacienda installation configuration is invalid".to_owned())?;
    config
        .validate()
        .map_err(|_| "Hacienda installation configuration is invalid".to_owned())?;
    Ok(config)
}

fn provider_gateway_for_installation(
    installation: &InstallationConfig,
) -> Result<ProviderGateway, String> {
    // Validate here as well as at the environment boundary so this helper cannot
    // accidentally become a route around the profile's topology invariants.
    installation
        .validate()
        .map_err(|_| "Hacienda installation configuration is invalid".to_owned())?;
    match installation {
        InstallationConfig::LocalFull(config) => match config.gateway.as_ref() {
            Some(GatewayConfig::Local { endpoint, .. }) => Ok(ProviderGateway {
                endpoint: endpoint.0.clone(),
                authentication: None,
            }),
            _ => Err("Hacienda LocalFull gateway is invalid".to_owned()),
        },
        InstallationConfig::TeamOnPremise(config) => match config.gateway.as_ref() {
            Some(GatewayConfig::AuthenticatedTenantScoped {
                endpoint,
                authentication,
                ..
            }) => Ok(ProviderGateway {
                endpoint: endpoint.0.clone(),
                authentication: Some(authentication.clone()),
            }),
            _ => Err("Hacienda TeamOnPremise gateway is invalid".to_owned()),
        },
    }
}

fn gateway_credential(authentication: &Option<SecretReference>) -> Result<String, String> {
    match authentication {
        // LocalFull's loopback gateway may still require its configured transport
        // credential, but it has no profile SecretReference to resolve.
        None => env::var(GATEWAY_TOKEN_ENV)
            .or_else(|_| env::var(PROVIDER_CREDENTIAL_ENV))
            .map_err(|_| "Hacienda gateway credential is not configured".to_owned()),
        Some(reference) => {
            let variable = secret_reference_environment_name(reference)?;
            env::var(&variable)
                .map_err(|_| "Hacienda gateway credential is not configured".to_owned())
        }
    }
}

fn secret_reference_environment_name(reference: &SecretReference) -> Result<String, String> {
    let value = reference.0.trim();
    if let Some(name) = value.strip_prefix("env:") {
        if name.is_empty()
            || !name.bytes().enumerate().all(|(index, byte)| {
                byte.is_ascii_uppercase() || byte.is_ascii_digit() && index > 0 || byte == b'_'
            })
        {
            return Err("Hacienda gateway credential reference is invalid".to_owned());
        }
        return Ok(name.to_owned());
    }
    if value.is_empty() {
        return Err("Hacienda gateway credential reference is invalid".to_owned());
    }
    let normalized = value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_uppercase() || byte.is_ascii_digit() {
                byte
            } else if byte.is_ascii_lowercase() {
                byte.to_ascii_uppercase()
            } else {
                b'_'
            }
        })
        .collect::<Vec<_>>();
    Ok(format!(
        "HACIENDA_CREDENTIAL_{}",
        String::from_utf8(normalized)
            .map_err(|_| "Hacienda gateway credential reference is invalid")?
    ))
}

fn redact_response(
    redactor: &dyn RedactionAdapter,
    response: ProviderResponse,
) -> Result<ProviderResponse, ClientError> {
    let redact = |mut chunk: ProviderStreamChunk| {
        let existing = chunk.content.references.clone();
        let mut content = redactor.redact_text(&chunk.content.text)?;
        for reference in existing {
            if !content.references.contains(&reference) {
                content.references.push(reference);
            }
        }
        chunk.content = content;
        Ok(chunk)
    };
    Ok(match response {
        ProviderResponse::ClaudeDesktop(mut response) => {
            response.chunks = response
                .chunks
                .into_iter()
                .map(redact)
                .collect::<Result<_, ClientError>>()?;
            ProviderResponse::ClaudeDesktop(response)
        }
        ProviderResponse::Codex(mut response) => {
            response.chunks = response
                .chunks
                .into_iter()
                .map(redact)
                .collect::<Result<_, ClientError>>()?;
            ProviderResponse::Codex(response)
        }
    })
}

struct FailClosedRedactor;

impl RedactionAdapter for FailClosedRedactor {
    fn redact(
        &self,
        _request: &ProviderRequest,
    ) -> Result<RedactedProviderRequest, hacienda_client_core::RedactionError> {
        Err(hacienda_client_core::RedactionError::Rejected)
    }
}

struct FailClosedTransport;

impl ProviderTransport for FailClosedTransport {
    fn stream(
        &mut self,
        _request: &RedactedProviderRequest,
    ) -> Result<ProviderResponse, TransportError> {
        Err(TransportError::Failed)
    }
}

fn validate_response(
    request: &ProviderRequest,
    response: &ProviderResponse,
) -> Result<(), ClientError> {
    let (provider, conversation_id, context_id, chunks) = match response {
        ProviderResponse::ClaudeDesktop(response) => (
            hacienda_client_core::ProviderKind::ClaudeDesktop,
            &response.conversation_id,
            &response.context_id,
            &response.chunks,
        ),
        ProviderResponse::Codex(response) => (
            hacienda_client_core::ProviderKind::Codex,
            &response.conversation_id,
            &response.context_id,
            &response.chunks,
        ),
    };
    if provider != request.provider()
        || conversation_id != request.conversation_id()
        || context_id != request.context_id()
        || chunks.iter().any(|chunk: &ProviderStreamChunk| {
            chunk.conversation_id.as_str() != request.conversation_id().as_str()
                || chunk.context_id.as_str() != request.context_id().as_str()
        })
    {
        return Err(ClientError::Transport(TransportError::Failed));
    }
    Ok(())
}

#[tauri::command(rename = "stream-claude")]
async fn stream_claude(
    window: WebviewWindow,
    state: tauri::State<'_, ProviderCommandState>,
    request: ClaudeDesktopRequest,
) -> Result<ClaudeDesktopResponse, ClientError> {
    if window.label() != MAIN_WINDOW_LABEL {
        return Err(ClientError::RedactionUnavailable);
    }
    let provider = state.inner().clone();
    let response = tokio::task::spawn_blocking(move || {
        provider.stream(&ProviderRequest::ClaudeDesktop(request))
    })
    .await
    .map_err(|_| ClientError::Transport(TransportError::Failed))??;
    match response {
        ProviderResponse::ClaudeDesktop(response) => Ok(response),
        ProviderResponse::Codex(_) => Err(ClientError::Transport(TransportError::Failed)),
    }
}

#[tauri::command(rename = "stream-codex")]
async fn stream_codex(
    window: WebviewWindow,
    state: tauri::State<'_, ProviderCommandState>,
    request: CodexRequest,
) -> Result<CodexResponse, ClientError> {
    if window.label() != MAIN_WINDOW_LABEL {
        return Err(ClientError::RedactionUnavailable);
    }
    let provider = state.inner().clone();
    let response =
        tokio::task::spawn_blocking(move || provider.stream(&ProviderRequest::Codex(request)))
            .await
            .map_err(|_| ClientError::Transport(TransportError::Failed))??;
    match response {
        ProviderResponse::Codex(response) => Ok(response),
        ProviderResponse::ClaudeDesktop(_) => Err(ClientError::Transport(TransportError::Failed)),
    }
}

/// Opens a local-only viewer from already-tokenized content. The caller cannot supply
/// an original document or a reveal capability; the session is bound to the new window.
#[tauri::command(rename = "open-local-viewer")]
async fn open_local_viewer(
    window: WebviewWindow,
    app: tauri::AppHandle,
    state: tauri::State<'_, LocalViewerState>,
    request: OpenLocalViewerRequest,
) -> Result<OpenLocalViewerResponse, ViewerCommandError> {
    let viewer_label = state.open_session(window.label(), request)?;
    let builder = WebviewWindowBuilder::new(
        &app,
        viewer_label.clone(),
        WebviewUrl::App("index.html?viewer=local".into()),
    )
    .title("Hacienda Viewer");
    if builder.build().is_err() {
        state.close_session(&viewer_label);
        return Err(ViewerCommandError::WindowOpenFailed);
    }
    Ok(OpenLocalViewerResponse { opened: true })
}

/// Returns the token-only payload bound to the calling viewer window.
#[tauri::command(rename = "local-viewer-content")]
fn local_viewer_content(
    window: WebviewWindow,
    state: tauri::State<'_, LocalViewerState>,
) -> Result<LocalViewerContentResponse, ViewerCommandError> {
    state.content_for_viewer(window.label())
}

/// Reveals one token owned by the calling viewer window's live session.
#[tauri::command(rename = "reveal-local-token")]
async fn reveal_local_token(
    window: WebviewWindow,
    state: tauri::State<'_, LocalViewerState>,
    token: String,
) -> Result<String, ViewerCommandError> {
    state
        .reveal_for_viewer(window.label(), &token)
        .await
        .map(|revealed| revealed.to_string())
}

/// Tiptap's manual-sensitive action passes the selected value only across this local
/// IPC seam. The response contains the Hacienda token, never the submitted value.
#[tauri::command(rename = "pseudonymize-selection")]
async fn pseudonymize_selection(
    window: WebviewWindow,
    state: tauri::State<'_, LocalViewerState>,
    request: ManualPseudonymRequest,
) -> Result<TokenizedText, ViewerCommandError> {
    if window.label() != MAIN_WINDOW_LABEL {
        return Err(ViewerCommandError::Unauthorized);
    }
    state.pseudonymize_selection(request).await
}

/// Reports whether this build/runtime has a complete local detector for provider egress.
#[tauri::command(rename = "local-pii-status")]
fn local_pii_status(
    viewer: tauri::State<'_, LocalViewerState>,
    provider: tauri::State<'_, ProviderCommandState>,
) -> LocalPiiStatusResponse {
    viewer.pii_status(provider.pii_detection_ready)
}

#[tauri::command(rename = "rotate-local-pseudonym-key")]
async fn rotate_local_pseudonym_key(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
    request: KeyPassphraseRequest,
) -> Result<String, String> {
    require_main_window(&window)?;
    if !cfg!(unix) {
        return Err("Key rotation is disabled because durable backup directory synchronization is unavailable on this platform.".to_owned());
    }
    let passphrase = Arc::new(Zeroizing::new(request.passphrase));
    if !(12..=1024).contains(&passphrase.chars().count()) {
        return Err("Use a backup passphrase between 12 and 1024 characters.".to_owned());
    }
    let root = state.root.clone();
    let passphrase_for_encrypt = Arc::clone(&passphrase);
    let (store, keys, vault_id, next, expected_ids, encrypted) = tokio::task::spawn_blocking(move || {
        let store = OsCredentialKeyStore(Some(root.clone()));
        let keys = store.load_or_create().map_err(|error| match error {
            VaultError::ExistingDataWithoutKey | VaultError::IncompleteKeySet => "The key state is incomplete while local data exists. Restore a verified backup matching the last rotation; no replacement key was created.".to_owned(),
            _ => "The LocalFull keyring is unavailable; no key was rotated.".to_owned(),
        })?;
        let vault_id = local_pseudonym_backup_vault_id(&root)?;
        let mut expected_ids: Vec<_> = keys.keys.keys().cloned().collect();
        expected_ids.sort();
        let next = rotated_keyset(&keys).map_err(|_| "Could not prepare a new pseudonym key; the active key was not changed.".to_owned())?;
        let encrypted = pseudonym_key_backup::encrypt(&vault_id, &next.active, &next.backup_entries(), &passphrase_for_encrypt)
            .map_err(|error| format_backup_error(error).to_owned())?;
        Ok::<_, String>((store, keys, vault_id, next, expected_ids, encrypted))
    }).await.map_err(|_| "Key rotation preparation failed.".to_owned())??;
    let Some(destination) = rfd::AsyncFileDialog::new()
        .add_filter("Hacienda pseudonym key backup", &["hckey"])
        .set_file_name("hacienda-pseudonym-keys.hckey")
        .save_file()
        .await
    else {
        let mut encrypted = encrypted;
        encrypted.zeroize();
        return Err("Backup cancelled; the active key was not changed.".to_owned());
    };
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let path = destination.path().to_path_buf();
    let encrypted_len = encrypted.len();
    let encrypted = Zeroizing::new(encrypted);
    let (path, mut file) = tokio::task::spawn_blocking(move || options.open(&path).map(|file| (path, file)))
        .await.map_err(|_| "Could not create a new backup file at that location; the active key was not changed. Choose a new filename and retry.".to_owned())?
        .map_err(|_| "Could not create a new backup file at that location; the active key was not changed. Choose a new filename and retry.".to_owned())?;
    use std::io::{Read, Seek, SeekFrom, Write};
    let write_result = tokio::task::spawn_blocking(move || -> std::io::Result<(std::fs::File, Zeroizing<Vec<u8>>)> {
        file.write_all(&encrypted)?;
        file.sync_all()?;
        file.seek(SeekFrom::Start(0))?;
        let mut readback = Zeroizing::new(Vec::with_capacity(encrypted_len));
        file.read_to_end(&mut readback)?;
        Ok((file, readback))
    }).await.map_err(|_| "Could not verify the encrypted backup file; the active key was not changed. Choose a new filename and retry.".to_owned())?;
    let (file, readback) = write_result.map_err(|_| {
        let _ = std::fs::remove_file(&path);
        "Could not verify the encrypted backup file; the active key was not changed. Choose a new filename and retry.".to_owned()
    })?;
    let verified =
        tokio::task::spawn_blocking(move || pseudonym_key_backup::decrypt(&readback, &passphrase))
            .await
            .map_err(|_| {
                "The written backup failed encryption verification; the active key was not changed."
                    .to_owned()
            })?
            .map_err(|_| {
                "The written backup failed encryption verification; the active key was not changed."
                    .to_owned()
            })?;
    if !backup_matches_keyset(&verified, &vault_id, &next) {
        return Err("The written backup does not match the pending key set; the active key was not changed.".to_owned());
    }
    let success_key_id = next.active.clone();
    let expected_active = keys.active.clone();
    let result = tokio::task::spawn_blocking(move || backup_durability::commit_after_sync(&path, || {
        store.commit_rotation(&next, &expected_active, &expected_ids)
    })).await.map_err(|_| {
        "The keyring commit outcome could not be confirmed. Restart Hacienda and verify the active key state before retrying.".to_owned()
    })?.map_err(|_| {
        "The backup file could not be durably recorded in its directory; rotation was not applied. Choose a local disk destination and retry.".to_owned()
    })?;
    drop(file);
    match result {
        Ok(()) => Ok(format!("Encrypted backup created. Key {} is active after you restart Hacienda.", success_key_id)),
        Err(KeyLifecycleError::StateChanged) => Err("Another process changed the key set. The encrypted backup was created, but rotation was not applied; restart and retry.".to_owned()),
        Err(KeyLifecycleError::ManifestUncertain) => Err("The backup is durable, but the keyring may have committed the new active key. Restart Hacienda and verify the active key state. If restart reports an incomplete key set, restore the backup created by this attempt before retrying.".to_owned()),
        Err(_) => Err("The encrypted backup was created, but key rotation did not complete. The previous active key remains in use unless the keyring committed the update; restart Hacienda before continuing.".to_owned()),
    }
}

#[tauri::command(rename = "pseudonym-key-rotation-supported")]
fn pseudonym_key_rotation_supported() -> bool {
    cfg!(unix)
}

#[tauri::command(rename = "restore-local-pseudonym-key-backup")]
async fn restore_local_pseudonym_key_backup(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
    request: KeyPassphraseRequest,
) -> Result<String, String> {
    require_main_window(&window)?;
    let passphrase = Zeroizing::new(request.passphrase);
    let Some(source) = rfd::AsyncFileDialog::new()
        .add_filter("Hacienda pseudonym key backup", &["hckey"])
        .pick_file()
        .await
    else {
        return Err("No backup file was selected; no key was restored.".to_owned());
    };
    let path = source.path().to_path_buf();
    let root = state.root.clone();
    tokio::task::spawn_blocking(move || {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(&path).map_err(|_| "The selected backup is unavailable or corrupt.".to_owned())?;
        let metadata = file.metadata().map_err(|_| "The selected backup is unavailable or corrupt.".to_owned())?;
        if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > pseudonym_key_backup::MAX_BACKUP_BYTES as u64 {
            return Err("The selected backup is not a valid key backup file.".to_owned());
        }
        use std::io::Read;
        let mut encrypted = Zeroizing::new(Vec::with_capacity(metadata.len() as usize));
        file.take((pseudonym_key_backup::MAX_BACKUP_BYTES + 1) as u64).read_to_end(&mut encrypted)
            .map_err(|_| "The selected backup is unavailable or corrupt.".to_owned())?;
        if encrypted.len() > pseudonym_key_backup::MAX_BACKUP_BYTES {
            return Err("The selected backup is too large.".to_owned());
        }
        let restored = pseudonym_key_backup::decrypt(&encrypted, &passphrase)
            .map_err(|error| format_backup_error(error).to_owned())?;
        let vault_id = local_pseudonym_backup_vault_id(&root)?;
        if restored.vault_id != vault_id {
            return Err("This backup belongs to a different local vault; no key was restored.".to_owned());
        }
        OsCredentialKeyStore(Some(root)).restore(restored)
            .map_err(|error| restore_error_message(error).to_owned())
    }).await.map_err(|_| "Key restore failed before its outcome could be confirmed; restart Hacienda and verify the key state before retrying.".to_owned())??;
    Ok("Pseudonym keys restored to the OS keyring. Restart Hacienda to use them; the SQLite vault key is separate and was not restored.".to_owned())
}

fn format_backup_error(error: BackupError) -> &'static str {
    match error {
        BackupError::Missing => "No key backup is available.",
        BackupError::Corrupt | BackupError::InvalidKeySet => {
            "The selected key backup is corrupt or unsupported."
        }
        BackupError::WrongPassphrase => "The backup passphrase is incorrect; no key was restored.",
        BackupError::InvalidPassphrase => "Use a backup passphrase between 12 and 1024 characters.",
        BackupError::TooLarge => {
            "The key set is too large for a restorable backup; no rotation or restore was applied."
        }
    }
}

/// The picker runs in the native process. Only the redacted projection crosses IPC;
/// the selected path and bytes remain inside the LocalFull runtime.
#[tauri::command(rename = "pick-document")]
async fn pick_document(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
    originals: tauri::State<'_, OriginalViewerCommandState>,
) -> Result<DocumentProjectionResponse, String> {
    require_main_window(&window)?;
    let Some(file) = rfd::AsyncFileDialog::new().pick_file().await else {
        return Err("Document selection was cancelled".to_owned());
    };
    let path = file.path().to_path_buf();
    let mut service = state.service().await?;
    let service = service
        .as_mut()
        .ok_or_else(|| "LocalFull document service is unavailable".to_owned())?;
    let (projection, binding) = service.ingest_path(path).await?;
    originals.register_original(binding);
    Ok(projection)
}

#[tauri::command(rename = "pick-local-dossier")]
async fn pick_local_dossier(
    window: WebviewWindow,
    state: tauri::State<'_, LocalDossierState>,
) -> Result<LocalDossierInventory, String> {
    require_main_window(&window)?;
    let Some(folder) = rfd::AsyncFileDialog::new().pick_folder().await else {
        return Err("Dossier selection was cancelled".to_owned());
    };
    let (inventory, indexed) = scan_local_dossier(folder.path())?;
    state.replace(indexed)?;
    Ok(inventory)
}

#[tauri::command(rename = "ingest-dossier-entry")]
async fn ingest_dossier_entry(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
    dossiers: tauri::State<'_, LocalDossierState>,
    originals: tauri::State<'_, OriginalViewerCommandState>,
    request: IngestDossierEntryRequest,
) -> Result<DocumentProjectionResponse, String> {
    require_main_window(&window)?;
    let (filename, file) = dossiers
        .open_entry(&request.dossier_ref, &request.entry_ref)
        .await?;
    let mut service = state.service().await?;
    let service = service
        .as_mut()
        .ok_or_else(|| "LocalFull document service is unavailable".to_owned())?;
    let (projection, binding) = service.ingest_open_file(filename, file).await?;
    originals.register_original(binding);
    Ok(projection)
}

#[tauri::command(rename = "publish-tokenized-workspace")]
async fn publish_tokenized_workspace(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
    request: PublishTokenizedWorkspaceRequest,
) -> Result<token_workspace::TokenWorkspacePublication, String> {
    require_main_window(&window)?;
    let service_guard = state.service().await?;
    let service = service_guard
        .as_ref()
        .ok_or_else(|| "LocalFull document service is unavailable".to_owned())?;
    let vault = service
        .vault
        .clone()
        .ok_or_else(|| "Durable local vault is required for publication".to_owned())?;
    let document = service
        .documents
        .get(&request.document_ref)
        .filter(|document| {
            document.backend_document.editor().version_ref == request.version_ref
                && !document.review_required
        })
        .ok_or_else(|| "Selected workspace document is not ready".to_owned())?;
    let projection = document.backend_document.editor().editor.clone();
    let document_ref = request.document_ref;
    let version_ref = request.version_ref;
    let root = state.root.clone();
    let workspace = state.token_workspace.clone();
    let publication = tokio::task::spawn_blocking(move || {
        let vault = vault.blocking_lock();
        let active_documents = vault
            .active_documents()
            .map_err(|e| format!("Vault catalogue read failed: {e}"))?;
        if !active_documents
            .iter()
            .any(|(active_document, active_version)| {
                active_document == &document_ref && active_version == &version_ref
            })
        {
            return Err("Selected workspace document is stale".to_owned());
        }
        let record = vault
            .version_record(&version_ref)
            .map_err(|e| format!("Vault version read failed: {e}"))?
            .ok_or_else(|| "Selected vault version is missing".to_owned())?;
        if record.save_state != "saved" || record.approval_state != "approved" {
            return Err("Selected workspace document is not approved".to_owned());
        }
        workspace.publish_once(
            &root,
            &[projection],
            active_documents.len().saturating_sub(1),
            &document_ref,
            &version_ref,
        )
    })
    .await
    .map_err(|error| {
        eprintln!(
            "[token-workspace] publication worker failed (task={}, cancelled={}, panicked={})",
            error.id(),
            error.is_cancelled(),
            error.is_panic()
        );
        "Token workspace publication task failed; retry the operation".to_owned()
    })?;
    drop(service_guard);
    publication
}

#[tauri::command(rename = "get-tokenized-workspace")]
async fn get_tokenized_workspace(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
) -> Result<Option<token_workspace::TokenWorkspacePublication>, String> {
    require_main_window(&window)?;
    let root = state.root.clone();
    let workspace = state.token_workspace.clone();
    tokio::task::spawn_blocking(move || workspace.current_or_cleanup(&root))
        .await
        .map_err(|error| {
            eprintln!(
                "[token-workspace] restoration worker failed (task={}, cancelled={}, panicked={})",
                error.id(),
                error.is_cancelled(),
                error.is_panic()
            );
            "Token workspace restoration task failed; reload and retry".to_owned()
        })?
}

#[tauri::command(rename = "revoke-tokenized-workspace")]
async fn revoke_tokenized_workspace(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
    request: RevokeTokenizedWorkspaceRequest,
) -> Result<(), String> {
    require_main_window(&window)?;
    let root = state.root.clone();
    let workspace = state.token_workspace.clone();
    tokio::task::spawn_blocking(move || workspace.revoke(&root, &request.workspace_id))
        .await
        .map_err(|_| "Token workspace revocation task failed".to_owned())?
}

#[derive(Debug, Serialize)]
struct LocalEmbeddingStatusResponse {
    ready: bool,
    model: &'static str,
}

/// Explicitly downloads or loads the pinned Xberg multilingual embedding model.
/// Document text is never passed to this model-installation operation.
#[tauri::command(rename = "install-local-rag-model")]
async fn install_local_rag_model(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
) -> Result<LocalEmbeddingStatusResponse, String> {
    require_main_window(&window)?;
    let mut service = state.service().await?;
    let service = service
        .as_mut()
        .ok_or_else(|| "LocalFull document service is unavailable".to_owned())?;
    service.install_embedding_model().await?;
    Ok(LocalEmbeddingStatusResponse {
        ready: service.embedding_ready,
        model: "xberg:preset:multilingual",
    })
}

/// Redacts a possibly sensitive query locally, embeds only its tokenized form,
/// and returns token-only hybrid-search snippets for the renderer.
#[tauri::command(rename = "search-local-documents")]
async fn search_local_documents(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
    request: LocalSearchRequest,
) -> Result<LocalSearchResponse, String> {
    require_main_window(&window)?;
    let service = state.service().await?;
    service
        .as_ref()
        .ok_or_else(|| "LocalFull document service is unavailable".to_owned())?
        .search(request)
        .await
}

#[tauri::command(rename = "load-document")]
async fn load_document(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
    originals: tauri::State<'_, OriginalViewerCommandState>,
    request: LoadDocumentRequest,
) -> Result<DocumentProjectionResponse, String> {
    require_main_window(&window)?;
    let mut service = state.service().await?;
    let (projection, binding) = service
        .as_mut()
        .ok_or_else(|| "LocalFull document service is unavailable".to_owned())?
        .load(&request)?;
    originals.register_original(binding);
    Ok(projection)
}

#[tauri::command(rename = "list-local-documents")]
async fn list_local_documents(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
) -> Result<Vec<LocalDocumentSummary>, String> {
    require_main_window(&window)?;
    let service = state.service().await?;
    Ok(service
        .as_ref()
        .ok_or_else(|| "LocalFull document service is unavailable".to_owned())?
        .list_documents())
}

#[tauri::command(rename = "save-document")]
async fn save_document(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullDocumentState>,
    originals: tauri::State<'_, OriginalViewerCommandState>,
    request: SaveDocumentRequest,
) -> Result<SaveDocumentCommandResponse, String> {
    require_main_window(&window)?;
    let mut service_guard = state.service().await?;
    let service = service_guard
        .as_mut()
        .ok_or_else(|| "LocalFull document service is unavailable".to_owned())?;
    let document_ref = request.document_ref.clone();
    let version_ref = request.version_ref.clone();
    let saved = service.save(request).await?;
    let binding = service.binding_for(&document_ref);
    drop(service_guard);
    let root = state.root.clone();
    let workspace = state.token_workspace.clone();
    let (workspace_revoked, workspace_revocation_error) = match tokio::task::spawn_blocking(
        move || workspace.revoke_saved_version(&root, &document_ref, &version_ref),
    )
    .await
    {
        Ok(Ok(revoked)) => (revoked, None),
        Ok(Err(error)) => (false, Some(error)),
        Err(error) => {
            eprintln!(
                "[token-workspace] save-time revocation worker failed (task={}, cancelled={}, panicked={})",
                error.id(),
                error.is_cancelled(),
                error.is_panic()
            );
            (
                false,
                Some(
                    "Token workspace revocation task failed; retry or remove the copy manually"
                        .to_owned(),
                ),
            )
        }
    };
    originals.register_original(binding?);
    Ok(SaveDocumentCommandResponse {
        saved,
        workspace_revoked,
        workspace_revocation_error,
    })
}

// ── LocalFull email commands ────────────────────────────────────────────────
// Every argument below is an opaque ref or a token-only projection. Absolute
// paths, credentials and raw message/attachment text never enter this layer.

#[derive(Debug, Deserialize)]
struct EmailRefRequest {
    account_ref: String,
}

#[derive(Debug, Deserialize)]
struct EmailMailboxRequest {
    account_ref: String,
    mailbox_ref: String,
}

#[derive(Debug, Deserialize)]
struct EmailSearchRequest {
    account_ref: String,
    query: String,
}

#[derive(Debug, Deserialize)]
struct EmailMessageRequest {
    message_ref: String,
}

#[derive(Debug, Deserialize)]
struct EmailOpenRequest {
    capability_ref: String,
    message_ref: String,
    token: String,
}

#[tauri::command(rename = "email-accounts")]
async fn email_accounts(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullEmailState>,
) -> std::result::Result<Vec<AccountProjection>, NativeEmailError> {
    require_main_window(&window).map_err(|_| NativeEmailError::Unauthorized)?;
    let service = state
        .service()
        .await
        .map_err(|_| NativeEmailError::Unavailable)?;
    Ok(service
        .as_ref()
        .ok_or(NativeEmailError::Unavailable)?
        .accounts()
        .await)
}

#[tauri::command(rename = "email-mailboxes")]
async fn email_mailboxes(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullEmailState>,
    request: EmailRefRequest,
) -> std::result::Result<Vec<MailboxProjection>, NativeEmailError> {
    require_main_window(&window).map_err(|_| NativeEmailError::Unauthorized)?;
    let service = state
        .service()
        .await
        .map_err(|_| NativeEmailError::Unavailable)?;
    service
        .as_ref()
        .ok_or(NativeEmailError::Unavailable)?
        .list_mailboxes(&request.account_ref)
        .await
}

#[tauri::command(rename = "email-messages")]
async fn email_messages(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullEmailState>,
    request: EmailMailboxRequest,
) -> std::result::Result<Vec<MessageProjection>, NativeEmailError> {
    require_main_window(&window).map_err(|_| NativeEmailError::Unauthorized)?;
    let service = state
        .service()
        .await
        .map_err(|_| NativeEmailError::Unavailable)?;
    service
        .as_ref()
        .ok_or(NativeEmailError::Unavailable)?
        .list_messages(&request.account_ref, &request.mailbox_ref)
        .await
}

#[tauri::command(rename = "email-ingest")]
async fn email_ingest(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullEmailState>,
    request: EmailMailboxRequest,
) -> std::result::Result<JobProjection, NativeEmailError> {
    require_main_window(&window).map_err(|_| NativeEmailError::Unauthorized)?;
    let service = state
        .service()
        .await
        .map_err(|_| NativeEmailError::Unavailable)?;
    service
        .as_ref()
        .ok_or(NativeEmailError::Unavailable)?
        .ingest(&request.account_ref, &request.mailbox_ref)
        .await
}

#[tauri::command(rename = "email-search")]
async fn email_search(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullEmailState>,
    request: EmailSearchRequest,
) -> std::result::Result<Vec<EmailSearchHit>, NativeEmailError> {
    require_main_window(&window).map_err(|_| NativeEmailError::Unauthorized)?;
    let service = state
        .service()
        .await
        .map_err(|_| NativeEmailError::Unavailable)?;
    service
        .as_ref()
        .ok_or(NativeEmailError::Unavailable)?
        .search(&request.account_ref, &request.query)
        .await
}

/// A capability is minted for the calling window; the renderer cannot mint one
/// for another window or message.
#[tauri::command(rename = "email-authorize-message")]
async fn email_authorize_message(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullEmailState>,
    request: EmailMessageRequest,
) -> std::result::Result<ViewerCapabilityProjection, NativeEmailError> {
    if window.label() != MAIN_WINDOW_LABEL && !window.label().starts_with("local-viewer-") {
        return Err(NativeEmailError::Unauthorized);
    }
    let service = state
        .service()
        .await
        .map_err(|_| NativeEmailError::Unavailable)?;
    // Bind to the calling window itself, never to a renderer-supplied label.
    service
        .as_ref()
        .ok_or(NativeEmailError::Unavailable)?
        .authorize_message_view(&request.message_ref, window.label())
        .await
}

/// Reveal + open may only be invoked from a native viewer window. The returned
/// value contains no plaintext, no path and no message text.
#[tauri::command(rename = "email-open-original")]
async fn email_open_original(
    window: WebviewWindow,
    state: tauri::State<'_, LocalFullEmailState>,
    request: EmailOpenRequest,
) -> std::result::Result<ViewerOpenResponse, NativeEmailError> {
    require_viewer_window(&window).map_err(|_| NativeEmailError::Unauthorized)?;
    let service = state
        .service()
        .await
        .map_err(|_| NativeEmailError::Unavailable)?;
    service
        .as_ref()
        .ok_or(NativeEmailError::Unavailable)?
        .reveal_and_open(
            &request.capability_ref,
            &request.message_ref,
            window.label(),
            &request.token,
        )
        .await
}

// ── TeamOnPremise email commands ────────────────────────────────────────────
// Every argument is a typed, opaque-ref DTO. The renderer never supplies a
// base URL, a token, a filesystem path, a broker command or raw message text.

#[tauri::command(rename = "team-email-sources")]
async fn team_email_sources(
    window: WebviewWindow,
    state: tauri::State<'_, TeamEmailState>,
) -> std::result::Result<TeamSourcesResponse, TeamEmailError> {
    require_main_window(&window).map_err(|_| TeamEmailError::Forbidden)?;
    state.client()?.sources().await
}

#[tauri::command(rename = "team-email-ingest")]
async fn team_email_ingest(
    window: WebviewWindow,
    state: tauri::State<'_, TeamEmailState>,
    request: TeamIngestRequest,
) -> std::result::Result<TeamAcceptedJob, TeamEmailError> {
    require_main_window(&window).map_err(|_| TeamEmailError::Forbidden)?;
    state.client()?.ingest_async(&request).await
}

#[tauri::command(rename = "team-email-job")]
async fn team_email_job(
    window: WebviewWindow,
    state: tauri::State<'_, TeamEmailState>,
    request: TeamJobRequest,
) -> std::result::Result<TeamJobStatusDto, TeamEmailError> {
    require_main_window(&window).map_err(|_| TeamEmailError::Forbidden)?;
    request.validate()?;
    let job_id = request.job_id.clone();
    state.client()?.job(&job_id).await
}

#[tauri::command(rename = "team-email-job-result")]
async fn team_email_job_result(
    window: WebviewWindow,
    state: tauri::State<'_, TeamEmailState>,
    request: TeamJobRequest,
) -> std::result::Result<TeamJobStatusDto, TeamEmailError> {
    require_main_window(&window).map_err(|_| TeamEmailError::Forbidden)?;
    request.validate()?;
    let job_id = request.job_id.clone();
    state
        .client()?
        .wait_for_job(&job_id, 60, Duration::from_millis(500))
        .await
}

#[tauri::command(rename = "team-email-search")]
async fn team_email_search(
    window: WebviewWindow,
    state: tauri::State<'_, TeamEmailState>,
    request: TeamSearchRequest,
) -> std::result::Result<TeamSearchResponse, TeamEmailError> {
    require_main_window(&window).map_err(|_| TeamEmailError::Forbidden)?;
    state.client()?.search(&request).await
}

#[tauri::command(rename = "team-viewer-capability")]
async fn team_viewer_capability(
    window: WebviewWindow,
    state: tauri::State<'_, TeamEmailState>,
    request: TeamViewerCapabilityRequest,
) -> std::result::Result<TeamViewerCapabilityDto, TeamEmailError> {
    require_main_window(&window).map_err(|_| TeamEmailError::Forbidden)?;
    state.client()?.issue_capability(&request).await
}

#[tauri::command(rename = "team-viewer-reveal")]
async fn team_viewer_reveal(
    window: WebviewWindow,
    state: tauri::State<'_, TeamEmailState>,
    request: TeamViewerActionRequest,
) -> std::result::Result<TeamViewerRevealResultDto, TeamEmailError> {
    require_main_window(&window).map_err(|_| TeamEmailError::Forbidden)?;
    state.client()?.reveal(&request).await
}

#[tauri::command(rename = "team-viewer-open")]
async fn team_viewer_open(
    window: WebviewWindow,
    state: tauri::State<'_, TeamEmailState>,
    request: TeamViewerActionRequest,
) -> std::result::Result<TeamViewerProjectionDto, TeamEmailError> {
    require_main_window(&window).map_err(|_| TeamEmailError::Forbidden)?;
    state.client()?.open(&request).await
}

#[tauri::command(rename = "team-viewer-audit")]
async fn team_viewer_audit(
    window: WebviewWindow,
    state: tauri::State<'_, TeamEmailState>,
) -> std::result::Result<TeamAuditResponse, TeamEmailError> {
    require_main_window(&window).map_err(|_| TeamEmailError::Forbidden)?;
    state.client()?.audit().await
}

#[cfg(all(
    not(test),
    any(
        all(
            target_os = "macos",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_os = "windows",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )
))]
fn configure_bundled_onnxruntime(app: &tauri::App) -> Result<(), String> {
    let resource_dir = app.path().resource_dir().map_err(|error| {
        format!(
            "Could not resolve the application resource directory for bundled ONNX Runtime: {error}. Reinstall the desktop application or run it from a supported Tauri bundle."
        )
    })?;
    let library = resource_dir
        .join("resources/onnxruntime")
        .join(ONNXRUNTIME_RESOURCE_TARGET)
        .join("lib")
        .join(ONNXRUNTIME_LIBRARY_FILE);
    let metadata = std::fs::metadata(&library).map_err(|error| {
        format!(
            "Could not inspect the bundled ONNX Runtime library at {}: {error}. Reinstall the application with its platform ONNX Runtime resource, or rebuild the bundle for this platform.",
            library.display()
        )
    })?;
    if !metadata.is_file() {
        return Err(format!(
            "Bundled ONNX Runtime library is missing or unreadable at {}. Reinstall the application with its platform ONNX Runtime resource, or rebuild the bundle for this platform.",
            library.display()
        ));
    }
    // This runs during Tauri setup, before any local model is initialized.
    env::set_var("ORT_DYLIB_PATH", library);
    Ok(())
}

#[cfg(all(
    not(test),
    not(any(
        all(
            target_os = "macos",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_os = "windows",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    ))
))]
fn configure_bundled_onnxruntime(_app: &tauri::App) -> Result<(), String> {
    Err(format!(
        "Bundled ONNX Runtime is unsupported on {}-{}. Install a build targeting a supported desktop platform (macOS, Linux, or Windows on x86_64 or aarch64).",
        std::env::consts::OS,
        std::env::consts::ARCH
    ))
}

#[cfg(not(test))]
fn main() {
    tauri::Builder::default()
        .setup(|app| {
            configure_bundled_onnxruntime(app)?;
            configure_bundled_tessdata(app)?;
            let app_data_dir = app
                .path()
                .app_local_data_dir()
                .map_err(|_| "LocalFull storage path is unavailable")?;
            // Initialize vault key and integration
            let vault_key = VaultKeyResolver::load_or_create(&app_data_dir)
                .map_err(|e| format!("Failed to load or create vault key: {e}"))?;
            let vault = Arc::new(tokio::sync::Mutex::new(
                VaultIntegration::open_local(
                    &app_data_dir,
                    vault_key,
                    "local-full".to_string(),
                    LOCAL_AUDIT_CONFIG_HASH.to_string(),
                    VaultLimits::default(),
                )
                .map_err(|e| format!("Failed to open vault: {e}"))?,
            ));

            let (provider_state, viewer_state) =
                ProviderCommandState::runtime_with_viewer(Some(&app_data_dir));
            app.manage(provider_state);
            let audit_store = app
                .path()
                .app_local_data_dir()
                .ok()
                .and_then(|root| {
                    FileAuditStore::open(
                        root.join("audit"),
                        NodeId::default(),
                        LOCAL_AUDIT_CONFIG_HASH,
                    )
                    .ok()
                })
                .map(|store| Arc::new(store) as Arc<dyn AuditStore>);
            let viewer_state = match &audit_store {
                Some(store) => viewer_state.with_audit_store(Arc::clone(store)),
                None => viewer_state,
            };
            app.manage(viewer_state);
            app.manage(LocalFullDocumentState::new(
                app_data_dir.clone(),
                audit_store.as_ref().map(Arc::clone),
                Some(vault.clone()),
            ));
            app.manage(LocalDossierState::default());
            // Email shares the document runtime's facade, resolver, RAG store
            // and audit store; it is not a second PII authority (P0.5).
            app.manage(LocalFullEmailState::new(
                app_data_dir,
                audit_store.as_ref().map(Arc::clone),
            ));
            // The TeamOnPremise client is built once, from host config only. It is
            // absent (commands fail closed) unless this is a TeamOnPremise install.
            app.manage(TeamEmailState::new(team_email_client_from_environment()));
            if let Some(store) = audit_store {
                app.manage(OriginalViewerCommandState::native(store, vault));
            } else {
                app.manage(OriginalViewerCommandState::fail_closed());
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            open_original,
            stream_claude,
            stream_codex,
            open_local_viewer,
            local_viewer_content,
            reveal_local_token,
            pseudonymize_selection,
            local_pii_status,
            rotate_local_pseudonym_key,
            pseudonym_key_rotation_supported,
            restore_local_pseudonym_key_backup,
            pick_document,
            pick_local_dossier,
            ingest_dossier_entry,
            publish_tokenized_workspace,
            get_tokenized_workspace,
            revoke_tokenized_workspace,
            install_local_rag_model,
            search_local_documents,
            load_document,
            list_local_documents,
            save_document,
            email_accounts,
            email_mailboxes,
            email_messages,
            email_ingest,
            email_search,
            email_authorize_message,
            email_open_original,
            team_email_sources,
            team_email_ingest,
            team_email_job,
            team_email_job_result,
            team_email_search,
            team_viewer_capability,
            team_viewer_reveal,
            team_viewer_open,
            team_viewer_audit
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Hacienda Secrecy Client");
}

#[cfg(test)]
fn main() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use xberg::text::ner::NerBackend;
    use xberg::types::entity::{Entity, EntityCategory};
    use xberg::Result as XbergResult;

    struct InjectedNerBackend;

    #[async_trait::async_trait]
    impl NerBackend for InjectedNerBackend {
        async fn detect(
            &self,
            _text: &str,
            _categories: &[EntityCategory],
        ) -> XbergResult<Vec<Entity>> {
            Ok(Vec::new())
        }
    }

    struct RecordingProviderTransport {
        outbound: Arc<Mutex<Option<RedactedProviderRequest>>>,
        response_text: String,
    }

    impl ProviderTransport for RecordingProviderTransport {
        fn stream(
            &mut self,
            request: &RedactedProviderRequest,
        ) -> Result<ProviderResponse, TransportError> {
            *self.outbound.lock().map_err(|_| TransportError::Failed)? = Some(request.clone());
            let chunk = ProviderStreamChunk {
                conversation_id: request.conversation_id.clone(),
                context_id: request.context_id.clone(),
                sequence: 0,
                content: TokenizedText::new(self.response_text.clone(), Vec::new()),
            };
            Ok(match request.provider {
                ProviderKind::ClaudeDesktop => {
                    ProviderResponse::ClaudeDesktop(ClaudeDesktopResponse {
                        conversation_id: request.conversation_id.clone(),
                        context_id: request.context_id.clone(),
                        chunks: vec![chunk],
                    })
                }
                ProviderKind::Codex => ProviderResponse::Codex(CodexResponse {
                    conversation_id: request.conversation_id.clone(),
                    context_id: request.context_id.clone(),
                    chunks: vec![chunk],
                }),
            })
        }
    }

    #[derive(Default)]
    struct TestKeyStore(Mutex<Option<[u8; hacienda_core::redaction::KEY_BYTES]>>);

    impl LocalPseudonymKeyStore for TestKeyStore {
        fn load_or_create(&self) -> Result<LocalPseudonymKeySet, VaultError> {
            let mut stored = self.0.lock().map_err(|_| VaultError::Locked)?;
            let key = stored.get_or_insert([7_u8; hacienda_core::redaction::KEY_BYTES]);
            Ok(LocalPseudonymKeySet::legacy(Zeroizing::new(*key)))
        }
    }

    fn local_installation() -> InstallationConfig {
        InstallationConfig::LocalFull(hacienda_client_core::LocalFullConfig {
            client: hacienda_client_core::ClientSurface::LocalTauri,
            trust_boundary: hacienda_client_core::TrustBoundary::LocalProcess,
            hacienda: Some(hacienda_client_core::ServiceEndpoint::new(
                "http://127.0.0.1:8001",
            )),
            xberg: Some(hacienda_client_core::ServiceEndpoint::new(
                "http://localhost:8002",
            )),
            gateway: Some(GatewayConfig::Local {
                id: hacienda_client_core::GatewayId("local-gateway".into()),
                endpoint: hacienda_client_core::ServiceEndpoint::new("http://127.0.0.1:8000"),
            }),
            storage: hacienda_client_core::LocalStorageTopology {
                vault: Some(hacienda_client_core::EncryptedLocalVault {
                    id: hacienda_client_core::VaultId("local-vault".into()),
                    path: hacienda_client_core::StoragePath("./vault".into()),
                    key_reference: SecretReference("env:LOCAL_VAULT_KEY".into()),
                }),
                lancedb: hacienda_client_core::LanceDbTopology::LocalEmbedded {
                    path: hacienda_client_core::StoragePath("./lancedb".into()),
                },
            },
            provider_route: hacienda_client_core::ProviderRoute::RedactedViaGateway {
                gateway: hacienda_client_core::GatewayId("local-gateway".into()),
            },
        })
    }

    fn team_installation() -> InstallationConfig {
        InstallationConfig::TeamOnPremise(hacienda_client_core::TeamOnPremiseConfig {
            client: hacienda_client_core::ClientSurface::LightTauri,
            trust_boundary: hacienda_client_core::TrustBoundary::AuthenticatedTenantGateway,
            gateway: Some(GatewayConfig::AuthenticatedTenantScoped {
                id: hacienda_client_core::GatewayId("team-gateway".into()),
                endpoint: hacienda_client_core::ServiceEndpoint::new(
                    "https://hacienda.example.test/gateway",
                ),
                engine: hacienda_client_core::ServiceEndpoint::new(
                    "https://hacienda.example.test/engine",
                ),
                authentication: SecretReference("oidc:client-session".into()),
                tenant_scope: Some(hacienda_client_core::TenantScope("tenant-a".into())),
            }),
            storage: hacienda_client_core::TeamStorageTopology {
                lancedb: hacienda_client_core::LanceDbTopology::ServerTokenOnly {
                    control_plane: hacienda_client_core::ServiceEndpoint::new(
                        "https://hacienda.example.test/lancedb",
                    ),
                    token_reference: SecretReference("control-plane:lancedb".into()),
                    tenant_scope: Some(hacienda_client_core::TenantScope("tenant-a".into())),
                },
            },
            provider_route: hacienda_client_core::ProviderRoute::RedactedViaGateway {
                gateway: hacienda_client_core::GatewayId("team-gateway".into()),
            },
            tenant_scope: Some(hacienda_client_core::TenantScope("tenant-a".into())),
        })
    }

    #[test]
    fn selects_valid_local_full_loopback_gateway_endpoint() {
        let gateway = provider_gateway_for_installation(&local_installation())
            .expect("valid LocalFull gateway");
        assert_eq!(gateway.endpoint, "http://127.0.0.1:8000");
        assert!(gateway.authentication.is_none());
    }

    #[test]
    fn selects_valid_team_on_premise_https_gateway_and_authentication_reference() {
        let gateway = provider_gateway_for_installation(&team_installation())
            .expect("valid TeamOnPremise gateway");
        assert_eq!(gateway.endpoint, "https://hacienda.example.test/gateway");
        assert_eq!(
            secret_reference_environment_name(
                gateway
                    .authentication
                    .as_ref()
                    .expect("authentication reference"),
            )
            .expect("environment name"),
            "HACIENDA_CREDENTIAL_OIDC_CLIENT_SESSION"
        );
    }

    #[test]
    fn rejects_invalid_profiles_before_gateway_selection() {
        let mut local = local_installation();
        if let InstallationConfig::LocalFull(config) = &mut local {
            config.provider_route = hacienda_client_core::ProviderRoute::DirectUnredacted {
                endpoint: hacienda_client_core::ServiceEndpoint::new(
                    "https://provider.example.test",
                ),
            };
        }
        assert!(provider_gateway_for_installation(&local).is_err());

        let mut team = team_installation();
        if let InstallationConfig::TeamOnPremise(config) = &mut team {
            config.storage.lancedb = hacienda_client_core::LanceDbTopology::DirectClient {
                endpoint: hacienda_client_core::ServiceEndpoint::new(
                    "https://lancedb.example.test",
                ),
            };
        }
        assert!(provider_gateway_for_installation(&team).is_err());
    }

    fn open_viewer_request(tokenized: TokenizedText) -> OpenLocalViewerRequest {
        OpenLocalViewerRequest {
            references: tokenized.references.clone(),
            tokenized,
        }
    }

    fn audited_viewer(redactor: Option<Arc<HaciendaLocalRedactor>>) -> LocalViewerState {
        LocalViewerState::new(redactor).with_audit_store(Arc::new(
            hacienda_core::audit::InMemoryAuditStore::new(LOCAL_AUDIT_CONFIG_HASH),
        ))
    }

    #[test]
    fn local_full_emits_stable_reversible_hacienda_tokens_across_reopen() {
        let store = Arc::new(TestKeyStore::default());
        let first = HaciendaLocalRedactor::from_key_store(store.clone()).expect("vault opens");
        let output = first
            .redact_text("Contact alice@example.com")
            .expect("redacts");
        assert!(output.text.contains("[EMAIL:local:"), "{}", output.text);
        assert!(!output.text.contains("alice@example.com"));
        let token = output.references[0].token.clone();

        let reopened = HaciendaLocalRedactor::from_key_store(store).expect("vault reopens");
        let again = reopened
            .redact_text("Contact alice@example.com")
            .expect("redacts");
        assert_eq!(again.references[0].token, token);
        let redactor = Arc::new(reopened);
        let audit_store = Arc::new(hacienda_core::audit::InMemoryAuditStore::new(
            LOCAL_AUDIT_CONFIG_HASH,
        ));
        let viewer =
            LocalViewerState::new(Some(redactor.clone())).with_audit_store(audit_store.clone());
        let label = viewer
            .open_session("main", open_viewer_request(again))
            .expect("main window opens viewer");
        assert!(matches!(
            futures::executor::block_on(viewer.reveal_for_viewer("main", &token)),
            Err(ViewerCommandError::Unauthorized)
        ));
        let revealed = futures::executor::block_on(viewer.reveal_for_viewer(&label, &token))
            .expect("viewer reveals");
        assert_eq!(&*revealed, "alice@example.com");
        assert!(matches!(
            futures::executor::block_on(viewer.reveal_for_viewer(&label, &token)),
            Err(ViewerCommandError::Replayed)
        ));
        let audit = futures::executor::block_on(audit_store.entries(&TenantId::new("local-full")))
            .expect("persistent reveal audit");
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].action, RedactionAction::Reveal);
        assert_eq!(audit[0].category, "EMAIL");
        assert_eq!(
            audit[0].span_hash,
            blake3::hash(b"alice@example.com").to_hex().to_string()
        );
    }

    #[test]
    fn viewer_session_rejects_main_expiry_replay_and_foreign_tokens() {
        let redactor = Arc::new(
            HaciendaLocalRedactor::from_key_store(Arc::new(TestKeyStore::default()))
                .expect("vault opens"),
        );
        let viewer = audited_viewer(Some(redactor.clone()));
        let first = redactor
            .redact_text("alice@example.com")
            .expect("tokenizes");
        let token = first.references[0].token.clone();
        assert_eq!(
            viewer.open_session("other-window", open_viewer_request(first.clone())),
            Err(ViewerCommandError::Unauthorized)
        );

        let expired_label = viewer
            .open_expired_session_for_test(open_viewer_request(first.clone()))
            .expect("expired test session");
        assert!(matches!(
            futures::executor::block_on(viewer.reveal_for_viewer(&expired_label, &token)),
            Err(ViewerCommandError::Expired)
        ));

        let label = viewer
            .open_session("main", open_viewer_request(first))
            .expect("main opens viewer");
        let foreign = redactor
            .redact_text("bob@example.com")
            .expect("tokenizes foreign value")
            .references[0]
            .token
            .clone();
        assert!(matches!(
            futures::executor::block_on(viewer.reveal_for_viewer(&label, &foreign)),
            Err(ViewerCommandError::TokenNotInSession)
        ));
        assert!(futures::executor::block_on(viewer.reveal_for_viewer(&label, &token)).is_ok());
        assert!(matches!(
            futures::executor::block_on(viewer.reveal_for_viewer(&label, &token)),
            Err(ViewerCommandError::Replayed)
        ));
    }

    #[test]
    fn manual_custom_pii_returns_only_a_reversible_token() {
        let redactor = Arc::new(
            HaciendaLocalRedactor::from_key_store(Arc::new(TestKeyStore::default()))
                .expect("vault opens"),
        );
        let viewer = audited_viewer(Some(redactor));
        let tokenized =
            futures::executor::block_on(viewer.pseudonymize_selection(ManualPseudonymRequest {
                category: "custom:project_code".into(),
                value: "Project-Z9".into(),
            }))
            .expect("manual pseudonymization");
        let serialized = serde_json::to_string(&tokenized).expect("serialize tokenized output");
        assert!(tokenized.text.starts_with("[PROJECT_CODE:local:"));
        assert!(!serialized.contains("Project-Z9"));
        let audit_entries = futures::executor::block_on(
            viewer
                .audit_store
                .as_ref()
                .expect("audit store")
                .entries(&viewer.audit_tenant),
        )
        .expect("manual action is audited");
        assert_eq!(audit_entries.len(), 1);
        assert_eq!(audit_entries[0].source, EntitySource::Manual);
        assert_eq!(audit_entries[0].action, RedactionAction::Pseudonymize);
        let serialized_audit = serde_json::to_string(&audit_entries).expect("serialize audit");
        assert!(!serialized_audit.contains("Project-Z9"));
        assert!(serialized_audit.contains(&blake3::hash(b"Project-Z9").to_hex().to_string()));

        let label = viewer
            .open_session("main", open_viewer_request(tokenized.clone()))
            .expect("viewer session");
        assert_eq!(
            &*futures::executor::block_on(
                viewer.reveal_for_viewer(&label, &tokenized.references[0].token),
            )
            .expect("authorized reveal"),
            "project-z9"
        );
    }

    #[test]
    fn missing_or_locked_vault_fails_closed() {
        struct LockedKeyStore;
        impl LocalPseudonymKeyStore for LockedKeyStore {
            fn load_or_create(&self) -> Result<LocalPseudonymKeySet, VaultError> {
                Err(VaultError::Locked)
            }
        }
        assert!(HaciendaLocalRedactor::from_key_store(Arc::new(LockedKeyStore)).is_err());
    }

    fn test_model_dir(name: &str) -> PathBuf {
        let path = env::temp_dir().join(format!(
            "hacienda-secrecy-client-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).expect("test model directory");
        path
    }

    #[cfg(feature = "ner-candle")]
    #[test]
    #[ignore = "loads the pinned GLiNER2 checkpoint; set HACIENDA_NER_MODEL_DIR"]
    fn pinned_gliner2_model_redacts_claude_codex_requests_and_responses() {
        let model_dir = env::var_os(NER_MODEL_DIR_ENV)
            .map(PathBuf::from)
            .expect("HACIENDA_NER_MODEL_DIR must point to the installed checkpoint");
        let redactor = HaciendaLocalRedactor::from_key_store_with_runtime(
            Arc::new(TestKeyStore::default()),
            &model_dir,
            validate_ner_model_assets,
            |config, pseudonymiser| PiiPipeline::with_pseudonymiser(config, Some(pseudonymiser)),
        )
        .expect("load and validate the pinned Candle GLiNER2 model");
        let redactor = Arc::new(redactor);
        let viewer = LocalViewerState::new(Some(Arc::clone(&redactor)));
        let model_ready_without_gateway = viewer.pii_status(false);
        assert!(!model_ready_without_gateway.provider_send_enabled);
        assert_eq!(model_ready_without_gateway.detector, "local_model");
        let configured_provider_status = viewer.pii_status(true);
        assert!(configured_provider_status.provider_send_enabled);
        assert_eq!(configured_provider_status.detector, "local_model");

        let prompt = "Maître Élodie Martin travaille à Paris pour le dossier.";
        let context = vec![hacienda_client_core::PromptContext::new(
            "Dossier Élodie Martin",
            "Élodie Martin vit à Paris ; contact elodie.martin@example.fr",
        )];
        let requests = [
            ProviderRequest::ClaudeDesktop(
                ClaudeDesktopRequest::new(
                    hacienda_client_core::ConversationId::new("model-smoke-claude"),
                    hacienda_client_core::ContextId::new("model-smoke-context-claude"),
                    prompt,
                )
                .with_context(context.clone()),
            ),
            ProviderRequest::Codex(
                CodexRequest::new(
                    hacienda_client_core::ConversationId::new("model-smoke-codex"),
                    hacienda_client_core::ContextId::new("model-smoke-context-codex"),
                    prompt,
                )
                .with_context(context),
            ),
        ];

        for request in requests {
            let outbound = Arc::new(Mutex::new(None));
            let state = ProviderCommandState::new(
                RecordingProviderTransport {
                    outbound: Arc::clone(&outbound),
                    response_text: "Élodie Martin replied from elodie.martin@example.fr in Paris."
                        .into(),
                },
                Some(SharedHaciendaRedactor(Arc::clone(&redactor))),
            )
            .with_complete_pii_detector();
            assert!(
                viewer
                    .pii_status(state.pii_detection_ready)
                    .provider_send_enabled
            );
            let response = state
                .stream(&request)
                .expect("run the model-backed request/response provider path");
            let outbound = outbound
                .lock()
                .expect("recorded outbound request lock")
                .clone()
                .expect("provider transport received a request");
            assert_eq!(outbound.provider, request.provider());

            let provider_payload =
                serde_json::to_string(&outbound).expect("serialize redacted provider DTO");
            assert!(
                provider_payload.contains("[PERSON:local:"),
                "{provider_payload}"
            );
            assert!(
                // The pinned model currently classifies this French city as ADDRESS.
                provider_payload.contains("[ADDRESS:local:"),
                "{provider_payload}"
            );
            assert!(
                provider_payload.contains("[EMAIL:local:"),
                "{provider_payload}"
            );
            for plaintext in ["Élodie Martin", "Paris", "elodie.martin@example.fr"] {
                assert!(!provider_payload.contains(plaintext), "{provider_payload}");
            }
            let person_token = outbound
                .prompt
                .references
                .iter()
                .find(|reference| reference.class == "PERSON")
                .expect("model emits a person token in the prompt")
                .token
                .clone();

            let chunks = match response {
                ProviderResponse::ClaudeDesktop(response) => response.chunks,
                ProviderResponse::Codex(response) => response.chunks,
            };
            let reply = chunks
                .iter()
                .map(|chunk| chunk.content.text.as_str())
                .collect::<Vec<_>>()
                .join("");
            assert!(reply.contains("[PERSON:local:"), "{reply}");
            assert!(reply.contains(&person_token), "{reply}");
            assert!(reply.contains("[EMAIL:local:"), "{reply}");
            assert!(reply.contains("[ADDRESS:local:"), "{reply}");
            assert!(!reply.contains("Élodie Martin"), "{reply}");
            assert!(!reply.contains("elodie.martin@example.fr"), "{reply}");
            assert!(!reply.contains("Paris"), "{reply}");
        }
    }

    #[test]
    fn missing_model_fails_closed_before_detector_initialization() {
        let missing = env::temp_dir().join(format!(
            "hacienda-secrecy-client-missing-{}",
            uuid::Uuid::new_v4()
        ));
        let result = HaciendaLocalRedactor::from_key_store_with_runtime(
            Arc::new(TestKeyStore::default()),
            &missing,
            validate_ner_model_assets,
            |_config, _pseudonymiser| panic!("detector loader must not run"),
        );
        assert!(result.is_err());
    }

    #[test]
    fn verification_failure_retains_model_dir_and_verifier_context() {
        use std::error::Error as _;

        let model_dir = test_model_dir("verification-context");
        // The pinned fastino entry expects a 252-byte config.json with a fixed
        // digest. Wrong bytes make `verify_dir` fail before any detector loads.
        std::fs::write(model_dir.join("config.json"), b"tampered").expect("tampered config");

        let err = validate_ner_model_assets(&model_dir)
            .expect_err("a tampered pinned asset must fail validation");
        let detail = err.to_string();
        match &err {
            NerModelError::VerificationFailed {
                model_id,
                model_dir: reported_dir,
                source,
            } => {
                assert_eq!(*model_id, PINNED_NER_MODEL_ID);
                assert_eq!(reported_dir, &model_dir);
                assert!(detail.contains(PINNED_NER_MODEL_ID), "{detail}");
                assert!(
                    detail.contains(&model_dir.display().to_string()),
                    "{detail}"
                );
                assert!(err.source().is_some(), "the verifier error stays reachable");
                let source_detail = source.to_string();
                assert!(source_detail.contains("config.json"), "{source_detail}");
                assert!(source_detail.contains("re-download"), "{source_detail}");
            }
            other => panic!("expected a contextual verification error, got {other:?}"),
        }

        // Host callers still collapse this to the same generic, content-free
        // rejection; the detail never reaches the UI.
        let rejected = HaciendaLocalRedactor::from_key_store_with_runtime(
            Arc::new(TestKeyStore::default()),
            &model_dir,
            validate_ner_model_assets,
            |_config, _pseudonymiser| panic!("detector loader must not run"),
        )
        .err()
        .expect("verification must fail closed");
        assert!(!rejected.to_string().contains("config.json"));

        let _ = std::fs::remove_dir_all(&model_dir);
    }

    #[test]
    fn incompatible_boundary_model_fails_closed() {
        let model_dir = test_model_dir("boundary");
        std::fs::write(
            model_dir.join("config.json"),
            br#"{"model_type":"gliner2.5","counting_layer":"boundary"}"#,
        )
        .expect("incompatible config");
        let result = HaciendaLocalRedactor::from_key_store_with_runtime(
            Arc::new(TestKeyStore::default()),
            &model_dir,
            validate_ner_model_architecture,
            |_config, _pseudonymiser| panic!("detector loader must not run"),
        );
        let _ = std::fs::remove_dir_all(&model_dir);
        assert!(result.is_err());
    }

    #[test]
    fn local_model_status_requires_a_configured_provider_to_enable_send() {
        let model_dir = test_model_dir("ready");
        let redactor = HaciendaLocalRedactor::from_key_store_with_runtime(
            Arc::new(TestKeyStore::default()),
            &model_dir,
            |_| Ok(()),
            |config, pseudonymiser| {
                PiiPipeline::with_detector_and_pseudonymiser(
                    config,
                    Some(hacienda_core::pii::NerDetector::new(Arc::new(
                        InjectedNerBackend,
                    ))),
                    Some(pseudonymiser),
                )
            },
        )
        .expect("injected detector loader");
        let viewer = LocalViewerState::new(Some(Arc::new(redactor)));
        let _ = std::fs::remove_dir_all(&model_dir);
        let model_only = viewer.pii_status(false);
        assert!(!model_only.provider_send_enabled);
        assert_eq!(model_only.detector, "local_model");

        let configured_gateway = viewer.pii_status(true);
        assert!(configured_gateway.provider_send_enabled);
        assert_eq!(configured_gateway.detector, "local_model");
    }

    #[test]
    fn provider_request_contains_tokens_but_not_plaintext() {
        let redactor = HaciendaLocalRedactor::from_key_store(Arc::new(TestKeyStore::default()))
            .expect("vault opens");
        let safe = redactor
            .redact(&ProviderRequest::ClaudeDesktop(ClaudeDesktopRequest {
                conversation_id: hacienda_client_core::ConversationId::new("conversation-1"),
                context_id: hacienda_client_core::ContextId::new("context-1"),
                prompt: "Email alice@example.com".into(),
                context: vec![hacienda_client_core::PromptContext::new(
                    "Owner alice@example.com",
                    "Contact alice@example.com",
                )],
            }))
            .expect("redacts provider request");
        let payload = serde_json::to_string(&safe).expect("serializes provider payload");
        assert!(payload.contains("[EMAIL:local:"), "{payload}");
        assert!(!payload.contains("alice@example.com"), "{payload}");
    }

    #[test]
    fn regex_only_detector_cannot_authorize_provider_send() {
        let redactor = Arc::new(
            HaciendaLocalRedactor::from_key_store(Arc::new(TestKeyStore::default()))
                .expect("vault opens"),
        );
        let status = LocalViewerState::new(Some(redactor.clone())).pii_status(true);
        assert!(!status.provider_send_enabled);
        assert_eq!(status.detector, "regex_only");
        let state =
            ProviderCommandState::new(FailClosedTransport, Some(SharedHaciendaRedactor(redactor)));
        let request = ProviderRequest::ClaudeDesktop(ClaudeDesktopRequest::new(
            hacienda_client_core::ConversationId::new("conversation-1"),
            hacienda_client_core::ContextId::new("context-1"),
            "safe-looking text",
        ));
        assert!(matches!(
            state.stream(&request),
            Err(ClientError::RedactionUnavailable)
        ));
    }

    struct RecordingOpener(Mutex<Option<PathBuf>>);

    impl DesktopOpener for RecordingOpener {
        fn open(&self, path: &Path) -> Result<(), ()> {
            *self.0.lock().expect("opener lock") = Some(path.to_path_buf());
            Ok(())
        }
    }

    struct FailingOpener;

    impl DesktopOpener for FailingOpener {
        fn open(&self, _path: &Path) -> Result<(), ()> {
            Err(())
        }
    }

    fn request() -> OpenOriginalRequest {
        OpenOriginalRequest {
            document_ref: "doc-opaque".into(),
            version_ref: "version-opaque".into(),
            original_ref: "original-opaque".into(),
            viewer_ref: "viewer-opaque".into(),
            capability_ref: "capability-opaque".into(),
        }
    }

    #[test]
    fn fail_closed_runtime_never_opens_or_returns_a_path() {
        let state = OriginalViewerCommandState::fail_closed();
        let error = state.adapter.open_original(&request()).unwrap_err();
        assert_eq!(error, OriginalViewerError::Unavailable);
        assert!(!error.to_string().contains('/'));
    }

    #[test]
    fn native_viewer_requires_exact_document_version_and_capability_binding() {
        let opener = Arc::new(RecordingOpener(Mutex::new(None)));
        let viewer = NativeOriginalViewer::with_reader(
            opener.clone(),
            Arc::new(|_| Ok(Zeroizing::new(b"%PDF-1.7\nsynthetic PII".to_vec()))),
        );
        viewer.register(OriginalBinding::from(&request()));

        let mut wrong_version = request();
        wrong_version.version_ref = "version-other".into();
        assert_eq!(
            viewer.open_original(&wrong_version),
            Err(OriginalViewerError::Unauthorized)
        );

        viewer.open_original(&request()).expect("authorized open");
        let opened_path = opener
            .0
            .lock()
            .expect("opener lock")
            .clone()
            .expect("opener received a temporary file");
        assert_ne!(
            opened_path,
            std::env::temp_dir().join("hacienda-original-viewer-test.txt")
        );
        assert_eq!(
            opened_path.extension().and_then(|ext| ext.to_str()),
            Some("pdf")
        );
        assert!(
            opened_path.exists(),
            "viewer gets time to acquire the original"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(opened_path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&opened_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let response = serde_json::to_string(&OpenOriginalResponse { opened: true })
            .expect("response serializes");
        assert_eq!(response, "{\"opened\":true}");
        assert!(!response.contains(opened_path.to_string_lossy().as_ref()));
        std::fs::remove_dir_all(opened_path.parent().unwrap()).expect("cleanup test original");
    }

    #[test]
    fn private_original_directory_removes_partial_files_when_owner_drops() {
        let directory = create_private_original_directory().expect("private directory");
        let partial = directory.0.join("partial-original");
        std::fs::write(&partial, b"partial plaintext").expect("partial original");

        drop(directory);

        assert!(!partial.exists());
    }

    #[test]
    fn native_viewer_rejects_empty_refs_before_resolution() {
        let viewer = NativeOriginalViewer::with_reader(
            Arc::new(RecordingOpener(Mutex::new(None))),
            Arc::new(|_| Ok(Zeroizing::new(b"synthetic".to_vec()))),
        );
        let mut request = request();
        request.capability_ref.clear();
        assert_eq!(
            viewer.open_original(&request),
            Err(OriginalViewerError::InvalidRequest)
        );
    }

    #[test]
    fn failed_original_launch_still_consumes_one_shot_binding() {
        let viewer = NativeOriginalViewer::with_reader(
            Arc::new(FailingOpener),
            Arc::new(|_| Ok(Zeroizing::new(b"synthetic fixture".to_vec()))),
        );
        viewer.register(OriginalBinding::from(&request()));

        viewer.authorize_original(&request()).expect("authorized");
        assert_eq!(
            viewer.open_original(&request()),
            Err(OriginalViewerError::OpenFailed)
        );
        assert_eq!(
            viewer.open_original(&request()),
            Err(OriginalViewerError::Unauthorized)
        );
    }

    #[test]
    fn selected_document_rejects_oversize_before_reading() {
        tauri::async_runtime::block_on(async {
            let path =
                std::env::temp_dir().join(format!("hacienda-size-{}.bin", uuid::Uuid::new_v4()));
            let file = std::fs::File::create(&path).expect("fixture");
            file.set_len(xberg::SecurityLimits::default().max_archive_size as u64 + 1)
                .expect("sparse file");
            drop(file);
            assert_eq!(
                read_selected_document(&path).await,
                Err("Selected document exceeds the size limit".to_owned())
            );
            std::fs::remove_file(path).expect("cleanup");
        });
    }
}
