//! Request and response data transfer objects.
//!
//! # Wire safety
//!
//! `xberg::ExtractInput` is not accepted from the wire. Its `Uri` variant accepts
//! filesystem paths and HTTP URLs — handing it to a deserializer would give any
//! authenticated caller arbitrary local file reads and SSRF against the host network.
//!
//! All document input arrives as inline base64-encoded bytes via [`DocumentInput`].
//! The handler converts to `ExtractInput::from_bytes`, which is the only `ExtractInput`
//! constructor this crate is allowed to call.

use data_encoding::BASE64;
use hacienda_core::pii::{EntitySource, MergedEntity, PiiCategory};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

// ── Requests ─────────────────────────────────────────────────────────────────

/// One document in a `POST /v1/documents` or `POST /v1/documents/async` request.
///
/// `content_base64` is the only accepted form of document content. There is no
/// `uri`, `path`, or `file` field — those would be SSRF / path traversal.
///
/// `deny_unknown_fields` matters here specifically: without it, a client probing for a
/// passthrough with `{"uri": "file:///etc/passwd", ...}` gets a 200, which reads as
/// "accepted" and invites a follow-up. Rejecting the field says the surface does not
/// exist, and — more usefully for legitimate clients — a misspelled field becomes an
/// error rather than a silently ignored setting.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DocumentInput {
    /// Original filename for display purposes only. Never used to open a file.
    pub filename: Option<String>,
    /// MIME type hint, e.g. `application/pdf` or `text/plain`.
    pub mime_type: String,
    /// Document bytes encoded as standard base64.
    pub content_base64: String,
    /// Optional client-supplied document identity, enabling versioning
    /// (`GET /v1/documents/{id}/versions`, `GET /v1/documents/{id}`, `/diff`). Mirrors
    /// xberg-sdks' documented `document_id` field (`CHANGELOG.md` `[0.3.0]`). Omit to
    /// process without recording a version — requires `ApiState::version_store` to be
    /// configured when present, or the request is rejected with 400.
    #[serde(default)]
    pub document_id: Option<uuid::Uuid>,
}

impl DocumentInput {
    /// Decode the base64 content. Returns an error message (never the content) on failure.
    pub fn decode_bytes(&self) -> Result<Vec<u8>, String> {
        BASE64
            .decode(self.content_base64.as_bytes())
            .map_err(|_| "content_base64 is not valid base64".to_string())
    }
}

/// Body for `POST /v1/documents` and `POST /v1/documents/async`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProcessDocumentsRequest {
    pub documents: Vec<DocumentInput>,
}

/// Body for `POST /v1/pii/scan`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ScanTextRequest {
    pub text: String,
    /// When `true`, detected span text is included in the response.
    ///
    /// Requires the caller to also hold `pii:reveal`. Absent or `false` is the safe
    /// default: the caller learns what categories were found, not their values.
    #[serde(default)]
    pub include_text: bool,
}

/// Body for `POST /v1/pii/redact`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RedactTextRequest {
    pub text: String,
}

/// Body for `POST /v1/pii/reveal`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RevealTokenRequest {
    /// A pseudonym token previously returned by a redaction operation.
    /// Format: `[CATEGORY:key_id:base32_ciphertext]`
    pub token: String,
}

/// Body for `POST /v1/pii/token` — mint the pseudonym token for a known value, without
/// revealing anything (P3b §2).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MintTokenRequest {
    #[schema(value_type = String)]
    pub category: PiiCategory,
    /// The plaintext value to compute a token for. Never logged, and never echoed back
    /// anywhere but this response's own `token` field, which does not contain it.
    pub value: String,
}

/// The decision a reviewer may record for a queued item.
///
/// A closed enum, not a free `String`: the OpenAPI schema this derives lists exactly
/// `["approve", "reject", "modify"]`, so a generated SDK client gets a compile-time-checked
/// type here instead of an unconstrained string.
#[derive(Debug, Clone, Copy, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecisionWire {
    Approve,
    Reject,
    Modify,
}

impl From<ReviewDecisionWire> for hacienda_core::review::types::ReviewDecision {
    fn from(decision: ReviewDecisionWire) -> Self {
        match decision {
            ReviewDecisionWire::Approve => Self::Approve,
            ReviewDecisionWire::Reject => Self::Reject,
            ReviewDecisionWire::Modify => Self::Modify,
        }
    }
}

/// Body for `POST /v1/review/{id}/decide`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewDecideRequest {
    pub decision: ReviewDecisionWire,
    pub reviewer: String,
    pub comment: String,
}

/// Body for `POST /v1/auth/keys`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct IssueKeyRequest {
    /// The owning principal for the new key (a service name or user id).
    pub owner: String,
    /// Capability names in wire form, e.g. `"documents:process"`. Parsed via
    /// `Capability::from_str`; an unrecognised name is a 400, never a key issued
    /// with fewer capabilities than requested.
    pub capabilities: Vec<String>,
}

// ── Response DTOs ─────────────────────────────────────────────────────────────

/// A detected entity in a scan response.
///
/// `text` is `None` unless `include_text` was set to `true` **and** the caller
/// held `pii:reveal`. The clear-in-core guarantee means this DTO carries whatever
/// the facade returned — suppression happened upstream.
#[derive(Debug, Serialize, ToSchema)]
pub struct EntityDto {
    #[schema(value_type = String)]
    pub category: PiiCategory,
    pub start: u32,
    pub end: u32,
    pub confidence: f32,
    #[schema(value_type = String)]
    pub source: EntitySource,
    /// Present only when `include_text=true` was granted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl From<MergedEntity> for EntityDto {
    fn from(entity: MergedEntity) -> Self {
        // `text` is empty-string when suppressed by the facade. Convert empty → None
        // so the field is absent in the JSON response rather than `"text": ""`.
        let text = if entity.text.is_empty() {
            None
        } else {
            Some(entity.text)
        };
        Self {
            category: entity.category,
            start: entity.start,
            end: entity.end,
            confidence: entity.confidence,
            source: entity.source,
            text,
        }
    }
}

impl EntityDto {
    /// Project a detection for a document response that must never reveal the span value.
    pub(crate) fn without_text(mut entity: MergedEntity) -> Self {
        entity.text.clear();
        Self::from(entity)
    }
}

/// Entity projection for protected document routes. Source offsets are intentionally absent.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProtectedEntityDto {
    #[schema(value_type = String)]
    pub category: PiiCategory,
    pub confidence: f32,
    #[schema(value_type = String)]
    pub source: EntitySource,
}

impl From<MergedEntity> for ProtectedEntityDto {
    fn from(entity: MergedEntity) -> Self {
        Self {
            category: entity.category,
            confidence: entity.confidence,
            source: entity.source,
        }
    }
}

/// Response from `POST /v1/pii/scan`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScanTextResponse {
    pub entities: Vec<EntityDto>,
    pub document_count: u32,
    pub processing_time_ms: u64,
    /// Current audit chain tip. `null` when auditing is disabled.
    pub audit_chain_tip: Option<String>,
}

/// Response from `POST /v1/pii/redact`.
#[derive(Debug, Serialize, ToSchema)]
pub struct RedactTextResponse {
    pub redacted_text: String,
    pub entity_count: usize,
    pub processing_time_ms: u64,
    /// Current audit chain tip. `null` when auditing is disabled.
    pub audit_chain_tip: Option<String>,
}

/// Response from `POST /v1/pii/reveal`.
#[derive(Debug, Serialize, ToSchema)]
pub struct RevealTokenResponse {
    /// The normalised plaintext value behind the token.
    pub plaintext: String,
    /// Current audit chain tip. `null` when auditing is disabled.
    pub audit_chain_tip: Option<String>,
}

/// Response for `POST /v1/pii/token`.
#[derive(Debug, Serialize, ToSchema)]
pub struct MintTokenResponse {
    /// The pseudonym token for the requested value. Format: `[CATEGORY:key_id:base32...]`
    pub token: String,
}

/// One key's identity and rotation status within a `GET /v1/keys` response. Never
/// carries key material (D-P3-3, P3b §3).
#[derive(Debug, Serialize, ToSchema)]
pub struct KeyStatusDto {
    pub id: String,
    /// `true` for the key new tokens mint under; `false` for a retired key still able
    /// to reveal tokens minted under it.
    pub active: bool,
}

impl From<hacienda_core::redaction::KeyStatus> for KeyStatusDto {
    fn from(status: hacienda_core::redaction::KeyStatus) -> Self {
        Self {
            id: status.id.as_str().to_string(),
            active: status.active,
        }
    }
}

/// Response for `GET /v1/keys`.
#[derive(Debug, Serialize, ToSchema)]
pub struct KeyListResponse {
    pub keys: Vec<KeyStatusDto>,
}

/// A single document's result within a `POST /v1/documents` response.
#[derive(Debug, Serialize, ToSchema)]
pub struct DocumentResult {
    /// Redacted content.
    pub content: String,
    /// Detected PII categories and positions. Span text is never included here —
    /// `POST /v1/documents` does not support `include_text`.
    pub entities: Vec<EntityDto>,
    /// Echoes the request's `document_id` when versioning was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<uuid::Uuid>,
    /// The server-assigned 1-based version sequence, present alongside `document_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_sequence: Option<i64>,
    /// Allowlisted structured xberg fields after Hacienda's redaction pass.
    pub structured: StructuredExtractionDto,
}

/// Structured extraction fields retained from the official xberg result.
///
/// These are deliberately represented as JSON values rather than serializing the complete
/// `xberg::ExtractedDocument`: the latter contains binary image data, internal metadata, and
/// feature-gated fields that are not part of Hacienda's stable wire contract. Every value here
/// comes from a field that `HaciendaFacade` redacts before the API sees it.
#[derive(Debug, Serialize, ToSchema)]
pub struct StructuredExtractionDto {
    pub mime_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extraction_method: Option<serde_json::Value>,
    pub counts: serde_json::Value,
    pub tables: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detected_languages: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extracted_keywords: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<serde_json::Value>,
    pub form_fields: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uris: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revisions: Option<serde_json::Value>,
}

impl StructuredExtractionDto {
    /// Build the stable allowlist from a facade-redacted xberg document.
    pub fn from_document(document: &xberg::ExtractedDocument) -> Result<Self, serde_json::Error> {
        fn json<T: Serialize>(value: &T) -> Result<serde_json::Value, serde_json::Error> {
            serde_json::to_value(value)
        }

        Ok(Self {
            mime_type: document.mime_type.to_string(),
            extraction_method: document.extraction_method.as_ref().map(json).transpose()?,
            counts: json(&document.counts)?,
            tables: document.tables.iter().map(json).collect::<Result<_, _>>()?,
            detected_languages: document.detected_languages.clone(),
            pages: document.pages.as_ref().map(json).transpose()?,
            extracted_keywords: document.extracted_keywords.as_ref().map(json).transpose()?,
            summary: document.summary.as_ref().map(json).transpose()?,
            annotations: document.annotations.as_ref().map(json).transpose()?,
            form_fields: json(&document.form_fields)?,
            uris: document.uris.as_ref().map(json).transpose()?,
            revisions: document.revisions.as_ref().map(json).transpose()?,
        })
    }

    /// Build a protected projection without document-derived text fields.
    ///
    /// Hacienda's main content redaction does not cover every nested Xberg surface
    /// (for example page hierarchy, table cells, annotations, and form fields).
    /// Keep only MIME/extraction metadata, counts, and detected language labels until
    /// those nested values can be redacted with the same per-dossier pseudonymiser.
    pub fn protected_metadata_from_document(
        document: &xberg::ExtractedDocument,
    ) -> Result<Self, serde_json::Error> {
        fn json<T: Serialize>(value: &T) -> Result<serde_json::Value, serde_json::Error> {
            serde_json::to_value(value)
        }

        Ok(Self {
            mime_type: document.mime_type.to_string(),
            extraction_method: document.extraction_method.as_ref().map(json).transpose()?,
            counts: json(&document.counts)?,
            tables: Vec::new(),
            detected_languages: document.detected_languages.clone(),
            pages: None,
            extracted_keywords: None,
            summary: None,
            annotations: None,
            form_fields: serde_json::Value::Array(Vec::new()),
            uris: None,
            revisions: None,
        })
    }
}

/// Response from `POST /v1/documents`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProcessDocumentsResponse {
    pub documents: Vec<DocumentResult>,
    pub processing_time_ms: u64,
    /// Current audit chain tip. `null` when auditing is disabled.
    pub audit_chain_tip: Option<String>,
}

/// Protected document response shape, with entity offsets excluded from the schema.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProtectedDocumentResult {
    pub content: String,
    pub entities: Vec<ProtectedEntityDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<uuid::Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_sequence: Option<i64>,
    pub structured: StructuredExtractionDto,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ProtectedProcessDocumentsResponse {
    pub documents: Vec<ProtectedDocumentResult>,
    pub processing_time_ms: u64,
    pub audit_chain_tip: Option<String>,
}

/// Response from `POST /v1/documents/async` (202 Accepted).
#[derive(Debug, Serialize, ToSchema)]
pub struct AsyncJobResponse {
    pub job_id: String,
}

/// Transport-safe result of an email operation.
///
/// This is the single wire representation shared by the synchronous
/// `POST /v1/email/process` response and the asynchronous
/// `POST /v1/email/process/async` job result persisted in `Job.result_json`
/// (and returned by `/v1/jobs/{id}` and `/v1/jobs/{id}/result` polling).
///
/// SECURITY (P0.2): the domain type `hacienda_email::models::EmailResponse`
/// carries `entities: Option<Vec<ExtractedEntity>>`, whose `text` field holds the
/// raw mention reconstructed from the original message. That field MUST NOT
/// cross the HTTP boundary nor be persisted in a job. This DTO has no entity
/// field at all — only a content-free `entities_found` count. Entity detail, if
/// ever needed by a UI, must come from a separate short-lived, audited viewer
/// capability, never from a job payload.
///
/// SECURITY (spec review): the domain `errors: Vec<String>` entries are raw
/// backend/IO diagnostics that can quote sender-controlled envelope ids,
/// filenames and paths. They are projected to a single `error_count` here; no
/// raw entry — nor any derived category string — is serialized. Both the sync
/// response and the async `Job.result_json` use this one projection.
#[derive(Debug, Serialize)]
pub struct EmailOperationResultDto {
    /// Wire schema version; bumped on any shape change.
    pub schema_version: u32,
    pub success: bool,
    pub processed_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redaction_stats: Option<hacienda_email::models::RedactionStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rag_stats: Option<hacienda_email::models::RagIndexStats>,
    /// Number of NER entities detected. A count only — no text, offsets, ids or labels.
    pub entities_found: usize,
    /// Number of per-message errors. A content-free count only: no raw diagnostic
    /// string, envelope id, filename, path or PII ever reaches the wire.
    pub error_count: usize,
    pub processing_time_ms: u64,
}

impl EmailOperationResultDto {
    /// v2: the `errors: Vec<String>` field was replaced by the content-free
    /// `error_count`, so a v1 client must not parse a v2 payload as v1.
    pub const SCHEMA_VERSION: u32 = 2;

    /// Project a domain email response onto the single transport representation.
    ///
    /// This is the only place `EmailResponse` is projected for the wire. Both
    /// the sync handler and the async job writer go through it, which is what
    /// structurally guarantees the two paths cannot diverge on confidentiality:
    /// there is no code path that serializes `EmailResponse` directly.
    pub fn from_response(
        response: &hacienda_email::models::EmailResponse,
        processing_time_ms: u64,
    ) -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            success: response.success,
            processed_count: response.processed_count,
            redaction_stats: response.redaction_stats.clone(),
            rag_stats: response.rag_stats.clone(),
            // Content-free projection: the raw mentions in `response.entities`
            // are deliberately dropped here and never enter the job/HTTP result.
            entities_found: response.entities.as_ref().map_or(0, Vec::len),
            // Content-free: drop the raw `errors` strings entirely, keep only a count.
            error_count: response.errors.len(),
            processing_time_ms,
        }
    }
}

/// Response from `GET /v1/jobs/{id}`.
#[derive(Debug, Serialize, ToSchema)]
pub struct JobResponse {
    pub id: String,
    #[schema(value_type = String)]
    pub status: hacienda_core::jobs::JobStatus,
    pub created_at: String,
    pub updated_at: String,
    /// Populated when status is `succeeded`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Populated while the job is running with content-free progress counters
    /// (page, pages_done, messages, chunks). Never contains message text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<serde_json::Value>,
    /// Populated when status is `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl From<hacienda_core::jobs::Job> for JobResponse {
    fn from(job: hacienda_core::jobs::Job) -> Self {
        let (status, result, error) =
            safe_job_result(job.status, job.result_json.as_deref(), job.error);
        Self {
            id: job.id,
            status,
            created_at: job.created_at,
            updated_at: job.updated_at,
            result,
            progress: job
                .progress_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok()),
            error,
        }
    }
}

pub(crate) fn safe_job_result(
    status: hacienda_core::jobs::JobStatus,
    result_json: Option<&str>,
    error: Option<String>,
) -> (
    hacienda_core::jobs::JobStatus,
    Option<serde_json::Value>,
    Option<String>,
) {
    // Historical async diff jobs stored bare line arrays; their source classification is unknown.
    let parsed: Option<serde_json::Value> = result_json.and_then(|s| serde_json::from_str(s).ok());
    let legacy_diff_result = parsed.as_ref().is_some_and(|value| {
        value.as_array().is_some_and(|lines| {
            lines.is_empty()
                || lines.iter().all(|line| {
                    line.get("op").is_some()
                        && line.get("text").is_some_and(serde_json::Value::is_string)
                })
        })
    });
    (
        if legacy_diff_result {
            hacienda_core::jobs::JobStatus::Failed
        } else {
            status
        },
        parsed.filter(|_| !legacy_diff_result),
        error.or_else(|| {
            legacy_diff_result.then(|| "Stored job result is unavailable; request it again.".into())
        }),
    )
}

/// Query parameters for `GET /v1/jobs`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct JobListQuery {
    /// Filter to jobs in this status. Omit to list all statuses.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub status: Option<hacienda_core::jobs::JobStatus>,
    /// Maximum jobs to return. Defaults to 50, capped at 200.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Number of matching jobs to skip before the returned page. Defaults to 0.
    #[serde(default)]
    pub offset: Option<usize>,
}

/// Response from `GET /v1/jobs`.
///
/// `total` is the count of jobs matching `status` (and visible to the caller) before
/// `limit`/`offset` are applied, so a client can tell whether more pages remain.
#[derive(Debug, Serialize, ToSchema)]
pub struct JobListResponse {
    pub jobs: Vec<JobResponse>,
    pub total: usize,
}

/// Response from `GET /v1/jobs/{id}/result`.
///
/// Deliberately distinct from [`JobResponse`]: a polling loop that only needs to know
/// whether a job is done should not pay to deserialize a potentially large `result`
/// payload on every poll. This endpoint is for the caller that already knows the job is
/// (or might be) finished and wants the payload; `GET /v1/jobs/{id}` remains the
/// lightweight status-only poll.
#[derive(Debug, Serialize, ToSchema)]
pub struct JobResultResponse {
    #[schema(value_type = String)]
    pub status: hacienda_core::jobs::JobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Content-free progress counters, when the job is still running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Audit entry DTO for wire serialization.
#[derive(Debug, Serialize, ToSchema)]
pub struct AuditEntryDto {
    pub id: String,
    pub category: String,
    pub action: String,
    pub span_hash: String,
    pub span_length: u64,
    pub confidence: Option<f64>,
    pub source: String,
    pub pipeline_version: String,
    pub config_hash: String,
    pub principal: Option<String>,
    pub chain_hash: String,
    pub created_at: String,
}

impl From<hacienda_core::audit::entry::AuditEntry> for AuditEntryDto {
    fn from(e: hacienda_core::audit::entry::AuditEntry) -> Self {
        let action = match e.action {
            hacienda_core::audit::entry::RedactionAction::Mask => "mask".to_string(),
            hacienda_core::audit::entry::RedactionAction::Hash => "hash".to_string(),
            hacienda_core::audit::entry::RedactionAction::Pseudonymize => {
                "pseudonymize".to_string()
            }
            hacienda_core::audit::entry::RedactionAction::Remove => "remove".to_string(),
            hacienda_core::audit::entry::RedactionAction::Reveal => "reveal".to_string(),
            hacienda_core::audit::entry::RedactionAction::Custom(s) => s,
        };
        Self {
            id: e.id,
            category: e.category,
            action,
            span_hash: e.span_hash,
            span_length: e.span_length as u64,
            confidence: e.confidence.map(|c| c as f64),
            source: e.source.to_string(),
            pipeline_version: e.pipeline_version,
            config_hash: e.config_hash,
            principal: e.principal,
            chain_hash: e.chain_hash,
            created_at: e.timestamp,
        }
    }
}

/// Review item DTO for wire serialization.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReviewItemDto {
    pub id: String,
    pub text_snippet: String,
    pub category: String,
    pub start: u32,
    pub end: u32,
    pub confidence: f32,
    pub source: String,
    pub status: String,
    pub assigned_reviewer: Option<String>,
    pub decided_by: Option<String>,
    pub decided_at: Option<String>,
    pub decision: Option<String>,
    pub comment: Option<String>,
    pub deadline: Option<String>,
    pub created_at: String,
}

impl From<hacienda_core::review::types::ReviewQueueItem> for ReviewItemDto {
    fn from(item: hacienda_core::review::types::ReviewQueueItem) -> Self {
        let decision = item.decision.map(|d| {
            match d {
                hacienda_core::review::types::ReviewDecision::Approve => "approve",
                hacienda_core::review::types::ReviewDecision::Reject => "reject",
                hacienda_core::review::types::ReviewDecision::Modify => "modify",
            }
            .to_string()
        });
        Self {
            id: item.id,
            text_snippet: item.text_snippet,
            category: item.category,
            start: item.start,
            end: item.end,
            confidence: item.confidence,
            source: item.source,
            status: item.status.to_string(),
            assigned_reviewer: item.assigned_reviewer,
            decided_by: item.decided_by,
            decided_at: item.decided_at,
            decision,
            comment: item.comment,
            deadline: item.deadline,
            created_at: item.created_at,
        }
    }
}

/// Response from `GET /v1/review/{id}`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReviewItemResponse {
    pub item: ReviewItemDto,
    pub audit_chain_tip: Option<String>,
}

/// Body for `POST /v1/review/{id}/assign`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignReviewItemRequest {
    pub reviewer: String,
}

/// Response from `POST /v1/review/{id}/assign`.
#[derive(Debug, Serialize, ToSchema)]
pub struct AssignReviewItemResponse {
    pub item: ReviewItemDto,
    pub audit_chain_tip: Option<String>,
}

/// Response from `GET /v1/review/stats`. Typed, not the opaque-`Value` pattern the
/// compliance responses use above — `QueueStats` is a flat struct of plain counts, cheap
/// to name directly and more useful to a generated client than an opaque blob.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReviewStatsResponse {
    pub total: usize,
    pub pending: usize,
    pub in_review: usize,
    pub approved: usize,
    pub rejected: usize,
    pub modified: usize,
    pub audit_chain_tip: Option<String>,
}

/// Response from `GET /v1/audit`.
#[derive(Debug, Serialize, ToSchema)]
pub struct AuditResponse {
    pub entries: Vec<AuditEntryDto>,
    pub audit_chain_tip: Option<String>,
}

/// Response shape for `handlers::audit_review::verify_audit`, kept unrouted as a
/// smaller reference implementation — see that function's doc comment.
#[allow(dead_code)]
#[derive(Debug, Serialize, ToSchema)]
pub struct AuditVerifyResponse {
    pub valid: bool,
    pub audit_chain_tip: Option<String>,
}

/// Response from `GET /v1/review`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReviewResponse {
    pub items: Vec<ReviewItemDto>,
    pub audit_chain_tip: Option<String>,
}

/// Response from `GET /v1/compliance/dpia`.
///
/// `report` carries `ComplianceReport::dpia` (`hacienda-core`, not `utoipa`-annotated —
/// see `dto.rs`'s module doc on foreign-type schema overrides) as an opaque object: this
/// DTO's job is to give the stable envelope (`report` + `audit_chain_tip`) a name in the
/// generated schema, not to expand the DPIA's own internal shape.
#[derive(Debug, Serialize, ToSchema)]
pub struct ComplianceDpiaResponse {
    #[schema(value_type = serde_json::Value)]
    pub report: serde_json::Value,
    pub audit_chain_tip: Option<String>,
}

/// Response from `GET /v1/compliance/report`. Same envelope-only rationale as
/// [`ComplianceDpiaResponse`]: `report` is the full `ComplianceReport`, kept opaque.
#[derive(Debug, Serialize, ToSchema)]
pub struct ComplianceReportResponse {
    #[schema(value_type = serde_json::Value)]
    pub report: serde_json::Value,
    pub audit_chain_tip: Option<String>,
}

/// Response from `GET /v1/compliance/model-card`. Same envelope-only rationale as
/// [`ComplianceDpiaResponse`]: `report` carries `ModelCard`, kept opaque.
#[derive(Debug, Serialize, ToSchema)]
pub struct ComplianceModelCardResponse {
    #[schema(value_type = serde_json::Value)]
    pub report: serde_json::Value,
    pub audit_chain_tip: Option<String>,
}

/// Response from `GET /v1/compliance/checklist`. Same envelope-only rationale as
/// [`ComplianceDpiaResponse`]: `report` carries `ComplianceChecklist`, kept opaque.
#[derive(Debug, Serialize, ToSchema)]
pub struct ComplianceChecklistResponse {
    #[schema(value_type = serde_json::Value)]
    pub report: serde_json::Value,
    pub audit_chain_tip: Option<String>,
}

/// Body for `POST /v1/compliance/dora` — the incident a DORA Art. 11 report describes.
/// A `POST`, not `GET`: see `superpowers/specs/2026-08-14-P4-P5-missing-endpoints.md` §2
/// for why this route needs a body no `GET` can carry.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DoraIncidentRequest {
    pub summary: String,
    pub timeline: String,
    pub root_cause: String,
    pub detected_at: String,
    #[serde(default)]
    pub contained_at: Option<String>,
    #[serde(default)]
    pub resolved_at: Option<String>,
    #[serde(default)]
    pub actions_taken: Vec<String>,
    #[serde(default)]
    pub lessons_learned: Vec<String>,
}

impl From<DoraIncidentRequest> for hacienda_core::compliance::PiiIncident {
    fn from(body: DoraIncidentRequest) -> Self {
        Self {
            summary: body.summary,
            timeline: body.timeline,
            root_cause: body.root_cause,
            detected_at: body.detected_at,
            contained_at: body.contained_at,
            resolved_at: body.resolved_at,
            actions_taken: body.actions_taken,
            lessons_learned: body.lessons_learned,
        }
    }
}

/// Response from `POST /v1/compliance/dora`. Same envelope-only rationale as
/// [`ComplianceDpiaResponse`]: `report` carries `DoraReport`, kept opaque.
#[derive(Debug, Serialize, ToSchema)]
pub struct DoraReportResponse {
    #[schema(value_type = serde_json::Value)]
    pub report: serde_json::Value,
    pub audit_chain_tip: Option<String>,
}

/// Response from `GET /v1/glossary`. Same envelope-only rationale as
/// [`ComplianceDpiaResponse`]: each entry is kept opaque (`GlossaryEntry` is not
/// `utoipa`-annotated), only the envelope shape is named.
#[derive(Debug, Serialize, ToSchema)]
pub struct GlossaryResponse {
    #[schema(value_type = Vec<serde_json::Value>)]
    pub entries: Vec<serde_json::Value>,
    pub audit_chain_tip: Option<String>,
}

/// Response from `POST /v1/review/{id}/decide`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ReviewDecideResponse {
    pub item: ReviewItemDto,
    pub audit_chain_tip: Option<String>,
}

/// Response from `POST /v1/auth/keys`.
///
/// `raw_key` appears here exactly once, on issuance. It is never stored (only its
/// Argon2id hash and BLAKE3 lookup digest are), never logged, and never returned by
/// any other endpoint — a caller that loses it must revoke and re-issue.
#[derive(Debug, Serialize, ToSchema)]
pub struct IssueKeyResponse {
    pub id: uuid::Uuid,
    /// The plaintext key. Shown once; do not log this response.
    pub raw_key: String,
    pub owner: String,
    pub capabilities: Vec<String>,
    pub created_at: String,
}

/// Response from `GET /v1/auth/config`.
///
/// Reports only what is genuinely available today: whether auth is enforced and the
/// resolver type declared in configuration. Never key material, never issued tokens.
#[derive(Debug, Serialize, ToSchema)]
pub struct AuthConfigResponse {
    pub enabled: bool,
    pub resolver: String,
}

/// Response from `GET /v1/auth/whoami`.
///
/// Reports the *calling* principal's own granted capabilities in wire form
/// (`Capability::Display`, e.g. `"documents:process"`), sorted for a stable diff.
/// `principal_id` is `None` for an in-process (`Caller::Trusted`) caller — never
/// reachable over HTTP, but represented honestly here rather than assumed away.
#[derive(Debug, Serialize, ToSchema)]
pub struct WhoamiResponse {
    pub principal_id: Option<String>,
    pub capabilities: Vec<String>,
}

/// Response from `GET /v1/pii/config`.
///
/// An explicit allowlist of fields rather than a derived `Serialize` on `PipelineConfig`.
/// This prevents a newly added field — in particular key material — from being exposed
/// unintentionally.
#[derive(Debug, Serialize, ToSchema)]
pub struct PiiConfigResponse {
    pub enabled: bool,
    pub regex_first: bool,
    pub model_threshold_default: f32,
    pub merge_overlap_threshold: f32,
    pub redaction_mode: String,
    /// `true` when a statistical NER model is configured (even if weights are not yet
    /// loaded). `GET /v1/pii/config` must report this honestly — §13 of the spec names
    /// silently running regex-only while advertising model detection as a worse failure
    /// than not shipping the endpoint.
    pub model_enabled: bool,
    pub audit_enabled: bool,
    /// The active Tier 0 vertical's id, or `None` when no vertical is configured.
    ///
    /// Deliberately exposed: unlike `model_dir`/`lora_adapter_dir` (filesystem paths,
    /// host topology) a vertical id and its label set are not secret or
    /// host-identifying — they describe *what the pipeline is configured to detect*,
    /// which a caller integrating against `/v1/pii/redact` needs in order to know what
    /// categories to expect back. See the implementation plan's Task 2.4.
    pub vertical_id: Option<String>,
    /// The active vertical's zero-shot labels. Empty when no vertical is configured.
    pub vertical_labels: Vec<String>,
}

// ── Audit DTOs ────────────────────────────────────────────────────────────────
//
// Why these are hand-written DTOs rather than `Serialize` on the core types.
//
// The audit record is designed to hold no document content — only blake3 digests, spans
// lengths and categories — and `no_endpoint_returns_corpus_plaintext` asserts that at the
// HTTP boundary. An explicit field list is what keeps the assertion meaningful over time:
// a field added to `hacienda_core::audit::AuditEntry` cannot reach the wire until someone
// adds it here too, and that edit is where the question "does this carry corpus content?"
// gets asked. Deriving `Serialize` on the core type would forward new fields silently.
//
// `GET /v1/audit/export` is the deliberate exception: it returns core's own bytes
// verbatim, because an evidence envelope only verifies offline if it is byte-for-byte
// what the verifier expects. See `handlers::audit::audit_export`.

/// Whose audit chain a response describes.
///
/// Serialised on **every** audit response, and the reason it exists is that there is only
/// one possible value today. Segments are per-writer and there is no total order between
/// writers, so a server can only ever speak for its own node. Saying so in the payload —
/// rather than in prose a client never reads — is what stops "the audit entries" being
/// read as the deployment's when it means this node's.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuditScope {
    /// The chain held by the node that served the request, and no other.
    ThisNode,
}

/// One audit entry on the wire, for the node-scoped audit surface
/// (`/v1/audit/entries`, `/seals`, `/export`, `/tip` — see [`NodeAuditPage`]).
///
/// Distinct from [`AuditEntryDto`], which backs the older, coarser `/v1/audit` response
/// (`AuditResponse`) and stringifies `action`/`source` rather than carrying them typed.
/// The two were briefly declared under the same name during the Phase 5/Phase 10 merge;
/// kept separate here because they serve different routes with different wire shapes.
///
/// Carries no span text by construction: `span_hash` is a blake3 digest and `span_length`
/// a count. That is a property of the core entry, and this DTO is where it is pinned.
#[derive(Debug, Serialize, ToSchema)]
pub struct NodeAuditEntryDto {
    pub id: String,
    pub timestamp: String,
    /// The PII category, e.g. `Email` — never the value that was found.
    pub category: String,
    #[schema(value_type = String)]
    pub action: hacienda_core::audit::RedactionAction,
    /// blake3 digest of the span. The span itself is never recorded anywhere.
    pub span_hash: String,
    pub span_length: u32,
    pub confidence: Option<f32>,
    #[schema(value_type = String)]
    pub source: hacienda_core::audit::EntitySource,
    pub pipeline_version: String,
    pub config_hash: String,
    /// The authenticated principal, or `null` for an in-process caller.
    pub principal: Option<String>,
    /// blake3 over the previous entry's chain hash and this entry's identifying fields.
    pub chain_hash: String,
}

impl From<hacienda_core::audit::AuditEntry> for NodeAuditEntryDto {
    fn from(entry: hacienda_core::audit::AuditEntry) -> Self {
        Self {
            id: entry.id,
            timestamp: entry.timestamp,
            category: entry.category,
            action: entry.action,
            span_hash: entry.span_hash,
            span_length: entry.span_length,
            confidence: entry.confidence,
            source: entry.source,
            pipeline_version: entry.pipeline_version,
            config_hash: entry.config_hash,
            principal: entry.principal,
            chain_hash: entry.chain_hash,
        }
    }
}

/// One segment seal on the wire.
#[derive(Debug, Serialize, ToSchema)]
pub struct SegmentSealDto {
    pub segment_id: String,
    /// The tenant this segment belongs to (S1). Always `"default"` until per-tenant
    /// audit storage is wired end-to-end.
    pub tenant_id: String,
    /// The writer that produced the segment. This is where a client learns the node
    /// identity behind [`AuditScope::ThisNode`].
    pub node_id: String,
    pub config_hash: String,
    pub prev_seal_hash: Option<String>,
    pub sealed_tip: String,
    pub entry_count: u64,
    pub opened_at: String,
    pub sealed_at: String,
    pub seal_hash: String,
}

impl From<hacienda_core::audit::SegmentSeal> for SegmentSealDto {
    fn from(seal: hacienda_core::audit::SegmentSeal) -> Self {
        Self {
            segment_id: seal.segment_id,
            tenant_id: seal.tenant_id,
            node_id: seal.node_id,
            config_hash: seal.config_hash,
            prev_seal_hash: seal.prev_seal_hash,
            sealed_tip: seal.sealed_tip,
            entry_count: seal.entry_count,
            opened_at: seal.opened_at,
            sealed_at: seal.sealed_at,
            seal_hash: seal.seal_hash,
        }
    }
}

/// Response from `GET /v1/audit/entries`.
///
/// Named for its scope on purpose. A type called `AuditPage` invites the reading "the
/// audit entries"; this one cannot be read as anything but one node's.
///
/// # Paging contract
///
/// `next_cursor` is present whenever the page is non-empty and absent only when the page
/// is empty, so a client pages **until it receives an empty page** — not until
/// `next_cursor` is `null`. An append-only chain is never finished, only momentarily
/// caught up, and a caller that reached the end still needs a resumable position to
/// follow what comes next. See `hacienda_core::audit::AuditPage::next`.
#[derive(Debug, Serialize, ToSchema)]
pub struct NodeAuditPage {
    pub scope: AuditScope,
    pub entries: Vec<NodeAuditEntryDto>,
    /// Opaque. Hand it back as `?cursor=`; never parse, construct, or arithmetic on it.
    pub next_cursor: Option<String>,
}

/// Response from `GET /v1/audit/seals`.
#[derive(Debug, Serialize, ToSchema)]
pub struct NodeSealsResponse {
    pub scope: AuditScope,
    pub seals: Vec<SegmentSealDto>,
}

/// Response from `GET /v1/audit/tip`.
#[derive(Debug, Serialize, ToSchema)]
pub struct AuditTipResponse {
    pub scope: AuditScope,
    /// The chain head, an opaque blake3 digest.
    pub tip: String,
}

/// Which of the chain's integrity checks failed.
///
/// The variants are the tamper conditions, not every way a read can go wrong: an I/O
/// failure is not a verdict on the chain and is reported as a 500 instead, because
/// answering "broken" when the truth is "could not be read" would raise a tamper alarm
/// over a full disk.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerifyFailureKind {
    /// An entry's recorded hash does not follow its predecessor's.
    ChainIntegrity,
    /// A seal's own hash does not match the fields it seals.
    SegmentIntegrity,
    /// A seal does not link to the seal before it — a segment was inserted, deleted or
    /// reordered.
    SegmentLink,
    /// A sealed segment holds a different number of entries than its seal recorded.
    SegmentEntryCount,
    /// An entry claims a configuration this chain was not written under.
    ConfigMismatch,
}

/// Where verification failed, in machine-readable form.
///
/// Every field here is a hash, an index, a segment id, or a configuration hash. None of
/// them can carry document content.
///
/// # What "names the entry" means, precisely
///
/// For [`VerifyFailureKind::ChainIntegrity`], `entry_index` is the entry's sequence number
/// **within its segment** and `actual_hash` is that entry's own recorded `chain_hash` —
/// together they identify the record. `segment_id` is populated for the seal-level
/// failures, which report it; core's entry-chain check does not carry the segment through,
/// so it is `null` there. That is a real limitation of the underlying error, stated rather
/// than papered over with a guess.
#[derive(Debug, Serialize, ToSchema)]
pub struct VerifyFailure {
    pub kind: VerifyFailureKind,
    /// The core error, rendered. Contains only identifiers and hashes — no path, no
    /// document content. Built from the classified variants alone; an unclassified error
    /// never reaches this field.
    pub detail: String,
    pub segment_id: Option<String>,
    pub entry_index: Option<u64>,
    pub expected_hash: Option<String>,
    pub actual_hash: Option<String>,
}

/// Response from `GET /v1/audit/verify`.
///
/// A broken chain is a **200 with `verified: false`**, not a 500. The question the caller
/// asked — "is this chain intact?" — was answered; a 500 would report that the server
/// failed to answer, which is a different and less useful statement, and one that hides
/// the identity of the offending record behind a generic error envelope.
#[derive(Debug, Serialize, ToSchema)]
pub struct VerifyResponse {
    pub scope: AuditScope,
    pub verified: bool,
    /// Present exactly when `verified` is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<VerifyFailure>,
}

/// Response from `GET /health`.
#[derive(Debug, Serialize, ToSchema)]
pub struct HealthResponse {
    pub status: &'static str,
}

/// Response from `GET /version`.
#[derive(Debug, Serialize, ToSchema)]
pub struct VersionResponse {
    pub version: &'static str,
}

/// Response from `GET /info`.
#[derive(Debug, Serialize, ToSchema)]
pub struct InfoResponse {
    pub name: &'static str,
    pub version: &'static str,
    pub description: &'static str,
}

/// Build- and runtime-readiness of one safe Hacienda capability.
#[derive(Debug, Serialize, ToSchema)]
pub struct CapabilityStatusDto {
    /// Stable capability identifier used by API, CLI, and MCP clients.
    pub name: String,
    /// Whether the capability is present in this binary.
    pub compiled: bool,
    /// Whether its known runtime prerequisites are currently available.
    pub runtime_ready: bool,
    /// Client-safe explanation when the capability is unavailable or needs setup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Response from `GET /capabilities`.
#[derive(Debug, Serialize, ToSchema)]
pub struct CapabilitiesResponse {
    pub version: String,
    pub capabilities: Vec<CapabilityStatusDto>,
    /// `presets_only` means requests can validate preset metadata but cannot run ONNX
    /// re-embedding jobs; `real` means the embedding feature is compiled in.
    pub embedding_mode: &'static str,
    pub onnx_runtime: CapabilityStatusDto,
}

impl From<hacienda_core::capabilities::CapabilityStatus> for CapabilityStatusDto {
    fn from(status: hacienda_core::capabilities::CapabilityStatus) -> Self {
        Self {
            name: status.name,
            compiled: status.compiled,
            runtime_ready: status.runtime_ready,
            reason: status.reason,
        }
    }
}

impl From<hacienda_core::capabilities::CapabilityReport> for CapabilitiesResponse {
    fn from(report: hacienda_core::capabilities::CapabilityReport) -> Self {
        Self {
            version: report.version,
            capabilities: report.capabilities.into_iter().map(Into::into).collect(),
            embedding_mode: report.embedding_mode,
            onnx_runtime: report.onnx_runtime.into(),
        }
    }
}

/// Supported Xberg formats exposed by Hacienda without filesystem details.
#[derive(Debug, Serialize, ToSchema)]
pub struct FormatsResponse {
    #[schema(value_type = Vec<serde_json::Value>)]
    pub formats: serde_json::Value,
}

/// Request for content-based MIME detection.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MimeDetectRequest {
    pub content_base64: String,
    #[serde(default)]
    pub filename: Option<String>,
}

/// Response from content-based MIME detection.
#[derive(Debug, Serialize, ToSchema)]
pub struct MimeDetectResponse {
    pub mime_type: String,
}

/// Sanitized Xberg cache statistics.
#[derive(Debug, Serialize, ToSchema)]
pub struct CacheStatsResponse {
    pub total_files: usize,
    pub total_size_bytes: u64,
    pub oldest_file_age_days: f64,
    pub newest_file_age_days: f64,
}

/// Explicit confirmation for destructive cache operations.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheClearRequest {
    pub confirm: bool,
}

/// Request to warm one allowlisted Xberg embedding preset.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheWarmRequest {
    pub preset: String,
    pub confirm: bool,
}

/// Result of warming an embedding preset.
#[derive(Debug, Serialize, ToSchema)]
pub struct CacheWarmResponse {
    pub preset: String,
    pub already_loaded_or_downloaded: bool,
}

/// Result of clearing Hacienda's Xberg-owned cache.
#[derive(Debug, Serialize, ToSchema)]
pub struct CacheClearResponse {
    pub removed_files: usize,
    pub freed_bytes: u64,
    pub cleared_engine_count: usize,
}

// ── RAG (`/v1/rag/*`) ───────────────────────────────────────────────────────

/// Body for `POST /v1/rag/collections/{name}/documents`.
///
/// Thin wrapper over `hacienda_rag`'s own IR types (`DocumentRecord`, `ChunkRecord`)
/// rather than a duplicate field-for-field DTO — those types are already
/// `Serialize`/`Deserialize` and wire-shaped, and hacienda-api adds no
/// transformation on top of them (unlike `DocumentInput`, which must base64-decode
/// and construct an `ExtractInput`).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpsertDocumentRequest {
    #[schema(value_type = serde_json::Value)]
    pub document: hacienda_rag::DocumentRecord,
    #[serde(default)]
    #[schema(value_type = Vec<serde_json::Value>)]
    pub chunks: Vec<hacienda_rag::ChunkRecord>,
}

/// Response from `POST /v1/rag/collections/{name}/documents`.
#[derive(Debug, Serialize, ToSchema)]
pub struct UpsertDocumentResponse {
    #[schema(value_type = String)]
    pub document_id: hacienda_rag::DocumentId,
}

/// Query parameters shared by `GET /v1/rag/collections` and
/// `GET /v1/rag/collections/{name}/documents`. Each route applies its own
/// default/cap to `limit` — see `handlers/rag.rs`'s constants.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RagListQuery {
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub offset: Option<u32>,
}

/// Response from `GET /v1/rag/collections`.
///
/// `total` is the count of collections before `limit`/`offset` are applied —
/// the same total-before-pagination contract as `JobListResponse` — but
/// pushed into the backend (`RagStore::list_collections`) rather than sliced
/// in-process, since a store that can push `LIMIT`/`OFFSET` into its own
/// query never has to materialize the full set.
#[derive(Debug, Serialize, ToSchema)]
pub struct ListCollectionsResponse {
    #[schema(value_type = Vec<serde_json::Value>)]
    pub collections: Vec<hacienda_rag::CollectionSpec>,
    pub total: u64,
}

/// Response from `GET /v1/rag/collections/{name}/documents`.
///
/// Hacienda-only addition — the real xberg-sdks OpenAPI spec has no
/// equivalent route. `DocumentSummary` is already wire-shaped and this crate
/// adds no transformation on top of it, same rationale as
/// `UpsertDocumentRequest` reusing `DocumentRecord`/`ChunkRecord` directly.
#[derive(Debug, Serialize, ToSchema)]
pub struct ListDocumentsResponse {
    #[schema(value_type = Vec<serde_json::Value>)]
    pub documents: Vec<hacienda_rag::DocumentSummary>,
    pub total: u64,
}

/// Body for `POST /v1/rag/collections/{name}/migrate-embeddings`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MigrateEmbeddingsRequest {
    /// Target embedding preset name (e.g. `"balanced"`, `"quality"`).
    /// Validated against `xberg::get_embedding_preset` before any job is
    /// created — an unknown preset is a 400, not a job that fails later.
    pub to_source: String,
    /// The `embedding_version` to record on success. Must be strictly
    /// greater than the collection's current `embedding_version` — see
    /// `handlers::rag::migrate_embeddings`'s validation.
    pub to_version: u32,
}

/// Response from `POST /v1/rag/collections/{name}/migrate-embeddings` (202 Accepted).
#[derive(Debug, Serialize, ToSchema)]
pub struct MigrateEmbeddingsResponse {
    pub job_id: String,
    /// The collection's `name`, reused as the "collection id". `RagStore` has
    /// no separate UUID surrogate id — `CollectionSpec::name` is the only
    /// addressing key — unlike the real xberg-sdks spec's `format: uuid`
    /// `collection_id`. Deliberate deviation, noted here for anyone diffing
    /// against the real OpenAPI spec.
    pub collection_id: String,
    pub from_source: Option<String>,
    pub to_source: String,
    pub from_version: u32,
    pub to_version: u32,
    #[schema(value_type = String)]
    pub status: hacienda_core::jobs::JobStatus,
    /// Path the caller should poll for status.
    pub poll: String,
}

/// Progress payload persisted via `JobStore::update_progress` while a
/// migrate-embeddings job runs, and parsed back out of `Job::progress_json`
/// by `get_migrate_status`.
///
/// Deserialize is needed alongside Serialize for the same reason as
/// `DiffLineDto`: this type round-trips through the job store's opaque JSON
/// field rather than being serialized once for a response body.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MigrateProgressDto {
    pub documents_dual_written: u64,
    pub documents_total: u64,
    /// Always `"embedding"` in this implementation — included for shape
    /// parity with the real xberg-sdks `MigrateProgress` schema, which models
    /// a separate cutover/cleanup phase this implementation does not have
    /// (embeddings are re-computed and written in place, single phase).
    pub current_phase: String,
}

/// Response from `GET /v1/rag/collections/{name}/migrate-embeddings/{job_id}`.
#[derive(Debug, Serialize, ToSchema)]
pub struct MigrateStatusResponse {
    #[schema(value_type = String)]
    pub status: hacienda_core::jobs::JobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<MigrateProgressDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Body for `POST /v1/rag/collections/{name}/answer` (Phase 12 Track 3).
///
/// `retrieve` and `prompt` are deliberately independent, not derived from one
/// another: `retrieve` drives what context is fetched (it may carry a
/// caller-supplied `query_vector` instead of relying on `query_text`), while
/// `prompt` is the natural-language question sent to the LLM. This mirrors
/// `hacienda_rag::stream::answer_stream`'s own `(RetrievedContext, prompt)`
/// split — see that function's doc comment.
///
/// `llm` is `xberg::LlmConfig` reused verbatim (same pattern as
/// `UpsertDocumentRequest` reusing `DocumentRecord`): it already derives
/// `Deserialize` and carries no fields this crate needs to hide or transform.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswerRequest {
    /// Optional GraphRAG expansion over the authorized retrieval result. Bound
    /// checked before any graph store access; absent means vector-only answers.
    #[serde(default)]
    pub graph: Option<AnswerGraphRequest>,
    /// The question sent to the LLM. Redacted for PII before it leaves this
    /// process — see `handlers::rag_stream::answer`'s module doc.
    pub prompt: String,
    /// Retrieval knobs. `include_content` is forced to `true` by the handler
    /// regardless of what the caller sends: answer synthesis has nothing to
    /// ground on without chunk text.
    #[schema(value_type = serde_json::Value)]
    pub retrieve: hacienda_rag::RetrieveQuery,
    /// LLM provider/model configuration, passed to `liter-llm` verbatim.
    #[schema(value_type = serde_json::Value)]
    pub llm: xberg::LlmConfig,
    /// Optional system-prompt override — see
    /// `hacienda_rag::LlmAnswerConfig::system_prompt`.
    #[serde(default)]
    pub system_prompt: Option<String>,
}

/// Bounded graph expansion requested alongside a streaming answer.
///
/// Entity ids are caller-supplied seeds; the handler always scopes them to the
/// authenticated tenant before touching a graph store. All four bounds are
/// validated before the store is consulted so a large request cannot force an
/// unbounded traversal.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswerGraphRequest {
    #[schema(value_type = Vec<String>)]
    pub entity_ids: Vec<hacienda_rag::EntityId>,
    pub hops: u8,
    pub limit: usize,
    pub min_confidence: f32,
}

impl AnswerGraphRequest {
    /// Validate graph bounds with the graph contract's shared limits. The
    /// error names the rejected field, its value and the accepted range.
    pub fn validate(&self) -> Result<(), crate::error::ApiError> {
        hacienda_rag::validate_graph_bounds(
            self.entity_ids.len(),
            self.hops,
            self.limit,
            self.min_confidence,
        )
        .map_err(|error| crate::error::ApiError::invalid_request(error.to_string()))
    }
}

// ── Presets (`/v1/presets/*`) ────────────────────────────────────────────────

/// Body for `POST /v1/presets`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreatePresetRequest {
    pub name: String,
    pub config: serde_json::Value,
}

/// Wire shape for a preset, shared by create/get/list responses.
#[derive(Debug, Serialize, ToSchema)]
pub struct PresetResponse {
    pub id: uuid::Uuid,
    pub name: String,
    pub config: serde_json::Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl From<hacienda_core::store::postgres::presets::Preset> for PresetResponse {
    fn from(preset: hacienda_core::store::postgres::presets::Preset) -> Self {
        Self {
            id: preset.id,
            name: preset.name,
            config: preset.config,
            created_at: preset.created_at,
        }
    }
}

/// Response from `GET /v1/presets`.
#[derive(Debug, Serialize, ToSchema)]
pub struct PresetListResponse {
    pub presets: Vec<PresetResponse>,
}

// ── Document versions (`/v1/documents/{id}/versions`, `/{id}`, `/diff*`) ──────

/// One version's summary within `GET /v1/documents/{id}/versions`.
///
/// Deliberately excludes `content`/`entities` — those are the payload of
/// `GET /v1/documents/{id}` (latest version), not a bulk listing. A document with many
/// versions should not force a client to download every redacted body just to see
/// how many versions exist and when they were created.
#[derive(Debug, Serialize, ToSchema)]
pub struct DocumentVersionSummaryDto {
    pub version_sequence: i64,
    pub content_hash: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl From<hacienda_core::store::postgres::versions::DocumentVersion> for DocumentVersionSummaryDto {
    fn from(v: hacienda_core::store::postgres::versions::DocumentVersion) -> Self {
        Self {
            version_sequence: v.version_sequence,
            content_hash: v.content_hash,
            created_at: v.created_at,
        }
    }
}

/// Response from `GET /v1/documents/{id}/versions`. Newest first, matching
/// `DocumentVersionStore::list_versions`'s documented ordering.
#[derive(Debug, Serialize, ToSchema)]
pub struct DocumentVersionListResponse {
    pub document_id: uuid::Uuid,
    pub versions: Vec<DocumentVersionSummaryDto>,
}

/// Response from `GET /v1/documents/{id}` — the latest version's full envelope,
/// extraction result inline (per §4.3 of the platform-parity spec).
#[derive(Debug, Serialize, ToSchema)]
pub struct DocumentEnvelopeResponse {
    pub document_id: uuid::Uuid,
    pub version_sequence: i64,
    pub content: String,
    pub entities: Vec<EntityDto>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Version envelope for a protected document; entity offsets and text are absent.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProtectedDocumentEnvelopeResponse {
    pub document_id: uuid::Uuid,
    pub version_sequence: i64,
    pub content: String,
    pub entities: Vec<ProtectedEntityDto>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(untagged)]
pub enum DocumentEnvelopeProjection {
    Generic(DocumentEnvelopeResponse),
    Protected(ProtectedDocumentEnvelopeResponse),
}

/// Query parameters for `GET /v1/documents/{id}/diff`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct DocumentDiffQuery {
    pub from: i64,
    pub to: i64,
}

/// A single line in a line-based diff between two versions' redacted content.
///
/// Deserialize is needed alongside Serialize: the async diff fallback round-trips
/// this through `JobStore`'s `result_json` (`GET /v1/documents/{id}/diff/{diff_job_id}`
/// parses it back out), not just serializes it once for the response body.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiffLineDto {
    /// `"equal"`, `"insert"`, or `"delete"`.
    pub op: String,
    pub text: String,
}

/// Response from `GET /v1/documents/{id}/diff` when computed synchronously (the
/// common case — most diffs are small, per §4.3).
#[derive(Debug, Serialize, ToSchema)]
pub struct DocumentDiffResponse {
    pub document_id: uuid::Uuid,
    pub from: i64,
    pub to: i64,
    pub lines: Vec<DiffLineDto>,
}

/// Response from `GET /v1/documents/{id}/diff` when the 2-second synchronous budget
/// is exceeded (`202 Accepted`), and from `GET /v1/documents/{id}/diff/{diff_job_id}`
/// while that job is still running.
#[derive(Debug, Serialize, ToSchema)]
pub struct DiffJobAcceptedResponse {
    pub diff_job_id: String,
}

/// Response from `GET /v1/documents/{id}/diff/{diff_job_id}`, polling an async diff.
///
/// Always `200` while the job exists, mirroring `GET /v1/jobs/{id}/result`: `lines` is
/// present only once `succeeded`, `error` only once `failed`.
#[derive(Debug, Serialize, ToSchema)]
pub struct DiffJobResultResponse {
    #[schema(value_type = String)]
    pub status: hacienda_core::jobs::JobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<DiffLineDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ── Presigned uploads (`/v1/uploads/presign`, `/v1/uploads/confirm`) ─────────

/// Request body for `POST /v1/uploads/presign`.
///
/// `filename` is metadata only (echoed nowhere yet — no route returns it back), never
/// the storage key: the key is `upload_id`, generated server-side, so a client can't
/// steer or collide with another upload's storage path via a crafted filename.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PresignUploadRequest {
    // Accepted so the request shape documents client intent, but deliberately unread by
    // the handler: see the struct doc above.
    #[allow(dead_code)]
    pub filename: String,
    pub mime_type: String,
}

/// Response from `POST /v1/uploads/presign`.
///
/// `required_headers` must be sent verbatim by the client's `PUT` to `upload_url` — they
/// are signed into the URL, so an omitted or different header value makes the object
/// store reject the upload with a signature mismatch, not silently accept it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PresignUploadResponse {
    pub upload_id: uuid::Uuid,
    pub upload_url: String,
    pub method: String,
    pub required_headers: std::collections::BTreeMap<String, String>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// Request body for `POST /v1/uploads/confirm`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ConfirmUploadRequest {
    pub upload_id: uuid::Uuid,
}

/// Response from `POST /v1/uploads/confirm`.
///
/// Only returned once the object store confirms the object exists — see
/// `handlers/uploads.rs::confirm_upload`, which 404s (not 500s) when it doesn't, since an
/// unconfirmed upload is a client-triggerable condition (called before the `PUT`
/// finished, or with a stale/wrong `upload_id`), not a backend failure.
#[derive(Debug, Serialize, ToSchema)]
pub struct ConfirmUploadResponse {
    pub upload_id: uuid::Uuid,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

// ── Usage / metering (`GET /v1/usage`) ────────────────────────────────────────

/// Query parameters for `GET /v1/usage`. Both bounds are optional; an absent bound
/// leaves that side of the window open (matches `UsageStore::summary`).
#[derive(Debug, Deserialize, ToSchema)]
pub struct UsageQuery {
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    pub until: Option<chrono::DateTime<chrono::Utc>>,
}

/// One principal's aggregate usage within the queried window.
///
/// `entity_count` and `byte_count` are the only billable units the audit chain actually
/// carries — see `hacienda_core::store::postgres::usage`'s module doc for why document
/// count is not reported here.
#[derive(Debug, Serialize, ToSchema)]
pub struct UsageRecordDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    pub entity_count: i64,
    pub byte_count: i64,
}

impl From<hacienda_core::store::postgres::usage::UsageRecord> for UsageRecordDto {
    fn from(record: hacienda_core::store::postgres::usage::UsageRecord) -> Self {
        Self {
            principal: record.principal,
            entity_count: record.entity_count,
            byte_count: record.byte_count,
        }
    }
}

/// Response body for `GET /v1/usage`.
#[derive(Debug, Serialize, ToSchema)]
pub struct UsageResponse {
    pub records: Vec<UsageRecordDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<chrono::DateTime<chrono::Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_entity_dto_does_not_serialize_detected_text() {
        let entity = MergedEntity {
            category: PiiCategory::Person,
            text: "PRIVATE_CANARY_PERSON".to_string(),
            start: 0,
            end: 20,
            confidence: 0.99,
            source: EntitySource::Model,
            format_preserving: false,
            redact_template: "[PERSON]".to_string(),
        };

        let json = serde_json::to_string(&EntityDto::without_text(entity)).unwrap();

        assert!(!json.contains("PRIVATE_CANARY_PERSON"), "{json}");
    }

    #[test]
    fn generic_job_response_withholds_legacy_diff_payload() {
        let response = JobResponse::from(hacienda_core::jobs::Job {
            id: "synthetic-job".into(),
            status: hacienda_core::jobs::JobStatus::Succeeded,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            result_json: Some(r#"[{"op":"equal","text":"PRIVATE_CANARY_LEGACY_DIFF"}]"#.into()),
            error: None,
            progress_json: None,
            owner: Some("synthetic-owner".into()),
            tenant_id: "synthetic-tenant".into(),
        });
        let json = serde_json::to_string(&response).unwrap();

        assert_eq!(response.status, hacienda_core::jobs::JobStatus::Failed);
        assert!(response.result.is_none());
        assert!(!json.contains("PRIVATE_CANARY_LEGACY_DIFF"));
    }

    #[test]
    fn protected_entity_projection_omits_source_text_and_offsets() {
        let entity = MergedEntity {
            category: PiiCategory::Person,
            text: "PRIVATE_CANARY_PERSON".to_string(),
            start: 7,
            end: 27,
            confidence: 0.99,
            source: EntitySource::Model,
            format_preserving: false,
            redact_template: "[PERSON]".to_string(),
        };
        let json = serde_json::to_value(ProtectedEntityDto::from(entity)).unwrap();
        assert!(json.get("text").is_none());
        assert!(json.get("start").is_none());
        assert!(json.get("end").is_none());
        assert!(!json.to_string().contains("PRIVATE_CANARY_PERSON"));
    }

    #[test]
    fn protected_structured_dto_omits_nested_document_text() {
        let mut document = xberg::ExtractedDocument::default();
        document.pages = Some(
            serde_json::from_value(serde_json::json!([{
                "page_number": 1,
                "content": "PRIVATE_CANARY_PERSON",
                "hierarchy": {
                    "block_count": 1,
                    "blocks": [{
                        "text": "PRIVATE_CANARY_PERSON",
                        "start": 7,
                        "end": 27,
                        "font_size": 12.0,
                        "level": "body"
                    }]
                }
            }]))
            .unwrap(),
        );

        let json = serde_json::to_string(
            &StructuredExtractionDto::protected_metadata_from_document(&document).unwrap(),
        )
        .unwrap();

        assert!(!json.contains("PRIVATE_CANARY_PERSON"), "{json}");
        assert!(!json.contains("\"hierarchy\""), "{json}");
        assert!(!json.contains("\"start\""), "{json}");
        assert!(!json.contains("\"end\""), "{json}");
        assert!(json.contains("\"tables\":[]"), "{json}");
    }
}
