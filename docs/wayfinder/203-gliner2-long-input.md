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

The focused regression was extended to require detection and masking of the synthetic
English `Carol King` and French `Claire Dubois` names placed immediately after 480
tokenizer-split filler words, in addition to the existing boundary email canaries. It
passed on 2026-12-06 with the registry-verified checkpoint; `model.safetensors` SHA-256:
`0280f6f39f6012da50b6640bad438d9b7e763a1b0102094115d1b710c4dd79b6`. This proves the
end-to-end detection and redaction at the tested near-boundary positions. The current
test does not expose or assert the runtime tokenizer-derived window indices, so exact
placement across the window cut still needs explicit instrumentation before claiming
that acceptance criterion is verified.
