-- Versions created before the protected endpoint existed were generic versions.
-- Explicitly classify those rows as generic; protected writes always supply the flag.
ALTER TABLE document_versions
    ADD COLUMN protected BOOLEAN NOT NULL DEFAULT FALSE;

ALTER TABLE document_versions
    ALTER COLUMN protected DROP DEFAULT;
