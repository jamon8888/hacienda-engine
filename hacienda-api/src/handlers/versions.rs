//! Handlers for `GET /v1/documents/{id}/versions`, `GET /v1/documents/{id}`, and the
//! `/diff`/`/diff/{diff_job_id}` pair.
//!
//! `DocumentVersionStore` has no in-memory backend (Postgres-only) — like `PresetStore`,
//! these routes 400 when `ApiState::version_store` is `None`. See `handlers/presets.rs`
//! for the identical opt-in pattern this mirrors.

use axum::{
    extract::{Path, State},
    http::request::Parts,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use hacienda_core::jobs::JobStatus;
use hacienda_core::store::postgres::versions::{
    DocumentVersion, DocumentVersionClass, DocumentVersionStore,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::{
    dto::{
        DiffJobAcceptedResponse, DiffJobResultResponse, DiffLineDto, DocumentDiffQuery,
        DocumentDiffResponse, DocumentEnvelopeProjection, DocumentEnvelopeResponse,
        DocumentVersionListResponse, DocumentVersionSummaryDto, EntityDto,
        ProtectedDocumentEnvelopeResponse, ProtectedEntityDto,
    },
    error::ApiError,
    extract::Query,
    handlers::{caller_from_arc, extract_auth_context},
    state::ApiState,
};

/// Wall-clock budget a synchronous `GET /v1/documents/{id}/diff` gets before falling
/// back to `202 Accepted` + `diff_job_id`, per §4.3 of the platform-parity spec.
const DIFF_SYNC_BUDGET: Duration = Duration::from_secs(2);

#[derive(Debug, Serialize, Deserialize)]
struct DiffJobPayload {
    lines: Vec<DiffLineDto>,
}

fn diff_job_result_response(
    status: JobStatus,
    result_json: Option<&str>,
    error: Option<String>,
) -> DiffJobResultResponse {
    // Older diff jobs stored bare line arrays. Their source version classification is
    // unknown, so never return those cached lines after the class-aware API deploys.
    let payload: Option<DiffJobPayload> = result_json.and_then(|s| serde_json::from_str(s).ok());
    let legacy_result = status == JobStatus::Succeeded && payload.is_none();

    DiffJobResultResponse {
        status: if legacy_result {
            JobStatus::Failed
        } else {
            status
        },
        lines: payload.map(|payload| payload.lines),
        error: error.or_else(|| {
            legacy_result
                .then(|| "Stored diff result is unavailable; request the diff again.".into())
        }),
    }
}

fn require_store(state: &ApiState) -> Result<&Arc<dyn DocumentVersionStore>, ApiError> {
    state.version_store.as_ref().ok_or_else(|| {
        ApiError::invalid_request("Document versioning is not enabled on this server.")
    })
}

/// Deserialize a version's stored `entities_json` back into wire `EntityDto`s.
///
/// Stored as `Vec<hacienda_core::pii::MergedEntity>` JSON (see `handlers/documents.rs`).
/// A malformed value (only possible via direct DB tampering, never through this API)
/// degrades to an empty list rather than 500ing the whole response.
fn entities_from_json(entities_json: &Value) -> Vec<EntityDto> {
    serde_json::from_value::<Vec<hacienda_core::pii::MergedEntity>>(entities_json.clone())
        .unwrap_or_default()
        .into_iter()
        .map(EntityDto::without_text)
        .collect()
}

fn protected_entities_from_json(entities_json: &Value) -> Vec<ProtectedEntityDto> {
    serde_json::from_value::<Vec<hacienda_core::pii::MergedEntity>>(entities_json.clone())
        .unwrap_or_default()
        .into_iter()
        .map(ProtectedEntityDto::from)
        .collect()
}

fn require_classified(version: &DocumentVersion) -> Result<(), ApiError> {
    if version.class == DocumentVersionClass::Unclassified {
        tracing::error!(
            document_id = %version.document_id,
            version_sequence = version.version_sequence,
            "refusing to return an unclassified document version"
        );
        return Err(ApiError::internal());
    }
    Ok(())
}

fn document_envelope(version: DocumentVersion) -> Result<DocumentEnvelopeProjection, ApiError> {
    require_classified(&version)?;
    let document_id = version.document_id;
    let version_sequence = version.version_sequence;
    let content = version.content;
    let created_at = version.created_at;
    Ok(if version.class == DocumentVersionClass::Protected {
        DocumentEnvelopeProjection::Protected(ProtectedDocumentEnvelopeResponse {
            document_id,
            version_sequence,
            entities: protected_entities_from_json(&version.entities_json),
            content,
            created_at,
        })
    } else {
        DocumentEnvelopeProjection::Generic(DocumentEnvelopeResponse {
            document_id,
            version_sequence,
            entities: entities_from_json(&version.entities_json),
            content,
            created_at,
        })
    })
}

/// `GET /v1/documents/{id}/versions` — newest first.
#[utoipa::path(
    get,
    path = "/v1/documents/{id}/versions",
    tag = "versions",
    operation_id = "listDocumentVersions",
    security(("bearerAuth" = [])),
    params(("id" = Uuid, Path, description = "Client-supplied document id")),
    responses(
        (status = 200, description = "Versions newest-first", body = DocumentVersionListResponse),
        (status = 400, description = "Document versioning is not enabled on this server")
    )
)]
pub async fn list_document_versions(
    State(state): State<ApiState>,
    parts: Parts,
    Path(document_id): Path<Uuid>,
) -> Result<Json<DocumentVersionListResponse>, ApiError> {
    let store = require_store(&state)?;

    let ctx = extract_auth_context(&parts);
    let caller = caller_from_arc(&ctx);
    let tenant = caller.tenant_ctx().tenant;

    let versions = store
        .list_versions(&tenant, document_id)
        .await
        .map_err(ApiError::from)?;

    Ok(Json(DocumentVersionListResponse {
        document_id,
        versions: versions
            .into_iter()
            .map(DocumentVersionSummaryDto::from)
            .collect(),
    }))
}

/// `GET /v1/documents/{id}` — latest version's full envelope, extraction result inline.
#[utoipa::path(
    get,
    path = "/v1/documents/{id}",
    tag = "versions",
    operation_id = "getDocument",
    security(("bearerAuth" = [])),
    params(("id" = Uuid, Path, description = "Client-supplied document id")),
    responses(
        (status = 200, description = "Latest classified version, extraction result inline. Protected versions omit entity source text and offsets; unclassified legacy versions return an error without content or entities.", body = DocumentEnvelopeProjection),
        (status = 400, description = "Document versioning is not enabled on this server"),
        (status = 404, description = "No version exists for this document id"),
        (status = 500, description = "Version privacy class is unknown; content and entities are withheld")
    )
)]
pub async fn get_document(
    State(state): State<ApiState>,
    parts: Parts,
    Path(document_id): Path<Uuid>,
) -> Result<Json<DocumentEnvelopeProjection>, ApiError> {
    let store = require_store(&state)?;

    let ctx = extract_auth_context(&parts);
    let caller = caller_from_arc(&ctx);
    let tenant = caller.tenant_ctx().tenant;

    let versions = store
        .list_versions(&tenant, document_id)
        .await
        .map_err(ApiError::from)?;
    let latest = versions
        .into_iter()
        .next()
        .ok_or_else(ApiError::not_found)?;

    let envelope = document_envelope(latest)?;
    Ok(Json(envelope))
}

/// Hand-written line-based diff (LCS over `str::lines()`). No diff crate exists in the
/// workspace, and the plan calls for exactly this: "a byte-level diff is enough, no need
/// for a semantic diff library." CPU cost is O(n*m) in line counts; this is why the
/// caller runs it via `spawn_blocking` under a wall-clock budget rather than inline.
fn compute_line_diff(from: &str, to: &str) -> Vec<DiffLineDto> {
    let from_lines: Vec<&str> = from.lines().collect();
    let to_lines: Vec<&str> = to.lines().collect();
    let n = from_lines.len();
    let m = to_lines.len();

    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if from_lines[i] == to_lines[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }

    let mut lines = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if from_lines[i] == to_lines[j] {
            lines.push(DiffLineDto {
                op: "equal".to_string(),
                text: from_lines[i].to_string(),
            });
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            lines.push(DiffLineDto {
                op: "delete".to_string(),
                text: from_lines[i].to_string(),
            });
            i += 1;
        } else {
            lines.push(DiffLineDto {
                op: "insert".to_string(),
                text: to_lines[j].to_string(),
            });
            j += 1;
        }
    }
    for line in &from_lines[i..n] {
        lines.push(DiffLineDto {
            op: "delete".to_string(),
            text: (*line).to_string(),
        });
    }
    for line in &to_lines[j..m] {
        lines.push(DiffLineDto {
            op: "insert".to_string(),
            text: (*line).to_string(),
        });
    }
    lines
}

/// `GET /v1/documents/{id}/diff?from=&to=` — synchronous by default, 2-second budget.
///
/// Over budget, hands off to a detached task that finishes the computation and records
/// it via `JobStore`, returning `202 Accepted` + `diff_job_id` for the caller to poll
/// at `GET /v1/documents/{id}/diff/{diff_job_id}` — reusing `JobStore` rather than
/// inventing a second async mechanism, per §4.3.
#[utoipa::path(
    get,
    path = "/v1/documents/{id}/diff",
    tag = "versions",
    operation_id = "diffDocument",
    security(("bearerAuth" = [])),
    params(
        ("id" = Uuid, Path, description = "Client-supplied document id"),
        ("from" = i64, Query, description = "Source version_sequence"),
        ("to" = i64, Query, description = "Target version_sequence")
    ),
    responses(
        (status = 200, description = "Line diff, computed synchronously", body = DocumentDiffResponse),
        (status = 202, description = "Over the 2s sync budget; poll diff_job_id", body = DiffJobAcceptedResponse),
        (status = 400, description = "Document versioning is not enabled on this server"),
        (status = 404, description = "Unknown from/to version"),
        (status = 500, description = "A version privacy class is unknown; diff content is withheld")
    )
)]
pub async fn diff_document(
    State(state): State<ApiState>,
    parts: Parts,
    Path(document_id): Path<Uuid>,
    Query(query): Query<DocumentDiffQuery>,
) -> Result<Response, ApiError> {
    let store = require_store(&state)?;

    let ctx = extract_auth_context(&parts);
    let caller = caller_from_arc(&ctx);
    let tenant = caller.tenant_ctx().tenant;

    let from = store
        .get_version(&tenant, document_id, query.from)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(ApiError::not_found)?;
    let to = store
        .get_version(&tenant, document_id, query.to)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(ApiError::not_found)?;

    require_classified(&from)?;
    require_classified(&to)?;

    let job = state.jobs.create(&tenant, None).await.map_err(|e| {
        tracing::error!(error = %e, "failed to create diff job");
        ApiError::internal()
    })?;
    let job_id = job.id.clone();
    state
        .jobs
        .transition(&tenant, &job_id, JobStatus::Queued, JobStatus::Running)
        .await
        .map_err(|e| {
            tracing::error!(job_id = %job_id, error = %e, "failed to transition diff job to running");
            ApiError::internal()
        })?;

    let mut handle =
        tokio::task::spawn_blocking(move || compute_line_diff(&from.content, &to.content));

    tokio::select! {
        result = &mut handle => {
            match result {
                Ok(lines) => {
                    let json = serde_json::to_string(&DiffJobPayload {
                        lines: lines.clone(),
                    })
                    .unwrap_or_else(|_| "{}".to_string());
                    let _ = state.jobs.finish(&tenant, &job_id, json).await;
                    Ok(Json(DocumentDiffResponse {
                        document_id,
                        from: query.from,
                        to: query.to,
                        lines,
                    })
                    .into_response())
                }
                Err(join_err) => {
                    tracing::error!(job_id = %job_id, error = %join_err, "diff computation panicked");
                    let _ = state
                        .jobs
                        .fail(&tenant, &job_id, "diff computation failed".to_string())
                        .await;
                    Err(ApiError::internal())
                }
            }
        }
        () = tokio::time::sleep(DIFF_SYNC_BUDGET) => {
            let task_jobs = state.jobs.clone();
            let task_job_id = job_id.clone();
            let task_tenant = tenant.clone();
            tokio::spawn(async move {
                match handle.await {
                    Ok(lines) => {
                        let json = serde_json::to_string(&DiffJobPayload { lines })
                            .unwrap_or_else(|_| "{}".to_string());
                        if let Err(e) = task_jobs.finish(&task_tenant, &task_job_id, json).await {
                            tracing::error!(job_id = %task_job_id, error = %e, "failed to record diff result");
                        }
                    }
                    Err(join_err) => {
                        tracing::error!(job_id = %task_job_id, error = %join_err, "diff computation panicked");
                        let _ = task_jobs
                            .fail(&task_tenant, &task_job_id, "diff computation failed".to_string())
                            .await;
                    }
                }
            });
            Ok((StatusCode::ACCEPTED, Json(DiffJobAcceptedResponse { diff_job_id: job_id })).into_response())
        }
    }
}

/// `GET /v1/documents/{id}/diff/{diff_job_id}` — poll the async fallback.
///
/// Always 200 while the job exists, mirroring `GET /v1/jobs/{id}/result`: `lines` is
/// present only once `succeeded`, `error` only once `failed`. The `document_id` path
/// segment is not cross-checked against the job (`JobStore` has no notion of document
/// identity) — the id namespace is global, same as `/v1/jobs/{id}`.
///
/// Tenant-scoped as of S1b: a `diff_job_id` belonging to a different tenant now resolves
/// as 404, indistinguishable from an id that never existed (D-S1b-1) — this endpoint
/// previously applied no isolation at all (`JobStore::get` took no tenant), which meant
/// a diff's line content — potentially containing PII the versioning system exists to
/// protect — was readable by any authenticated caller who guessed or observed a job id.
/// Still no per-owner check (unlike `/v1/jobs/{id}`): the diff job has no `owner` set
/// (`diff_document` calls `jobs.create(&tenant, None)`), so owner-level isolation was
/// never applicable here — only the newly-added tenant boundary is.
#[utoipa::path(
    get,
    path = "/v1/documents/{id}/diff/{diff_job_id}",
    tag = "versions",
    operation_id = "getDiffJob",
    security(("bearerAuth" = [])),
    params(
        ("id" = Uuid, Path, description = "Client-supplied document id"),
        ("diff_job_id" = String, Path, description = "Job id returned by a 202 from diffDocument")
    ),
    responses(
        (status = 200, description = "Diff job status (lines present once succeeded)", body = DiffJobResultResponse),
        (status = 404, description = "No such diff job")
    )
)]
pub async fn get_diff_job(
    State(state): State<ApiState>,
    parts: Parts,
    Path((_document_id, diff_job_id)): Path<(Uuid, String)>,
) -> Result<Json<DiffJobResultResponse>, ApiError> {
    let ctx = extract_auth_context(&parts);
    let caller = caller_from_arc(&ctx);
    let tenant = caller.tenant_ctx().tenant;

    let job = state
        .jobs
        .get(&tenant, &diff_job_id)
        .await
        .map_err(|e| {
            tracing::error!(job_id = %diff_job_id, error = %e, "job store error fetching diff job");
            ApiError::internal()
        })?
        .ok_or_else(ApiError::not_found)?;

    Ok(Json(diff_job_result_response(
        job.status,
        job.result_json.as_deref(),
        job.error,
    )))
}

#[cfg(test)]
mod tests {
    use super::{diff_job_result_response, document_envelope, entities_from_json};
    use hacienda_core::jobs::JobStatus;
    use hacienda_core::store::postgres::versions::DocumentVersionClass;

    #[test]
    fn legacy_version_entities_do_not_reveal_span_text() {
        let stored = serde_json::json!([{
            "category": "person",
            "text": "PRIVATE_CANARY_PERSON",
            "start": 0,
            "end": 20,
            "confidence": 0.99,
            "source": "model",
            "format_preserving": false,
            "redact_template": "[PERSON]"
        }]);

        let json = serde_json::to_string(&entities_from_json(&stored)).unwrap();

        assert!(!json.contains("PRIVATE_CANARY_PERSON"), "{json}");
    }

    #[test]
    fn protected_version_read_omits_text_and_offsets_but_generic_read_keeps_offsets() {
        let stored = serde_json::json!([{
            "category": "person", "text": "PRIVATE_CANARY_PERSON", "start": 7, "end": 27,
            "confidence": 0.99, "source": "model", "format_preserving": false,
            "redact_template": "[PERSON]"
        }]);
        let make_version = |class| hacienda_core::store::postgres::versions::DocumentVersion {
            id: uuid::Uuid::nil(),
            document_id: uuid::Uuid::nil(),
            version_sequence: 1,
            content_hash: "synthetic".into(),
            content: "[PERSON]".into(),
            entities_json: stored.clone(),
            class,
            created_at: chrono::Utc::now(),
        };

        let protected = serde_json::to_value(
            document_envelope(make_version(DocumentVersionClass::Protected)).unwrap(),
        )
        .unwrap();
        let protected_json = protected.to_string();
        assert!(
            !protected_json.contains("PRIVATE_CANARY_PERSON"),
            "{protected_json}"
        );
        assert!(
            protected["entities"][0].get("start").is_none(),
            "{protected_json}"
        );
        assert!(
            protected["entities"][0].get("end").is_none(),
            "{protected_json}"
        );

        let generic = serde_json::to_value(
            document_envelope(make_version(DocumentVersionClass::Generic)).unwrap(),
        )
        .unwrap();
        assert_eq!(generic["entities"][0]["start"], 7);
        assert_eq!(generic["entities"][0]["end"], 27);
    }

    #[test]
    fn unclassified_version_fails_closed_without_serializing_content_or_entities() {
        use super::document_envelope;
        let version = hacienda_core::store::postgres::versions::DocumentVersion {
            id: uuid::Uuid::nil(),
            document_id: uuid::Uuid::nil(),
            version_sequence: 1,
            content_hash: "synthetic".into(),
            content: "PRIVATE_CANARY_UNCLASSIFIED_CONTENT".into(),
            entities_json: serde_json::json!([{"text":"PRIVATE_CANARY_ENTITY","start":1,"end":2}]),
            class: DocumentVersionClass::Unclassified,
            created_at: chrono::Utc::now(),
        };

        let error = document_envelope(version).unwrap_err();
        let json = serde_json::to_string(&error.to_string()).unwrap();
        assert!(!json.contains("PRIVATE_CANARY"), "{json}");
    }

    #[test]
    fn legacy_diff_cache_payload_is_not_accepted_as_safe() {
        let legacy = r#"[{"op":"equal","text":"PRIVATE_CANARY_LEGACY_DIFF"}]"#;
        let response = diff_job_result_response(JobStatus::Succeeded, Some(legacy), None);
        let json = serde_json::to_string(&response).unwrap();

        assert_eq!(response.status, JobStatus::Failed);
        assert!(response.lines.is_none());
        assert!(!json.contains("PRIVATE_CANARY"), "{json}");
    }

    #[test]
    fn versioned_diff_cache_payload_remains_readable() {
        let payload = serde_json::json!({
            "lines": [{"op": "equal", "text": "[PERSON]"}]
        })
        .to_string();
        let response = diff_job_result_response(JobStatus::Succeeded, Some(&payload), None);

        assert_eq!(response.status, JobStatus::Succeeded);
        assert_eq!(response.lines.unwrap()[0].text, "[PERSON]");
        assert!(response.error.is_none());
    }
}
