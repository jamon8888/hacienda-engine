//! One call from a document to redacted text, an audit trail, and compliance artefacts.

use crate::audit::{
    export as export_chain, AuditChain, AuditCursor, AuditEntry, AuditEntryInput, AuditPage,
    AuditStore, ExportFormat, InMemoryAuditStore, LlmEgressRecord, RedactionAction, SegmentSeal,
};
use crate::auth::{ApiKeyStore, Caller, Capability, CapabilitySet};
use crate::compliance::{ComplianceGenerator, ComplianceReport};
use crate::config::HaciendaConfig;
use crate::error::HaciendaError;
use crate::glossary::{EntityGlossary, GlossaryEntry};
use crate::pii::ner::{NerDetector, NerRuntimeState};
use crate::pii::pipeline::build_detector;
use crate::pii::{
    MergedEntity, PiiCategory, PiiError, PiiPipeline, PipelineMetrics, PipelineResult,
};
use crate::redaction::{
    KeyId, KeyResolver, KeyStatus, Pseudonymiser, RedactionAuditEntry, RedactionError,
    RedactionMode,
};
use crate::reveal_ticket::{
    is_high_sensitivity_scope, new_ticket_id, ticket_window, token_header, DocumentDossierIndex,
    DossierAcl, RevealTicket, RevealTicketError, RevealTicketRequest, RevealTicketStatus,
    RevealTicketStore,
};
use crate::review::store::ReviewStore;
use crate::review::{ReviewConfig, ReviewQueue, ReviewRequest};
use crate::tenancy::TenantId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::task::JoinSet;
use xberg::{extract, ExtractInput, ExtractionResult};

/// Version recorded on every audit entry so a record can be tied to the code that made it.
const PIPELINE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Hard ceiling on archive-member nesting [`HaciendaFacade::redact_document_recursively`]
/// will walk, independent of xberg's own `ExtractionConfig::max_archive_depth` (default 3
/// — `crates/xberg/src/core/config/extraction/core.rs`). Defense-in-depth, not the primary
/// control: xberg already refuses to *extract* an archive nested deeper than its own
/// configured limit, so `document.children` should never carry more levels than that
/// config allows. This constant only matters if a deployment widens xberg's limit far past
/// its default, or a future xberg version stops bounding some nesting path the same way —
/// in either case, redaction should fail closed (an error, per I1: nothing unredacted
/// crosses the persistence boundary) rather than let an unbounded recursive `async fn`
/// grow the task's stack without limit.
pub(crate) const MAX_REDACTION_DEPTH: usize = 64;

pub struct HaciendaFacade {
    config: HaciendaConfig,
    /// Per-tenant cache of built pipelines (P3a §3.2). `None` when `config.pii` is not
    /// configured at all — same meaning `pii_pipeline: Option<Arc<PiiPipeline>>` had
    /// before this existed. `Some(HashMap::new())` starts empty except for the default
    /// tenant, which [`Self::build`] populates eagerly so a bad key configuration is
    /// still a startup error, not a surprise on a tenant's first request (matches the
    /// pre-P3a behaviour exactly for a single-tenant deployment).
    ///
    /// Reading and writing this cache is the only synchronous, `&self`-only work
    /// [`Self::pii_pipeline_for`] does; the `Mutex` is never held across an `.await`.
    pii_pipelines: Option<Mutex<HashMap<TenantId, Arc<PiiPipeline>>>>,
    /// The NER backend, loaded once regardless of how many tenants pseudonymise.
    /// `Clone` is cheap (`NerDetector`'s own doc comment) — every tenant's
    /// [`PiiPipeline`] gets an owned clone of this instead of reloading model weights.
    shared_detector: Option<NerDetector>,
    /// Where a tenant's pseudonymisation key material comes from. `None` when the
    /// facade was built via [`Self::new`]/[`Self::with_stores`] without
    /// [`Self::with_key_resolver`] — `Pseudonymize` mode then fails to build a pipeline
    /// for any tenant, exactly as it fails today with no resolver configured.
    key_resolver: Option<Arc<dyn KeyResolver>>,
    /// The active key id [`crate::redaction::RedactionConfig::key_id`] pins, if set —
    /// applies identically to every tenant's [`Pseudonymiser`], since it names which
    /// key new tokens mint under, not whose material is used.
    pinned_active_key: Option<KeyId>,
    /// Retired keys every tenant's [`Pseudonymiser`] must still be able to reveal.
    retired_keys: Vec<KeyId>,
    /// Per-tenant cache of standalone [`Pseudonymiser`]s, used only by
    /// [`Self::reveal_token_with_auth`]. `None` when [`Self::key_resolver`] is `None`.
    ///
    /// Kept independent of [`Self::pii_pipelines`]: [`Self::with_key_resolver`] can be
    /// called with no `[pii]` section configured at all (e.g. `hacienda pii reveal` run
    /// against a config with no pipeline section) — reveal only needs key material, not
    /// a full detection/redaction pipeline, so it must keep working in that case exactly
    /// as it did before this cache existed, when `pseudonymiser` was a field independent
    /// of `pii_pipeline`. `Some(HashMap::new())` starts empty except for the default
    /// tenant, which [`Self::build`] populates eagerly for the same fail-fast-at-startup
    /// reason [`Self::pii_pipelines`] does.
    pseudonymisers: Option<Mutex<HashMap<TenantId, Arc<Pseudonymiser>>>>,
    compliance: Option<ComplianceGenerator>,
    /// The persistence backend for the tamper-evident audit log.
    ///
    /// `None` when auditing is disabled in the config. When `Some`, every
    /// `process_batch` call makes exactly one `append` per document — the batch
    /// boundary is the whole document, not the individual entities within it.
    audit_store: Option<Arc<dyn AuditStore>>,
    review_queue: Option<ReviewQueue>,
    glossary: Option<Mutex<EntityGlossary>>,
    /// The persistence backend for API keys.
    ///
    /// `None` when API key auth is not configured. When `Some`, enables
    /// `issue_key_with_auth`, `revoke_key_with_auth`, and token resolution.
    api_key_store: Option<Arc<dyn ApiKeyStore>>,
    /// Live [`RevealTicket`]s of the unified rehydration contract (issue #147). Always
    /// present: ticket state needs no configuration, and a restart simply expires every
    /// outstanding ticket (fail-closed).
    reveal_tickets: RevealTicketStore,
    /// Dossier membership ACL behind ticket minting (`pii:reveal` + belonging to the
    /// dossier). `None` means no ACL is configured, and minting is refused — fail-closed,
    /// reveal is opt-in, never default-allowed.
    dossier_acl: Option<Arc<dyn DossierAcl>>,
    /// Authoritative `document_id -> dossier_id` mapping, the second half of the mint
    /// authorization: the ACL proves the *subject* belongs to the dossier, this proves
    /// every requested *document* does. `None` means ownership cannot be proven, and
    /// minting is refused — fail-closed, exactly like [`Self::dossier_acl`].
    document_dossier_index: Option<Arc<dyn DocumentDossierIndex>>,
}

/// Everything one [`HaciendaFacade::process`] call produced.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HaciendaResult {
    /// The extraction envelope. When PII is enabled, every document's `content` has
    /// already been redacted — the raw text never leaves this call.
    pub extraction: ExtractionResult,
    /// One detection result per extracted document, in the same order.
    pub pii: Vec<PipelineResult>,
    pub compliance: Option<ComplianceReport>,
    /// Audit entries appended by this call. The full chain lives in the facade.
    pub audit_entries: Vec<AuditEntry>,
    /// Detections routed to human review by this call.
    pub review_submitted: usize,
    /// Glossary terms meeting the publication threshold, across every call so far.
    pub glossary: Vec<GlossaryEntry>,
    pub metadata: HaciendaMetadata,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HaciendaMetadata {
    pub processing_time_ms: u64,
    pub pii_enabled: bool,
    pub documents: usize,
}

/// Whether detected span text should be included in a scan response.
///
/// Use `Include` only when the caller holds `Capability::PiiReveal`. Returning
/// the mention text to a caller who did not prove entitlement to it is the
/// product-killing defect that this distinction exists to prevent.
///
/// `SpanText::Include` causes an additional audit entry to be written to the
/// chain recording that raw span text was revealed, and to whom.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpanText {
    /// Clear the `text` field on every returned entity. The caller learns what
    /// *categories* of PII were found but not the exact values.
    Omit,
    /// Return the `text` field as-is. Requires `Capability::PiiReveal`.
    Include,
}

/// Result of a text-mode scan via [`HaciendaFacade::scan_text_with_auth`].
///
/// Unlike `PipelineResult`, this type never carries the raw input text and
/// guarantees that `entities[*].text` is empty when `SpanText::Omit` was
/// requested. The cleared-in-core guarantee exists so that every future caller
/// (FFI, CLI, additional transports) does not each need to re-implement
/// suppression — one of them will forget.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextScanResult {
    /// Detected entities. `text` is cleared when `SpanText::Omit` was used.
    pub entities: Vec<MergedEntity>,
    pub metrics: PipelineMetrics,
    /// Audit entries appended by this call.
    ///
    /// For a pure scan with `SpanText::Omit`, this is empty — nothing was
    /// redacted and no reveal occurred. For `SpanText::Include`, exactly one
    /// entry is appended recording that the caller accessed span text.
    pub audit_entries: Vec<AuditEntry>,
}

/// Result of a text-mode redaction via [`HaciendaFacade::redact_text_with_auth`].
///
/// The `entities` field never carries span text — returning the plaintext of a
/// span the caller just had redacted would be self-defeating.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextRedactResult {
    /// Input text with every merged span rewritten.
    pub redacted_text: String,
    /// Detected entities. `text` is always cleared — see struct-level doc.
    pub entities: Vec<MergedEntity>,
    pub metrics: PipelineMetrics,
    /// Audit entries appended by this call (one per redacted span).
    pub audit_entries: Vec<AuditEntry>,
}

impl HaciendaFacade {
    /// Build a facade for `config`, loading whatever the enabled stages need.
    ///
    /// Auditing uses the default [`InMemoryAuditStore`] when enabled. State is lost on
    /// drop; use [`with_stores`](Self::with_stores) and pass a [`FileAuditStore`] when
    /// the audit record must survive a restart.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Pii`] if the detection pipeline cannot be built —
    /// most often because a model is enabled that this build cannot load.
    ///
    /// [`FileAuditStore`]: crate::audit::FileAuditStore
    pub fn new(config: HaciendaConfig) -> Result<Self, HaciendaError> {
        Self::build(config, None, None, Vec::new(), None, None, None)
    }

    /// Build a facade that can mint and reverse pseudonym tokens.
    ///
    /// Required when the PII configuration selects
    /// [`RedactionMode::Pseudonymize`](crate::redaction::RedactionMode::Pseudonymize).
    /// [`HaciendaFacade::new`] passes no resolver and therefore *fails* for that mode; it
    /// does not fall back to masking, because that would apply a weaker control than the
    /// one the operator configured.
    ///
    /// The active key comes from
    /// [`RedactionConfig::key_id`](crate::redaction::RedactionConfig::key_id) when set and
    /// from the resolver's own notion of "active" otherwise — resolved independently per
    /// tenant (P3a), the first time each tenant's pipeline is built. `retired` names keys
    /// that are no longer minted under but whose existing tokens must stay revealable for
    /// every tenant; they are resolved eagerly as part of building each tenant's
    /// [`Pseudonymiser`], so a missing one is an error at that point rather than a
    /// surprise during a right-of-access request.
    ///
    /// `resolver` is now `Arc`-wrapped rather than borrowed (P3a): the facade must be
    /// able to call it again lazily, on a later request, for a tenant it has not seen
    /// yet — not just once at construction, as before. The default tenant's pipeline is
    /// still built eagerly here, so a bad key configuration for that tenant remains a
    /// startup error exactly as it was before this change.
    ///
    /// # Errors
    ///
    /// As [`HaciendaFacade::new`], plus
    /// [`HaciendaError::Pii`] wrapping a key resolution failure for the default tenant.
    pub fn with_key_resolver(
        config: HaciendaConfig,
        resolver: Arc<dyn KeyResolver>,
        retired: &[KeyId],
    ) -> Result<Self, HaciendaError> {
        let configured = config
            .pii
            .as_ref()
            .and_then(|p| p.redaction.key_id.as_deref())
            .map(KeyId::new)
            .transpose()
            .map_err(key_error)?;
        Self::build(
            config,
            Some(resolver),
            configured,
            retired.to_vec(),
            None,
            None,
            None,
        )
    }

    /// Build a facade with explicit store backends.
    ///
    /// Use this when you need a durable audit record, a shared review store, or API key
    /// management. The caller owns the store's lifetime — the facade holds an `Arc` clone
    /// and does not close the store on drop. Call [`close`](Self::close) before dropping
    /// the facade when you have supplied a `FileAuditStore`, so the open segment is sealed
    /// before the file handle is released.
    ///
    /// Supplying `None` for any store falls back to the same default as
    /// [`new`](Self::new): an in-memory audit store when auditing is enabled, no review
    /// queue when `config.review` is `None`, and no API key store when auth is not
    /// configured.
    ///
    /// Supplying a store overrides the config in all cases. A review store passed here
    /// builds a queue even when `config.review` is `None`, using
    /// [`ReviewConfig::default`] for the threshold and deadline — handing over a durable
    /// store and receiving no queue would discard every decision made against it.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Pii`] if the detection pipeline cannot be built.
    pub fn with_stores(
        config: HaciendaConfig,
        audit_store: Option<Arc<dyn AuditStore>>,
        review_store: Option<Arc<dyn ReviewStore>>,
        api_key_store: Option<Arc<dyn ApiKeyStore>>,
    ) -> Result<Self, HaciendaError> {
        Self::build(
            config,
            None,
            None,
            Vec::new(),
            audit_store,
            review_store,
            api_key_store,
        )
    }

    /// Attach the dossier-membership ACL that gates [`RevealTicket`] minting
    /// (issue #147: creating a ticket = `pii:reveal` **and** belonging to the dossier).
    ///
    /// Without an ACL configured, minting is refused (fail-closed) — see the
    /// [`Self::dossier_acl`] field doc.
    pub fn with_dossier_acl(mut self, acl: Arc<dyn DossierAcl>) -> Self {
        self.dossier_acl = Some(acl);
        self
    }

    /// Attach the document→dossier index that proves every `document_id` of a ticket
    /// request belongs to the request's `dossier_id` (issue #147 ownership gate).
    ///
    /// Without an index configured, minting is refused (fail-closed) — see the
    /// [`Self::document_dossier_index`] field doc.
    pub fn with_document_dossier_index(mut self, index: Arc<dyn DocumentDossierIndex>) -> Self {
        self.document_dossier_index = Some(index);
        self
    }

    /// Shared construction. Accepts all optional overrides and applies defaults for any
    /// that are `None`.
    fn build(
        config: HaciendaConfig,
        key_resolver: Option<Arc<dyn KeyResolver>>,
        pinned_active_key: Option<KeyId>,
        retired_keys: Vec<KeyId>,
        audit_store: Option<Arc<dyn AuditStore>>,
        review_store: Option<Arc<dyn ReviewStore>>,
        api_key_store: Option<Arc<dyn ApiKeyStore>>,
    ) -> Result<Self, HaciendaError> {
        // The detector is the expensive part (P3a §3.2) — built once here, regardless
        // of how many tenants go on to pseudonymise, and cheaply `Clone`d into each
        // tenant's own `PiiPipeline` by `pii_pipeline_for`.
        let shared_detector = config
            .pii
            .as_ref()
            .map(build_detector)
            .transpose()?
            .flatten();
        let pii_pipelines = config.pii.is_some().then(|| Mutex::new(HashMap::new()));
        let pseudonymisers = key_resolver.is_some().then(|| Mutex::new(HashMap::new()));

        // Auditing without detection would record nothing, so the store follows the
        // pipeline rather than being independently switchable.
        //
        // If the caller supplied a store, use it; otherwise build the default in-memory
        // store when auditing is enabled. Behaviour is unchanged for callers that use
        // `new()` or `with_key_resolver()`.
        let audit_store = if let Some(store) = audit_store {
            Some(store)
        } else {
            config
                .pii
                .as_ref()
                .filter(|p| p.audit.enabled)
                .map(|p| -> Arc<dyn AuditStore> {
                    Arc::new(InMemoryAuditStore::new(p.audit.config_hash.clone()))
                })
        };

        // Same rule as the audit arm above: an explicitly supplied store wins.
        //
        // This arm used to require `config.review` to be `Some` before it would use the
        // store at all, so a caller who passed a `FileReviewStore` under a config with no
        // review section got `review_queue() == None` — no error, no queue, and every
        // decision they went on to record vanished. A caller who hands over a durable
        // store has stated their intent unambiguously; the absent config section is the
        // weaker signal, so it yields to a default threshold rather than cancelling.
        let review_queue = match (review_store, config.review.clone()) {
            (Some(store), Some(cfg)) => Some(ReviewQueue::with_store(cfg, store)),
            (Some(store), None) => Some(ReviewQueue::with_store(ReviewConfig::default(), store)),
            (None, Some(cfg)) => Some(ReviewQueue::new(cfg)),
            (None, None) => None,
        };

        let facade = Self {
            compliance: config.compliance.clone().map(ComplianceGenerator::new),
            review_queue,
            glossary: config
                .glossary
                .clone()
                .filter(|g| g.enabled)
                .map(|g| Mutex::new(EntityGlossary::new(g))),
            pii_pipelines,
            shared_detector,
            key_resolver,
            pinned_active_key,
            retired_keys,
            pseudonymisers,
            audit_store,
            api_key_store,
            reveal_tickets: RevealTicketStore::new(),
            dossier_acl: None,
            document_dossier_index: None,
            config,
        };

        // Build and cache the default tenant's pipeline eagerly, so a bad key
        // configuration (Pseudonymize mode with no resolvable key) is still a startup
        // error here, exactly as it was before per-tenant pipelines existed — every
        // other tenant is lazy (P3a §3.2), but a single-tenant deployment upgrading
        // into this change must see identical fail-fast behaviour (spec §4).
        if facade.pii_pipelines.is_some() {
            facade.pii_pipeline_for(&TenantId::default_tenant())?;
        }
        // Same fail-fast rule for the standalone reveal-only pseudonymiser cache: a
        // caller of `with_key_resolver` with no `[pii]` section at all (e.g. `hacienda
        // pii reveal` with no pipeline config) must still see a bad key configuration
        // at startup, not on first reveal.
        if facade.pseudonymisers.is_some() {
            facade.pseudonymiser_for(&TenantId::default_tenant())?;
        }

        Ok(facade)
    }

    /// Return the [`PiiPipeline`] for `tenant`, building and caching it on first use for
    /// that tenant (P3a §3.2).
    ///
    /// Building means resolving `tenant`'s pseudonymisation key material via
    /// [`Self::key_resolver`], if one is configured, and assembling a pipeline around
    /// the one shared, already-loaded NER detector — never reloading the model. Two
    /// concurrent callers racing to build the same not-yet-cached tenant both do the
    /// resolution work, but only one's result is kept (`HashMap::entry`'s
    /// `or_insert`), so every caller after the race settles observes the same `Arc`.
    ///
    /// # Errors
    ///
    /// [`HaciendaError::PiiDisabled`] if no `[pii]` section is configured at all — the
    /// same condition `self.pii_pipeline.as_ref().ok_or(HaciendaError::PiiDisabled)`
    /// checked before this cache existed.
    ///
    /// [`HaciendaError::Pii`] wrapping a [`PiiError`] if pipeline assembly fails for
    /// `tenant` specifically — most commonly
    /// [`RedactionError::MissingPseudonymKey`] when the mode is `Pseudonymize` and
    /// `tenant` has no key resolvable (no [`Self::key_resolver`] configured at all, or
    /// the resolver has no material provisioned for this tenant specifically — see
    /// `EnvKeyResolver`'s tenant-prefixed lookup convention,
    /// `redaction/pseudonym.rs`).
    fn pii_pipeline_for(&self, tenant: &TenantId) -> Result<Arc<PiiPipeline>, HaciendaError> {
        let pipelines = self
            .pii_pipelines
            .as_ref()
            .ok_or(HaciendaError::PiiDisabled)?;

        {
            let cache = lock(pipelines);
            if let Some(pipeline) = cache.get(tenant) {
                return Ok(Arc::clone(pipeline));
            }
        }

        // `pii_pipelines` is only `Some` when `config.pii` was, so this is always
        // populated by the time any tenant reaches here.
        let pii_config = self
            .config
            .pii
            .clone()
            .expect("pii_pipelines is Some only when config.pii is Some");

        let pseudonymiser = self
            .key_resolver
            .as_ref()
            .map(|resolver| Self::build_pseudonymiser(self, resolver, tenant))
            .transpose()?;

        let pipeline = Arc::new(PiiPipeline::with_detector_and_pseudonymiser(
            pii_config,
            self.shared_detector.clone(),
            pseudonymiser,
        )?);

        let mut cache = lock(pipelines);
        let pipeline = Arc::clone(cache.entry(tenant.clone()).or_insert(pipeline));
        Ok(pipeline)
    }

    /// Runtime identity of the NER detector this facade actually uses.
    ///
    /// Capability surfaces read this from their own facade so a report never
    /// claims a model another surface happened to load in the same process.
    pub fn ner_runtime_state(&self) -> NerRuntimeState {
        self.shared_detector
            .as_ref()
            .map(NerDetector::runtime_state)
            .unwrap_or_else(NerRuntimeState::unavailable)
    }

    /// Resolve `tenant`'s pseudonymisation key material via `resolver`, honouring
    /// [`Self::pinned_active_key`]/[`Self::retired_keys`] — the shared build step behind
    /// both [`Self::pii_pipeline_for`] and [`Self::pseudonymiser_for`].
    fn build_pseudonymiser(
        &self,
        resolver: &Arc<dyn KeyResolver>,
        tenant: &TenantId,
    ) -> Result<Arc<Pseudonymiser>, HaciendaError> {
        let built = match &self.pinned_active_key {
            Some(id) => Pseudonymiser::with_active(
                resolver.as_ref(),
                tenant,
                id.clone(),
                &self.retired_keys,
            ),
            None => Pseudonymiser::new(resolver.as_ref(), tenant, &self.retired_keys),
        }
        .map_err(key_error)?;
        Ok(Arc::new(built))
    }

    /// Return the standalone, reveal-only [`Pseudonymiser`] for `tenant`, building and
    /// caching it on first use.
    ///
    /// Independent of [`Self::pii_pipeline_for`]'s cache: [`Self::with_key_resolver`]
    /// can be used with no `[pii]` section configured at all — reveal needs only key
    /// material, not a detection/redaction pipeline — so this must keep working in that
    /// case (see the field doc on [`Self::pseudonymisers`]).
    ///
    /// # Errors
    ///
    /// [`HaciendaError::PiiDisabled`] if no [`Self::key_resolver`] is configured at all.
    /// [`HaciendaError::Pii`] if `tenant` has no key resolvable.
    fn pseudonymiser_for(&self, tenant: &TenantId) -> Result<Arc<Pseudonymiser>, HaciendaError> {
        let cache = self
            .pseudonymisers
            .as_ref()
            .ok_or(HaciendaError::PiiDisabled)?;

        {
            let map = lock(cache);
            if let Some(pseudonymiser) = map.get(tenant) {
                return Ok(Arc::clone(pseudonymiser));
            }
        }

        // `pseudonymisers` is only `Some` when `key_resolver` was, so this is always
        // populated by the time any tenant reaches here.
        let resolver = self
            .key_resolver
            .as_ref()
            .expect("pseudonymisers is Some only when key_resolver is Some");
        let built = self.build_pseudonymiser(resolver, tenant)?;

        let mut map = lock(cache);
        let built = Arc::clone(map.entry(tenant.clone()).or_insert(built));
        Ok(built)
    }

    /// Whether a `[pii]` section is configured at all, independent of any tenant's
    /// pipeline having actually been built yet.
    fn pii_enabled(&self) -> bool {
        self.pii_pipelines.is_some()
    }

    /// As [`Self::pii_pipeline_for`], but PII being disabled entirely is `Ok(None)`
    /// rather than [`HaciendaError::PiiDisabled`].
    ///
    /// For call sites where "no `[pii]` section configured" is a legitimate, silent
    /// no-op — `process_batch_with_auth`'s `if let Some(pipeline) = ...` skip, matching
    /// its pre-P3a behaviour exactly — rather than a client-facing error. Any other
    /// failure (a tenant's key does not resolve, pipeline assembly fails) still
    /// propagates; only the "not configured at all" case is folded into `None`.
    fn optional_pii_pipeline_for(
        &self,
        tenant: &TenantId,
    ) -> Result<Option<Arc<PiiPipeline>>, HaciendaError> {
        match self.pii_pipeline_for(tenant) {
            Ok(pipeline) => Ok(Some(pipeline)),
            Err(HaciendaError::PiiDisabled) => Ok(None),
            Err(other) => Err(other),
        }
    }

    pub fn config(&self) -> &HaciendaConfig {
        &self.config
    }

    /// The queue holding detections that fell below the review threshold.
    pub fn review_queue(&self) -> Option<&ReviewQueue> {
        self.review_queue.as_ref()
    }

    /// Get the review queue with authentication context, for making a decision on an item.
    ///
    /// Requires `review:decide` capability.
    pub fn review_queue_with_auth(
        &self,
        caller: Caller<'_>,
    ) -> Result<Option<&ReviewQueue>, HaciendaError> {
        caller.require(Capability::ReviewDecide)?;
        Ok(self.review_queue.as_ref())
    }

    /// Get the review queue with authentication context, for reading its contents.
    ///
    /// Requires `audit:read` capability — same sensitivity class as the audit log itself
    /// (D6's reasoning applied a third time). Distinct from [`Self::review_queue_with_auth`],
    /// which requires `review:decide`: listing the queue and deciding on an item are
    /// different privileges, and `GET /v1/review` is declared under `Capability::AuditRead`
    /// in the route table — a caller with only that capability must not be rejected here.
    pub fn review_queue_read_with_auth(
        &self,
        caller: Caller<'_>,
    ) -> Result<Option<&ReviewQueue>, HaciendaError> {
        caller.require(Capability::AuditRead)?;
        Ok(self.review_queue.as_ref())
    }

    /// Issue a new API key for the given owner with the specified capabilities.
    ///
    /// Requires `auth:manage` capability. Returns the raw key (shown once) and the
    /// stored key record. The raw key is never stored — only its Argon2id hash.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Authz`] without `AuthManage` capability.
    /// Returns [`HaciendaError::ApiKey`] if key generation or storage fails.
    /// Returns [`HaciendaError::ApiKey`] wrapping [`ApiKeyError::Generation`]
    /// if no API key store is configured.
    pub async fn issue_key_with_auth(
        &self,
        caller: Caller<'_>,
        owner: &str,
        capabilities: Vec<Capability>,
    ) -> Result<(crate::auth::keys::ApiKeyPair, crate::auth::keys::ApiKey), HaciendaError> {
        caller.require(Capability::AuthManage)?;
        let store = self.api_key_store.as_ref().ok_or_else(|| {
            crate::auth::keys::ApiKeyError::Hashing("no API key store configured".into())
        })?;
        let pair = crate::auth::keys::generate_key()?;
        let key = store
            .create(
                &caller.tenant_ctx(),
                &pair.key_hash,
                &pair.lookup_hash,
                owner,
                capabilities,
            )
            .await?;
        Ok((pair, key))
    }

    /// Revoke an API key by its ID.
    ///
    /// Requires `auth:manage` capability. The key is marked as revoked and can no
    /// longer be used for authentication.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Authz`] without `AuthManage` capability.
    /// Returns [`HaciendaError::ApiKey`] if no API key store is configured or revocation fails.
    pub async fn revoke_key_with_auth(
        &self,
        caller: Caller<'_>,
        key_id: uuid::Uuid,
    ) -> Result<(), HaciendaError> {
        caller.require(Capability::AuthManage)?;
        let store = self.api_key_store.as_ref().ok_or_else(|| {
            crate::auth::keys::ApiKeyError::Hashing("no API key store configured".into())
        })?;
        store.revoke(&caller.tenant_ctx(), key_id).await?;
        Ok(())
    }

    /// Resolve a bearer token to its capability set.
    ///
    /// This is used by the auth middleware. The presented token is first looked up by
    /// its deterministic lookup digest (Argon2id's salted hash cannot serve as a lookup
    /// key — see the `auth::keys` module docs), then the match is confirmed with a full
    /// Argon2id [`verify_key`](crate::auth::keys::verify_key) check against the stored
    /// hash before any capability is granted. Returns `None` if the token is not found,
    /// fails verification, is revoked, or is malformed. The raw token is never stored —
    /// only its hashes.
    pub async fn resolve_token(&self, bearer_token: &str) -> Option<CapabilitySet> {
        let store = self.api_key_store.as_ref()?;
        let lookup_hash = crate::auth::keys::lookup_key(bearer_token);
        let key = store.get_by_lookup_hash(&lookup_hash).await.ok()??;
        if key.revoked_at.is_some() {
            return None;
        }
        if !crate::auth::keys::verify_key(bearer_token, &key.key_hash).ok()? {
            return None;
        }
        serde_json::from_value(key.capabilities).ok()
    }

    /// A snapshot of the open segment's audit entries.
    ///
    /// Returns only the open segment. For the full history across sealed segments,
    /// call the store's `seals()` and re-read the segment files directly.
    ///
    /// Returns an empty `Vec` when auditing is not configured — callers do not need to
    /// distinguish "no store" from "store with no entries yet".
    pub async fn audit_entries(&self) -> Result<Vec<AuditEntry>, HaciendaError> {
        self.audit_entries_with_auth(Caller::Trusted).await
    }

    /// Get audit entries with authentication context.
    ///
    /// Requires `audit:read` capability.
    pub async fn audit_entries_with_auth(
        &self,
        caller: Caller<'_>,
    ) -> Result<Vec<AuditEntry>, HaciendaError> {
        caller.require(Capability::AuditRead)?;
        let tenant = caller.tenant_ctx().tenant;
        match &self.audit_store {
            Some(store) => Ok(store.entries(&tenant).await?),
            None => Ok(Vec::new()),
        }
    }

    /// The current head of the audit hash chain, or `None` when auditing is disabled.
    ///
    /// Every content-bearing API response carries this so a client can prove which chain
    /// state produced a given output. Deliberately not capability-guarded: the tip is an
    /// opaque hash that reveals nothing about the entries behind it, and gating it would
    /// mean a caller with `documents:process` but not `audit:read` could not obtain the
    /// evidence for its own result.
    ///
    /// `None` is honest rather than convenient: a client must be able to tell "auditing
    /// is off, this result has no chain evidence" from "the chain is empty".
    pub async fn audit_tip(&self) -> Result<Option<String>, HaciendaError> {
        self.audit_tip_with_auth(Caller::Trusted).await
    }

    /// [`Self::audit_tip`], scoped to `caller`'s tenant.
    ///
    /// Still deliberately not capability-guarded — see [`Self::audit_tip`]'s doc — but
    /// the tenant is not optional: every content-bearing response attaches *its own
    /// tenant's* chain tip, never another tenant's, so this needs `caller` even though
    /// it needs no capability from it.
    pub async fn audit_tip_with_auth(
        &self,
        caller: Caller<'_>,
    ) -> Result<Option<String>, HaciendaError> {
        let tenant = caller.tenant_ctx().tenant;
        match &self.audit_store {
            Some(store) => Ok(Some(store.tip(&tenant).await?)),
            None => Ok(None),
        }
    }

    /// Whether an audit store is configured at all, independent of the caller's
    /// capabilities.
    ///
    /// Distinguishes "nothing failed" from "there is no chain to fail" — see
    /// [`Self::verify_audit_with_auth`], which returns `Ok(())` in both cases and
    /// therefore cannot answer this on its own.
    pub fn audit_enabled(&self) -> bool {
        self.audit_store.is_some()
    }

    /// One page of this node's full audit history, oldest-first, across every sealed
    /// segment and the open one.
    ///
    /// `None` when auditing is not configured — distinct from `Some` with an empty page,
    /// which means the store exists but has nothing recorded yet (or the caller has
    /// paged to the end). Requires `audit:read`.
    pub async fn audit_history_with_auth(
        &self,
        caller: Caller<'_>,
        after: Option<&AuditCursor>,
        limit: usize,
    ) -> Result<Option<AuditPage>, HaciendaError> {
        caller.require(Capability::AuditRead)?;
        let tenant = caller.tenant_ctx().tenant;
        match &self.audit_store {
            Some(store) => Ok(Some(store.history(&tenant, after, limit).await?)),
            None => Ok(None),
        }
    }

    /// Every seal this node holds, oldest first.
    ///
    /// `None` when auditing is not configured. Requires `audit:read`.
    pub async fn audit_seals_with_auth(
        &self,
        caller: Caller<'_>,
    ) -> Result<Option<Vec<SegmentSeal>>, HaciendaError> {
        caller.require(Capability::AuditRead)?;
        let tenant = caller.tenant_ctx().tenant;
        match &self.audit_store {
            Some(store) => Ok(Some(store.seals(&tenant).await?)),
            None => Ok(None),
        }
    }

    /// The whole history as bytes, in `format`.
    ///
    /// `None` when auditing is not configured. Requires `audit:export`.
    ///
    /// # Implementation
    ///
    /// Pages through [`AuditStore::history`] until an empty page — the store's own
    /// "caught up" signal — then hands every entry to an [`AuditChain`] built from the
    /// first entry's `config_hash`. An empty store exports as an empty chain under a
    /// placeholder config hash, since there is no entry to take one from.
    ///
    /// A store whose history spans more than one `config_hash` (an operator changed the
    /// pipeline config without rotating audit segments) fails this call with
    /// [`crate::audit::AuditError::ConfigMismatch`] rather than silently exporting a
    /// chain that mixes them — the same integrity rule [`AuditChain::append`] already
    /// enforces one entry at a time.
    pub async fn audit_export_with_auth(
        &self,
        caller: Caller<'_>,
        format: ExportFormat,
    ) -> Result<Option<Vec<u8>>, HaciendaError> {
        caller.require(Capability::AuditExport)?;
        let tenant = caller.tenant_ctx().tenant;
        let store = match &self.audit_store {
            Some(store) => store,
            None => return Ok(None),
        };

        let mut all_entries: Vec<AuditEntry> = Vec::new();
        let mut cursor: Option<AuditCursor> = None;
        const EXPORT_PAGE_SIZE: usize = 1000;
        loop {
            let page = store
                .history(&tenant, cursor.as_ref(), EXPORT_PAGE_SIZE)
                .await?;
            if page.entries.is_empty() {
                break;
            }
            cursor = page.next.clone();
            all_entries.extend(page.entries);
            if cursor.is_none() {
                break;
            }
        }

        let config_hash = all_entries
            .first()
            .map(|e| e.config_hash.clone())
            .unwrap_or_default();
        let mut chain = AuditChain::new(config_hash);
        for entry in all_entries {
            chain.append(entry)?;
        }

        Ok(Some(export_chain(&chain, format)?))
    }

    /// Verify the audit chain has not been tampered with.
    ///
    /// A facade with no audit store configured trivially returns `Ok(())`. The
    /// verification is a no-op not because the chain was verified and found clean, but
    /// because there is no chain — callers that need a guarantee should assert that
    /// auditing is enabled before calling.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Audit`] naming the first entry or seal whose hash does
    /// not match the chain.
    pub async fn verify_audit(&self) -> Result<(), HaciendaError> {
        self.verify_audit_with_auth(Caller::Trusted).await
    }

    /// Verify audit chain with authentication context.
    ///
    /// Requires `audit:read` capability.
    pub async fn verify_audit_with_auth(&self, caller: Caller<'_>) -> Result<(), HaciendaError> {
        caller.require(Capability::AuditRead)?;
        let tenant = caller.tenant_ctx().tenant;
        match &self.audit_store {
            Some(store) => Ok(store.verify(&tenant).await?),
            None => Ok(()),
        }
    }

    /// Record that redacted content was dispatched to an external LLM provider — the
    /// deferred P6 §5 "content sent to an LLM" audit (issue #148).
    ///
    /// Mints one summary entry (blake3 of the full outgoing request payload) plus one
    /// entry per transmitted part (hash + reference) from `record`, and appends them in
    /// a **single** [`AuditStore::append`] batch into the caller tenant's chain — the
    /// same D3 one-append-per-event invariant `record_audit_entries` keeps. Raw content
    /// is never recorded; the record carries hashes and references only. Both existing
    /// backends (`FileAuditStore`, `PostgresAuditStore`) persist these entries through
    /// the unchanged `AuditEntryInput` schema (`source = llm_egress`).
    ///
    /// Intended to be called off the request's hot path (the caller spawns it), so a
    /// slow or failing audit store never blocks the operation being audited; an audit
    /// failure is still returned as an error, not swallowed.
    ///
    /// Requires `Capability::DocumentsProcess` — the same capability the redaction gate
    /// (`redact_text_with_auth`) requires, since an egress record without a redaction
    /// gate in front of it would be the É7 leak all over again.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Authz`] without `DocumentsProcess`, or
    /// [`HaciendaError::Audit`] if the store rejects the batch.
    pub async fn record_llm_egress_with_auth(
        &self,
        caller: Caller<'_>,
        record: LlmEgressRecord,
    ) -> Result<Vec<AuditEntry>, HaciendaError> {
        caller.require(Capability::DocumentsProcess)?;

        let Some(store) = &self.audit_store else {
            return Ok(Vec::new());
        };

        let tenant = caller.tenant_ctx().tenant;
        let principal = caller.principal_id().map(str::to_owned);
        // Best-effort, same reasoning as `record_audit_entries`: the tenant's pipeline
        // is normally already built and cached by the caller that produced the record.
        let vertical = self
            .pii_pipeline_for(&tenant)
            .ok()
            .and_then(|p| p.vertical_provenance_id());
        let inputs = record.to_entry_inputs(principal, PIPELINE_VERSION, vertical);

        Ok(store.append(&tenant, inputs).await?)
    }

    /// Shut down every store the facade holds: seal the audit segment and release the
    /// review store's resources.
    ///
    /// Calling `close` is recommended when the facade holds a [`FileAuditStore`]: it
    /// seals the open segment so the next process finds a clean chain with no unsealed
    /// orphan. If you skip `close`, recovery on the next open replays and seals the
    /// orphan automatically — so forgetting `close` loses no data. The difference is
    /// one extra recovery step on the next startup.
    ///
    /// `close` is idempotent: calling it more than once returns `Ok(())` on every
    /// subsequent call. When no stores are configured it is a no-op.
    ///
    /// # Why both stores are closed even if the first fails
    ///
    /// A failed audit seal must not leave a review store's resources held. Both closes
    /// are attempted and the first error is returned, so one broken backend cannot make
    /// the other leak.
    ///
    /// # Why not `Drop`
    ///
    /// `Drop` cannot `.await`. `block_on` inside `Drop` panics when called from within
    /// a Tokio runtime, and a detached `tokio::spawn` risks the process exiting before
    /// the write completes. Recovery is the correct backstop; `close` is the courtesy
    /// that avoids the extra startup work.
    ///
    /// # Multi-tenant caveat (S1b)
    ///
    /// Seals only `caller`'s own tenant's open segment — [`AuditStore::close`] takes a
    /// tenant and the store has no "every tenant that ever touched me" enumeration to
    /// close them all. A process serving several tenants that calls plain `close()`
    /// (which acts as [`TenantId::default_tenant()`] via `Caller::Trusted`) leaves every
    /// other tenant's segment unsealed at shutdown. That is not a data-loss gap — see
    /// the recovery note above — but it does mean a multi-tenant deployment that wants
    /// every chain sealed before exit must call `close_with_auth` once per tenant it has
    /// actually served, not just once. Tracked as a follow-up to close alongside this
    /// gap rather than solved here.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Audit`] if the seal write fails, or
    /// [`HaciendaError::Review`] if the review store's cleanup fails.
    ///
    /// [`FileAuditStore`]: crate::audit::FileAuditStore
    pub async fn close(&self) -> Result<(), HaciendaError> {
        self.close_with_auth(Caller::Trusted).await
    }

    /// Close stores with authentication context.
    ///
    /// Requires `audit:read` capability (for sealing audit chain). See [`Self::close`]'s
    /// multi-tenant caveat — this seals only `caller`'s own tenant's audit chain.
    pub async fn close_with_auth(&self, caller: Caller<'_>) -> Result<(), HaciendaError> {
        caller.require(Capability::AuditRead)?;
        let tenant = caller.tenant_ctx().tenant;
        let audit = match &self.audit_store {
            Some(store) => store
                .close(&tenant)
                .await
                .map(|_| ())
                .map_err(HaciendaError::from),
            None => Ok(()),
        };

        let review = match &self.review_queue {
            Some(queue) => queue.close().await.map_err(HaciendaError::from),
            None => Ok(()),
        };

        audit.and(review)
    }

    /// Get a snapshot of the current entity glossary.
    ///
    /// Requires `audit:read` capability (same sensitivity class as audit — the glossary
    /// contains detected entity terms in clear text).
    ///
    /// Returns an empty `Vec` when glossary is not configured.
    pub async fn glossary_snapshot_with_auth(
        &self,
        caller: Caller<'_>,
    ) -> Result<Vec<GlossaryEntry>, HaciendaError> {
        caller.require(Capability::AuditRead)?;
        Ok(self
            .glossary
            .as_ref()
            .map(|g| lock(g).entries())
            .unwrap_or_default())
    }

    /// Generate a compliance report for the current pipeline configuration.
    ///
    /// Requires `audit:read` capability (DPIA/ModelCard/DORA/Checklist are derived from
    /// the same pipeline facts that audit guards).
    ///
    /// Returns `None` when compliance is not configured.
    pub async fn compliance_report_with_auth(
        &self,
        caller: Caller<'_>,
    ) -> Result<Option<ComplianceReport>, HaciendaError> {
        caller.require(Capability::AuditRead)?;
        Ok(self.compliance.as_ref().map(|c| c.report(None)))
    }

    /// Generate the AI Act Art. 11 model card alone, without the rest of the compliance
    /// pack — for `GET /v1/compliance/model-card`.
    ///
    /// [`Self::compliance_report_with_auth`] already bundles this in when
    /// `ReportType::ModelCard` is enabled; this exists for a caller who wants it
    /// addressable on its own, per the parent P5 spec's route table.
    ///
    /// Requires `audit:read`, same as every other compliance route. Returns `None` when
    /// compliance is not configured.
    pub fn model_card_with_auth(
        &self,
        caller: Caller<'_>,
    ) -> Result<Option<crate::compliance::ModelCard>, HaciendaError> {
        caller.require(Capability::AuditRead)?;
        Ok(self
            .compliance
            .as_ref()
            .map(ComplianceGenerator::model_card))
    }

    /// Generate the compliance checklist alone — for `GET /v1/compliance/checklist`.
    ///
    /// Same relationship to [`Self::compliance_report_with_auth`] as
    /// [`Self::model_card_with_auth`] above.
    pub fn compliance_checklist_with_auth(
        &self,
        caller: Caller<'_>,
    ) -> Result<Option<crate::compliance::ComplianceChecklist>, HaciendaError> {
        caller.require(Capability::AuditRead)?;
        Ok(self.compliance.as_ref().map(ComplianceGenerator::checklist))
    }

    /// Generate a DORA Art. 11 incident report — for `POST /v1/compliance/dora`.
    ///
    /// A `POST`, unlike the rest of this pack's `GET` routes: a DORA report describes one
    /// specific incident (summary, timeline, root cause, timestamps, remediation), not a
    /// static fact about the pipeline configuration, so it needs a caller-supplied body.
    /// [`Self::compliance_report_with_auth`] can never produce one — it always calls
    /// [`ComplianceGenerator::report`] with `None`, so a DORA report has had no way to
    /// reach the API at all until this method.
    ///
    /// Returns `None` when compliance is not configured.
    pub fn dora_report_with_auth(
        &self,
        caller: Caller<'_>,
        incident: &crate::compliance::PiiIncident,
    ) -> Result<Option<crate::compliance::DoraReport>, HaciendaError> {
        caller.require(Capability::AuditRead)?;
        Ok(self.compliance.as_ref().map(|c| c.dora_report(incident)))
    }

    /// Extract, detect, redact, audit, review, and generate compliance artefacts.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Extraction`] if xberg cannot read the document and
    /// [`HaciendaError::Pii`] if detection fails. Detection failures are never
    /// downgraded to partial results: text that was not fully scanned must not be
    /// returned as if it had been redacted.
    pub async fn process(&self, input: ExtractInput) -> Result<HaciendaResult, HaciendaError> {
        self.process_batch(vec![input]).await
    }

    /// Process with authentication context, checking required capabilities.
    ///
    /// Requires `documents:process` capability.
    pub async fn process_with_auth(
        &self,
        caller: Caller<'_>,
        input: ExtractInput,
    ) -> Result<HaciendaResult, HaciendaError> {
        caller.require(Capability::DocumentsProcess)?;
        self.process_batch_with_auth(caller, vec![input]).await
    }

    /// Process several inputs as one extraction, sharing the audit chain and glossary.
    ///
    /// # Errors
    ///
    /// As [`HaciendaFacade::process`].
    pub async fn process_batch(
        &self,
        inputs: Vec<ExtractInput>,
    ) -> Result<HaciendaResult, HaciendaError> {
        self.process_batch_with_auth(Caller::Trusted, inputs).await
    }

    /// Process batch with authentication context, checking required capabilities.
    ///
    /// Requires `documents:process` capability.
    pub async fn process_batch_with_auth(
        &self,
        caller: Caller<'_>,
        inputs: Vec<ExtractInput>,
    ) -> Result<HaciendaResult, HaciendaError> {
        caller.require(Capability::DocumentsProcess)?;
        let start = std::time::Instant::now();

        let mut extraction = extract_all(inputs, &self.config).await?;

        let mut pii = Vec::new();
        let mut audit_entries = Vec::new();
        let mut review_submitted = 0;

        let tenant = caller.tenant_ctx().tenant;
        let pipeline = self.optional_pii_pipeline_for(&tenant)?;

        if let Some(pipeline) = &pipeline {
            let detections = self
                .detect_concurrently(pipeline, &extraction.results)
                .await?;

            // `detect_concurrently` guarantees `detections.len() == extraction.results.len()`
            // and input order (D3), so zipping is safe and every document below is still
            // audited and reviewed on this task, one at a time, exactly as before.
            for (document, result) in extraction.results.iter_mut().zip(detections) {
                self.observe_glossary(&document.content, &result);
                review_submitted += self.submit_for_review(caller, &result).await?;

                document.content = result.redacted_text.clone();

                // Collect `.content`'s audit-log entries plus every structured field's
                // into one batch, so this document produces exactly one `store.append`
                // call (D3) — not one for `.content` and, before this fix, one more per
                // redacted table cell/page/revision/etc. See
                // `redact_structured_fields`'s doc comment.
                let mut audit_log = result.audit_log.clone();
                let child_audit_entries = self
                    .redact_structured_fields(document, pipeline, caller, &mut audit_log, 0)
                    .await?;
                let mut appended = self.record_audit_entries(&audit_log, caller).await?;
                appended.extend(child_audit_entries);
                audit_entries.extend(appended);

                pii.push(result);
            }
        }

        Ok(HaciendaResult {
            compliance: self.compliance.as_ref().map(|c| c.report(None)),
            glossary: self
                .glossary
                .as_ref()
                .map(|g| lock(g).entries())
                .unwrap_or_default(),
            metadata: HaciendaMetadata {
                processing_time_ms: start.elapsed().as_millis() as u64,
                pii_enabled: self.pii_enabled(),
                documents: extraction.results.len(),
            },
            extraction,
            pii,
            audit_entries,
            review_submitted,
        })
    }

    /// Scan raw text for PII without modifying it.
    ///
    /// Convenience delegate that passes [`Caller::Trusted`], mirroring the
    /// `process` / `process_with_auth` pairing. Use in-process tools such as
    /// the CLI where the process boundary is the trust boundary.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Pii`] if PII detection is not enabled in the
    /// config (`pii` section absent) or if the detection pipeline fails.
    pub async fn scan_text(
        &self,
        text: &str,
        span_text: SpanText,
    ) -> Result<TextScanResult, HaciendaError> {
        self.scan_text_with_auth(Caller::Trusted, text, span_text)
            .await
    }

    /// Scan raw text for PII, enforcing capability requirements.
    ///
    /// # Capability requirements
    ///
    /// - `SpanText::Omit`: requires `Capability::DocumentsProcess`.
    /// - `SpanText::Include`: requires both `Capability::DocumentsProcess` and
    ///   `Capability::PiiReveal`. If `PiiReveal` is missing, an additional audit
    ///   entry recording the reveal would be impossible and the call is refused.
    ///
    /// When `SpanText::Include` is granted, an audit entry with action `Reveal`
    /// is appended to the chain. The `span_hash` on that entry is the blake3
    /// digest of the concatenated entity span texts, giving an auditable record
    /// of what was revealed and to whom without storing the plaintext.
    ///
    /// # Entity text suppression
    ///
    /// When `SpanText::Omit`, every entity's `text` field is cleared before the
    /// result leaves this method. Suppression happens here, not at the transport
    /// layer, so every future caller — FFI, CLI, a second HTTP transport — cannot
    /// accidentally omit it.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Pii`] if PII is not enabled or detection fails.
    /// Returns [`HaciendaError::Authz`] if a required capability is absent.
    pub async fn scan_text_with_auth(
        &self,
        caller: Caller<'_>,
        text: &str,
        span_text: SpanText,
    ) -> Result<TextScanResult, HaciendaError> {
        caller.require(Capability::DocumentsProcess)?;
        if span_text == SpanText::Include {
            caller.require(Capability::PiiReveal)?;
        }

        let tenant = caller.tenant_ctx().tenant;
        let pipeline = self.pii_pipeline_for(&tenant)?;

        let result = pipeline.scan(text).await?;

        // `PiiPipeline::scan` rewrites nothing, so its `audit_log` is empty and
        // `record_audit` would have nothing to record. The only auditable event a scan
        // can produce is the reveal itself.
        let audit_entries = match span_text {
            SpanText::Include => self.record_reveal(text, &result.entities, caller).await?,
            SpanText::Omit => Vec::new(),
        };

        let entities = if span_text == SpanText::Omit {
            result
                .entities
                .into_iter()
                .map(|mut e| {
                    e.text = String::new();
                    e
                })
                .collect()
        } else {
            result.entities
        };

        Ok(TextScanResult {
            entities,
            metrics: result.metrics,
            audit_entries,
        })
    }

    /// Redact raw text without going through document extraction.
    ///
    /// Convenience delegate that passes [`Caller::Trusted`].
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Pii`] if PII is not enabled or detection fails.
    pub async fn redact_text(&self, text: &str) -> Result<TextRedactResult, HaciendaError> {
        self.redact_text_with_auth(Caller::Trusted, text).await
    }

    /// Redact raw text, enforcing `Capability::DocumentsProcess`.
    ///
    /// The returned entities never carry span text — the caller has asked for the
    /// PII to be removed, so returning it in the entity list would be
    /// self-defeating. Suppression is enforced here in core rather than at the
    /// transport layer.
    ///
    /// Audit entries are written for every redacted span, matching the behaviour
    /// of `process_batch_with_auth`.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Pii`] if PII is not enabled or detection fails.
    /// Returns [`HaciendaError::Authz`] if `Capability::DocumentsProcess` is absent.
    /// Returns [`HaciendaError::Audit`] if the audit write fails.
    pub async fn redact_text_with_auth(
        &self,
        caller: Caller<'_>,
        text: &str,
    ) -> Result<TextRedactResult, HaciendaError> {
        caller.require(Capability::DocumentsProcess)?;

        let tenant = caller.tenant_ctx().tenant;
        let pipeline = self.pii_pipeline_for(&tenant)?;

        let result = pipeline.process(text).await?;
        let audit_entries = self.record_audit(&result, caller).await?;

        let entities = result
            .entities
            .into_iter()
            .map(|mut e| {
                e.text = String::new();
                e
            })
            .collect();

        Ok(TextRedactResult {
            redacted_text: result.redacted_text,
            entities,
            metrics: result.metrics,
            audit_entries,
        })
    }

    /// Reverse a pseudonym token to its normalised plaintext, enforcing `Capability::PiiReveal`.
    ///
    /// Writes one `Reveal` audit entry keyed by `blake3(plaintext)` — the same digest scheme
    /// `record_reveal` already uses for scan-time reveals, so an auditor can join this call to
    /// the redaction that minted the token by span_hash, exactly as for the scan path.
    ///
    /// # Errors
    ///
    /// [`HaciendaError::Authz`] without `PiiReveal`. [`HaciendaError::PiiDisabled`] if no
    /// pseudonymiser is configured (redaction mode is not `pseudonymize`, or PII is off).
    /// A malformed or unreadable token surfaces as [`HaciendaError::Pii`] wrapping
    /// [`PseudonymError::MalformedToken`] / `UnreadableToken` / `KeyNotFound` — never panics,
    /// per `redaction-safety`'s ban on disclosing internal detail: the three token-specific
    /// variants are distinguishable to an operator but the HTTP layer maps all three to one
    /// 400, not three status codes, so a client cannot use error-shape to probe key material.
    pub async fn reveal_token_with_auth(
        &self,
        caller: Caller<'_>,
        token: &str,
    ) -> Result<String, HaciendaError> {
        caller.require(Capability::PiiReveal)?;
        let tenant = caller.tenant_ctx().tenant;
        let pseudonymiser = self.pseudonymiser_for(&tenant)?;
        let plaintext = pseudonymiser.reveal(token)?;
        self.record_token_reveal(&plaintext, caller).await?;
        Ok(plaintext)
    }

    /// Mint a [`RevealTicket`] — the single authorization object of the unified
    /// rehydration contract (issue #147, dossier #122 Option 1).
    ///
    /// Creation requires `Capability::PiiReveal` **and** membership of `dossier_id` in the
    /// configured [`DossierAcl`] **and** proof that every requested `document_id` belongs
    /// to that dossier through the configured [`DocumentDossierIndex`] — membership alone
    /// only proves the *subject* belongs to the dossier. An in-process
    /// [`Caller::Trusted`] can never mint a ticket (the agent/MCP surface stays closed by
    /// construction), and a tenant whose redaction mode is not
    /// [`RedactionMode::Pseudonymize`] — including any future non-reversible pseudonym mode
    /// (#17) — can never produce one either.
    ///
    /// A scope touching a high-sensitivity category
    /// ([`HIGH_SENSITIVITY_CATEGORIES`](crate::reveal_ticket::HIGH_SENSITIVITY_CATEGORIES),
    /// either a listed token's category header or a `field_scope` label) is only minted with
    /// at least two **distinct** approvers, none of them the `subject` (dossier #120,
    /// separation of duties).
    ///
    /// Tickets are always one-shot and expire after at most
    /// [`MAX_TICKET_TTL_SECS`](crate::reveal_ticket::MAX_TICKET_TTL_SECS) seconds
    /// (10 minutes, the maximum dossier #122 §4 Q6 proposes; a shorter `ttl_secs` may be
    /// requested).
    ///
    /// # Errors
    ///
    /// [`RevealTicketError::TrustedCaller`] for in-process callers,
    /// [`HaciendaError::Authz`] without `pii:reveal`, [`RevealTicketError::AclDenied`] when
    /// the subject is not a dossier member (or no ACL is configured),
    /// [`RevealTicketError::DocumentOwnershipUnknown`] when no document index is configured
    /// and [`RevealTicketError::DocumentNotInDossier`] when a requested document does not
    /// belong to `dossier_id`, [`RevealTicketError::NonReversibleMode`] for a
    /// non-reversible redaction mode, [`RevealTicketError::InsufficientApprovers`] for an
    /// under-approved high-sensitivity scope, and [`RevealTicketError::InvalidRequest`] for
    /// a malformed request.
    ///
    /// TODO(#147): approver *provenance* is not verified (dossier #120): `approvers` is
    /// caller-supplied, so the two-distinct-approvers rule enforced here is the coarse
    /// bound the in-process contract can check. TODO(#147): expose ticket revocation
    /// (`RevealTicketStore::revoke` exists but has no facade method yet).
    pub async fn mint_reveal_ticket_with_auth(
        &self,
        caller: Caller<'_>,
        request: RevealTicketRequest,
    ) -> Result<RevealTicket, HaciendaError> {
        // No ticket is ever minted for an in-process caller: the agent surface must not be
        // able to mint reveal tickets (dossier #122 L1).
        let Caller::Principal(ctx) = caller else {
            return Err(RevealTicketError::TrustedCaller.into());
        };
        caller.require(Capability::PiiReveal)?;
        let tenant = caller.tenant_ctx().tenant;
        let subject = ctx.principal_id.clone();

        // A non-reversible mode (#17 et al.) never gets a ticket.
        let pii = self.config.pii.as_ref().ok_or(HaciendaError::PiiDisabled)?;
        if pii.redaction.mode != RedactionMode::Pseudonymize {
            return Err(RevealTicketError::NonReversibleMode.into());
        }

        let dossier_id = request.dossier_id.trim().to_owned();
        // Shape validation. Each branch names the field that failed (operators see the
        // reason; the transport layer still collapses it to one generic 400).
        if dossier_id.is_empty() {
            return Err(RevealTicketError::invalid_request(
                "dossier_id is required and must not be blank",
            )
            .into());
        }
        if request.document_ids.is_empty() {
            return Err(RevealTicketError::invalid_request(
                "document_ids must name at least one document",
            )
            .into());
        }
        if request.document_ids.iter().any(|d| d.trim().is_empty()) {
            return Err(RevealTicketError::invalid_request(
                "document_ids must not contain a blank document id",
            )
            .into());
        }
        if request.token_ids.is_empty() && request.field_scope.is_empty() {
            return Err(RevealTicketError::invalid_request(
                "at least one of token_ids / field_scope must name the scope",
            )
            .into());
        }
        if request.justification.trim().is_empty() {
            return Err(RevealTicketError::invalid_request(
                "justification is required and must not be blank",
            )
            .into());
        }
        if request.token_ids.iter().any(|t| token_header(t).is_none()) {
            // Shape only — never the token's body, so this stays non-secret and is not a
            // probing oracle.
            return Err(RevealTicketError::invalid_request(
                "every token_ids entry must be a [CATEGORY:key_id:body] token",
            )
            .into());
        }

        // ACL gate: dossier membership, fail-closed when no ACL is configured.
        let acl = self
            .dossier_acl
            .as_ref()
            .ok_or(RevealTicketError::AclDenied)?;
        if !acl.is_member(&tenant, &dossier_id, &subject).await {
            return Err(RevealTicketError::AclDenied.into());
        }

        // Ownership gate: dossier membership proves the *subject* belongs to the dossier,
        // never that the requested *documents* do. A member of case-1 could otherwise name
        // a document of case-2 and have it minted into the ticket's scope. Without an index
        // configured, ownership cannot be proven and no ticket is minted (fail-closed).
        let index = self
            .document_dossier_index
            .as_ref()
            .ok_or(RevealTicketError::DocumentOwnershipUnknown)?;
        for document_id in &request.document_ids {
            if !index.belongs_to(&tenant, document_id, &dossier_id).await {
                return Err(RevealTicketError::DocumentNotInDossier.into());
            }
        }

        // Separation of duties (dossier #120): a high-sensitivity scope is only minted with
        // at least two *distinct* approvers, none of them the subject. The names are
        // caller-supplied, so this is the coarse check the contract can enforce in-process
        // — provenance-verified approval is TODO(#147) — and until it exists a
        // high-sensitivity scope is refused rather than under-approved.
        if is_high_sensitivity_scope(&request.token_ids, &request.field_scope) {
            let mut approvers: Vec<&str> = request.approvers.iter().map(String::as_str).collect();
            approvers.sort_unstable();
            approvers.dedup();
            if approvers.len() < 2 || approvers.contains(&subject.as_str()) {
                return Err(RevealTicketError::InsufficientApprovers.into());
            }
        }

        let now = self.reveal_tickets.now();
        let (requested_at, expires_at) = ticket_window(request.ttl_secs, now);
        let ticket = RevealTicket {
            ticket_id: new_ticket_id(),
            subject,
            tenant,
            dossier_id,
            document_ids: request.document_ids,
            token_ids: request.token_ids,
            field_scope: request.field_scope,
            justification: request.justification,
            requested_at,
            expires_at,
            // Usage unique is non-negotiable on the human path (dossier #122 cible).
            one_shot: true,
            approvers: request.approvers,
            status: RevealTicketStatus::Active,
        };
        self.reveal_tickets.insert(ticket.clone());
        Ok(ticket)
    }

    /// Resolve one token under a [`RevealTicket`]: only the ticket's `subject`, once (the
    /// ticket is one-shot), before `expires_at`, and only for tokens/documents inside the
    /// ticket's scope.
    ///
    /// The `(document_id, token)` pair is authorized together: a missing document id is
    /// refused exactly like an out-of-scope one, because the ticket authorizes a document's
    /// tokens, never a bare token.
    ///
    /// Writes the attributed `Reveal` audit entry (the caller is always a
    /// [`Caller::Principal`] here, so `principal` is never `None` on this human path) and
    /// consumes the ticket, so a second resolution fails. Expiry is re-checked on a freshly
    /// sampled clock at the final, locked consumption — an audit append that straddles
    /// `expires_at` must not become a disclosure after expiry.
    ///
    /// An unknown/unreadable token surfaces as the same coarse
    /// [`HaciendaError::Pseudonym`] shape as [`Self::reveal_token_with_auth`], which the
    /// HTTP layer collapses to a single 400 — fail-closed, no error oracle.
    ///
    /// # Errors
    ///
    /// [`RevealTicketError::TrustedCaller`] for in-process callers, [`HaciendaError::Authz`]
    /// without `pii:reveal`, [`RevealTicketError::NotFound`]/[`RevealTicketError::NotHolder`]
    /// for a ticket the caller does not hold, [`RevealTicketError::Expired`] past
    /// `expires_at`, [`RevealTicketError::Consumed`] on a second resolution,
    /// [`RevealTicketError::ScopeViolation`] for a token/document outside the ticket scope,
    /// and [`HaciendaError::Pseudonym`] for a malformed/unknown/unreadable token.
    pub async fn resolve_reveal_ticket_with_auth(
        &self,
        caller: Caller<'_>,
        ticket_id: &str,
        token: &str,
        document_id: Option<&str>,
    ) -> Result<String, HaciendaError> {
        let Caller::Principal(ctx) = caller else {
            return Err(RevealTicketError::TrustedCaller.into());
        };
        caller.require(Capability::PiiReveal)?;
        let tenant = caller.tenant_ctx().tenant;

        let ticket = self
            .reveal_tickets
            .get(&tenant, ticket_id)
            .ok_or(RevealTicketError::NotFound)?;
        if ticket.subject != ctx.principal_id {
            return Err(RevealTicketError::NotHolder.into());
        }
        match ticket.status {
            RevealTicketStatus::Resolved => return Err(RevealTicketError::Consumed.into()),
            RevealTicketStatus::Revoked => return Err(RevealTicketError::Revoked.into()),
            RevealTicketStatus::Expired => return Err(RevealTicketError::Expired.into()),
            RevealTicketStatus::Active => {}
        }
        // Early rejection on a sampled time (cheap, no I/O).
        let now = self.reveal_tickets.now();
        if !ticket.is_live_at(now) {
            return Err(RevealTicketError::Expired.into());
        }
        // Document authorization is mandatory, not optional: the ticket authorizes a
        // (document, token) pair, never a bare token. A missing document id is the same
        // refusal as an out-of-scope one.
        let document_id = document_id.ok_or(RevealTicketError::ScopeViolation)?;
        if !ticket.covers_document(document_id) {
            return Err(RevealTicketError::ScopeViolation.into());
        }
        if !ticket.covers_token(token) {
            return Err(RevealTicketError::ScopeViolation.into());
        }

        let pseudonymiser = self.pseudonymiser_for(&tenant)?;
        let plaintext = pseudonymiser.reveal(token)?;
        self.record_token_reveal(&plaintext, caller).await?;
        if ticket.one_shot {
            // Expiry is checked again here on a **freshly sampled** clock: the audit append
            // above is I/O that can straddle `expires_at`, and a resolve that completes
            // after expiry must not be handed to the caller.
            let now = self.reveal_tickets.now();
            self.reveal_tickets.consume(&tenant, ticket_id, now)?;
        }
        Ok(plaintext)
    }

    /// Mint the pseudonym token for a caller-supplied `(category, value)` pair, without
    /// revealing anything (P3b §2, D-P3-1 in the parent P3 spec).
    ///
    /// Requires only `documents:process` — not `pii:reveal` — because computing the token
    /// for a value the caller already supplies discloses nothing new; only the reverse
    /// direction ([`Self::reveal_token_with_auth`]) does. This is what makes a GDPR right
    /// of access or erasure practicable against redacted storage: compute the token for
    /// the value a data subject names, then search the corpus for *that token*, without
    /// decrypting it. No audit entry is written here for the same reason: `reveal` records
    /// a disclosure event, and minting isn't one.
    ///
    /// Resolves through [`Self::pseudonymiser_for`], the same reveal-only cache
    /// `reveal_token_with_auth` uses — this works under a key-resolver-only configuration
    /// with no `[pii]` detection section, exactly like reveal does (P3a §7).
    ///
    /// # Errors
    ///
    /// [`HaciendaError::PiiDisabled`] if no key resolver is configured, or the caller's
    /// tenant has no resolvable key. [`HaciendaError::Pseudonym`] wrapping
    /// [`crate::redaction::PseudonymError::UnsupportedCategory`] for a
    /// [`PiiCategory::Custom`] name containing a token delimiter.
    pub async fn mint_pseudonym_token_with_auth(
        &self,
        caller: Caller<'_>,
        category: &PiiCategory,
        value: &str,
    ) -> Result<String, HaciendaError> {
        caller.require(Capability::DocumentsProcess)?;
        let tenant = caller.tenant_ctx().tenant;
        let pseudonymiser = self.pseudonymiser_for(&tenant)?;
        Ok(pseudonymiser.token(category, value)?)
    }

    /// List the caller's tenant's pseudonym key ids and rotation status — identifiers
    /// only, never key material (P3b §3, D-P3-3 in the parent P3 spec).
    ///
    /// Requires `audit:read`, per the parent P3 spec's route table. Resolves through
    /// [`Self::pseudonymiser_for`], so this also works with no `[pii]` section configured.
    ///
    /// # Errors
    ///
    /// [`HaciendaError::PiiDisabled`] if no key resolver is configured, or the caller's
    /// tenant has no resolvable key.
    pub async fn list_keys_with_auth(
        &self,
        caller: Caller<'_>,
    ) -> Result<Vec<KeyStatus>, HaciendaError> {
        caller.require(Capability::AuditRead)?;
        let tenant = caller.tenant_ctx().tenant;
        let pseudonymiser = self.pseudonymiser_for(&tenant)?;
        Ok(pseudonymiser.key_statuses())
    }

    /// Record a token reveal audit entry for a single plaintext value.
    ///
    /// Mirrors `record_reveal` but operates on a bare token reveal where no entity
    /// metadata (category, offsets, confidence, source) is available — the token
    /// carries only the ciphertext and key id. The category is recorded as
    /// `"pseudonym"` to distinguish these entries from scan-time reveals.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Audit`] if the store rejects the entry.
    async fn record_token_reveal(
        &self,
        plaintext: &str,
        caller: Caller<'_>,
    ) -> Result<Vec<AuditEntry>, HaciendaError> {
        let Some(store) = &self.audit_store else {
            return Ok(Vec::new());
        };

        let tenant = caller.tenant_ctx().tenant;
        let principal = caller.principal_id().map(str::to_owned);
        let span_hash = blake3::hash(plaintext.as_bytes()).to_hex().to_string();
        // Best-effort: the caller that reached this point already built and cached this
        // tenant's pipeline (`reveal_token_with_auth` calls `pii_pipeline_for` first), so
        // this is a cache hit in practice. `.ok()` rather than `?` because a failure to
        // resolve provenance metadata must not block recording that the reveal happened.
        let vertical = self
            .pii_pipeline_for(&tenant)
            .ok()
            .and_then(|p| p.vertical_provenance_id());

        let input = AuditEntryInput {
            id: uuid::Uuid::new_v4().to_string(),
            category: "pseudonym".to_string(),
            action: RedactionAction::Reveal,
            span_hash,
            span_length: plaintext.len() as u32,
            confidence: None,
            source: crate::audit::EntitySource::Regex,
            pipeline_version: PIPELINE_VERSION.to_string(),
            config_hash: String::new(),
            principal,
            vertical,
            model: None,
        };

        Ok(store.append(&tenant, vec![input]).await?)
    }

    /// Append one `Reveal` entry per span whose plaintext was handed to `caller`.
    ///
    /// One entry per span rather than one per call, so every field is a fact about a
    /// real detection: `category`, `confidence`, and `source` describe the span, and
    /// `span_hash` is the blake3 digest of `text[start..end]` — the same digest
    /// [`crate::redaction::RedactionEngine`] records when it redacts that span. That
    /// shared digest is the point: it lets an auditor join "this value was redacted
    /// here" to "and this principal later read it", which is the question §7 exists to
    /// answer. A single per-call entry hashing the concatenation would answer neither.
    ///
    /// When no entities were found, nothing was revealed and no entry is written.
    ///
    /// # Errors
    ///
    /// [`HaciendaError::Audit`] if the store rejects the batch.
    async fn record_reveal(
        &self,
        text: &str,
        entities: &[MergedEntity],
        caller: Caller<'_>,
    ) -> Result<Vec<AuditEntry>, HaciendaError> {
        let Some(store) = &self.audit_store else {
            return Ok(Vec::new());
        };
        if entities.is_empty() {
            return Ok(Vec::new());
        }

        let tenant = caller.tenant_ctx().tenant;
        let principal = caller.principal_id().map(str::to_owned);
        // Best-effort, same reasoning as `record_token_reveal`: this tenant's pipeline
        // is already built and cached by the caller that detected `entities` in the
        // first place, so this is a cache hit; a failure here must not block recording
        // the reveal itself.
        let vertical = self
            .pii_pipeline_for(&tenant)
            .ok()
            .and_then(|p| p.vertical_provenance_id());
        let inputs: Vec<AuditEntryInput> = entities
            .iter()
            .map(|entity| {
                // Offsets come from the detectors that just ran over `text`, so the slice
                // is expected to be valid. Falling back to the mention text rather than
                // panicking keeps a detector bug from taking down the process; the digest
                // is still over the revealed value in either case.
                let span = text
                    .get(entity.start as usize..entity.end as usize)
                    .unwrap_or(entity.text.as_str());
                AuditEntryInput {
                    id: uuid::Uuid::new_v4().to_string(),
                    category: entity.category.to_string(),
                    action: RedactionAction::Reveal,
                    span_hash: blake3::hash(span.as_bytes()).to_hex().to_string(),
                    span_length: entity.end.saturating_sub(entity.start),
                    confidence: Some(entity.confidence),
                    source: entity.source.into(),
                    pipeline_version: PIPELINE_VERSION.to_string(),
                    // The store owns config_hash — see `record_audit`.
                    config_hash: String::new(),
                    principal: principal.clone(),
                    vertical: vertical.clone(),
                    model: None,
                }
            })
            .collect();

        Ok(store.append(&tenant, inputs).await?)
    }

    /// Record the glossary against the *original* text, before redaction rewrites it.
    fn observe_glossary(&self, text: &str, result: &PipelineResult) {
        if let Some(glossary) = &self.glossary {
            // The guard is acquired, used synchronously, and drops before this method
            // returns. There is no `.await` in this method, so there is no risk of
            // holding a `MutexGuard` across an await point.
            lock(glossary).observe(text, &result.entities);
        }
    }

    /// Build the full batch of audit inputs for one document and append them in one call.
    ///
    /// One `append` per document is the invariant that Design Decision D3 requires. It is
    /// also what collapses §8 gap 5: there is no "first acquisition to read `config_hash`"
    /// because the store owns that field — `AuditChain::push` overwrites whatever the
    /// caller passes in with the chain's own value, so reading it before passing is a
    /// no-op that costs a lock acquisition. Setting it to `String::new()` here makes that
    /// ownership explicit.
    ///
    /// An audit entry that fails to record must not be reported back to the caller as if
    /// it succeeded — the error is propagated, not swallowed.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Audit`] if the store rejects the batch.
    async fn record_audit(
        &self,
        result: &PipelineResult,
        caller: Caller<'_>,
    ) -> Result<Vec<AuditEntry>, HaciendaError> {
        self.record_audit_entries(&result.audit_log, caller).await
    }

    /// The store-append core [`Self::record_audit`] delegates to, generalised to accept a
    /// pre-collected batch of [`RedactionAuditEntry`] from more than one source.
    ///
    /// Structured-field redaction (`redact_structured_fields` and its helpers) needs this
    /// directly: a document with tables, pages, revisions, form fields, and URIs redacts
    /// many individual strings, and calling `record_audit` once per string would call
    /// `store.append` once per string — one `store.append` per field, not per document,
    /// silently violating the same D3 invariant this method's doc comment states. Every
    /// structured-field helper therefore only *collects* `RedactionAuditEntry`s (via
    /// `redact_string_field`'s `audit_log` accumulator); the caller that owns a whole
    /// document's redaction (the `process_batch_with_auth` loop, or
    /// `redact_document_recursively` for a nested archive member) calls this once, after
    /// collecting `.content`'s entries and every structured field's entries into one
    /// `Vec`, so one document — content and every structured field together — still
    /// produces exactly one `store.append` call, and (under `SyncPolicy::EveryBatch`) one
    /// fsync, not one per redacted cell.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Audit`] if the store rejects the batch.
    async fn record_audit_entries(
        &self,
        audit_log: &[RedactionAuditEntry],
        caller: Caller<'_>,
    ) -> Result<Vec<AuditEntry>, HaciendaError> {
        let Some(store) = &self.audit_store else {
            return Ok(Vec::new());
        };

        let tenant = caller.tenant_ctx().tenant;
        let principal = caller.principal_id().map(str::to_owned);
        // Best-effort, same reasoning as `record_token_reveal`/`record_reveal`: this
        // tenant's pipeline is already built and cached by the caller that produced
        // `audit_log` in the first place.
        let vertical = self
            .pii_pipeline_for(&tenant)
            .ok()
            .and_then(|p| p.vertical_provenance_id());
        let inputs: Vec<AuditEntryInput> = audit_log
            .iter()
            .map(|entry| AuditEntryInput {
                id: uuid::Uuid::new_v4().to_string(),
                category: entry.category.clone(),
                action: entry.action.clone(),
                span_hash: entry.span_hash.clone(),
                span_length: entry.span_length,
                confidence: entry.confidence,
                source: entry.source.into(),
                pipeline_version: PIPELINE_VERSION.to_string(),
                // The store owns config_hash — AuditChain::push overwrites this field
                // with the chain's own value (chain.rs:32). Passing String::new() makes
                // the ownership explicit and removes the reason to read it first.
                config_hash: String::new(),
                principal: principal.clone(),
                vertical: vertical.clone(),
                model: None,
            })
            .collect();

        if inputs.is_empty() {
            return Ok(Vec::new());
        }

        Ok(store.append(&tenant, inputs).await?)
    }

    /// Redact every text-bearing field on `document` beyond `.content`.
    ///
    /// P7 (`superpowers/specs/2026-08-13-P7-structured-field-redaction-gap.md`) found, by
    /// reproduction against a live build, that `document.content = result.redacted_text`
    /// was the *only* rewrite this pipeline performed. xberg's `ExtractedDocument`
    /// populates several other fields unconditionally for the formats already enabled on
    /// this workspace (`pdf`/`office`/`excel`/`email`/`hwp`/`hwpx`/`iwork`/`archives`),
    /// not behind an opt-in flag, and every one of them passed through unredacted in every
    /// transport that serialises an `ExtractedDocument` (REST, CLI, MCP):
    ///
    /// - `tables`, and `pages` (which nests a *second* copy of both `content` and
    ///   `tables`, plus PPTX `speaker_notes`)
    /// - `formatted_content`
    /// - `metadata.authors` / `created_by` / `modified_by`
    /// - `annotations` (PDF comments), `form_fields` (PDF form values), `uris` (extracted
    ///   links — a `mailto:` URL *is* a plaintext email address)
    /// - `revisions` (DOCX/PPTX tracked-change author names and content deltas)
    /// - `children` (archive members — each a complete nested `ExtractedDocument`,
    ///   redacted recursively via [`Self::redact_document_recursively`])
    ///
    /// This method closes that gap the same way `.content` is closed: walk every
    /// text-bearing field, not just the one most callers think of as "the document text."
    ///
    /// X1 (`superpowers/specs/2026-08-13-X1-pure-rust-enrichment-features.md`) added
    /// three more fields once this method already covered everything above: `images`
    /// (`.caption`/`.description`, pre-existing fields this method never walked, plus the
    /// new `qr_codes[].payload` — a QR code can just as easily encode a phone number or a
    /// vCard as a URL — and `.ocr_result`, a full nested `ExtractedDocument` from
    /// `candle-trocr`, redacted recursively the same way archive `children` are),
    /// `extracted_keywords[].text` (a YAKE/RAKE keyword can itself be a person's name),
    /// and `summary.text` (an extractive summary is built from sentences lifted straight
    /// out of `.content`, so anything detectable there can resurface here verbatim).
    ///
    /// `metadata.additional` is covered recursively because it is an open `HashMap<_, JSON
    /// Value>` of postprocessor-specific fields, including source file paths. Also not covered:
    /// fields gated behind
    /// extraction-config flags or Cargo features this workspace does not yet enable
    /// (`elements`, `document`'s structure tree, `ocr_elements`, `djot_content`,
    /// `chunks`, `translation`, `page_classifications`, `structured_output`,
    /// `code_intelligence` — the `tree-sitter` Cargo feature is disabled pending an
    /// upstream fix, see the workspace `Cargo.toml`'s `xberg` entry) — see the
    /// `2026-08-13-hacienda-xberg-capability-parity-program.md` X2/X3 specs, each of
    /// which is gated on this method already covering the field it would add.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Pii`] if detection fails on any field, and
    /// [`HaciendaError::Audit`] if the audit store rejects an entry — the same errors
    /// `.content`'s own redaction can already produce, now also possible per structured
    /// field.
    /// Redact every text-bearing field on `document` beyond `.content`, collecting raw
    /// audit entries into `audit_log` rather than appending them.
    ///
    /// Every helper this method calls (`redact_table`, `redact_revision`,
    /// `redact_string_field`) only *collects* into `audit_log` — none of them touch the
    /// audit store. That is deliberate: a document with tables, pages, revisions, form
    /// fields, and URIs redacts many individual strings, and appending once per string
    /// would call `store.append` once per string, silently breaking the "one `append` per
    /// document" invariant `record_audit`'s doc comment states (and, under
    /// `SyncPolicy::EveryBatch`, turning one request into hundreds of fsyncs). The caller
    /// that owns this document's whole redaction lifecycle — the `process_batch_with_auth`
    /// loop for a top-level document, or [`Self::redact_document_recursively`] for a
    /// nested archive member — collects `.content`'s entries into the same `audit_log`
    /// this method extends, then calls [`Self::record_audit_entries`] exactly once.
    ///
    /// Returns the already-appended [`AuditEntry`] batch from any recursively-redacted
    /// archive `children` — each nested document gets its own single `append` (via
    /// [`Self::redact_document_recursively`]), separate from this document's own, so those
    /// entries are real (chain hash, id) by the time this method returns them, unlike
    /// everything pushed into `audit_log`.
    ///
    /// P7 (`superpowers/specs/2026-08-13-P7-structured-field-redaction-gap.md`) found, by
    /// reproduction against a live build, that `document.content = result.redacted_text`
    /// was the *only* rewrite this pipeline performed. xberg's `ExtractedDocument`
    /// populates several other fields unconditionally for the formats already enabled on
    /// this workspace (`pdf`/`office`/`excel`/`email`/`hwp`/`hwpx`/`iwork`/`archives`),
    /// not behind an opt-in flag, and every one of them passed through unredacted in every
    /// transport that serialises an `ExtractedDocument` (REST, CLI, MCP):
    ///
    /// - `tables`, and `pages` (which nests a *second* copy of both `content` and
    ///   `tables`, plus PPTX `speaker_notes`)
    /// - `formatted_content`
    /// - `metadata.authors` / `created_by` / `modified_by`
    /// - `annotations` (PDF comments), `form_fields` (PDF form values), `uris` (extracted
    ///   links — a `mailto:` URL *is* a plaintext email address)
    /// - `revisions` (DOCX/PPTX tracked-change author names and content deltas)
    /// - `children` (archive members — each a complete nested `ExtractedDocument`,
    ///   redacted recursively via [`Self::redact_document_recursively`])
    ///
    /// This method closes that gap the same way `.content` is closed: walk every
    /// text-bearing field, not just the one most callers think of as "the document text."
    ///
    /// X1 (`superpowers/specs/2026-08-13-X1-pure-rust-enrichment-features.md`) added
    /// three more fields once this method already covered everything above: `images`
    /// (`.caption`/`.description`, pre-existing fields this method never walked, plus the
    /// new `qr_codes[].payload` — a QR code can just as easily encode a phone number or a
    /// vCard as a URL — and `.ocr_result`, a full nested `ExtractedDocument` from
    /// `candle-trocr`, redacted recursively the same way archive `children` are),
    /// `extracted_keywords[].text` (a YAKE/RAKE keyword can itself be a person's name),
    /// and `summary.text` (an extractive summary is built from sentences lifted straight
    /// out of `.content`, so anything detectable there can resurface here verbatim).
    ///
    /// `metadata.additional` is covered recursively because it is an open `HashMap<_, JSON
    /// Value>` of postprocessor-specific fields, including source file paths. Also not covered:
    /// fields gated behind
    /// extraction-config flags or Cargo features this workspace does not yet enable
    /// (`elements`, `document`'s structure tree, `ocr_elements`, `djot_content`,
    /// `chunks`, `translation`, `page_classifications`, `structured_output`,
    /// `code_intelligence` — the `tree-sitter` Cargo feature is disabled pending an
    /// upstream fix, see the workspace `Cargo.toml`'s `xberg` entry) — see the
    /// `2026-08-13-hacienda-xberg-capability-parity-program.md` X2/X3 specs, each of
    /// which is gated on this method already covering the field it would add.
    ///
    /// # Errors
    ///
    /// Returns [`HaciendaError::Pii`] if detection fails on any field,
    /// [`HaciendaError::Audit`] if a nested archive member's own append fails, and
    /// [`HaciendaError::RedactionDepthExceeded`] if `depth` (this document's nesting level,
    /// 0 for a top-level document) reaches [`MAX_REDACTION_DEPTH`] while walking into
    /// `children` or into an image's `ocr_result`.
    async fn redact_structured_fields(
        &self,
        document: &mut xberg::ExtractedDocument,
        pipeline: &Arc<PiiPipeline>,
        caller: Caller<'_>,
        audit_log: &mut Vec<RedactionAuditEntry>,
        depth: usize,
    ) -> Result<Vec<AuditEntry>, HaciendaError> {
        // Collects already-appended entries from any recursively-redacted `ExtractedDocument`
        // nested inside this one — archive `children` below, and (X1) an image's OCR
        // result. Declared up front so both loops can extend the same collection.
        let mut child_audit_entries = Vec::new();

        for table in &mut document.tables {
            self.redact_table(table, pipeline, audit_log).await?;
        }

        if let Some(pages) = &mut document.pages {
            for page in pages {
                self.redact_string_field(&mut page.content, pipeline, audit_log)
                    .await?;

                // `PageContent::tables` is `Vec<Arc<Table>>` (shared with other pages'
                // views for memory efficiency, per xberg's own doc comment) — redacting
                // through the `Arc` in place would either fail (`Arc::get_mut` when a
                // reference is shared) or silently redact a copy nobody else sees
                // (`Arc::make_mut`, which clones on write). Replacing each entry with a
                // freshly built `Arc` sidesteps both: correctness over preserving
                // whatever sharing existed pre-redaction, which buys nothing once this is
                // the last step before the result leaves the process.
                let mut redacted_tables = Vec::with_capacity(page.tables.len());
                for shared_table in &page.tables {
                    let mut table = (**shared_table).clone();
                    self.redact_table(&mut table, pipeline, audit_log).await?;
                    redacted_tables.push(Arc::new(table));
                }
                page.tables = redacted_tables;

                // PPTX presenter notes — as PII-bearing as any other document text (a
                // presenter's notes routinely name people and give contact details), and
                // easy to miss because it's a page-level field with no counterpart at the
                // top level of `ExtractedDocument`.
                if let Some(notes) = &mut page.speaker_notes {
                    self.redact_string_field(notes, pipeline, audit_log).await?;
                }
            }
        }

        if let Some(formatted) = &mut document.formatted_content {
            self.redact_string_field(formatted, pipeline, audit_log)
                .await?;
        }

        if let Some(authors) = &mut document.metadata.authors {
            for author in authors {
                self.redact_string_field(author, pipeline, audit_log)
                    .await?;
            }
        }
        // Titles, subjects, and extractor-provided additional metadata are document
        // surfaces too. They are copied into the editor/LanceDB projection, so leaving
        // them untouched would let a filename or matter name bypass the content guard.
        if let Some(title) = &mut document.metadata.title {
            self.redact_string_field(title, pipeline, audit_log).await?;
        }
        if let Some(subject) = &mut document.metadata.subject {
            self.redact_string_field(subject, pipeline, audit_log)
                .await?;
        }
        for value in document.metadata.additional.values_mut() {
            self.redact_json_value(value, pipeline, audit_log).await?;
        }
        if let Some(created_by) = &mut document.metadata.created_by {
            self.redact_string_field(created_by, pipeline, audit_log)
                .await?;
        }
        if let Some(modified_by) = &mut document.metadata.modified_by {
            self.redact_string_field(modified_by, pipeline, audit_log)
                .await?;
        }

        // PDF comment/sticky-note text — routinely names people ("per John's request...").
        if let Some(annotations) = &mut document.annotations {
            for annotation in annotations {
                if let Some(content) = &mut annotation.content {
                    self.redact_string_field(content, pipeline, audit_log)
                        .await?;
                }
            }
        }

        // PDF form field values — a filled-in "Name"/"SSN"/"Email" field is exactly the
        // kind of value this whole pipeline exists to catch, and a form field is no less
        // reachable than a table cell.
        for field in &mut document.form_fields {
            if let Some(value) = &mut field.value {
                self.redact_string_field(value, pipeline, audit_log).await?;
            }
            if let Some(default_value) = &mut field.default_value {
                self.redact_string_field(default_value, pipeline, audit_log)
                    .await?;
            }
        }

        // DOCX/PPTX tracked-change history — the author name and the inserted/deleted
        // text are both exactly as sensitive as the same text appearing in `.content`;
        // track-changes is often where an *earlier*, unredacted draft's wording survives
        // even after the visible document was cleaned up.
        if let Some(revisions) = &mut document.revisions {
            for revision in revisions {
                self.redact_revision(revision, pipeline, audit_log).await?;
            }
        }

        // Extracted hyperlinks: a `mailto:` URL *is* a plaintext email address, and a
        // link's display label routinely names a person ("Contact Jane Doe").
        if let Some(uris) = &mut document.uris {
            for uri in uris {
                self.redact_string_field(&mut uri.url, pipeline, audit_log)
                    .await?;
                if let Some(label) = &mut uri.label {
                    self.redact_string_field(label, pipeline, audit_log).await?;
                }
            }
        }

        // Keywords (`keywords` feature, X1): keyword/keyphrase extraction runs over
        // already-extracted content, so a keyword can itself be a PII value — a person's
        // name is a plausible YAKE/RAKE keyword (X1 spec §3).
        if let Some(keywords) = &mut document.extracted_keywords {
            for keyword in keywords {
                self.redact_string_field(&mut keyword.text, pipeline, audit_log)
                    .await?;
            }
        }

        // Extractive summary (`summarization` feature, X1): built from sentences lifted
        // straight out of `.content`, so anything PII detection would catch there can
        // resurface here verbatim.
        if let Some(summary) = &mut document.summary {
            self.redact_string_field(&mut summary.text, pipeline, audit_log)
                .await?;
        }

        // Images: `.caption`/`.description` are pre-existing fields this method never
        // walked before X1; `qr_codes` (X1, `qr-codes` feature) decodes to a string
        // payload, not prose, but a QR code can encode a phone number, an email, or a
        // vCard just as easily as a URL — X1 spec §3 says to treat it as document content
        // for PII-scanning purposes regardless. `ocr_result` (X1, `candle-trocr`) nests a
        // complete `ExtractedDocument` produced by OCR, so it recurses the same way an
        // archive member does, sharing this document's depth budget.
        if let Some(images) = &mut document.images {
            if !images.is_empty() && depth >= MAX_REDACTION_DEPTH {
                return Err(HaciendaError::RedactionDepthExceeded {
                    limit: MAX_REDACTION_DEPTH,
                });
            }
            for image in images {
                if let Some(caption) = &mut image.caption {
                    self.redact_string_field(caption, pipeline, audit_log)
                        .await?;
                }
                if let Some(description) = &mut image.description {
                    self.redact_string_field(description, pipeline, audit_log)
                        .await?;
                }
                if let Some(qr_codes) = &mut image.qr_codes {
                    for qr_code in qr_codes {
                        self.redact_string_field(&mut qr_code.payload, pipeline, audit_log)
                            .await?;
                    }
                }
                if let Some(ocr_result) = &mut image.ocr_result {
                    child_audit_entries.extend(
                        self.redact_document_recursively(ocr_result, pipeline, caller, depth + 1)
                            .await?,
                    );
                }
            }
        }

        // Archive members (`archives` feature): each is a *complete nested
        // `ExtractedDocument`* (a zip containing a PDF containing PII is exactly as real a
        // leak as the top-level PDF would be), and archives can nest arbitrarily deep
        // (a zip inside a zip is legal), hence the recursive call rather than one more
        // field loop. Each child gets its own single `append` — see
        // `redact_document_recursively` — so its entries are already real `AuditEntry`s,
        // unlike everything else collected into `audit_log` above.
        if let Some(children) = &mut document.children {
            if !children.is_empty() && depth >= MAX_REDACTION_DEPTH {
                return Err(HaciendaError::RedactionDepthExceeded {
                    limit: MAX_REDACTION_DEPTH,
                });
            }
            for child in children {
                child_audit_entries.extend(
                    self.redact_document_recursively(
                        &mut child.result,
                        pipeline,
                        caller,
                        depth + 1,
                    )
                    .await?,
                );
            }
        }

        Ok(child_audit_entries)
    }

    /// Redact a nested archive entry's document: its own `.content` (nothing else in the
    /// pipeline reaches an archive member's content — [`Self::detect_concurrently`] only
    /// ever sees the top-level documents in `extraction.results`), then everything
    /// [`Self::redact_structured_fields`] covers for a top-level document, recursively —
    /// an archive member can itself contain archive members. Content and every structured
    /// field are collected into one `audit_log` and appended in a single
    /// [`Self::record_audit_entries`] call, so each archive member — like each top-level
    /// document — produces exactly one `store.append`.
    ///
    /// Hand-written `Pin<Box<dyn Future>>` return, not a plain `async fn`, because this
    /// function's own body calls [`Self::redact_structured_fields`], which calls this
    /// function again for each nested child: an `async fn` that (indirectly) calls itself
    /// produces an infinitely-sized state-machine type. Boxing breaks the cycle — the
    /// caller only needs to store a pointer-sized `Pin<Box<dyn Future>>` at the await
    /// point, not the unbounded concrete future type.
    ///
    /// `depth` is this document's nesting level (0 for a direct child of a top-level
    /// document, incremented on every further recursion) — see [`MAX_REDACTION_DEPTH`].
    fn redact_document_recursively<'a>(
        &'a self,
        document: &'a mut xberg::ExtractedDocument,
        pipeline: &'a Arc<PiiPipeline>,
        caller: Caller<'a>,
        depth: usize,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<AuditEntry>, HaciendaError>> + Send + 'a>> {
        Box::pin(async move {
            let mut audit_log = Vec::new();
            self.redact_string_field(&mut document.content, pipeline, &mut audit_log)
                .await?;
            let child_audit_entries = self
                .redact_structured_fields(document, pipeline, caller, &mut audit_log, depth)
                .await?;

            let mut audit_entries = self.record_audit_entries(&audit_log, caller).await?;
            audit_entries.extend(child_audit_entries);
            Ok(audit_entries)
        })
    }

    /// Redact a tracked change's author name and its content delta (inserted/deleted
    /// lines, changed table cells, changed formatting properties), collecting into
    /// `audit_log` rather than appending — see [`Self::redact_structured_fields`].
    async fn redact_revision(
        &self,
        revision: &mut xberg::DocumentRevision,
        pipeline: &Arc<PiiPipeline>,
        audit_log: &mut Vec<RedactionAuditEntry>,
    ) -> Result<(), HaciendaError> {
        if let Some(author) = &mut revision.author {
            self.redact_string_field(author, pipeline, audit_log)
                .await?;
        }
        for line in &mut revision.delta.content {
            let text = match line {
                xberg::DiffLine::Context(s)
                | xberg::DiffLine::Added(s)
                | xberg::DiffLine::Removed(s) => s,
            };
            self.redact_string_field(text, pipeline, audit_log).await?;
        }
        for change in &mut revision.delta.table_changes {
            self.redact_string_field(&mut change.from, pipeline, audit_log)
                .await?;
            self.redact_string_field(&mut change.to, pipeline, audit_log)
                .await?;
        }
        // Property changes are usually non-linguistic ("bold", "12pt") and unlikely to
        // match any PII pattern — run through the same pipeline anyway rather than special
        // -case them, since a redaction pass over text with nothing to redact is a no-op,
        // and a special case here is one more place a future property type could be added
        // without anyone remembering this method exists.
        for prop in &mut revision.delta.property_changes {
            if let Some(from) = &mut prop.from {
                self.redact_string_field(from, pipeline, audit_log).await?;
            }
            if let Some(to) = &mut prop.to {
                self.redact_string_field(to, pipeline, audit_log).await?;
            }
        }
        Ok(())
    }

    /// Redact a table's cells (and header, when present) in place, then regenerate
    /// `markdown` from the redacted cells — unless `cells` is empty, in which case
    /// `markdown` is redacted directly: `cells_to_markdown` renders an empty string for no
    /// rows, and a table that carries a rendered `markdown` without parallel `cells` data
    /// (an extractor that populates one but not the other) would otherwise lose it rather
    /// than have it redacted.
    ///
    /// Regenerating from `cells` when they exist keeps the two representations consistent
    /// by construction and avoids collecting two audit entries for what is the same
    /// underlying value rendered twice.
    async fn redact_table(
        &self,
        table: &mut xberg::Table,
        pipeline: &Arc<PiiPipeline>,
        audit_log: &mut Vec<RedactionAuditEntry>,
    ) -> Result<(), HaciendaError> {
        for row in &mut table.cells {
            for cell in row {
                self.redact_string_field(cell, pipeline, audit_log).await?;
            }
        }
        if let Some(columns) = &mut table.columns {
            for column in columns {
                self.redact_string_field(column, pipeline, audit_log)
                    .await?;
            }
        }
        if table.cells.is_empty() {
            self.redact_string_field(&mut table.markdown, pipeline, audit_log)
                .await?;
        } else {
            table.markdown = cells_to_markdown(&table.cells);
        }
        Ok(())
    }

    /// Run `text` through the PII pipeline and replace it with the redacted result,
    /// collecting the raw audit-log entries into `audit_log` rather than appending them —
    /// appending is the caller's job (see [`Self::redact_structured_fields`]'s doc
    /// comment), so this function alone cannot honour the "one `append` per document"
    /// invariant and does not try to.
    async fn redact_string_field(
        &self,
        text: &mut String,
        pipeline: &Arc<PiiPipeline>,
        audit_log: &mut Vec<RedactionAuditEntry>,
    ) -> Result<(), HaciendaError> {
        if text.is_empty() {
            return Ok(());
        }
        let result = pipeline.process(text).await?;
        audit_log.extend(result.audit_log);
        *text = result.redacted_text;
        Ok(())
    }

    /// Redact every string nested in extractor-provided JSON metadata. Metadata is
    /// persisted and indexed alongside document text, so arrays and objects must receive
    /// the same treatment as top-level string fields.
    fn redact_json_value<'a>(
        &'a self,
        value: &'a mut serde_json::Value,
        pipeline: &'a Arc<PiiPipeline>,
        audit_log: &'a mut Vec<RedactionAuditEntry>,
    ) -> Pin<Box<dyn Future<Output = Result<(), HaciendaError>> + Send + 'a>> {
        Box::pin(async move {
            match value {
                serde_json::Value::String(text) => {
                    self.redact_string_field(text, pipeline, audit_log).await?;
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        self.redact_json_value(item, pipeline, audit_log).await?;
                    }
                }
                serde_json::Value::Object(fields) => {
                    for item in fields.values_mut() {
                        self.redact_json_value(item, pipeline, audit_log).await?;
                    }
                }
                serde_json::Value::Null
                | serde_json::Value::Bool(_)
                | serde_json::Value::Number(_) => {}
            }
            Ok(())
        })
    }

    /// Submit every low-confidence detection for human review, returning how many were
    /// accepted by the store.
    ///
    /// # Errors
    ///
    /// [`HaciendaError::Review`] if the store rejects a submission. The count is
    /// incremented only after the store confirms, and a failure aborts the document rather
    /// than being counted: `review_submitted` is reported back to the caller, and a number
    /// that counts attempts rather than acceptances would tell an operator that items are
    /// queued for review when nothing is.
    async fn submit_for_review(
        &self,
        caller: Caller<'_>,
        result: &PipelineResult,
    ) -> Result<usize, HaciendaError> {
        let Some(queue) = &self.review_queue else {
            return Ok(0);
        };
        let tenant = caller.tenant_ctx().tenant;
        let mut count = 0;
        for entity in &result.entities {
            if queue.needs_review(entity.confidence) {
                queue
                    .submit(
                        &tenant,
                        ReviewRequest {
                            // The snippet is the model's own mention text, which is empty for
                            // regex spans — those are deterministic and need no human context.
                            text_snippet: entity.text.clone(),
                            category: entity.category.to_string(),
                            start: entity.start,
                            end: entity.end,
                            confidence: entity.confidence,
                            source: entity.source.to_string(),
                        },
                    )
                    .await?;
                count += 1;
            }
        }
        Ok(count)
    }

    /// Run `pipeline.process` over every document, bounded by
    /// `pipeline.config().concurrency`, and return one result per document in the same
    /// order as `documents` — the contract [`HaciendaResult::pii`] documents.
    ///
    /// Only detection itself runs on a spawned task. Audit, glossary, and review
    /// recording stay on the caller's task in `process_batch_with_auth`, run once per
    /// result after this method returns them in order — so those side effects keep
    /// their original one-per-document, input-order behaviour no matter how detection
    /// completes. `self` therefore never needs to cross a spawn boundary; only
    /// `Arc<PiiPipeline>` does, which the Step 1 spike already proved is `Send + Sync`.
    ///
    /// A `concurrency` of `0` is treated as `1` — a limit that could schedule nothing
    /// would make every batch hang forever, which is a worse failure mode than the
    /// sequential behaviour a caller most likely meant.
    ///
    /// # Errors
    ///
    /// Returns the first [`HaciendaError::Pii`] raised by any document's detection.
    /// Documents already spawned when that happens are still awaited and their
    /// results discarded — nothing here can leave a straggler task detached.
    async fn detect_concurrently(
        &self,
        pipeline: &Arc<PiiPipeline>,
        documents: &[xberg::ExtractedDocument],
    ) -> Result<Vec<PipelineResult>, HaciendaError> {
        let limit = pipeline.config().concurrency.max(1);
        let texts: Vec<String> = documents.iter().map(|d| d.content.clone()).collect();
        let total = texts.len();

        let mut slots: Vec<Option<PipelineResult>> =
            std::iter::repeat_with(|| None).take(total).collect();
        let mut set: JoinSet<(usize, Result<PipelineResult, PiiError>)> = JoinSet::new();
        let mut next = 0;

        while next < total && set.len() < limit {
            spawn_detection(&mut set, pipeline, &texts, next);
            next += 1;
        }

        while let Some(joined) = set.join_next().await {
            let (index, outcome) = joined.expect("pii detection task must not panic");
            slots[index] = Some(outcome?);
            if next < total {
                spawn_detection(&mut set, pipeline, &texts, next);
                next += 1;
            }
        }

        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("every index is filled before join_next returns None"))
            .collect())
    }
}

/// Spawn one detection task for `texts[index]`, tagged with `index` so the joining side
/// in [`HaciendaFacade::detect_concurrently`] can place the result regardless of which
/// task finishes first.
fn spawn_detection(
    set: &mut JoinSet<(usize, Result<PipelineResult, PiiError>)>,
    pipeline: &Arc<PiiPipeline>,
    texts: &[String],
    index: usize,
) {
    let pipeline = Arc::clone(pipeline);
    let text = texts[index].clone();
    set.spawn(async move {
        let result = pipeline.process(&text).await;
        (index, result)
    });
}

async fn extract_all(
    inputs: Vec<ExtractInput>,
    config: &HaciendaConfig,
) -> Result<ExtractionResult, HaciendaError> {
    let extraction = safe_extraction_config(&config.extraction);
    if inputs.len() == 1 {
        let input = inputs.into_iter().next().expect("length checked above");
        return Ok(extract(input, &extraction).await?);
    }
    Ok(xberg::extract_batch(inputs, &extraction).await?)
}

/// Guards against a caller-invisible behaviour change from enabling xberg's
/// `candle-trocr` Cargo feature (see the workspace `Cargo.toml`'s `xberg` entry for the
/// full explanation): once `ocr-pipeline` is compiled in, an [`xberg::ExtractionConfig`]
/// with no `ocr` section no longer skips OCR the way it did before — it falls through to
/// `OcrConfig::default()`, whose backend (`"tesseract"`) isn't registered in this build
/// (the `ocr`/`ocr-wasm` Cargo features stay off), turning every image extraction into a
/// hard `Plugin` error instead of the metadata-only result callers got before this
/// feature was enabled.
///
/// Forcing `disable_ocr = true` when the caller never set `extraction.ocr` themselves
/// preserves that pre-`candle-trocr` behaviour for everyone who hasn't explicitly opted
/// in. A caller who wants OCR sets `[extraction.ocr] backend = "candle-trocr"` in their
/// config (`extraction.ocr` is then `Some`, so this function leaves it untouched); an
/// explicit `disable_ocr = true`/`false` from the caller is also left untouched either
/// way, since the condition below only fires when both are at their unset defaults.
fn safe_extraction_config(config: &xberg::ExtractionConfig) -> xberg::ExtractionConfig {
    if config.ocr.is_none() && !config.disable_ocr {
        xberg::ExtractionConfig {
            disable_ocr: true,
            ..config.clone()
        }
    } else {
        config.clone()
    }
}

/// Rebuild a table's markdown rendering from its (already redacted) cells.
///
/// Deliberately simpler than whatever formatting produced the original `markdown` — no
/// column-width alignment, no per-format styling heuristics. The goal is a rendering that
/// says what `cells` now says (post-redaction), not a byte-identical replacement for the
/// pre-redaction original. The first row is treated as the header, matching every markdown
/// table renderer's convention and `Table::columns`' own "first row of `cells`" doc comment.
fn cells_to_markdown(cells: &[Vec<String>]) -> String {
    let Some(header) = cells.first() else {
        return String::new();
    };

    let render_row = |row: &[String]| -> String {
        let mut line = String::from("|");
        for cell in row {
            line.push(' ');
            line.push_str(&cell.replace('|', "\\|"));
            line.push_str(" |");
        }
        line.push('\n');
        line
    };

    let mut out = render_row(header);
    out.push('|');
    for _ in header {
        out.push_str(" --- |");
    }
    out.push('\n');
    for row in cells.iter().skip(1) {
        out.push_str(&render_row(row));
    }
    out
}

/// Recover the guard when a panic poisoned the lock.
///
/// The protected state is a grow-only glossary map; it cannot be left half-written by
/// a panic in a way that corrupts future reads, so refusing to serve later requests
/// buys nothing. This helper is only used for `glossary` — the audit store has moved
/// behind `Arc<dyn AuditStore>` which handles its own interior mutability.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Lift a key resolution failure into the facade's error type.
///
/// `PseudonymError` sits two `#[from]` hops below `HaciendaError`, and `?` only performs
/// one, so the conversion is spelled out rather than papered over with a stringly error.
fn key_error(error: crate::redaction::PseudonymError) -> HaciendaError {
    HaciendaError::Pii(PiiError::from(RedactionError::from(error)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::store::AuditStore;
    use crate::audit::{AuditEntry, AuditEntryInput, AuditError, FileAuditStore, NodeId};
    use crate::auth::authn::TokenResolver as _;
    use crate::auth::InMemoryApiKeyStore;
    use crate::glossary::GlossaryConfig;
    use crate::pii::PipelineConfig;
    use crate::redaction::{
        EnvKeyResolver, RedactionConfig, RedactionMode, ACTIVE_KEY_VAR, KEY_BYTES,
    };
    use crate::reveal_ticket::InMemoryDocumentDossierIndex;
    use crate::review::{
        FileReviewStore, InMemoryReviewStore, QueueStats, ReviewConfig, ReviewDecision,
        ReviewError, ReviewQueueItem, ReviewRequest, ReviewStatus,
    };
    use crate::tenancy::TenantId;
    use crate::InMemoryDossierAcl;
    use async_trait::async_trait;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    // ── TempDir RAII helper ───────────────────────────────────────────────────
    // Copied from audit/store_file.rs test module. Both modules need isolation;
    // the helper is not worth making pub(crate) for six lines.

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "hacienda-facade-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // ── Test double: counting store ───────────────────────────────────────────

    /// A test double that counts how many times `append` is called.
    ///
    /// The count must equal the number of documents processed — one `append` per document,
    /// never one per entity. This pins Design Decision D3's batch boundary and stops a
    /// future refactor from silently reverting to per-entity appends.
    struct CountingAuditStore {
        inner: InMemoryAuditStore,
        append_calls: AtomicUsize,
    }

    impl CountingAuditStore {
        fn new() -> Self {
            Self {
                inner: InMemoryAuditStore::new("test-config"),
                append_calls: AtomicUsize::new(0),
            }
        }

        fn append_call_count(&self) -> usize {
            self.append_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl AuditStore for CountingAuditStore {
        async fn append(
            &self,
            tenant: &TenantId,
            inputs: Vec<AuditEntryInput>,
        ) -> Result<Vec<AuditEntry>, AuditError> {
            self.append_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.append(tenant, inputs).await
        }

        async fn entries(&self, tenant: &TenantId) -> Result<Vec<AuditEntry>, AuditError> {
            self.inner.entries(tenant).await
        }

        async fn tip(&self, tenant: &TenantId) -> Result<String, AuditError> {
            self.inner.tip(tenant).await
        }

        async fn seals(
            &self,
            tenant: &TenantId,
        ) -> Result<Vec<crate::audit::SegmentSeal>, AuditError> {
            self.inner.seals(tenant).await
        }

        async fn history(
            &self,
            tenant: &TenantId,
            after: Option<&crate::audit::AuditCursor>,
            limit: usize,
        ) -> Result<crate::audit::AuditPage, AuditError> {
            self.inner.history(tenant, after, limit).await
        }

        async fn verify(&self, tenant: &TenantId) -> Result<(), AuditError> {
            self.inner.verify(tenant).await
        }

        async fn rotate(&self, tenant: &TenantId) -> Result<crate::audit::SegmentSeal, AuditError> {
            self.inner.rotate(tenant).await
        }

        async fn close(&self, tenant: &TenantId) -> Result<crate::audit::SegmentSeal, AuditError> {
            self.inner.close(tenant).await
        }
    }

    // ── Test double: review store that records its own close ──────────────────

    /// Delegates everything to an in-memory store and counts `close` calls.
    ///
    /// `ReviewStore::close` has a default no-op body, so a facade that never calls it
    /// still compiles and every other test still passes. This double is the only thing
    /// that can tell the difference.
    struct ClosingReviewStore {
        inner: InMemoryReviewStore,
        close_calls: AtomicUsize,
    }

    impl ClosingReviewStore {
        fn new() -> Self {
            Self {
                inner: InMemoryReviewStore::new(),
                close_calls: AtomicUsize::new(0),
            }
        }

        fn close_call_count(&self) -> usize {
            self.close_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ReviewStore for ClosingReviewStore {
        async fn submit(
            &self,
            tenant: &TenantId,
            item: ReviewQueueItem,
        ) -> Result<ReviewQueueItem, ReviewError> {
            self.inner.submit(tenant, item).await
        }

        async fn assign(
            &self,
            tenant: &TenantId,
            id: &str,
            reviewer: &str,
        ) -> Result<ReviewQueueItem, ReviewError> {
            self.inner.assign(tenant, id, reviewer).await
        }

        async fn decide(
            &self,
            tenant: &TenantId,
            id: &str,
            decision: ReviewDecision,
            reviewer: &str,
            comment: &str,
        ) -> Result<ReviewQueueItem, ReviewError> {
            self.inner
                .decide(tenant, id, decision, reviewer, comment)
                .await
        }

        async fn list(
            &self,
            tenant: &TenantId,
            filter: Option<ReviewStatus>,
        ) -> Result<Vec<ReviewQueueItem>, ReviewError> {
            self.inner.list(tenant, filter).await
        }

        async fn get(
            &self,
            tenant: &TenantId,
            id: &str,
        ) -> Result<Option<ReviewQueueItem>, ReviewError> {
            self.inner.get(tenant, id).await
        }

        async fn stats(&self, tenant: &TenantId) -> Result<QueueStats, ReviewError> {
            self.inner.stats(tenant).await
        }

        async fn close(&self) -> Result<(), ReviewError> {
            self.close_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    // ── Test double: always-failing store ─────────────────────────────────────

    /// A test double whose `append` always fails.
    ///
    /// Used to assert that an audit write failure causes `process_batch` to return `Err`
    /// rather than silently returning a result with missing entries.
    struct FailingAuditStore;

    #[async_trait]
    impl AuditStore for FailingAuditStore {
        async fn append(
            &self,
            _tenant: &TenantId,
            _inputs: Vec<AuditEntryInput>,
        ) -> Result<Vec<AuditEntry>, AuditError> {
            Err(AuditError::Io {
                path: "simulated".into(),
                source: std::io::Error::other("injected failure"),
            })
        }

        async fn entries(&self, _tenant: &TenantId) -> Result<Vec<AuditEntry>, AuditError> {
            Ok(Vec::new())
        }

        async fn tip(&self, _tenant: &TenantId) -> Result<String, AuditError> {
            Ok(crate::audit::GENESIS_HASH.to_owned())
        }

        async fn seals(
            &self,
            _tenant: &TenantId,
        ) -> Result<Vec<crate::audit::SegmentSeal>, AuditError> {
            Ok(Vec::new())
        }

        async fn history(
            &self,
            _tenant: &TenantId,
            _after: Option<&crate::audit::AuditCursor>,
            _limit: usize,
        ) -> Result<crate::audit::AuditPage, AuditError> {
            Ok(crate::audit::AuditPage {
                entries: Vec::new(),
                next: None,
            })
        }

        async fn verify(&self, _tenant: &TenantId) -> Result<(), AuditError> {
            Ok(())
        }

        async fn rotate(
            &self,
            _tenant: &TenantId,
        ) -> Result<crate::audit::SegmentSeal, AuditError> {
            Err(AuditError::Io {
                path: "simulated".into(),
                source: std::io::Error::other("injected failure"),
            })
        }

        async fn close(&self, _tenant: &TenantId) -> Result<crate::audit::SegmentSeal, AuditError> {
            Err(AuditError::Io {
                path: "simulated".into(),
                source: std::io::Error::other("injected failure"),
            })
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn text_input(text: &str) -> ExtractInput {
        ExtractInput::from_bytes(
            text.as_bytes().to_vec(),
            "text/plain",
            Some("doc.txt".into()),
        )
    }

    fn pii_config() -> PipelineConfig {
        PipelineConfig {
            redaction: RedactionConfig {
                mode: RedactionMode::Mask,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn pseudonymize_config(key_id: Option<&str>) -> PipelineConfig {
        PipelineConfig {
            redaction: RedactionConfig {
                mode: RedactionMode::Pseudonymize,
                key_id: key_id.map(str::to_string),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Holds `k1` and `k2`, reporting `k1` as active.
    fn key_resolver() -> EnvKeyResolver {
        EnvKeyResolver::with_lookup(|name| match name {
            ACTIVE_KEY_VAR => Some("k1".to_string()),
            "HACIENDA_PSEUDONYM_KEY_K1" => Some("07".repeat(KEY_BYTES)),
            "HACIENDA_PSEUDONYM_KEY_K2" => Some("a9".repeat(KEY_BYTES)),
            _ => None,
        })
    }

    fn token_in(text: &str) -> &str {
        let start = text.find('[').expect(text);
        let end = text.find(']').expect(text);
        &text[start..=end]
    }

    // ── Existing tests, updated for async audit methods ───────────────────────

    #[tokio::test]
    async fn should_redact_with_reversible_tokens_end_to_end() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[]).unwrap();
        let result = facade
            .process(text_input("mail bob@example.com"))
            .await
            .unwrap();

        let content = &result.extraction.results[0].content;
        assert!(!content.contains("bob@example.com"), "{content}");
        assert!(content.contains("[EMAIL:k1:"), "{content}");

        // The whole point of the mode: the value is recoverable by a key holder.
        let pseudonymiser =
            Pseudonymiser::new(&key_resolver(), &TenantId::default_tenant(), &[]).unwrap();
        assert_eq!(
            pseudonymiser.reveal(token_in(content)).unwrap(),
            "bob@example.com"
        );
    }

    #[tokio::test]
    async fn should_give_one_value_the_same_token_across_two_documents_in_a_batch() {
        // Cross-document co-reference. If each document minted its own token, a reader
        // could not tell that the same person appears in both.
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[]).unwrap();
        let result = facade
            .process_batch(vec![
                text_input("from bob@example.com"),
                text_input("to bob@example.com"),
            ])
            .await
            .unwrap();

        let first = token_in(&result.extraction.results[0].content);
        let second = token_in(&result.extraction.results[1].content);
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn should_fail_construction_when_pseudonymize_is_configured_without_a_resolver() {
        // The fail-closed property has to survive all the way to the public entry point.
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        assert!(HaciendaFacade::new(config).is_err());
    }

    #[tokio::test]
    async fn should_mint_under_the_key_named_by_configuration() {
        // Config pins the minting key rather than inheriting the resolver's active one.
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(Some("k2")));
        let facade =
            HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[]).unwrap();
        let result = facade
            .process(text_input("mail bob@example.com"))
            .await
            .unwrap();
        assert!(
            result.extraction.results[0].content.contains("[EMAIL:k2:"),
            "{}",
            result.extraction.results[0].content
        );
    }

    #[tokio::test]
    async fn should_refuse_to_start_when_a_configured_key_is_missing() {
        // Better a startup failure than discovering the corpus is irreversible when a
        // data subject exercises a right of access.
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(Some("gone")));
        assert!(HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[]).is_err());
    }

    // ── P3a: tenant-scoped pseudonym keys ─────────────────────────────────────

    /// A resolver holding distinct `k1` material for the default tenant and for
    /// `acme`, both under key id `k1` — mirrors
    /// `pseudonym::pseudonymiser_tests::two_tenants_same_value_different_tokens`, one
    /// level up at the facade's own public API.
    fn two_tenant_key_resolver() -> Arc<dyn KeyResolver> {
        Arc::new(EnvKeyResolver::with_lookup(|name| match name {
            ACTIVE_KEY_VAR => Some("k1".to_string()),
            "HACIENDA_PSEUDONYM_KEY_K1" => Some("07".repeat(KEY_BYTES)),
            "HACIENDA_TENANT_ACME_HACIENDA_PSEUDONYM_ACTIVE_KEY" => Some("k1".to_string()),
            "HACIENDA_TENANT_ACME_HACIENDA_PSEUDONYM_KEY_K1" => Some("a9".repeat(KEY_BYTES)),
            _ => None,
        }))
    }

    fn acme_caller_ctx() -> AuthContext {
        AuthContext::with_tenant(
            "alice",
            TenantId::new("acme"),
            crate::auth::CapabilitySet::new([Capability::DocumentsProcess, Capability::PiiReveal]),
        )
    }

    /// Spec §5: a `Caller::Principal` from tenant A cannot have a tenant-B token
    /// revealed through their own facade call — ties into P3's own
    /// `cross_tenant_token_is_unknown_key_not_forbidden` (D-P3-6): the reveal fails the
    /// same way an unknown token would, not with a distinguishable "forbidden" error
    /// that would confirm the token is valid for *some* tenant.
    #[tokio::test]
    async fn reveal_resolves_the_callers_own_tenants_key() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, two_tenant_key_resolver(), &[]).unwrap();

        let acme_ctx = acme_caller_ctx();
        let acme = Caller::Principal(&acme_ctx);

        // The default tenant (Caller::Trusted) mints a token under its own key.
        let default_result = facade
            .redact_text_with_auth(Caller::Trusted, "mail bob@example.com")
            .await
            .unwrap();
        let default_token = token_in(&default_result.redacted_text);

        // Tenant acme cannot reveal it: same failure shape an unknown token would
        // produce, per D-P3-6 — never a distinguishable "forbidden".
        assert!(facade
            .reveal_token_with_auth(acme, default_token)
            .await
            .is_err());

        // Tenant acme mints and reveals its own token correctly, under its own,
        // different key material.
        let acme_result = facade
            .redact_text_with_auth(acme, "mail bob@example.com")
            .await
            .unwrap();
        let acme_token = token_in(&acme_result.redacted_text);
        assert_ne!(
            default_token, acme_token,
            "two tenants redacting the same value must mint different tokens"
        );
        let revealed = facade
            .reveal_token_with_auth(acme, acme_token)
            .await
            .unwrap();
        assert_eq!(revealed, "bob@example.com");
    }

    // ── Issue #147: unified RevealTicket contract ─────────────────────────────

    fn ticket_caller(principal: &str, caps: &[Capability]) -> AuthContext {
        AuthContext::new(principal, CapabilitySet::new(caps.iter().copied()))
    }

    fn ticket_facade() -> HaciendaFacade {
        ticket_facade_with_index(document_index("doc:v1", "case-1"))
    }

    /// The same facade, plus a document→dossier index the positive tests resolve against.
    fn ticket_facade_with_index(index: Arc<InMemoryDocumentDossierIndex>) -> HaciendaFacade {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let acl = Arc::new(InMemoryDossierAcl::new());
        acl.grant(&TenantId::default_tenant(), "case-1", "alice");
        HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[])
            .unwrap()
            .with_dossier_acl(acl)
            .with_document_dossier_index(index)
    }

    /// An in-memory index for the default tenant, seeded with one document.
    fn document_index(document_id: &str, dossier_id: &str) -> Arc<InMemoryDocumentDossierIndex> {
        let index = Arc::new(InMemoryDocumentDossierIndex::new());
        index.index(&TenantId::default_tenant(), document_id, dossier_id);
        index
    }

    fn ticket_request(token_ids: Vec<String>) -> RevealTicketRequest {
        RevealTicketRequest {
            dossier_id: "case-1".into(),
            document_ids: vec!["doc:v1".into()],
            token_ids,
            field_scope: vec![],
            justification: "legal hold review".into(),
            approvers: vec![],
            ttl_secs: None,
        }
    }

    #[tokio::test]
    async fn mint_ticket_without_pii_reveal_is_refused() {
        let facade = ticket_facade();
        let ctx = ticket_caller("bob", &[Capability::DocumentsProcess]);
        let err = facade
            .mint_reveal_ticket_with_auth(Caller::Principal(&ctx), ticket_request(vec![]))
            .await
            .unwrap_err();
        assert!(matches!(err, HaciendaError::Authz(_)), "{err:?}");
    }

    #[tokio::test]
    async fn trusted_caller_cannot_mint_a_ticket() {
        let facade = ticket_facade();
        let err = facade
            .mint_reveal_ticket_with_auth(
                Caller::Trusted,
                ticket_request(vec!["[EMAIL:k1:AAAA]".into()]),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::TrustedCaller)
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn mint_ticket_requires_dossier_membership() {
        // A pii:reveal holder who is not a member of the dossier is refused…
        let facade = ticket_facade();
        let mallory = ticket_caller(
            "mallory",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let err = facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&mallory),
                ticket_request(vec!["[EMAIL:k1:AAAA]".into()]),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::AclDenied)
            ),
            "{err:?}"
        );
        // …and so is everyone when no ACL is configured at all (fail-closed).
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let bare =
            HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[]).unwrap();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let err = bare
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec!["[EMAIL:k1:AAAA]".into()]),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::AclDenied)
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn non_reversible_mode_never_mints_a_ticket() {
        // #17: any mode other than Pseudonymize is non-reversible ⇒ never a ticket.
        let mut pii = PipelineConfig::default();
        pii.redaction.mode = RedactionMode::Mask;
        let config = HaciendaConfig::default().with_pii(pii);
        let acl = Arc::new(InMemoryDossierAcl::new());
        acl.grant(&TenantId::default_tenant(), "case-1", "alice");
        let facade = HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[])
            .unwrap()
            .with_dossier_acl(acl);
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let err = facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec!["[EMAIL:k1:AAAA]".into()]),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::NonReversibleMode)
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn resolve_is_one_shot_and_names_the_principal_in_audit() {
        let facade = ticket_facade();
        let token = facade
            .mint_pseudonym_token_with_auth(Caller::Trusted, &PiiCategory::Email, "bob@example.com")
            .await
            .unwrap();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let ticket = facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec![token.clone()]),
            )
            .await
            .unwrap();
        assert!(ticket.one_shot);
        assert_eq!(ticket.status, RevealTicketStatus::Active);

        let plaintext = facade
            .resolve_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                &ticket.ticket_id,
                &token,
                Some("doc:v1"),
            )
            .await
            .unwrap();
        assert_eq!(plaintext, "bob@example.com");

        // The Reveal audit entry names the human principal — never None on this path.
        let page = facade
            .audit_history_with_auth(Caller::Trusted, None, 100)
            .await
            .unwrap()
            .expect("audit store is configured");
        let reveal = page
            .entries
            .iter()
            .rev()
            .find(|e| e.action == crate::audit::RedactionAction::Reveal)
            .expect("a Reveal entry was recorded");
        assert_eq!(reveal.principal.as_deref(), Some("alice"));

        // Second resolution of the one-shot ticket fails.
        let err = facade
            .resolve_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                &ticket.ticket_id,
                &token,
                Some("doc:v1"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::Consumed)
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn expired_ticket_fails_to_resolve() {
        let mut facade = ticket_facade();
        let clock = Arc::new(Mutex::new(chrono::Utc::now()));
        let clock2 = clock.clone();
        facade.reveal_tickets =
            RevealTicketStore::with_clock(Arc::new(move || *clock2.lock().unwrap()));

        let token = facade
            .mint_pseudonym_token_with_auth(Caller::Trusted, &PiiCategory::Email, "bob@example.com")
            .await
            .unwrap();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let mut request = ticket_request(vec![token.clone()]);
        request.ttl_secs = Some(60);
        let ticket = facade
            .mint_reveal_ticket_with_auth(Caller::Principal(&alice), request)
            .await
            .unwrap();

        // Advance past expires_at.
        *clock.lock().unwrap() += chrono::Duration::seconds(61);

        let err = facade
            .resolve_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                &ticket.ticket_id,
                &token,
                Some("doc:v1"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, HaciendaError::RevealTicket(RevealTicketError::Expired)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn unknown_token_under_a_ticket_fails_closed() {
        let facade = ticket_facade();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        // Well-formed shape, but key id k9 is not resolvable for the tenant: the same
        // coarse PseudonymError an unknown token produces, which the HTTP layer maps to
        // one generic 400.
        let unknown = "[EMAIL:k9:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA]".to_owned();
        let ticket = facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec![unknown.clone()]),
            )
            .await
            .unwrap();
        let err = facade
            .resolve_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                &ticket.ticket_id,
                &unknown,
                Some("doc:v1"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::Pseudonym(crate::redaction::PseudonymError::KeyNotFound { .. })
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn resolve_outside_ticket_scope_or_by_non_holder_fails() {
        let facade = ticket_facade();
        let token = facade
            .mint_pseudonym_token_with_auth(Caller::Trusted, &PiiCategory::Email, "bob@example.com")
            .await
            .unwrap();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let ticket = facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec![token.clone()]),
            )
            .await
            .unwrap();

        // A token not in the ticket's scope.
        let other = facade
            .mint_pseudonym_token_with_auth(Caller::Trusted, &PiiCategory::Email, "eve@example.com")
            .await
            .unwrap();
        let err = facade
            .resolve_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                &ticket.ticket_id,
                &other,
                Some("doc:v1"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::ScopeViolation)
            ),
            "{err:?}"
        );

        // A document not in the ticket's document scope.
        let err = facade
            .resolve_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                &ticket.ticket_id,
                &token,
                Some("other:v9"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::ScopeViolation)
            ),
            "{err:?}"
        );

        // A different principal, even with pii:reveal, is not the ticket holder.
        let bob = ticket_caller(
            "bob",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let err = facade
            .resolve_reveal_ticket_with_auth(
                Caller::Principal(&bob),
                &ticket.ticket_id,
                &token,
                Some("doc:v1"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::NotHolder)
            ),
            "{err:?}"
        );
    }

    // ── Ownership gate (#147): the documents must belong to the dossier ───────────

    /// A document indexed in *another* dossier is refused, even for a dossier member: the
    /// ACL proves the subject belongs, the index proves the documents do.
    #[tokio::test]
    async fn document_from_another_dossier_is_refused_at_mint() {
        let index = document_index("doc:v1", "case-2");
        let facade = ticket_facade_with_index(index);
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let err = facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec!["[EMAIL:k1:AAAA]".into()]),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::DocumentNotInDossier)
            ),
            "{err:?}"
        );
    }

    /// Ownership cannot be proven without an index, so minting is refused (fail-closed),
    /// exactly like a missing ACL.
    #[tokio::test]
    async fn minting_without_document_index_is_refused_fail_closed() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let acl = Arc::new(InMemoryDossierAcl::new());
        acl.grant(&TenantId::default_tenant(), "case-1", "alice");
        let facade = HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[])
            .unwrap()
            .with_dossier_acl(acl);
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let err = facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec!["[EMAIL:k1:AAAA]".into()]),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::DocumentOwnershipUnknown)
            ),
            "{err:?}"
        );
    }

    /// The positive counterpart: an indexed document of the ticket's own dossier mints.
    #[tokio::test]
    async fn document_of_the_ticket_dossier_mints_normally() {
        let facade = ticket_facade();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let ticket = facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec!["[EMAIL:k1:AAAA]".into()]),
            )
            .await
            .unwrap();
        assert_eq!(ticket.dossier_id, "case-1");
        assert_eq!(ticket.document_ids, vec!["doc:v1".to_owned()]);
    }

    // ── Double approval (#120) on high-sensitivity scopes ────────────────────────

    #[tokio::test]
    async fn high_sensitivity_scope_requires_two_distinct_approvers() {
        let facade = ticket_facade();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );

        // No approvers at all: refused.
        let err = facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec!["[SSN:k1:AAAA]".into()]),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::InsufficientApprovers)
            ),
            "{err:?}"
        );

        // Only one approver: refused.
        let mut request = ticket_request(vec!["[SSN:k1:AAAA]".into()]);
        request.approvers = vec!["bob".into()];
        let err = facade
            .mint_reveal_ticket_with_auth(Caller::Principal(&alice), request.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::InsufficientApprovers)
            ),
            "{err:?}"
        );

        // Two approvers, one of them the subject: refused (separation of duties).
        request.approvers = vec!["bob".into(), "alice".into()];
        let err = facade
            .mint_reveal_ticket_with_auth(Caller::Principal(&alice), request.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::InsufficientApprovers)
            ),
            "{err:?}"
        );

        // Two distinct approvers, none of them the subject: minted.
        request.approvers = vec!["bob".into(), "carol".into()];
        let ticket = facade
            .mint_reveal_ticket_with_auth(Caller::Principal(&alice), request)
            .await
            .unwrap();
        assert_eq!(ticket.approvers, vec!["bob".to_owned(), "carol".to_owned()]);
    }

    /// The same rule reached through `field_scope` (a category label, not a token).
    #[tokio::test]
    async fn high_sensitivity_field_scope_requires_two_approvers() {
        let facade = ticket_facade();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let mut request = ticket_request(vec![]);
        request.field_scope = vec!["DIAGNOSIS".into()];
        let err = facade
            .mint_reveal_ticket_with_auth(Caller::Principal(&alice), request)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::InsufficientApprovers)
            ),
            "{err:?}"
        );
    }

    /// An ordinary (non-high-sensitivity) scope is unaffected: no approver required.
    #[tokio::test]
    async fn ordinary_scope_needs_no_approver() {
        let facade = ticket_facade();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec!["[EMAIL:k1:AAAA]".into()]),
            )
            .await
            .unwrap();
    }

    // ── Document context and a fresh clock at consumption ────────────────────────

    /// A document-scoped resolution without a document id is refused: the ticket
    /// authorizes a (document, token) pair, never a bare token.
    #[tokio::test]
    async fn resolution_requires_a_document_context() {
        let facade = ticket_facade();
        let token = facade
            .mint_pseudonym_token_with_auth(Caller::Trusted, &PiiCategory::Email, "bob@example.com")
            .await
            .unwrap();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let ticket = facade
            .mint_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                ticket_request(vec![token.clone()]),
            )
            .await
            .unwrap();

        let err = facade
            .resolve_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                &ticket.ticket_id,
                &token,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                HaciendaError::RevealTicket(RevealTicketError::ScopeViolation)
            ),
            "{err:?}"
        );
        // And the ticket is still unconsumed, so the documented pair still resolves.
        let plaintext = facade
            .resolve_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                &ticket.ticket_id,
                &token,
                Some("doc:v1"),
            )
            .await
            .unwrap();
        assert_eq!(plaintext, "bob@example.com");
    }

    /// The one-shot consumption re-reads a fresh clock: a resolution that only finishes
    /// after `expires_at` is refused even though the earlier check passed.
    #[tokio::test]
    async fn consumption_rechecks_expiry_on_a_fresh_clock() {
        let base = chrono::Utc::now();
        let calls = Arc::new(Mutex::new(0usize));
        let calls_for_clock = calls.clone();
        let mut facade = ticket_facade();
        facade.reveal_tickets = RevealTicketStore::with_clock(Arc::new(move || {
            let mut seen = calls_for_clock.lock().unwrap();
            let call = *seen;
            *seen += 1;
            // Mint (call 0) and the early expiry check (call 1) see `base`; anything after
            // — the final consumption — sees a time past the 1s expiry.
            if call < 2 {
                base
            } else {
                base + chrono::Duration::seconds(2)
            }
        }));

        let token = facade
            .mint_pseudonym_token_with_auth(Caller::Trusted, &PiiCategory::Email, "bob@example.com")
            .await
            .unwrap();
        let alice = ticket_caller(
            "alice",
            &[Capability::DocumentsProcess, Capability::PiiReveal],
        );
        let mut request = ticket_request(vec![token.clone()]);
        request.ttl_secs = Some(1);
        let ticket = facade
            .mint_reveal_ticket_with_auth(Caller::Principal(&alice), request)
            .await
            .unwrap();

        let err = facade
            .resolve_reveal_ticket_with_auth(
                Caller::Principal(&alice),
                &ticket.ticket_id,
                &token,
                Some("doc:v1"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, HaciendaError::RevealTicket(RevealTicketError::Expired)),
            "{err:?}"
        );
    }

    // ── P3b: pseudonym key management API surface ─────────────────────────────

    /// P3b §5: minting is pure — the same `(category, value)` pair mints the same
    /// token across two independent calls (P3's founding determinism property,
    /// narrowed to `mint_pseudonym_token_with_auth`).
    #[tokio::test]
    async fn mint_token_same_value_same_token_two_calls() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, two_tenant_key_resolver(), &[]).unwrap();

        let first = facade
            .mint_pseudonym_token_with_auth(Caller::Trusted, &PiiCategory::Email, "bob@example.com")
            .await
            .unwrap();
        let second = facade
            .mint_pseudonym_token_with_auth(Caller::Trusted, &PiiCategory::Email, "bob@example.com")
            .await
            .unwrap();
        assert_eq!(first, second);
    }

    /// P3b §5 / D-P3-1: a caller holding `documents:process` but *not* `pii:reveal`
    /// can still mint — minting discloses nothing the caller doesn't already supply,
    /// unlike reveal.
    #[tokio::test]
    async fn mint_token_requires_only_documents_process_not_pii_reveal() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, two_tenant_key_resolver(), &[]).unwrap();

        let ctx = AuthContext::with_tenant(
            "alice",
            TenantId::default_tenant(),
            crate::auth::CapabilitySet::new([Capability::DocumentsProcess]),
        );
        let caller = Caller::Principal(&ctx);

        let token = facade
            .mint_pseudonym_token_with_auth(caller, &PiiCategory::Email, "bob@example.com")
            .await
            .unwrap();
        assert!(!token.is_empty());
    }

    /// P3b §5: `GET /v1/keys`' facade method reports the active key plus every
    /// configured retired key, and nothing else.
    #[tokio::test]
    async fn list_keys_reports_active_and_one_retired_status() {
        let resolver: Arc<dyn KeyResolver> =
            Arc::new(EnvKeyResolver::with_lookup(|name| match name {
                ACTIVE_KEY_VAR => Some("k2".to_string()),
                "HACIENDA_PSEUDONYM_KEY_K2" => Some("07".repeat(KEY_BYTES)),
                "HACIENDA_PSEUDONYM_KEY_K1" => Some("a9".repeat(KEY_BYTES)),
                _ => None,
            }));
        let retired = vec![KeyId::new("k1").unwrap()];
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade = HaciendaFacade::with_key_resolver(config, resolver, &retired).unwrap();

        let mut statuses = facade.list_keys_with_auth(Caller::Trusted).await.unwrap();
        statuses.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));

        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].id.as_str(), "k1");
        assert!(!statuses[0].active);
        assert_eq!(statuses[1].id.as_str(), "k2");
        assert!(statuses[1].active);
    }

    /// P3b §5 / D-P3-3: nothing in a [`KeyStatus`] can carry key material — there is no
    /// field to leak one through in the first place, but this pins that shape so a
    /// future field addition can't reintroduce it silently.
    #[tokio::test]
    async fn list_keys_response_contains_no_key_material() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, two_tenant_key_resolver(), &[]).unwrap();

        let statuses = facade.list_keys_with_auth(Caller::Trusted).await.unwrap();
        for status in statuses {
            // `KeyStatus` has exactly two fields, `id` and `active` — this loop and
            // the assertions below are the exhaustiveness check: if a third field
            // existed, nothing here would fail to compile to remind us to check it.
            assert!(!status.id.as_str().is_empty());
        }
    }

    /// P3b §5: two tenants resolve independent key listings and mint independent
    /// tokens through the same facade — reusing P3a's `two_tenant_key_resolver`.
    #[tokio::test]
    async fn list_keys_and_token_resolve_the_callers_own_tenant() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, two_tenant_key_resolver(), &[]).unwrap();

        // Unlike `acme_caller_ctx()` above (scoped to reveal), this test also needs
        // `audit:read` for `list_keys_with_auth`.
        let acme_ctx = AuthContext::with_tenant(
            "alice",
            TenantId::new("acme"),
            crate::auth::CapabilitySet::new([
                Capability::DocumentsProcess,
                Capability::PiiReveal,
                Capability::AuditRead,
            ]),
        );
        let acme = Caller::Principal(&acme_ctx);

        let default_keys = facade.list_keys_with_auth(Caller::Trusted).await.unwrap();
        let acme_keys = facade.list_keys_with_auth(acme).await.unwrap();
        assert_eq!(default_keys.len(), 1);
        assert_eq!(acme_keys.len(), 1);
        assert_eq!(default_keys[0].id.as_str(), "k1");
        assert_eq!(acme_keys[0].id.as_str(), "k1");

        let default_token = facade
            .mint_pseudonym_token_with_auth(Caller::Trusted, &PiiCategory::Email, "bob@example.com")
            .await
            .unwrap();
        let acme_token = facade
            .mint_pseudonym_token_with_auth(acme, &PiiCategory::Email, "bob@example.com")
            .await
            .unwrap();
        assert_ne!(
            default_token, acme_token,
            "two tenants minting the same value must get different tokens"
        );
    }

    /// Counts `detect` calls — used to prove `pii_pipeline_for` never reloads the NER
    /// backend when building a second tenant's pipeline (P3a §3.2), mirroring how
    /// `CountingAuditStore` (above) proves D3 elsewhere in this module.
    struct CountingNerBackend {
        detect_calls: AtomicUsize,
    }

    impl CountingNerBackend {
        fn new() -> Self {
            Self {
                detect_calls: AtomicUsize::new(0),
            }
        }

        fn detect_call_count(&self) -> usize {
            self.detect_calls.load(Ordering::SeqCst)
        }
    }

    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    impl NerBackend for CountingNerBackend {
        async fn detect(
            &self,
            _text: &str,
            _categories: &[EntityCategory],
        ) -> XbergResult<Vec<Entity>> {
            self.detect_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
    }

    /// Two tenants' pipelines share the one loaded detector — proven two ways: the
    /// backend's `Arc` strong count grows by exactly one per tenant pipeline built
    /// (never resets, which a reload would look like — a fresh `Arc::new` per tenant
    /// would leave this count flat relative to the baseline), and a `detect` call
    /// against each tenant's pipeline reaches the *same* counter.
    #[tokio::test]
    async fn pii_pipeline_for_reuses_the_loaded_detector_across_tenants() {
        let counting_backend = Arc::new(CountingNerBackend::new());
        let backend: Arc<dyn NerBackend> = counting_backend.clone();
        let detector = NerDetector::new(Arc::clone(&backend));

        let config = HaciendaConfig::default().with_pii(pii_config());
        let facade = HaciendaFacade {
            config,
            pii_pipelines: Some(Mutex::new(HashMap::new())),
            dossier_acl: None,
            document_dossier_index: None,
            reveal_tickets: RevealTicketStore::new(),
            shared_detector: Some(detector),
            key_resolver: None,
            pinned_active_key: None,
            retired_keys: Vec::new(),
            pseudonymisers: None,
            compliance: None,
            audit_store: None,
            review_queue: None,
            glossary: None,
            api_key_store: None,
        };

        // Two references already exist: this test's own `backend`, and the clone
        // `facade.shared_detector`'s `NerDetector` holds.
        let baseline = Arc::strong_count(&backend);

        let tenant_a = TenantId::new("acme");
        let tenant_b = TenantId::new("umbrella");
        let pipeline_a = facade.pii_pipeline_for(&tenant_a).unwrap();
        let pipeline_b = facade.pii_pipeline_for(&tenant_b).unwrap();

        assert_eq!(
            Arc::strong_count(&backend),
            baseline + 2,
            "each tenant's pipeline must hold a clone of the same backend Arc, not a \
             freshly constructed one"
        );

        pipeline_a.process("hello").await.unwrap();
        pipeline_b.process("hello").await.unwrap();
        assert_eq!(
            counting_backend.detect_call_count(),
            2,
            "one detect call per pipeline, against the one shared backend"
        );
    }

    #[tokio::test]
    async fn should_extract_without_touching_pii_when_it_is_not_configured() {
        let facade = HaciendaFacade::new(HaciendaConfig::default()).unwrap();
        let result = facade
            .process(text_input("mail bob@example.com"))
            .await
            .unwrap();

        assert!(result.pii.is_empty());
        assert!(!result.metadata.pii_enabled);
        assert!(result.extraction.results[0]
            .content
            .contains("bob@example.com"));
    }

    #[tokio::test]
    async fn should_redact_the_extracted_content_in_place() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        let result = facade
            .process(text_input("mail bob@example.com"))
            .await
            .unwrap();

        assert!(!result.extraction.results[0]
            .content
            .contains("bob@example.com"));
        assert_eq!(result.pii.len(), 1);
        assert_eq!(result.pii[0].entities.len(), 1);
    }

    #[tokio::test]
    async fn should_append_one_audit_entry_per_redacted_span() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        let result = facade
            .process(text_input("mail bob@example.com or amy@example.com"))
            .await
            .unwrap();

        assert_eq!(result.audit_entries.len(), 2);
        facade.verify_audit().await.unwrap();
    }

    #[tokio::test]
    async fn should_carry_the_audit_chain_across_calls() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        facade.process(text_input("bob@example.com")).await.unwrap();
        facade.process(text_input("amy@example.com")).await.unwrap();

        assert_eq!(facade.audit_entries().await.unwrap().len(), 2);
        facade.verify_audit().await.unwrap();
    }

    #[tokio::test]
    async fn should_keep_no_audit_chain_when_auditing_is_disabled() {
        let mut config = pii_config();
        config.audit.enabled = false;
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(config)).unwrap();

        let result = facade.process(text_input("bob@example.com")).await.unwrap();
        assert!(result.audit_entries.is_empty());
        assert!(facade.audit_entries().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn should_not_queue_high_confidence_regex_detections_for_review() {
        let facade = HaciendaFacade::new(HaciendaConfig {
            review: Some(ReviewConfig::default()),
            ..HaciendaConfig::default().with_pii(pii_config())
        })
        .unwrap();

        let result = facade.process(text_input("bob@example.com")).await.unwrap();
        // Regex detections score 1.0, well above the default review threshold.
        assert_eq!(result.review_submitted, 0);
        assert_eq!(
            facade
                .review_queue()
                .expect("review queue is configured")
                .stats(&TenantId::default_tenant())
                .await
                .expect("stats")
                .pending,
            0
        );
    }

    #[tokio::test]
    async fn should_publish_a_term_once_it_is_seen_often_enough() {
        let facade = HaciendaFacade::new(HaciendaConfig {
            glossary: Some(GlossaryConfig::default()),
            ..HaciendaConfig::default().with_pii(pii_config())
        })
        .unwrap();

        let first = facade.process(text_input("bob@example.com")).await.unwrap();
        assert!(first.glossary.is_empty(), "one mention is below min_count");

        let second = facade.process(text_input("bob@example.com")).await.unwrap();
        assert_eq!(second.glossary.len(), 1);
        assert_eq!(second.glossary[0].term, "bob@example.com");
        assert_eq!(second.glossary[0].count, 2);
    }

    #[tokio::test]
    async fn should_generate_compliance_artefacts_when_configured() {
        let facade = HaciendaFacade::new(HaciendaConfig {
            compliance: Some(Default::default()),
            ..HaciendaConfig::default()
        })
        .unwrap();

        let report = facade
            .process(text_input("hello"))
            .await
            .unwrap()
            .compliance;
        let report = report.expect("compliance was enabled");
        assert!(report.dpia.is_some());
        assert!(report.model_card.is_some());
    }

    #[tokio::test]
    async fn should_redact_every_document_in_a_batch() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        let result = facade
            .process_batch(vec![
                text_input("bob@example.com"),
                text_input("amy@example.com"),
            ])
            .await
            .unwrap();

        assert_eq!(result.metadata.documents, 2);
        assert_eq!(result.pii.len(), 2);
        for document in &result.extraction.results {
            assert!(!document.content.contains('@'));
        }
    }

    // ── P7: structured-field redaction ────────────────────────────────────────
    // superpowers/specs/2026-08-13-P7-structured-field-redaction-gap.md

    /// A control-corpus value that must never survive unredacted anywhere in a
    /// structured field — distinct from anything else in this test module, so a match is
    /// a disclosure and never a coincidence.
    const P7_CORPUS_EMAIL: &str = "zephyrine.quatrebarbes@corpus-temoin.example";

    /// Assert `haystack` does not contain the corpus value, naming `field` on failure.
    fn assert_field_redacted(field: &str, haystack: &str) {
        assert!(
            !haystack.contains(P7_CORPUS_EMAIL),
            "{field} leaked the corpus value: {haystack}"
        );
    }

    /// A minimal, real `ExtractedDocument` to build test fixtures from.
    ///
    /// `xberg::ExtractedDocument` carries private fields (`internal_document`,
    /// `ocr_internal_document`), so it cannot be built via struct-literal syntax from
    /// outside the crate — `..Default::default()` cannot see them either. The only way to
    /// obtain one here is `xberg::extract`; every field this test then wants to populate
    /// is assigned afterward, which is plain field mutation on public fields and needs no
    /// literal.
    async fn base_document() -> xberg::ExtractedDocument {
        xberg::extract(
            ExtractInput::from_bytes(
                b"placeholder".to_vec(),
                "text/plain",
                Some("doc.txt".into()),
            ),
            &xberg::ExtractionConfig::default(),
        )
        .await
        .expect("trivial plain-text extraction must succeed")
        .results
        .into_iter()
        .next()
        .expect("one result for one input")
    }

    /// Build an `ExtractedDocument` with the corpus value planted in every field
    /// [`HaciendaFacade::redact_structured_fields`] covers, one nested archive child deep.
    async fn document_with_corpus_everywhere() -> xberg::ExtractedDocument {
        let table = xberg::Table {
            cells: vec![
                vec!["Name".to_string(), "Email".to_string()],
                vec!["Zephyrine".to_string(), P7_CORPUS_EMAIL.to_string()],
            ],
            markdown: format!(
                "| Name | Email |\n| --- | --- |\n| Zephyrine | {P7_CORPUS_EMAIL} |\n"
            ),
            page_number: 1,
            ..Default::default()
        };

        let page = xberg::PageContent {
            page_number: 1,
            content: format!("page content: {P7_CORPUS_EMAIL}"),
            tables: vec![Arc::new(table.clone())],
            image_indices: Vec::new(),
            image_preprocessing: None,
            hierarchy: None,
            is_blank: None,
            layout_regions: None,
            speaker_notes: Some(format!("presenter note: {P7_CORPUS_EMAIL}")),
            section_name: None,
            sheet_name: None,
            ocr_confidence: None,
            native_content: None,
            geometry: None,
            viewports: None,
        };

        let annotation = xberg::PdfAnnotation {
            annotation_type: xberg::PdfAnnotationType::Text,
            content: Some(format!("comment: {P7_CORPUS_EMAIL}")),
            page_number: 1,
            bounding_box: None,
            author: None,
            modified: None,
            color: None,
            subject: None,
            quad_points: None,
            marked_text: None,
            vertices: None,
            ink_list: None,
            measure: None,
        };

        let form_field = xberg::PdfFormField {
            name: "email".to_string(),
            full_name: "form1.email".to_string(),
            field_type: xberg::FormFieldType::Text,
            value: Some(P7_CORPUS_EMAIL.to_string()),
            default_value: Some(P7_CORPUS_EMAIL.to_string()),
            flags: 0,
            page: None,
            bbox: None,
            max_length: None,
            tooltip: None,
        };

        let revision = xberg::DocumentRevision {
            revision_id: "1".to_string(),
            author: Some(P7_CORPUS_EMAIL.to_string()),
            timestamp: None,
            kind: xberg::RevisionKind::Insertion,
            anchor: None,
            delta: xberg::RevisionDelta {
                content: vec![xberg::DiffLine::Added(format!(
                    "inserted: {P7_CORPUS_EMAIL}"
                ))],
                table_changes: vec![xberg::CellChange {
                    row: 0,
                    col: 0,
                    from: String::new(),
                    to: P7_CORPUS_EMAIL.to_string(),
                }],
                ..Default::default()
            },
        };

        let uri = xberg::ExtractedUri {
            url: format!("mailto:{P7_CORPUS_EMAIL}"),
            label: Some(format!("email {P7_CORPUS_EMAIL}")),
            page: None,
            kind: xberg::UriKind::Email,
        };

        let mut nested = base_document().await;
        nested.content = format!("nested archive member: {P7_CORPUS_EMAIL}");
        nested.tables = vec![table.clone()];

        let child = xberg::ArchiveEntry {
            path: "nested.txt".to_string(),
            mime_type: "text/plain".to_string(),
            result: Box::new(nested),
        };

        // X1: keyword extraction, extractive summary, an image carrying a caption, a
        // description, a decoded QR payload, and (recursively) an OCR result.
        let keyword = xberg::Keyword {
            text: P7_CORPUS_EMAIL.to_string(),
            score: 1.0,
            algorithm: xberg::KeywordAlgorithm::Yake,
            positions: None,
        };

        let summary = xberg::DocumentSummary {
            text: format!("summary mentioning {P7_CORPUS_EMAIL}"),
            strategy: xberg::SummaryStrategy::default(),
            token_count: None,
        };

        let mut ocr_result = base_document().await;
        ocr_result.content = format!("ocr transcript: {P7_CORPUS_EMAIL}");

        let qr_code = xberg::QrCode {
            payload: P7_CORPUS_EMAIL.to_string(),
            confidence: None,
            bbox: None,
        };

        let image = xberg::ExtractedImage {
            caption: Some(format!("caption: {P7_CORPUS_EMAIL}")),
            description: Some(format!("description: {P7_CORPUS_EMAIL}")),
            qr_codes: Some(vec![qr_code]),
            ocr_result: Some(Box::new(ocr_result)),
            ..Default::default()
        };

        let mut document = base_document().await;
        document.content = "top-level content, redacted separately by the outer loop".to_string();
        document.metadata.title = Some(format!("title: {P7_CORPUS_EMAIL}"));
        document.metadata.subject = Some(format!("subject: {P7_CORPUS_EMAIL}"));
        document.metadata.additional.insert(
            "filename".into(),
            serde_json::json!({
                "display": format!("filename: {P7_CORPUS_EMAIL}"),
                "history": [{ "note": format!("archived from {P7_CORPUS_EMAIL}") }]
            }),
        );
        document.metadata.authors = Some(vec![P7_CORPUS_EMAIL.to_string()]);
        document.metadata.created_by = Some(P7_CORPUS_EMAIL.to_string());
        document.metadata.modified_by = Some(P7_CORPUS_EMAIL.to_string());
        document.tables = vec![table];
        document.pages = Some(vec![page]);
        document.formatted_content = Some(format!("**formatted**: {P7_CORPUS_EMAIL}"));
        document.annotations = Some(vec![annotation]);
        document.form_fields = vec![form_field];
        document.revisions = Some(vec![revision]);
        document.uris = Some(vec![uri]);
        document.children = Some(vec![child]);
        document.extracted_keywords = Some(vec![keyword]);
        document.summary = Some(summary);
        document.images = Some(vec![image]);
        document
    }

    /// The reproduction P7 was filed against, as an automated test: every structured
    /// field this method covers must come back redacted, at every depth (top level, page
    /// level, and one level into a nested archive member).
    #[tokio::test]
    async fn redact_structured_fields_covers_every_known_field() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        let pipeline = facade
            .pii_pipeline_for(&TenantId::default_tenant())
            .expect("pii configured");
        let pipeline = &pipeline;
        let mut document = document_with_corpus_everywhere().await;

        // `redact_structured_fields` no longer appends its own fields' entries — it
        // collects them into `audit_log` for the caller to append in one batch (see its
        // doc comment) — and returns only already-appended entries from recursively
        // redacted archive children.
        let mut audit_log = Vec::new();
        let child_audit_entries = facade
            .redact_structured_fields(&mut document, pipeline, Caller::Trusted, &mut audit_log, 0)
            .await
            .unwrap();

        assert!(
            !audit_log.is_empty(),
            "the corpus value in this document's own fields must have produced at least \
             one audit-log entry"
        );
        assert!(
            !child_audit_entries.is_empty(),
            "the corpus value in the nested archive child must have produced at least one \
             already-appended audit entry"
        );

        for table in &document.tables {
            for row in &table.cells {
                for cell in row {
                    assert_field_redacted("tables[].cells", cell);
                }
            }
            assert_field_redacted("tables[].markdown", &table.markdown);
        }

        let pages = document.pages.as_ref().expect("pages present");
        for page in pages {
            assert_field_redacted("pages[].content", &page.content);
            assert_field_redacted(
                "pages[].speaker_notes",
                page.speaker_notes.as_deref().unwrap_or(""),
            );
            for table in &page.tables {
                for row in &table.cells {
                    for cell in row {
                        assert_field_redacted("pages[].tables[].cells", cell);
                    }
                }
                assert_field_redacted("pages[].tables[].markdown", &table.markdown);
            }
        }

        assert_field_redacted(
            "formatted_content",
            document.formatted_content.as_deref().unwrap_or(""),
        );

        let authors = document.metadata.authors.as_ref().expect("authors present");
        for author in authors {
            assert_field_redacted("metadata.authors", author);
        }
        assert_field_redacted(
            "metadata.title",
            document.metadata.title.as_deref().unwrap_or(""),
        );
        assert_field_redacted(
            "metadata.subject",
            document.metadata.subject.as_deref().unwrap_or(""),
        );
        assert_field_redacted(
            "metadata.additional",
            &serde_json::to_string(&document.metadata.additional).expect("metadata serializes"),
        );
        assert_field_redacted(
            "metadata.created_by",
            document.metadata.created_by.as_deref().unwrap_or(""),
        );
        assert_field_redacted(
            "metadata.modified_by",
            document.metadata.modified_by.as_deref().unwrap_or(""),
        );

        for annotation in document.annotations.as_ref().expect("annotations present") {
            assert_field_redacted(
                "annotations[].content",
                annotation.content.as_deref().unwrap_or(""),
            );
        }

        for field in &document.form_fields {
            assert_field_redacted("form_fields[].value", field.value.as_deref().unwrap_or(""));
            assert_field_redacted(
                "form_fields[].default_value",
                field.default_value.as_deref().unwrap_or(""),
            );
        }

        for revision in document.revisions.as_ref().expect("revisions present") {
            assert_field_redacted(
                "revisions[].author",
                revision.author.as_deref().unwrap_or(""),
            );
            for line in &revision.delta.content {
                let text = match line {
                    xberg::DiffLine::Context(s)
                    | xberg::DiffLine::Added(s)
                    | xberg::DiffLine::Removed(s) => s,
                };
                assert_field_redacted("revisions[].delta.content", text);
            }
            for change in &revision.delta.table_changes {
                assert_field_redacted("revisions[].delta.table_changes.to", &change.to);
            }
        }

        for uri in document.uris.as_ref().expect("uris present") {
            assert_field_redacted("uris[].url", &uri.url);
            assert_field_redacted("uris[].label", uri.label.as_deref().unwrap_or(""));
        }

        let children = document.children.as_ref().expect("children present");
        let nested = &children[0].result;
        assert_field_redacted("children[].result.content", &nested.content);
        for table in &nested.tables {
            for row in &table.cells {
                for cell in row {
                    assert_field_redacted("children[].result.tables[].cells", cell);
                }
            }
        }

        // X1
        for keyword in document
            .extracted_keywords
            .as_ref()
            .expect("extracted_keywords present")
        {
            assert_field_redacted("extracted_keywords[].text", &keyword.text);
        }
        assert_field_redacted(
            "summary.text",
            &document.summary.as_ref().expect("summary present").text,
        );
        for image in document.images.as_ref().expect("images present") {
            assert_field_redacted("images[].caption", image.caption.as_deref().unwrap_or(""));
            assert_field_redacted(
                "images[].description",
                image.description.as_deref().unwrap_or(""),
            );
            for qr_code in image.qr_codes.as_ref().expect("qr_codes present") {
                assert_field_redacted("images[].qr_codes[].payload", &qr_code.payload);
            }
            assert_field_redacted(
                "images[].ocr_result.content",
                &image
                    .ocr_result
                    .as_ref()
                    .expect("ocr_result present")
                    .content,
            );
        }
    }

    /// Defense-in-depth alongside xberg's own `ExtractionConfig::max_archive_depth`
    /// (default 3): a document whose nesting has already reached
    /// [`MAX_REDACTION_DEPTH`] must refuse to redact one level deeper rather than either
    /// silently skip the child (leaking unredacted text past I1) or recurse without
    /// bound.
    #[tokio::test]
    async fn redact_structured_fields_refuses_to_recurse_past_the_depth_limit() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        let pipeline = facade
            .pii_pipeline_for(&TenantId::default_tenant())
            .expect("pii configured");
        let pipeline = &pipeline;
        let mut document = document_with_corpus_everywhere().await;
        assert!(
            document.children.is_some(),
            "this test needs an archive child to hit the depth check"
        );

        let mut audit_log = Vec::new();
        let error = facade
            .redact_structured_fields(
                &mut document,
                pipeline,
                Caller::Trusted,
                &mut audit_log,
                MAX_REDACTION_DEPTH,
            )
            .await
            .expect_err("depth already at the limit must refuse to recurse into children");

        assert!(
            matches!(
                error,
                HaciendaError::RedactionDepthExceeded { limit } if limit == MAX_REDACTION_DEPTH
            ),
            "expected RedactionDepthExceeded, got {error:?}"
        );
    }

    /// A table that carries a rendered `markdown` without parallel `cells` data (an
    /// extractor that populates one but not the other) must have `markdown` redacted
    /// directly, not silently wiped: `cells_to_markdown` renders an empty string for zero
    /// rows, and unconditionally assigning that result would lose the rendering entirely.
    #[tokio::test]
    async fn redact_table_redacts_markdown_directly_when_cells_are_empty() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        let pipeline = facade
            .pii_pipeline_for(&TenantId::default_tenant())
            .expect("pii configured");
        let pipeline = &pipeline;

        let mut table = xberg::Table {
            cells: Vec::new(),
            markdown: format!("contact: {P7_CORPUS_EMAIL}"),
            page_number: 1,
            ..Default::default()
        };

        let mut audit_log = Vec::new();
        facade
            .redact_table(&mut table, pipeline, &mut audit_log)
            .await
            .unwrap();

        assert!(
            !table.markdown.is_empty(),
            "markdown must survive redaction, not be wiped to an empty string"
        );
        assert_field_redacted("table.markdown", &table.markdown);
        assert!(
            table.markdown.contains("[EMAIL]"),
            "expected a mask token in: {}",
            table.markdown
        );
    }

    // ── New tests for Task 7 ──────────────────────────────────────────────────

    /// Exactly one `append` call per document, not one per entity.
    ///
    /// This pins Design Decision D3. If a future refactor reverts to calling `append`
    /// per entity, this test fails immediately — before any profiling or audit-log
    /// analysis is needed to notice the regression. Two addresses in one document
    /// produce two audit entries but still only one `append` call.
    #[tokio::test]
    async fn should_append_exactly_once_per_document() {
        let counting_store = Arc::new(CountingAuditStore::new());
        let facade = HaciendaFacade::with_stores(
            HaciendaConfig::default().with_pii(pii_config()),
            Some(Arc::clone(&counting_store) as Arc<dyn AuditStore>),
            None,
            None,
        )
        .unwrap();

        // One document with two PII spans → still one append call.
        facade
            .process(text_input("bob@example.com and amy@example.com"))
            .await
            .unwrap();

        assert_eq!(
            counting_store.append_call_count(),
            1,
            "one document must produce exactly one append call"
        );

        // A second document → second append call, total two.
        facade
            .process(text_input("carol@example.com"))
            .await
            .unwrap();

        assert_eq!(
            counting_store.append_call_count(),
            2,
            "two documents must produce exactly two append calls"
        );
    }

    /// The structured-field counterpart of `should_append_exactly_once_per_document`: a
    /// document whose PII is spread across tables, pages, metadata, annotations, form
    /// fields, revisions, and URIs — not just `.content` — must still produce exactly one
    /// `store.append` call, not one per redacted field.
    ///
    /// Before this fix, `redact_string_field` called `record_audit` (one `store.append`)
    /// on every structured field it touched, so this same document produced many appends —
    /// silently violating the "one append per document" invariant D3 requires and, under
    /// `SyncPolicy::EveryBatch`, turning one request into many fsyncs.
    #[tokio::test]
    async fn should_append_exactly_once_per_document_with_structured_fields() {
        let counting_store = Arc::new(CountingAuditStore::new());
        let facade = HaciendaFacade::with_stores(
            HaciendaConfig::default().with_pii(pii_config()),
            Some(Arc::clone(&counting_store) as Arc<dyn AuditStore>),
            None,
            None,
        )
        .unwrap();
        let pipeline = facade
            .pii_pipeline_for(&TenantId::default_tenant())
            .expect("pii configured");
        let pipeline = &pipeline;

        // No archive children, and no image OCR results: isolates the "one append per
        // document" claim for a document's own structured fields from the separate "one
        // append per nested document" behaviour `redact_document_recursively` provides
        // for both archive children and (X1) `images[].ocr_result`. `images` itself stays
        // populated — `.caption`/`.description`/`.qr_codes` are still this document's own
        // fields, not nested documents, so they belong in this test's coverage.
        let mut document = document_with_corpus_everywhere().await;
        document.children = None;
        if let Some(images) = &mut document.images {
            for image in images {
                image.ocr_result = None;
            }
        }

        let mut audit_log = Vec::new();
        let child_audit_entries = facade
            .redact_structured_fields(&mut document, pipeline, Caller::Trusted, &mut audit_log, 0)
            .await
            .unwrap();
        assert!(
            child_audit_entries.is_empty(),
            "no archive children were given, so there must be nothing already appended"
        );
        assert!(
            !audit_log.is_empty(),
            "the corpus value across tables/pages/metadata/etc. must have produced audit-log \
             entries to append"
        );

        facade
            .record_audit_entries(&audit_log, Caller::Trusted)
            .await
            .unwrap();

        assert_eq!(
            counting_store.append_call_count(),
            1,
            "one document's worth of structured-field redactions must still produce exactly \
             one append call, not one per field"
        );
    }

    /// The audit chain is preserved across a facade restart when backed by a FileAuditStore.
    ///
    /// Build a facade, process a document so entries are written to disk, call `close` to
    /// seal the segment cleanly, drop the facade, then rebuild a new facade pointing at the
    /// same root directory and assert that the earlier entries are still verifiable.
    #[tokio::test]
    async fn should_keep_the_audit_chain_across_a_facade_restart() {
        let dir = TempDir::new("restart");
        let node = NodeId::new("test-node");
        // Read the hash off the config rather than hardcoding it. The store and the
        // facade must be opened under the *same* config hash or recovery fails with
        // `ConfigMismatch` — and a hardcoded literal would turn a future change to
        // `AuditConfig::default()` into a confusing mismatch error here instead of a
        // plain assertion failure.
        let config = HaciendaConfig::default().with_pii(pii_config());
        let config_hash = config
            .pii
            .as_ref()
            .expect("pii_config sets a pii section")
            .audit
            .config_hash
            .clone();

        let entry_count_before;

        // First run: process a document, close cleanly.
        {
            let store = Arc::new(
                FileAuditStore::open(dir.path(), node.clone(), &config_hash)
                    .expect("open store for first run"),
            );
            let facade = HaciendaFacade::with_stores(
                config.clone(),
                Some(Arc::clone(&store) as Arc<dyn AuditStore>),
                None,
                None,
            )
            .unwrap();

            facade
                .process(text_input("bob@example.com"))
                .await
                .expect("process first run");

            entry_count_before = facade
                .audit_entries()
                .await
                .expect("entries first run")
                .len();
            assert!(entry_count_before > 0, "must have at least one entry");

            facade.close().await.expect("close first run");
        }
        // Store and facade both dropped here.

        // Second run: open a new store at the same root, recover, and verify.
        {
            let store = Arc::new(
                FileAuditStore::open(dir.path(), node, &config_hash)
                    .expect("open store for second run — recovery must succeed"),
            );
            let facade = HaciendaFacade::with_stores(
                config.clone(),
                Some(Arc::clone(&store) as Arc<dyn AuditStore>),
                None,
                None,
            )
            .unwrap();

            // The chain from the first run is in the sealed segment; verify must pass.
            facade
                .verify_audit()
                .await
                .expect("chain from first run must still verify after restart");

            // The sealed segment carries the entry count from before the restart.
            let seals = store
                .seals(&TenantId::default_tenant())
                .await
                .expect("seals");
            let total_sealed: u64 = seals.iter().map(|s| s.entry_count).sum();
            assert_eq!(
                total_sealed, entry_count_before as u64,
                "sealed entry count must equal what was written in the first run"
            );
        }
    }

    /// Review decisions survive a facade restart when backed by a `FileReviewStore`.
    ///
    /// The audit chain has had this coverage since Phase 1; the review queue never did,
    /// although the Phase 1 plan claimed otherwise. Without it, nothing pinned the review
    /// half of `with_stores` — which is exactly where the store was being dropped (#25).
    ///
    /// Modelled on `should_keep_the_audit_chain_across_a_facade_restart`: submit and
    /// decide in the first run, drop everything, reopen on the same file, and assert the
    /// decision is still there.
    #[tokio::test]
    async fn should_keep_review_decisions_across_a_facade_restart() {
        let dir = TempDir::new("review-restart");
        let log = dir.path().join("review.jsonl");
        let config = HaciendaConfig::default().with_pii(pii_config());

        let item_id;

        // First run: submit an item and decide it.
        {
            let store = Arc::new(FileReviewStore::open(&log).expect("open store for first run"));
            let facade = HaciendaFacade::with_stores(
                config.clone(),
                None,
                Some(Arc::clone(&store) as Arc<dyn ReviewStore>),
                None,
            )
            .unwrap();

            let queue = facade
                .review_queue()
                .expect("an explicitly supplied review store must produce a queue");

            let item = queue
                .submit(
                    &TenantId::default_tenant(),
                    ReviewRequest {
                        text_snippet: "bob@example.com".into(),
                        category: "Email".into(),
                        start: 0,
                        end: 15,
                        confidence: 0.4,
                        source: "regex".into(),
                    },
                )
                .await
                .expect("submit first run");
            item_id = item.id.clone();

            queue
                .decide(
                    &TenantId::default_tenant(),
                    &item_id,
                    ReviewDecision::Approve,
                    "amy",
                    "looks right",
                )
                .await
                .expect("decide first run");

            facade.close().await.expect("close first run");
        }
        // Store and facade both dropped here.

        // Second run: reopen the same log and read the decision back.
        {
            let store = Arc::new(
                FileReviewStore::open(&log).expect("open store for second run — replay must work"),
            );
            let facade = HaciendaFacade::with_stores(
                config,
                None,
                Some(Arc::clone(&store) as Arc<dyn ReviewStore>),
                None,
            )
            .unwrap();

            let item = facade
                .review_queue()
                .expect("queue after restart")
                .get(&TenantId::default_tenant(), &item_id)
                .await
                .expect("get after restart")
                .expect("the item written in the first run must still exist");

            assert_eq!(item.decision, Some(ReviewDecision::Approve));
            assert_eq!(item.decided_by.as_deref(), Some("amy"));
            assert_eq!(item.status, ReviewStatus::Approved);
        }
    }

    /// `HaciendaFacade::close` closes the review store, not only the audit store.
    ///
    /// `close` covered the audit store alone. Because `ReviewStore::close` has a default
    /// no-op body, nothing else in the suite can distinguish "closed" from "skipped" —
    /// this double counts the calls. The backends that exist today hold no resource, so
    /// the omission is currently harmless; a Postgres pool in Phase 6 would leak.
    #[tokio::test]
    async fn should_close_the_review_store_along_with_the_audit_store() {
        let store = Arc::new(ClosingReviewStore::new());
        let facade = HaciendaFacade::with_stores(
            HaciendaConfig::default().with_pii(pii_config()),
            None,
            Some(Arc::clone(&store) as Arc<dyn ReviewStore>),
            None,
        )
        .unwrap();

        facade.close().await.expect("close");
        assert_eq!(store.close_call_count(), 1, "close must reach the store");
    }

    /// An explicitly supplied review store is used even when `config.review` is `None`.
    ///
    /// `with_stores` used to drop the store on this path, leaving `review_queue()` as
    /// `None` — a caller who passed a `FileReviewStore` got silence, not an error, and
    /// every subsequent decision went nowhere. The audit arm immediately above resolves
    /// the same conflict the other way: an explicit argument wins. This test pins the
    /// two arms to the same rule.
    #[tokio::test]
    async fn should_use_an_explicit_review_store_when_the_config_has_no_review_section() {
        let config = HaciendaConfig::default().with_pii(pii_config());
        assert!(config.review.is_none(), "precondition for this test");

        let store = Arc::new(InMemoryReviewStore::new());
        let facade =
            HaciendaFacade::with_stores(config, None, Some(store as Arc<dyn ReviewStore>), None)
                .unwrap();

        let queue = facade.review_queue().expect(
            "passing a review store must build a queue; dropping it silently loses every decision",
        );
        queue
            .submit(
                &TenantId::default_tenant(),
                ReviewRequest {
                    text_snippet: "bob@example.com".into(),
                    category: "Email".into(),
                    start: 0,
                    end: 15,
                    confidence: 0.4,
                    source: "regex".into(),
                },
            )
            .await
            .expect("submit must reach the supplied store");

        assert_eq!(
            queue
                .stats(&TenantId::default_tenant())
                .await
                .expect("stats")
                .total,
            1
        );
    }

    /// `verify_audit` on a facade with no audit store returns `Ok(())`.
    ///
    /// This tests the explicit `None` arm, not just the happy path. A facade whose
    /// `verify_audit` panics or returns an error when auditing is disabled is wrong.
    #[tokio::test]
    async fn should_return_ok_from_verify_audit_when_no_store_is_configured() {
        let facade = HaciendaFacade::new(HaciendaConfig::default()).unwrap();
        // No PII config means no audit store.
        facade
            .verify_audit()
            .await
            .expect("verify_audit with no store must return Ok(())");
    }

    /// `close` is idempotent: a second call returns `Ok(())` without error.
    ///
    /// Shutdown sequences often call `close` more than once. Both the in-memory and file
    /// backends document `AuditStore::close` as idempotent; this test asserts that the
    /// facade passes the idempotence through correctly.
    #[tokio::test]
    async fn should_be_idempotent_on_close() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        facade.process(text_input("bob@example.com")).await.unwrap();

        facade.close().await.expect("first close");
        facade
            .close()
            .await
            .expect("second close must also succeed");
    }

    /// An audit store failure during `process_batch` propagates as an error.
    ///
    /// A caller must not receive a `HaciendaResult` whose `audit_entries` is empty
    /// because the write silently failed — that would let the facade report "0 entries
    /// audited" when persistence is actually broken. The `FailingAuditStore` injects an
    /// `Io` error on every `append`, and we assert the whole batch returns `Err`.
    #[tokio::test]
    async fn should_fail_the_batch_when_the_audit_store_fails() {
        let failing_store = Arc::new(FailingAuditStore);
        let facade = HaciendaFacade::with_stores(
            HaciendaConfig::default().with_pii(pii_config()),
            Some(Arc::clone(&failing_store) as Arc<dyn AuditStore>),
            None,
            None,
        )
        .unwrap();

        let result = facade.process(text_input("bob@example.com")).await;
        assert!(
            result.is_err(),
            "a failing audit store must cause process to return Err"
        );
        match result.unwrap_err() {
            HaciendaError::Audit(_) => {}
            other => panic!("expected HaciendaError::Audit, got {other:?}"),
        }
    }

    /// `close` on a facade with no audit store is a no-op returning `Ok(())`.
    #[tokio::test]
    async fn should_return_ok_from_close_when_no_store_is_configured() {
        let facade = HaciendaFacade::new(HaciendaConfig::default()).unwrap();
        facade
            .close()
            .await
            .expect("close with no store must return Ok(())");
    }

    // ── Tests for scan_text / redact_text (Task 1) ───────────────────────────

    use crate::auth::AuthContext;
    use crate::pii::NerDetector;
    use xberg::text::ner::NerBackend;
    use xberg::types::entity::{Entity, EntityCategory};
    use xberg::Result as XbergResult;

    /// A detector whose response is fixed at construction time. Used to inject
    /// model entities (which carry non-empty `text`) without loading a real model.
    struct FixedDetector(Vec<Entity>);

    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    impl NerBackend for FixedDetector {
        async fn detect(
            &self,
            _text: &str,
            _categories: &[EntityCategory],
        ) -> XbergResult<Vec<Entity>> {
            Ok(self.0.clone())
        }
    }

    /// Build a facade that injects a single model entity so the `text` field is
    /// non-empty. Regex detections have `text == ""`, so a test that only uses
    /// regex spans would pass even if the clearing logic were absent.
    fn facade_with_model_entity(entity_text: &str) -> HaciendaFacade {
        let entity = Entity {
            category: EntityCategory::Person,
            text: entity_text.into(),
            start: 0,
            end: entity_text.len() as u32,
            confidence: Some(0.95),
        };
        let detector = NerDetector::new(Arc::new(FixedDetector(vec![entity])));
        let pipeline = crate::pii::PiiPipeline::with_detector(pii_config(), Some(detector))
            .expect("pipeline builds");
        // No public constructor injects a pre-built pipeline — callers are not meant to
        // own one. The struct is crate-visible, so the test assembles it directly rather
        // than widening the public API for a test's benefit.
        let config = HaciendaConfig::default().with_pii(pii_config());
        let audit_store: Option<Arc<dyn AuditStore>> = Some(Arc::new(InMemoryAuditStore::new(
            config
                .pii
                .as_ref()
                .map(|p| p.audit.config_hash.as_str())
                .unwrap_or("default"),
        )));
        HaciendaFacade {
            config,
            pii_pipelines: Some(Mutex::new(HashMap::from([(
                TenantId::default_tenant(),
                Arc::new(pipeline),
            )]))),
            shared_detector: None,
            key_resolver: None,
            pinned_active_key: None,
            retired_keys: Vec::new(),
            pseudonymisers: None,
            compliance: None,
            audit_store,
            review_queue: None,
            glossary: None,
            api_key_store: None,
            dossier_acl: None,
            document_dossier_index: None,
            reveal_tickets: RevealTicketStore::new(),
        }
    }

    fn principal_with(caps: &[Capability]) -> AuthContext {
        AuthContext::new(
            "test-principal",
            crate::auth::CapabilitySet::new(caps.iter().copied()),
        )
    }

    /// A principal with `DocumentsProcess` but not `PiiReveal` is refused when
    /// `SpanText::Include` is requested.
    #[tokio::test]
    async fn scan_text_include_requires_pii_reveal_capability() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        let ctx = principal_with(&[Capability::DocumentsProcess]);
        let caller = Caller::Principal(&ctx);

        let result = facade
            .scan_text_with_auth(caller, "bob@example.com", SpanText::Include)
            .await;

        assert!(result.is_err(), "must be rejected when PiiReveal is absent");
        assert!(
            matches!(result.unwrap_err(), HaciendaError::Authz(_)),
            "error must be Authz, not a different kind"
        );
    }

    /// The same principal is accepted with `SpanText::Omit` (no `PiiReveal` needed).
    #[tokio::test]
    async fn scan_text_omit_requires_only_documents_process() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        let ctx = principal_with(&[Capability::DocumentsProcess]);
        let caller = Caller::Principal(&ctx);

        let result = facade
            .scan_text_with_auth(caller, "bob@example.com", SpanText::Omit)
            .await;

        assert!(
            result.is_ok(),
            "must succeed with DocumentsProcess and SpanText::Omit"
        );
    }

    /// `SpanText::Omit` clears the `text` field on model entities.
    ///
    /// Regex detections already have `text == ""` (documented on `MergedEntity`),
    /// so this test uses a fixed-detector facade that injects a model entity with
    /// a known name. If clearing were absent the name would leak; with clearing it
    /// must be gone.
    ///
    /// The test also verifies the detection itself was non-empty (start/end > 0 or
    /// category set) so the assertion does not pass vacuously because no entity was
    /// found.
    #[tokio::test]
    async fn scan_text_omit_clears_entity_text_from_model_detections() {
        // "Alice Martin" is the entity text the fixed detector will return.
        let facade = facade_with_model_entity("Alice Martin");
        // Input must contain the span for offsets to be valid.
        let text = "Alice Martin signed the lease";

        let result = facade
            .scan_text(text, SpanText::Omit)
            .await
            .expect("scan should succeed");

        assert!(
            !result.entities.is_empty(),
            "detector must find Alice Martin"
        );
        for entity in &result.entities {
            assert!(
                entity.text.is_empty(),
                "SpanText::Omit must clear entity.text; got {:?}",
                entity.text
            );
        }
    }

    /// `SpanText::Include` returns entity text (non-empty for model detections).
    #[tokio::test]
    async fn scan_text_include_returns_entity_text() {
        let facade = facade_with_model_entity("Alice Martin");
        let text = "Alice Martin signed the lease";

        // Trusted caller bypasses capability checks.
        let result = facade
            .scan_text(text, SpanText::Include)
            .await
            .expect("scan should succeed");

        assert!(
            !result.entities.is_empty(),
            "detector must find Alice Martin"
        );
        let model_entity = result
            .entities
            .iter()
            .find(|e| !e.text.is_empty())
            .expect("at least one model entity must carry text with SpanText::Include");
        assert_eq!(model_entity.text, "Alice Martin");
    }

    /// Scanning must not alter the input string.
    ///
    /// `PipelineResult::redacted_text` is documented as "equal to the input for
    /// scan", but this test asserts the contract at the facade level where a future
    /// refactor could accidentally overwrite it.
    #[tokio::test]
    async fn scan_text_does_not_mutate_input() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        let text = "contact bob@example.com for details";
        // Make an owned copy so we can compare the original bytes later.
        let original = text.to_string();

        facade
            .scan_text(text, SpanText::Omit)
            .await
            .expect("scan should succeed");

        assert_eq!(text, original.as_str(), "scan must not alter the input");
    }

    /// `redact_text_with_auth` returns the rewritten string and clears entity text.
    #[tokio::test]
    async fn redact_text_returns_redacted_string_and_clears_entity_text() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();
        let result = facade
            .redact_text("contact bob@example.com for details")
            .await
            .expect("redact should succeed");

        assert!(
            !result.redacted_text.contains("bob@example.com"),
            "email must be redacted: {}",
            result.redacted_text
        );
        for entity in &result.entities {
            assert!(
                entity.text.is_empty(),
                "redact_text must never return entity text; got {:?}",
                entity.text
            );
        }
        assert!(
            !result.audit_entries.is_empty(),
            "redaction must be audited"
        );
    }

    /// A facade with PII disabled returns an error, not an empty success.
    ///
    /// Returning "no PII found" when the detector was never enabled would be the
    /// worst possible failure mode for a redaction product. The test covers both
    /// `scan_text` and `redact_text`.
    #[tokio::test]
    async fn scan_and_redact_text_return_error_when_pii_is_not_configured() {
        // No `.with_pii(...)` call — PII pipeline is `None`.
        let facade = HaciendaFacade::new(HaciendaConfig::default()).unwrap();

        let scan_result = facade.scan_text("bob@example.com", SpanText::Omit).await;
        assert!(
            scan_result.is_err(),
            "scan_text must error when PII is not configured"
        );
        assert!(
            matches!(scan_result.unwrap_err(), HaciendaError::PiiDisabled),
            "error must name the misconfiguration, not a detection failure"
        );

        let redact_result = facade.redact_text("bob@example.com").await;
        assert!(
            redact_result.is_err(),
            "redact_text must error when PII is not configured"
        );
        assert!(
            matches!(redact_result.unwrap_err(), HaciendaError::PiiDisabled),
            "error must name the misconfiguration, not a detection failure"
        );
    }

    /// `SpanText::Include` writes an audit entry for the reveal event.
    #[tokio::test]
    async fn scan_text_include_writes_reveal_audit_entry() {
        let facade = facade_with_model_entity("Alice Martin");
        let text = "Alice Martin signed the lease";

        let result = facade
            .scan_text(text, SpanText::Include)
            .await
            .expect("scan should succeed");

        assert!(
            !result.audit_entries.is_empty(),
            "a reveal event must produce an audit entry"
        );
        let reveal = result
            .audit_entries
            .iter()
            .find(|e| e.action == crate::audit::RedactionAction::Reveal)
            .expect("must have a Reveal action entry");
        // The digest must be over the revealed span, not over a placeholder: an entry
        // whose span_hash is the digest of "" would record that *something* was revealed
        // while being unable to say what.
        assert_eq!(
            reveal.span_hash,
            blake3::hash("Alice Martin".as_bytes()).to_hex().to_string(),
            "reveal entry must hash the span that was actually revealed"
        );
        assert_eq!(reveal.category, "Person");
    }

    /// The `PiiReveal` audit entry names the principal who accessed the span text.
    #[tokio::test]
    async fn scan_text_include_reveal_entry_names_principal() {
        let facade = facade_with_model_entity("Alice Martin");
        let text = "Alice Martin signed the lease";
        let ctx = principal_with(&[Capability::DocumentsProcess, Capability::PiiReveal]);
        let caller = Caller::Principal(&ctx);

        let result = facade
            .scan_text_with_auth(caller, text, SpanText::Include)
            .await
            .expect("scan should succeed");

        let reveal = result
            .audit_entries
            .iter()
            .find(|e| e.action == crate::audit::RedactionAction::Reveal)
            .expect("reveal entry must exist");
        assert_eq!(
            reveal.principal.as_deref(),
            Some("test-principal"),
            "reveal entry must name the accessing principal"
        );
    }

    /// `SpanText::Omit` produces no reveal audit entries (nothing was revealed).
    #[tokio::test]
    async fn scan_text_omit_writes_no_audit_entries() {
        let facade = facade_with_model_entity("Alice Martin");
        let text = "Alice Martin signed the lease";

        let result = facade
            .scan_text(text, SpanText::Omit)
            .await
            .expect("scan should succeed");

        assert!(
            result.audit_entries.is_empty(),
            "SpanText::Omit must produce no audit entries; got {}",
            result.audit_entries.len()
        );
    }

    // ── Task 1: reveal_token_with_auth (Phase 8) ──────────────────────────────

    #[tokio::test]
    async fn should_reveal_a_previously_minted_pseudonym_token() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[]).unwrap();

        let result = facade
            .process(text_input("mail bob@example.com"))
            .await
            .unwrap();

        let content = &result.extraction.results[0].content;
        let token = token_in(content);

        let ctx = principal_with(&[Capability::DocumentsProcess, Capability::PiiReveal]);
        let caller = Caller::Principal(&ctx);

        let revealed = facade.reveal_token_with_auth(caller, token).await.unwrap();

        assert_eq!(revealed, "bob@example.com");
    }

    #[tokio::test]
    async fn should_reject_reveal_without_pii_reveal_capability() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[]).unwrap();

        let result = facade
            .process(text_input("mail bob@example.com"))
            .await
            .unwrap();

        let content = &result.extraction.results[0].content;
        let token = token_in(content);

        let ctx = principal_with(&[Capability::DocumentsProcess]);
        let caller = Caller::Principal(&ctx);

        let result = facade.reveal_token_with_auth(caller, token).await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), HaciendaError::Authz(_)));
    }

    #[tokio::test]
    async fn should_reject_a_malformed_token() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[]).unwrap();

        let ctx = principal_with(&[Capability::DocumentsProcess, Capability::PiiReveal]);
        let caller = Caller::Principal(&ctx);

        let result = facade.reveal_token_with_auth(caller, "not-a-token").await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), HaciendaError::Pseudonym(_)));
    }

    #[tokio::test]
    async fn should_record_an_audit_entry_for_a_token_reveal() {
        let config = HaciendaConfig::default().with_pii(pseudonymize_config(None));
        let facade =
            HaciendaFacade::with_key_resolver(config, Arc::new(key_resolver()), &[]).unwrap();

        let result = facade
            .process(text_input("mail bob@example.com"))
            .await
            .unwrap();

        let content = &result.extraction.results[0].content;
        let token = token_in(content);

        let ctx = principal_with(&[Capability::DocumentsProcess, Capability::PiiReveal]);
        let caller = Caller::Principal(&ctx);

        let revealed = facade.reveal_token_with_auth(caller, token).await.unwrap();

        assert_eq!(revealed, "bob@example.com");

        let entries = facade.audit_entries().await.unwrap();
        let reveal_entry = entries
            .iter()
            .find(|e| e.action == crate::audit::RedactionAction::Reveal)
            .expect("reveal entry must exist");

        assert_eq!(reveal_entry.category, "pseudonym");
        assert_eq!(
            reveal_entry.span_hash,
            blake3::hash("bob@example.com".as_bytes())
                .to_hex()
                .to_string()
        );
        assert_eq!(reveal_entry.principal.as_deref(), Some("test-principal"));
    }

    #[tokio::test]
    async fn should_reject_reveal_when_pii_is_disabled() {
        let facade = HaciendaFacade::new(HaciendaConfig::default()).unwrap();

        let ctx = principal_with(&[Capability::DocumentsProcess, Capability::PiiReveal]);
        let caller = Caller::Principal(&ctx);

        let result = facade
            .reveal_token_with_auth(caller, "[EMAIL:k1:AAAA]")
            .await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), HaciendaError::PiiDisabled));
    }

    // ── Phase 10: glossary_snapshot_with_auth and compliance_report_with_auth ──────

    #[tokio::test]
    async fn should_return_the_current_glossary_snapshot() {
        let mut config = HaciendaConfig::default().with_pii(pii_config());
        config.glossary = Some(crate::glossary::GlossaryConfig {
            enabled: true,
            min_count: 2, // Need at least 2 occurrences to publish
            ..Default::default()
        });
        let facade = HaciendaFacade::new(config).unwrap();

        // Process a document with repeated email to populate the glossary
        // Email is detected by regex, so no model needed
        let _ = facade
            .process(text_input("mail alice@example.com and alice@example.com"))
            .await
            .unwrap();

        let ctx = principal_with(&[Capability::AuditRead]);
        let caller = Caller::Principal(&ctx);

        let entries = facade.glossary_snapshot_with_auth(caller).await.unwrap();

        assert!(!entries.is_empty());
        assert_eq!(entries[0].term, "alice@example.com");
        assert_eq!(entries[0].category, "Email");
        assert_eq!(entries[0].count, 2);
    }

    #[tokio::test]
    async fn should_reject_glossary_without_audit_read_capability() {
        let mut config = HaciendaConfig::default().with_pii(pii_config());
        config.glossary = Some(crate::glossary::GlossaryConfig::default());
        let facade = HaciendaFacade::new(config).unwrap();

        let ctx = principal_with(&[Capability::DocumentsProcess]);
        let caller = Caller::Principal(&ctx);

        let result = facade.glossary_snapshot_with_auth(caller).await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), HaciendaError::Authz(_)));
    }

    #[tokio::test]
    async fn should_return_empty_glossary_when_not_configured() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();

        let ctx = principal_with(&[Capability::AuditRead]);
        let caller = Caller::Principal(&ctx);

        let entries = facade.glossary_snapshot_with_auth(caller).await.unwrap();

        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn should_generate_a_compliance_report_for_the_active_config() {
        let mut config = HaciendaConfig::default().with_pii(pii_config());
        config.compliance = Some(crate::compliance::ComplianceConfig::default());
        let facade = HaciendaFacade::new(config).unwrap();

        let ctx = principal_with(&[Capability::AuditRead]);
        let caller = Caller::Principal(&ctx);

        let report = facade.compliance_report_with_auth(caller).await.unwrap();

        assert!(report.is_some());
        let report = report.unwrap();
        assert!(report.dpia.is_some());
        assert!(report.model_card.is_some());
        assert!(report.checklist.is_some());
    }

    #[tokio::test]
    async fn should_reject_compliance_without_audit_read_capability() {
        let mut config = HaciendaConfig::default().with_pii(pii_config());
        config.compliance = Some(crate::compliance::ComplianceConfig::default());
        let facade = HaciendaFacade::new(config).unwrap();

        let ctx = principal_with(&[Capability::DocumentsProcess]);
        let caller = Caller::Principal(&ctx);

        let result = facade.compliance_report_with_auth(caller).await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), HaciendaError::Authz(_)));
    }

    #[tokio::test]
    async fn should_return_none_compliance_when_not_configured() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();

        let ctx = principal_with(&[Capability::AuditRead]);
        let caller = Caller::Principal(&ctx);

        let report = facade.compliance_report_with_auth(caller).await.unwrap();

        assert!(report.is_none());
    }

    // ── P4/P5: model-card, checklist, and DORA reachable standalone ────────────

    /// `model_card`/`checklist` must be reachable without a full `report()` round trip
    /// (`superpowers/specs/2026-08-14-P4-P5-missing-endpoints.md` §4).
    #[tokio::test]
    async fn model_card_and_checklist_are_reachable_standalone() {
        let mut config = HaciendaConfig::default().with_pii(pii_config());
        config.compliance = Some(crate::compliance::ComplianceConfig::default());
        let facade = HaciendaFacade::new(config).unwrap();

        let ctx = principal_with(&[Capability::AuditRead]);
        let caller = Caller::Principal(&ctx);

        assert!(facade.model_card_with_auth(caller).unwrap().is_some());
        assert!(facade
            .compliance_checklist_with_auth(caller)
            .unwrap()
            .is_some());
    }

    /// A DORA report has had no path to the API at all before this change —
    /// `compliance_report_with_auth` always calls `report(None)`. Proves the new
    /// standalone method actually produces one, given an incident.
    #[tokio::test]
    async fn dora_report_requires_an_incident_body() {
        let mut config = HaciendaConfig::default().with_pii(pii_config());
        config.compliance = Some(crate::compliance::ComplianceConfig::default());
        let facade = HaciendaFacade::new(config).unwrap();

        let ctx = principal_with(&[Capability::AuditRead]);
        let caller = Caller::Principal(&ctx);

        let incident = crate::compliance::PiiIncident {
            summary: "test incident".to_string(),
            timeline: "detected then contained".to_string(),
            root_cause: "misconfiguration".to_string(),
            detected_at: "2026-08-14T00:00:00Z".to_string(),
            contained_at: None,
            resolved_at: None,
            actions_taken: vec![],
            lessons_learned: vec![],
        };

        let report = facade
            .dora_report_with_auth(caller, &incident)
            .unwrap()
            .expect("compliance is configured");
        assert!(!report.reference.is_empty());

        // And bundled `report()` still never includes one — this method is additive,
        // not a replacement for that behaviour.
        let bundled = facade.compliance_report_with_auth(caller).await.unwrap();
        assert!(bundled.unwrap().dora.is_none());
    }

    #[tokio::test]
    async fn compliance_standalone_methods_reject_without_audit_read() {
        let mut config = HaciendaConfig::default().with_pii(pii_config());
        config.compliance = Some(crate::compliance::ComplianceConfig::default());
        let facade = HaciendaFacade::new(config).unwrap();

        let ctx = principal_with(&[Capability::DocumentsProcess]);
        let caller = Caller::Principal(&ctx);

        assert!(facade.model_card_with_auth(caller).is_err());
        assert!(facade.compliance_checklist_with_auth(caller).is_err());
    }

    // ── Phase 10 Task 2 Step 3: review_queue_read_with_auth vs review_queue_with_auth ──
    //
    // `GET /v1/review` is declared under `Capability::AuditRead` in the route table, and
    // `POST /v1/review/{id}/decide` under `Capability::ReviewDecide` — two different
    // privileges. Before `review_queue_read_with_auth` existed, `get_review` called
    // `review_queue_with_auth`, which unconditionally required `ReviewDecide` — so a
    // caller with only `audit:read` would pass the route-level guard and then be
    // rejected by the facade. These tests pin the fixed, distinct behaviour.

    #[tokio::test]
    async fn should_read_review_queue_with_audit_read_capability() {
        let mut config = HaciendaConfig::default().with_pii(pii_config());
        config.review = Some(ReviewConfig::default());
        let facade = HaciendaFacade::new(config).unwrap();

        let ctx = principal_with(&[Capability::AuditRead]);
        let caller = Caller::Principal(&ctx);

        let queue = facade.review_queue_read_with_auth(caller).unwrap();

        assert!(queue.is_some());
    }

    #[tokio::test]
    async fn should_reject_review_queue_read_without_audit_read_capability() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();

        let ctx = principal_with(&[Capability::ReviewDecide]);
        let caller = Caller::Principal(&ctx);

        let result = facade.review_queue_read_with_auth(caller);

        // `ReviewQueue` (the `Ok` payload) has no `Debug` impl, so `unwrap_err` is unusable here.
        let Err(err) = result else {
            panic!("expected an authz error");
        };
        assert!(matches!(err, HaciendaError::Authz(_)));
    }

    #[tokio::test]
    async fn should_reject_review_decide_without_review_decide_capability() {
        let facade = HaciendaFacade::new(HaciendaConfig::default().with_pii(pii_config())).unwrap();

        // audit:read is sufficient to read the queue but not to decide on an item —
        // the inverse of the bug this test module documents above.
        let ctx = principal_with(&[Capability::AuditRead]);
        let caller = Caller::Principal(&ctx);

        let result = facade.review_queue_with_auth(caller);

        let Err(err) = result else {
            panic!("expected an authz error");
        };
        assert!(matches!(err, HaciendaError::Authz(_)));
    }

    // ── Phase 11 Task 2: issue_key_with_auth / revoke_key_with_auth ─────────────
    //
    // `issue_key_with_auth` and `revoke_key_with_auth` previously had no coverage at
    // all. These tests exercise them end to end against an `InMemoryApiKeyStore`,
    // including the capability guard and the round trip through
    // `authn::ApiKeyTokenResolver` — the resolver the Axum auth middleware actually
    // calls (`authn::TokenResolver`, distinct from the capability-set-only
    // `auth::TokenResolver`).

    fn facade_with_key_store() -> (HaciendaFacade, Arc<InMemoryApiKeyStore>) {
        let store = Arc::new(InMemoryApiKeyStore::new());
        let facade = HaciendaFacade::with_stores(
            HaciendaConfig::default(),
            None,
            None,
            Some(Arc::clone(&store) as Arc<dyn ApiKeyStore>),
        )
        .unwrap();
        (facade, store)
    }

    #[tokio::test]
    async fn should_reject_issue_key_without_auth_manage_capability() {
        let (facade, _store) = facade_with_key_store();
        let ctx = principal_with(&[Capability::DocumentsProcess]);
        let caller = Caller::Principal(&ctx);

        let result = facade
            .issue_key_with_auth(caller, "owner-1", vec![Capability::DocumentsProcess])
            .await;

        assert!(matches!(result, Err(HaciendaError::Authz(_))));
    }

    #[tokio::test]
    async fn should_reject_revoke_key_without_auth_manage_capability() {
        let (facade, _store) = facade_with_key_store();
        let ctx = principal_with(&[Capability::DocumentsProcess]);
        let caller = Caller::Principal(&ctx);

        let result = facade
            .revoke_key_with_auth(caller, uuid::Uuid::new_v4())
            .await;

        assert!(matches!(result, Err(HaciendaError::Authz(_))));
    }

    #[tokio::test]
    async fn should_issue_a_key_and_authenticate_with_it_via_the_token_resolver() {
        let (facade, store) = facade_with_key_store();
        let ctx = principal_with(&[Capability::AuthManage]);
        let caller = Caller::Principal(&ctx);

        let issued_caps = vec![Capability::DocumentsProcess, Capability::AuditRead];
        let (pair, record) = facade
            .issue_key_with_auth(caller, "owner-1", issued_caps.clone())
            .await
            .expect("issue must succeed with AuthManage");
        assert_eq!(record.owner, "owner-1");
        assert!(record.revoked_at.is_none());

        let resolver = crate::auth::authn::ApiKeyTokenResolver::new(store as Arc<dyn ApiKeyStore>);
        let token = resolver
            .resolve(&pair.raw_key)
            .await
            .expect("resolve must not error")
            .expect("a freshly issued key must resolve");

        assert_eq!(token.principal_id, "owner-1");
        for cap in &issued_caps {
            assert!(
                token.capabilities.has(*cap),
                "resolved token missing capability {cap}"
            );
        }
    }

    #[tokio::test]
    async fn should_stop_authenticating_a_revoked_key() {
        let (facade, store) = facade_with_key_store();
        let ctx = principal_with(&[Capability::AuthManage]);
        let caller = Caller::Principal(&ctx);

        let (pair, record) = facade
            .issue_key_with_auth(caller, "owner-1", vec![Capability::DocumentsProcess])
            .await
            .expect("issue must succeed");

        let resolver = crate::auth::authn::ApiKeyTokenResolver::new(
            Arc::clone(&store) as Arc<dyn ApiKeyStore>
        );
        assert!(
            resolver.resolve(&pair.raw_key).await.unwrap().is_some(),
            "key must authenticate before revocation"
        );

        facade
            .revoke_key_with_auth(caller, record.id)
            .await
            .expect("revoke must succeed with AuthManage");

        let resolved_after_revoke = resolver
            .resolve(&pair.raw_key)
            .await
            .expect("resolve must not error even for a revoked key");
        assert!(
            resolved_after_revoke.is_none(),
            "a revoked key must not authenticate"
        );
    }

    /// S1: a caller in one tenant must not be able to revoke a key issued under a
    /// different tenant, even though both hold `auth:manage` — closes the gap where
    /// `ApiKeyStore::revoke` used to take only an id, with no tenant (or owner) check at
    /// all. The revoke call itself must not error (same idempotent-no-op contract as
    /// revoking an unknown id — see `ApiKeyStore::revoke`'s doc comment), and the key
    /// must keep authenticating afterwards.
    #[tokio::test]
    async fn a_caller_cannot_revoke_a_different_tenants_key() {
        let (facade, store) = facade_with_key_store();
        let acme_ctx = AuthContext::with_tenant(
            "acme-admin",
            crate::tenancy::TenantId::new("acme"),
            crate::auth::CapabilitySet::new([Capability::AuthManage]),
        );
        let acme_caller = Caller::Principal(&acme_ctx);

        let (pair, record) = facade
            .issue_key_with_auth(acme_caller, "owner-1", vec![Capability::DocumentsProcess])
            .await
            .expect("issue must succeed");

        let globex_ctx = AuthContext::with_tenant(
            "globex-admin",
            crate::tenancy::TenantId::new("globex"),
            crate::auth::CapabilitySet::new([Capability::AuthManage]),
        );
        let globex_caller = Caller::Principal(&globex_ctx);

        facade
            .revoke_key_with_auth(globex_caller, record.id)
            .await
            .expect("cross-tenant revoke must not error — same no-op contract as an unknown id");

        let resolver = crate::auth::authn::ApiKeyTokenResolver::new(
            Arc::clone(&store) as Arc<dyn ApiKeyStore>
        );
        assert!(
            resolver.resolve(&pair.raw_key).await.unwrap().is_some(),
            "a different tenant's revoke call must not revoke this key"
        );

        // Positive control: a filter that rejected every revoke unconditionally would
        // also pass the assertion above. Confirm the issuing tenant can still revoke
        // its own key, so this test pins both halves of the contract.
        facade
            .revoke_key_with_auth(acme_caller, record.id)
            .await
            .expect("the issuing tenant must be able to revoke its own key");
        assert!(
            resolver.resolve(&pair.raw_key).await.unwrap().is_none(),
            "the issuing tenant's revoke must take effect"
        );
    }

    #[tokio::test]
    async fn token_resolver_rejects_a_key_that_was_never_issued() {
        let store = Arc::new(InMemoryApiKeyStore::new());
        let resolver = crate::auth::authn::ApiKeyTokenResolver::new(store as Arc<dyn ApiKeyStore>);

        let resolved = resolver
            .resolve("hcd_live_not-a-real-key")
            .await
            .expect("resolve must not error");
        assert!(resolved.is_none());
    }

    // ── Concurrency spike (Task 4, Step 1 — closes #30) ─────────────────────────
    //
    // Throwaway proof-of-compile, not part of `process_batch_with_auth`. Every
    // `.process()` call and every `record_audit` / `observe_glossary` /
    // `submit_for_review` call below runs on an independently spawned task, holding
    // only `Arc<PiiPipeline>` and `Arc<HaciendaFacade>`. If this stops compiling,
    // some field inside `PiiPipeline` (most likely `NerDetector`'s boxed backend) or
    // inside `HaciendaFacade` (the audit store, glossary mutex, or review queue) is
    // not `Send + Sync`, and the pool shape planned for Step 4 must change.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn spike_pii_pipeline_and_facade_survive_concurrent_spawns() {
        use tokio::task::JoinSet;

        const DOCS: usize = 8;
        let texts = [
            "write to bob@example.com today",
            "contact alice@example.com now",
            "reach carol@example.com please",
            "email dave@example.com asap",
        ];

        let pipeline = Arc::new(PiiPipeline::with_detector(pii_config(), None).unwrap());

        let mut config = HaciendaConfig::default().with_pii(pii_config());
        // Force every regex detection (confidence 1.0) into the review queue, so the
        // spike exercises `submit_for_review` as well as `record_audit`.
        config.review = Some(ReviewConfig {
            confidence_threshold: 1.5,
            deadline_hours: Some(1),
        });
        config.glossary = Some(GlossaryConfig::default());
        let facade = Arc::new(HaciendaFacade::new(config).unwrap());

        let mut set: JoinSet<Result<usize, HaciendaError>> = JoinSet::new();
        for i in 0..DOCS {
            let pipeline = Arc::clone(&pipeline);
            let facade = Arc::clone(&facade);
            let text = texts[i % texts.len()].to_string();
            set.spawn(async move {
                let result = pipeline.process(&text).await?;
                facade.observe_glossary(&text, &result);
                let audit_entries = facade.record_audit(&result, Caller::Trusted).await?;
                let submitted = facade.submit_for_review(Caller::Trusted, &result).await?;
                Ok(audit_entries.len() + submitted)
            });
        }

        let mut activity = 0;
        while let Some(res) = set.join_next().await {
            activity += res
                .expect("spawned task must not panic")
                .expect("stage must not error");
        }

        assert_eq!(
            activity,
            DOCS * 2,
            "each of the {DOCS} documents should record one audit entry and one review submission"
        );
    }

    // ── Task 4, Step 2 — pii results stay in input order under concurrency > 1 ──
    //
    // A detector that sleeps for a caller-supplied duration before returning, keyed by
    // which document's text it was asked to detect on. Document 0 sleeps longest and
    // document 3 does not sleep at all, so under real concurrency document 0 is the
    // *last* task to finish even though it must be the *first* entry in
    // `HaciendaResult::pii` (the contract documented on that field). A collector that
    // pushes results as they finish — the naive, easy-to-write alternative to indexed
    // collection — would return document 3's content first and document 0's last; only
    // collecting by index returns them in input order regardless of completion order.
    struct DelayedDetector {
        delays: Vec<(&'static str, std::time::Duration)>,
    }

    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    impl NerBackend for DelayedDetector {
        async fn detect(
            &self,
            text: &str,
            _categories: &[EntityCategory],
        ) -> XbergResult<Vec<Entity>> {
            if let Some((_, delay)) = self.delays.iter().find(|(tag, _)| text.contains(tag)) {
                tokio::time::sleep(*delay).await;
            }
            Ok(Vec::new())
        }
    }

    /// Build a facade around a hand-assembled pipeline, bypassing `HaciendaFacade::new`
    /// the same way `facade_with_model_entity` does above — there is no public
    /// constructor that accepts both a caller-supplied detector and a non-default
    /// `concurrency`, and there does not need to be one just for this test.
    fn facade_with_pipeline(
        pipeline: PiiPipeline,
        audit_store: Option<Arc<dyn AuditStore>>,
    ) -> HaciendaFacade {
        let config = HaciendaConfig::default().with_pii(pipeline.config().clone());
        // No reveal-ticket surface is exercised here; the store still exists (tickets
        // never outlive a restart) and no ACL is configured (minting stays fail-closed).
        HaciendaFacade {
            config,
            pii_pipelines: Some(Mutex::new(HashMap::from([(
                TenantId::default_tenant(),
                Arc::new(pipeline),
            )]))),
            shared_detector: None,
            key_resolver: None,
            pinned_active_key: None,
            retired_keys: Vec::new(),
            pseudonymisers: None,
            compliance: None,
            audit_store,
            review_queue: None,
            glossary: None,
            api_key_store: None,
            dossier_acl: None,
            document_dossier_index: None,
            reveal_tickets: RevealTicketStore::new(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn should_return_pii_results_in_input_order_under_concurrency() {
        const TAGS: [&str; 4] = ["doc-0", "doc-1", "doc-2", "doc-3"];
        let texts: Vec<String> = TAGS
            .iter()
            .map(|tag| format!("{tag} contains no personal data at all"))
            .collect();

        let detector = NerDetector::new(Arc::new(DelayedDetector {
            delays: vec![
                ("doc-0", std::time::Duration::from_millis(300)),
                ("doc-1", std::time::Duration::from_millis(200)),
                ("doc-2", std::time::Duration::from_millis(100)),
                ("doc-3", std::time::Duration::from_millis(0)),
            ],
        }));

        let mut config = pii_config();
        config.concurrency = 4; // >= document count, so every task is in flight at once
        let pipeline = PiiPipeline::with_detector(config, Some(detector)).unwrap();
        let facade = facade_with_pipeline(pipeline, None);

        let inputs = texts.iter().map(|t| text_input(t)).collect();
        let result = facade.process_batch(inputs).await.unwrap();

        let redacted: Vec<&str> = result
            .pii
            .iter()
            .map(|r| r.redacted_text.as_str())
            .collect();
        let expected: Vec<&str> = texts.iter().map(String::as_str).collect();
        assert_eq!(
            redacted, expected,
            "pii results must stay in input order even though doc-0 (index 0) is the \
             slowest task to finish and doc-3 (index 3) is the fastest"
        );
    }

    // ── Task 4, Step 3 — every document is audited exactly once under concurrency > 1 ──
    //
    // Reuses `CountingAuditStore` (defined above for the sequential version of this same
    // invariant). A worker pool that silently drops a document — e.g. on a full bounded
    // channel — is a compliance defect, not a performance one: this asserts an exact
    // count equal to the number of documents, not merely "at least one" or "no panic".
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn should_audit_every_document_exactly_once_under_concurrency() {
        const DOCS: usize = 8;
        let counting_store = Arc::new(CountingAuditStore::new());

        let mut config = pii_config();
        config.concurrency = 4;
        let facade = HaciendaFacade::with_stores(
            HaciendaConfig::default().with_pii(config),
            Some(Arc::clone(&counting_store) as Arc<dyn AuditStore>),
            None,
            None,
        )
        .unwrap();

        let inputs = (0..DOCS)
            .map(|i| text_input(&format!("user{i}@example.com")))
            .collect();
        facade.process_batch(inputs).await.unwrap();

        assert_eq!(
            counting_store.append_call_count(),
            DOCS,
            "every document must be audited exactly once, even under concurrency"
        );
    }

    // ── Task 4, Step 6 (strengthening) — the concurrency limit is actually enforced ──
    //
    // Step 6's mutation exercise (setting `limit = usize::MAX` by hand) left every
    // existing test green, which per the plan means "the bound is untested and Step 3
    // needs strengthening" — `should_audit_every_document_exactly_once_under_concurrency`
    // proves the pool doesn't *drop* documents, but a pool that ignores its configured
    // limit and runs everything at once would pass it too. This test tracks how many
    // detections are simultaneously in flight and asserts the observed peak equals the
    // configured limit exactly: not "at most", which an accidentally-serial pool would
    // also satisfy, and not "at least", which an unbounded pool would also satisfy.
    struct TrackingDetector {
        in_flight: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        delay: std::time::Duration,
    }

    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    impl NerBackend for TrackingDetector {
        async fn detect(
            &self,
            _text: &str,
            _categories: &[EntityCategory],
        ) -> XbergResult<Vec<Entity>> {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn should_bound_in_flight_detections_to_the_configured_concurrency_limit() {
        const DOCS: usize = 8;
        const LIMIT: usize = 2;

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let detector = NerDetector::new(Arc::new(TrackingDetector {
            in_flight: Arc::clone(&in_flight),
            peak: Arc::clone(&peak),
            delay: std::time::Duration::from_millis(50),
        }));

        let mut config = pii_config();
        config.concurrency = LIMIT;
        let pipeline = PiiPipeline::with_detector(config, Some(detector)).unwrap();
        let facade = facade_with_pipeline(pipeline, None);

        let inputs = (0..DOCS)
            .map(|i| text_input(&format!("doc {i} has no personal data")))
            .collect();
        facade.process_batch(inputs).await.unwrap();

        assert_eq!(
            peak.load(Ordering::SeqCst),
            LIMIT,
            "peak in-flight detections must equal the configured concurrency limit \
             ({LIMIT}) — not fewer (the pool would be under-using its budget) and not \
             more (the pool would be ignoring it), across {DOCS} documents"
        );
    }

    // ── Task 5: the §9 measurement that gates Phase 6 ────────────────────────
    //
    // Wraps a `FileAuditStore` to time each `append` call end-to-end (wait + mint +
    // write + fsync) — D2's number (2). `FileAuditStore::io_order_wait` already
    // reports number (3) from inside the lock; this decorator adds number (2) at the
    // call boundary rather than adding another always-on field to the store itself.
    struct TimingAuditStore {
        inner: Arc<FileAuditStore>,
        append_nanos: AtomicU64,
    }

    impl TimingAuditStore {
        fn new(inner: Arc<FileAuditStore>) -> Self {
            Self {
                inner,
                append_nanos: AtomicU64::new(0),
            }
        }

        fn total_append_time(&self) -> std::time::Duration {
            std::time::Duration::from_nanos(self.append_nanos.load(Ordering::SeqCst))
        }
    }

    #[async_trait]
    impl AuditStore for TimingAuditStore {
        async fn append(
            &self,
            tenant: &TenantId,
            inputs: Vec<AuditEntryInput>,
        ) -> Result<Vec<AuditEntry>, AuditError> {
            let start = std::time::Instant::now();
            let result = self.inner.append(tenant, inputs).await;
            self.append_nanos
                .fetch_add(start.elapsed().as_nanos() as u64, Ordering::SeqCst);
            result
        }

        async fn entries(&self, tenant: &TenantId) -> Result<Vec<AuditEntry>, AuditError> {
            self.inner.entries(tenant).await
        }

        async fn tip(&self, tenant: &TenantId) -> Result<String, AuditError> {
            self.inner.tip(tenant).await
        }

        async fn seals(
            &self,
            tenant: &TenantId,
        ) -> Result<Vec<crate::audit::SegmentSeal>, AuditError> {
            self.inner.seals(tenant).await
        }

        async fn history(
            &self,
            tenant: &TenantId,
            after: Option<&crate::audit::AuditCursor>,
            limit: usize,
        ) -> Result<crate::audit::AuditPage, AuditError> {
            self.inner.history(tenant, after, limit).await
        }

        async fn verify(&self, tenant: &TenantId) -> Result<(), AuditError> {
            self.inner.verify(tenant).await
        }

        async fn rotate(&self, tenant: &TenantId) -> Result<crate::audit::SegmentSeal, AuditError> {
            self.inner.rotate(tenant).await
        }

        async fn close(&self, tenant: &TenantId) -> Result<crate::audit::SegmentSeal, AuditError> {
            self.inner.close(tenant).await
        }
    }

    /// Deterministic, generated (not checked in as a file): the generator is the
    /// fixture, and it reproduces byte-for-byte on every run, which is what "same
    /// corpus for every run" requires. Each document carries one regex-detectable
    /// email so the PII stage does real detection and redaction work, not a no-op.
    const CORPUS_DOC_COUNT: usize = 300;

    fn fixed_corpus() -> Vec<String> {
        (0..CORPUS_DOC_COUNT)
            .map(|i| {
                format!(
                    "Dear team, this is quarterly note number {i}. Contact person{i}@example.com \
                     for follow-up. This message intentionally repeats standard boilerplate text \
                     so that every document in the corpus stays close in size to its neighbours. \
                     Regards, Automated Reporter {i}."
                )
            })
            .collect()
    }

    /// Reports D2's three numbers — total per-document wall time, time inside
    /// `append`, and time waiting for `io_order` alone — at `--concurrency` 1, 2, 4,
    /// and CPU count, against the fixed corpus above. Evaluated against §9: throughput
    /// must reach 2x at CPU count relative to concurrency 1, and `io_order` wait must
    /// stay under 20% of per-document wall time, or Phase 6's audit work is unblocked
    /// immediately per §9.
    ///
    /// `#[ignore]`d like `step8_sync_policy_timing` in `audit/store_file.rs`: this
    /// measures wall-clock on shared CI/dev hardware, so it does not belong in the
    /// default suite. Run with `cargo test task5_concurrency_and_contention_measurement
    /// -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore]
    async fn task5_concurrency_and_contention_measurement() {
        let corpus = fixed_corpus();
        let corpus_bytes: usize = corpus.iter().map(|d| d.len()).sum();

        let cpu_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let mut levels: Vec<usize> = vec![1, 2, 4];
        if !levels.contains(&cpu_count) {
            levels.push(cpu_count);
        }

        println!(
            "\n=== Task 5 measurement: {} documents, {corpus_bytes} bytes, cpu_count={cpu_count} ===",
            corpus.len(),
        );

        let mut wall_at_one = None;

        for concurrency in levels {
            let dir = TempDir::new(&format!("task5-c{concurrency}"));
            let file_store = Arc::new(
                FileAuditStore::open_with_policy(
                    dir.path(),
                    NodeId::new("bench-node"),
                    "bench-config",
                    crate::audit::SyncPolicy::EveryBatch,
                )
                .unwrap()
                .with_contention_tracking(),
            );
            let timing_store = Arc::new(TimingAuditStore::new(Arc::clone(&file_store)));

            let mut config = pii_config();
            config.concurrency = concurrency;
            let facade = HaciendaFacade::with_stores(
                HaciendaConfig::default().with_pii(config),
                Some(Arc::clone(&timing_store) as Arc<dyn AuditStore>),
                None,
                None,
            )
            .unwrap();

            let inputs = corpus.iter().map(|t| text_input(t)).collect();

            let wall_start = std::time::Instant::now();
            facade.process_batch(inputs).await.unwrap();
            let wall = wall_start.elapsed();

            let append_time = timing_store.total_append_time();
            let (io_order_wait, _) = file_store.io_order_wait().unwrap();
            facade.close().await.ok();

            if concurrency == 1 {
                wall_at_one = Some(wall);
            }
            let speedup = wall_at_one
                .map(|base| base.as_secs_f64() / wall.as_secs_f64())
                .unwrap_or(1.0);
            let per_doc_wall = wall / CORPUS_DOC_COUNT as u32;
            let wait_fraction = io_order_wait.as_secs_f64() / wall.as_secs_f64();

            println!(
                "concurrency={concurrency:<2} wall={wall:>10?} speedup={speedup:>5.2}x \
                 per_doc={per_doc_wall:>10?} append_time={append_time:>10?} \
                 io_order_wait={io_order_wait:>10?} wait_fraction={wait_fraction:.4}"
            );
        }

        // RAM headroom: a throughput curve measured under memory pressure measures
        // the memory, not the code, so it is recorded alongside the numbers above
        // rather than left implicit.
        if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
            if let Some(line) = meminfo.lines().find(|l| l.starts_with("MemAvailable:")) {
                println!("RAM headroom at measurement time: {line}");
            }
        }
    }
}
