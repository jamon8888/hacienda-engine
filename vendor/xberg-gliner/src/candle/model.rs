//! Public `Gliner2Candle` API: load, adapter lifecycle, entity extraction.
//! Adapted from `anno::backends::gliner2_fastino_candle::GLiNER2FastinoCandle`,
//! trimmed to `extract_ner`-only scope (see plan Global Constraints).

#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use candle_core::Device;

#[cfg(not(target_arch = "wasm32"))]
use crate::candle::lora;
use crate::candle::{GlinerCandleError, Result, decode, encoder, heads, pipeline};

/// Per-request work limits for complete GLiNER2 extraction.
#[derive(Debug, Clone)]
pub struct InferenceLimits {
    /// Maximum UTF-8 bytes accepted in one request.
    pub max_input_bytes: usize,
    /// Maximum encoded tokens across all windows, including schema and overlap.
    pub max_input_tokens: usize,
    /// Maximum inference windows in one request.
    pub max_chunks: usize,
    /// Elapsed budget; an over-budget request returns an error and no partial spans.
    pub max_elapsed: Duration,
}

fn invalid_input(message: impl Into<String>) -> crate::candle::GlinerCandleError {
    crate::GlinerError::InvalidInput(message.into()).into()
}

fn check_elapsed(started: Instant, limit: Duration) -> Result<()> {
    if started.elapsed() > limit {
        return Err(invalid_input(
            "GLiNER2 request exceeded its elapsed-work budget",
        ));
    }
    Ok(())
}

impl Default for InferenceLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 1_048_576,
            max_input_tokens: 131_072,
            max_chunks: 256,
            max_elapsed: Duration::from_secs(300),
        }
    }
}

/// Candle-based GLiNER2 backend with PEFT LoRA adapter merge-at-load support.
pub struct Gliner2Candle {
    pub(crate) tokenizer: crate::V2Tokenizer,
    pub(crate) splitter: crate::V2Splitter,
    pub(crate) device: Device,
    /// Directory containing the base model's `tokenizer.json`, `config.json`
    /// (or `encoder_config/config.json`), and `model.safetensors`. Used to
    /// re-merge from disk on `load_adapter`/`unload_adapter`; only read on
    /// non-wasm32 targets; empty (`PathBuf::new()`) on the `from_bytes` path.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    base_model_dir: PathBuf,
    pub(crate) encoder: encoder::Encoder,
    pub(crate) heads: heads::AllHeads,
    active_adapter: Option<String>,
    model_id: String,
    /// Approximate resident size in bytes; the base `model.safetensors` file
    /// size, recorded at load. A merged adapter produces a same-shape model, so
    /// this stays valid across `load_adapter`/`unload_adapter`.
    approx_bytes: u64,
}

impl std::fmt::Debug for Gliner2Candle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gliner2Candle")
            .field("model_id", &self.model_id)
            .field("active_adapter", &self.active_adapter)
            .finish()
    }
}

impl Gliner2Candle {
    /// Active adapter name, or `None` if running on pure base weights.
    pub fn active_adapter(&self) -> Option<&str> {
        self.active_adapter.as_deref()
    }

    /// Approximate resident size in bytes (the base safetensors file size).
    /// Used by the dispatch layer's weight-bounded model cache to bound RAM.
    pub fn approx_bytes(&self) -> u64 {
        self.approx_bytes
    }

    /// Load from in-memory model bytes (browser/OPFS, wasm; no filesystem).
    /// `encoder_config_json` is the `config.json` (or `encoder_config/config.json`)
    /// contents; `tokenizer_json` is the HF `tokenizer.json` contents;
    /// `safetensors` is the `model.safetensors` contents.
    pub fn from_bytes(
        safetensors: &[u8],
        tokenizer_json: &[u8],
        encoder_config_json: &[u8],
    ) -> Result<Self> {
        let device = Device::Cpu;
        let tokenizer = crate::V2Tokenizer::from_bytes(tokenizer_json)?;
        let splitter = crate::V2Splitter::new()?;
        let config: candle_transformers::models::debertav2::Config =
            serde_json::from_slice(encoder_config_json)
                .map_err(|e| GlinerCandleError::Backend(format!("encoder config parse: {e}")))?;
        // wasm32: F16, halving resident memory after loading -- confirmed via
        // a live browser reproduction that F32 (previously hardcoded here)
        // exhausts wasm32 linear memory for a DeBERTa-v2-scale encoder, even
        // with the streaming per-tensor loader (see streaming_load.rs) that
        // eliminates the OTHER, larger source of peak memory (materializing
        // every tensor in the file as F32 before any conversion). Native
        // targets keep F32 -- plenty of RAM, and F32 avoids any precision
        // risk for callers relying on `load_adapter`'s LoRA merge (which
        // stays F32-only, non-wasm32-gated, see model.rs's other impl block). ~keep
        #[cfg(target_arch = "wasm32")]
        let dtype = candle_core::DType::F16;
        #[cfg(not(target_arch = "wasm32"))]
        let dtype = candle_core::DType::F32;
        let encoder =
            encoder::Encoder::from_buffered_safetensors(safetensors, &config, &device, dtype)?;
        let heads_loaded = heads::AllHeads::from_buffered_safetensors(safetensors, &device, dtype)?;

        Ok(Self {
            tokenizer,
            splitter,
            device,
            base_model_dir: PathBuf::new(),
            encoder,
            heads: heads_loaded,
            active_adapter: None,
            model_id: "gliner2_candle_bytes".to_string(),
            approx_bytes: safetensors.len() as u64,
        })
    }

    /// Extract entities for the given zero-shot `labels`.
    pub fn extract_ner(
        &self,
        text: &str,
        labels: &[&str],
        threshold: f32,
    ) -> Result<Vec<crate::Span>> {
        if labels.is_empty() {
            return Ok(vec![]);
        }
        let owned_labels: Vec<String> = labels.iter().map(|s| s.to_string()).collect();
        let (scorer_out, pred_count, encoded) = pipeline::run_pipeline(
            pipeline::PipelineComponents {
                tokenizer: &self.tokenizer,
                splitter: &self.splitter,
                device: &self.device,
                encoder: &self.encoder,
                heads: &self.heads,
            },
            text,
            &owned_labels,
        )?;
        if pred_count == 0 {
            return Ok(vec![]);
        }
        let output = decode::decode_span_scores(
            text,
            &encoded.words,
            &owned_labels,
            &scorer_out,
            pred_count,
            decode::SpanFilterOptions {
                threshold,
                flat_ner: true,
                dup_label: false,
                multi_label: false,
            },
        )?;
        Ok(output.spans.into_iter().next().unwrap_or_default())
    }

    /// Extract over the complete input using overlapping windows measured with
    /// this model's own splitter, tokenizer, schema prompt, and position limit.
    /// No spans are returned if a request limit is exceeded or any window fails.
    pub fn extract_ner_bounded(
        &self,
        text: &str,
        labels: &[&str],
        threshold: f32,
        limits: &InferenceLimits,
    ) -> Result<Vec<crate::Span>> {
        if text.len() > limits.max_input_bytes {
            return Err(invalid_input(format!(
                "GLiNER2 request is {} bytes; limit is {}",
                text.len(),
                limits.max_input_bytes
            )));
        }
        if limits.max_input_tokens == 0 || limits.max_chunks == 0 || limits.max_elapsed.is_zero() {
            return Err(invalid_input("GLiNER2 inference limits must be non-zero"));
        }
        if labels.is_empty() || text.is_empty() {
            return Ok(Vec::new());
        }

        let started = Instant::now();
        let labels_owned: Vec<String> = labels.iter().map(|label| (*label).to_owned()).collect();
        let encoded = crate::encode_v2(text, &labels_owned, &self.tokenizer, &self.splitter)?;
        check_elapsed(started, limits.max_elapsed)?;
        let words = &encoded.words;
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let mut word_costs = Vec::with_capacity(words.len());
        for index in 0..words.len() {
            let start = encoded.text_positions[index] as usize;
            let end = encoded
                .text_positions
                .get(index + 1)
                .map_or(encoded.input_ids.len(), |&position| position as usize);
            if end <= start {
                return Err(invalid_input(format!(
                    "GLiNER2 tokenizer returned invalid word positions at {index}"
                )));
            }
            word_costs.push(end - start);
        }
        let schema_tokens = encoded.text_positions[0] as usize;
        extract_bounded_windows(
            text,
            words,
            &word_costs,
            schema_tokens,
            self.encoder.config.max_position_embeddings,
            limits,
            started,
            |chunk| self.extract_ner(chunk, labels, threshold),
        )
    }
}

fn extract_bounded_windows(
    text: &str,
    words: &[crate::Token],
    word_costs: &[usize],
    schema_tokens: usize,
    max_positions: usize,
    limits: &InferenceLimits,
    started: Instant,
    infer: impl FnMut(&str) -> Result<Vec<crate::Span>>,
) -> Result<Vec<crate::Span>> {
    let windows = plan_windows(word_costs, schema_tokens, max_positions, limits)?;
    extract_window_spans(text, words, &windows, started, limits.max_elapsed, infer)
}

fn extract_window_spans(
    text: &str,
    words: &[crate::Token],
    windows: &[(usize, usize)],
    started: Instant,
    max_elapsed: Duration,
    mut infer: impl FnMut(&str) -> Result<Vec<crate::Span>>,
) -> Result<Vec<crate::Span>> {
    let mut spans = std::collections::BTreeMap::new();
    for &(start, end) in windows {
        check_elapsed(started, max_elapsed)?;
        let byte_start = words[start].start();
        let byte_end = words[end - 1].end();
        if byte_start >= byte_end
            || byte_end > text.len()
            || !text.is_char_boundary(byte_start)
            || !text.is_char_boundary(byte_end)
        {
            return Err(invalid_input(
                "GLiNER2 splitter produced invalid UTF-8 source boundaries",
            ));
        }
        let chunk = &text[byte_start..byte_end];
        for span in infer(chunk)? {
            let (local_start, local_end) = span.offsets();
            let absolute_start = byte_start + local_start;
            let absolute_end = byte_start + local_end;
            if absolute_end > text.len()
                || !text.is_char_boundary(absolute_start)
                || !text.is_char_boundary(absolute_end)
            {
                return Err(invalid_input(
                    "GLiNER2 returned invalid UTF-8 source offsets",
                ));
            }
            let source_text = &text[absolute_start..absolute_end];
            let adjusted = crate::Span::new(
                0,
                absolute_start,
                absolute_end,
                source_text.to_owned(),
                span.class().to_owned(),
                span.probability(),
            )?;
            let key = (absolute_start, absolute_end, span.class().to_owned());
            spans
                .entry(key)
                .and_modify(|current: &mut crate::Span| {
                    if adjusted.probability() > current.probability() {
                        *current = adjusted.clone();
                    }
                })
                .or_insert(adjusted);
        }
        check_elapsed(started, max_elapsed)?;
    }
    check_elapsed(started, max_elapsed)?;
    Ok(spans.into_values().collect())
}

fn plan_windows(
    word_costs: &[usize],
    schema_tokens: usize,
    max_positions: usize,
    limits: &InferenceLimits,
) -> Result<Vec<(usize, usize)>> {
    if schema_tokens >= max_positions {
        return Err(invalid_input(format!(
            "GLiNER2 schema uses {schema_tokens} positions; model limit is {max_positions}"
        )));
    }
    let window_capacity = max_positions - schema_tokens;
    let overlap = decode::MAX_WIDTH.saturating_sub(1);
    let mut windows = Vec::new();
    let mut start = 0;
    let mut encoded_tokens = 0usize;
    while start < word_costs.len() {
        let mut end = start;
        let mut token_count = 0;
        while end < word_costs.len() && token_count + word_costs[end] <= window_capacity {
            token_count += word_costs[end];
            end += 1;
        }
        if end == start {
            return Err(invalid_input(format!(
                "GLiNER2 word at index {start} cannot fit within the model position limit"
            )));
        }
        if windows.len() == limits.max_chunks {
            return Err(invalid_input(format!(
                "GLiNER2 request needs more than {} windows",
                limits.max_chunks
            )));
        }
        encoded_tokens = encoded_tokens
            .saturating_add(schema_tokens)
            .saturating_add(token_count);
        if encoded_tokens > limits.max_input_tokens {
            return Err(invalid_input(format!(
                "GLiNER2 windows require {encoded_tokens} encoded tokens; limit is {}",
                limits.max_input_tokens
            )));
        }
        windows.push((start, end));
        if end == word_costs.len() {
            break;
        }
        let next = end.saturating_sub(overlap);
        if next <= start {
            return Err(invalid_input(
                "GLiNER2 position limit cannot fit the required overlap",
            ));
        }
        start = next;
    }
    Ok(windows)
}

/// Filesystem-only API: base model loading from a local directory and PEFT
/// LoRA adapter merge-at-load. Not available on wasm32 (no filesystem).
#[cfg(not(target_arch = "wasm32"))]
impl Gliner2Candle {
    /// Load a PEFT-format LoRA adapter and merge it into the base weights.
    pub fn load_adapter(&mut self, name: &str, adapter_dir: &Path) -> Result<()> {
        let adapter = lora::LoraAdapter::load(adapter_dir, &self.device)?;

        if let Some(adapter_base) = adapter.config.base_model_name_or_path.as_deref()
            && !self.model_id.contains(adapter_base)
            && !adapter_base.contains(&self.model_id)
        {
            return Err(GlinerCandleError::Backend(format!(
                "load_adapter: adapter trained on '{adapter_base}', current model is \
                 '{}'. Refusing to merge; remove base_model_name_or_path from \
                 adapter_config.json to bypass.",
                self.model_id
            )));
        }

        let base_safetensors = self.base_model_dir.join("model.safetensors");
        let merged = lora::merge_into_base(&base_safetensors, &adapter, &self.device)?;

        let vb = candle_nn::VarBuilder::from_tensors(merged, candle_core::DType::F32, &self.device);
        let new_encoder =
            encoder::Encoder::from_var_builder(vb.pp("encoder"), &self.encoder.config)?;
        let new_heads = heads::AllHeads::from_var_builder(vb, &self.device)?;

        self.encoder = new_encoder;
        self.heads = new_heads;
        self.active_adapter = Some(name.to_string());
        Ok(())
    }

    /// Discard the active adapter and reload pure base weights from `base_model_dir`. Idempotent.
    pub fn unload_adapter(&mut self) -> Result<()> {
        if self.active_adapter.is_none() {
            return Ok(());
        }
        let weights_path = self.base_model_dir.join("model.safetensors");
        let config_path = resolve_encoder_config_path(&self.base_model_dir);
        self.encoder =
            encoder::Encoder::from_safetensors(&weights_path, &config_path, &self.device)?;
        self.heads = heads::AllHeads::from_safetensors(&weights_path, &self.device)?;
        self.active_adapter = None;
        Ok(())
    }

    /// Load from a local directory containing `tokenizer.json`, `config.json`
    /// (or `encoder_config/config.json`), and `model.safetensors`. CPU device.
    pub fn from_local(model_dir: &Path) -> Result<Self> {
        Self::from_local_with_device(model_dir, &Device::Cpu)
    }

    /// Load from a local directory with an explicit Candle device.
    pub fn from_local_with_device(model_dir: &Path, device: &Device) -> Result<Self> {
        let tokenizer_path = model_dir.join("tokenizer.json");
        let weights_path = model_dir.join("model.safetensors");
        let config_path = resolve_encoder_config_path(model_dir);

        if !weights_path.exists() {
            return Err(GlinerCandleError::Backend(format!(
                "model.safetensors not found in {} (PyTorch fastino/gliner2-* repo \
                 expected; an ONNX export is a different artifact)",
                model_dir.display()
            )));
        }

        let tokenizer = crate::V2Tokenizer::from_file(&tokenizer_path)?;
        let splitter = crate::V2Splitter::new()?;
        let encoder = encoder::Encoder::from_safetensors(&weights_path, &config_path, device)?;
        let heads_loaded = heads::AllHeads::from_safetensors(&weights_path, device)?;
        let model_id = model_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "gliner2_candle_local".to_string());
        let approx_bytes = std::fs::metadata(&weights_path)
            .map(|m| m.len())
            .unwrap_or(0);

        Ok(Self {
            tokenizer,
            splitter,
            device: device.clone(),
            base_model_dir: model_dir.to_path_buf(),
            encoder,
            heads: heads_loaded,
            active_adapter: None,
            model_id,
            approx_bytes,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn resolve_encoder_config_path(model_dir: &Path) -> PathBuf {
    let nested = model_dir.join("encoder_config").join("config.json");
    if nested.exists() {
        nested
    } else {
        model_dir.join("config.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn from_local_with_device_rejects_missing_weights() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = Gliner2Candle::from_local_with_device(dir.path(), &Device::Cpu)
            .expect_err("empty dir must fail");
        assert!(err.to_string().contains("model.safetensors"));
    }

    #[test]
    fn from_bytes_rejects_empty_safetensors() {
        let err =
            Gliner2Candle::from_bytes(&[], b"{}", b"{}").expect_err("empty weights must fail");
        assert!(
            err.to_string().to_lowercase().contains("safetensors")
                || err.to_string().to_lowercase().contains("load")
        );
    }

    #[test]
    fn windows_cover_all_words_with_decoder_width_overlap() {
        let limits = InferenceLimits::default();
        let windows = plan_windows(&[1; 40], 2, 20, &limits).expect("valid plan");
        assert_eq!(windows.first().map(|window| window.0), Some(0));
        assert_eq!(windows.last().map(|window| window.1), Some(40));
        assert!(
            windows
                .windows(2)
                .all(|pair| { pair[1].0 == pair[0].1 - (decode::MAX_WIDTH - 1) })
        );
    }

    #[test]
    fn windows_cover_every_decoder_sized_span_across_boundaries() {
        let word_count = 40;
        let limits = InferenceLimits::default();
        let windows = plan_windows(&[1; 40], 2, 14, &limits).expect("valid plan");

        for width in 1..=decode::MAX_WIDTH {
            for start in 0..=word_count - width {
                let end = start + width;
                assert!(
                    windows
                        .iter()
                        .any(|&(window_start, window_end)| window_start <= start
                            && end <= window_end),
                    "span [{start}, {end}) is not covered by any inference window: {windows:?}"
                );
            }
        }

        for pair in windows.windows(2) {
            let boundary = pair[0].1;
            let start = boundary - 2;
            let end = start + 4;
            assert!(start < boundary && boundary < end);
            assert!(pair[1].0 <= start && end <= pair[1].1);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    #[ignore = "loads the registry-pinned Fastino GLiNER2 checkpoint; set HACIENDA_NER_MODEL_DIR"]
    fn pinned_model_detects_names_that_cross_real_tokenizer_window_boundaries() {
        let model_dir = std::path::PathBuf::from(
            std::env::var("HACIENDA_NER_MODEL_DIR")
                .expect("HACIENDA_NER_MODEL_DIR must point at the verified checkpoint"),
        );
        let model = Gliner2Candle::from_local(&model_dir).expect("load pinned model");
        let limits = InferenceLimits::default();

        let labels = [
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
        ];
        for (language, filler, name, leading, trailing) in [
            (
                "en",
                "context",
                "Carol King",
                "Alice Smith alice.start@example.test Bob Jones bob.middle@example.test",
                "carol.boundary@example.test Jane Doe jane.end@example.test",
            ),
            (
                "fr",
                "contexte",
                "Claire Dubois",
                "Maître Élodie Martin elodie.start@example.test André Bernard andre.middle@example.test",
                "claire.boundary@example.test Jean Dupont jean.end@example.test",
            ),
        ] {
            let mut crossing = None;
            for filler_count in 0..600 {
                let text = format!(
                    "{leading} {} {name} {trailing}",
                    format!("{filler} ").repeat(filler_count)
                );
                let encoded = crate::encode_v2(
                    &text,
                    &labels
                        .iter()
                        .map(|label| (*label).to_owned())
                        .collect::<Vec<_>>(),
                    &model.tokenizer,
                    &model.splitter,
                )
                .expect("encode using the model tokenizer and splitter");
                let word_costs: Vec<_> = encoded
                    .text_positions
                    .iter()
                    .enumerate()
                    .map(|(index, &start)| {
                        encoded
                            .text_positions
                            .get(index + 1)
                            .copied()
                            .map_or(encoded.input_ids.len(), |end| end as usize)
                            - start as usize
                    })
                    .collect();
                let windows = plan_windows(
                    &word_costs,
                    encoded.text_positions[0] as usize,
                    model.encoder.config.max_position_embeddings,
                    &limits,
                )
                .expect("valid window plan");
                let name_start_text = name.split_whitespace().next().unwrap().to_lowercase();
                let Some(name_start) = encoded
                    .words
                    .iter()
                    .position(|word| word.text() == name_start_text)
                else {
                    continue;
                };
                let name_end = name_start + 2;
                if let Some(boundary) = windows
                    .windows(2)
                    .map(|pair| pair[0].1)
                    .find(|&boundary| name_start < boundary && boundary < name_end)
                {
                    assert_eq!(
                        windows.len(),
                        2,
                        "minimal crossing input should plan two windows: {windows:?}"
                    );
                    assert!(
                        windows
                            .iter()
                            .any(|&(start, end)| start <= name_start && name_end <= end),
                        "{language} phrase [{name_start}, {name_end}) crossing window boundary {boundary} is not wholly covered: {windows:?}"
                    );
                    eprintln!(
                        "{language}: {filler_count} {filler} words; phrase [{name_start}, {name_end}) crosses boundary {boundary}; windows={windows:?}"
                    );
                    crossing = Some(text);
                    break;
                }
            }
            let text = crossing.expect("find a tokenizer-derived crossing phrase");
            let spans = model
                .extract_ner_bounded(&text, &labels, 0.5, &limits)
                .unwrap_or_else(|error| panic!("{language} bounded extraction failed: {error}"));
            assert!(
                spans.iter().any(|span| span.text() == name),
                "{language} crossing name was not detected: {spans:?}"
            );
        }
    }

    #[test]
    fn window_planning_fails_closed_when_chunk_or_token_budget_is_exceeded() {
        let mut limits = InferenceLimits {
            max_chunks: 1,
            ..Default::default()
        };
        assert!(plan_windows(&[1; 40], 2, 20, &limits).is_err());

        limits.max_chunks = 10;
        limits.max_input_tokens = 10;
        assert!(plan_windows(&[1; 20], 2, 10, &limits).is_err());
    }

    #[test]
    fn bounded_window_seam_preserves_unicode_source_byte_offsets() {
        let text = "Maître Élodie Martin";
        let splitter = crate::V2Splitter::new().expect("splitter");
        let words = splitter.split(text);
        let target = "Élodie Martin";
        let local_start = text.find(target).expect("source name");
        let started = Instant::now();
        let spans = extract_bounded_windows(
            text,
            &words,
            &vec![1; words.len()],
            1,
            32,
            &InferenceLimits::default(),
            started,
            |_| {
                Ok(vec![crate::Span::new(
                    0,
                    local_start,
                    local_start + target.len(),
                    target.into(),
                    "person".into(),
                    0.9,
                )?])
            },
        )
        .expect("bounded extraction");

        assert_eq!(spans.len(), 1);
        assert_eq!(
            spans[0].offsets(),
            (local_start, local_start + target.len())
        );
        assert_eq!(&text[spans[0].offsets().0..spans[0].offsets().1], target);
    }

    #[test]
    fn bounded_window_limit_fails_before_inference_and_later_window_error_returns_no_spans() {
        let text = "Alice ".repeat(40);
        let splitter = crate::V2Splitter::new().expect("splitter");
        let words = splitter.split(&text);
        let costs = vec![1; words.len()];
        let mut limits = InferenceLimits {
            max_chunks: 1,
            ..Default::default()
        };
        let calls = std::cell::Cell::new(0);
        let limit_result = extract_bounded_windows(
            &text,
            &words,
            &costs,
            1,
            10,
            &limits,
            Instant::now(),
            |_| {
                calls.set(calls.get() + 1);
                Ok(Vec::new())
            },
        );
        assert!(limit_result.is_err());
        assert_eq!(calls.get(), 0, "planning limit must fail before inference");

        limits.max_chunks = 10;
        let calls = std::cell::Cell::new(0);
        let inference_result = extract_bounded_windows(
            &text,
            &words,
            &costs,
            1,
            32,
            &limits,
            Instant::now(),
            |_chunk| {
                let call = calls.get();
                calls.set(call + 1);
                if call == 0 {
                    Ok(vec![crate::Span::new(
                        0,
                        0,
                        5,
                        "Alice".into(),
                        "person".into(),
                        0.9,
                    )?])
                } else {
                    Err(invalid_input("synthetic later-window failure"))
                }
            },
        );
        assert!(inference_result.is_err());
        assert!(calls.get() > 1, "a prior window succeeded before the error");
    }

    #[test]
    fn elapsed_budget_is_an_error() {
        let started = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .expect("instant subtraction");
        assert!(check_elapsed(started, Duration::from_secs(1)).is_err());
    }
}
