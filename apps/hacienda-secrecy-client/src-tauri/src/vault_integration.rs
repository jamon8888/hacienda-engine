//! Vault integration for LocalFull document service.
//!
//! This module connects the SQLite vault (`sqlite_vault.rs`) and the AEAD codec
//! (`local_vault.rs`) with the document ingestion pipeline. It handles:
//! - Encrypting original documents with `encode_blob`
//! - Committing version, payload, audit, and index intent in one transaction
//! - Decrypting originals for authorized viewers with `decode_blob_into`
//!
//! The vault key is distinct from the pseudonymization key and is provisioned
//! via `vault_key.rs`.

use crate::local_vault::{
    authenticated_blob_len, decode_blob_into, encode_blob, BlobIdentity, BlobType,
};
use crate::sqlite_vault::{
    ApprovalState, AuditTip, CommitOutcome, SqliteVault, VaultIdentity, VaultLimits, VersionCommit,
    VersionRecord,
};
use hacienda_core::audit::{AuditEntry, AuditEntryInput, EntitySource, RedactionAction};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{fmt, fs, io, path::Path, sync::Arc};
use zeroize::Zeroizing;

const PROJECTION_BLOB_OVERHEAD_RESERVE: usize = 64 * 1024;
/// Maximum plaintext size for vault blobs (64 MiB default, matches SQLite vault default).
pub const DEFAULT_MAX_PLAINTEXT_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_LOCAL_DOSSIER_STATE_BYTES: usize = 8 * 1024 * 1024 - 16 * 1024;

pub struct VaultIngest<'a> {
    pub document_bytes: &'a [u8],
    pub projection: &'a str,
    pub document_ref: &'a str,
    pub version_ref: &'a str,
    pub parent_version: Option<&'a str>,
    pub expected_active_version: Option<&'a str>,
    pub review_required: bool,
    pub index_collection: &'a str,
}

pub struct VaultRevision<'a> {
    pub document_ref: &'a str,
    pub version_ref: &'a str,
    pub parent_version: &'a str,
    pub expected_active_version: &'a str,
    pub projection: &'a str,
    pub review_required: bool,
    pub index_collection: &'a str,
}

/// The vault integration state, holding the SQLite vault connection and key resolver.
pub struct VaultIntegration {
    vault: SqliteVault,
    key_resolver: Arc<crate::vault_key::VaultKeyResolver>,
    installation_id: String,
    vault_id: String,
    tenant: String,
    audit_config_hash: String,
}

impl VaultIntegration {
    /// Open the LocalFull vault, reusing its database-bound random identity or
    /// creating one for a new vault.
    pub fn open_local(
        root: &Path,
        key_resolver: crate::vault_key::VaultKeyResolver,
        tenant: String,
        audit_config_hash: String,
        limits: VaultLimits,
    ) -> Result<Self, VaultIntegrationError> {
        ensure_private_root(root).map_err(|error| {
            VaultIntegrationError::SqliteVault(crate::sqlite_vault::VaultError::Io(error))
        })?;
        let db_path = root.join("vault.sqlite");
        if let Ok(metadata) = fs::symlink_metadata(&db_path) {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(crate::sqlite_vault::VaultError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "vault database is not a regular file",
                ))
                .into());
            }
        }
        let (installation_id, vault_id) = match SqliteVault::read_stored_identity(&db_path)? {
            Some(identity) => (identity.installation_id, identity.vault_id),
            None => (
                uuid::Uuid::new_v4().to_string(),
                uuid::Uuid::new_v4().to_string(),
            ),
        };
        Self::open(
            root,
            key_resolver,
            installation_id,
            vault_id,
            tenant,
            audit_config_hash,
            limits,
        )
    }

    /// Open or initialize the vault integration.
    ///
    /// If the vault database doesn't exist, it will be created. If it exists,
    /// it will be opened and verified against the provided identity.
    pub fn open(
        root: &Path,
        key_resolver: crate::vault_key::VaultKeyResolver,
        installation_id: String,
        vault_id: String,
        tenant: String,
        audit_config_hash: String,
        limits: VaultLimits,
    ) -> Result<Self, VaultIntegrationError> {
        ensure_private_root(root).map_err(|error| {
            VaultIntegrationError::SqliteVault(crate::sqlite_vault::VaultError::Io(error))
        })?;
        let db_path = root.join("vault.sqlite");
        let db_exists = match fs::symlink_metadata(&db_path) {
            Ok(metadata) if metadata.is_file() => {
                metadata.len() != 0 || sqlite_sidecar_exists(root)?
            }
            Ok(_) => {
                return Err(VaultIntegrationError::SqliteVault(
                    crate::sqlite_vault::VaultError::Io(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "vault database is not a regular file",
                    )),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => sqlite_sidecar_exists(root)?,
            Err(error) => {
                return Err(VaultIntegrationError::SqliteVault(
                    crate::sqlite_vault::VaultError::Io(error),
                ));
            }
        };
        let identity = VaultIdentity {
            installation_id: installation_id.clone(),
            vault_id: vault_id.clone(),
            tenant: tenant.clone(),
            audit_config_hash: audit_config_hash.clone(),
        };

        let recoverable_initialization = if db_exists && db_path.is_file() {
            let connection = Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_URI,
            )
            .map_err(crate::sqlite_vault::VaultError::from)?;
            let user_objects: i64 = connection
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name NOT GLOB 'sqlite_*'",
                    [],
                    |row| row.get(0),
                )
                .map_err(crate::sqlite_vault::VaultError::from)?;
            user_objects == 0
        } else {
            false
        };

        if db_exists && !recoverable_initialization {
            migrate_projection_catalogue(&db_path, &identity, key_resolver.key(), limits)?;
        }

        let vault = if !db_exists || recoverable_initialization {
            // SQLite may leave a nonempty file if the process exits after switching
            // to WAL but before the first schema transaction commits. Reinitialize
            // only when SQLite can read the file and it contains no user objects.
            SqliteVault::init(&db_path, &identity, limits)?
        } else {
            SqliteVault::open_existing(&db_path, Some(&identity), limits)?
        };
        #[cfg(unix)]
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            VaultIntegrationError::SqliteVault(crate::sqlite_vault::VaultError::Io(error))
        })?;

        let mut integration = Self {
            vault,
            key_resolver: Arc::new(key_resolver),
            installation_id,
            vault_id,
            tenant,
            audit_config_hash,
        };
        integration.verify_vault_key()?;
        integration.vault.migrate_dossier_state_schema()?;
        Ok(integration)
    }

    fn verify_vault_key(&self) -> Result<(), VaultIntegrationError> {
        let key = self.key_resolver.key();
        let proposed = *blake3::keyed_hash(key, b"hacienda-local-full-vault-key-v1").as_bytes();
        if let Some(stored) = self.vault.vault_key_check()? {
            if stored != proposed {
                return Err(VaultIntegrationError::KeyMismatch);
            }
            return Ok(());
        }

        // Legacy vaults do not have a key check. Authenticate every original before
        // recording one, so a valid but unrelated replacement key cannot bless the
        // existing catalogue or permit new versions to be written under that key.
        for version_ref in self.vault.version_refs()? {
            let mut plaintext = Zeroizing::new(Vec::new());
            self.read_original(&version_ref, &mut plaintext)?;
        }
        let stored = self.vault.establish_vault_key_check(&proposed)?;
        if stored != proposed {
            return Err(VaultIntegrationError::KeyMismatch);
        }
        Ok(())
    }

    /// Get the current audit chain tip for minting the next entry.
    pub fn audit_tip(&self) -> Result<AuditTip, VaultIntegrationError> {
        self.vault.audit_tip().map_err(Into::into)
    }

    /// Ingest a document: encrypt the original, produce projection, commit to vault.
    ///
    /// This is the canonical commit: payload, catalogue, active-version CAS,
    /// audit event, and indexing intent — all in one transaction.
    pub fn ingest_document(
        &mut self,
        input: VaultIngest<'_>,
    ) -> Result<CommitOutcome, VaultIntegrationError> {
        self.ingest_document_inner(input, None)
    }

    pub fn ingest_document_with_dossier_state(
        &mut self,
        input: VaultIngest<'_>,
        dossier_state: &[u8],
    ) -> Result<CommitOutcome, VaultIntegrationError> {
        if dossier_state.len() > MAX_LOCAL_DOSSIER_STATE_BYTES {
            return Err(VaultIntegrationError::PlaintextTooLarge {
                limit: MAX_LOCAL_DOSSIER_STATE_BYTES,
                actual: dossier_state.len(),
            });
        }
        let identity = self.dossier_state_identity();
        let encrypted = encode_blob(
            dossier_state,
            &identity,
            self.key_resolver.key(),
            MAX_LOCAL_DOSSIER_STATE_BYTES,
        )?;
        self.ingest_document_inner(input, Some(&encrypted))
    }

    fn ingest_document_inner(
        &mut self,
        input: VaultIngest<'_>,
        encrypted_dossier_state: Option<&[u8]>,
    ) -> Result<CommitOutcome, VaultIntegrationError> {
        let VaultIngest {
            document_bytes,
            projection,
            document_ref,
            version_ref,
            parent_version,
            expected_active_version,
            review_required,
            index_collection,
        } = input;
        // Validate plaintext size
        if document_bytes.len() > DEFAULT_MAX_PLAINTEXT_BYTES {
            return Err(VaultIntegrationError::PlaintextTooLarge {
                limit: DEFAULT_MAX_PLAINTEXT_BYTES,
                actual: document_bytes.len(),
            });
        }

        // Get the vault key
        let key = self.key_resolver.key();

        // Build blob identity for the original
        let identity = BlobIdentity {
            installation_id: &self.installation_id,
            vault_id: &self.vault_id,
            tenant: &self.tenant,
            document_ref,
            version_ref,
            key_id: "vault-v1",
            keyring_ref: "local-full-vault-key-v1",
            blob_type: BlobType::Original,
        };

        // Encrypt the original document
        let encrypted_payload =
            encode_blob(document_bytes, &identity, key, DEFAULT_MAX_PLAINTEXT_BYTES)?;

        // Get audit tip and mint entry
        let tip = self.audit_tip()?;
        let audit_entry = mint_vault_audit_entry(
            tip.seq,
            tip.chain_hash,
            &self.audit_config_hash,
            document_ref,
            version_ref,
            parent_version,
        )?;

        // Determine approval state
        let approval_state = if review_required {
            ApprovalState::NeedsReview
        } else {
            ApprovalState::Approved
        };

        // Commit to vault
        let encrypted_projection =
            self.encrypt_projection(document_ref, version_ref, projection)?;
        let commit = VersionCommit {
            document_ref,
            version_ref,
            parent_version,
            expected_active_version,
            encrypted_payload: &encrypted_payload,
            encrypted_projection: &encrypted_projection,
            key_id: "vault-v1",
            approval_state,
            index_collection,
            audit_entry: &audit_entry,
        };

        let outcome = match encrypted_dossier_state {
            Some(state) => self
                .vault
                .commit_version_with_dossier_state(&commit, state)?,
            None => self.vault.commit_version(&commit)?,
        };

        Ok(outcome)
    }

    pub fn active_documents(&self) -> Result<Vec<(String, String)>, VaultIntegrationError> {
        Ok(self.vault.active_documents()?)
    }

    pub fn read_projection(&self, version_ref: &str) -> Result<String, VaultIntegrationError> {
        let record = self.vault.version_record(version_ref)?.ok_or(
            VaultIntegrationError::UnknownVersion {
                reference: version_ref.to_owned(),
            },
        )?;
        let encrypted = self.vault.read_projection_blob(version_ref)?;
        let identity = self.blob_identity(
            &record.document_ref,
            version_ref,
            &record.key_id,
            BlobType::Catalog,
        );
        let mut plaintext = Zeroizing::new(Vec::new());
        decode_blob_into(
            &encrypted,
            &identity,
            self.key_resolver.key(),
            self.projection_plaintext_limit(),
            &mut plaintext,
        )?;
        String::from_utf8(plaintext.to_vec()).map_err(|_| {
            VaultIntegrationError::Codec(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid encrypted catalogue projection",
            ))
        })
    }

    pub fn mark_indexed(&mut self, version_ref: &str) -> Result<(), VaultIntegrationError> {
        Ok(self.vault.mark_indexed(version_ref)?)
    }

    /// Read and decrypt the original document for an authorized viewer.
    ///
    /// This uses `decode_blob_into` to decrypt the blob into a zeroizing buffer.
    /// The caller must ensure authorization before calling this.
    pub fn read_original(
        &self,
        version_ref: &str,
        output: &mut Zeroizing<Vec<u8>>,
    ) -> Result<(), VaultIntegrationError> {
        // Read the encrypted payload from SQLite
        let encrypted_payload = self.vault.read_payload(version_ref)?;

        // Get the version record to reconstruct the identity
        let record = self.vault.version_record(version_ref)?.ok_or(
            VaultIntegrationError::UnknownVersion {
                reference: version_ref.to_string(),
            },
        )?;

        // Reconstruct the blob identity
        let identity = BlobIdentity {
            installation_id: &self.installation_id,
            vault_id: &self.vault_id,
            tenant: &self.tenant,
            document_ref: &record.document_ref,
            version_ref,
            key_id: &record.key_id,
            keyring_ref: "local-full-vault-key-v1",
            blob_type: BlobType::Original,
        };

        // Decrypt into the output buffer
        let key = self.key_resolver.key();
        decode_blob_into(
            &encrypted_payload,
            &identity,
            key,
            DEFAULT_MAX_PLAINTEXT_BYTES,
            output,
        )?;

        Ok(())
    }

    /// Return the original length after authenticating its encrypted header.
    pub fn original_length(&self, version_ref: &str) -> Result<usize, VaultIntegrationError> {
        let encrypted_payload = self.vault.read_payload(version_ref)?;
        let record = self.vault.version_record(version_ref)?.ok_or(
            VaultIntegrationError::UnknownVersion {
                reference: version_ref.to_string(),
            },
        )?;
        let identity = BlobIdentity {
            installation_id: &self.installation_id,
            vault_id: &self.vault_id,
            tenant: &self.tenant,
            document_ref: &record.document_ref,
            version_ref,
            key_id: &record.key_id,
            keyring_ref: "local-full-vault-key-v1",
            blob_type: BlobType::Original,
        };
        authenticated_blob_len(
            &encrypted_payload,
            &identity,
            self.key_resolver.key(),
            DEFAULT_MAX_PLAINTEXT_BYTES,
        )
        .map_err(VaultIntegrationError::from)
    }

    /// Get version metadata without decrypting the payload.
    pub fn version_record(
        &self,
        version_ref: &str,
    ) -> Result<Option<VersionRecord>, VaultIntegrationError> {
        self.vault.version_record(version_ref).map_err(Into::into)
    }

    /// Verify the audit chain integrity.
    pub fn verify_audit_chain(&self) -> Result<(), VaultIntegrationError> {
        self.vault.verify_audit_chain().map_err(Into::into)
    }

    /// Encrypt and persist the current dossier inventory and source bindings.
    pub fn save_dossier_state(&mut self, plaintext: &[u8]) -> Result<(), VaultIntegrationError> {
        if plaintext.len() > MAX_LOCAL_DOSSIER_STATE_BYTES {
            return Err(VaultIntegrationError::PlaintextTooLarge {
                limit: MAX_LOCAL_DOSSIER_STATE_BYTES,
                actual: plaintext.len(),
            });
        }
        let identity = self.dossier_state_identity();
        let encrypted = encode_blob(
            plaintext,
            &identity,
            self.key_resolver.key(),
            MAX_LOCAL_DOSSIER_STATE_BYTES,
        )?;
        self.vault.save_dossier_state(&encrypted)?;
        Ok(())
    }

    /// Decrypt the saved dossier inventory only after its vault identity authenticates.
    pub fn dossier_state(&self) -> Result<Option<Zeroizing<Vec<u8>>>, VaultIntegrationError> {
        let Some(encrypted) = self.vault.dossier_state()? else {
            return Ok(None);
        };
        let identity = self.dossier_state_identity();
        let mut plaintext = Zeroizing::new(Vec::new());
        decode_blob_into(
            &encrypted,
            &identity,
            self.key_resolver.key(),
            MAX_LOCAL_DOSSIER_STATE_BYTES,
            &mut plaintext,
        )?;
        Ok(Some(plaintext))
    }

    fn dossier_state_identity(&self) -> BlobIdentity<'_> {
        BlobIdentity {
            installation_id: &self.installation_id,
            vault_id: &self.vault_id,
            tenant: &self.tenant,
            document_ref: "local-dossier-catalog",
            version_ref: "active-snapshot-v1",
            key_id: "vault-v1",
            keyring_ref: "local-full-vault-key-v1",
            blob_type: BlobType::Catalog,
        }
    }

    /// Commit a revision (editor save) to the vault.
    ///
    /// For a revision, the original document bytes are unchanged, so we copy
    /// the encrypted payload from the parent version and store it with the new
    /// version reference and updated projection.
    pub fn commit_revision(
        &mut self,
        revision: VaultRevision<'_>,
    ) -> Result<CommitOutcome, VaultIntegrationError> {
        let VaultRevision {
            document_ref,
            version_ref,
            parent_version,
            expected_active_version,
            projection,
            review_required,
            index_collection,
        } = revision;
        // Re-encrypt the preserved original because its version reference is part
        // of the authenticated blob identity.
        let mut original = Zeroizing::new(Vec::new());
        self.read_original(parent_version, &mut original)?;
        let identity = BlobIdentity {
            installation_id: &self.installation_id,
            vault_id: &self.vault_id,
            tenant: &self.tenant,
            document_ref,
            version_ref,
            key_id: "vault-v1",
            keyring_ref: "local-full-vault-key-v1",
            blob_type: BlobType::Original,
        };
        let encrypted_payload = encode_blob(
            original.as_slice(),
            &identity,
            self.key_resolver.key(),
            DEFAULT_MAX_PLAINTEXT_BYTES,
        )?;

        // Get audit tip and mint entry
        let tip = self.audit_tip()?;
        let audit_entry = mint_vault_audit_entry(
            tip.seq,
            tip.chain_hash,
            &self.audit_config_hash,
            document_ref,
            version_ref,
            Some(parent_version),
        )?;

        // Determine approval state
        let approval_state = if review_required {
            ApprovalState::NeedsReview
        } else {
            ApprovalState::Approved
        };

        // Commit the new version with a blob authenticated for its own version ref.
        let encrypted_projection =
            self.encrypt_projection(document_ref, version_ref, projection)?;
        let commit = VersionCommit {
            document_ref,
            version_ref,
            parent_version: Some(parent_version),
            expected_active_version: Some(expected_active_version),
            encrypted_payload: &encrypted_payload,
            encrypted_projection: &encrypted_projection,
            key_id: "vault-v1",
            approval_state,
            index_collection,
            audit_entry: &audit_entry,
        };

        let outcome = self.vault.commit_version(&commit)?;

        Ok(outcome)
    }

    fn projection_plaintext_limit(&self) -> usize {
        self.vault
            .max_projection_bytes()
            .saturating_sub(PROJECTION_BLOB_OVERHEAD_RESERVE)
    }

    fn blob_identity<'a>(
        &'a self,
        document_ref: &'a str,
        version_ref: &'a str,
        key_id: &'a str,
        blob_type: BlobType,
    ) -> BlobIdentity<'a> {
        BlobIdentity {
            installation_id: &self.installation_id,
            vault_id: &self.vault_id,
            tenant: &self.tenant,
            document_ref,
            version_ref,
            key_id,
            keyring_ref: "local-full-vault-key-v1",
            blob_type,
        }
    }

    fn encrypt_projection(
        &self,
        document_ref: &str,
        version_ref: &str,
        projection: &str,
    ) -> Result<Vec<u8>, VaultIntegrationError> {
        let limit = self.projection_plaintext_limit();
        if projection.len() > limit {
            return Err(VaultIntegrationError::ProjectionTooLarge {
                limit,
                actual: projection.len(),
            });
        }
        let identity = self.blob_identity(document_ref, version_ref, "vault-v1", BlobType::Catalog);
        Ok(encode_blob(
            projection.as_bytes(),
            &identity,
            self.key_resolver.key(),
            limit,
        )?)
    }
}

fn migrate_projection_catalogue(
    db_path: &Path,
    expected_identity: &VaultIdentity,
    key: &Zeroizing<[u8; 32]>,
    limits: VaultLimits,
) -> Result<(), VaultIntegrationError> {
    let mut conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(crate::sqlite_vault::VaultError::from)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(crate::sqlite_vault::VaultError::from)?;
    let version: i64 = tx
        .query_row(
            "SELECT schema_version FROM vault_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .map_err(crate::sqlite_vault::VaultError::from)?;
    if version == crate::sqlite_vault::SCHEMA_VERSION {
        tx.rollback()
            .map_err(crate::sqlite_vault::VaultError::from)?;
        return Ok(());
    }
    if version != 1 {
        tx.rollback()
            .map_err(crate::sqlite_vault::VaultError::from)?;
        return Ok(());
    }

    let stored_identity: VaultIdentity = tx
        .query_row(
            "SELECT installation_id, vault_id, tenant, audit_config_hash
             FROM vault_meta WHERE id = 1",
            [],
            |row| {
                Ok(VaultIdentity {
                    installation_id: row.get(0)?,
                    vault_id: row.get(1)?,
                    tenant: row.get(2)?,
                    audit_config_hash: row.get(3)?,
                })
            },
        )
        .map_err(crate::sqlite_vault::VaultError::from)?;
    for (field, expected, actual) in [
        (
            "installation_id",
            &expected_identity.installation_id,
            &stored_identity.installation_id,
        ),
        (
            "vault_id",
            &expected_identity.vault_id,
            &stored_identity.vault_id,
        ),
        ("tenant", &expected_identity.tenant, &stored_identity.tenant),
        (
            "audit_config_hash",
            &expected_identity.audit_config_hash,
            &stored_identity.audit_config_hash,
        ),
    ] {
        if expected != actual {
            return Err(crate::sqlite_vault::VaultError::IdentityMismatch {
                field,
                expected: expected.clone(),
                actual: actual.clone(),
            }
            .into());
        }
    }

    authenticate_migration_key(&tx, &stored_identity, key, limits)?;

    let stored_max: i64 = tx
        .query_row(
            "SELECT max_projection_bytes FROM vault_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .map_err(crate::sqlite_vault::VaultError::from)?;
    let max_stored = limits.max_projection_bytes.min(stored_max as usize);
    let max_plaintext = max_stored.saturating_sub(PROJECTION_BLOB_OVERHEAD_RESERVE);
    let versions: Vec<(i64, String, String, String, i64, String)> = {
        let mut statement = tx
            .prepare(
                "SELECT id, document_ref, version_ref, key_id, projection_len, projection_sha256
                 FROM versions ORDER BY id",
            )
            .map_err(crate::sqlite_vault::VaultError::from)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .map_err(crate::sqlite_vault::VaultError::from)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(crate::sqlite_vault::VaultError::from)?
    };
    for (row_id, document_ref, version_ref, key_id, projection_len, digest) in versions {
        let mut blob = tx
            .blob_open("main", "versions", "projection", row_id, true)
            .map_err(crate::sqlite_vault::VaultError::from)?;
        let size = blob.len();
        if size > max_stored {
            return Err(crate::sqlite_vault::VaultError::ProjectionTooLarge {
                limit: max_stored,
                actual: size,
            }
            .into());
        }
        let mut plaintext = Zeroizing::new(Vec::with_capacity(size));
        blob.read_to_end(&mut plaintext)
            .map_err(crate::sqlite_vault::VaultError::from)?;
        drop(blob);
        if plaintext.len() as i64 != projection_len
            || crate::sqlite_vault::sha256_hex(&plaintext) != digest
        {
            return Err(
                crate::sqlite_vault::VaultError::ProjectionDigestMismatch { version_ref }.into(),
            );
        }
        if plaintext.len() > max_plaintext {
            return Err(VaultIntegrationError::ProjectionTooLarge {
                limit: max_plaintext,
                actual: plaintext.len(),
            });
        }
        let identity = BlobIdentity {
            installation_id: &stored_identity.installation_id,
            vault_id: &stored_identity.vault_id,
            tenant: &stored_identity.tenant,
            document_ref: &document_ref,
            version_ref: &version_ref,
            key_id: &key_id,
            keyring_ref: "local-full-vault-key-v1",
            blob_type: BlobType::Catalog,
        };
        let encrypted = encode_blob(&plaintext, &identity, key, max_plaintext)?;
        if encrypted.len() > max_stored {
            return Err(VaultIntegrationError::ProjectionTooLarge {
                limit: max_stored,
                actual: encrypted.len(),
            });
        }
        tx.execute(
            "UPDATE versions SET projection = ?1, projection_len = ?2, projection_sha256 = ?3
             WHERE id = ?4",
            rusqlite::params![
                encrypted,
                encrypted.len() as i64,
                crate::sqlite_vault::sha256_hex(&encrypted),
                row_id,
            ],
        )
        .map_err(crate::sqlite_vault::VaultError::from)?;
    }
    tx.execute(
        "UPDATE vault_meta SET schema_version = ?1 WHERE id = 1",
        [crate::sqlite_vault::ENCRYPTED_CATALOGUE_SCHEMA_VERSION],
    )
    .map_err(crate::sqlite_vault::VaultError::from)?;
    tx.commit().map_err(crate::sqlite_vault::VaultError::from)?;
    Ok(())
}

fn authenticate_migration_key(
    tx: &rusqlite::Transaction<'_>,
    identity: &VaultIdentity,
    key: &Zeroizing<[u8; 32]>,
    limits: VaultLimits,
) -> Result<(), VaultIntegrationError> {
    let has_key_check: i64 = tx
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'vault_key_check'",
            [],
            |row| row.get(0),
        )
        .map_err(crate::sqlite_vault::VaultError::from)?;
    if has_key_check != 0 {
        let stored: Option<Vec<u8>> = tx
            .query_row(
                "SELECT check_value FROM vault_key_check WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(crate::sqlite_vault::VaultError::from)?;
        if let Some(stored) = stored {
            let expected = blake3::keyed_hash(key, b"hacienda-local-full-vault-key-v1");
            if stored.as_slice() != expected.as_bytes() {
                return Err(VaultIntegrationError::KeyMismatch);
            }
        }
    }

    let versions: Vec<(i64, String, String, String, i64, String)> = {
        let mut statement = tx
            .prepare(
                "SELECT id, document_ref, version_ref, key_id, payload_len, payload_sha256
                 FROM versions ORDER BY id",
            )
            .map_err(crate::sqlite_vault::VaultError::from)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .map_err(crate::sqlite_vault::VaultError::from)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(crate::sqlite_vault::VaultError::from)?
    };
    for (row_id, document_ref, version_ref, key_id, payload_len, digest) in versions {
        let mut blob = tx
            .blob_open("main", "versions", "encrypted_payload", row_id, true)
            .map_err(crate::sqlite_vault::VaultError::from)?;
        let size = blob.len();
        if size > limits.max_payload_bytes {
            return Err(crate::sqlite_vault::VaultError::PayloadTooLarge {
                limit: limits.max_payload_bytes,
                actual: size,
            }
            .into());
        }
        let mut encrypted = Zeroizing::new(Vec::with_capacity(size));
        blob.read_to_end(&mut encrypted)
            .map_err(crate::sqlite_vault::VaultError::from)?;
        drop(blob);
        if encrypted.len() as i64 != payload_len
            || crate::sqlite_vault::sha256_hex(&encrypted) != digest
        {
            return Err(
                crate::sqlite_vault::VaultError::PayloadDigestMismatch { version_ref }.into(),
            );
        }
        let blob_identity = BlobIdentity {
            installation_id: &identity.installation_id,
            vault_id: &identity.vault_id,
            tenant: &identity.tenant,
            document_ref: &document_ref,
            version_ref: &version_ref,
            key_id: &key_id,
            keyring_ref: "local-full-vault-key-v1",
            blob_type: BlobType::Original,
        };
        let mut plaintext = Zeroizing::new(Vec::new());
        decode_blob_into(
            &encrypted,
            &blob_identity,
            key,
            DEFAULT_MAX_PLAINTEXT_BYTES,
            &mut plaintext,
        )?;
    }
    Ok(())
}

fn sqlite_sidecar_exists(root: &Path) -> Result<bool, VaultIntegrationError> {
    for name in [
        "vault.sqlite-wal",
        "vault.sqlite-shm",
        "vault.sqlite-journal",
    ] {
        match fs::symlink_metadata(root.join(name)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(VaultIntegrationError::SqliteVault(
                    crate::sqlite_vault::VaultError::Io(error),
                ));
            }
        }
    }
    Ok(false)
}

fn ensure_private_root(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root)?;
    let metadata = fs::symlink_metadata(root)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "vault root is not a real directory",
        ));
    }
    #[cfg(unix)]
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Errors that can occur during vault integration operations.
#[derive(Debug)]
pub enum VaultIntegrationError {
    /// SQLite vault error.
    SqliteVault(crate::sqlite_vault::VaultError),
    /// AEAD codec error.
    Codec(io::Error),
    /// Plaintext exceeds the maximum allowed size.
    PlaintextTooLarge { limit: usize, actual: usize },
    /// Token-only projection exceeds the configured catalogue ceiling.
    ProjectionTooLarge { limit: usize, actual: usize },
    /// Version not found.
    UnknownVersion { reference: String },
    /// Failed to mint audit entry.
    AuditMinting(String),
    /// The key in the OS credential store does not authenticate this vault.
    KeyMismatch,
}

impl fmt::Display for VaultIntegrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VaultIntegrationError::SqliteVault(e) => write!(f, "vault error: {e}"),
            VaultIntegrationError::Codec(e) => write!(f, "codec error: {e}"),
            VaultIntegrationError::PlaintextTooLarge { limit, actual } => {
                write!(f, "plaintext {actual} bytes exceeds limit {limit}")
            }
            VaultIntegrationError::ProjectionTooLarge { limit, actual } => {
                write!(f, "projection {actual} bytes exceeds limit {limit}")
            }
            VaultIntegrationError::UnknownVersion { reference } => {
                write!(f, "version '{reference}' not found")
            }
            VaultIntegrationError::AuditMinting(msg) => write!(f, "audit minting failed: {msg}"),
            VaultIntegrationError::KeyMismatch => write!(
                f,
                "the LocalFull vault key does not authenticate this vault; restore the original key from the OS credential store backup before continuing"
            ),
        }
    }
}

impl std::error::Error for VaultIntegrationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            VaultIntegrationError::SqliteVault(e) => Some(e),
            VaultIntegrationError::Codec(e) => Some(e),
            _ => None,
        }
    }
}

impl From<crate::sqlite_vault::VaultError> for VaultIntegrationError {
    fn from(e: crate::sqlite_vault::VaultError) -> Self {
        VaultIntegrationError::SqliteVault(e)
    }
}

impl From<io::Error> for VaultIntegrationError {
    fn from(e: io::Error) -> Self {
        VaultIntegrationError::Codec(e)
    }
}

/// Mint a vault commit audit entry.
fn mint_vault_audit_entry(
    seq: u64,
    prev_chain_hash: String,
    config_hash: &str,
    document_ref: &str,
    version_ref: &str,
    parent_version: Option<&str>,
) -> Result<AuditEntry, VaultIntegrationError> {
    let mut id_nonce = [0_u8; 16];
    getrandom::fill(&mut id_nonce)
        .map_err(|_| VaultIntegrationError::AuditMinting("random unavailable".to_string()))?;
    let id = blake3::hash(&id_nonce).to_hex().to_string();

    let span_data = format!(
        "{}:{}:{}",
        document_ref,
        version_ref,
        parent_version.unwrap_or("none")
    );
    let span_hash = blake3::hash(span_data.as_bytes()).to_hex().to_string();

    let input = AuditEntryInput {
        id,
        category: "vault.commit".to_string(),
        action: RedactionAction::Custom("vault.commit".to_string()),
        span_hash,
        span_length: 0,
        confidence: None,
        source: EntitySource::Manual,
        pipeline_version: "hacienda-secrecy-client-vault-v1".to_string(),
        config_hash: config_hash.to_string(),
        principal: None,
        vertical: None,
        model: None,
    };
    Ok(AuditEntry::new(input, &prev_chain_hash, seq))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault_key::{VaultKeyResolver, VAULT_KEY_BYTES};
    use tempfile::tempdir;

    fn test_key_resolver() -> VaultKeyResolver {
        VaultKeyResolver(Zeroizing::new([0x42; VAULT_KEY_BYTES]))
    }

    #[test]
    fn dossier_state_is_encrypted_and_survives_vault_reopen() {
        let dir = tempdir().unwrap();
        let snapshot = br#"{"root":"/synthetic/private/client","relative_path":"Client-Name.pdf"}"#;
        {
            let mut integration = VaultIntegration::open(
                dir.path(),
                test_key_resolver(),
                "install-test".to_string(),
                "vault-test".to_string(),
                "tenant-test".to_string(),
                "test-config-hash".to_string(),
                VaultLimits::default(),
            )
            .unwrap();
            integration.save_dossier_state(snapshot).unwrap();
            let encrypted = integration.vault.dossier_state().unwrap().unwrap();
            assert!(!encrypted
                .windows(b"Client-Name.pdf".len())
                .any(|window| window == b"Client-Name.pdf"));
        }

        let integration = VaultIntegration::open(
            dir.path(),
            test_key_resolver(),
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .unwrap();
        assert_eq!(
            integration.dossier_state().unwrap().unwrap().as_slice(),
            snapshot
        );

        assert!(VaultIntegration::open(
            dir.path(),
            VaultKeyResolver(Zeroizing::new([0x24; VAULT_KEY_BYTES])),
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .is_err());
    }

    #[test]
    fn wrong_key_does_not_migrate_a_v2_vault() {
        let dir = tempdir().unwrap();
        let open = |resolver| {
            VaultIntegration::open(
                dir.path(),
                resolver,
                "install-test".to_string(),
                "vault-test".to_string(),
                "tenant-test".to_string(),
                "test-config-hash".to_string(),
                VaultLimits::default(),
            )
        };
        drop(open(test_key_resolver()).unwrap());

        let db_path = dir.path().join("vault.sqlite");
        let connection = Connection::open(&db_path).unwrap();
        connection
            .execute_batch(
                "DROP TABLE dossier_state;
             UPDATE vault_meta SET schema_version = 2 WHERE id = 1;",
            )
            .unwrap();
        drop(connection);

        assert!(open(VaultKeyResolver(Zeroizing::new([0x24; VAULT_KEY_BYTES]))).is_err());

        let connection = Connection::open(&db_path).unwrap();
        let version: i64 = connection
            .query_row(
                "SELECT schema_version FROM vault_meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let table_count: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'dossier_state'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, 2);
        assert_eq!(table_count, 0);
        drop(connection);

        drop(open(test_key_resolver()).unwrap());
        let connection = Connection::open(&db_path).unwrap();
        let version: i64 = connection
            .query_row(
                "SELECT schema_version FROM vault_meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, crate::sqlite_vault::SCHEMA_VERSION);
    }

    #[cfg(unix)]
    #[test]
    fn vault_storage_permissions_exclude_other_local_users() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let root = dir.path().join("vault-root");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

        let _integration = VaultIntegration::open(
            &root,
            test_key_resolver(),
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .unwrap();

        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(root.join("vault.sqlite"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn opening_recovers_a_database_without_committed_schema() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("vault.sqlite");
        let connection = Connection::open(&db_path).unwrap();
        connection
            .execute_batch("CREATE TABLE interrupted (value TEXT); DROP TABLE interrupted;")
            .unwrap();
        drop(connection);
        assert!(fs::metadata(&db_path).unwrap().len() > 0);

        let integration = VaultIntegration::open(
            dir.path(),
            test_key_resolver(),
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .unwrap();

        assert_eq!(integration.audit_tip().unwrap().seq, 0);
    }

    #[test]
    fn local_vault_identity_is_random_and_persisted_in_the_database() {
        let dir = tempdir().unwrap();
        let first = VaultIntegration::open_local(
            dir.path(),
            test_key_resolver(),
            "tenant-test".to_owned(),
            "test-config-hash".to_owned(),
            VaultLimits::default(),
        )
        .unwrap();
        let installation_id = first.installation_id.clone();
        let vault_id = first.vault_id.clone();
        assert_ne!(installation_id, "local-full-installation");
        assert_ne!(vault_id, "local-full-vault");
        drop(first);

        let reopened = VaultIntegration::open_local(
            dir.path(),
            test_key_resolver(),
            "tenant-test".to_owned(),
            "test-config-hash".to_owned(),
            VaultLimits::default(),
        )
        .unwrap();
        assert_eq!(reopened.installation_id, installation_id);
        assert_eq!(reopened.vault_id, vault_id);
    }

    #[test]
    fn schema_one_plaintext_catalogue_is_authenticated_then_encrypted_once() {
        let dir = tempdir().unwrap();
        let identity = (
            "install-test",
            "vault-test",
            "tenant-test",
            "test-config-hash",
        );
        let mut integration = VaultIntegration::open(
            dir.path(),
            test_key_resolver(),
            identity.0.to_owned(),
            identity.1.to_owned(),
            identity.2.to_owned(),
            identity.3.to_owned(),
            VaultLimits::default(),
        )
        .unwrap();
        integration
            .ingest_document(VaultIngest {
                document_bytes: b"legacy original",
                projection: "legacy token-only projection",
                document_ref: "doc-legacy",
                version_ref: "ver-legacy",
                parent_version: None,
                expected_active_version: None,
                review_required: false,
                index_collection: "documents",
            })
            .unwrap();
        drop(integration);

        let conn = Connection::open(dir.path().join("vault.sqlite")).unwrap();
        conn.execute(
            "UPDATE versions SET projection = ?1, projection_len = ?2, projection_sha256 = ?3
             WHERE version_ref = ?4",
            rusqlite::params![
                b"legacy token-only projection".as_slice(),
                "legacy token-only projection".len() as i64,
                crate::sqlite_vault::sha256_hex(b"legacy token-only projection"),
                "ver-legacy",
            ],
        )
        .unwrap();
        conn.execute("UPDATE vault_meta SET schema_version = 1 WHERE id = 1", [])
            .unwrap();
        drop(conn);

        let wrong_key = VaultKeyResolver(Zeroizing::new([0x24; VAULT_KEY_BYTES]));
        assert!(matches!(
            VaultIntegration::open(
                dir.path(),
                wrong_key,
                identity.0.to_owned(),
                identity.1.to_owned(),
                identity.2.to_owned(),
                identity.3.to_owned(),
                VaultLimits::default(),
            ),
            Err(VaultIntegrationError::KeyMismatch)
        ));
        let conn = Connection::open(dir.path().join("vault.sqlite")).unwrap();
        let legacy_projection: Vec<u8> = conn
            .query_row(
                "SELECT projection FROM versions WHERE version_ref = 'ver-legacy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let version: i64 = conn
            .query_row(
                "SELECT schema_version FROM vault_meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_projection, b"legacy token-only projection");
        assert_eq!(version, 1);
        drop(conn);

        let migrated = VaultIntegration::open(
            dir.path(),
            test_key_resolver(),
            identity.0.to_owned(),
            identity.1.to_owned(),
            identity.2.to_owned(),
            identity.3.to_owned(),
            VaultLimits::default(),
        )
        .unwrap();
        assert_eq!(
            migrated.read_projection("ver-legacy").unwrap(),
            "legacy token-only projection"
        );
        let stored = migrated.vault.read_projection_blob("ver-legacy").unwrap();
        assert!(!stored
            .windows(b"legacy token-only projection".len())
            .any(|window| window == b"legacy token-only projection"));
        let conn = Connection::open(dir.path().join("vault.sqlite")).unwrap();
        let version: i64 = conn
            .query_row(
                "SELECT schema_version FROM vault_meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, crate::sqlite_vault::SCHEMA_VERSION);
    }

    #[test]
    fn opening_refuses_sidecar_without_database() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("vault.sqlite-wal"), b"partial").unwrap();

        assert!(VaultIntegration::open(
            dir.path(),
            test_key_resolver(),
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .is_err());
        assert!(!dir.path().join("vault.sqlite").exists());
    }

    #[tokio::test]
    async fn integration_ingest_and_read_original() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // Create vault key
        let key_resolver = test_key_resolver();

        // Open vault integration
        let mut integration = VaultIntegration::open(
            root,
            key_resolver,
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .unwrap();

        // Ingest a document
        let document_bytes = b"Synthetic document content for testing the vault integration.";
        let document_ref = "doc-test-1";
        let version_ref = "ver-test-1";

        let outcome = integration
            .ingest_document(VaultIngest {
                document_bytes,
                projection: "tokenized projection content",
                document_ref,
                version_ref,
                parent_version: None,
                expected_active_version: None, // first import matches NULL
                review_required: false,
                index_collection: "documents",
            })
            .unwrap();

        assert_eq!(outcome.document_ref, document_ref);
        assert_eq!(outcome.version_ref, version_ref);
        assert_eq!(outcome.previous_active_version, None);
        assert_eq!(outcome.active_version, version_ref);
        let stored_projection = integration.vault.read_projection_blob(version_ref).unwrap();
        assert!(!stored_projection
            .windows(b"tokenized projection content".len())
            .any(|window| window == b"tokenized projection content"));
        assert_eq!(
            integration.read_projection(version_ref).unwrap(),
            "tokenized projection content"
        );

        let wrong_key = crate::vault_key::VaultKeyResolver(Zeroizing::new([0x24; VAULT_KEY_BYTES]));
        assert!(matches!(
            VaultIntegration::open(
                root,
                wrong_key,
                "install-test".to_string(),
                "vault-test".to_string(),
                "tenant-test".to_string(),
                "test-config-hash".to_string(),
                VaultLimits::default(),
            ),
            Err(VaultIntegrationError::KeyMismatch)
        ));

        // Read the original back
        let mut output = Zeroizing::new(Vec::new());
        integration.read_original(version_ref, &mut output).unwrap();
        assert_eq!(output.as_slice(), document_bytes);

        // Verify version record
        let record = integration.version_record(version_ref).unwrap().unwrap();
        assert_eq!(record.document_ref, document_ref);
        assert_eq!(record.version_ref, version_ref);
        assert_eq!(record.approval_state, "approved");
        assert_eq!(record.index_state, "index_pending");

        // Verify audit chain
        integration.verify_audit_chain().unwrap();
        assert_eq!(
            integration.active_documents().unwrap(),
            vec![(document_ref.to_owned(), version_ref.to_owned())]
        );
        assert_eq!(
            integration.read_projection(version_ref).unwrap(),
            "tokenized projection content"
        );
        integration.mark_indexed(version_ref).unwrap();
        assert_eq!(
            integration
                .version_record(version_ref)
                .unwrap()
                .unwrap()
                .index_state,
            "indexed"
        );
    }

    #[test]
    fn dossier_snapshot_and_document_commit_atomically() {
        let dir = tempdir().unwrap();
        let snapshot = br#"{"status":"ready"}"#;
        let mut integration = VaultIntegration::open(
            dir.path(),
            test_key_resolver(),
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .unwrap();

        integration
            .ingest_document_with_dossier_state(
                VaultIngest {
                    document_bytes: b"synthetic original",
                    projection: "token-only projection",
                    document_ref: "doc-test",
                    version_ref: "ver-test",
                    parent_version: None,
                    expected_active_version: None,
                    review_required: false,
                    index_collection: "documents",
                },
                snapshot,
            )
            .unwrap();
        assert_eq!(
            integration.dossier_state().unwrap().unwrap().as_slice(),
            snapshot
        );

        let failed = integration.ingest_document_with_dossier_state(
            VaultIngest {
                document_bytes: b"duplicate original",
                projection: "other projection",
                document_ref: "doc-duplicate",
                version_ref: "ver-test",
                parent_version: None,
                expected_active_version: None,
                review_required: false,
                index_collection: "documents",
            },
            br#"{"status":"failed"}"#,
        );
        assert!(failed.is_err());
        assert_eq!(
            integration.dossier_state().unwrap().unwrap().as_slice(),
            snapshot
        );
        assert_eq!(
            integration.active_documents().unwrap(),
            vec![("doc-test".to_owned(), "ver-test".to_owned())]
        );
        drop(integration);

        let reopened = VaultIntegration::open(
            dir.path(),
            test_key_resolver(),
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .unwrap();
        assert_eq!(
            reopened.active_documents().unwrap(),
            vec![("doc-test".to_owned(), "ver-test".to_owned())]
        );
        assert_eq!(
            reopened.dossier_state().unwrap().unwrap().as_slice(),
            snapshot
        );
    }

    #[tokio::test]
    async fn integration_revision_with_parent() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let key_resolver = test_key_resolver();
        let mut integration = VaultIntegration::open(
            root,
            key_resolver,
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .unwrap();

        // First version
        let v1_bytes = b"Version 1 content";
        integration
            .ingest_document(VaultIngest {
                document_bytes: v1_bytes,
                projection: "projection v1",
                document_ref: "doc-1",
                version_ref: "ver-1",
                parent_version: None,
                expected_active_version: None,
                review_required: true,
                index_collection: "documents",
            })
            .unwrap();
        assert_eq!(
            integration
                .version_record("ver-1")
                .unwrap()
                .unwrap()
                .approval_state,
            "needs_review"
        );

        // A revision changes the tokenized projection, not the preserved original.
        let outcome = integration
            .commit_revision(VaultRevision {
                projection: "projection v2",
                document_ref: "doc-1",
                version_ref: "ver-2",
                parent_version: "ver-1",
                expected_active_version: "ver-1",
                review_required: false,
                index_collection: "documents",
            })
            .unwrap();

        assert_eq!(outcome.previous_active_version, Some("ver-1".to_string()));
        assert_eq!(outcome.active_version, "ver-2");
        assert_eq!(
            integration
                .version_record("ver-2")
                .unwrap()
                .unwrap()
                .approval_state,
            "approved"
        );

        // Read both versions
        let mut output = Zeroizing::new(Vec::new());
        integration.read_original("ver-1", &mut output).unwrap();
        assert_eq!(output.as_slice(), v1_bytes);

        integration.read_original("ver-2", &mut output).unwrap();
        assert_eq!(output.as_slice(), v1_bytes);
    }

    #[tokio::test]
    async fn integration_rejects_wrong_active_version() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let key_resolver = test_key_resolver();
        let mut integration = VaultIntegration::open(
            root,
            key_resolver,
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .unwrap();

        // First version
        integration
            .ingest_document(VaultIngest {
                document_bytes: b"v1",
                projection: "p1",
                document_ref: "doc-1",
                version_ref: "ver-1",
                parent_version: None,
                expected_active_version: None,
                review_required: false,
                index_collection: "documents",
            })
            .unwrap();

        // Try to commit ver-2 with wrong expected active version
        let result = integration.ingest_document(VaultIngest {
            document_bytes: b"v2",
            projection: "p2",
            document_ref: "doc-1",
            version_ref: "ver-2",
            parent_version: Some("ver-1"),
            expected_active_version: Some("ver-99"), // wrong expectation
            review_required: false,
            index_collection: "documents",
        });

        assert!(result.is_err());
        match result.unwrap_err() {
            VaultIntegrationError::SqliteVault(
                crate::sqlite_vault::VaultError::ActiveVersionConflict { .. },
            ) => {}
            e => panic!("expected ActiveVersionConflict, got {e:?}"),
        }
    }

    #[tokio::test]
    async fn integration_rejects_revision_parent_from_another_document() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let key_resolver = test_key_resolver();
        let mut integration = VaultIntegration::open(
            root,
            key_resolver,
            "install-test".to_string(),
            "vault-test".to_string(),
            "tenant-test".to_string(),
            "test-config-hash".to_string(),
            VaultLimits::default(),
        )
        .unwrap();
        integration
            .ingest_document(VaultIngest {
                document_bytes: b"source",
                projection: "projection",
                document_ref: "doc-source",
                version_ref: "ver-source",
                parent_version: None,
                expected_active_version: None,
                review_required: false,
                index_collection: "documents",
            })
            .unwrap();

        let result = integration.ingest_document(VaultIngest {
            document_bytes: b"forged revision",
            projection: "projection",
            document_ref: "doc-other",
            version_ref: "ver-other",
            parent_version: Some("ver-source"),
            expected_active_version: None,
            review_required: false,
            index_collection: "documents",
        });

        assert!(matches!(
            result,
            Err(VaultIntegrationError::SqliteVault(
                crate::sqlite_vault::VaultError::ParentDocumentMismatch { .. }
            ))
        ));
        assert!(!integration
            .active_documents()
            .unwrap()
            .iter()
            .any(|(document_ref, _)| document_ref == "doc-other"));
        assert_eq!(integration.audit_tip().unwrap().seq, 1);
    }

    #[tokio::test]
    async fn integration_restart_persists_data() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        let key_resolver = test_key_resolver();
        // First session: ingest
        {
            let mut integration = VaultIntegration::open(
                root,
                test_key_resolver(),
                "install-test".to_string(),
                "vault-test".to_string(),
                "tenant-test".to_string(),
                "test-config-hash".to_string(),
                VaultLimits::default(),
            )
            .unwrap();

            integration
                .ingest_document(VaultIngest {
                    document_bytes: b"persistent content",
                    projection: "projection",
                    document_ref: "doc-1",
                    version_ref: "ver-1",
                    parent_version: None,
                    expected_active_version: None,
                    review_required: false,
                    index_collection: "documents",
                })
                .unwrap();
        }

        // Second session: reopen and read
        {
            let integration = VaultIntegration::open(
                root,
                key_resolver,
                "install-test".to_string(),
                "vault-test".to_string(),
                "tenant-test".to_string(),
                "test-config-hash".to_string(),
                VaultLimits::default(),
            )
            .unwrap();

            let mut output = Zeroizing::new(Vec::new());
            integration.read_original("ver-1", &mut output).unwrap();
            assert_eq!(output.as_slice(), b"persistent content");
            assert_eq!(
                integration.active_documents().unwrap(),
                vec![("doc-1".to_owned(), "ver-1".to_owned())]
            );
            assert_eq!(integration.read_projection("ver-1").unwrap(), "projection");
        }
    }
}
