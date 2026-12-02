//! Entity and pattern types shared by the regex engine, the model backend, and the merger.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Category of personally identifiable information a detected span belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PiiCategory {
    Email,
    PhoneNumber,
    Address,
    Ssn,
    PassportNumber,
    DriversLicense,
    /// EU intra-community VAT number: a 2-letter member-state code (`EL` for Greece,
    /// not `GR`) followed by a country-specific body — digits for most states,
    /// alphanumeric for FR, IE, CY and ES. The body is checksummed where the
    /// state publishes an algorithm (FR/BE/NL/LU) and format-checked elsewhere.
    /// Added for Track C2 — the French client base's most common gap between
    /// the browser's 9 regexes and the Rust set.
    EuVat,
    /// French NIR (numéro de sécurité sociale / carte vitale), INSEE mod-97
    /// checksum-validated. Distinct from the generic `NationalId` so an
    /// allowlist can select it without also enabling every national scheme.
    FrNir,
    /// French SIREN (9-digit company identifier), Luhn + label-anchored.
    FrSiren,
    /// French SIRET (14-digit establishment identifier), Luhn + label or
    /// canonical 3-3-3-5 grouping anchored.
    FrSiret,
    NationalId,
    TaxId,
    CreditCard,
    Iban,
    BankAccount,
    RoutingNumber,
    SwiftBic,
    CryptoWallet,
    MedicalRecordNumber,
    HealthPlanNumber,
    Diagnosis,
    Medication,
    Username,
    Password,
    ApiKey,
    SecretToken,
    JwtToken,
    IpAddress,
    MacAddress,
    Url,
    LicensePlate,
    VehicleVin,
    DateOfBirth,
    FullName,
    Person,
    Organization,
    FirstName,
    MiddleName,
    LastName,
    StreetAddress,
    City,
    StateOrRegion,
    PostalCode,
    Country,
    GovernmentId,
    PaymentCard,
    CardExpiry,
    CardCvv,
    Custom(String),
}

impl fmt::Display for PiiCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PiiCategory::Custom(s) => write!(f, "{s}"),
            other => write!(f, "{other:?}"),
        }
    }
}

/// A span matched by the deterministic regex engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegexEntity {
    pub category: PiiCategory,
    /// Byte offset of the first byte of the span.
    pub start: u32,
    /// Byte offset one past the last byte of the span.
    pub end: u32,
    pub confidence: f32,
    pub format_preserving: bool,
    pub redact_template: String,
    /// Copied from the originating [`PatternMeta::context_words`] at match time, so
    /// [`crate::pii::context::enhance`] can look up this span's context words without
    /// needing the pattern set that produced it back in scope. `#[serde(skip)]`: (as with
    /// [`PatternMeta::validator`]) nothing actually (de)serializes `RegexEntity` today.
    #[serde(skip)]
    pub context_words: Vec<String>,
}

impl RegexEntity {
    pub fn new(category: PiiCategory, start: u32, end: u32) -> Self {
        let redact_template = format!("[{category:?}]").to_uppercase();
        Self {
            category,
            start,
            end,
            confidence: 1.0,
            format_preserving: false,
            redact_template,
            context_words: Vec::new(),
        }
    }
}

/// A single built-in detection pattern and how its matches should be redacted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatternMeta {
    pub category: PiiCategory,
    pub pattern: String,
    pub format_preserving: bool,
    pub redact_template: String,
    /// Confidence a match gets when [`validator`](Self::validator) is absent, or returns
    /// `None` (no opinion). Defaults to `1.0` via [`PatternMeta::new`] so every pre-existing
    /// pattern keeps today's behavior; only patterns with a real checksum
    /// ([`crate::pii::validators`]) set this lower, since an unvalidated match in those
    /// categories is genuinely less certain than a plain regex hit.
    #[serde(default = "default_base_confidence")]
    pub base_confidence: f32,
    /// Checksum/structural validator run against the matched text
    /// ([`crate::pii::validators`]'s `Option<bool>` contract: `Some(true)` promotes
    /// confidence to `1.0`, `Some(false)` discards the match, `None` keeps
    /// `base_confidence`). `#[serde(skip)]`: a function pointer cannot round-trip through
    /// serde, and nothing in this codebase actually (de)serializes `PatternMeta` today —
    /// this only guards against a future config-file/API surface silently losing it.
    #[serde(skip)]
    pub validator: Option<fn(&str) -> Option<bool>>,
    /// Optional check over the *surrounding* text, for identifiers whose
    /// matched span alone is not enough evidence. The French SIREN/SIRET
    /// recognizers need a nearby label (`SIRET`, `RCS`, `EUID`) or — for a
    /// SIRET only — the canonical 3-3-3-5 grouping: Luhn passes roughly one
    /// arbitrary string in ten, so an unanchored 9-digit run would redact
    /// French money amounts. Signature: (full text, match start, matched span).
    #[serde(skip)]
    pub anchor: Option<fn(&str, u32, &str) -> bool>,
    /// When the validator rejects the whole regex match, retry progressively
    /// shorter prefixes ending on an ASCII digit. Needed by variable-length
    /// identifiers (cards) whose greedy regex can absorb an adjacent amount.
    #[serde(default)]
    pub retry_shorter: bool,
    /// Words that, found near a match, boost its confidence toward `1.0`
    /// ([`crate::pii::context`]). Empty for patterns with no calibrated context word list.
    #[serde(skip)]
    pub context_words: Vec<String>,
}

fn default_base_confidence() -> f32 {
    1.0
}

impl PatternMeta {
    /// A plain pattern with no validator or context words, at full confidence — the shape
    /// every pattern had before checksum validation and context boosting existed.
    /// [`builtin_patterns`](super::patterns::builtin_patterns) constructs every pattern
    /// through this (or the `with_*` builders below) rather than a struct literal, so
    /// adding a field here never breaks an existing pattern definition.
    pub fn new(
        category: PiiCategory,
        pattern: impl Into<String>,
        format_preserving: bool,
        redact_template: impl Into<String>,
    ) -> Self {
        Self {
            category,
            pattern: pattern.into(),
            format_preserving,
            redact_template: redact_template.into(),
            base_confidence: 1.0,
            validator: None,
            anchor: None,
            retry_shorter: false,
            context_words: Vec::new(),
        }
    }

    /// Starting confidence for a match this pattern produces, before
    /// [`validator`](Self::validator) or [`crate::pii::context`] boosting run. Only
    /// patterns with a real checksum should lower this — see the field's own doc.
    pub fn with_base_confidence(mut self, base_confidence: f32) -> Self {
        self.base_confidence = base_confidence;
        self
    }

    /// Attach a checksum/structural validator — see the field's own doc for the
    /// `Option<bool>` contract.
    pub fn with_validator(mut self, validator: fn(&str) -> Option<bool>) -> Self {
        self.validator = Some(validator);
        self
    }

    /// Attach a check that sees the full text and the match's byte offset — see
    /// [`PatternMeta::anchor`]. Runs only after `validator` accepts the match.
    pub fn with_anchor(mut self, anchor: fn(&str, u32, &str) -> bool) -> Self {
        self.anchor = Some(anchor);
        self
    }

    /// Retry shorter digit-ending prefixes when the validator rejects the
    /// full regex match — see [`PatternMeta::retry_shorter`].
    pub fn with_retry_shorter(mut self) -> Self {
        self.retry_shorter = true;
        self
    }

    /// Attach the context words that boost this category's confidence when found near a
    /// match — see [`crate::pii::context`].
    pub fn with_context(mut self, context_words: Vec<String>) -> Self {
        self.context_words = context_words;
        self
    }

    pub(crate) fn with_static_context(mut self, context_words: &[&str]) -> Self {
        self.context_words = context_words.iter().map(|word| (*word).into()).collect();
        self
    }
}

/// A span produced by a statistical (NER model) backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEntity {
    pub category: PiiCategory,
    pub text: String,
    pub start: u32,
    pub end: u32,
    pub confidence: f32,
}

/// Which detector produced a merged entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntitySource {
    Regex,
    Model,
}

impl fmt::Display for EntitySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EntitySource::Regex => write!(f, "regex"),
            EntitySource::Model => write!(f, "model"),
        }
    }
}

/// Tie-break rule applied when two detections overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergePriority {
    RegexFirst,
    HigherConfidence,
    LongerSpan,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeConfig {
    /// Overlap ratio above which two spans are considered the same detection.
    pub overlap_threshold: f32,
    pub priority: MergePriority,
    /// Confidence difference required before a candidate displaces an existing span.
    pub confidence_epsilon: f32,
}

impl Default for MergeConfig {
    fn default() -> Self {
        Self {
            overlap_threshold: 0.5,
            priority: MergePriority::RegexFirst,
            confidence_epsilon: 0.05,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_display_builtin_category_as_variant_name() {
        assert_eq!(PiiCategory::Email.to_string(), "Email");
        assert_eq!(PiiCategory::CreditCard.to_string(), "CreditCard");
    }

    #[test]
    fn should_display_custom_category_as_its_label() {
        assert_eq!(
            PiiCategory::Custom("EmployeeId".into()).to_string(),
            "EmployeeId"
        );
    }

    #[test]
    fn should_build_uppercase_redact_template_from_category() {
        let entity = RegexEntity::new(PiiCategory::Email, 0, 5);
        assert_eq!(entity.redact_template, "[EMAIL]");
        assert_eq!(entity.confidence, 1.0);
    }
}
