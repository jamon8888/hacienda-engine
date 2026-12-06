//! Handlers for `POST /v1/documents` and `POST /v1/documents/async`.
//!
//! `ExtractInput::from_bytes` is the only `ExtractInput` constructor called here.
//! `ExtractInput::from_uri` must never appear in this crate.

use axum::{extract::State, http::request::Parts, http::StatusCode, Json};
use hacienda_core::pii::MergedEntity;
use hacienda_core::{redaction::RedactionMode, HaciendaConfig, HaciendaResult};
use std::sync::Arc;
use std::time::Instant;
use xberg::ExtractInput;

use crate::{
    dto::{
        AsyncJobResponse, DocumentInput, DocumentResult, EntityDto, ProcessDocumentsRequest,
        ProcessDocumentsResponse, ProtectedDocumentResult, ProtectedEntityDto,
        ProtectedProcessDocumentsResponse, StructuredExtractionDto,
    },
    error::ApiError,
    extract::Json as SafeJson,
    handlers::{caller_from_arc, extract_auth_context},
    state::ApiState,
};

/// Convert a wire `DocumentInput` to `ExtractInput::from_bytes`.
///
/// Returns an `ApiError::invalid_request` on base64 decode failure, with a message
/// that does not echo the document content.
fn to_extract_input(doc: &DocumentInput) -> Result<ExtractInput, ApiError> {
    let bytes = doc.decode_bytes().map_err(ApiError::invalid_request)?;
    Ok(ExtractInput::from_bytes(
        bytes,
        &doc.mime_type,
        doc.filename.clone(),
    ))
}

/// Validate that the batch size does not exceed the configured limit.
fn check_batch_size(count: usize, max: usize) -> Result<(), ApiError> {
    if count > max {
        return Err(ApiError::invalid_request(format!(
            "Too many documents: {count} exceeds the maximum of {max}."
        )));
    }
    Ok(())
}

/// `POST /v1/documents` — synchronous redacted extraction.
#[utoipa::path(
    post,
    path = "/v1/documents",
    tag = "documents",
    operation_id = "processDocuments",
    security(("bearerAuth" = [])),
    request_body = ProcessDocumentsRequest,
    responses(
        (status = 200, description = "Generic extraction result for each document. This route does not require a pseudonymization profile and can return source text when PII processing is disabled; it is not an anonymity boundary.", body = ProcessDocumentsResponse),
        (status = 400, description = "Invalid request (bad base64, too many documents, unconfigured versioning)"),
        (status = 401, description = "Missing or invalid credentials"),
        (status = 403, description = "Caller lacks documents:process")
    )
)]
pub async fn process_documents(
    State(state): State<ApiState>,
    parts: Parts,
    SafeJson(body): SafeJson<ProcessDocumentsRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    process_documents_with_policy(state, parts, body, false).await
}

/// `POST /v1/documents/protected` — redacted extraction requiring the protected profile.
#[utoipa::path(
    post,
    path = "/v1/documents/protected",
    tag = "documents",
    operation_id = "processDocumentsProtected",
    security(("bearerAuth" = [])),
    request_body = ProcessDocumentsRequest,
    responses(
        (status = 200, description = "Pseudonymized extraction; requires a loaded NER model and pseudonymization key. Detection can miss identifiers and does not anonymize document facts.", body = ProtectedProcessDocumentsResponse),
        (status = 400, description = "Protected profile is not ready or input is invalid"),
        (status = 401, description = "Missing or invalid credentials"),
        (status = 403, description = "Caller lacks documents:process")
    )
)]
pub async fn process_documents_protected(
    State(state): State<ApiState>,
    parts: Parts,
    SafeJson(body): SafeJson<ProcessDocumentsRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    process_documents_with_policy(state, parts, body, true).await
}

async fn process_documents_with_policy(
    state: ApiState,
    parts: Parts,
    body: ProcessDocumentsRequest,
    protected: bool,
) -> Result<Json<serde_json::Value>, ApiError> {
    let start = Instant::now();

    // Enforce document count limit before decoding content.
    check_batch_size(body.documents.len(), state.limits.max_documents)?;
    if protected {
        require_protected_profile(
            state.facade.config(),
            state.facade.ner_runtime_state().model_loaded,
            &body.documents,
        )?;
    }

    // Fail fast: a `document_id` on any input requires a configured version store,
    // checked before any extraction work runs rather than partway through the batch.
    if body.documents.iter().any(|d| d.document_id.is_some()) && state.version_store.is_none() {
        return Err(ApiError::invalid_request(
            "Document versioning is not enabled on this server.",
        ));
    }

    let ctx = extract_auth_context(&parts);
    let caller = caller_from_arc(&ctx);
    let tenant = caller.tenant_ctx().tenant;

    let inputs: Vec<ExtractInput> = body
        .documents
        .iter()
        .map(to_extract_input)
        .collect::<Result<Vec<_>, ApiError>>()?;

    let result = state
        .facade
        .process_batch_with_auth(caller, inputs)
        .await
        .map_err(ApiError::from)?;
    require_redacted_versioning(result.metadata.pii_enabled, &body.documents)?;
    if protected && !result.metadata.pii_enabled {
        return Err(ApiError::invalid_request(
            "Protected document processing is unavailable.",
        ));
    }
    if !pii_result_shape_is_valid(
        result.metadata.pii_enabled,
        result.pii.len(),
        result.extraction.results.len(),
    ) {
        tracing::error!("document extraction and PII result counts do not match");
        return Err(ApiError::internal());
    }

    let audit_chain_tip = state.facade.audit_tip().await.map_err(ApiError::from)?;

    // `result.pii` is either empty (no PII pipeline configured, `HaciendaMetadata::pii_enabled`
    // is false) or exactly as long as `result.extraction.results` (one `PipelineResult` per
    // document, per `HaciendaFacade::process_batch_with_auth`'s contract) — never anything in
    // between. A three-way `.zip()` over both would silently truncate to zero when PII is
    // disabled, discarding every extracted document; iterating `pii` by `.next()` alongside the
    // extraction results and falling back to no entities once it runs dry handles both cases
    // uniformly without relying on that length invariant holding exactly.
    let mut documents = Vec::with_capacity(result.extraction.results.len());
    let mut pii_results = result.pii.into_iter();
    for (input, doc) in body.documents.iter().zip(result.extraction.results) {
        let entities: Vec<MergedEntity> = pii_results
            .next()
            .map(|pii| pii.entities)
            .unwrap_or_default();

        let (document_id, version_sequence) = if let Some(document_id) = input.document_id {
            // Checked above: version_store is Some whenever any document_id is set. Still
            // propagate rather than `.expect()` — a library handler must not panic if that
            // invariant is ever weakened.
            let store = state.version_store.as_ref().ok_or_else(|| {
                tracing::error!(
                    %document_id,
                    "version_store missing despite earlier batch-level check"
                );
                ApiError::internal()
            })?;
            let content_hash = blake3::hash(doc.content.as_bytes()).to_hex().to_string();
            // Silently falling back to `[]` here would save a version whose entities
            // disagree with the ones this response returns — a later `GET
            // /v1/documents/{id}` would then serve empty entities for a document that
            // actually had some. Fail the request instead of writing a version that
            // lies about its own content.
            let entities_json = entities_for_versioning(&entities).map_err(|error| {
                tracing::error!(
                    %error,
                    %document_id,
                    "failed to serialise entities for document version"
                );
                ApiError::internal()
            })?;
            let version_sequence = store
                .create_version(
                    &tenant,
                    document_id,
                    &content_hash,
                    &doc.content,
                    entities_json,
                    if protected {
                        hacienda_core::store::postgres::versions::DocumentVersionClass::Protected
                    } else {
                        hacienda_core::store::postgres::versions::DocumentVersionClass::Generic
                    },
                )
                .await
                .map_err(ApiError::from)?;
            (Some(document_id), Some(version_sequence))
        } else {
            (None, None)
        };

        let structured = if protected {
            StructuredExtractionDto::protected_metadata_from_document(&doc)
        } else {
            StructuredExtractionDto::from_document(&doc)
        }
        .map_err(|_| ApiError::internal())?;
        let document = if protected {
            serde_json::to_value(ProtectedDocumentResult {
                content: doc.content,
                entities: entities.into_iter().map(ProtectedEntityDto::from).collect(),
                document_id,
                version_sequence,
                structured,
            })
        } else {
            serde_json::to_value(DocumentResult {
                content: doc.content,
                entities: entities.into_iter().map(EntityDto::without_text).collect(),
                document_id,
                version_sequence,
                structured,
            })
        }
        .map_err(|_| ApiError::internal())?;
        documents.push(document);
    }

    Ok(Json(serde_json::json!({
        "documents": documents,
        "processing_time_ms": start.elapsed().as_millis() as u64,
        "audit_chain_tip": audit_chain_tip,
    })))
}

fn require_protected_profile(
    config: &HaciendaConfig,
    model_loaded: bool,
    documents: &[DocumentInput],
) -> Result<(), ApiError> {
    let Some(pii) = config.pii.as_ref() else {
        return Err(ApiError::invalid_request(
            "Protected document processing is unavailable.",
        ));
    };
    if pii.redaction.mode != RedactionMode::Pseudonymize || !pii.model.enabled || !model_loaded {
        return Err(ApiError::invalid_request(
            "Protected document processing is unavailable.",
        ));
    }
    let mut requires_ocr = false;
    for document in documents {
        let bytes = document.decode_bytes().map_err(|_| {
            ApiError::invalid_request("Protected document processing is unavailable.")
        })?;
        let detected_mime = xberg::detect_mime_type_from_bytes(&bytes).map_err(|_| {
            ApiError::invalid_request("Protected document processing is unavailable.")
        })?;
        let declared_mime = document
            .mime_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let detected_requires_ocr = mime_requires_ocr(&detected_mime);
        let declared_requires_ocr = mime_requires_ocr(&declared_mime);
        if (declared_requires_ocr && !detected_requires_ocr)
            || (detected_requires_ocr
                && declared_mime != detected_mime
                && declared_mime != "application/octet-stream")
        {
            return Err(ApiError::invalid_request(
                "Protected document processing is unavailable.",
            ));
        }
        requires_ocr |= detected_requires_ocr;
    }
    let ocr_config = config.extraction.ocr.as_ref();
    let ocr_configured =
        ocr_config.is_some_and(|ocr| ocr.enabled && ocr.backend.eq_ignore_ascii_case("tesseract"));
    if requires_ocr && (!cfg!(feature = "tesseract-ocr") || !ocr_configured) {
        return Err(ApiError::invalid_request(
            "Protected document processing is unavailable.",
        ));
    }
    if requires_ocr && !ocr_config.is_some_and(tesseract_languages_available) {
        return Err(ApiError::invalid_request(
            "Protected document processing is unavailable.",
        ));
    }
    Ok(())
}

#[cfg(any(feature = "tesseract-ocr", test))]
fn configured_tesseract_languages(ocr: &xberg::OcrConfig) -> Vec<String> {
    let languages = if ocr.language.len() == 1 && ocr.language[0] == "eng" {
        ocr.tesseract_config
            .as_ref()
            .filter(|config| !config.language.is_empty())
            .map(|config| config.language.as_slice())
            .unwrap_or(&ocr.language)
    } else {
        &ocr.language
    };
    let languages: Vec<_> = languages
        .iter()
        .flat_map(|language| language.split('+'))
        .map(str::trim)
        .filter(|language| !language.is_empty())
        .map(str::to_owned)
        .collect();
    if languages.is_empty() {
        vec!["eng".to_owned()]
    } else {
        languages
    }
}

#[cfg(feature = "tesseract-ocr")]
fn tesseract_languages_available(ocr: &xberg::OcrConfig) -> bool {
    configured_tesseract_languages(ocr).iter().all(|language| {
        xberg::ocr_backend_supports_language_for("tesseract", language, ocr).unwrap_or(false)
    })
}

#[cfg(not(feature = "tesseract-ocr"))]
fn tesseract_languages_available(_ocr: &xberg::OcrConfig) -> bool {
    false
}

fn mime_requires_ocr(mime_type: &str) -> bool {
    mime_type.starts_with("image/") || mime_type.eq_ignore_ascii_case("application/pdf")
}

fn require_redacted_versioning(
    pii_enabled: bool,
    documents: &[DocumentInput],
) -> Result<(), ApiError> {
    if !pii_enabled
        && documents
            .iter()
            .any(|document| document.document_id.is_some())
    {
        return Err(ApiError::invalid_request(
            "Document versioning requires an active PII redaction pipeline.",
        ));
    }
    Ok(())
}

fn async_result_response(
    result: HaciendaResult,
    audit_chain_tip: Option<String>,
    protected: bool,
) -> Result<serde_json::Value, ApiError> {
    let document_count = result.extraction.results.len();
    if (protected && !result.metadata.pii_enabled)
        || !pii_result_shape_is_valid(
            result.metadata.pii_enabled,
            result.pii.len(),
            document_count,
        )
    {
        return Err(ApiError::internal());
    }

    let mut pii_results = result.pii.into_iter();
    let mut documents = Vec::with_capacity(document_count);
    for doc in result.extraction.results {
        let entities: Vec<EntityDto> = pii_results
            .next()
            .map(|pii| {
                pii.entities
                    .into_iter()
                    .map(EntityDto::without_text)
                    .collect()
            })
            .unwrap_or_default();
        let structured = if protected {
            StructuredExtractionDto::protected_metadata_from_document(&doc)
        } else {
            StructuredExtractionDto::from_document(&doc)
        }
        .map_err(|_| ApiError::internal())?;
        let document = if protected {
            serde_json::to_value(ProtectedDocumentResult {
                content: doc.content,
                entities: entities
                    .into_iter()
                    .map(|entity| ProtectedEntityDto {
                        category: entity.category,
                        confidence: entity.confidence,
                        source: entity.source,
                    })
                    .collect(),
                document_id: None,
                version_sequence: None,
                structured,
            })
        } else {
            serde_json::to_value(DocumentResult {
                content: doc.content,
                entities,
                document_id: None,
                version_sequence: None,
                structured,
            })
        }
        .map_err(|_| ApiError::internal())?;
        documents.push(document);
    }

    Ok(serde_json::json!({
        "documents": documents,
        "processing_time_ms": result.metadata.processing_time_ms,
        "audit_chain_tip": audit_chain_tip,
    }))
}

fn pii_result_shape_is_valid(pii_enabled: bool, pii_count: usize, document_count: usize) -> bool {
    if pii_enabled {
        pii_count == document_count
    } else {
        pii_count == 0
    }
}

fn entities_for_versioning(
    entities: &[MergedEntity],
) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::to_value(
        entities
            .iter()
            .cloned()
            .map(|mut entity| {
                entity.text.clear();
                entity
            })
            .collect::<Vec<_>>(),
    )
}

/// `POST /v1/documents/async` — generic extraction; returns immediately with a job id.
///
/// The job runs in a detached tokio task. Jobs die with the process because the
/// store is in-memory only. A durable backend is Phase 6.
#[utoipa::path(
    post,
    path = "/v1/documents/async",
    tag = "documents",
    operation_id = "processDocumentsAsync",
    security(("bearerAuth" = [])),
    request_body = ProcessDocumentsRequest,
    responses(
        (status = 202, description = "Generic extraction job accepted; poll GET /v1/jobs/{id}. This route does not require a pseudonymization profile and is not an anonymity boundary.", body = AsyncJobResponse),
        (status = 400, description = "Invalid request"),
        (status = 401, description = "Missing or invalid credentials"),
        (status = 403, description = "Caller lacks documents:process")
    )
)]
pub async fn process_documents_async(
    State(state): State<ApiState>,
    parts: Parts,
    SafeJson(body): SafeJson<ProcessDocumentsRequest>,
) -> Result<(StatusCode, Json<AsyncJobResponse>), ApiError> {
    process_documents_async_with_policy(state, parts, body, false).await
}

/// `POST /v1/documents/protected/async` — async extraction requiring the protected profile.
#[utoipa::path(
    post,
    path = "/v1/documents/protected/async",
    tag = "documents",
    operation_id = "processDocumentsProtectedAsync",
    security(("bearerAuth" = [])),
    request_body = ProcessDocumentsRequest,
    responses(
        (status = 202, description = "Protected job accepted; poll GET /v1/jobs/{id}", body = AsyncJobResponse),
        (status = 400, description = "Protected profile is not ready or input is invalid"),
        (status = 401, description = "Missing or invalid credentials"),
        (status = 403, description = "Caller lacks documents:process")
    )
)]
pub async fn process_documents_protected_async(
    State(state): State<ApiState>,
    parts: Parts,
    SafeJson(body): SafeJson<ProcessDocumentsRequest>,
) -> Result<(StatusCode, Json<AsyncJobResponse>), ApiError> {
    process_documents_async_with_policy(state, parts, body, true).await
}

async fn process_documents_async_with_policy(
    state: ApiState,
    parts: Parts,
    body: ProcessDocumentsRequest,
    protected: bool,
) -> Result<(StatusCode, Json<AsyncJobResponse>), ApiError> {
    check_batch_size(body.documents.len(), state.limits.max_documents)?;
    if protected {
        require_protected_profile(
            state.facade.config(),
            state.facade.ner_runtime_state().model_loaded,
            &body.documents,
        )?;
    }

    let ctx = extract_auth_context(&parts);
    let caller = caller_from_arc(&ctx);
    let tenant = caller.tenant_ctx().tenant;

    // The job's owner is the principal id for per-tenant isolation.
    // `Caller::Trusted` maps to `None` (in-process caller).
    let owner = caller.principal_id().map(str::to_owned);

    let job = state.jobs.create(&tenant, owner).await.map_err(|e| {
        tracing::error!(error = %e, "failed to create async job");
        ApiError::internal()
    })?;

    let job_id = job.id.clone();

    // Decode bytes before spawning so the task does not hold the request body.
    let inputs: Vec<ExtractInput> = body
        .documents
        .iter()
        .map(to_extract_input)
        .collect::<Result<Vec<_>, ApiError>>()?;

    // Clone Arc to move into the task. The Arc<AuthContext> keeps the principal alive.
    let task_ctx: Option<Arc<hacienda_core::auth::AuthContext>> = ctx;
    let task_jobs = state.jobs.clone();
    let task_facade = state.facade.clone();
    let task_job_id = job_id.clone();
    let task_tenant = tenant.clone();
    let task_protected = protected;

    tokio::spawn(async move {
        use hacienda_core::jobs::JobStatus;

        if let Err(e) = task_jobs
            .transition(
                &task_tenant,
                &task_job_id,
                JobStatus::Queued,
                JobStatus::Running,
            )
            .await
        {
            tracing::error!(job_id = %task_job_id, error = %e, "failed to transition job to Running");
            return;
        }

        let result = {
            let task_caller = caller_from_arc(&task_ctx);
            task_facade
                .process_batch_with_auth(task_caller, inputs)
                .await
        };

        match result {
            Ok(res) => {
                let response = task_facade
                    .audit_tip()
                    .await
                    .map_err(|_| ApiError::internal())
                    .and_then(|tip| async_result_response(res, tip, task_protected));
                let response = response.and_then(|response| {
                    serde_json::to_string(&response).map_err(|_| ApiError::internal())
                });
                match response {
                    Ok(json) => {
                        if let Err(e) = task_jobs.finish(&task_tenant, &task_job_id, json).await {
                            tracing::error!(
                                job_id = %task_job_id, error = %e,
                                "failed to mark job as succeeded"
                            );
                        }
                    }
                    Err(_) => {
                        tracing::error!(
                            job_id = %task_job_id,
                            "failed to build safe document job result"
                        );
                        let _ = task_jobs
                            .fail(
                                &task_tenant,
                                &task_job_id,
                                "document processing failed".to_string(),
                            )
                            .await;
                    }
                }
            }
            Err(e) => {
                tracing::error!(job_id = %task_job_id, error = %e, "async job failed");
                let _ = task_jobs
                    .fail(
                        &task_tenant,
                        &task_job_id,
                        "document processing failed".to_string(),
                    )
                    .await;
            }
        }
    });

    Ok((StatusCode::ACCEPTED, Json(AsyncJobResponse { job_id })))
}

#[cfg(test)]
mod tests {
    use super::{
        async_result_response, configured_tesseract_languages, entities_for_versioning,
        pii_result_shape_is_valid, require_protected_profile, require_redacted_versioning,
    };
    use hacienda_core::pii::{EntitySource, MergedEntity, PiiCategory, PipelineResult};
    use hacienda_core::{
        pii::PipelineConfig,
        redaction::{RedactionConfig, RedactionMode},
        HaciendaConfig, HaciendaMetadata, HaciendaResult,
    };
    use xberg::{ExtractedDocument, ExtractionResult};

    #[test]
    fn async_document_job_result_omits_original_entity_text() {
        let mut document = ExtractedDocument::default();
        document.content = "[PERSON]".to_string();
        let result = HaciendaResult {
            extraction: ExtractionResult::single(document),
            pii: vec![PipelineResult {
                redacted_text: "[PERSON]".to_string(),
                entities: vec![MergedEntity {
                    category: PiiCategory::Person,
                    text: "PRIVATE_CANARY_PERSON".to_string(),
                    start: 0,
                    end: 20,
                    confidence: 0.99,
                    source: EntitySource::Model,
                    format_preserving: false,
                    redact_template: "[PERSON]".to_string(),
                }],
                ..Default::default()
            }],
            compliance: None,
            audit_entries: Vec::new(),
            review_submitted: 0,
            glossary: Vec::new(),
            metadata: HaciendaMetadata {
                processing_time_ms: 1,
                pii_enabled: true,
                documents: 1,
            },
        };

        let response = async_result_response(result, None, true).unwrap();
        let json = serde_json::to_string(&response).unwrap();

        assert!(!json.contains("PRIVATE_CANARY_PERSON"), "{json}");
        assert!(!json.contains("\"start\""), "{json}");
        assert!(!json.contains("\"end\""), "{json}");
        assert!(json.contains("[PERSON]"), "{json}");
    }

    #[test]
    fn protected_async_projection_refuses_extraction_only_results() {
        let mut document = ExtractedDocument::default();
        document.content = "PRIVATE_CANARY_UNREDACTED".to_string();
        let result = HaciendaResult {
            extraction: ExtractionResult::single(document),
            pii: Vec::new(),
            compliance: None,
            audit_entries: Vec::new(),
            review_submitted: 0,
            glossary: Vec::new(),
            metadata: HaciendaMetadata {
                processing_time_ms: 1,
                pii_enabled: false,
                documents: 1,
            },
        };

        assert!(async_result_response(result, None, true).is_err());
    }

    #[test]
    fn pii_results_must_cover_every_document_before_response_projection() {
        assert!(pii_result_shape_is_valid(false, 0, 2));
        assert!(pii_result_shape_is_valid(true, 2, 2));
        assert!(!pii_result_shape_is_valid(true, 1, 2));
        assert!(!pii_result_shape_is_valid(false, 1, 2));
    }

    #[test]
    fn version_entity_json_omits_original_entity_text() {
        let entities = [MergedEntity {
            category: PiiCategory::Person,
            text: "PRIVATE_CANARY_PERSON".to_string(),
            start: 0,
            end: 20,
            confidence: 0.99,
            source: EntitySource::Model,
            format_preserving: false,
            redact_template: "[PERSON]".to_string(),
        }];

        let json = serde_json::to_string(&entities_for_versioning(&entities).unwrap()).unwrap();

        assert!(!json.contains("PRIVATE_CANARY_PERSON"), "{json}");
    }

    #[test]
    fn protected_preflight_requires_pseudonymization_loaded_ner_and_ocr_when_needed() {
        let mut pii = PipelineConfig::default();
        pii.model.enabled = true;
        pii.redaction = RedactionConfig {
            mode: RedactionMode::Pseudonymize,
            ..Default::default()
        };
        let config = HaciendaConfig::default().with_pii(pii);
        let text = super::DocumentInput {
            filename: None,
            mime_type: "text/plain".to_string(),
            content_base64: "aGVsbG8=".to_string(),
            document_id: None,
        };
        let image = super::DocumentInput {
            filename: None,
            mime_type: "image/png".to_string(),
            content_base64:
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"
                    .to_string(),
            document_id: None,
        };
        let mislabeled_pdf = super::DocumentInput {
            filename: None,
            mime_type: "text/plain".to_string(),
            content_base64: "JVBERi0xLjQK".to_string(),
            document_id: None,
        };
        let generic_pdf = super::DocumentInput {
            filename: None,
            mime_type: "application/octet-stream".to_string(),
            content_base64: "JVBERi0xLjQK".to_string(),
            document_id: None,
        };
        let misdeclared_image_pdf = super::DocumentInput {
            filename: None,
            mime_type: "image/png".to_string(),
            content_base64: "JVBERi0xLjQK".to_string(),
            document_id: None,
        };
        let configured_pii = || {
            let mut pii = PipelineConfig::default();
            pii.model.enabled = true;
            pii.redaction = RedactionConfig {
                mode: RedactionMode::Pseudonymize,
                ..Default::default()
            };
            pii
        };
        let mut ocr_config = HaciendaConfig::default().with_pii(configured_pii());
        let mut enabled_ocr = xberg::OcrConfig::default();
        enabled_ocr.enabled = true;
        enabled_ocr.backend = "tesseract".to_string();
        ocr_config.extraction.ocr = Some(enabled_ocr);
        let mut disabled_ocr_config = HaciendaConfig::default().with_pii(configured_pii());
        let mut disabled_ocr = xberg::OcrConfig::default();
        disabled_ocr.enabled = false;
        disabled_ocr_config.extraction.ocr = Some(disabled_ocr);

        assert!(require_protected_profile(&config, true, std::slice::from_ref(&text)).is_ok());
        assert!(require_protected_profile(&config, false, std::slice::from_ref(&text)).is_err());
        assert!(require_protected_profile(&config, true, std::slice::from_ref(&image)).is_err());
        assert!(
            require_protected_profile(&config, true, std::slice::from_ref(&mislabeled_pdf))
                .is_err()
        );
        assert_eq!(
            require_protected_profile(&ocr_config, true, std::slice::from_ref(&image)).is_ok(),
            cfg!(feature = "tesseract-ocr")
        );
        assert!(require_protected_profile(
            &ocr_config,
            true,
            std::slice::from_ref(&misdeclared_image_pdf)
        )
        .is_err());
        assert_eq!(
            require_protected_profile(&ocr_config, true, std::slice::from_ref(&generic_pdf))
                .is_ok(),
            cfg!(feature = "tesseract-ocr")
        );
        assert!(require_protected_profile(
            &disabled_ocr_config,
            true,
            std::slice::from_ref(&image)
        )
        .is_err());
        assert!(require_protected_profile(
            &disabled_ocr_config,
            true,
            std::slice::from_ref(&generic_pdf)
        )
        .is_err());

        let mut mask = PipelineConfig::default();
        mask.model.enabled = true;
        let mask_config = HaciendaConfig::default().with_pii(mask);
        assert!(
            require_protected_profile(&mask_config, true, std::slice::from_ref(&text)).is_err()
        );

        let mut regex_only = PipelineConfig::default();
        regex_only.redaction.mode = RedactionMode::Pseudonymize;
        let regex_only_config = HaciendaConfig::default().with_pii(regex_only);
        assert!(
            require_protected_profile(&regex_only_config, true, std::slice::from_ref(&text))
                .is_err()
        );
    }

    #[test]
    fn protected_ocr_languages_follow_the_effective_tesseract_config() {
        let mut ocr = xberg::OcrConfig::default();
        assert_eq!(configured_tesseract_languages(&ocr), ["eng"]);

        ocr.tesseract_config = Some(xberg::TesseractConfig {
            language: vec!["fra".to_string(), "deu".to_string()],
            ..Default::default()
        });
        assert_eq!(configured_tesseract_languages(&ocr), ["fra", "deu"]);

        ocr.language = vec!["eng+spa".to_string()];
        assert_eq!(configured_tesseract_languages(&ocr), ["eng", "spa"]);
    }

    #[cfg(feature = "tesseract-ocr")]
    #[test]
    fn protected_preflight_rejects_languages_missing_from_tessdata() {
        let path =
            std::env::temp_dir().join(format!("hacienda-empty-tessdata-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).expect("create empty tessdata fixture");

        let mut ocr = xberg::OcrConfig::default();
        ocr.tessdata_path = Some(path.clone());
        ocr.language = vec!["hacienda_missing_fixture".to_string()];
        assert!(!super::tesseract_languages_available(&ocr));

        std::fs::remove_dir(path).expect("remove empty tessdata fixture");
    }

    #[test]
    fn versioning_refuses_extraction_only_documents() {
        let mut document = super::DocumentInput {
            filename: None,
            mime_type: "text/plain".to_string(),
            content_base64: "aGVsbG8=".to_string(),
            document_id: None,
        };
        assert!(require_redacted_versioning(false, std::slice::from_ref(&document)).is_ok());
        document.document_id = Some(uuid::Uuid::nil());
        assert!(require_redacted_versioning(false, std::slice::from_ref(&document)).is_err());
        assert!(require_redacted_versioning(true, std::slice::from_ref(&document)).is_ok());
    }

    /// Assert that `ExtractInput::from_uri` never appears in this crate.
    ///
    /// `from_uri` accepts filesystem paths and HTTP URLs, giving any authenticated
    /// caller arbitrary local file reads and SSRF against the host network.
    ///
    /// This test cannot run as a `#[test]` fn — it is a compile-time / source check.
    /// We implement it as a doc string that the `no_from_uri_in_crate` integration
    /// test (in `tests/`) enforces by grepping the source.
    ///
    /// See: tests/safety.rs
    #[allow(dead_code)]
    const _SAFETY_NOTE: () = ();
}
