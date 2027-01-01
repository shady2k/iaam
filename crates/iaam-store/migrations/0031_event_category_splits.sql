-- Analytical category splits for individual events (ALX-5815).
--
-- Stored separately from the immutable `events` journal so splitting a
-- marketplace charge across multiple spending (or refund / income) categories
-- in `/v1/reports/flow` never modifies the recorded bank statement row.
CREATE TABLE event_category_splits (
    owner      TEXT NOT NULL,
    event      TEXT NOT NULL REFERENCES events (id),
    category   TEXT NOT NULL REFERENCES categories (id),
    amount     INTEGER NOT NULL CHECK (amount > 0),
    currency   TEXT NOT NULL,
    position   INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (owner, event, category)
) STRICT;

CREATE INDEX event_category_splits_by_event
    ON event_category_splits (owner, event, position);
