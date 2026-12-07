-- Versions created before the protected endpoint existed are unclassified.
-- They MUST NOT be silently treated as generic; retrieval fails closed.
-- Protected writes (true) and generic writes (false) both set the flag explicitly.
-- Unclassified rows (NULL) are excluded from all version queries.
ALTER TABLE document_versions
    ADD COLUMN protected BOOLEAN;

-- No DEFAULT — new writes must supply TRUE or FALSE explicitly.
