-- Historical versions predate trustworthy classification. Preserve them as unknown
-- so readers cannot expose their content or entity offsets through the generic DTO.
ALTER TABLE document_versions
    ADD COLUMN protected BOOLEAN;
