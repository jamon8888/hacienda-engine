//! Command implementations for the hacienda CLI.

use crate::cli::{
    AuditExportArgs, AuditExportFormat, AuditListArgs, AuditStoreArgs, AuditVerifyArgs,
    CacheCommand, CapabilitiesArgs, CompletionsArgs, ComplianceDoraArgs, ComplianceFormatArgs,
    ComplianceReportArgs, ConcurrencyArgs, ExtractArgs, Format, FormatsArgs, LegalArgs,
    LegalCommand, LegalDeepResearchArgs, LegalDeepResearchCommand, LegalDeepResearchSubmitArgs,
    LegalFetchArgs, LegalMcpArgs, LegalMonitorArgs, LegalMonitorCommand, LegalMonitorCreateArgs,
    LegalMonitorEventsArgs, LegalMonitorIdArgs, LegalSearchArgs, LegalSourceArg, LegalTaskArgs,
    MimeArgs, RevealArgs, ReviewAssignArgs, ReviewDecideArgs, ReviewDecisionArg, ReviewListArgs,
    ReviewShowArgs, ReviewStatsArgs, ReviewStatusArg, ReviewStoreArgs, ScanArgs, ServeArgs,
};
use crate::config::load_config;
use anyhow::{Context, Result};
use clap::CommandFactory;
use hacienda::audit::{
    export_json, verify_entries, AuditChain, AuditEntry, AuditStore, ExportFormat, FileAuditStore,
    NodeId, GENESIS_HASH,
};
use hacienda::compliance::{
    ChecklistItem, ComplianceChecklist, ComplianceGenerator, ComplianceReport, DoraReport,
    DpiaDocument, ModelCard, PiiIncident,
};
use hacienda::review::{
    FileReviewStore, ReviewConfig, ReviewDecision, ReviewQueue, ReviewQueueItem, ReviewStatus,
    ReviewStore as _,
};
use hacienda::{HaciendaConfig, HaciendaError, HaciendaFacade, HaciendaResult};
use hacienda_api::{
    AnthropicMessagesProvider, ApiLimits, ApiState, ClaudeMessagesProvider,
    CodexResponsesHttpClientProvider,
};
use hacienda_core::auth::authn::AuthConfig;
use hacienda_core::auth::{AuthState, Caller};
use hacienda_core::jobs::InMemoryJobStore;
use hacienda_core::pii::PipelineConfig;
use hacienda_core::redaction::{EnvKeyResolver, RedactionMode};
use hacienda_legal::{
    LegalDeepResearchRequest, LegalError, LegalFetchRequest, LegalFetchResponse,
    LegalMonitorEventsResponse, LegalMonitorRequest, LegalMonitorResponse, LegalResearchClient,
    LegalSearchRequest, LegalSearchResponse, LegalSource, LegalTaskResultResponse,
    LegalTaskRunResponse,
};
use hacienda_rag::{InMemoryGraphStore, InMemoryVectorStore};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::task;
use xberg::ExtractInput;

const ANTHROPIC_MESSAGES_API_KEY_ENV: &str = "HACIENDA_ANTHROPIC_MESSAGES_API_KEY";
const ANTHROPIC_MESSAGES_ENDPOINT_ENV: &str = "HACIENDA_ANTHROPIC_MESSAGES_ENDPOINT";
const DEFAULT_ANTHROPIC_MESSAGES_ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const RAG_LLM_BASE_URL_ENV: &str = "HACIENDA_RAG_LLM_BASE_URL";
/// Local gateway bearer secret. Codex sends it in `X-Hacienda-Gateway-Token`;
/// `Authorization` is reserved for the user's ChatGPT credential and is
/// forwarded to the official upstream by the gateway.
const LOCAL_GATEWAY_SECRET_ENV: &str = "HACIENDA_GATEWAY_TOKEN";

/// The local gateway secret must exist when the Codex surface is enabled and
/// be long enough to be a real secret. No inference credential is configured
/// server-side any more. Pure function so startup validation is testable.
fn validate_local_gateway_secret(secret: Option<&str>, required: bool) -> Result<()> {
    match secret {
        Some(secret) if secret.len() >= 16 => Ok(()),
        Some(_) => anyhow::bail!("{LOCAL_GATEWAY_SECRET_ENV} must be at least 16 characters long"),
        None if required => anyhow::bail!(
            "{LOCAL_GATEWAY_SECRET_ENV} must be set when the Codex gateway or viewer is enabled"
        ),
        None => Ok(()),
    }
}
const LEGAL_RESEARCH_ENABLED_ENV: &str = "HACIENDA_LEGAL_RESEARCH_ENABLED";

fn parse_concurrency(args: &ConcurrencyArgs) -> usize {
    args.concurrency.unwrap_or_else(num_cpus::get)
}

/// Build a facade, wiring a pseudonym key resolver only when the effective redaction mode
/// needs one.
///
/// `Pseudonymiser::new` resolves the active key eagerly, so calling `with_key_resolver`
/// unconditionally would fail every run on a host with no `HACIENDA_PSEUDONYM_ACTIVE_KEY`
/// set — not just pseudonymize runs. Conditioning on the mode keeps every other mode exactly
/// as tolerant of a missing key as it already was. There is no CLI/config surface for
/// retired keys today, so `retired` is always empty.
fn build_facade(config: HaciendaConfig) -> Result<HaciendaFacade, hacienda::HaciendaError> {
    let needs_pseudonymiser = config
        .pii
        .as_ref()
        .is_some_and(|p| p.redaction.mode == RedactionMode::Pseudonymize);
    if needs_pseudonymiser {
        HaciendaFacade::with_key_resolver(config, Arc::new(EnvKeyResolver::new()), &[])
    } else {
        HaciendaFacade::new(config)
    }
}

struct AnthropicMessagesConfig {
    endpoint: String,
    api_key: String,
}

/// Parse the optional environment configuration for the TeamOnPremise provider.
///
/// The endpoint is only meaningful when an API key is configured: an endpoint by
/// itself is an incomplete configuration, while a key without an endpoint uses the
/// Anthropic default. This function accepts values instead of reading the process
/// environment so its validation can be tested without changing global state.
fn parse_anthropic_messages_config(
    api_key: Option<&str>,
    endpoint: Option<&str>,
) -> Result<Option<AnthropicMessagesConfig>> {
    match (api_key, endpoint) {
        (None, None) => Ok(None),
        (None, Some(_)) => anyhow::bail!("invalid Anthropic Messages gateway configuration"),
        (Some(api_key), endpoint) if api_key.trim().is_empty() => {
            let _ = endpoint;
            anyhow::bail!("invalid Anthropic Messages gateway configuration")
        }
        (Some(api_key), endpoint) => {
            let endpoint = endpoint.unwrap_or(DEFAULT_ANTHROPIC_MESSAGES_ENDPOINT);
            if endpoint.trim().is_empty() {
                anyhow::bail!("invalid Anthropic Messages gateway configuration");
            }
            Ok(Some(AnthropicMessagesConfig {
                endpoint: endpoint.to_owned(),
                api_key: api_key.to_owned(),
            }))
        }
    }
}

fn read_optional_env(name: &str) -> Result<Option<String>> {
    std::env::var_os(name)
        .map(|value| {
            value
                .into_string()
                .map(Some)
                .map_err(|_| anyhow::anyhow!("invalid Anthropic Messages gateway configuration"))
        })
        .transpose()
        .map(|value| value.flatten())
}

async fn build_anthropic_messages_provider() -> Result<Option<Arc<dyn ClaudeMessagesProvider>>> {
    let api_key = read_optional_env(ANTHROPIC_MESSAGES_API_KEY_ENV)?;
    let endpoint = read_optional_env(ANTHROPIC_MESSAGES_ENDPOINT_ENV)?;
    let Some(config) = parse_anthropic_messages_config(api_key.as_deref(), endpoint.as_deref())?
    else {
        return Ok(None);
    };

    Ok(Some(build_anthropic_messages_provider_from_config(config).await?))
}

async fn build_anthropic_messages_provider_from_config(
    config: AnthropicMessagesConfig,
) -> Result<Arc<dyn ClaudeMessagesProvider>> {
    let provider = task::spawn_blocking(move || {
        AnthropicMessagesProvider::with_reqwest(config.endpoint, config.api_key)
            .map_err(|_| anyhow::anyhow!("invalid Anthropic Messages gateway configuration"))
    })
    .await
    .context("constructing Anthropic Messages provider")??;
    Ok(Arc::new(provider))
}

/// Close `facade`'s stores after `result`, regardless of whether `result` is `Ok`.
///
/// Phase 1 made `HaciendaFacade::close` recommended rather than required — skipping it
/// only costs the next process an extra recovery step. A CLI process that always exits
/// after one command is exactly the case where that recovery step is paid on every run
/// rather than occasionally, so every path out of `run_scan`/`run_extract` that has a
/// constructed facade closes it, error paths included.
///
/// A prior error from `result` takes priority: it is what the user asked about. A close
/// failure that follows a prior error is logged rather than returned, so a
/// close-time-only problem does not shadow the original failure.
async fn close_after<T>(facade: &HaciendaFacade, result: Result<T>) -> Result<T> {
    match facade.close().await {
        Ok(()) => result,
        Err(close_err) if result.is_ok() => Err(close_err).context("closing the audit store"),
        Err(close_err) => {
            tracing::warn!(
                error = %close_err,
                "failed to close the audit store while handling a prior error"
            );
            result
        }
    }
}

/// Run `hacienda pii reveal <token>`.
pub async fn run_pii_reveal(
    args: RevealArgs,
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let config = load_config(config_path, config_json, None, None)?;
    let facade = Arc::new(
        HaciendaFacade::with_key_resolver(config, Arc::new(EnvKeyResolver::new()), &[])
            .context("no pseudonym key is configured for this process")?,
    );

    let result = run_pii_reveal_inner(&args, &facade).await;
    close_after(&facade, result).await
}

async fn run_pii_reveal_inner(args: &RevealArgs, facade: &HaciendaFacade) -> Result<()> {
    // Collapsed, mirroring `hacienda-api/src/error.rs`'s `PseudonymError` mapping: never
    // let the specific variant (malformed token vs. wrong key vs. unknown key id) reach
    // stderr — a caller probing a token must not learn which guess was closer.
    let plaintext = match facade
        .reveal_token_with_auth(Caller::Trusted, &args.token)
        .await
    {
        Ok(text) => text,
        Err(HaciendaError::Pseudonym(_) | HaciendaError::PiiDisabled) => {
            anyhow::bail!("invalid pseudonym token");
        }
        Err(other) => return Err(other.into()),
    };
    let tip = facade.audit_tip().await?;

    match args.format {
        Format::Json => {
            let json = serde_json::to_string_pretty(&serde_json::json!({
                "plaintext": plaintext,
                "audit_chain_tip": tip,
            }))?;
            println!("{json}");
        }
        Format::Text => {
            println!("{plaintext}");
            if let Some(tip) = tip {
                println!("audit_chain_tip: {tip}");
            }
        }
    }
    Ok(())
}

/// Run `hacienda audit verify <dir>`.
///
/// Pure file I/O — no facade, key resolver, or store involved, so there is nothing for
/// `close_after` to close. Verifies the flat `audit.json` export `--audit-out` writes; see
/// `AuditCommand::Verify`'s doc comment for why this is not the segmented `FileAuditStore`
/// format.
pub async fn run_audit_verify(args: AuditVerifyArgs) -> Result<()> {
    let path = args.dir.join("audit.json");
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let entries: Vec<AuditEntry> = serde_json::from_slice(&bytes)
        .with_context(|| format!("{} is not a valid audit entry array", path.display()))?;

    verify_entries(&entries).context("the audit chain does not verify")?;

    let tip = entries
        .last()
        .map(|e| e.chain_hash.clone())
        .unwrap_or_else(|| GENESIS_HASH.to_string());

    match args.format {
        Format::Json => {
            let json = serde_json::to_string_pretty(&serde_json::json!({
                "valid": true,
                "audit_chain_tip": tip,
            }))?;
            println!("{json}");
        }
        Format::Text => {
            println!("audit chain OK ({} entries), tip: {tip}", entries.len());
        }
    }
    Ok(())
}

/// Open a `FileAuditStore` at `<store.dir>/<store.node>/` and wrap it in a facade with
/// every other subsystem switched off.
///
/// Reuses [`HaciendaFacade::audit_history_with_auth`]/[`HaciendaFacade::audit_export_with_auth`]
/// rather than re-implementing their paging and cross-segment chain reconstruction here —
/// the same "don't reimplement, call what's there" rule `write_audit_chain` already
/// follows for `--audit-out`. `Caller::Trusted` throughout `run_audit_list`/`run_audit_export`
/// is the same precedent `pii reveal`'s doc comment establishes: the CLI is in-process, so
/// the process boundary is the trust boundary, and there is no remote caller to
/// authenticate.
fn open_audit_facade(store: &AuditStoreArgs) -> Result<HaciendaFacade> {
    let node = NodeId::new(store.node.clone());
    let file_store = FileAuditStore::open(&store.dir, node, store.config_hash.clone())
        .with_context(|| format!("opening the audit store at {}", store.dir.display()))?;
    HaciendaFacade::with_stores(
        HaciendaConfig::default(),
        Some(Arc::new(file_store) as Arc<dyn AuditStore>),
        None,
        None,
    )
    .context("building a facade around the opened audit store")
}

/// Run `hacienda audit list <dir> --node <id>`.
pub async fn run_audit_list(args: AuditListArgs) -> Result<()> {
    let facade = open_audit_facade(&args.store)?;
    let result = run_audit_list_inner(&args, &facade).await;
    close_after(&facade, result).await
}

async fn run_audit_list_inner(args: &AuditListArgs, facade: &HaciendaFacade) -> Result<()> {
    let page = facade
        .audit_history_with_auth(Caller::Trusted, args.after.as_ref(), args.limit)
        .await?
        .context(
            "audit history is unavailable: the facade built around this store has no audit \
             store configured (this should not happen — open_audit_facade always passes one)",
        )?;

    match args.format {
        Format::Json => {
            let json = serde_json::to_string_pretty(&serde_json::json!({
                "entries": page.entries,
                "next": page.next.as_ref().map(|c| c.to_string()),
            }))?;
            println!("{json}");
        }
        Format::Text => {
            if page.entries.is_empty() {
                println!("(no entries on this page)");
            }
            for entry in &page.entries {
                println!(
                    "{}  [{}]  action={}  span_hash={}  chain_hash={}",
                    entry.timestamp,
                    entry.category,
                    entry.action,
                    entry.span_hash,
                    entry.chain_hash
                );
            }
            match &page.next {
                Some(next) => println!("next: {next}"),
                None => println!("(end of history)"),
            }
        }
    }
    Ok(())
}

/// Run `hacienda audit export <dir> --node <id> --out <file>`.
pub async fn run_audit_export(args: AuditExportArgs) -> Result<()> {
    let facade = open_audit_facade(&args.store)?;
    let result = run_audit_export_inner(&args, &facade).await;
    close_after(&facade, result).await
}

async fn run_audit_export_inner(args: &AuditExportArgs, facade: &HaciendaFacade) -> Result<()> {
    let format = match args.format {
        AuditExportFormat::Json => ExportFormat::Json,
        AuditExportFormat::Csv => ExportFormat::Csv,
        AuditExportFormat::JsonLines => ExportFormat::JsonLines,
    };

    let bytes = facade
        .audit_export_with_auth(Caller::Trusted, format)
        .await?
        .context(
            "audit export is unavailable: the facade built around this store has no audit \
             store configured (this should not happen — open_audit_facade always passes one)",
        )?;

    std::fs::write(&args.out, &bytes)
        .with_context(|| format!("writing audit export to {}", args.out.display()))?;
    eprintln!(
        "hacienda: wrote {} bytes to {}",
        bytes.len(),
        args.out.display()
    );
    Ok(())
}

/// Run `hacienda config show`
pub async fn run_config_show(
    format: Format,
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let config = load_config(config_path, config_json, None, None)?;

    match format {
        Format::Json => {
            let json = serde_json::to_string_pretty(&config)?;
            println!("{json}");
        }
        Format::Text => {
            print_config_text(&config);
        }
    }
    Ok(())
}

/// Run the capability preflight without constructing a facade or reading documents.
pub fn run_capabilities(args: CapabilitiesArgs) -> Result<()> {
    let report = hacienda_core::capabilities::report(
        env!("CARGO_PKG_VERSION").into(),
        cfg!(feature = "rag-embeddings"),
        hacienda_core::capabilities::cached_onnx_runtime_status(),
        false,
        // This preflight deliberately builds no facade, so it has no detector to
        // report; it must not claim another surface's model is loaded here.
        hacienda_core::pii::NerRuntimeState::unavailable(),
    );

    match args.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        Format::Text => {
            println!("hacienda capabilities");
            println!("version = {}", report.version);
            println!("embedding_mode = {}", report.embedding_mode);
            println!(
                "onnx_runtime = compiled:{} runtime_ready:{}",
                report.onnx_runtime.compiled, report.onnx_runtime.runtime_ready
            );
            for capability in report.capabilities {
                println!(
                    "{} = compiled:{} runtime_ready:{}{}",
                    capability.name,
                    capability.compiled,
                    capability.runtime_ready,
                    capability
                        .reason
                        .map(|reason| format!(" ({reason})"))
                        .unwrap_or_default()
                );
            }
        }
    }
    Ok(())
}

pub fn run_formats(args: FormatsArgs) -> Result<()> {
    let formats = serde_json::to_value(hacienda_core::xberg_surface::supported_formats())?;
    match args.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&formats)?),
        Format::Text => {
            for format in formats.as_array().into_iter().flatten() {
                println!("{}", serde_json::to_string(format)?);
            }
        }
    }
    Ok(())
}

pub fn run_mime(args: MimeArgs) -> Result<()> {
    let file = std::fs::File::open(&args.path)
        .with_context(|| format!("reading MIME input {}", args.path.display()))?;
    let mut bytes = Vec::with_capacity(hacienda_core::xberg_surface::MAX_MIME_INPUT_BYTES + 1);
    file.take((hacienda_core::xberg_surface::MAX_MIME_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading MIME input {}", args.path.display()))?;
    if bytes.len() > hacienda_core::xberg_surface::MAX_MIME_INPUT_BYTES {
        anyhow::bail!("MIME input exceeds the 8 MiB limit");
    }
    let mime = hacienda_core::xberg_surface::detect_mime_type(&bytes, args.path.to_str())
        .map_err(|error| anyhow::anyhow!(error))?;
    match args.format {
        Format::Json => println!("{}", serde_json::json!({"mime_type": mime})),
        Format::Text => println!("{mime}"),
    }
    Ok(())
}

pub async fn run_cache(command: CacheCommand) -> Result<()> {
    match command {
        CacheCommand::Stats { format } => {
            let stats =
                tokio::task::spawn_blocking(hacienda_core::xberg_surface::cache_stats).await??;
            match format {
                Format::Json => println!("{}", serde_json::to_string_pretty(&stats)?),
                Format::Text => println!(
                    "files={} size_bytes={} oldest_days={} newest_days={}",
                    stats.total_files,
                    stats.total_size_bytes,
                    stats.oldest_file_age_days,
                    stats.newest_file_age_days
                ),
            }
        }
        CacheCommand::Clear { confirm } => {
            if !confirm {
                anyhow::bail!("cache clear requires --confirm");
            }
            let result =
                tokio::task::spawn_blocking(hacienda_core::xberg_surface::clear_cache).await??;
            println!("removed_files={}", result.removed_files);
            println!("freed_bytes={}", result.freed_bytes);
            println!("cleared_engine_count={}", result.cleared_engine_count);
        }
        CacheCommand::Warm { preset, confirm } => {
            if !confirm {
                anyhow::bail!("cache warm requires --confirm");
            }
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(30 * 60),
                hacienda_core::xberg_surface::warm_embedding_preset(&preset),
            )
            .await
            .context("cache warm timed out after 30 minutes")??;
            println!("preset={}", result.preset);
            println!(
                "already_loaded_or_downloaded={}",
                result.already_loaded_or_downloaded
            );
        }
    }
    Ok(())
}

fn print_config_text(config: &HaciendaConfig) {
    println!("hacienda configuration (effective values with provenance)");
    println!("============================================================");
    println!();

    // Extraction config
    println!("[extraction]");
    if let Some(ref concurrency) = config.extraction.concurrency {
        println!(
            "  max_threads = {:?}  (from: xberg default)",
            concurrency.max_threads
        );
    } else {
        println!("  max_threads = (not configured)");
    }
    println!();

    // PII config
    if let Some(pii) = &config.pii {
        println!("[pii]");
        let default_pii = PipelineConfig::default();
        println!(
            "  regex_first = {}  (from: {})",
            pii.regex_first,
            if pii.regex_first == default_pii.regex_first {
                "default"
            } else {
                "config"
            }
        );
        println!(
            "  model_threshold_default = {}  (from: {})",
            pii.model_threshold_default,
            if pii.model_threshold_default == default_pii.model_threshold_default {
                "default"
            } else {
                "config"
            }
        );
        println!(
            "  merge_overlap_threshold = {}  (from: {})",
            pii.merge_overlap_threshold,
            if pii.merge_overlap_threshold == default_pii.merge_overlap_threshold {
                "default"
            } else {
                "config"
            }
        );
        println!();

        println!("  [pii.redaction]");
        let default_redaction = hacienda_core::redaction::RedactionConfig::default();
        println!(
            "    mode = {:?}  (from: {})",
            pii.redaction.mode,
            if pii.redaction.mode == default_redaction.mode {
                "default"
            } else {
                "config"
            }
        );
        println!(
            "    key_id = {:?}  (from: {})",
            pii.redaction.key_id,
            pii.redaction
                .key_id
                .as_ref()
                .map(|_| "config")
                .unwrap_or("default")
        );
        println!();

        println!("  [pii.audit]");
        let default_audit = hacienda_core::audit::AuditConfig::default();
        println!(
            "    enabled = {}  (from: {})",
            pii.audit.enabled,
            if pii.audit.enabled == default_audit.enabled {
                "default"
            } else {
                "config"
            }
        );
        println!(
            "    config_hash = {}  (from: config)",
            pii.audit.config_hash
        );
        println!();

        println!("  [pii.model]");
        let default_model = hacienda_core::pii::ModelConfig::default();
        println!(
            "    enabled = {}  (from: {})",
            pii.model.enabled,
            if pii.model.enabled == default_model.enabled {
                "default"
            } else {
                "config"
            }
        );
        println!(
            "    model_dir = {:?}  (from: {})",
            pii.model.model_dir,
            pii.model
                .model_dir
                .as_ref()
                .map(|_| "config")
                .unwrap_or("default")
        );
        println!(
            "    lora_adapter_dir = {:?}  (from: {})",
            pii.model.lora_adapter_dir,
            pii.model
                .lora_adapter_dir
                .as_ref()
                .map(|_| "config")
                .unwrap_or("default")
        );
        println!();

        println!("  [pii.vertical]");
        match &pii.vertical {
            Some(vertical) => {
                println!("    id = {:?}  (from: config)", vertical.id);
                println!("    labels = {:?}  (from: config)", vertical.labels);
            }
            None => println!("    (not configured — no vertical is active)"),
        }
        println!();
    } else {
        println!("[pii]");
        println!("  (disabled - no pii section in config)");
        println!();
    }

    // Compliance
    if let Some(comp) = &config.compliance {
        println!("[compliance]");
        let default_comp = hacienda_core::compliance::ComplianceConfig::default();
        println!(
            "  model_name = {}  (from: {})",
            comp.model_name,
            if comp.model_name == default_comp.model_name {
                "default"
            } else {
                "config"
            }
        );
        println!(
            "  enabled_reports = {:?}  (from: {})",
            comp.enabled_reports,
            if comp.enabled_reports == default_comp.enabled_reports {
                "default"
            } else {
                "config"
            }
        );
        println!();
    }

    // Review
    if let Some(review) = &config.review {
        println!("[review]");
        let default_review = hacienda_core::review::ReviewConfig::default();
        println!(
            "  confidence_threshold = {}  (from: {})",
            review.confidence_threshold,
            if review.confidence_threshold == default_review.confidence_threshold {
                "default"
            } else {
                "config"
            }
        );
        println!(
            "  deadline_hours = {:?}  (from: {})",
            review.deadline_hours,
            if review.deadline_hours == default_review.deadline_hours {
                "default"
            } else {
                "config"
            }
        );
        println!();
    }

    // Glossary
    if let Some(glossary) = &config.glossary {
        println!("[glossary]");
        let default_glossary = hacienda_core::glossary::GlossaryConfig::default();
        println!(
            "  enabled = {}  (from: {})",
            glossary.enabled,
            if glossary.enabled == default_glossary.enabled {
                "default"
            } else {
                "config"
            }
        );
        println!(
            "  link_style = {:?}  (from: {})",
            glossary.link_style,
            if glossary.link_style == default_glossary.link_style {
                "default"
            } else {
                "config"
            }
        );
        println!(
            "  min_confidence = {}  (from: {})",
            glossary.min_confidence,
            if glossary.min_confidence == default_glossary.min_confidence {
                "default"
            } else {
                "config"
            }
        );
        println!(
            "  min_count = {}  (from: {})",
            glossary.min_count,
            if glossary.min_count == default_glossary.min_count {
                "default"
            } else {
                "config"
            }
        );
        println!();
    }
}

/// Run `hacienda scan` - detect PII without rewriting
pub async fn run_scan(
    args: ScanArgs,
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let config = load_config(config_path, config_json, None, Some(&args))?;

    let mut pii_config = config.pii.clone().unwrap_or_else(|| {
        let mut p = PipelineConfig::default();
        p.redaction.mode = RedactionMode::Mask; // doesn't matter for scan
        p
    });
    // `--concurrency` governs documents in flight through the PII stage
    // (`PiiPipeline::process`), not the CLI's file list — a single scanned input can
    // still decompose into several documents (e.g. a multi-page PDF).
    pii_config.concurrency = parse_concurrency(&args.concurrency);

    let facade = Arc::new(build_facade(HaciendaConfig {
        extraction: config.extraction,
        installation: config.installation,
        pii: Some(pii_config),
        compliance: config.compliance,
        review: config.review,
        glossary: config.glossary,
        auth: config.auth,
    })?);

    let result = run_scan_inputs(&args, &facade).await;
    close_after(&facade, result).await
}

async fn run_scan_inputs(args: &ScanArgs, facade: &HaciendaFacade) -> Result<()> {
    let mut results = Vec::new();

    for input in &args.inputs {
        let extract_input = ExtractInput::from_uri(input);
        let result = facade.process(extract_input).await?;
        results.push(ScanResult {
            input: input.clone(),
            pii: result.pii.into_iter().next(),
        });
    }

    match args.format {
        Format::Json => {
            let json = serde_json::to_string_pretty(&results)?;
            println!("{json}");
        }
        Format::Text => {
            for r in results {
                println!("=== {} ===", r.input);
                if let Some(pii) = r.pii {
                    for entity in &pii.entities {
                        println!(
                            "  [{}] {}..{}  conf={:.2}  source={}",
                            entity.category,
                            entity.start,
                            entity.end,
                            entity.confidence,
                            entity.source
                        );
                    }
                    if pii.entities.is_empty() {
                        println!("  (no PII detected)");
                    }
                } else {
                    println!("  (no PII detection run)");
                }
                println!();
            }
        }
    }

    if let Some(glossary_out) = &args.glossary_out {
        write_glossary(facade, glossary_out).await?;
    }

    if let Some(review_out) = &args.review_out {
        write_review_queue(facade, review_out).await?;
    }

    Ok(())
}

#[derive(serde::Serialize)]
struct ScanResult {
    input: String,
    pii: Option<hacienda_core::pii::PipelineResult>,
}

/// Run `hacienda extract` - redacted extraction by default
pub async fn run_extract(
    args: ExtractArgs,
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let config = load_config(config_path, config_json, Some(&args), None)?;

    // Validate --no-redact requires explicit acknowledgement (D5): the message must
    // name both what would be emitted and `scan` as the honest alternative — detection
    // without a rewrite, and no unredacted text on stdout.
    if args.no_redact && !args.i_accept_unredacted_pii {
        anyhow::bail!(
            "--no-redact requires --i-accept-unredacted-pii: without it, this command \
             refuses to run rather than emit unredacted document text (containing raw \
             PII) to stdout. If you only need to know what PII is present, use `hacienda \
             scan` instead — it detects and reports without emitting document text at all."
        );
    }

    let concurrency = parse_concurrency(&args.concurrency);

    // `--no-redact` skips the PII stage entirely (`pii: None`), not just the redaction
    // step within it — a mode/threshold flag surviving alongside `--no-redact` would
    // silently imply detection still ran. Below, `--audit-out` is refused in that case:
    // there is nothing to audit when the stage that writes audit entries never runs.
    let pii_config = if args.no_redact {
        None
    } else {
        let mut p = config.pii.clone().unwrap_or_else(|| {
            let mut p = PipelineConfig::default();
            p.redaction.mode = RedactionMode::Mask;
            p
        });
        // `--concurrency` bounds documents in flight through the PII stage
        // (`PiiPipeline::process`) within one `facade.process` call — separate from,
        // and in addition to, the per-file `task::spawn` fan-out below.
        p.concurrency = concurrency;
        Some(p)
    };

    if let Some(dir) = &args.audit_out {
        let audit_enabled = pii_config.as_ref().is_some_and(|p| p.audit.enabled);
        if !audit_enabled {
            anyhow::bail!(
                "--audit-out {} requires PII auditing to be enabled, but this run has none: {}",
                dir.display(),
                if args.no_redact {
                    "--no-redact skips the PII stage entirely"
                } else {
                    "[pii.audit] enabled = false in the effective configuration"
                }
            );
        }
    }

    // Same shape as the `--audit-out` guard above: `--review-out` reads whatever this
    // run's review queue submitted, and `--no-redact` guarantees that queue stays empty
    // by skipping the PII stage the queue depends on.
    if let Some(dir) = &args.review_out {
        if args.no_redact {
            anyhow::bail!(
                "--review-out {} requires PII detection to run, but --no-redact skips the \
                 PII stage entirely — there is nothing for a review queue to hold. If you \
                 only need to know what PII is present, use `hacienda scan --review-out` \
                 instead.",
                dir.display()
            );
        }
    }

    let facade = Arc::new(build_facade(HaciendaConfig {
        extraction: config.extraction,
        installation: config.installation,
        pii: pii_config,
        compliance: config.compliance,
        review: config.review,
        glossary: config.glossary,
        auth: config.auth,
    })?);

    let result = run_extract_inputs(&args, concurrency, &facade).await;
    close_after(&facade, result).await
}

async fn run_extract_inputs(
    args: &ExtractArgs,
    concurrency: usize,
    facade: &Arc<HaciendaFacade>,
) -> Result<()> {
    let mut all_results = Vec::new();

    // Process in batches with concurrency limit
    let inputs: Vec<_> = args.inputs.iter().map(ExtractInput::from_uri).collect();

    for chunk in inputs.chunks(concurrency) {
        let mut handles = Vec::new();
        for input in chunk {
            let facade = Arc::clone(facade);
            let input = input.clone();
            handles.push(task::spawn(async move { facade.process(input).await }));
        }

        for handle in handles {
            let result = handle.await??;
            all_results.push(result);
        }
    }

    // Output results
    match args.format {
        Format::Json => {
            let json = serde_json::to_string_pretty(&all_results)?;
            println!("{json}");
        }
        Format::Text => {
            for (i, result) in all_results.iter().enumerate() {
                if i > 0 {
                    println!("---");
                }
                println!("Document {}", i + 1);
                // ExtractionResult has a `results` field with ExtractedDocument
                if let Some(doc) = result.extraction.results.first() {
                    println!("Content: {}", doc.content);
                }
                if !result.pii.is_empty() {
                    println!("PII detections:");
                    for pii in &result.pii {
                        for entity in &pii.entities {
                            println!(
                                "  [{}] {}..{}  conf={:.2}  source={}",
                                entity.category,
                                entity.start,
                                entity.end,
                                entity.confidence,
                                entity.source
                            );
                        }
                    }
                }
            }
        }
    }

    if let Some(audit_out) = &args.audit_out {
        write_audit_chain(facade, audit_out).await?;
    }

    if let Some(vault_dir) = &args.vault {
        write_vault(args, facade, &args.inputs, &all_results, vault_dir).await?;
        eprintln!("hacienda: wrote vault to {}", vault_dir.display());
    }

    if let Some(glossary_out) = &args.glossary_out {
        write_glossary(facade, glossary_out).await?;
    }

    if let Some(review_out) = &args.review_out {
        write_review_queue(facade, review_out).await?;
    }

    Ok(())
}

/// Track J1: `hacienda extract --vault <dir>` — the Track I2 layout, deliberately thinner
/// than Studio's per Track J2's explicit decision (recorded in the program plan): the CLI
/// has no general-purpose NER entity pipeline (Track K, `ner-candle`, is not in any default
/// build), so there is no `entities/`, `GLOSSARY.md`, or `kg-export/` — inventing an entity
/// graph the CLI cannot actually produce would be worse than a README that says so. What the
/// CLI *does* have that Studio cannot — real audit chains, reversible pseudonyms — carries
/// through: `pii-registry.json` is the PII-only counterpart to Studio's entity registry, and
/// the audit chain is mirrored into the vault when `--audit-out` is also given.
async fn write_vault(
    args: &ExtractArgs,
    facade: &HaciendaFacade,
    inputs: &[String],
    results: &[HaciendaResult],
    vault_dir: &Path,
) -> Result<()> {
    let documents_dir = vault_dir.join("documents");
    std::fs::create_dir_all(&documents_dir)
        .with_context(|| format!("creating {}", documents_dir.display()))?;

    let mut manifest_files = Vec::new();
    let mut pii_registry = Vec::new();

    for (input, result) in inputs.iter().zip(results.iter()) {
        let doc = result.extraction.results.first();
        let content = doc.map(|d| d.content.as_str()).unwrap_or_default();
        let mime = doc.map(|d| d.mime_type.as_ref()).unwrap_or("unknown");

        let stem = Path::new(input)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("document");
        let doc_name = format!("{stem}.md");

        let pii = result.pii.first();
        let pii_count = pii.map(|p| p.entities.len()).unwrap_or(0);

        let markdown = format!(
            "---\nsource: {input}\ntype: {mime}\nprocessed: {processed}\npii_entities_found: {pii_count}\n---\n\n{content}\n",
            processed = chrono::Utc::now().to_rfc3339(),
        );
        std::fs::write(documents_dir.join(&doc_name), markdown)
            .with_context(|| format!("writing documents/{doc_name}"))?;

        manifest_files.push(serde_json::json!({
            "name": doc_name,
            "source": input,
            "pii_entities_found": pii_count,
        }));
        if let Some(pii) = pii {
            if !pii.entities.is_empty() {
                pii_registry.push(serde_json::json!({
                    "document": format!("documents/{doc_name}"),
                    "entities": pii.entities,
                }));
            }
        }
    }

    std::fs::write(
        vault_dir.join("_manifest.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "files": manifest_files,
            "generated": chrono::Utc::now().to_rfc3339(),
        }))?,
    )
    .context("writing _manifest.json")?;

    std::fs::write(
        vault_dir.join("pii-registry.json"),
        serde_json::to_string_pretty(&pii_registry)?,
    )
    .context("writing pii-registry.json")?;

    // Track J3: mirror the audit chain into the vault when the caller asked for one — a
    // vault that silently carries or omits an audit chain is exactly the guessing game the
    // plan calls out. `--audit-out`'s own standalone write already happened in the caller.
    let audit_included = if args.audit_out.is_some() {
        write_audit_chain(facade, &vault_dir.join("audit")).await?;
        true
    } else {
        false
    };

    std::fs::write(
        vault_dir.join("README.md"),
        build_vault_readme(manifest_files.len(), audit_included),
    )
    .context("writing README.md")?;

    Ok(())
}

fn build_vault_readme(file_count: usize, audit_included: bool) -> String {
    let documents = if file_count == 1 {
        "document"
    } else {
        "documents"
    };
    let audit_note = if audit_included {
        "This vault includes an audit chain at `audit/audit.json` (`--audit-out` was given \
         alongside `--vault`)."
    } else {
        "This vault does not include an audit chain. Pass `--audit-out <dir>` alongside \
         `--vault` to include one."
    };
    format!(
        "# Hacienda CLI export\n\n\
         This bundle was produced by `hacienda extract --vault`. It contains {file_count} \
         processed {documents}.\n\n\
         **This is a thinner vault than Hacienda Studio's export** (Track J2's explicit \
         decision): the CLI has no general-purpose named-entity pipeline, so there is no \
         `entities/` directory, `GLOSSARY.md`, or `kg-export/` here — only what the CLI can \
         actually detect, PII, not general entities like people or organizations.\n\n\
         ## What's in here\n\n\
         - **`documents/`** — one redacted markdown file per input, with YAML frontmatter \
           (source, type, processing time, PII count).\n\
         - **`_manifest.json`** — the file list for this run.\n\
         - **`pii-registry.json`** — every PII detection across the run, grouped by document. \
           Not the same schema as Studio's `entities-registry.json` — this is PII findings \
           only, with no cross-document entity resolution.\n\n\
         {audit_note}\n"
    )
}

/// Write this run's audit entries to `dir` as a single pretty-printed JSON array.
///
/// The facade built by `run_extract` is fresh per invocation, so `facade.audit_entries()`
/// already scopes to exactly this run — no separate `FileAuditStore`/`NodeId` durability
/// machinery is needed for a one-shot CLI command. `AuditChain::append` re-verifies each
/// entry's hash linkage on the way out, so a chain that failed to round-trip cleanly is
/// caught here rather than handed to an auditor.
async fn write_audit_chain(facade: &HaciendaFacade, dir: &Path) -> Result<()> {
    let entries = facade
        .audit_entries()
        .await
        .context("reading this run's audit entries")?;
    let config_hash = facade
        .config()
        .pii
        .as_ref()
        .map(|p| p.audit.config_hash.clone())
        .unwrap_or_else(|| "default".to_string());

    let mut chain = AuditChain::new(config_hash);
    for entry in entries {
        chain
            .append(entry)
            .context("the audit chain does not verify")?;
    }

    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating audit output directory {}", dir.display()))?;
    let bytes = export_json(&chain).context("serialising the audit chain")?;
    let out_path = dir.join("audit.json");
    std::fs::write(&out_path, bytes)
        .with_context(|| format!("writing audit chain to {}", out_path.display()))?;

    Ok(())
}

/// Write this run's entity glossary to `<dir>/glossary.json`.
///
/// `EntityGlossary` lives only inside the facade that processed these inputs — there is
/// nothing durable to reread later, which is why `--glossary-out` is a flag on
/// `extract`/`scan` rather than a standalone command. Entries are
/// `{category, term, count, mean_confidence}`, never document text.
async fn write_glossary(facade: &HaciendaFacade, dir: &Path) -> Result<()> {
    let entries = facade
        .glossary_snapshot_with_auth(Caller::Trusted)
        .await
        .context("reading this run's glossary snapshot")?;

    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating glossary output directory {}", dir.display()))?;
    let out_path = dir.join("glossary.json");
    std::fs::write(&out_path, serde_json::to_vec_pretty(&entries)?)
        .with_context(|| format!("writing glossary to {}", out_path.display()))?;

    Ok(())
}

/// Materialise this run's review submissions into a durable queue at `<dir>/review.jsonl`.
///
/// Unlike [`write_audit_chain`] and [`write_glossary`], which start from an empty target
/// on every run, [`FileReviewStore::open`] replays whatever `<dir>/review.jsonl` already
/// holds before this run's items are appended — see `ExtractArgs::review_out` for why
/// accumulating, rather than overwriting, is the right default for a durable reviewer
/// inbox. Items are written via [`ReviewStore::submit`] directly (not
/// `ReviewQueue::submit`, which mints a fresh id/priority/deadline) because these items
/// were already fully constructed by this run's in-process queue; re-submitting through
/// `ReviewQueue` would silently discard the id and priority a reviewer might already be
/// looking at.
async fn write_review_queue(facade: &HaciendaFacade, dir: &Path) -> Result<()> {
    let queue = facade.review_queue().context(
        "--review-out requires a review queue, but this run built none — this should not \
         happen, since --review-out materialises [review] automatically (see \
         apply_cli_overrides in hacienda-cli/src/config.rs)",
    )?;
    let tenant = Caller::Trusted.tenant_ctx().tenant;
    let items = queue
        .list(&tenant, None)
        .await
        .context("reading this run's review queue")?;

    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating review output directory {}", dir.display()))?;
    let log_path = dir.join("review.jsonl");
    let store = FileReviewStore::open(&log_path)
        .with_context(|| format!("opening the review store at {}", log_path.display()))?;
    for item in items {
        store
            .submit(&tenant, item)
            .await
            .context("writing a review item to the durable store")?;
    }

    Ok(())
}

// ── review ──────────────────────────────────────────────────────────────────────

/// Open the durable review queue at `<dir>/review.jsonl`, creating it empty if absent.
///
/// `ReviewConfig::default()` is inert here: every `review` subcommand only reads or
/// transitions items that already exist (`list`/`show`/`assign`/`decide`/`stats`), and
/// the config is consulted only by `ReviewQueue::submit` — which no `review` subcommand
/// calls (that happens once, in-process, inside `write_review_queue` during
/// `extract`/`scan --review-out`). `Caller::Trusted` reasoning applies here exactly as it
/// does for `open_audit_facade`: the CLI is in-process, so there is no remote caller to
/// gate `Capability::ReviewDecide`/`AuditRead` against, and going through a full
/// `HaciendaFacade` just to reach a `ReviewQueue` it would build identically would add
/// indirection without adding a check that means anything for this caller.
fn open_review_queue(store: &ReviewStoreArgs) -> Result<ReviewQueue> {
    let log_path = store.dir.join("review.jsonl");
    let backend = FileReviewStore::open(&log_path)
        .with_context(|| format!("opening the review store at {}", log_path.display()))?;
    Ok(ReviewQueue::with_store(
        ReviewConfig::default(),
        Arc::new(backend),
    ))
}

fn review_status_from_arg(status: ReviewStatusArg) -> ReviewStatus {
    match status {
        ReviewStatusArg::Pending => ReviewStatus::Pending,
        ReviewStatusArg::InReview => ReviewStatus::InReview,
        ReviewStatusArg::Approved => ReviewStatus::Approved,
        ReviewStatusArg::Rejected => ReviewStatus::Rejected,
        ReviewStatusArg::Modified => ReviewStatus::Modified,
    }
}

fn review_decision_from_arg(decision: ReviewDecisionArg) -> ReviewDecision {
    match decision {
        ReviewDecisionArg::Approve => ReviewDecision::Approve,
        ReviewDecisionArg::Reject => ReviewDecision::Reject,
        ReviewDecisionArg::Modify => ReviewDecision::Modify,
    }
}

/// Print one review item. `text_snippet` is the detected PII text itself — printing it is
/// the point of human review (a reviewer cannot decide approve/reject/modify on a category
/// name alone), and is the same trust boundary `pii reveal` already crosses for the same
/// reason.
fn print_review_item(item: &ReviewQueueItem, format: Format) -> Result<()> {
    match format {
        Format::Json => println!("{}", serde_json::to_string_pretty(item)?),
        Format::Text => {
            println!("id: {}", item.id);
            println!("category: {}", item.category);
            println!("text: {}", item.text_snippet);
            println!("span: {}..{}", item.start, item.end);
            println!("confidence: {:.2}", item.confidence);
            println!("source: {}", item.source);
            println!("priority: {}", item.priority);
            println!("status: {}", item.status);
            println!("created_at: {}", item.created_at);
            if let Some(deadline) = &item.deadline {
                println!("deadline: {deadline}");
            }
            if let Some(reviewer) = &item.assigned_reviewer {
                println!("assigned_reviewer: {reviewer}");
            }
            if let Some(decision) = item.decision {
                println!("decision: {decision}");
            }
            if let Some(decided_by) = &item.decided_by {
                println!("decided_by: {decided_by}");
            }
            if let Some(decided_at) = &item.decided_at {
                println!("decided_at: {decided_at}");
            }
            if let Some(comment) = item.comment.as_deref().filter(|c| !c.is_empty()) {
                println!("comment: {comment}");
            }
        }
    }
    Ok(())
}

/// Run `hacienda review list <dir>`.
pub async fn run_review_list(args: ReviewListArgs) -> Result<()> {
    let queue = open_review_queue(&args.store)?;
    let items = queue
        .list(
            &Caller::Trusted.tenant_ctx().tenant,
            args.status.map(review_status_from_arg),
        )
        .await
        .context("listing the review queue")?;

    match args.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&items)?),
        Format::Text => {
            if items.is_empty() {
                println!("(no review items match)");
            }
            for item in &items {
                println!(
                    "{}  [{}]  {}  conf={:.2}  priority={}  status={}",
                    item.id,
                    item.category,
                    item.text_snippet,
                    item.confidence,
                    item.priority,
                    item.status
                );
            }
        }
    }
    Ok(())
}

/// Run `hacienda review show <dir> <id>`.
pub async fn run_review_show(args: ReviewShowArgs) -> Result<()> {
    let queue = open_review_queue(&args.store)?;
    let item = queue
        .get(&Caller::Trusted.tenant_ctx().tenant, &args.id)
        .await
        .context("reading the review item")?
        .ok_or_else(|| anyhow::anyhow!("no review item with id '{}'", args.id))?;
    print_review_item(&item, args.format)
}

/// Run `hacienda review assign <dir> <id> --reviewer <name>`.
pub async fn run_review_assign(args: ReviewAssignArgs) -> Result<()> {
    let queue = open_review_queue(&args.store)?;
    let item = queue
        .assign(
            &Caller::Trusted.tenant_ctx().tenant,
            &args.id,
            &args.reviewer,
        )
        .await
        .with_context(|| format!("assigning review item '{}'", args.id))?;
    print_review_item(&item, args.format)
}

/// Run `hacienda review decide <dir> <id> --decision <d> --reviewer <name>`.
pub async fn run_review_decide(args: ReviewDecideArgs) -> Result<()> {
    let queue = open_review_queue(&args.store)?;
    let item = queue
        .decide(
            &Caller::Trusted.tenant_ctx().tenant,
            &args.id,
            review_decision_from_arg(args.decision),
            &args.reviewer,
            &args.comment,
        )
        .await
        .with_context(|| format!("deciding review item '{}'", args.id))?;
    print_review_item(&item, args.format)
}

/// Run `hacienda review stats <dir>`.
pub async fn run_review_stats(args: ReviewStatsArgs) -> Result<()> {
    let queue = open_review_queue(&args.store)?;
    let stats = queue
        .stats(&Caller::Trusted.tenant_ctx().tenant)
        .await
        .context("reading review queue stats")?;

    match args.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&stats)?),
        Format::Text => {
            println!("total:     {}", stats.total);
            println!("pending:   {}", stats.pending);
            println!("in_review: {}", stats.in_review);
            println!("approved:  {}", stats.approved);
            println!("rejected:  {}", stats.rejected);
            println!("modified:  {}", stats.modified);
        }
    }
    Ok(())
}

// ── compliance ──────────────────────────────────────────────────────────────────

/// Build a [`ComplianceGenerator`] from the effective configuration's `[compliance]`
/// section.
///
/// Compliance artefacts are pure functions of `ComplianceConfig` (plus, for DORA, an
/// incident) — no facade, store, or document is involved, so this loads configuration
/// directly rather than building a `HaciendaFacade` the way `compliance_report_with_auth`
/// does. That facade method always passes `None` for the incident (there is no live
/// incident state on a request-serving facade either), which is exactly the gap
/// `compliance dora`/`--incident` exists to close for the CLI.
fn compliance_generator(
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<ComplianceGenerator> {
    let config = load_config(config_path, config_json, None, None)?;
    let compliance = config.compliance.ok_or_else(|| {
        anyhow::anyhow!(
            "compliance reporting is not configured: add a [compliance] section to the \
             configuration, or pass --config-json '{{\"compliance\":{{}}}}' to use defaults \
             (run `hacienda config show` to see the effective configuration)"
        )
    })?;
    Ok(ComplianceGenerator::new(compliance))
}

/// Read a [`PiiIncident`] from a JSON file.
fn read_incident(path: &Path) -> Result<PiiIncident> {
    let bytes =
        std::fs::read(path).with_context(|| format!("reading incident file {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "{} is not a valid PiiIncident JSON document",
            path.display()
        )
    })
}

fn print_dpia_text(doc: &DpiaDocument) {
    println!("DATA PROTECTION IMPACT ASSESSMENT");
    println!("{}", doc.processing_description);
    println!();
    println!("Necessity & proportionality:");
    println!("{}", doc.necessity_proportionality);
    println!();
    println!("Risks:");
    for risk in &doc.risks {
        println!(
            "  [{}] {} (likelihood={:?}, severity={:?}, residual={:?})",
            risk.id, risk.description, risk.likelihood, risk.severity, risk.residual_risk
        );
        println!("      mitigation: {}", risk.mitigation);
    }
    println!();
    println!("Mitigation measures:");
    for measure in &doc.mitigation_measures {
        println!("  - {measure}");
    }
}

fn print_model_card_text(card: &ModelCard) {
    println!(
        "MODEL CARD: {} v{}",
        card.model_details.name, card.model_details.version
    );
    println!("{}", card.model_details.description);
    println!();
    println!("architecture: {}", card.model_details.architecture);
    println!("parameters:   {}", card.model_details.parameters);
    println!("license:      {}", card.model_details.license);
    println!();
    println!("Evaluation:");
    for metric in &card.evaluation.metrics {
        println!("  {} = {}", metric.name, metric.value);
    }
    println!();
    println!("Known biases:");
    for bias in &card.bias_fairness.known_biases {
        println!("  - {bias}");
    }
    println!();
    println!("Intended use: {}", card.deployment.intended_use);
}

fn print_checklist_text(checklist: &ComplianceChecklist) {
    let sections: [(&str, &[ChecklistItem]); 3] = [
        ("GDPR", &checklist.gdpr_articles),
        ("AI Act", &checklist.ai_act_articles),
        ("DORA", &checklist.dora_articles),
    ];
    for (label, items) in sections {
        println!("{label}");
        for item in items {
            println!(
                "  [{:?}] {} — {}",
                item.status, item.article, item.description
            );
            println!("      evidence: {}", item.evidence);
        }
        println!();
    }
}

fn print_dora_report_text(report: &DoraReport) {
    println!("DORA INCIDENT REPORT {}", report.reference);
    println!("timestamp: {}", report.timestamp);
    println!("entity:    {}", report.entity);
    println!(
        "severity: {}   category: {}",
        report.classification.severity, report.classification.category
    );
    println!("impact: {}", report.classification.impact);
    println!();
    println!("summary:    {}", report.description.summary);
    println!("timeline:   {}", report.description.timeline);
    println!("root cause: {}", report.description.root_cause);
    println!();
    println!("detected_at:  {}", report.response.detected_at);
    if let Some(contained_at) = &report.response.contained_at {
        println!("contained_at: {contained_at}");
    }
    if let Some(resolved_at) = &report.response.resolved_at {
        println!("resolved_at:  {resolved_at}");
    }
    println!("actions taken:");
    for action in &report.response.actions_taken {
        println!("  - {action}");
    }
    println!("lessons learned:");
    for lesson in &report.response.lessons_learned {
        println!("  - {lesson}");
    }
}

fn print_compliance_report_text(report: &ComplianceReport) {
    println!("COMPLIANCE REPORT — generated {}", report.generated_at);
    println!();
    let mut printed_any = false;
    if let Some(dpia) = &report.dpia {
        print_dpia_text(dpia);
        println!();
        printed_any = true;
    }
    if let Some(card) = &report.model_card {
        print_model_card_text(card);
        println!();
        printed_any = true;
    }
    if let Some(dora) = &report.dora {
        print_dora_report_text(dora);
        println!();
        printed_any = true;
    }
    if let Some(checklist) = &report.checklist {
        print_checklist_text(checklist);
        printed_any = true;
    }
    if !printed_any {
        println!("(no reports enabled — see [compliance] enabled_reports in the configuration)");
    }
}

/// Run `hacienda compliance dpia`.
pub async fn run_compliance_dpia(
    args: ComplianceFormatArgs,
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let generator = compliance_generator(config_path, config_json)?;
    let doc = generator.dpia();
    match args.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&doc)?),
        Format::Text => print_dpia_text(&doc),
    }
    Ok(())
}

/// Run `hacienda compliance model-card`.
pub async fn run_compliance_model_card(
    args: ComplianceFormatArgs,
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let generator = compliance_generator(config_path, config_json)?;
    let card = generator.model_card();
    match args.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&card)?),
        Format::Text => print_model_card_text(&card),
    }
    Ok(())
}

/// Run `hacienda compliance checklist`.
pub async fn run_compliance_checklist(
    args: ComplianceFormatArgs,
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let generator = compliance_generator(config_path, config_json)?;
    let checklist = generator.checklist();
    match args.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&checklist)?),
        Format::Text => print_checklist_text(&checklist),
    }
    Ok(())
}

/// Run `hacienda compliance dora --incident <file>`.
pub async fn run_compliance_dora(
    args: ComplianceDoraArgs,
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let generator = compliance_generator(config_path, config_json)?;
    let incident = read_incident(&args.incident)?;
    let report = generator.dora_report(&incident);
    match args.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        Format::Text => print_dora_report_text(&report),
    }
    Ok(())
}

/// Run `hacienda compliance report [--incident <file>]`.
pub async fn run_compliance_report(
    args: ComplianceReportArgs,
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let generator = compliance_generator(config_path, config_json)?;
    let incident = args.incident.as_deref().map(read_incident).transpose()?;
    let report = generator.report(incident);
    match args.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        Format::Text => print_compliance_report_text(&report),
    }
    Ok(())
}

// ── completions ─────────────────────────────────────────────────────────────────

/// Run `hacienda completions <shell>`.
///
/// The one genuinely mechanical piece of this slice: `clap_complete::generate` walks the
/// same `Cli` clap already parses with, so a completion script can never name a flag or
/// subcommand this binary does not actually have.
pub fn run_completions(args: CompletionsArgs) -> Result<()> {
    let mut cmd = crate::cli::Cli::command();
    let name = cmd.get_name().to_string();
    clap_complete::generate(args.shell, &mut cmd, name, &mut std::io::stdout());
    Ok(())
}

/// Refuse a bind address that would expose the API to the network without authentication.
///
/// This is the one policy `serve` enforces before opening a socket, and it is
/// deliberately not overridable by a flag. `auth.enabled = false` means every request is
/// `Caller::Trusted` — no capability is checked, `pii:reveal` included — which is correct
/// when the only client is the desktop app on the same machine and wrong the instant the
/// socket is reachable from anywhere else. On a product that holds documents covered by
/// *secret professionnel*, "reachable and unauthenticated" is not a configuration, it is
/// an incident.
///
/// Loopback covers `127.0.0.0/8` and `::1`. `0.0.0.0` and `::` are *not* loopback and are
/// refused: they are the two spellings people reach for when containerising, which is
/// exactly when this check has to hold.
///
/// `config/production.toml` ships a fixed, publicly-known placeholder token
/// (`replace-me-before-deploying`) with an explicit comment telling operators to replace
/// it. Nothing enforced that until now: since the string is public (anyone who has read
/// this repository has it), leaving it in place on a network-reachable bind is
/// indistinguishable from `auth.enabled = false` — a valid `documents:process` bearer
/// token for every reader of this repo, not just the operator. Refusing this the same way
/// a disabled-auth bind is refused closes that gap without changing behaviour for anyone
/// who has actually replaced the placeholder.
const PLACEHOLDER_STATIC_TOKEN: &str = "replace-me-before-deploying";

/// Local-only gateway surfaces may never be reachable from the network even
/// when a valid bearer token exists. The Codex responses gateway and its viewer
/// carry local-only rehydration values; the Claude Mod surface carries
/// `pii:reveal`-equivalent mappings. Both are stricter than `check_bind_policy`,
/// which permits a non-loopback bind with authentication enabled.
///
/// The Mod routes are mounted unconditionally, so this surface is always on:
/// a remote caller holding an ordinary `documents:process` bearer could
/// otherwise bootstrap a capability and receive vaulted originals. Locality is
/// additionally enforced per request from the actual TCP peer in the handlers;
/// this bind check is the defense-in-depth layer that keeps the socket local.
fn check_loopback_bind_for_local_surfaces(
    bind: SocketAddr,
    codex_surface_enabled: bool,
    claude_surface_enabled: bool,
) -> Result<()> {
    if (codex_surface_enabled || claude_surface_enabled) && !bind.ip().is_loopback() {
        anyhow::bail!(
            "refusing to bind {bind}: the Codex gateway/viewer and Claude Mod surface expose \\
             local-only rehydration data and must stay on loopback. Use 127.0.0.1, localhost \\
             or ::1."
        );
    }
    Ok(())
}

fn check_bind_policy(bind: SocketAddr, auth: &AuthConfig) -> Result<()> {
    if bind.ip().is_loopback() {
        return Ok(());
    }
    if !auth.enabled {
        anyhow::bail!(
            "refusing to bind {bind}: it is reachable from the network and authentication is \
             disabled, so every caller would be trusted with unredacted PII.\n\
             Either bind a loopback address (the default, 127.0.0.1:8787), or enable \
             authentication in the configuration:\n\n\
             \x20   [auth]\n\
             \x20   enabled = true\n\
             \x20   resolver = \"memory\"\n\n\
             \x20   [[auth.static_tokens]]\n\
             \x20   id = \"studio\"\n\
             \x20   token = \"<secret>\"\n\
             \x20   principal_id = \"studio\"\n\
             \x20   capabilities = [\"documents:process\"]"
        );
    }
    if let Some(placeholder) = auth
        .static_tokens
        .iter()
        .find(|t| t.token == PLACEHOLDER_STATIC_TOKEN)
    {
        anyhow::bail!(
            "refusing to bind {bind}: static token '{}' still has the placeholder value \
             from config/production.toml. That string is public — anyone who has read this \
             repository already holds a valid bearer token against your deployment. \
             Replace `token` (and `id`/`principal_id`) with a real, private secret before \
             binding a network-reachable address.",
            placeholder.id
        );
    }
    Ok(())
}

/// Run `hacienda mcp serve` — the MCP surface (M1a), stdio transport only.
///
/// Builds the facade the same way `run_extract`/`run_scan` do: a key resolver is wired
/// in only when the configured default redaction mode is `pseudonymize` (see
/// `build_facade`'s own doc comment for why this is conditional). The MCP server
/// intentionally exposes no pseudonym rehydration tool because agent context is not an
/// authorized human review surface; rehydration remains in the authenticated, audited
/// Tauri viewer.
///
/// Unlike `run_extract`/`run_scan`, this facade is long-lived — one MCP session can make
/// many tool calls — so there is no `close_after` here; `hacienda-mcp::HaciendaMcp`
/// serves until the client disconnects, and there is currently no signal to close the
/// facade's stores afterwards (the same gap `run_serve` has today: neither shuts down
/// cleanly on process exit, both rely on OS process teardown).
pub async fn run_mcp_serve(
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let config = load_config(config_path, config_json, None, None)?;
    let facade = Arc::new(build_facade(config).context("building the facade")?);

    // `serve_stdio` returns `Box<dyn std::error::Error + Send + Sync>`, which does not
    // itself implement `std::error::Error` (the boxed trait object is unsized, and std's
    // `impl<T: Error> Error for Box<T>` requires `T: Sized`) — so `anyhow::Error::from`
    // cannot take it directly. `anyhow!(error)` falls back to its adhoc (`Display`/`Debug`)
    // constructor instead, which still carries the error's own message, unlike the
    // hand-written `anyhow!("MCP server error: {e}")` this replaces.
    hacienda_mcp::HaciendaMcp::new(facade)
        .serve_stdio()
        .await
        .map_err(|error| anyhow::anyhow!(error))
        .context("serving the MCP surface over stdio")
}

/// Map a provider error to an actionable CLI message.
///
/// Deliberately does not echo the provider key or its configuration: a missing key and
/// a disabled add-on are different operator actions, but neither needs the secret itself
/// in the terminal (or in a script's captured stderr).
fn legal_error(error: &LegalError) -> anyhow::Error {
    match error {
        LegalError::Disabled => anyhow::anyhow!(
            "legal research is disabled; set {LEGAL_RESEARCH_ENABLED_ENV}=true to enable it"
        ),
        LegalError::ProviderNotConfigured => anyhow::anyhow!(
            "legal research provider is not configured; set HACIENDA_PARALLEL_API_KEY \
             (or PARALLEL_API_KEY) in the server environment"
        ),
        LegalError::UnsupportedSource => {
            anyhow::anyhow!("unsupported legal source; choose one of eu, fr, de, nl, es, it")
        }
        LegalError::InvalidQuery => {
            anyhow::anyhow!("query must contain between 1 and 2000 characters")
        }
        LegalError::InvalidFrequency => anyhow::anyhow!(
            "frequency must be 1h–30d using an integer and h, d, or w suffix"
        ),
        LegalError::InvalidProcessor => {
            anyhow::anyhow!("processor must be lite, base, or core")
        }
        LegalError::InvalidCursor => anyhow::anyhow!(
            "cursor is invalid; reuse the next_cursor value returned by the previous page"
        ),
        LegalError::InvalidIdempotencyKey => anyhow::anyhow!(
            "idempotency key must be 1–128 ASCII letters, digits, hyphens, or underscores"
        ),
        LegalError::IdempotencyKeyConflict => anyhow::anyhow!(
            "idempotency key was already used for a different active monitor request"
        ),
        LegalError::IdempotencyLookupLimit => anyhow::anyhow!(
            "monitor retry lookup reached its page limit before finding the existing monitor; retry later with the same idempotency key (the lookup may reach the limit again)"
        ),
        LegalError::ResultUnavailable => anyhow::anyhow!(
            "the run is completed but its brief is not available yet; retry shortly"
        ),
        LegalError::UnsafeUrl => {
            anyhow::anyhow!("URL is not an HTTPS URL on the selected official source")
        }
        LegalError::UnsupportedDocumentFormat => anyhow::anyhow!(
            "official URL did not return UTF-8 HTML, XHTML, JSON, XML, or plain text; PDF and binary formats are not supported by this fetch endpoint"
        ),
        LegalError::Upstream => anyhow::anyhow!(
            "upstream legal provider request failed; verify network access and retry"
        ),
        LegalError::UpstreamStatus { status } => anyhow::anyhow!(
            "upstream legal provider returned HTTP {status}; check provider credentials or quota, then retry"
        ),
        LegalError::InvalidResponse => anyhow::anyhow!("provider returned an invalid response"),
        LegalError::InvalidProviderId => {
            anyhow::anyhow!("run id or monitor id is not a valid provider identifier")
        }
        LegalError::ResourceNotFound => anyhow::anyhow!("legal research resource was not found"),
    }
}

fn legal_error_with_cause(error: LegalError) -> anyhow::Error {
    let guidance = legal_error(&error).to_string();
    anyhow::Error::new(error).context(guidance)
}

fn legal_output_error(
    error: impl Into<anyhow::Error>,
    operation: &str,
    identifier: &str,
    recovery: &str,
) -> anyhow::Error {
    error.into().context(format!(
        "legal {operation} completed, but writing its response for {identifier} to stdout failed; {recovery}"
    ))
}

/// The CLI's `LegalSourceArg` mirror converted to the provider crate's type. The match is
/// exhaustive, so adding a source to the CLI surface is a compile error until the provider
/// mapping is updated too — no stringly-typed round trip through `LegalSource::from_str`.
fn legal_source(arg: LegalSourceArg) -> LegalSource {
    match arg {
        LegalSourceArg::Eu => LegalSource::Eurlex,
        LegalSourceArg::Fr => LegalSource::Legifrance,
        LegalSourceArg::De => LegalSource::GesetzeImInternet,
        LegalSourceArg::Nl => LegalSource::Rechtspraak,
        LegalSourceArg::Es => LegalSource::Boe,
        LegalSourceArg::It => LegalSource::Normattiva,
    }
}

/// Construct the provider client from the process environment only.
///
/// `from_env` is the crate's single gate for both `HACIENDA_LEGAL_RESEARCH_ENABLED` and
/// the credential lookup; the CLI must not duplicate or relax either check, and has no
/// flag that could carry a key.
fn legal_client() -> Result<LegalResearchClient> {
    LegalResearchClient::from_env().map_err(legal_error_with_cause)
}

fn print_legal_search_text(out: &mut impl Write, response: &LegalSearchResponse) -> io::Result<()> {
    writeln!(out, "source: {}", response.source.host())?;
    writeln!(out, "provider search id: {}", response.provider_search_id)?;
    if response.results.is_empty() {
        writeln!(out, "no results")?;
        return Ok(());
    }
    for (index, result) in response.results.iter().enumerate() {
        writeln!(out, "\n[{}] {}", index + 1, result.title)?;
        writeln!(out, "    url: {}", result.url)?;
        if let Some(published) = &result.published {
            writeln!(out, "    published: {published}")?;
        }
        for excerpt in &result.excerpts {
            writeln!(out, "    {excerpt}")?;
        }
    }
    Ok(())
}

fn print_legal_fetch_text(out: &mut impl Write, response: &LegalFetchResponse) -> io::Result<()> {
    writeln!(out, "source: {}", response.source.host())?;
    writeln!(out, "url: {}", response.url)?;
    if let Some(content_type) = &response.content_type {
        writeln!(out, "content-type: {content_type}")?;
    }
    writeln!(out)?;
    writeln!(out, "{}", response.content)
}

/// Text rendering keeps the run id on stdout: that is the handle the caller needs for
/// `deep-research status`/`result`, so it must never be folded into prose.
fn print_legal_task_run(out: &mut impl Write, response: &LegalTaskRunResponse) -> io::Result<()> {
    writeln!(out, "run_id: {}", response.run_id)?;
    writeln!(out, "source: {}", response.source.tool_prefix())?;
    writeln!(out, "status: {}", response.status)
}

/// `output` is the provider's full brief, including its citation basis. It is printed
/// verbatim as JSON rather than summarised: a human-friendly condensation would silently
/// drop the source URLs that make the brief usable for legal work. JSON mode goes further
/// and serialises the entire response untouched.
fn print_legal_task_result(
    out: &mut impl Write,
    response: &LegalTaskResultResponse,
) -> io::Result<()> {
    writeln!(out, "run_id: {}", response.run_id)?;
    writeln!(out, "source: {}", response.source.tool_prefix())?;
    writeln!(out, "status: {}", response.status)?;
    match &response.output {
        Some(output) => {
            writeln!(out, "output:")?;
            writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(output).unwrap_or_else(|_| output.to_string())
            )?;
        }
        None => writeln!(out, "output: (not available yet)")?,
    }
    Ok(())
}

fn print_legal_monitor(out: &mut impl Write, response: &LegalMonitorResponse) -> io::Result<()> {
    writeln!(out, "monitor_id: {}", response.monitor_id)?;
    writeln!(out, "source: {}", response.source.tool_prefix())?;
    writeln!(out, "status: {}", response.status)
}

/// Monitor events are provider JSON whose content includes the citation basis. Render it
/// as-is for the same reason as `print_legal_task_result`.
fn print_legal_monitor_events(
    out: &mut impl Write,
    response: &LegalMonitorEventsResponse,
) -> io::Result<()> {
    writeln!(out, "monitor_id: {}", response.monitor_id)?;
    writeln!(out, "events:")?;
    writeln!(
        out,
        "{}",
        serde_json::to_string_pretty(&response.events)
            .unwrap_or_else(|_| response.events.to_string())
    )?;
    if let Some(cursor) = &response.next_cursor {
        writeln!(out, "next_cursor: {cursor}")?;
    }
    Ok(())
}

fn write_legal_json(out: &mut impl Write, value: &impl serde::Serialize) -> Result<()> {
    writeln!(out, "{}", serde_json::to_string_pretty(value)?)?;
    Ok(())
}

fn flush_legal_stdout(out: &mut impl Write) -> Result<()> {
    out.flush()
        .context("flushing legal command output to stdout")
}

/// Run `hacienda legal ...` — optional research over public legal sources.
///
/// JSON mode serialises the provider response directly: the wire types are `Serialize`
/// with stable snake_case fields, so scripts get the same shape the HTTP API returns
/// without a second, drifting DTO. Text mode is a human-facing rendering of the same data.
pub async fn run_legal(args: LegalArgs) -> Result<()> {
    match args.command {
        LegalCommand::Search(LegalSearchArgs {
            query,
            source,
            max_results,
            format,
        }) => {
            let source = legal_source(source);
            let response = legal_client()?
                .search(LegalSearchRequest {
                    query,
                    source,
                    max_results,
                })
                .await
                .map_err(legal_error_with_cause)?;
            let mut stdout = io::stdout().lock();
            match format {
                Format::Json => write_legal_json(&mut stdout, &response).map_err(|error| {
                    legal_output_error(
                        error,
                        "search",
                        &format!("search {}", response.provider_search_id),
                        "retry the search if you still need its result",
                    )
                })?,
                Format::Text => {
                    print_legal_search_text(&mut stdout, &response).map_err(|error| {
                        legal_output_error(
                            error,
                            "search",
                            &format!("search {}", response.provider_search_id),
                            "retry the search if you still need its result",
                        )
                    })?
                }
            }
            flush_legal_stdout(&mut stdout).map_err(|error| {
                legal_output_error(
                    error,
                    "search",
                    &format!("search {}", response.provider_search_id),
                    "retry the search if you still need its result",
                )
            })?;
            Ok(())
        }
        LegalCommand::Fetch(LegalFetchArgs {
            source,
            url,
            format,
        }) => {
            let source = legal_source(source);
            // The source host is a safe URL identifier: it cannot include userinfo,
            // query parameters, or caller-controlled path segments.
            let url_identifier = format!("https://{}", source.host());
            let response = legal_client()?
                .fetch(LegalFetchRequest { source, url })
                .await
                .map_err(|error| {
                    let guidance = legal_error(&error).to_string();
                    anyhow::Error::new(error).context(format!(
                        "{guidance}; fetch from selected source {} failed for URL {url_identifier}; select a supported text endpoint",
                        source.tool_prefix()
                    ))
                })?;
            let mut stdout = io::stdout().lock();
            match format {
                Format::Json => write_legal_json(&mut stdout, &response).map_err(|error| {
                    legal_output_error(
                        error,
                        "fetch",
                        &url_identifier,
                        "retry the fetch for this official source",
                    )
                })?,
                Format::Text => {
                    print_legal_fetch_text(&mut stdout, &response).map_err(|error| {
                        legal_output_error(
                            error,
                            "fetch",
                            &url_identifier,
                            "retry the fetch for this official source",
                        )
                    })?
                }
            }
            flush_legal_stdout(&mut stdout).map_err(|error| {
                legal_output_error(
                    error,
                    "fetch",
                    &url_identifier,
                    "retry the fetch for this official source",
                )
            })?;
            Ok(())
        }
        LegalCommand::DeepResearch(LegalDeepResearchArgs { command }) => match command {
            LegalDeepResearchCommand::Submit(LegalDeepResearchSubmitArgs {
                query,
                source,
                format,
            }) => {
                let response = legal_client()?
                    .create_deep_research(LegalDeepResearchRequest {
                        source: legal_source(source),
                        query,
                    })
                    .await
                    .map_err(legal_error_with_cause)?;
                let mut stdout = io::stdout().lock();
                let run_identifier = format!("run {}", response.run_id);
                let recovery = "the provider accepted this run; use its run ID with `legal deep-research status` to recover the receipt";
                match format {
                    Format::Json => write_legal_json(&mut stdout, &response).map_err(|error| {
                        legal_output_error(
                            error,
                            "deep-research submission",
                            &run_identifier,
                            recovery,
                        )
                    })?,
                    Format::Text => {
                        print_legal_task_run(&mut stdout, &response).map_err(|error| {
                            legal_output_error(
                                anyhow::Error::new(error),
                                "deep-research submission",
                                &run_identifier,
                                recovery,
                            )
                        })?
                    }
                }
                stdout.flush().map_err(|error| {
                    legal_output_error(error, "deep-research submission", &run_identifier, recovery)
                })?;
                Ok(())
            }
            LegalDeepResearchCommand::Status(LegalTaskArgs { run_id, format }) => {
                let response = legal_client()?
                    .deep_research_status(&run_id)
                    .await
                    .map_err(legal_error_with_cause)
                    .with_context(|| {
                        format!("could not read legal task status for run {run_id}; verify the ID and retry")
                    })?;
                let mut stdout = io::stdout().lock();
                let run_identifier = format!("run {run_id}");
                let recovery = format!("retry `legal deep-research status {run_id}`");
                match format {
                    Format::Json => write_legal_json(&mut stdout, &response).map_err(|error| {
                        legal_output_error(
                            error,
                            "deep-research status",
                            &run_identifier,
                            &recovery,
                        )
                    })?,
                    Format::Text => {
                        print_legal_task_run(&mut stdout, &response).map_err(|error| {
                            legal_output_error(
                                anyhow::Error::new(error),
                                "deep-research status",
                                &run_identifier,
                                &recovery,
                            )
                        })?
                    }
                }
                flush_legal_stdout(&mut stdout).map_err(|error| {
                    legal_output_error(error, "deep-research status", &run_identifier, &recovery)
                })?;
                Ok(())
            }
            LegalDeepResearchCommand::Result(LegalTaskArgs { run_id, format }) => {
                let response = legal_client()?
                    .deep_research_result(&run_id)
                    .await
                    .map_err(legal_error_with_cause)
                    .with_context(|| {
                        format!("could not read legal task result for run {run_id}; poll its status and retry")
                    })?;
                let mut stdout = io::stdout().lock();
                let run_identifier = format!("run {run_id}");
                let recovery = format!("retry `legal deep-research result {run_id}`");
                match format {
                    Format::Json => write_legal_json(&mut stdout, &response).map_err(|error| {
                        legal_output_error(
                            error,
                            "deep-research result",
                            &run_identifier,
                            &recovery,
                        )
                    })?,
                    Format::Text => {
                        print_legal_task_result(&mut stdout, &response).map_err(|error| {
                            legal_output_error(
                                anyhow::Error::new(error),
                                "deep-research result",
                                &run_identifier,
                                &recovery,
                            )
                        })?
                    }
                }
                flush_legal_stdout(&mut stdout).map_err(|error| {
                    legal_output_error(error, "deep-research result", &run_identifier, &recovery)
                })?;
                Ok(())
            }
        },
        LegalCommand::Monitor(LegalMonitorArgs { command }) => match command {
            LegalMonitorCommand::Create(LegalMonitorCreateArgs {
                query,
                source,
                frequency,
                processor,
                idempotency_key,
                format,
            }) => {
                let response = legal_client()?
                    .create_monitor(LegalMonitorRequest {
                        source: legal_source(source),
                        query,
                        frequency,
                        processor,
                        idempotency_key,
                    })
                    .await
                    .map_err(legal_error_with_cause)?;
                let mut stdout = io::stdout().lock();
                let monitor_identifier = format!("monitor {}", response.monitor_id);
                let recovery = "the provider accepted this monitor; use its monitor ID with `legal monitor events` to recover the receipt";
                match format {
                    Format::Json => write_legal_json(&mut stdout, &response).map_err(|error| {
                        legal_output_error(error, "monitor creation", &monitor_identifier, recovery)
                    })?,
                    Format::Text => {
                        print_legal_monitor(&mut stdout, &response).map_err(|error| {
                            legal_output_error(
                                anyhow::Error::new(error),
                                "monitor creation",
                                &monitor_identifier,
                                recovery,
                            )
                        })?
                    }
                }
                stdout.flush().map_err(|error| {
                    legal_output_error(error, "monitor creation", &monitor_identifier, recovery)
                })?;
                Ok(())
            }
            LegalMonitorCommand::Events(LegalMonitorEventsArgs {
                monitor_id,
                cursor,
                include_completions,
                format,
            }) => {
                let response = legal_client()?
                    .monitor_events_with_options(
                        &monitor_id,
                        cursor.as_deref(),
                        include_completions,
                    )
                    .await
                    .map_err(legal_error_with_cause)
                    .with_context(|| {
                        format!("could not read legal monitor events for monitor {monitor_id}; verify the ID and retry")
                    })?;
                let mut stdout = io::stdout().lock();
                let monitor_identifier = format!("monitor {monitor_id}");
                let recovery = format!("retry `legal monitor events {monitor_id}`");
                match format {
                    Format::Json => write_legal_json(&mut stdout, &response).map_err(|error| {
                        legal_output_error(error, "monitor events", &monitor_identifier, &recovery)
                    })?,
                    Format::Text => {
                        print_legal_monitor_events(&mut stdout, &response).map_err(|error| {
                            legal_output_error(
                                anyhow::Error::new(error),
                                "monitor events",
                                &monitor_identifier,
                                &recovery,
                            )
                        })?
                    }
                }
                flush_legal_stdout(&mut stdout).map_err(|error| {
                    legal_output_error(error, "monitor events", &monitor_identifier, &recovery)
                })?;
                Ok(())
            }
            LegalMonitorCommand::Cancel(LegalMonitorIdArgs { monitor_id, format }) => {
                let response = legal_client()?
                    .cancel_monitor(&monitor_id)
                    .await
                    .map_err(legal_error_with_cause)
                    .with_context(|| {
                        format!(
                            "could not cancel legal monitor {monitor_id}; verify the ID and retry"
                        )
                    })?;
                let mut stdout = io::stdout().lock();
                let monitor_identifier = format!("monitor {monitor_id}");
                let recovery = "the provider cancellation succeeded; check monitor status before retrying the cancellation";
                match format {
                    Format::Json => write_legal_json(&mut stdout, &response).map_err(|error| {
                        legal_output_error(
                            error,
                            "monitor cancellation",
                            &monitor_identifier,
                            recovery,
                        )
                    })?,
                    Format::Text => {
                        print_legal_monitor(&mut stdout, &response).map_err(|error| {
                            legal_output_error(
                                anyhow::Error::new(error),
                                "monitor cancellation",
                                &monitor_identifier,
                                recovery,
                            )
                        })?
                    }
                }
                flush_legal_stdout(&mut stdout).map_err(|error| {
                    legal_output_error(error, "monitor cancellation", &monitor_identifier, recovery)
                })?;
                Ok(())
            }
        },
        LegalCommand::Mcp(LegalMcpArgs { source }) => run_legal_mcp(legal_source(source)),
    }
}

/// Launch `hacienda-legal-mcp`, the source-pinned stdio MCP binary shipped by the
/// provider crate.
///
/// The child inherits the process environment, so the API key is never passed on the
/// command line and stays server-side; only the source pin is injected. The enable flag
/// is checked here as well as in the child's own `LegalResearchClient::from_env()`, so a
/// disabled add-on fails immediately with a usable message instead of starting a server
/// that can only return errors for every tool call.
fn run_legal_mcp(source: LegalSource) -> Result<()> {
    if std::env::var(LEGAL_RESEARCH_ENABLED_ENV).ok().as_deref() != Some("true") {
        return Err(legal_error(&LegalError::Disabled));
    }
    let mut command = std::process::Command::new(legal_mcp_binary());
    command.env("HACIENDA_LEGAL_SOURCE", source.tool_prefix());
    exec_legal_mcp(command)
}

/// Prefer the provider binary installed next to this executable (an install or a
/// workspace build puts both there); fall back to PATH for development shells.
fn legal_mcp_binary() -> PathBuf {
    let name = format!("hacienda-legal-mcp{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(candidate) = exe.parent().map(|dir| dir.join(&name)) {
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(name)
}

#[cfg(unix)]
fn exec_legal_mcp(mut command: std::process::Command) -> Result<()> {
    use std::os::unix::process::CommandExt;
    // Replacing this process keeps the MCP client's stdio pipes, exit code and signals
    // attached to the server rather than to a wrapper. Returns only on failure.
    Err(command.exec()).context(
        "starting the legal research MCP server (build it with `cargo build -p \
         hacienda-legal --bin hacienda-legal-mcp`, or put it on PATH)",
    )
}

#[cfg(not(unix))]
fn exec_legal_mcp(mut command: std::process::Command) -> Result<()> {
    let status = command
        .status()
        .context("starting the legal research MCP server")?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("legal research MCP server exited with {status}")
    }
}

/// Run `hacienda serve` — the HTTP API of the integration design §5.
pub async fn run_serve(
    args: ServeArgs,
    config_path: Option<PathBuf>,
    config_json: Option<String>,
) -> Result<()> {
    let config = load_config(config_path, config_json, None, None)?;

    let claude_messages_provider = build_anthropic_messages_provider().await?;
    // No server-side inference credential: Codex sends its ChatGPT bearer and
    // account header per request and the gateway forwards both upstream.
    let codex_responses_provider = task::spawn_blocking(CodexResponsesHttpClientProvider::from_env)
        .await
        .context("constructing Codex Responses provider")?
        .map_err(|_| anyhow::anyhow!("invalid Codex Responses gateway configuration"))?;
    let rag_egress = read_optional_env(RAG_LLM_BASE_URL_ENV)?;

    let viewer_enabled = args.viewer_dir.is_some();
    let codex_gateway_enabled = codex_responses_provider.is_some();
    let codex_surface_enabled = codex_gateway_enabled || viewer_enabled;
    // The /mod/* routes are always mounted, but they cannot receive any projection
    // mappings unless the Claude Messages provider is configured. Keep authenticated
    // non-loopback serves available when that local-only surface cannot operate.
    let claude_surface_enabled = claude_messages_provider.is_some();
    let local_secret = read_optional_env(LOCAL_GATEWAY_SECRET_ENV)?;
    validate_local_gateway_secret(local_secret.as_deref(), codex_surface_enabled)?;

    // Before the socket, not after: a bind that succeeds and is then torn down has
    // already been reachable.
    check_bind_policy(args.bind, &config.auth)?;
    check_loopback_bind_for_local_surfaces(
        args.bind,
        codex_surface_enabled,
        claude_surface_enabled,
    )?;

    let auth = AuthState::from_config(&config.auth).context("building the auth state")?;
    let auth_enabled = config.auth.enabled;

    let facade = Arc::new(build_facade(config).context("building the facade")?);
    // RUNTIME LIMITATION: this is the only in-repo ApiState constructor and it
    // has no Postgres pool or migration step, so job state is in-memory only and
    // every queued/running job is lost on restart. `PostgresJobStore` exists but
    // cannot be wired here without adding DB configuration; do not describe this
    // server's job tracking as durable. Embedders that build and migrate a pool
    // can inject it with `ApiState::with_job_store` instead.
    let jobs = InMemoryJobStore::new().into_arc();
    // In-memory by default, same precedent as `jobs` above: durable is a caller
    // decision (embed a `PgVectorStore` instead), not this command's to make.
    let rag_store: Arc<dyn hacienda_rag::RagStore> = Arc::new(InMemoryVectorStore::new("default"));
    // GraphRAG is enabled together with the vector store: this CLI has no graph
    // configuration/pool, so the graph is ephemeral like `jobs`/the vector
    // store. An embedding host can attach a durable `SqliteGraphStore` instead.
    let graph_store: Arc<dyn hacienda_rag::GraphStore> = Arc::new(InMemoryGraphStore::default());
    // The builder is the host's job-store injection seam. Here it receives the
    // in-memory store above; a host with a migrated Postgres pool would pass a
    // `PostgresJobStore` instead and get the same retention/retry policy.
    let state = ApiState::new(facade, Arc::clone(&jobs), auth, ApiLimits::default())
        .with_job_store(jobs)
        .with_rag_store(rag_store)
        .with_graph_store(graph_store);
    let state = match rag_egress {
        Some(endpoint) => state.with_rag_egress_allowlist([endpoint]),
        None => state,
    };
    let state = match claude_messages_provider {
        Some(provider) => state.with_claude_messages_provider(provider),
        None => state,
    };
    let state = match codex_responses_provider {
        Some(provider) => state.with_codex_responses_provider(Arc::new(provider)),
        None => state,
    };
    let state = match local_secret {
        Some(secret) => state.with_codex_gateway_secret(secret),
        None => state,
    };
    let state = match args.viewer_dir {
        Some(dir) => state.with_viewer_assets(dir),
        None => state,
    };

    let listener = tokio::net::TcpListener::bind(args.bind)
        .await
        .with_context(|| format!("binding {}", args.bind))?;
    let local_addr = listener.local_addr().context("reading the bound address")?;

    // stderr, not stdout: stdout is where the other subcommands write machine-readable
    // output, and `serve` should compose with them without polluting a pipe.
    eprintln!("hacienda serving on http://{local_addr}");
    eprintln!(
        "  authentication: {}",
        if auth_enabled {
            "enabled"
        } else {
            "DISABLED — every caller is trusted (loopback only)"
        }
    );
    // Operator-visible statement of the limitation above: a restart clears the
    // job registry, so polling a previously accepted job id returns 404.
    eprintln!("  job state: in-memory (NOT durable — queued jobs are lost on restart)");
    eprintln!(
        "  codex responses gateway: {}",
        if codex_gateway_enabled {
            "enabled (X-Hacienda-Gateway-Token local secret; ChatGPT credential forwarded)"
        } else {
            "disabled (set HACIENDA_CODEX_RESPONSES_ENDPOINT)"
        }
    );
    if viewer_enabled {
        eprintln!("  codex viewer: http://{local_addr}/viewer (same origin, loopback only)");
    }

    // ConnectInfo is required by the /mod/* handlers, which decide locality
    // from the real TCP peer rather than a client-supplied Host/Origin header.
    // Without this, the extractor fails closed and no Mod route can be used.
    axum::serve(
        listener,
        hacienda_api::router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .context("serving the API")
}

/// Build an EmailConfig from an optional TOML file, falling back to an
/// environment-driven IMAP/Maildir config.
fn build_email_config(path: Option<&std::path::Path>) -> Result<hacienda_email::EmailConfig> {
    if let Some(path) = path {
        return hacienda_email::config::load_config_with_secrets(
            path.to_str().context("email config path is not UTF-8")?,
        )
        .context("loading email config");
    }
    // Default: Maildir rooted at a configurable path, or IMAP when creds exist.
    let maildir = std::env::var("HACIENDA_EMAIL_MAILDIR").unwrap_or_else(|_| {
        dirs::home_dir()
            .map(|h| {
                h.join(".local/share/himalaya/mail")
                    .to_string_lossy()
                    .into_owned()
            })
            .unwrap_or_else(|| "./email-archive".to_string())
    });
    Ok(hacienda_email::EmailConfig {
        backend: hacienda_email::config::EmailBackend::Maildir { path: maildir },
        account: std::env::var("HACIENDA_EMAIL_ACCOUNT").unwrap_or_else(|_| "default".to_string()),
        ..Default::default()
    })
}

/// Run an email processing command.
pub async fn run_email(args: crate::cli::EmailArgs) -> Result<()> {
    use crate::cli::{EmailCommand, EmailPrivacyMode};
    use hacienda_email::{
        pii::PiiEngine, EmailDestination, EmailOperation, EmailProcessor, EmailRequest,
        EmailSource, PipelineStep,
    };

    let config = build_email_config(args.email_config.as_deref())?;
    let mode = match &args.command {
        EmailCommand::Redact { mode, .. } => *mode,
        _ => EmailPrivacyMode::Redact,
    };
    let mut config = config;
    config.redaction.mode = match mode {
        EmailPrivacyMode::Redact => hacienda_email::PrivacyMode::Redact,
        EmailPrivacyMode::Pseudonymize => hacienda_email::PrivacyMode::Pseudonymize,
    };

    // In-process caller: the host facade owns the key resolver and audit store.
    // Metadata projection needs a resolvable tenant key in both privacy modes
    // (P0.5); there is no local hash fallback.
    let pii = PiiEngine::for_local_use(PiiEngine::local_config(), Arc::new(EnvKeyResolver::new()))
        .context("initialising shared PII authority for email")?;
    let processor = EmailProcessor::new(config, pii)
        .await
        .context("initialising email processor")?;

    let (operation, label) = match args.command {
        EmailCommand::Archive {
            source,
            output,
            since,
        } => (
            EmailOperation::Archive {
                source: EmailSource::Maildir { path: source },
                destination: EmailDestination::Maildir { path: output },
                since,
                before: None,
                mailbox: Some("INBOX".to_string()),
                include_attachments: true,
            },
            "Archived",
        ),
        EmailCommand::Ner { source, output } => (
            EmailOperation::ExtractNER {
                source: EmailSource::Maildir { path: source },
                output,
                model: None,
            },
            "NER entities extracted",
        ),
        EmailCommand::Redact { source, output, .. } => (
            EmailOperation::Redact {
                source: EmailSource::Maildir { path: source },
                destination: EmailDestination::Maildir { path: output },
                rules: None,
            },
            "Redacted",
        ),
        EmailCommand::Index { source, index } => (
            EmailOperation::IndexForRag {
                source: EmailSource::Maildir { path: source },
                index_name: index,
                chunk_size: None,
            },
            "Chunks prepared (redaction enforced before indexing)",
        ),
        EmailCommand::Pipeline { source, output } => (
            EmailOperation::Pipeline {
                source: EmailSource::Maildir { path: source },
                destination: EmailDestination::Maildir { path: output },
                steps: vec![
                    PipelineStep::Archive,
                    PipelineStep::ExtractAttachments,
                    PipelineStep::Ner,
                    PipelineStep::RagIndex,
                    PipelineStep::Redact,
                ],
            },
            "Pipeline completed",
        ),
    };

    let response = processor
        .process(
            EmailRequest {
                operation,
                config_overrides: None,
            },
            Caller::Trusted,
        )
        .await
        .context("processing emails")?;

    println!("{label}: {} items", response.processed_count);
    if let Some(path) = &response.output_path {
        println!("Output: {path}");
    }
    if let Some(stats) = &response.redaction_stats {
        println!("Redactions: {} total", stats.total_redactions);
        for (category, count) in &stats.by_type {
            println!("  {category}: {count}");
        }
    }
    if let Some(stats) = &response.rag_stats {
        println!(
            "RAG chunks: {} (vectors indexed: {})",
            stats.chunks_created, stats.vectors_indexed
        );
    }
    for err in &response.errors {
        eprintln!("Warning: {err}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        check_bind_policy, check_loopback_bind_for_local_surfaces, legal_error, legal_output_error,
        build_anthropic_messages_provider_from_config, parse_anthropic_messages_config,
        print_legal_task_run, validate_local_gateway_secret, AnthropicMessagesConfig,
        DEFAULT_ANTHROPIC_MESSAGES_ENDPOINT, PLACEHOLDER_STATIC_TOKEN,
    };
    use hacienda_core::auth::authn::{AuthConfig, StaticTokenConfig, TokenResolverType};
    use hacienda_legal::{LegalSource, LegalTaskRunResponse};
    use std::io::{self, Write};
    use std::net::SocketAddr;

    struct BrokenWriter;

    impl Write for BrokenWriter {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed pipe"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed pipe"))
        }
    }

    #[test]
    fn legal_task_run_receipt_propagates_stdout_write_failure() {
        let response = LegalTaskRunResponse {
            run_id: "run-123".to_owned(),
            source: LegalSource::Eurlex,
            status: "queued".to_owned(),
        };

        let error = print_legal_task_run(&mut BrokenWriter, &response)
            .expect_err("a closed stdout pipe must be reported");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn legal_output_error_keeps_the_write_failure_as_its_cause() {
        let output_failure = io::Error::new(io::ErrorKind::BrokenPipe, "closed pipe");
        let error = legal_output_error(
            output_failure,
            "monitor cancellation",
            "monitor monitor-123",
            "the provider cancellation succeeded; check status before retrying",
        );

        let message = format!("{error:#}");
        assert!(message.contains("monitor cancellation"), "{message}");
        assert!(message.contains("monitor-123"), "{message}");
        assert!(
            message.contains("provider cancellation succeeded"),
            "{message}"
        );
        assert!(
            error
                .chain()
                .any(|cause| cause.to_string() == "closed pipe"),
            "original output error must remain in the error chain: {message}"
        );
    }

    #[test]
    fn idempotency_lookup_limit_message_is_actionable_without_promising_recovery() {
        let message = legal_error(&hacienda_legal::LegalError::IdempotencyLookupLimit).to_string();
        assert!(message.contains("retry later with the same idempotency key"));
        assert!(message.contains("may reach the limit again"));
    }

    #[test]
    fn local_secret_validation_rejects_missing_and_short_values() {
        assert!(validate_local_gateway_secret(None, false).is_ok());
        assert!(validate_local_gateway_secret(None, true).is_err());
        assert!(validate_local_gateway_secret(Some("short"), true).is_err());
        assert!(validate_local_gateway_secret(Some("local-secret-123456"), true).is_ok());
    }

    #[test]
    fn codex_surface_requires_loopback_bind() {
        let local = check_loopback_bind_for_local_surfaces;
        assert!(local(addr("127.0.0.1:8787"), true, false).is_ok());
        assert!(local(addr("[::1]:8787"), true, false).is_ok());
        assert!(local(addr("0.0.0.0:8787"), true, false).is_err());
        assert!(local(addr("192.168.1.2:8787"), true, false).is_err());
        assert!(local(addr("0.0.0.0:8787"), false, false).is_ok());
    }

    #[test]
    fn claude_mod_surface_requires_loopback_bind() {
        // When the Claude Messages provider is configured, the /mod/* routes can
        // publish original-revealing mappings and must stay on loopback.
        let local = check_loopback_bind_for_local_surfaces;
        assert!(local(addr("127.0.0.1:8787"), false, true).is_ok());
        assert!(local(addr("127.0.0.53:8787"), false, true).is_ok());
        assert!(local(addr("[::1]:8787"), false, true).is_ok());
        assert!(local(addr("0.0.0.0:8787"), false, true).is_err());
        assert!(local(addr("192.168.1.2:8787"), false, true).is_err());
        assert!(local(addr("0.0.0.0:8787"), true, true).is_err());
        // Without the Claude provider, the Mod routes cannot receive mappings and
        // must not block an otherwise authenticated API bind.
        assert!(local(addr("0.0.0.0:8787"), false, false).is_ok());
    }

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn auth(enabled: bool) -> AuthConfig {
        AuthConfig {
            enabled,
            resolver: TokenResolverType::Memory,
            static_tokens: Vec::new(),
        }
    }

    fn auth_with_token(token: &str) -> AuthConfig {
        AuthConfig {
            enabled: true,
            resolver: TokenResolverType::Memory,
            static_tokens: vec![StaticTokenConfig {
                id: "replace-me".to_string(),
                token: token.to_string(),
                principal_id: "replace-me".to_string(),
                principal_name: None,
                capabilities: vec!["documents:process".to_string()],
                expires_at: None,
            }],
        }
    }

    #[test]
    fn anthropic_messages_gateway_is_disabled_without_configuration() {
        assert!(parse_anthropic_messages_config(None, None)
            .unwrap()
            .is_none());
    }

    #[test]
    fn anthropic_messages_gateway_uses_the_default_endpoint_for_a_key_only() {
        let config = parse_anthropic_messages_config(Some("secret"), None)
            .expect("a key is sufficient with the default endpoint")
            .expect("key-only configuration should enable the gateway");
        assert_eq!(config.endpoint, DEFAULT_ANTHROPIC_MESSAGES_ENDPOINT);
        assert_eq!(config.api_key, "secret");
    }

    #[test]
    fn anthropic_messages_gateway_rejects_incomplete_configuration() {
        assert!(parse_anthropic_messages_config(None, Some("https://example.test")).is_err());
        assert!(parse_anthropic_messages_config(Some("   "), None).is_err());
        assert!(parse_anthropic_messages_config(Some("secret"), Some("   ")).is_err());
    }

    #[test]
    fn anthropic_messages_gateway_preserves_a_configured_endpoint() {
        let config = parse_anthropic_messages_config(
            Some("secret"),
            Some("http://127.0.0.1:8080/v1/messages"),
        )
        .expect("a non-empty endpoint should be accepted by parsing")
        .expect("configured key and endpoint should enable the gateway");
        assert_eq!(config.endpoint, "http://127.0.0.1:8080/v1/messages");
    }

    #[tokio::test]
    async fn anthropic_messages_blocking_client_is_built_outside_the_runtime_thread() {
        let provider = build_anthropic_messages_provider_from_config(AnthropicMessagesConfig {
            endpoint: "http://127.0.0.1:8080/v1/messages".to_owned(),
            api_key: "synthetic-provider-key".to_owned(),
        })
        .await;

        assert!(provider.is_ok());
    }

    /// The default is loopback, so the common case must not need auth configured.
    #[test]
    fn should_allow_loopback_without_authentication() {
        assert!(check_bind_policy(addr("127.0.0.1:8787"), &auth(false)).is_ok());
        assert!(check_bind_policy(addr("[::1]:8787"), &auth(false)).is_ok());
        // 127.0.0.0/8 in full, not just 127.0.0.1.
        assert!(check_bind_policy(addr("127.0.0.53:8787"), &auth(false)).is_ok());
    }

    /// The whole point of the check. `0.0.0.0` and `::` are the spellings a container
    /// setup reaches for, which is exactly when an unauthenticated API becomes reachable.
    #[test]
    fn should_refuse_a_network_reachable_bind_when_authentication_is_disabled() {
        for spelling in ["0.0.0.0:8787", "[::]:8787", "192.168.1.10:8787"] {
            let error = check_bind_policy(addr(spelling), &auth(false))
                .expect_err("binding {spelling} without auth must be refused");
            let message = error.to_string();
            assert!(
                message.contains("[auth]"),
                "the refusal must tell the operator how to proceed, got: {message}"
            );
        }
    }

    /// Enabling authentication is the sanctioned way to serve on a network address —
    /// otherwise the check above would be indistinguishable from "never bind publicly".
    #[test]
    fn should_allow_a_network_reachable_bind_once_authentication_is_enabled() {
        assert!(check_bind_policy(addr("0.0.0.0:8787"), &auth(true)).is_ok());
        assert!(check_bind_policy(addr("192.168.1.10:8787"), &auth(true)).is_ok());
    }

    /// The gap `config/production.toml`'s placeholder token left open: a network-reachable
    /// bind with auth "enabled" but the publicly-known literal still in place is no safer
    /// than no auth at all.
    #[test]
    fn should_refuse_a_network_reachable_bind_when_a_static_token_is_still_the_placeholder() {
        let error = check_bind_policy(
            addr("0.0.0.0:8787"),
            &auth_with_token(PLACEHOLDER_STATIC_TOKEN),
        )
        .expect_err("binding with the placeholder token must be refused");
        let message = error.to_string();
        assert!(
            message.contains("placeholder"),
            "the refusal must name the reason, got: {message}"
        );
    }

    /// Once the operator has actually replaced the token, the same bind must succeed —
    /// this check must never fire on a real, private secret.
    #[test]
    fn should_allow_a_network_reachable_bind_once_the_placeholder_token_is_replaced() {
        assert!(check_bind_policy(addr("0.0.0.0:8787"), &auth_with_token("a-real-secret")).is_ok());
    }

    /// Loopback is exempt from every check above, placeholder token included — replacing
    /// the token is only required once the API is actually network-reachable.
    #[test]
    fn should_allow_loopback_even_with_the_placeholder_token() {
        assert!(check_bind_policy(
            addr("127.0.0.1:8787"),
            &auth_with_token(PLACEHOLDER_STATIC_TOKEN)
        )
        .is_ok());
    }
}
