-- A document can return unreadable records without holding any rows.
-- Keep the entire first answer in the same transaction as its intake.
CREATE TABLE import_document_receipts (
    session TEXT NOT NULL REFERENCES import_sessions(id) ON DELETE CASCADE,
    document_hash TEXT NOT NULL,
    receipt TEXT NOT NULL,
    PRIMARY KEY (session, document_hash)
) STRICT;
