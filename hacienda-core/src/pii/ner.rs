//! Statistical PII detection, delegated to an xberg NER backend.
//!
//! hacienda does not implement inference. It consumes [`xberg::text::ner::NerBackend`],
//! which is what the `pii-fastino` stub this replaced never did — that stub returned an
//! empty vector, so the model half of the pipeline detected nothing.

use crate::pii::types::{ModelEntity, PiiCategory};
use crate::pii::PiiError;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use xberg::text::ner::NerBackend;
use xberg::types::entity::{Entity, EntityCategory};

#[cfg(any(feature = "ner-candle", feature = "ner-candle-wasm"))]
struct BoundedCandleBackend {
    model: std::sync::Mutex<xberg_gliner::candle::Gliner2Candle>,
    limits: xberg_gliner::candle::InferenceLimits,
}

#[cfg(any(feature = "ner-candle", feature = "ner-candle-wasm"))]
impl BoundedCandleBackend {
    fn new(model: xberg_gliner::candle::Gliner2Candle) -> Self {
        Self {
            model: std::sync::Mutex::new(model),
            limits: xberg_gliner::candle::InferenceLimits::default(),
        }
    }
}

#[cfg(any(feature = "ner-candle", feature = "ner-candle-wasm"))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
impl NerBackend for BoundedCandleBackend {
    async fn detect(
        &self,
        text: &str,
        categories: &[EntityCategory],
    ) -> xberg::Result<Vec<Entity>> {
        let request_started = std::time::Instant::now();
        if text.len() > self.limits.max_input_bytes {
            return Err(xberg::XbergError::Plugin {
                message: format!(
                    "GLiNER2 request is {} bytes; limit is {}",
                    text.len(),
                    self.limits.max_input_bytes
                ),
                plugin_name: "ner-candle".into(),
            });
        }
        let labels: Vec<&str> = if categories.is_empty() {
            vec![
                "person",
                "organization",
                "location",
                "email",
                "phone",
                "date",
                "time",
                "money",
                "percent",
                "url",
            ]
        } else {
            categories.iter().map(category_to_gliner_label).collect()
        };
        let model = self.model.lock().map_err(|_| xberg::XbergError::Plugin {
            message: "Hacienda Candle GLiNER2 model mutex poisoned".into(),
            plugin_name: "ner-candle".into(),
        })?;
        let elapsed = request_started.elapsed();
        if elapsed >= self.limits.max_elapsed {
            return Err(xberg::XbergError::Plugin {
                message: "GLiNER2 request exceeded its elapsed-work budget".into(),
                plugin_name: "ner-candle".into(),
            });
        }
        let mut limits = self.limits.clone();
        limits.max_elapsed = limits.max_elapsed.saturating_sub(elapsed);
        #[cfg(not(target_arch = "wasm32"))]
        let inference = || model.extract_ner_bounded(text, &labels, 0.5, &limits);
        #[cfg(not(target_arch = "wasm32"))]
        let spans = if tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            matches!(
                handle.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            )
        }) {
            tokio::task::block_in_place(inference)
        } else {
            inference()
        };
        #[cfg(target_arch = "wasm32")]
        let spans = model.extract_ner_bounded(text, &labels, 0.5, &limits);
        let spans = spans.map_err(|source| xberg::XbergError::Plugin {
            message: format!("bounded Candle GLiNER2 inference: {source}"),
            plugin_name: "ner-candle".into(),
        })?;
        let entities: Vec<Entity> = spans
            .into_iter()
            .map(|span| {
                let (start, end) = span.offsets();
                Ok(Entity {
                    category: EntityCategory::from(span.class().to_owned()),
                    text: span.text().to_owned(),
                    start: u32::try_from(start).map_err(|_| xberg::XbergError::Plugin {
                        message: "GLiNER2 span start exceeds Xberg's byte-offset range".into(),
                        plugin_name: "ner-candle".into(),
                    })?,
                    end: u32::try_from(end).map_err(|_| xberg::XbergError::Plugin {
                        message: "GLiNER2 span end exceeds Xberg's byte-offset range".into(),
                        plugin_name: "ner-candle".into(),
                    })?,
                    confidence: Some(span.probability()),
                })
            })
            .collect::<xberg::Result<_>>()?;
        if request_started.elapsed() > self.limits.max_elapsed {
            return Err(xberg::XbergError::Plugin {
                message: "GLiNER2 request exceeded its elapsed-work budget".into(),
                plugin_name: "ner-candle".into(),
            });
        }
        Ok(entities)
    }
}

#[cfg(any(feature = "ner-candle", feature = "ner-candle-wasm"))]
fn category_to_gliner_label(category: &EntityCategory) -> &str {
    match category {
        EntityCategory::Person => "person",
        EntityCategory::Organization => "organization",
        EntityCategory::Location => "location",
        EntityCategory::Date => "date",
        EntityCategory::Time => "time",
        EntityCategory::Money => "money",
        EntityCategory::Percent => "percent",
        EntityCategory::Email => "email",
        EntityCategory::Phone => "phone",
        EntityCategory::Url => "url",
        EntityCategory::Custom(label) => label,
    }
}

/// Categories requested from the backend when a caller does not narrow the set.
///
/// `pub(crate)` rather than private: `pipeline::load_detector`'s `ner-candle` arm needs
/// to *extend* this set with a configured vertical's labels rather than replace it —
/// see [`categories_with_vertical`].
pub(crate) const DEFAULT_CATEGORIES: &[EntityCategory] = &[
    EntityCategory::Person,
    EntityCategory::Organization,
    EntityCategory::Location,
    EntityCategory::Email,
    EntityCategory::Phone,
];

/// Runtime identity of the NER backend a detector actually holds.
///
/// This lives on the detector, not in a process-global cell: two surfaces in one
/// process can load two different verified models, and a single global would
/// silently report whichever loaded first. It also separates "a model is loaded"
/// from "that model has a pinned registry id" — an unpinned/private model from
/// `from_candle_local` is still model-backed even though it has no id to report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NerRuntimeState {
    /// A real model backend is loaded (native Candle or wasm Candle), whether or
    /// not it carries a pinned registry id.
    pub model_loaded: bool,
    /// Pinned id from a verified load; `None` for unpinned/private models and for
    /// regex-only surfaces that never built a detector.
    pub model_id: Option<Arc<str>>,
}

impl NerRuntimeState {
    /// No model backend in use: regex-only, or a reporting surface that never
    /// constructed a facade (e.g. `hacienda capabilities`).
    pub fn unavailable() -> Self {
        Self {
            model_loaded: false,
            model_id: None,
        }
    }

    #[cfg(any(test, feature = "ner-candle", feature = "ner-candle-wasm"))]
    pub(crate) fn loaded(model_id: Option<Arc<str>>) -> Self {
        Self {
            model_loaded: true,
            model_id,
        }
    }
}

/// [`DEFAULT_CATEGORIES`], extended with `vertical`'s labels as `EntityCategory::Custom`
/// entries when one is configured.
///
/// The base five are always kept: a vertical only adds detectable labels, it never
/// narrows what the base pipeline finds — a finance vertical must still find people.
/// This is a free function rather than inline in `pipeline::load_detector` so the
/// "extend, don't replace" behaviour can be unit-tested directly, without a real model
/// directory: `load_detector`'s `ner-candle` arm is gated on `not(target_arch =
/// "wasm32")` and needs real weights on disk to run at all, which this workspace's test
/// sandbox does not have.
///
/// `cfg`-gated to match its only callers (`load_detector`'s `ner-candle` arm, and
/// tests) — without this, a default-feature (`ner-candle` off) non-test build of
/// `hacienda-core` sees no caller at all and emits a `dead_code` warning.
#[cfg(any(test, all(feature = "ner-candle", not(target_arch = "wasm32"))))]
pub(crate) fn categories_with_vertical(
    vertical: Option<&crate::pii::config::VerticalConfig>,
) -> Vec<EntityCategory> {
    let mut categories = DEFAULT_CATEGORIES.to_vec();
    if let Some(vertical) = vertical {
        categories.extend(vertical.labels.iter().cloned().map(EntityCategory::Custom));
    }
    categories
}

/// Runs an xberg NER backend and maps its entities into pipeline spans.
///
/// `Clone` is cheap (P3a): `backend` is already behind an `Arc`, and `categories`/
/// `threshold` are small owned data. This is what lets [`HaciendaFacade`]
/// (`hacienda-core/src/facade.rs`) build one detector once and construct a second,
/// per-tenant [`crate::pii::PiiPipeline`] from a clone of it without reloading the NER
/// backend's model weights.
///
/// [`HaciendaFacade`]: crate::HaciendaFacade
#[derive(Clone)]
pub struct NerDetector {
    backend: Arc<dyn NerBackend>,
    categories: Vec<EntityCategory>,
    threshold: f32,
    /// Identity of the backend this detector holds. Reporting surfaces read it
    /// from the detector they actually use instead of a process-global guess.
    runtime: NerRuntimeState,
}

impl NerDetector {
    /// Wrap any xberg NER backend without claiming a loaded model.
    ///
    /// Model-loading constructors below override this via [`Self::with_runtime`].
    /// Callers supplying their own backend (e.g. test stubs) are regex-only from
    /// the capability report's point of view until they state otherwise.
    pub fn new(backend: Arc<dyn NerBackend>) -> Self {
        Self::with_runtime(backend, NerRuntimeState::unavailable())
    }

    fn with_runtime(backend: Arc<dyn NerBackend>, runtime: NerRuntimeState) -> Self {
        Self {
            backend,
            categories: DEFAULT_CATEGORIES.to_vec(),
            threshold: 0.0,
            runtime,
        }
    }

    /// Runtime identity of the backend this detector actually holds.
    pub fn runtime_state(&self) -> NerRuntimeState {
        self.runtime.clone()
    }

    /// Restrict detection to `categories`. An empty slice means "whatever the backend finds".
    pub fn with_categories(mut self, categories: Vec<EntityCategory>) -> Self {
        self.categories = categories;
        self
    }

    /// Drop entities the backend scores below `threshold`.
    ///
    /// Entities without a confidence score are kept: a backend that does not report
    /// confidence should not be silently filtered to nothing.
    ///
    /// # Candle GLiNER threshold floor
    ///
    /// The pinned Xberg Candle backend hard-codes an internal
    /// threshold of `0.5` before `NerDetector`'s own filter runs. Consequently
    /// `with_threshold` can only ever *raise* the effective threshold above `0.5`;
    /// it can never lower it. Entities the Candle backend scores below `0.5` are
    /// invisible at any configured threshold, so every recall figure measured
    /// through this detector is *truncated recall at 0.5*, not recall. This is an
    /// upstream xberg limitation, not something this crate can work around without
    /// using Hacienda's bounded backend.
    pub fn with_threshold(mut self, threshold: f32) -> Self {
        self.threshold = threshold;
        self
    }

    /// The entity categories this detector is configured to request from the backend.
    pub(crate) fn configured_categories(&self) -> &[EntityCategory] {
        &self.categories
    }

    /// Load the Candle GLiNER2 backend from a local model directory, optionally
    /// merging a LoRA adapter.
    ///
    /// Backends are cached process-wide by `(model_dir, lora_adapter_dir)`, so the
    /// model-load and adapter-merge cost is paid once per pair rather than per document.
    ///
    /// When `expected_weights_hash` is `Some`, the blake3 digest is checked against
    /// the exact bytes handed to Candle, and the backend is built from those same
    /// bytes via the uncached in-memory loader. A mismatch aborts with
    /// [`PiiError::Ner`] so a tampered or corrupted model can never be executed.
    /// That path intentionally rejects a LoRA adapter: merged adapter bytes cannot
    /// be bound to the base-weights digest, so verification must fail closed.
    ///
    /// Without a hash, the resulting detector reports `runtime_ready = true` with
    /// no model id: a privately fine-tuned/unpinned model is still model-backed
    /// even though there is no registry identity to report.
    ///
    /// # Errors
    ///
    /// Returns [`PiiError::Ner`] if the model or adapter cannot be loaded, or if
    /// `expected_weights_hash` is set and the weights digest does not match.
    #[cfg(all(feature = "ner-candle", not(target_arch = "wasm32")))]
    pub fn from_candle_local(
        model_dir: &std::path::Path,
        lora_adapter_dir: Option<&std::path::Path>,
        expected_weights_hash: Option<&str>,
    ) -> Result<Self, PiiError> {
        let backend = if let Some(expected) = expected_weights_hash {
            if lora_adapter_dir.is_some() {
                return Err(PiiError::Ner {
                    message: "weights-hash verification does not support LoRA adapters".into(),
                    source: Box::new(xberg::XbergError::Io(std::io::Error::other(
                        "unverified adapter bytes",
                    ))),
                });
            }
            Self::load_hashed_backend(model_dir, expected)?
        } else {
            load_bounded_candle_backend(model_dir, lora_adapter_dir)?
        };
        Ok(Self::with_runtime(backend, NerRuntimeState::loaded(None)))
    }

    /// Read the model files once, verify the weights digest, then build the backend
    /// from those very bytes. The path-keyed process cache is deliberately bypassed:
    /// it could otherwise return an earlier backend built from different weights.
    #[cfg(all(feature = "ner-candle", not(target_arch = "wasm32")))]
    fn load_hashed_backend(
        model_dir: &std::path::Path,
        expected: &str,
    ) -> Result<Arc<dyn NerBackend>, PiiError> {
        let read = |relative: &std::path::Path| {
            let path = model_dir.join(relative);
            std::fs::read(&path).map_err(|source| PiiError::Ner {
                message: format!("reading model asset from {}", path.display()),
                source: Box::new(xberg::XbergError::Io(source)),
            })
        };
        let weights = read(std::path::Path::new("model.safetensors"))?;
        let digest = blake3::hash(&weights).to_hex().to_string();
        if digest != expected {
            return Err(PiiError::Ner {
                message: format!(
                    "model weights integrity check failed: expected {}, got {}",
                    expected, digest
                ),
                source: Box::new(xberg::XbergError::Io(std::io::Error::other(
                    "weights hash mismatch",
                ))),
            });
        }
        let tokenizer = read(std::path::Path::new("tokenizer.json"))?;
        let nested_config = std::path::Path::new("encoder_config").join("config.json");
        let config_path = if model_dir.join(&nested_config).exists() {
            nested_config
        } else {
            std::path::Path::new("config.json").into()
        };
        let encoder_config = read(&config_path)?;
        let model =
            xberg_gliner::candle::Gliner2Candle::from_bytes(&weights, &tokenizer, &encoder_config)
                .map_err(|source| PiiError::Ner {
                    message: format!(
                        "loading verified Candle GLiNER2 from {}",
                        model_dir.display()
                    ),
                    source: Box::new(xberg::XbergError::Plugin {
                        message: source.to_string(),
                        plugin_name: "ner-candle".into(),
                    }),
                })?;
        Ok(Arc::new(BoundedCandleBackend::new(model)) as Arc<dyn NerBackend>)
    }

    /// Load a pinned GLiNER2 model, verifying the local directory against the
    /// shared registry before any bytes reach Candle.
    ///
    /// The host still owns download and caching; this guard only enforces the
    /// integrity contract at the seam. Unpinned/private models should use
    /// [`from_candle_local`](Self::from_candle_local) directly.
    ///
    /// The load deliberately bypasses xberg's path-keyed backend cache: that cache
    /// can hold a backend built from earlier bytes at the same directory, so reusing
    /// it after verification would verify one set of weights and run another. A
    /// verified load always builds a fresh backend from the directory just verified,
    /// never from that cache.
    #[cfg(all(feature = "ner-candle", not(target_arch = "wasm32")))]
    pub fn from_candle_local_verified(
        model_dir: &std::path::Path,
        lora_adapter_dir: Option<&std::path::Path>,
        model_id: &str,
    ) -> Result<Self, PiiError> {
        let backend = verified_load(
            || {
                hacienda_model_assets::verify_dir(model_id, model_dir).map_err(|source| {
                    PiiError::ModelIntegrity {
                        model_id: model_id.to_owned(),
                        source: Box::new(source),
                    }
                })
            },
            || {
                let backend = build_bounded_candle_backend(model_dir, lora_adapter_dir)?;
                Ok(backend as Arc<dyn NerBackend>)
            },
        )?;
        Ok(Self::with_runtime(
            backend,
            NerRuntimeState::loaded(Some(Arc::from(model_id))),
        ))
    }

    /// [`from_candle_local`](Self::from_candle_local)'s wasm32 sibling: loads the same
    /// Candle GLiNER2 backend from in-memory bytes rather than a filesystem model
    /// directory — a browser has no disk to read `model_dir` from. The caller (Studio)
    /// already fetches and IndexedDB-caches these three buffers for its own NER pass;
    /// this does not fetch anything itself.
    ///
    /// # Errors
    ///
    /// Returns [`PiiError::Ner`] if the model bytes cannot be loaded, or if
    /// `expected_weights_hash` is set and the weights digest does not match.
    #[cfg(all(target_arch = "wasm32", feature = "ner-candle-wasm"))]
    pub fn from_candle_bytes(
        weights: &[u8],
        tokenizer_json: &[u8],
        encoder_config_json: &[u8],
        expected_weights_hash: Option<&str>,
    ) -> Result<Self, PiiError> {
        if let Some(expected) = expected_weights_hash {
            let digest = blake3::hash(weights).to_hex().to_string();
            if digest != expected {
                return Err(PiiError::Ner {
                    message: format!(
                        "model weights integrity check failed: expected {}, got {}",
                        expected, digest
                    ),
                    source: Box::new(xberg::XbergError::Io(std::io::Error::other(
                        "weights hash mismatch",
                    ))),
                });
            }
        }
        let model = xberg_gliner::candle::Gliner2Candle::from_bytes(
            weights,
            tokenizer_json,
            encoder_config_json,
        )
        .map_err(|source| PiiError::Ner {
            message: "loading Candle GLiNER2 from in-memory bytes".into(),
            source: Box::new(source),
        })?;
        Ok(Self::with_runtime(
            Arc::new(BoundedCandleBackend::new(model)),
            NerRuntimeState::loaded(None),
        ))
    }

    /// Detect entities in `text`.
    ///
    /// # Errors
    ///
    /// Returns [`PiiError::Ner`] if the backend fails.
    pub async fn detect(&self, text: &str) -> Result<Vec<ModelEntity>, PiiError> {
        if text.is_empty() {
            return Ok(Vec::new());
        }

        let entities = self
            .backend
            .detect(text, &self.categories)
            .await
            .map_err(|source| PiiError::Ner {
                message: "NER backend inference failed".into(),
                source: Box::new(source),
            })?;

        Ok(entities
            .into_iter()
            .filter(|e| e.confidence.is_none_or(|c| c >= self.threshold))
            .map(to_model_entity)
            .collect())
    }
}

#[cfg(all(feature = "ner-candle", not(target_arch = "wasm32")))]
fn load_bounded_candle_backend(
    model_dir: &std::path::Path,
    lora_adapter_dir: Option<&std::path::Path>,
) -> Result<Arc<dyn NerBackend>, PiiError> {
    use std::path::PathBuf;
    use std::sync::{OnceLock, RwLock};

    type CacheKey = (PathBuf, Option<PathBuf>);
    static CACHE: OnceLock<RwLock<Option<(CacheKey, Arc<BoundedCandleBackend>)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(None));
    let key = (model_dir.to_path_buf(), lora_adapter_dir.map(PathBuf::from));
    if let Some((_, backend)) = cache
        .read()
        .map_err(|_| PiiError::Ner {
            message: "bounded Candle GLiNER2 cache lock poisoned".into(),
            source: Box::new(xberg::XbergError::Io(std::io::Error::other(
                "model cache poisoned",
            ))),
        })?
        .as_ref()
        .filter(|(cached_key, _)| cached_key == &key)
        .cloned()
    {
        return Ok(backend);
    }

    let mut cache = cache.write().map_err(|_| PiiError::Ner {
        message: "bounded Candle GLiNER2 cache lock poisoned".into(),
        source: Box::new(xberg::XbergError::Io(std::io::Error::other(
            "model cache poisoned",
        ))),
    })?;
    if let Some((_, backend)) = cache
        .as_ref()
        .filter(|(cached_key, _)| cached_key == &key)
        .cloned()
    {
        return Ok(backend);
    }
    let backend = build_bounded_candle_backend(model_dir, lora_adapter_dir)?;
    *cache = Some((key, Arc::clone(&backend)));
    Ok(backend)
}

#[cfg(all(feature = "ner-candle", not(target_arch = "wasm32")))]
fn build_bounded_candle_backend(
    model_dir: &std::path::Path,
    lora_adapter_dir: Option<&std::path::Path>,
) -> Result<Arc<BoundedCandleBackend>, PiiError> {
    let mut model =
        xberg_gliner::candle::Gliner2Candle::from_local(model_dir).map_err(|source| {
            PiiError::Ner {
                message: format!(
                    "loading bounded Candle GLiNER2 from {}",
                    model_dir.display()
                ),
                source: Box::new(xberg::XbergError::Plugin {
                    message: source.to_string(),
                    plugin_name: "ner-candle".into(),
                }),
            }
        })?;
    if let Some(adapter_dir) = lora_adapter_dir {
        let adapter_name = adapter_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("adapter");
        model
            .load_adapter(adapter_name, adapter_dir)
            .map_err(|source| PiiError::Ner {
                message: format!(
                    "loading Candle GLiNER2 adapter from {}",
                    adapter_dir.display()
                ),
                source: Box::new(xberg::XbergError::Plugin {
                    message: source.to_string(),
                    plugin_name: "ner-candle".into(),
                }),
            })?;
    }
    Ok(Arc::new(BoundedCandleBackend::new(model)))
}

/// Verify, then load — in that order, with no path-keyed cache in between.
///
/// Kept as a small generic helper so the "verification binds the load" rule is
/// testable without real model weights: a failing verification must never reach
/// the loader, and the loader passed here is the uncached `from_local` path.
#[cfg(all(feature = "ner-candle", not(target_arch = "wasm32")))]
fn verified_load<E>(
    verify: impl FnOnce() -> Result<(), E>,
    load: impl FnOnce() -> Result<Arc<dyn NerBackend>, E>,
) -> Result<Arc<dyn NerBackend>, E> {
    verify()?;
    load()
}

fn to_model_entity(entity: Entity) -> ModelEntity {
    ModelEntity {
        category: to_pii_category(&entity.category),
        // A backend that does not report confidence is treated as certain; the merge
        // step then falls back to regex-first priority rather than dropping the span.
        confidence: entity.confidence.unwrap_or(1.0),
        text: entity.text,
        start: entity.start,
        end: entity.end,
    }
}

/// Map an xberg entity category onto the PII taxonomy.
///
/// Categories with no PII counterpart (Money, Percent, Date, Time) are carried through
/// as `Custom` rather than dropped, so a caller redacting everything still sees them.
pub fn to_pii_category(category: &EntityCategory) -> PiiCategory {
    match category {
        EntityCategory::Person => PiiCategory::Person,
        EntityCategory::Organization => PiiCategory::Organization,
        EntityCategory::Location => PiiCategory::Address,
        EntityCategory::Email => PiiCategory::Email,
        EntityCategory::Phone => PiiCategory::PhoneNumber,
        EntityCategory::Url => PiiCategory::Url,
        EntityCategory::Date => PiiCategory::Custom("Date".into()),
        EntityCategory::Time => PiiCategory::Custom("Time".into()),
        EntityCategory::Money => PiiCategory::Custom("Money".into()),
        EntityCategory::Percent => PiiCategory::Custom("Percent".into()),
        EntityCategory::Custom(label) => match label.to_ascii_lowercase().as_str() {
            "ssn" | "social_security_number" => PiiCategory::Ssn,
            "credit_card" | "creditcard" => PiiCategory::CreditCard,
            "iban" => PiiCategory::Iban,
            "passport" | "passport_number" => PiiCategory::PassportNumber,
            "address" => PiiCategory::Address,
            "full_name" | "fullname" | "name" => PiiCategory::FullName,
            "person" => PiiCategory::Person,
            "first_name" => PiiCategory::FirstName,
            "middle_name" => PiiCategory::MiddleName,
            "last_name" => PiiCategory::LastName,
            "date_of_birth" => PiiCategory::DateOfBirth,
            "email" => PiiCategory::Email,
            "phone_number" | "phone" => PiiCategory::PhoneNumber,
            "street_address" => PiiCategory::StreetAddress,
            "city" => PiiCategory::City,
            "state_or_region" => PiiCategory::StateOrRegion,
            "postal_code" => PiiCategory::PostalCode,
            "country" => PiiCategory::Country,
            "government_id" => PiiCategory::GovernmentId,
            "national_id_number" => PiiCategory::NationalId,
            "fr_nir" | "french_nir" | "nir" => PiiCategory::FrNir,
            "fr_siren" | "french_siren" | "siren" => PiiCategory::FrSiren,
            "fr_siret" | "french_siret" | "siret" => PiiCategory::FrSiret,
            "drivers_license_number" | "license_number" => PiiCategory::DriversLicense,
            "tax_id" | "tax_number" => PiiCategory::TaxId,
            "bank_account" | "account_number" => PiiCategory::BankAccount,
            "routing_number" => PiiCategory::RoutingNumber,
            "payment_card" => PiiCategory::PaymentCard,
            "card_number" => PiiCategory::CreditCard,
            "card_expiry" => PiiCategory::CardExpiry,
            "card_cvv" => PiiCategory::CardCvv,
            "username" => PiiCategory::Username,
            "ip_address" => PiiCategory::IpAddress,
            "password" => PiiCategory::Password,
            "secret" => PiiCategory::SecretToken,
            "api_key" => PiiCategory::ApiKey,
            "access_token" | "recovery_code" => PiiCategory::SecretToken,
            "url" => PiiCategory::Url,
            _ => PiiCategory::Custom(label.clone()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xberg::Result as XbergResult;

    struct StubBackend(Vec<Entity>);

    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    impl NerBackend for StubBackend {
        async fn detect(
            &self,
            _text: &str,
            _categories: &[EntityCategory],
        ) -> XbergResult<Vec<Entity>> {
            Ok(self.0.clone())
        }
    }

    fn entity(category: EntityCategory, text: &str, start: u32, confidence: Option<f32>) -> Entity {
        Entity {
            category,
            text: text.into(),
            start,
            end: start + text.len() as u32,
            confidence,
        }
    }

    fn detector(entities: Vec<Entity>) -> NerDetector {
        NerDetector::new(Arc::new(StubBackend(entities)))
    }

    #[tokio::test]
    async fn should_return_nothing_for_empty_text() {
        let detector = detector(vec![entity(EntityCategory::Person, "Alice", 0, Some(0.9))]);
        assert!(detector.detect("").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn should_map_a_person_entity_onto_the_person_category() {
        let detected = detector(vec![entity(EntityCategory::Person, "Alice", 0, Some(0.9))])
            .detect("Alice works here")
            .await
            .unwrap();
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].category, PiiCategory::Person);
        assert_eq!(detected[0].text, "Alice");
        assert_eq!(detected[0].confidence, 0.9);
    }

    #[tokio::test]
    async fn should_map_location_onto_address() {
        let detected = detector(vec![entity(
            EntityCategory::Location,
            "Paris",
            0,
            Some(0.8),
        )])
        .detect("Paris")
        .await
        .unwrap();
        assert_eq!(detected[0].category, PiiCategory::Address);
    }

    #[tokio::test]
    async fn should_treat_a_missing_confidence_as_certain() {
        let detected = detector(vec![entity(EntityCategory::Person, "Bob", 0, None)])
            .detect("Bob")
            .await
            .unwrap();
        assert_eq!(detected[0].confidence, 1.0);
    }

    #[tokio::test]
    async fn should_drop_entities_below_the_threshold() {
        let detected = detector(vec![
            entity(EntityCategory::Person, "Alice", 0, Some(0.2)),
            entity(EntityCategory::Person, "Bob", 10, Some(0.95)),
        ])
        .with_threshold(0.5)
        .detect("Alice and Bob")
        .await
        .unwrap();
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].text, "Bob");
    }

    #[test]
    fn should_recognise_known_custom_labels_as_pii_categories() {
        assert_eq!(
            to_pii_category(&EntityCategory::Custom("SSN".into())),
            PiiCategory::Ssn
        );
        assert_eq!(
            to_pii_category(&EntityCategory::Custom("credit_card".into())),
            PiiCategory::CreditCard
        );
    }

    #[test]
    fn should_carry_an_unknown_custom_label_through_unchanged() {
        assert_eq!(
            to_pii_category(&EntityCategory::Custom("EmployeeId".into())),
            PiiCategory::Custom("EmployeeId".into())
        );
    }

    #[test]
    fn should_map_french_identifier_labels_to_their_dedicated_categories() {
        assert_eq!(
            to_pii_category(&EntityCategory::Custom("fr_nir".into())),
            PiiCategory::FrNir
        );
        assert_eq!(
            to_pii_category(&EntityCategory::Custom("SIREN".into())),
            PiiCategory::FrSiren
        );
        assert_eq!(
            to_pii_category(&EntityCategory::Custom("siret".into())),
            PiiCategory::FrSiret
        );
    }

    #[test]
    fn should_extend_base_categories_with_vertical_labels() {
        let vertical = crate::pii::config::VerticalConfig {
            id: "finance".into(),
            labels: vec!["swift_code".into(), "account_number".into()],
        };
        let categories = categories_with_vertical(Some(&vertical));

        for base in DEFAULT_CATEGORIES {
            assert!(
                categories.contains(base),
                "extending must keep base category {base:?}"
            );
        }
        for label in &vertical.labels {
            assert!(
                categories.contains(&EntityCategory::Custom(label.clone())),
                "missing vertical label {label}"
            );
        }
        assert_eq!(
            categories.len(),
            DEFAULT_CATEGORIES.len() + vertical.labels.len(),
            "vertical labels must be additive, not a replacement"
        );
    }

    #[test]
    fn should_return_the_base_categories_unchanged_when_no_vertical_is_configured() {
        assert_eq!(categories_with_vertical(None), DEFAULT_CATEGORIES.to_vec());
    }

    #[tokio::test]
    async fn should_map_a_vertical_label_to_a_custom_pii_category() {
        let detected = detector(vec![entity(
            EntityCategory::Custom("swift_code".into()),
            "BOFAUS3N",
            0,
            Some(0.9),
        )])
        .with_categories(vec![EntityCategory::Custom("swift_code".into())])
        .detect("BOFAUS3N")
        .await
        .unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(
            detected[0].category,
            PiiCategory::Custom("swift_code".into())
        );
    }

    #[tokio::test]
    async fn should_map_an_aliased_vertical_label_to_its_taxonomy_category() {
        // A vertical author who names a label "iban" collides with `to_pii_category`'s
        // alias table and gets `PiiCategory::Iban`, not `Custom("iban")`. Documented as
        // a footgun on `VerticalConfig`.
        let detected = detector(vec![entity(
            EntityCategory::Custom("iban".into()),
            "FR7630006000011234567890189",
            0,
            Some(0.9),
        )])
        .with_categories(vec![EntityCategory::Custom("iban".into())])
        .detect("FR7630006000011234567890189")
        .await
        .unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].category, PiiCategory::Iban);
        assert_ne!(detected[0].category, PiiCategory::Custom("iban".into()));
    }

    #[test]
    fn runtime_state_tracks_the_detector_not_the_process() {
        let first = NerDetector::with_runtime(
            Arc::new(StubBackend(Vec::new())),
            NerRuntimeState::loaded(Some(Arc::from("org/first-model"))),
        );
        let second = NerDetector::with_runtime(
            Arc::new(StubBackend(Vec::new())),
            NerRuntimeState::loaded(Some(Arc::from("org/second-model"))),
        );

        // A second verified model must not be silently ignored in favour of the
        // first one loaded in this process.
        assert_eq!(
            first.runtime_state().model_id.as_deref(),
            Some("org/first-model")
        );
        assert_eq!(
            second.runtime_state().model_id.as_deref(),
            Some("org/second-model")
        );
        assert_ne!(first.runtime_state(), second.runtime_state());
    }

    #[test]
    fn unpinned_loaded_backend_is_model_backed_without_an_id() {
        let state = NerDetector::with_runtime(
            Arc::new(StubBackend(Vec::new())),
            NerRuntimeState::loaded(None),
        )
        .runtime_state();

        assert!(state.model_loaded, "private/unpinned model is still loaded");
        assert!(state.model_id.is_none());
    }

    #[test]
    fn a_plain_stub_backend_is_not_reported_as_model_loaded() {
        let state = detector(Vec::new()).runtime_state();
        assert!(!state.model_loaded);
        assert!(state.model_id.is_none());
    }

    #[cfg(all(feature = "ner-candle", not(target_arch = "wasm32")))]
    #[test]
    fn verified_load_never_reaches_the_loader_when_verification_fails() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let loads = AtomicUsize::new(0);
        let result: Result<Arc<dyn NerBackend>, &'static str> = verified_load(
            || Err("digest mismatch"),
            || {
                loads.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(StubBackend(Vec::new())) as Arc<dyn NerBackend>)
            },
        );

        assert_eq!(result.err(), Some("digest mismatch"));
        assert_eq!(
            loads.load(Ordering::SeqCst),
            0,
            "a failed verification must not load any backend"
        );
    }

    #[cfg(all(feature = "ner-candle", not(target_arch = "wasm32")))]
    #[tokio::test]
    async fn verified_load_builds_a_fresh_backend_after_verification() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let steps = AtomicUsize::new(0);
        let mut verify_step = 0;
        let mut load_step = 0;
        let backend: Arc<dyn NerBackend> = verified_load(
            || {
                verify_step = steps.fetch_add(1, Ordering::SeqCst);
                Ok::<(), &'static str>(())
            },
            || {
                load_step = steps.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(StubBackend(vec![entity(
                    EntityCategory::Person,
                    "Alice",
                    0,
                    Some(0.9),
                )])) as Arc<dyn NerBackend>)
            },
        )
        .unwrap();

        assert_eq!(verify_step, 0);
        assert_eq!(load_step, 1, "the uncached loader must run exactly once");
        assert_eq!(backend.detect("Alice", &[]).await.unwrap().len(), 1);
    }
}
