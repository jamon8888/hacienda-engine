# Migration numbering convention

`sqlx`'s `_sqlx_migrations` tracking table is one table per physical Postgres
database, not one per crate. Every crate in this workspace that embeds its own
`sqlx::migrate!("./migrations")` and may run against the same database as
another such crate (e.g. via one shared `ApiState`/`HaciendaFacade` deployment)
must reserve a non-overlapping block of migration version numbers here, so two
crates never both claim the same version.

| Range       | Crate           | Migrations directory                |
|-------------|-----------------|--------------------------------------|
| `0001-0099` | `hacienda-core` | `hacienda-core/migrations/`          |
| `0100-0199` | `hacienda-rag`  | `crates/hacienda-rag/migrations/`    |

Reserve the next hundred-block here (in a new row above) before adding a
`sqlx::migrate!`-backed migrations directory to another crate. Version numbers
come from the file's `<VERSION>_<DESCRIPTION>.sql` prefix; sqlx resolves them by
that integer regardless of directory, so gaps within a reserved range are fine.

## Migration 0012: legacy document results

Migration `0012_redact_legacy_document_results.sql` clears entity `text` values and invalidates
legacy job results shaped like a Hacienda extraction result. It cannot determine whether
`document_versions.content` contains pseudonymized text or original extracted text, so it leaves
that column unchanged. Treat **all pre-0012 non-empty version content as unclassifiable** unless
the operator can establish its provenance without exporting or logging the content.

Before enabling document ingestion after deploying 0012 and 0013, audit and purge unclassifiable
content with an authorized database operator. These queries expose counts only; run them in the
deployment database, never against a customer copy on a developer machine. Do not select or export
the content values. If a count is non-zero and provenance cannot be established from trusted
metadata, clear non-empty content only for unclassified rows, retaining version metadata and any
newly classified versions:

```sql
BEGIN;

SELECT COUNT(*) AS nonempty_legacy_content_rows
FROM document_versions
WHERE protected IS NULL AND content <> '';

UPDATE document_versions
SET content = ''
WHERE protected IS NULL AND content <> '';

SELECT COUNT(*) AS remaining_nonempty_content_rows
FROM document_versions
WHERE protected IS NULL AND content <> '';

COMMIT;
```

The first count is the audit record; the final count must be zero. Keep only those counts and the
migration version in the change record. Do not place a raw-content backup in ordinary logs or
developer storage. This procedure is intentionally destructive to legacy version text; obtain any
required retention decision before running it. It does not purge entity offsets or document source
files stored outside `document_versions`.

## Migration 0013: document version protection class

Migration `0013_document_version_protected.sql` adds a nullable `protected` class. Existing
rows remain `NULL` (`unclassified`): protected writes existed before this migration and
there is no trusted provenance in the row to distinguish them from generic writes. New
writes explicitly store `false` (generic) or `true` (protected); the database has no default.

The API refuses to return content, entities, or diff lines for unclassified versions, even
if the operational purge below is skipped. This refusal protects data in transit only; it
does not remove or make safe the content or offsets still stored at rest. Operators must
still audit and purge unclassifiable non-empty legacy content before enabling ingestion,
using the count-only procedure above. Do not mark rows generic or protected without trusted
provenance. Rows that remain unclassified stay unavailable through full-version and diff
retrieval APIs, while version summaries continue to expose only sequence, hash, and timestamp.
