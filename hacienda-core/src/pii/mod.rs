//! PII detection: deterministic patterns, a statistical NER backend, and the merge
//! step that reconciles them.
//!
//! The two detectors are deliberately independent. [`engine::RegexEngine`] finds spans
//! with a fixed, auditable pattern set; [`ner::NerDetector`] delegates inference to an
//! `xberg` backend. [`merge::merge_entities`] resolves their overlaps, and
//! [`pipeline::PiiPipeline`] runs the whole sequence including redaction.

pub mod config;
pub mod context;
pub mod engine;
pub mod merge;
pub mod ner;
pub mod patterns;
pub mod pipeline;
pub mod types;
pub mod validators;

pub use config::{CliOverrides, ModelConfig, PipelineConfig, VerticalConfig};
pub use engine::RegexEngine;
pub use merge::{merge_entities, MergedEntity};
pub use ner::{NerDetector, NerRuntimeState};
pub use patterns::builtin_patterns;
pub use pipeline::{PiiPipeline, PipelineMetrics, PipelineResult};
pub use types::{
    EntitySource, MergeConfig, MergePriority, ModelEntity, PatternMeta, PiiCategory, RegexEntity,
};

use thiserror::Error;

/// Every way the detection pipeline can fail.
#[derive(Debug, Error)]
pub enum PiiError {
    /// A detection pattern did not compile. Carries the category so a bad
    /// caller-supplied pattern can be identified without re-running the set.
    #[error("pattern for category '{category}' failed to compile")]
    Pattern {
        category: String,
        #[source]
        source: regex::Error,
    },

    /// The NER backend failed to load or to run.
    ///
    /// Boxed because `xberg::XbergError` is large relative to the other variants.
    #[error("{message}")]
    Ner {
        message: String,
        #[source]
        source: Box<xberg::XbergError>,
    },

    /// The configuration asks for a model the build cannot provide.
    ///
    /// Loading a model is feature-gated, so a config that enables one is a hard
    /// error rather than a silent downgrade to regex-only detection — under-detecting
    /// PII without saying so is the worst possible failure mode here.
    #[error("model backend unavailable: {0}")]
    ModelUnavailable(String),

    /// A pinned model was selected but its local files do not match the
    /// registry's SHA-256 digests. Refused before any bytes reach the backend.
    #[error("model asset integrity check failed for '{model_id}'")]
    ModelIntegrity {
        model_id: String,
        // Boxed so `PiiError` (and therefore `HaciendaError`) stays small enough
        // for the `result_large_err` lint.
        #[source]
        source: Box<hacienda_model_assets::ModelAssetsError>,
    },

    #[error("reading configuration from {path}")]
    ConfigIo {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("parsing configuration from {path}")]
    ConfigParse {
        path: String,
        #[source]
        source: toml::de::Error,
    },

    #[error(transparent)]
    Redaction(#[from] crate::redaction::RedactionError),

    /// A configured entity label is unusable under
    /// [`RedactionMode::Pseudonymize`](crate::redaction::RedactionMode::Pseudonymize).
    ///
    /// The label is part of the pseudonym token format (`[CATEGORY:key_id:body]`). Any
    /// label containing `[`, `:`, or `]` cannot be encoded without producing a token that
    /// cannot be parsed back. Rejecting at construction time surfaces the misconfiguration
    /// immediately rather than failing mid-batch when the label is first encountered.
    #[error(
        "entity label '{label}' cannot be used with Pseudonymize mode: {reason} \
         (labels must not contain '[', ':', or ']')"
    )]
    InvalidEntityLabel { label: String, reason: String },

    /// A configured [`config::VerticalConfig`] is malformed: an empty id, an empty
    /// label set, an empty or delimiter-containing label, or a duplicate label.
    ///
    /// Checked unconditionally in [`pipeline::PiiPipeline::assemble`] — in every build
    /// profile, including regex-only and wasm — rather than only when a model is
    /// actually loaded. See
    /// `superpowers/plans/2026-07-31-vertical-model-specialisation-implementation.md`
    /// Task 2.2 for why: validating inside `load_detector` would silently accept a
    /// malformed vertical everywhere that function is not reached.
    #[error("vertical '{id}' is invalid: {reason}")]
    InvalidVertical { id: String, reason: String },

    /// A caller-supplied [`crate::pii::types::ModelEntity`] (the
    /// `process_with_model_entities`/`scan_with_model_entities` bypass, used when a caller
    /// has already run NER inference itself — e.g. the entity-glossary pass) failed
    /// validation. These entities are never re-run through the NER detector, so a
    /// reversed, out-of-bounds, or non-UTF-8-boundary span would otherwise reach
    /// `RedactionEngine::redact`, which skips invalid spans silently rather than erroring
    /// — meaning `redacted_text` could come back with that PII span left unredacted and
    /// no indication anything was wrong.
    #[error("invalid model entity at [{start}, {end}): {reason}")]
    InvalidModelEntity {
        start: u32,
        end: u32,
        reason: String,
    },

    /// The document-level regex scan panicked on a blocking worker. Treated as
    /// an error rather than as an empty result: silently dropping every span
    /// would look like a successful redaction of clean text.
    #[error(
        "regex scan failed for {input_bytes}-byte input: {message}; retry the scan and inspect worker diagnostics if it fails again"
    )]
    RegexScan {
        input_bytes: usize,
        message: String,
        /// Boxed so the enum stays WASM-compatible: `tokio` is a native-only
        /// dependency, but the originating `JoinError` is kept as a source.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}
