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

Before enabling document ingestion after deploying 0012, audit and purge unclassifiable content
with an authorized database operator. These queries expose counts only; run them in the
deployment database, never against a customer copy on a developer machine. Do not select or export
the content values. If a count is non-zero and provenance cannot be established from trusted
metadata, clear all non-empty version content while retaining version metadata:

```sql
BEGIN;

SELECT COUNT(*) AS nonempty_legacy_content_rows
FROM document_versions
WHERE content <> '';

UPDATE document_versions
SET content = ''
WHERE content <> '';

SELECT COUNT(*) AS remaining_nonempty_content_rows
FROM document_versions
WHERE content <> '';

COMMIT;
```

The first count is the audit record; the final count must be zero. Keep only those counts and the
migration version in the change record. Do not place a raw-content backup in ordinary logs or
developer storage. This procedure is intentionally destructive to legacy version text; obtain any
required retention decision before running it. It does not purge document source files stored
outside `document_versions`.

## Migration 0013: document version protection class

Migration `0013_document_version_protected.sql` adds a nullable `protected` BOOLEAN column
to `document_versions`. The three states are:

- `NULL` (unclassified) — legacy rows created before this migration. These are **excluded
  from all version queries** (`list_versions`, `get_version`, `GET /v1/documents/{id}`,
  `GET /v1/documents/{id}/diff`). The API fails closed: unclassified rows return 404/empty
  as if they do not exist. This prevents silent downgrading of protected legacy content to
  generic.
- `true` (protected) — versions created via the protected processing endpoint.
- `false` (generic) — versions created via the generic processing endpoint.

**New writes must supply `protected` explicitly** (`Some(true)` or `Some(false)`). The store
rejects `None` at write time. There is no DEFAULT on the column.

The class controls the entity wire projection; it does **not** make legacy `content` safe
or change the 0012 purge requirements. Operational purge of pre-0012 unclassifiable content
is still required for data at rest. API refusal is enforced even if the purge step is
skipped: unclassified rows are never returned by the API.

### Verification queries

```sql
-- Count unclassified (legacy) rows — must be purged for data-at-rest compliance
SELECT COUNT(*) AS unclassified_legacy_rows
FROM document_versions
WHERE protected IS NULL;

-- Optional: clear unclassified content while retaining metadata (destructive, requires
-- retention decision)
BEGIN;
UPDATE document_versions
SET content = '', entities_json = '[]'::jsonb
WHERE protected IS NULL;
COMMIT;
```

The first count is the audit record. Keep only counts and the migration version in the change
record. Do not place raw-content backups in ordinary logs or developer storage.
