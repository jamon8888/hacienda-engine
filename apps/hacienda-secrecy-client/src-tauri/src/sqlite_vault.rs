//! Foundation SQLite store for the Wayfinder #145 local vault.
//!
//! This module is the **foundation** (plan PR A) described in
//! `docs/wayfinder/145-sqlite-vault-plan.md`: one native SQLite database that
//! carries, for every committed document version, the already-encrypted
//! original, the catalogue row, the pointer to the active version of the
//! document, one audit event and the intent to index that version — all written
//! by **one** transaction (`BEGIN IMMEDIATE … COMMIT`).
//!
//! # What this module deliberately does not do
//!
//! * **It does not encrypt.** It receives ciphertext that the caller's AEAD
//!   codec has already produced and authenticated, and stores those bytes
//!   verbatim. There is no key, no keyring and no plaintext path in this file:
//!   `local_vault.rs` (the codec) and the OS keyring stay outside it.
//! * **It does not wire itself into Tauri.** `main.rs` is out of scope for this
//!   change. The module is written so that a later change can add
//!   `mod sqlite_vault;` and hand a `SqliteVault` to the command layer.
//! * **It does not index anything.** The canonical commit records the *intent*
//!   to index (`index_work.state = 'planned'`). The derived LanceDB write and
//!   its acknowledgement are plan PR B and are deliberately absent, so
//!   `versions.index_state` can only ever be `index_pending` here.
//! * **It does not re-implement the Hacienda audit chain.** It stores the
//!   entries the Hacienda chain mints (`hacienda_core::audit::AuditEntry`) and
//!   checks that each one extends the persisted tip, using Hacienda's own hash
//!   function. See "Audit boundary" below.
//!
//! # Storage model
//!
//! One file, four tables, one transaction:
//!
//! | Table | Holds | Written by |
//! |---|---|---|
//! | `vault_meta` | schema version, installation/vault/tenant identity, audit config hash, ceilings | `init` only |
//! | `documents` | one row per document, with the pointer to its **active** version | canonical commit (CAS) |
//! | `versions` | one row per immutable version: encrypted payload and catalogue, digests, the three orthogonal state axes | canonical commit |
//! | `index_work` | the durable intent to index a version | canonical commit |
//! | `audit` | the Hacienda audit entries, in chain order | canonical commit |
//!
//! The three state axes stay orthogonal, as the plan requires: `save_state`
//! (only the canonical commit decides it), `approval_state` (a human review
//! decision, never a consequence of indexing) and `index_state` (only the real
//! index verification decides it — not this module).
//!
//! # Durability posture
//!
//! Every connection is configured and then **verified**: `journal_mode=WAL`,
//! `synchronous=FULL` (value `2`), `foreign_keys=ON`, and a bounded
//! `busy_timeout`. A connection that cannot hold those settings fails closed
//! instead of silently running with weaker guarantees. `WAL` + `FULL` is the
//! configuration the SQLite documentation calls ACID; it is a *documented
//! guarantee*, not a local proof of survival across a power cut, and nothing
//! here claims more than that.
//!
//! # Ceilings and the read path
//!
//! Both blobs are read through a SQLite **blob handle** opened inside a
//! deferred read transaction: the handle reports the exact stored size, the
//! size is compared with the ceiling **before** any buffer is allocated, and
//! the read happens in the same snapshot that produced the size. A separate
//! `SELECT length(…)` followed by a `SELECT bytes` would leave a window in
//! which another process changes the value between the check and the
//! allocation; this path does not have that window.
//!
//! The ceilings are a policy decision, not a measured fact: the plan lists
//! "256 MiB per original" as an *unvalidated hypothesis*, and the SQLite WAL
//! documentation warns against very large transactions. The defaults below are
//! therefore explicit, configurable and documented as provisional; the product
//! still has to arbitrate them.
//!
//! # Audit boundary
//!
//! The Hacienda audit chain is a tamper-evident chain of redaction records
//! (`hacienda_core::audit::AuditChain`). This module does not own that chain:
//! the **caller** mints the entry (for example with `AuditChain::push`, using
//! `RedactionAction::Custom("vault.commit")` and `EntitySource::Manual` for a
//! vault event), and the vault stores it inside the canonical transaction.
//!
//! What the vault guarantees, using Hacienda's own primitives:
//!
//! * the entry's `config_hash` equals the `audit_config_hash` recorded in
//!   `vault_meta` at `init` time;
//! * the entry's `chain_hash` equals `hacienda_core::audit::compute_chain_hash`
//!   over the **persisted tip** and the entry's sequence number — so an entry
//!   that does not extend the chain is refused, and the commit rolls back;
//! * the stored entries can be re-read in chain order and verified with
//!   `hacienda_core::audit::verify_entries` ([`SqliteVault::verify_audit_chain`]).
//!
//! The semantic mapping "this vault operation deserves this audit entry" is
//! **not** in this module: it belongs to the integration layer that owns the
//! `AuditChain`. This module refuses to invent an audit format of its own.
//!
//! # Integration sketch (later change, out of scope here)
//!
//! ```ignore
//! // src-tauri/src/main.rs
//! mod sqlite_vault;
//! use sqlite_vault::{SqliteVault, VaultIdentity, VaultLimits, VersionCommit};
//!
//! let identity = VaultIdentity {
//!     installation_id: installation_id.clone(),
//!     vault_id: vault_id.clone(),
//!     tenant: tenant.to_string(),
//!     audit_config_hash: audit_config.config_hash.clone(),
//! };
//! let mut vault = SqliteVault::open_existing(&db_path, Some(&identity), VaultLimits::default())?;
//!
//! let tip = vault.audit_tip()?;
//! let entry = audit_chain.push(AuditEntryInput { /* … */ }); // minted against `tip`
//! let outcome = vault.commit_version(&VersionCommit {
//!     document_ref: "doc-1",
//!     version_ref: "v1",
//!     parent_version: None,
//!     expected_active_version: None, // first import: the active pointer must be NULL
//!     encrypted_payload: &ciphertext,
//!     encrypted_projection: &encrypted_catalogue_blob,
//!     key_id: "local",
//!     approval_state: ApprovalState::NeedsReview,
//!     index_collection: "documents",
//!     audit_entry: entry,
//! })?;
//! ```
//!
//! `SqliteVault` owns a `rusqlite::Connection`, which is `Send` but not `Sync`:
//! the command layer is expected to hold it behind a `Mutex`, the way the rest
//! of the client already holds its shared state.
//!
//! # Commands
//!
//! Once `main.rs` declares `mod sqlite_vault;`, the module is covered by the
//! client's own gates:
//!
//! ```sh
//! cargo test --manifest-path apps/hacienda-secrecy-client/src-tauri/Cargo.toml sqlite_vault
//! cargo fmt --manifest-path apps/hacienda-secrecy-client/src-tauri/Cargo.toml -- --check
//! ```
//!
//! The Tauri client needs GTK/WebKit to build, so the module is also compiled
//! and exercised by a standalone harness that includes this very file (no
//! copy, no substitute):
//!
//! ```sh
//! cd /tmp/wf145-sqlite-vault-harness
//! cargo test --offline
//! ```
//!
//! The harness pins the same versions as the client: `rusqlite 0.42.0`
//! (`bundled`, SQLite 3.54.1 through `libsqlite3-sys 0.40.0`), `hacienda-core`
//! for the audit contract, `sha2 0.10` and `serde_json 1`.

#![allow(dead_code)]

use hacienda_core::audit::{
    compute_chain_hash, verify_entries, AuditEntry, AuditError, ChainHashFields, GENESIS_HASH,
};
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use serde_json::Error as JsonError;
use sha2::{Digest, Sha256};
use std::{
    fmt, fs,
    io::Read,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Schema version recorded in `vault_meta`.
///
/// A change to the DDL below must bump this value; `open_existing` refuses a
/// database whose schema version it does not know, instead of guessing.
pub const SCHEMA_VERSION: i64 = 3;
/// Schema version of the encrypted catalogue before the dossier-state migration.
pub const ENCRYPTED_CATALOGUE_SCHEMA_VERSION: i64 = 2;
const PREVIOUS_SCHEMA_VERSION: i64 = ENCRYPTED_CATALOGUE_SCHEMA_VERSION;
const MAX_DOSSIER_STATE_BYTES: usize = 8 * 1024 * 1024;

/// Maximum length, in bytes, of an opaque reference (document, version, key id).
pub const MAX_REF_BYTES: usize = 128;

/// Default ceiling for one encrypted payload (ciphertext bytes): 64 MiB.
///
/// Provisional: the plan treats "256 MiB per original" as an unvalidated
/// hypothesis, and the SQLite WAL documentation warns against very large
/// transactions. Override it through [`VaultLimits`].
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Default ceiling for the stored token-only projection: 8 MiB.
///
/// Provisional, for the same reason as [`DEFAULT_MAX_PAYLOAD_BYTES`].
pub const DEFAULT_MAX_PROJECTION_BYTES: usize = 8 * 1024 * 1024;

/// Default bounded busy timeout: five seconds.
///
/// A contended writer fails closed with `SQLITE_BUSY` after this delay; the
/// store never falls back to a blank database to "make progress".
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// SQLite's `PRAGMA synchronous` value for `FULL`.
const SYNCHRONOUS_FULL: i64 = 2;

/// The `journal_mode` this store requires.
const REQUIRED_JOURNAL_MODE: &str = "wal";

/// Ceilings and timings applied by one vault instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VaultLimits {
    /// Maximum size, in bytes, of one encrypted payload.
    pub max_payload_bytes: usize,
    /// Maximum size, in bytes, of the stored token-only projection.
    pub max_projection_bytes: usize,
    /// Bounded `busy_timeout` applied to every connection.
    pub busy_timeout: Duration,
}

impl Default for VaultLimits {
    fn default() -> Self {
        Self {
            max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            max_projection_bytes: DEFAULT_MAX_PROJECTION_BYTES,
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
        }
    }
}

/// The non-secret identity a vault is bound to.
///
/// None of these values is a key: `installation_id`, `vault_id` and `tenant`
/// identify *which* vault is being opened, `audit_config_hash` pins the
/// configuration the audit chain was minted under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultIdentity {
    /// Identifier of the installation that owns this vault.
    pub installation_id: String,
    /// Identifier of this vault.
    pub vault_id: String,
    /// The effective tenant. One vault holds one tenant.
    pub tenant: String,
    /// The `config_hash` every stored audit entry must carry.
    pub audit_config_hash: String,
}

/// The human review state of a version.
///
/// Orthogonal to `save_state` and `index_state`: a version can be saved and
/// still need a review, and indexing never approves anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalState {
    /// Saved, but not publishable until a human approves it.
    NeedsReview,
    /// Saved and approved by an already-validated policy decision.
    Approved,
}

impl ApprovalState {
    fn as_str(self) -> &'static str {
        match self {
            ApprovalState::NeedsReview => "needs_review",
            ApprovalState::Approved => "approved",
        }
    }
}

/// The input of the canonical transaction.
#[derive(Debug, Clone)]
pub struct VersionCommit<'a> {
    /// Opaque document reference. The vault never interprets it.
    pub document_ref: &'a str,
    /// Opaque, immutable version reference.
    pub version_ref: &'a str,
    /// The version this one derives from, when there is one.
    pub parent_version: Option<&'a str>,
    /// Compare-and-swap precondition on the document's active version.
    ///
    /// `None` means "the document must have **no** active version yet" — the
    /// first import. It is not a wildcard: the store never bumps the active
    /// pointer without an explicit expectation.
    pub expected_active_version: Option<&'a str>,
    /// The already-encrypted and authenticated original. Stored verbatim.
    pub encrypted_payload: &'a [u8],
    /// The already-encrypted token-only projection. Stored verbatim.
    pub encrypted_projection: &'a [u8],
    /// The non-secret identifier of the key that produced the ciphertext.
    pub key_id: &'a str,
    /// The review state of this version.
    pub approval_state: ApprovalState,
    /// The opaque name of the derived index collection to index into.
    pub index_collection: &'a str,
    /// The Hacienda audit entry for this commit, minted by the caller against
    /// the tip returned by [`SqliteVault::audit_tip`].
    pub audit_entry: &'a AuditEntry,
}

/// What a successful canonical commit produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitOutcome {
    /// The document the version belongs to.
    pub document_ref: String,
    /// The committed version.
    pub version_ref: String,
    /// The active version before the commit.
    pub previous_active_version: Option<String>,
    /// The active version after the commit.
    pub active_version: String,
    /// Sequence number of the audit entry inside the chain.
    pub audit_seq: u64,
    /// Size, in bytes, of the stored ciphertext.
    pub payload_len: usize,
    /// State of the indexing intent (`planned`).
    pub index_state: String,
}

/// The catalogue metadata of one version, without its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionRecord {
    /// The document the version belongs to.
    pub document_ref: String,
    /// The version reference.
    pub version_ref: String,
    /// The version this one derives from.
    pub parent_version: Option<String>,
    /// `saved` or `quarantined`.
    pub save_state: String,
    /// `needs_review` or `approved`.
    pub approval_state: String,
    /// `index_pending`, `indexed` or `index_stale`.
    pub index_state: String,
    /// Size, in bytes, of the stored ciphertext.
    pub payload_len: i64,
    /// SHA-256 of the stored ciphertext, lowercase hex.
    pub payload_sha256: String,
    /// Size, in bytes, of the stored projection.
    pub projection_len: i64,
    /// SHA-256 of the stored projection, lowercase hex.
    pub projection_sha256: String,
    /// The non-secret key identifier.
    pub key_id: String,
    /// Creation time, Unix milliseconds.
    pub created_at_ms: i64,
}

/// One durable indexing intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexWork {
    /// The version to index.
    pub version_ref: String,
    /// The document the version belongs to.
    pub document_ref: String,
    /// `planned`, `running`, `done` or `failed`.
    pub state: String,
    /// The opaque collection name.
    pub collection: String,
    /// The embedding provenance, once known.
    pub embedding_provenance: Option<String>,
    /// How many times the task was attempted.
    pub attempt: i64,
    /// An opaque failure marker — never the document content.
    pub last_error_opaque: Option<String>,
    /// Creation time, Unix milliseconds.
    pub created_at_ms: i64,
    /// Last update time, Unix milliseconds.
    pub updated_at_ms: i64,
}

/// The current tip of the persisted audit chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditTip {
    /// The sequence number the next entry will occupy.
    pub seq: u64,
    /// The chain hash the next entry must extend.
    pub chain_hash: String,
}

/// Every failure this module can report.
#[derive(Debug)]
pub enum VaultError {
    /// The SQLite layer failed.
    Sqlite(rusqlite::Error),
    /// A filesystem operation failed.
    Io(std::io::Error),
    /// `init` refused to touch an existing, non-empty database file.
    AlreadyInitialized {
        /// Path of the refused database.
        path: String,
    },
    /// `open_existing` found no vault at that path.
    NotInitialized {
        /// Path of the missing vault.
        path: String,
    },
    /// The database was written by a different identity than the caller expects.
    IdentityMismatch {
        /// Which field disagreed.
        field: &'static str,
        /// The expected value.
        expected: String,
        /// The value found in the database.
        actual: String,
    },
    /// The database schema version is not the one this module speaks.
    SchemaVersionMismatch {
        /// The version this module speaks.
        expected: i64,
        /// The version found in the database.
        found: i64,
    },
    /// A required SQLite setting could not be applied or did not hold.
    PragmaMismatch {
        /// Which setting.
        pragma: &'static str,
        /// The value this module requires.
        expected: String,
        /// The value actually observed.
        found: String,
    },
    /// An opaque reference was empty, too long or not printable.
    InvalidReference {
        /// Which field was rejected.
        field: &'static str,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// The payload exceeds the configured ceiling.
    PayloadTooLarge {
        /// The configured ceiling.
        limit: usize,
        /// The size that was found.
        actual: usize,
    },
    /// The projection exceeds the configured ceiling.
    ProjectionTooLarge {
        /// The configured ceiling.
        limit: usize,
        /// The size that was found.
        actual: usize,
    },
    /// The stored ciphertext does not match its recorded digest.
    PayloadDigestMismatch {
        /// The version that was read.
        version_ref: String,
    },
    /// The stored value does not match its recorded length.
    StoredLengthMismatch {
        /// Which value was read (`payload` or `projection`).
        field: &'static str,
        /// The version that was read.
        version_ref: String,
        /// The length recorded in the catalogue.
        expected: i64,
        /// The length that was read.
        actual: i64,
    },
    /// The stored projection does not match its recorded digest.
    ProjectionDigestMismatch {
        /// The version that was read.
        version_ref: String,
    },
    /// The compare-and-swap on the active version failed.
    ActiveVersionConflict {
        /// The document whose active pointer was compared.
        document_ref: String,
        /// The version the caller expected to be active.
        expected: Option<String>,
        /// The version that is active.
        observed: Option<String>,
    },
    /// The supplied audit entry does not extend the persisted chain.
    AuditChainInvalid {
        /// The hash the entry should have carried.
        expected: String,
        /// The hash the entry carried.
        actual: String,
    },
    /// The supplied audit entry was minted under another configuration.
    AuditConfigMismatch {
        /// The configuration hash this vault pins.
        expected: String,
        /// The configuration hash the entry carries.
        actual: String,
    },
    /// The supplied audit entry does not occupy the next sequence number.
    AuditSequenceConflict {
        /// The sequence number the next entry must carry.
        expected: u64,
        /// The sequence number the entry was minted for.
        found: u64,
    },
    /// An audit entry could not be serialized or deserialized.
    AuditJson(JsonError),
    /// The audit chain did not verify.
    Audit(AuditError),
    /// No version carries that reference.
    UnknownVersion {
        /// The reference that was looked up.
        reference: String,
    },
    /// A revision points to a version belonging to another document.
    ParentDocumentMismatch {
        /// The parent version that was rejected.
        version_ref: String,
        /// The document receiving the revision.
        document_ref: String,
    },
    /// No document carries that reference.
    UnknownDocument {
        /// The reference that was looked up.
        reference: String,
    },
    /// A version with that reference already exists.
    DuplicateVersion {
        /// The reference that was rejected.
        reference: String,
    },
    /// A stored value was not valid UTF-8.
    InvalidUtf8 {
        /// Which value was rejected.
        field: &'static str,
    },
    /// The persisted vault key check is not a 32-byte value.
    KeyCheckInvalid,
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VaultError::Sqlite(source) => write!(f, "sqlite failure: {source}"),
            VaultError::Io(source) => write!(f, "filesystem failure: {source}"),
            VaultError::AlreadyInitialized { path } => {
                write!(f, "refusing to initialise over an existing database: {path}")
            }
            VaultError::NotInitialized { path } => {
                write!(f, "no vault found at this path: {path}")
            }
            VaultError::IdentityMismatch {
                field,
                expected,
                actual,
            } => write!(
                f,
                "vault identity mismatch on '{field}': expected '{expected}', found '{actual}'"
            ),
            VaultError::SchemaVersionMismatch { expected, found } => write!(
                f,
                "unsupported vault schema version: expected {expected}, found {found}"
            ),
            VaultError::PragmaMismatch {
                pragma,
                expected,
                found,
            } => write!(
                f,
                "sqlite setting '{pragma}' is '{found}' but this vault requires '{expected}'"
            ),
            VaultError::InvalidReference { field, reason } => {
                write!(f, "invalid reference for '{field}': {reason}")
            }
            VaultError::PayloadTooLarge { limit, actual } => write!(
                f,
                "encrypted payload is {actual} bytes, over the {limit} byte ceiling"
            ),
            VaultError::ProjectionTooLarge { limit, actual } => write!(
                f,
                "projection is {actual} bytes, over the {limit} byte ceiling"
            ),
            VaultError::PayloadDigestMismatch { version_ref } => {
                write!(f, "payload digest mismatch for version '{version_ref}'")
            }
            VaultError::StoredLengthMismatch {
                field,
                version_ref,
                expected,
                actual,
            } => write!(
                f,
                "{field} length mismatch for version '{version_ref}': recorded {expected}, read {actual}"
            ),
            VaultError::ProjectionDigestMismatch { version_ref } => {
                write!(f, "projection digest mismatch for version '{version_ref}'")
            }
            VaultError::ActiveVersionConflict {
                document_ref,
                expected,
                observed,
            } => write!(
                f,
                "active version conflict on document '{document_ref}': expected {:?}, found {:?}",
                expected, observed
            ),
            VaultError::AuditChainInvalid { expected, actual } => write!(
                f,
                "audit entry does not extend the chain: expected hash '{expected}', found '{actual}'"
            ),
            VaultError::AuditConfigMismatch { expected, actual } => write!(
                f,
                "audit entry was minted under config '{actual}' but this vault pins '{expected}'"
            ),
            VaultError::AuditSequenceConflict { expected, found } => write!(
                f,
                "audit entry occupies sequence {found} but the chain expects {expected}"
            ),
            VaultError::AuditJson(source) => write!(f, "audit entry serialization failure: {source}"),
            VaultError::Audit(source) => write!(f, "audit chain failure: {source}"),
            VaultError::UnknownVersion { reference } => {
                write!(f, "no version with reference '{reference}'")
            }
            VaultError::ParentDocumentMismatch {
                version_ref,
                document_ref,
            } => write!(
                f,
                "parent version '{version_ref}' does not belong to document '{document_ref}'"
            ),
            VaultError::UnknownDocument { reference } => {
                write!(f, "no document with reference '{reference}'")
            }
            VaultError::DuplicateVersion { reference } => {
                write!(f, "version '{reference}' already exists")
            }
            VaultError::InvalidUtf8 { field } => {
                write!(f, "stored value for '{field}' is not valid UTF-8")
            }
            VaultError::KeyCheckInvalid => write!(f, "stored vault key check is invalid"),
        }
    }
}

impl std::error::Error for VaultError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            VaultError::Sqlite(source) => Some(source),
            VaultError::Io(source) => Some(source),
            VaultError::AuditJson(source) => Some(source),
            VaultError::Audit(source) => Some(source),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for VaultError {
    fn from(source: rusqlite::Error) -> Self {
        VaultError::Sqlite(source)
    }
}

impl From<std::io::Error> for VaultError {
    fn from(source: std::io::Error) -> Self {
        VaultError::Io(source)
    }
}

impl From<JsonError> for VaultError {
    fn from(source: JsonError) -> Self {
        VaultError::AuditJson(source)
    }
}

impl From<AuditError> for VaultError {
    fn from(source: AuditError) -> Self {
        VaultError::Audit(source)
    }
}

/// A native SQLite vault.
///
/// The connection is configured and verified at construction time. The type
/// owns a `rusqlite::Connection`, which is `Send` but not `Sync`: hold it
/// behind a `Mutex` when several tasks share it.
pub struct SqliteVault {
    conn: Connection,
    limits: VaultLimits,
    identity: VaultIdentity,
}

impl fmt::Debug for SqliteVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteVault")
            .field("limits", &self.limits)
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

impl SqliteVault {
    /// Read a vault's persisted identity before applying a schema migration.
    pub fn read_stored_identity(path: &Path) -> Result<Option<VaultIdentity>, VaultError> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let has_meta: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'vault_meta'",
            [],
            |row| row.get(0),
        )?;
        if has_meta == 0 {
            return Ok(None);
        }
        let identity = conn.query_row(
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
        )?;
        Ok(Some(identity))
    }

    /// Maximum number of bytes stored for an encrypted catalogue blob.
    pub fn max_projection_bytes(&self) -> usize {
        self.limits.max_projection_bytes
    }

    /// Create a **new** vault at `path`.
    ///
    /// This is the only function that creates schema. It refuses to run over
    /// any existing SQLite file with user objects, while allowing recovery of a
    /// valid but schema-less file left by an interrupted first initialization.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::AlreadyInitialized`] when the path already holds
    /// user objects, and [`VaultError::PragmaMismatch`] when the required SQLite
    /// settings cannot be applied.
    pub fn init(
        path: &Path,
        identity: &VaultIdentity,
        limits: VaultLimits,
    ) -> Result<Self, VaultError> {
        validate_identity(identity)?;
        if path.exists() {
            let size = fs::metadata(path)?.len();
            if size > 0 {
                let existing = Connection::open_with_flags(
                    path,
                    OpenFlags::SQLITE_OPEN_READ_WRITE
                        | OpenFlags::SQLITE_OPEN_NO_MUTEX
                        | OpenFlags::SQLITE_OPEN_URI,
                )?;
                let user_objects: i64 = existing.query_row(
                    "SELECT count(*) FROM sqlite_master
                     WHERE name NOT GLOB 'sqlite_*'",
                    [],
                    |row| row.get(0),
                )?;
                if user_objects != 0 {
                    return Err(VaultError::AlreadyInitialized {
                        path: path.display().to_string(),
                    });
                }
            }
        }

        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        configure_connection(&conn, limits.busy_timeout)?;

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(&schema_sql(limits))?;
        tx.execute(
            "INSERT INTO vault_meta
             (id, schema_version, installation_id, vault_id, tenant, audit_config_hash,
              max_payload_bytes, max_projection_bytes, created_at_ms)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                SCHEMA_VERSION,
                identity.installation_id,
                identity.vault_id,
                identity.tenant,
                identity.audit_config_hash,
                limits.max_payload_bytes as i64,
                limits.max_projection_bytes as i64,
                now_ms(),
            ],
        )?;
        tx.commit()?;

        verify_connection_settings(&conn)?;
        Ok(Self {
            conn,
            limits,
            identity: identity.clone(),
        })
    }

    /// Open an **existing** vault at `path`.
    ///
    /// This function never creates anything: a missing file, a missing schema
    /// or an unknown schema version is an error, never a fresh database.
    /// When `expected_identity` is given, the identity recorded in
    /// `vault_meta` must match it exactly.
    ///
    /// The effective ceilings are the smaller of the requested ones and the
    /// ones recorded at `init` time: opening a vault can never loosen the
    /// limit its data was written under.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::NotInitialized`] when there is no vault at
    /// `path`, [`VaultError::IdentityMismatch`] when the identity differs and
    /// [`VaultError::SchemaVersionMismatch`] when the schema is unknown. It
    /// validates an existing schema without migrating it.
    pub fn open_existing(
        path: &Path,
        expected_identity: Option<&VaultIdentity>,
        limits: VaultLimits,
    ) -> Result<Self, VaultError> {
        if !path.exists() {
            return Err(VaultError::NotInitialized {
                path: path.display().to_string(),
            });
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        configure_connection(&conn, limits.busy_timeout)?;
        verify_connection_settings(&conn)?;

        let has_meta: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'vault_meta'",
            [],
            |row| row.get(0),
        )?;
        if has_meta == 0 {
            return Err(VaultError::NotInitialized {
                path: path.display().to_string(),
            });
        }

        let meta: (i64, String, String, String, String, i64, i64) = conn.query_row(
            "SELECT schema_version, installation_id, vault_id, tenant, audit_config_hash,
                    max_payload_bytes, max_projection_bytes
             FROM vault_meta WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )?;
        let (
            schema_version,
            installation_id,
            vault_id,
            tenant,
            audit_config_hash,
            stored_max_payload,
            stored_max_projection,
        ) = meta;
        if schema_version != SCHEMA_VERSION && schema_version != PREVIOUS_SCHEMA_VERSION {
            return Err(VaultError::SchemaVersionMismatch {
                expected: SCHEMA_VERSION,
                found: schema_version,
            });
        }

        let identity = VaultIdentity {
            installation_id,
            vault_id,
            tenant,
            audit_config_hash,
        };
        if let Some(expected) = expected_identity {
            compare_identity(
                "installation_id",
                &expected.installation_id,
                &identity.installation_id,
            )?;
            compare_identity("vault_id", &expected.vault_id, &identity.vault_id)?;
            compare_identity("tenant", &expected.tenant, &identity.tenant)?;
            compare_identity(
                "audit_config_hash",
                &expected.audit_config_hash,
                &identity.audit_config_hash,
            )?;
        }

        let limits = VaultLimits {
            max_payload_bytes: limits.max_payload_bytes.min(stored_max_payload as usize),
            max_projection_bytes: limits
                .max_projection_bytes
                .min(stored_max_projection as usize),
            busy_timeout: limits.busy_timeout,
        };

        Ok(Self {
            conn,
            limits,
            identity,
        })
    }

    pub(crate) fn migrate_dossier_state_schema(&mut self) -> Result<(), VaultError> {
        let schema_version: i64 = self.conn.query_row(
            "SELECT schema_version FROM vault_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        if schema_version == PREVIOUS_SCHEMA_VERSION {
            migrate_v2_to_v3(&mut self.conn)?;
        } else if schema_version != SCHEMA_VERSION {
            return Err(VaultError::SchemaVersionMismatch {
                expected: SCHEMA_VERSION,
                found: schema_version,
            });
        }
        Ok(())
    }

    /// The identity this vault is bound to.
    pub fn identity(&self) -> &VaultIdentity {
        &self.identity
    }

    /// The ceilings this instance applies.
    pub fn limits(&self) -> &VaultLimits {
        &self.limits
    }

    /// The current tip of the persisted audit chain.
    ///
    /// The caller mints the next entry against this tip; the canonical commit
    /// re-checks it inside the transaction, so a chain that moved in between
    /// is refused instead of being forked.
    pub fn audit_tip(&self) -> Result<AuditTip, VaultError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let (seq, chain_hash) = audit_tip_in(&tx)?;
        tx.rollback()?;
        Ok(AuditTip { seq, chain_hash })
    }

    /// The canonical commit: payload, catalogue, active-version CAS, audit
    /// event and indexing intent, in **one** transaction.
    ///
    /// The compare-and-swap is scoped to the document: the update only fires
    /// when the document's active version is exactly the expected one, and
    /// `None` (first import) only matches a `NULL` active pointer. Any
    /// failure — a stale expectation, an audit entry that does not extend the
    /// chain, a duplicate version — rolls the whole transaction back: there is
    /// no state in which the payload is stored without its catalogue row, its
    /// audit event or its indexing intent.
    ///
    /// # Errors
    ///
    /// See [`VaultError`]. The transaction is rolled back on every error path.
    pub fn commit_version(
        &mut self,
        commit: &VersionCommit<'_>,
    ) -> Result<CommitOutcome, VaultError> {
        self.commit_version_inner(commit, None)
    }

    /// Commit a document version and its encrypted dossier snapshot atomically.
    pub fn commit_version_with_dossier_state(
        &mut self,
        commit: &VersionCommit<'_>,
        encrypted_dossier_state: &[u8],
    ) -> Result<CommitOutcome, VaultError> {
        validate_dossier_state(encrypted_dossier_state)?;
        self.commit_version_inner(commit, Some(encrypted_dossier_state))
    }

    fn commit_version_inner(
        &mut self,
        commit: &VersionCommit<'_>,
        encrypted_dossier_state: Option<&[u8]>,
    ) -> Result<CommitOutcome, VaultError> {
        self.validate_commit(commit)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();

        // (1) The audit chain tip, read inside the transaction.
        let (audit_seq, prev_chain_hash) = audit_tip_in(&tx)?;
        validate_audit_entry(
            commit.audit_entry,
            &prev_chain_hash,
            audit_seq,
            &self.identity.audit_config_hash,
        )?;

        // (2) The document row, created on first import with a NULL active
        //     pointer.
        tx.execute(
            "INSERT INTO documents (document_ref, tenant, active_version, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, NULL, ?3, ?3)
             ON CONFLICT(document_ref) DO NOTHING",
            params![commit.document_ref, self.identity.tenant, now],
        )?;
        let tenant: String = tx.query_row(
            "SELECT tenant FROM documents WHERE document_ref = ?1",
            params![commit.document_ref],
            |row| row.get(0),
        )?;
        if tenant != self.identity.tenant {
            return Err(VaultError::IdentityMismatch {
                field: "tenant",
                expected: self.identity.tenant.clone(),
                actual: tenant,
            });
        }

        // (3) The parent version, when there is one, must already exist.
        if let Some(parent) = commit.parent_version {
            let parent_document: Option<String> = tx
                .query_row(
                    "SELECT document_ref FROM versions WHERE version_ref = ?1",
                    params![parent],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(parent_document) = parent_document else {
                return Err(VaultError::UnknownVersion {
                    reference: parent.to_string(),
                });
            };
            if parent_document != commit.document_ref {
                return Err(VaultError::ParentDocumentMismatch {
                    version_ref: parent.to_string(),
                    document_ref: commit.document_ref.to_string(),
                });
            }
        }

        // (4) The version row: the encrypted payload and the catalogue entry.
        let existing: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM versions WHERE version_ref = ?1",
                params![commit.version_ref],
                |row| row.get(0),
            )
            .optional()?;
        if existing.is_some() {
            return Err(VaultError::DuplicateVersion {
                reference: commit.version_ref.to_string(),
            });
        }
        let payload_digest = sha256_hex(commit.encrypted_payload);
        let projection_bytes = commit.encrypted_projection;
        let projection_digest = sha256_hex(projection_bytes);
        let inserted = tx.execute(
            "INSERT INTO versions
             (version_ref, document_ref, parent_version, save_state, approval_state, index_state,
              encrypted_payload, payload_len, payload_sha256,
              projection, projection_len, projection_sha256, key_id, created_at_ms)
             VALUES (?1, ?2, ?3, 'saved', ?4, 'index_pending',
                     ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                commit.version_ref,
                commit.document_ref,
                commit.parent_version,
                commit.approval_state.as_str(),
                commit.encrypted_payload,
                commit.encrypted_payload.len() as i64,
                payload_digest,
                projection_bytes,
                projection_bytes.len() as i64,
                projection_digest,
                commit.key_id,
                now,
            ],
        )?;
        if inserted != 1 {
            return Err(VaultError::DuplicateVersion {
                reference: commit.version_ref.to_string(),
            });
        }

        // (5) The compare-and-swap on the active version, scoped to the
        //     document. `IS` makes the NULL expectation of a first import
        //     match a NULL active pointer.
        let previous_active_version: Option<String> = tx.query_row(
            "SELECT active_version FROM documents WHERE document_ref = ?1",
            params![commit.document_ref],
            |row| row.get(0),
        )?;
        let changed = tx.execute(
            "UPDATE documents SET active_version = ?1, updated_at_ms = ?2
             WHERE document_ref = ?3 AND active_version IS ?4",
            params![
                commit.version_ref,
                now,
                commit.document_ref,
                commit.expected_active_version,
            ],
        )?;
        if changed != 1 {
            return Err(VaultError::ActiveVersionConflict {
                document_ref: commit.document_ref.to_string(),
                expected: commit.expected_active_version.map(str::to_owned),
                observed: previous_active_version,
            });
        }

        // (6) The indexing intent, durable and replayable.
        tx.execute(
            "INSERT INTO index_work
             (version_ref, document_ref, state, collection, embedding_provenance, attempt,
              last_error_opaque, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, 'planned', ?3, NULL, 0, NULL, ?4, ?4)",
            params![
                commit.version_ref,
                commit.document_ref,
                commit.index_collection,
                now,
            ],
        )?;

        // (7) The audit event, appended to the chain in the same transaction.
        let entry_json = serde_json::to_string(commit.audit_entry)?;
        tx.execute(
            "INSERT INTO audit (seq, prev_chain_hash, chain_hash, entry_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                audit_seq as i64,
                prev_chain_hash,
                commit.audit_entry.chain_hash,
                entry_json,
                commit.audit_entry.timestamp,
            ],
        )?;

        if let Some(encrypted) = encrypted_dossier_state {
            upsert_dossier_state(&tx, encrypted)?;
        }

        tx.commit()?;

        Ok(CommitOutcome {
            document_ref: commit.document_ref.to_string(),
            version_ref: commit.version_ref.to_string(),
            previous_active_version,
            active_version: commit.version_ref.to_string(),
            audit_seq,
            payload_len: commit.encrypted_payload.len(),
            index_state: "planned".to_string(),
        })
    }

    /// Read the encrypted payload of a version.
    ///
    /// The size is read from the blob handle and compared with the ceiling
    /// **before** any buffer is allocated, in the same read snapshot that
    /// produced the size. An oversized payload is refused, never truncated and
    /// never partially returned.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::UnknownVersion`] when the version does not exist,
    /// [`VaultError::PayloadTooLarge`] when the stored payload is over the
    /// ceiling, and the digest/length variants when the stored bytes do not
    /// match the catalogue.
    pub fn read_payload(&self, version_ref: &str) -> Result<Vec<u8>, VaultError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let row: Option<(i64, String, i64)> = tx
            .query_row(
                "SELECT id, payload_sha256, payload_len FROM versions WHERE version_ref = ?1",
                params![version_ref],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((id, digest, payload_len)) = row else {
            return Err(VaultError::UnknownVersion {
                reference: version_ref.to_string(),
            });
        };

        let mut blob = tx.blob_open("main", "versions", "encrypted_payload", id, true)?;
        let size = blob.len();
        if size > self.limits.max_payload_bytes {
            return Err(VaultError::PayloadTooLarge {
                limit: self.limits.max_payload_bytes,
                actual: size,
            });
        }
        let mut bytes = Vec::with_capacity(size);
        blob.read_to_end(&mut bytes)?;
        drop(blob);

        if sha256_hex(&bytes) != digest {
            return Err(VaultError::PayloadDigestMismatch {
                version_ref: version_ref.to_string(),
            });
        }
        if bytes.len() as i64 != payload_len {
            return Err(VaultError::StoredLengthMismatch {
                field: "payload",
                version_ref: version_ref.to_string(),
                expected: payload_len,
                actual: bytes.len() as i64,
            });
        }

        tx.rollback()?;
        Ok(bytes)
    }

    /// Return all version references in insertion order for vault key validation.
    pub fn version_refs(&self) -> Result<Vec<String>, VaultError> {
        let mut statement = self
            .conn
            .prepare("SELECT version_ref FROM versions ORDER BY id")?;
        let rows = statement.query_map([], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Read the authenticated key check, creating its table for older vaults.
    pub fn vault_key_check(&self) -> Result<Option<[u8; 32]>, VaultError> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS vault_key_check (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 check_value BLOB NOT NULL CHECK (length(check_value) = 32)
             ) STRICT;",
        )?;
        let stored: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT check_value FROM vault_key_check WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        stored
            .map(|bytes| bytes.try_into().map_err(|_| VaultError::KeyCheckInvalid))
            .transpose()
    }

    /// Establish the authenticated key check after existing originals were verified.
    pub fn establish_vault_key_check(&self, proposed: &[u8; 32]) -> Result<[u8; 32], VaultError> {
        self.conn.execute(
            "INSERT INTO vault_key_check (id, check_value) VALUES (1, ?1)
             ON CONFLICT(id) DO NOTHING",
            [proposed.as_slice()],
        )?;
        self.vault_key_check()?.ok_or(VaultError::KeyCheckInvalid)
    }

    /// Read the encrypted catalogue blob of a version.
    ///
    /// Same ceiling discipline as [`SqliteVault::read_payload`]: the stored
    /// size is known before the buffer is allocated, and the projection is
    /// returned only after it matched the ceiling and its digest. Decryption
    /// belongs to the integration layer, which has the vault key.
    pub fn read_projection_blob(&self, version_ref: &str) -> Result<Vec<u8>, VaultError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let row: Option<(i64, String, i64)> = tx
            .query_row(
                "SELECT id, projection_sha256, projection_len FROM versions WHERE version_ref = ?1",
                params![version_ref],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((id, digest, projection_len)) = row else {
            return Err(VaultError::UnknownVersion {
                reference: version_ref.to_string(),
            });
        };

        let mut blob = tx.blob_open("main", "versions", "projection", id, true)?;
        let size = blob.len();
        if size > self.limits.max_projection_bytes {
            return Err(VaultError::ProjectionTooLarge {
                limit: self.limits.max_projection_bytes,
                actual: size,
            });
        }
        let mut bytes = Vec::with_capacity(size);
        blob.read_to_end(&mut bytes)?;
        drop(blob);

        if sha256_hex(&bytes) != digest {
            return Err(VaultError::ProjectionDigestMismatch {
                version_ref: version_ref.to_string(),
            });
        }
        if bytes.len() as i64 != projection_len {
            return Err(VaultError::StoredLengthMismatch {
                field: "projection",
                version_ref: version_ref.to_string(),
                expected: projection_len,
                actual: bytes.len() as i64,
            });
        }

        tx.rollback()?;
        Ok(bytes)
    }

    /// The catalogue metadata of a version, without its payload.
    pub fn version_record(&self, version_ref: &str) -> Result<Option<VersionRecord>, VaultError> {
        let record = self
            .conn
            .query_row(
                "SELECT document_ref, version_ref, parent_version, save_state, approval_state,
                        index_state, payload_len, payload_sha256, projection_len, projection_sha256,
                        key_id, created_at_ms
                 FROM versions WHERE version_ref = ?1",
                params![version_ref],
                |row| {
                    Ok(VersionRecord {
                        document_ref: row.get(0)?,
                        version_ref: row.get(1)?,
                        parent_version: row.get(2)?,
                        save_state: row.get(3)?,
                        approval_state: row.get(4)?,
                        index_state: row.get(5)?,
                        payload_len: row.get(6)?,
                        payload_sha256: row.get(7)?,
                        projection_len: row.get(8)?,
                        projection_sha256: row.get(9)?,
                        key_id: row.get(10)?,
                        created_at_ms: row.get(11)?,
                    })
                },
            )
            .optional()?;
        Ok(record)
    }

    /// The active version of a document, if it has one.
    pub fn active_version(&self, document_ref: &str) -> Result<Option<String>, VaultError> {
        let active = self
            .conn
            .query_row(
                "SELECT active_version FROM documents WHERE document_ref = ?1",
                params![document_ref],
                |row| row.get(0),
            )
            .optional()?;
        Ok(active)
    }

    /// Opaque document references and active versions for restoring the client workspace.
    pub fn active_documents(&self) -> Result<Vec<(String, String)>, VaultError> {
        let mut statement = self.conn.prepare(
            "SELECT document_ref, active_version FROM documents \
             WHERE active_version IS NOT NULL ORDER BY document_ref",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Persist the encrypted, single active dossier snapshot.
    pub fn save_dossier_state(&mut self, encrypted: &[u8]) -> Result<(), VaultError> {
        validate_dossier_state(encrypted)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        upsert_dossier_state(&tx, encrypted)?;
        tx.commit()?;
        Ok(())
    }

    /// Read the encrypted dossier snapshot after checking its stored length and digest.
    pub fn dossier_state(&self) -> Result<Option<Vec<u8>>, VaultError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let row: Option<(i64, i64, String)> = tx
            .query_row(
                "SELECT id, state_len, state_sha256 FROM dossier_state WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((id, expected_len, expected_digest)) = row else {
            return Ok(None);
        };
        let mut blob = tx.blob_open("main", "dossier_state", "encrypted_state", id, true)?;
        let size = blob.len();
        if size == 0 || size > MAX_DOSSIER_STATE_BYTES {
            return Err(VaultError::InvalidReference {
                field: "dossier_state",
                reason: "the stored encrypted dossier state is empty or exceeds its size limit",
            });
        }
        let mut encrypted = Vec::with_capacity(size);
        blob.read_to_end(&mut encrypted)?;
        drop(blob);
        if encrypted.is_empty()
            || encrypted.len() as i64 != expected_len
            || sha256_hex(&encrypted) != expected_digest
        {
            return Err(VaultError::InvalidReference {
                field: "dossier_state",
                reason: "the stored encrypted dossier state failed integrity checks",
            });
        }
        tx.rollback()?;
        Ok(Some(encrypted))
    }

    /// Acknowledge a successfully replayed, derived LanceDB index write.
    pub fn mark_indexed(&mut self, version_ref: &str) -> Result<(), VaultError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE versions SET index_state = 'indexed' \
             WHERE version_ref = ?1 AND save_state = 'saved' AND approval_state = 'approved'",
            params![version_ref],
        )?;
        if changed != 1 {
            return Err(VaultError::UnknownVersion {
                reference: version_ref.to_owned(),
            });
        }
        let work_changed = tx.execute(
            "UPDATE index_work SET state = 'done', updated_at_ms = ?2 \
             WHERE version_ref = ?1",
            params![version_ref, now_ms()],
        )?;
        if work_changed != 1 {
            return Err(VaultError::UnknownVersion {
                reference: version_ref.to_owned(),
            });
        }
        tx.commit()?;
        Ok(())
    }

    /// The indexing intents that are still waiting to be replayed.
    ///
    /// The derived index itself lives outside this module (plan PR B); this is
    /// the durable queue that says which versions still need one.
    pub fn pending_index_work(&self) -> Result<Vec<IndexWork>, VaultError> {
        let mut statement = self.conn.prepare(
            "SELECT version_ref, document_ref, state, collection, embedding_provenance, attempt,
                    last_error_opaque, created_at_ms, updated_at_ms
             FROM index_work WHERE state = 'planned' ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(IndexWork {
                version_ref: row.get(0)?,
                document_ref: row.get(1)?,
                state: row.get(2)?,
                collection: row.get(3)?,
                embedding_provenance: row.get(4)?,
                attempt: row.get(5)?,
                last_error_opaque: row.get(6)?,
                created_at_ms: row.get(7)?,
                updated_at_ms: row.get(8)?,
            })
        })?;
        let mut work = Vec::new();
        for row in rows {
            work.push(row?);
        }
        Ok(work)
    }

    /// The stored audit entries, in chain order.
    pub fn audit_entries(&self) -> Result<Vec<AuditEntry>, VaultError> {
        let mut statement = self
            .conn
            .prepare("SELECT entry_json FROM audit ORDER BY seq")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(serde_json::from_str::<AuditEntry>(&row?)?);
        }
        Ok(entries)
    }

    /// Re-verify the whole stored audit chain with Hacienda's own verifier.
    ///
    /// Returns [`VaultError::Audit`] when the chain does not hold, naming the
    /// first broken entry.
    pub fn verify_audit_chain(&self) -> Result<(), VaultError> {
        let entries = self.audit_entries()?;
        verify_entries(&entries)?;
        Ok(())
    }

    fn validate_commit(&self, commit: &VersionCommit<'_>) -> Result<(), VaultError> {
        validate_reference("document_ref", commit.document_ref)?;
        validate_reference("version_ref", commit.version_ref)?;
        validate_reference("key_id", commit.key_id)?;
        validate_reference("index_collection", commit.index_collection)?;
        if let Some(parent) = commit.parent_version {
            validate_reference("parent_version", parent)?;
            if parent == commit.version_ref {
                return Err(VaultError::InvalidReference {
                    field: "parent_version",
                    reason: "a version cannot be its own parent",
                });
            }
        }
        if let Some(expected) = commit.expected_active_version {
            validate_reference("expected_active_version", expected)?;
        }
        if commit.encrypted_payload.is_empty() {
            return Err(VaultError::InvalidReference {
                field: "encrypted_payload",
                reason: "the payload is empty",
            });
        }
        if commit.encrypted_payload.len() > self.limits.max_payload_bytes {
            return Err(VaultError::PayloadTooLarge {
                limit: self.limits.max_payload_bytes,
                actual: commit.encrypted_payload.len(),
            });
        }
        if commit.encrypted_projection.len() > self.limits.max_projection_bytes {
            return Err(VaultError::ProjectionTooLarge {
                limit: self.limits.max_projection_bytes,
                actual: commit.encrypted_projection.len(),
            });
        }
        validate_reference("audit_entry.id", &commit.audit_entry.id)?;
        Ok(())
    }
}

/// The DDL of the vault.
///
/// The payload and projection ceilings are inlined from [`VaultLimits`] so the
/// SQL backstop and the Rust ceiling can never drift apart.
fn schema_sql(limits: VaultLimits) -> String {
    format!(
        r#"
CREATE TABLE vault_meta (
    id                   INTEGER PRIMARY KEY CHECK (id = 1),
    schema_version       INTEGER NOT NULL,
    installation_id      TEXT NOT NULL,
    vault_id             TEXT NOT NULL,
    tenant               TEXT NOT NULL,
    audit_config_hash    TEXT NOT NULL,
    max_payload_bytes    INTEGER NOT NULL,
    max_projection_bytes INTEGER NOT NULL,
    created_at_ms        INTEGER NOT NULL
) STRICT;

CREATE TABLE documents (
    document_ref   TEXT PRIMARY KEY,
    tenant         TEXT NOT NULL,
    active_version TEXT REFERENCES versions(version_ref),
    created_at_ms  INTEGER NOT NULL,
    updated_at_ms  INTEGER NOT NULL
) STRICT;

CREATE TABLE versions (
    id                INTEGER PRIMARY KEY,
    version_ref       TEXT NOT NULL UNIQUE,
    document_ref      TEXT NOT NULL REFERENCES documents(document_ref),
    parent_version    TEXT,
    save_state        TEXT NOT NULL CHECK (save_state IN ('saved', 'quarantined')),
    approval_state    TEXT NOT NULL CHECK (approval_state IN ('needs_review', 'approved')),
    index_state       TEXT NOT NULL CHECK (index_state IN ('index_pending', 'indexed', 'index_stale')),
    encrypted_payload BLOB NOT NULL CHECK (length(encrypted_payload) <= {max_payload}),
    payload_len       INTEGER NOT NULL CHECK (payload_len = length(encrypted_payload)),
    payload_sha256    TEXT NOT NULL,
    projection        BLOB NOT NULL CHECK (length(projection) <= {max_projection}),
    projection_len    INTEGER NOT NULL CHECK (projection_len = length(projection)),
    projection_sha256 TEXT NOT NULL,
    key_id            TEXT NOT NULL,
    created_at_ms     INTEGER NOT NULL
) STRICT;

CREATE INDEX versions_document_idx ON versions(document_ref);

CREATE TABLE index_work (
    id                   INTEGER PRIMARY KEY,
    version_ref          TEXT NOT NULL UNIQUE REFERENCES versions(version_ref),
    document_ref         TEXT NOT NULL,
    state                TEXT NOT NULL CHECK (state IN ('planned', 'running', 'done', 'failed')),
    collection           TEXT NOT NULL,
    embedding_provenance TEXT,
    attempt              INTEGER NOT NULL DEFAULT 0,
    last_error_opaque    TEXT,
    created_at_ms        INTEGER NOT NULL,
    updated_at_ms        INTEGER NOT NULL
) STRICT;

CREATE INDEX index_work_state_idx ON index_work(state);

CREATE TABLE audit (
    seq             INTEGER PRIMARY KEY,
    prev_chain_hash TEXT NOT NULL,
    chain_hash      TEXT NOT NULL,
    entry_json      TEXT NOT NULL,
    created_at      TEXT NOT NULL
) STRICT;

CREATE TABLE dossier_state (
    id              INTEGER PRIMARY KEY CHECK (id = 1),
    encrypted_state BLOB NOT NULL CHECK (length(encrypted_state) BETWEEN 1 AND {max_dossier_state}),
    state_len       INTEGER NOT NULL CHECK (state_len = length(encrypted_state)),
    state_sha256    TEXT NOT NULL,
    updated_at_ms   INTEGER NOT NULL
) STRICT;
"#,
        max_payload = limits.max_payload_bytes,
        max_projection = limits.max_projection_bytes,
        max_dossier_state = MAX_DOSSIER_STATE_BYTES,
    )
}

fn migrate_v2_to_v3(conn: &mut Connection) -> Result<(), VaultError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let schema_version: i64 = tx.query_row(
        "SELECT schema_version FROM vault_meta WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    if schema_version == PREVIOUS_SCHEMA_VERSION {
        tx.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS dossier_state (
                 id              INTEGER PRIMARY KEY CHECK (id = 1),
                 encrypted_state BLOB NOT NULL CHECK (length(encrypted_state) BETWEEN 1 AND {max_dossier_state}),
                 state_len       INTEGER NOT NULL CHECK (state_len = length(encrypted_state)),
                 state_sha256    TEXT NOT NULL,
                 updated_at_ms   INTEGER NOT NULL
             ) STRICT;",
            max_dossier_state = MAX_DOSSIER_STATE_BYTES,
        ))?;
        let changed = tx.execute(
            "UPDATE vault_meta SET schema_version = ?1 WHERE id = 1 AND schema_version = ?2",
            params![SCHEMA_VERSION, PREVIOUS_SCHEMA_VERSION],
        )?;
        if changed != 1 {
            return Err(VaultError::SchemaVersionMismatch {
                expected: PREVIOUS_SCHEMA_VERSION,
                found: schema_version,
            });
        }
    } else if schema_version != SCHEMA_VERSION {
        return Err(VaultError::SchemaVersionMismatch {
            expected: SCHEMA_VERSION,
            found: schema_version,
        });
    }
    tx.commit()?;
    Ok(())
}

/// Apply the required settings to a connection and check them.
fn configure_connection(conn: &Connection, busy_timeout: Duration) -> Result<(), VaultError> {
    conn.busy_timeout(busy_timeout)?;
    // `journal_mode` returns the resulting mode, so the value is read back
    // from the same statement that set it.
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case(REQUIRED_JOURNAL_MODE) {
        return Err(VaultError::PragmaMismatch {
            pragma: "journal_mode",
            expected: REQUIRED_JOURNAL_MODE.to_string(),
            found: mode,
        });
    }
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

/// Check that a connection really holds the settings this vault requires.
fn verify_connection_settings(conn: &Connection) -> Result<(), VaultError> {
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case(REQUIRED_JOURNAL_MODE) {
        return Err(VaultError::PragmaMismatch {
            pragma: "journal_mode",
            expected: REQUIRED_JOURNAL_MODE.to_string(),
            found: mode,
        });
    }
    let synchronous: i64 = conn.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
    if synchronous != SYNCHRONOUS_FULL {
        return Err(VaultError::PragmaMismatch {
            pragma: "synchronous",
            expected: SYNCHRONOUS_FULL.to_string(),
            found: synchronous.to_string(),
        });
    }
    let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    if foreign_keys != 1 {
        return Err(VaultError::PragmaMismatch {
            pragma: "foreign_keys",
            expected: "1".to_string(),
            found: foreign_keys.to_string(),
        });
    }
    Ok(())
}

fn validate_dossier_state(encrypted: &[u8]) -> Result<(), VaultError> {
    if encrypted.is_empty() || encrypted.len() > MAX_DOSSIER_STATE_BYTES {
        return Err(VaultError::InvalidReference {
            field: "dossier_state",
            reason: "the encrypted dossier state is empty or exceeds its size limit",
        });
    }
    Ok(())
}

fn upsert_dossier_state(tx: &Transaction<'_>, encrypted: &[u8]) -> Result<(), VaultError> {
    tx.execute(
        "INSERT INTO dossier_state (id, encrypted_state, state_len, state_sha256, updated_at_ms)
         VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET encrypted_state = excluded.encrypted_state,
             state_len = excluded.state_len, state_sha256 = excluded.state_sha256,
             updated_at_ms = excluded.updated_at_ms",
        params![
            encrypted,
            encrypted.len() as i64,
            sha256_hex(encrypted),
            now_ms()
        ],
    )?;
    Ok(())
}

/// The tip of the audit chain, read inside the caller's transaction.
fn audit_tip_in(tx: &Transaction<'_>) -> Result<(u64, String), VaultError> {
    let row: Option<(i64, String)> = tx
        .query_row(
            "SELECT seq, chain_hash FROM audit ORDER BY seq DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((seq, chain_hash)) => (seq as u64 + 1, chain_hash),
        None => (0, GENESIS_HASH.to_string()),
    })
}

/// Check that an audit entry extends the persisted chain.
///
/// The hash is recomputed with Hacienda's own function over the fields
/// Hacienda's own chain covers, so this is a check of the Hacienda contract
/// and not a look-alike of it.
fn validate_audit_entry(
    entry: &AuditEntry,
    prev_chain_hash: &str,
    seq: u64,
    config_hash: &str,
) -> Result<(), VaultError> {
    if entry.config_hash != config_hash {
        return Err(VaultError::AuditConfigMismatch {
            expected: config_hash.to_string(),
            actual: entry.config_hash.clone(),
        });
    }
    let expected = compute_chain_hash(
        prev_chain_hash,
        seq,
        ChainHashFields {
            id: &entry.id,
            category: &entry.category,
            action: &entry.action,
            span_hash: &entry.span_hash,
            config_hash: &entry.config_hash,
            principal: entry.principal.as_deref(),
            vertical: entry.vertical.as_deref(),
            model: entry.model.as_deref(),
        },
    );
    if expected != entry.chain_hash {
        return Err(VaultError::AuditChainInvalid {
            expected,
            actual: entry.chain_hash.clone(),
        });
    }
    Ok(())
}

fn validate_identity(identity: &VaultIdentity) -> Result<(), VaultError> {
    validate_reference("installation_id", &identity.installation_id)?;
    validate_reference("vault_id", &identity.vault_id)?;
    validate_reference("tenant", &identity.tenant)?;
    validate_reference("audit_config_hash", &identity.audit_config_hash)?;
    Ok(())
}

fn compare_identity(field: &'static str, expected: &str, actual: &str) -> Result<(), VaultError> {
    if expected != actual {
        return Err(VaultError::IdentityMismatch {
            field,
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

/// References are opaque: they must be non-empty, short and printable.
fn validate_reference(field: &'static str, value: &str) -> Result<(), VaultError> {
    if value.is_empty() {
        return Err(VaultError::InvalidReference {
            field,
            reason: "the reference is empty",
        });
    }
    if value.len() > MAX_REF_BYTES {
        return Err(VaultError::InvalidReference {
            field,
            reason: "the reference is longer than the maximum length",
        });
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_graphic() || byte == b' ')
    {
        return Err(VaultError::InvalidReference {
            field,
            reason: "the reference holds a non-printable byte",
        });
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod dossier_state_tests {
    use super::{SqliteVault, VaultIdentity, VaultLimits, SCHEMA_VERSION};
    use rusqlite::Connection;
    use tempfile::tempdir;

    fn identity() -> VaultIdentity {
        VaultIdentity {
            installation_id: "test-installation".to_owned(),
            vault_id: "test-vault".to_owned(),
            tenant: "local-full".to_owned(),
            audit_config_hash: "test-audit-config".to_owned(),
        }
    }

    #[test]
    fn encrypted_dossier_state_round_trips_and_detects_storage_corruption() {
        let directory = tempdir().expect("temporary vault directory");
        let path = directory.path().join("vault.sqlite");
        let mut vault = SqliteVault::init(&path, &identity(), VaultLimits::default())
            .expect("initialize vault");
        let encrypted = b"opaque ciphertext";
        vault
            .save_dossier_state(encrypted)
            .expect("persist encrypted state");
        assert_eq!(
            vault.dossier_state().expect("read state"),
            Some(encrypted.to_vec())
        );

        vault
            .conn
            .execute(
                "UPDATE dossier_state SET encrypted_state = x'00', state_len = 1 WHERE id = 1",
                [],
            )
            .expect("corrupt test state");
        assert!(vault.dossier_state().is_err());
    }

    #[test]
    fn schema_v2_dossier_migration_is_explicit_and_transactional() {
        let directory = tempdir().expect("temporary vault directory");
        let path = directory.path().join("vault.sqlite");
        let old = identity();
        let connection = Connection::open(&path).expect("create v1 database");
        connection
            .execute_batch(
                "CREATE TABLE vault_meta (
                     id INTEGER PRIMARY KEY,
                     schema_version INTEGER NOT NULL,
                     installation_id TEXT NOT NULL,
                     vault_id TEXT NOT NULL,
                     tenant TEXT NOT NULL,
                     audit_config_hash TEXT NOT NULL,
                     max_payload_bytes INTEGER NOT NULL,
                     max_projection_bytes INTEGER NOT NULL,
                     created_at_ms INTEGER NOT NULL
                 );",
            )
            .expect("create legacy metadata table");
        connection
            .execute(
                "INSERT INTO vault_meta VALUES (1, 2, ?1, ?2, ?3, ?4, ?5, ?6, 0)",
                rusqlite::params![
                    old.installation_id,
                    old.vault_id,
                    old.tenant,
                    old.audit_config_hash,
                    VaultLimits::default().max_payload_bytes as i64,
                    VaultLimits::default().max_projection_bytes as i64,
                ],
            )
            .expect("write v2 metadata");
        drop(connection);

        let mut vault = SqliteVault::open_existing(&path, Some(&old), VaultLimits::default())
            .expect("open v2 vault without mutation");
        let version: i64 = vault
            .conn
            .query_row(
                "SELECT schema_version FROM vault_meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .expect("read migrated schema version");
        let table_count: i64 = vault
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'dossier_state'",
                [],
                |row| row.get(0),
            )
            .expect("check migrated table");
        assert_eq!(version, super::PREVIOUS_SCHEMA_VERSION);
        assert_eq!(table_count, 0);

        vault
            .migrate_dossier_state_schema()
            .expect("migrate authenticated v2 vault");
        let version: i64 = vault
            .conn
            .query_row(
                "SELECT schema_version FROM vault_meta WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .expect("read migrated schema version");
        let table_count: i64 = vault
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'dossier_state'",
                [],
                |row| row.get(0),
            )
            .expect("check migrated table");
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(table_count, 1);
    }
}
