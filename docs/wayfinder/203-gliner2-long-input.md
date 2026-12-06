# Issue #203: bounded full-input GLiNER2 inference

Hacienda pins Xberg at `30ea0f7b5d9990042c3cf2ce1edffc9c157967a4`. Its Candle pipeline
encodes the complete input, clamps the encoder tensor to `max_position_embeddings`, then
filters text positions beyond that prefix. Hacienda now uses the pinned Xberg `NerBackend`
and entity contracts with the exact pinned `xberg-gliner` source vendored at
`vendor/xberg-gliner`; the upstream checkout and repository were not changed.

The vendored `Gliner2Candle::extract_ner_bounded` plans windows inside the crate that owns
the real `V2Splitter`, tokenizer, schema prompt, encoder position limit, and decoder
`MAX_WIDTH`. Windows include `MAX_WIDTH - 1` words of overlap, and returned spans are
translated to original UTF-8 byte offsets and deduplicated by `(start, end, label)`, with
the higher confidence retained. The splitter also maps lowercase-expanded Unicode back
to valid original byte boundaries.

Each request fails before returning any spans if it exceeds 1 MiB input bytes, 131,072
encoded model-input tokens across windows (including schema and overlap), 256 windows, or
300 seconds elapsed work, including time queued behind the model lock. Time is checked
after tokenization and each inference window;
the synchronous Candle kernel cannot be interrupted mid-window, so a slow window returns
an error after it finishes. Hacienda's existing PII pipeline still scans regex against the
whole input, merges whole-input regex and NER once, and only then redacts; aliases continue
to use the existing shared pseudonymiser.

The direct Hacienda Candle backend has a one-entry process cache keyed by model and adapter
paths. Verified loads continue to bypass that cache after verifying model assets; active
detectors retain their own model reference until dropped. This removes the separate upstream
Candle backend feature from Hacienda's `ner-candle` feature and avoids building two
GLiNER Candle backends.

The Hacienda production callers remain `PiiPipeline::process` and `scan`, reached through
`redact_text_with_auth`, `redact_string_field`, and `spawn_detection` in
`hacienda-core/src/facade.rs`. The long regression uses only synthetic English and French
names, emails, and filler text and checks first/middle/end canaries, a name at the overlap
boundary, duplicate spans, and raw-value absence. The issue stays open until the full
acceptance evidence is reviewed.

The long regression sets the registered Fastino model ID, so `PiiPipeline` verifies every
checkpoint file against `model-assets/registry.json` before inference. It uses the same
checkpoint installed by the Secrecy Client and contains only synthetic English and French
data.

The focused regression now requires detection and masking of synthetic English `Carol
King` and French `Claire Dubois` names placed across actual planned window cuts. A
vendor unit test uses the checkpoint's private tokenizer, splitter, schema positions,
encoder position limit, and the production `plan_windows` function to find each crossing
in the same synthetic inputs and asserts that a planned window contains the full two-word
name. With the default Hacienda labels, English words `[935, 937)` cross cut `936` in
windows `[(0, 471), (464, 936), (929, 941)]`; French words `[698, 700)` cross cut `699`
in windows `[(0, 236), (229, 469), (462, 699), (692, 704)]`. In each case the following
window contains the complete phrase. The pinned-model vendor extraction detected both
names, and the Hacienda pipeline regression redacted both names while retaining its
start/middle/end canary checks. Both tests passed on 2026-12-06 using the registry-verified
checkpoint; `model.safetensors` SHA-256 is
`0280f6f39f6012da50b6640bad438d9b7e763a1b0102094115d1b710c4dd79b6`.

Commands: `HACIENDA_NER_MODEL_DIR=<verified-checkpoint> cargo test -p xberg-gliner
--features candle pinned_model_detects_names_that_cross_real_tokenizer_window_boundaries
-- --ignored --nocapture` (1 passed, 294.06 s), and
`HACIENDA_NER_MODEL_DIR=<verified-checkpoint> cargo test --locked -p hacienda-core
--features ner-candle gliner2_bounded_windows_cover_long_synthetic_en_fr_inputs
-- --ignored --nocapture` (1 passed, 247.24 s). These tests use only synthetic text.
