# Rune PS-2 #17 — local retrieval slice

**Status: partial implementation; PS-2 is not complete.** This note tracks the retrieval work stacked on Hacienda PR [#208](https://github.com/jamon8888/hacienda-engine/pull/208), whose protected dossier catalog and encrypted-vault APIs are still under review. It is implemented in Hacienda [PR #212](https://github.com/jamon8888/hacienda-engine/pull/212), stacked on PR #208. It targets [OpenCode Rune issue #17](https://github.com/jamon8888/opencode-rune/issues/17), not Hacienda issue #17 (the unrelated short-token proposal).

## Implemented in this slice

- Dossier ingestion passes the catalog's opaque `dossier_ref` to the protected Hacienda backend projection. The existing backend records it as `DocumentRecord.dossier_id` and on every chunk.
- Local search requires a complete current dossier inventory and matching `dossier_ref`; retrieval also supplies `RetrieveQuery.dossier_id` as a hard backend boundary. Results must match active indexed chunk references and current document versions or the command fails closed.
- Exact search uses the RAG full-text mode. Semantic search redacts the query first, embeds the resulting token-only text with the pinned local Xberg multilingual embedder, and uses the local vector index. No external reranker is configured.
- Search results contain only re-redacted title and passage text plus stable opaque document, version, and chunk references. The renderer validates those references.
- Added synthetic checks for exact/semantic mode selection and local pseudonymization of identity queries. The bridge suite verifies that requests carry the selected dossier/mode and that results contain stable opaque references; the Tauri Rust checks could not run on this host because `glib-2.0 >= 2.70` development files are missing.

The identity resolver currently uses Hacienda LocalFull's existing pseudonym key and pseudonym format. The dossier ID is a hard retrieval partition; it does not create an independent cryptographic pseudonym namespace or key per dossier.

## Local verification

- `npm run check --prefix apps/hacienda-secrecy-client` — passed (TypeScript, bridge syntax, 27 tests).
- `cargo test -p hacienda-rag should_and_dossier_and_version_when_both_scopes_are_set` — passed.
- `cargo test -p hacienda-backend persistence_is_idempotent_and_provider_content_is_tokenized` — passed; synthetic protected projection stayed token-only and retained its dossier id.
- `cargo fmt --manifest-path apps/hacienda-secrecy-client/src-tauri/Cargo.toml --check` and `git diff --check` — passed.
- `cargo test --manifest-path apps/hacienda-secrecy-client/src-tauri/Cargo.toml local_search_modes_use_exact_text_or_local_vectors` — blocked before compiling this crate: host `glib-2.0 >= 2.70` development files are unavailable.

## Acceptance criteria still unverified or not implemented

- PS-1 and Hacienda #145 must be accepted and verified; PR #208 is still open. This change does not establish the protected catalog/vault contract as merged or shipped.
- Hacienda #154 key backup, recovery, rotation, anti-rollback, and key ownership remain dependencies. No key lifecycle function is changed here.
- Rune's distinct cryptographic boundary for every dossier's references, token maps, chunks, embeddings, metadata, caches, and audit artifacts is not established by the shared LanceDB collection plus `dossier_id` filter.
- No network-capture proof is available here that query text, source text, vectors, or identifiers never leave the process. The code path selects embedded LanceDB and the local Xberg embedder; that is code evidence, not network proof.
- Synthetic deletion, backup restoration, and key-loss lifecycle behavior remains unverified. Row deletion is not represented as secure erasure.
- A separate reranking model is not implemented; vector search uses the local RAG backend's ranking.

Do not close Rune #17 or describe PS-2 as complete until the dependent criteria above, including deletion/restore and network proof, have evidence.
