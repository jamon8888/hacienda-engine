# Hacienda context map

Read the context most relevant to the work, along with applicable ADRs in `docs/adr/` and any context-scoped ADRs.

| Context | Entry points | Documentation |
|---|---|---|
| Core processing, PII, redaction, audit, review, compliance | `hacienda-core/`, `hacienda/` | `docs/features-and-roadmap.md`, crate/module docs |
| REST API, authentication, OpenAPI | `hacienda-api/` | `hacienda-api/README.md`, `docs/configuration.md` |
| RAG and retrieval backends | `crates/hacienda-rag/`, `crates/hacienda-backend/` | Crate READMEs/design docs; `integrations/LIMITATIONS.md` |
| Desktop client and installation profiles | `apps/hacienda-secrecy-client/`, `crates/hacienda-client-core/`, `crates/hacienda-installation/` | Adjacent READMEs and `docs/wayfinder/` design records |
| CLI and MCP | `hacienda-cli/`, `hacienda-mcp/` | Component READMEs and `--help` output |
| Language SDKs and integrations | `sdks/`, `integrations/` | `sdks/README.md`, `integrations/README.md`, `integrations/LIMITATIONS.md` |
| Browser Studio | `apps/hacienda-studio/`, `crates/hacienda-wasm/` | Component docs; consult only when the task includes Studio |

For current product status, use `docs/features-and-roadmap.md`; dated specs and plans are historical unless confirmed against current code.
