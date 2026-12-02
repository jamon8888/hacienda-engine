//! PII detection, redaction, audit, review, glossary, and compliance for documents.
//!
//! The pipeline is deterministic patterns plus an optional statistical NER backend,
//! merged into one non-overlapping span list, redacted, and recorded in a
//! tamper-evident hash chain that stores digests rather than the spans themselves.
//!
//! Document extraction and inference both come from `xberg`, which this crate consumes
//! as a facade and never modifies.
//!
//! # Example
//!
//! ```no_run
//! use hacienda_core::{HaciendaConfig, HaciendaFacade};
//! use hacienda_core::pii::PipelineConfig;
//! use xberg::ExtractInput;
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let config = HaciendaConfig::default().with_pii(PipelineConfig::default());
//! let facade = HaciendaFacade::new(config)?;
//!
//! let result = facade.process(ExtractInput::from_uri("contract.pdf")).await?;
//! // `content` is already redacted; the raw text never left the call.
//! println!("{}", result.extraction.results[0].content);
//! facade.verify_audit().await?;
//! # Ok(())
//! # }
//! ```

pub mod audit;
pub mod capabilities;
pub mod editor_projection;
#[cfg(not(target_arch = "wasm32"))]
pub mod xberg_surface;
// Everything below is server/native-only: `auth` pulls in axum, `facade`/`config`/`error`
// bind the whole crate (review queue, compliance reports, the file-backed audit store)
// together, and `compliance`, `glossary`, `jobs`, `review` are unused by browser-side PII
// detection and redaction (see Track L of the 2026-07-30 hacienda program plan). WASM
// builds get `pii`, `redaction`, and `audit` (its `store_file`/`sink`/`export`
// submodules stay native-only — see `audit/mod.rs` — but the in-memory `AuditStore` and
// hash chain are wasm32-safe as of Track L3).
#[cfg(not(target_arch = "wasm32"))]
pub mod auth;
#[cfg(not(target_arch = "wasm32"))]
pub mod compliance;
#[cfg(not(target_arch = "wasm32"))]
pub mod config;
#[cfg(not(target_arch = "wasm32"))]
pub mod error;
#[cfg(not(target_arch = "wasm32"))]
pub mod facade;
#[cfg(not(target_arch = "wasm32"))]
pub mod glossary;
#[cfg(all(feature = "jobs", not(target_arch = "wasm32")))]
pub mod jobs;
pub mod pii;
pub mod redaction;
#[cfg(not(target_arch = "wasm32"))]
pub mod reveal_ticket;
#[cfg(not(target_arch = "wasm32"))]
pub mod review;
#[cfg(all(any(feature = "postgres", feature = "s3"), not(target_arch = "wasm32")))]
pub mod store;
// Not native-only despite living near `auth`/`facade`: `tenancy`'s types are plain
// `String` newtypes plus serde, and `redaction::pseudonym` — wasm-safe, see above — takes
// a `TenantCtx` parameter on `KeyResolver`/`Pseudonymiser` (S1). Gating this behind
// `not(target_arch = "wasm32")` would make the browser build's own `Pseudonymiser::new`
// call site (`crates/hacienda-wasm/src/lib.rs`) uncompilable.
pub mod tenancy;

// These globs expose the binding API at the facade root; some nested modules have
// identical names, so the compiler's ambiguity warning is expected here.
#[allow(ambiguous_glob_reexports)]
pub use audit::*;
#[cfg(not(target_arch = "wasm32"))]
#[allow(ambiguous_glob_reexports)]
pub use auth::*;
pub use capabilities::*;
#[cfg(not(target_arch = "wasm32"))]
#[allow(ambiguous_glob_reexports)]
pub use compliance::*;
pub use editor_projection::*;
#[cfg(not(target_arch = "wasm32"))]
#[allow(ambiguous_glob_reexports)]
pub use glossary::*;
#[cfg(all(feature = "jobs", not(target_arch = "wasm32")))]
#[allow(ambiguous_glob_reexports)]
pub use jobs::*;
#[allow(ambiguous_glob_reexports)]
pub use pii::*;
pub use redaction::pseudonym::TenantPseudonymiserRegistry;
#[allow(ambiguous_glob_reexports)]
pub use redaction::*;
#[cfg(not(target_arch = "wasm32"))]
#[allow(ambiguous_glob_reexports)]
pub use reveal_ticket::*;
#[cfg(not(target_arch = "wasm32"))]
#[allow(ambiguous_glob_reexports)]
pub use review::*;
pub use tenancy::*;
#[cfg(not(target_arch = "wasm32"))]
pub use xberg_surface::*;

#[cfg(not(target_arch = "wasm32"))]
pub use auth::{AuthContext, AuthzError, Caller, Capability, CapabilitySet};
#[cfg(not(target_arch = "wasm32"))]
pub use config::HaciendaConfig;
#[cfg(not(target_arch = "wasm32"))]
pub use error::HaciendaError;
#[cfg(not(target_arch = "wasm32"))]
pub use facade::{
    HaciendaFacade, HaciendaMetadata, HaciendaResult, SpanText, TextRedactResult, TextScanResult,
};
#[cfg(not(target_arch = "wasm32"))]
pub use hacienda_installation::{
    resolve_installation, resolve_installation_from_environment, InstallationConfig,
    InstallationContext, InstallationResolutionError, INSTALLATION_CONFIG_ENV,
};
#[cfg(not(target_arch = "wasm32"))]
pub use reveal_ticket::{
    DossierAcl, InMemoryDossierAcl, RevealTicket, RevealTicketError, RevealTicketRequest,
    RevealTicketStatus, RevealTicketStore,
};
pub use tenancy::{ActorId, ProjectId, TenantCtx, TenantId};
