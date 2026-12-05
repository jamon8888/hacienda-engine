# Issue #203: GLiNER2 long-input investigation

## Finding

Hacienda pins Xberg at `30ea0f7b5d9990042c3cf2ce1edffc9c157967a4`. In that revision,
`xberg-gliner/src/candle/pipeline.rs::run_pipeline` calls `encode_v2` for the entire
input, then uses `min(encoded.input_ids.len(), encoder.config.max_position_embeddings)`
for the encoder input. It filters `text_positions` to that shortened sequence and returns
scores for the surviving prefix. This silently omits the input suffix.

Hacienda's `PiiPipeline::detect` runs regex over the complete input, calls
`NerDetector::detect` once, and merges both result sets over whole-input byte offsets.
`PiiPipeline::process` and `scan` are called by facade paths including
`redact_text_with_auth`, `redact_string_field`, and `spawn_detection` in
`hacienda-core/src/facade.rs`. The lower-level detector accepts only Xberg's
`NerBackend` trait object.

## Hacienda-side API blocker

The pinned public Xberg API does not expose the effective GLiNER2 token limit, its exact
V2 splitter or pre-tokenized tokenizer, or a chunked extraction method. `Gliner2Candle`
keeps the tokenizer, splitter, and encoder private; `CandleBackend` keeps the model private
behind `NerBackend`. Hacienda therefore cannot determine token-safe chunk boundaries or
the schema prompt's exact token cost through the API it has. Reimplementing those private
details in Hacienda would duplicate model preprocessing and risk mismatched byte spans.

The Xberg backend performs synchronous Candle inference inside `NerBackend::detect`.
Wrapping the async call in a Hacienda timeout cannot stop that synchronous work, so it
would not provide the requested hard latency bound. Hacienda can bound aggregate work
only after Xberg exposes chunk-level execution and cancellation that reaches running
inference; a check between chunks cannot bound a slow individual inference.

## Smallest upstream integration

Add a public bounded full-input extraction operation to Xberg's GLiNER2 Candle path and
have `CandleBackend::detect` use it. It should:

1. Split with Xberg's own V2 splitter and count the exact encoded token sequence including
   schema tokens using its own tokenizer and `max_position_embeddings`.
2. Build windows that fit the limit, with overlap large enough for the decoder's maximum
   span width; translate each result back to whole-input UTF-8 byte offsets.
3. Merge duplicate overlapping-window predictions deterministically and return an error
   if request token or chunk-count budgets are exceeded; make deadline/cancellation
   checks observable while an inference is running.
4. Reject an over-limit input if it cannot be fully covered, rather than returning a
   prefix result.

After that API is available at the pinned revision, Hacienda can keep its existing
whole-input regex pass, consume the full-input model spans, run the existing merge once,
and preserve the current redaction and alias behavior.

## Safe behavior until then

Do not add a Hacienda byte/character cutoff or split on guessed token counts and treat the
result as successful. The only safe current behavior for inputs that may exceed the model
context is an explicit backend error before producing a successful redaction result; this
requires the upstream backend to detect its own exact token overflow. The current pinned
Xberg backend does not do so, which is the remaining blocker for a complete Hacienda-only
fix.

No real PII or credentials were used in this investigation.
