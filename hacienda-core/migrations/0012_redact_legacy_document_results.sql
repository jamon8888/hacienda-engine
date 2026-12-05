-- 0012_redact_legacy_document_results.sql
-- Remove clear entity spans written by older API versions before safe DTO projection.
-- Successful document jobs are transient results; legacy HaciendaResult payloads may
-- contain original entity spans (and extraction-only content), so invalidate them.

UPDATE document_versions AS version
SET entities_json = (
    SELECT COALESCE(
        jsonb_agg(
            CASE
                WHEN jsonb_typeof(entity.value) = 'object' AND entity.value ? 'text'
                    THEN jsonb_set(entity.value, '{text}', '""'::jsonb, true)
                ELSE entity.value
            END
            ORDER BY entity.ordinality
        ),
        '[]'::jsonb
    )
    FROM jsonb_array_elements(
        CASE
            WHEN jsonb_typeof(version.entities_json) = 'array' THEN version.entities_json
            ELSE '[]'::jsonb
        END
    ) WITH ORDINALITY AS entity(value, ordinality)
)
WHERE jsonb_typeof(version.entities_json) = 'array'
  AND EXISTS (
      SELECT 1
      FROM jsonb_array_elements(version.entities_json) AS entity(value)
      WHERE jsonb_typeof(entity.value) = 'object'
        AND COALESCE(entity.value->>'text', '') <> ''
  );

CREATE FUNCTION hacienda_try_jsonb(input TEXT) RETURNS JSONB
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
BEGIN
    RETURN input::jsonb;
EXCEPTION WHEN others THEN
    RETURN NULL;
END;
$$;

UPDATE jobs
SET status = 'failed',
    result_json = NULL,
    error = 'Legacy document result removed by privacy-safe result migration; resubmit the document.',
    updated_at = clock_timestamp()
WHERE result_json IS NOT NULL
  AND COALESCE(
      hacienda_try_jsonb(result_json) ?& ARRAY['extraction', 'pii'],
      false
  );

DROP FUNCTION hacienda_try_jsonb(TEXT);
