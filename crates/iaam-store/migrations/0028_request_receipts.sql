-- Request idempotency receipts for write routes without a natural key
-- (ADR 0042 point 4). Stored in the same transaction as the write they answer;
-- refused requests store no receipt.
--
-- Instance-local: a receipt keeps one HTTP status and response body for a
-- caller retrying on this instance after a lost response, not portfolio state
-- a bundle archive should carry to another instance.
CREATE TABLE request_receipts (
    owner           TEXT NOT NULL,
    route           TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    request_hash    TEXT NOT NULL,
    response_status INTEGER NOT NULL CHECK (response_status BETWEEN 100 AND 599),
    response_body   TEXT NOT NULL,
    recorded_at     TEXT NOT NULL,
    PRIMARY KEY (owner, route, idempotency_key)
) STRICT;
