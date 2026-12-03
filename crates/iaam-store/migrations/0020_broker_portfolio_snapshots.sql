-- =============================================================================
-- The broker's own portfolio answer, kept beside the journal (iaam-xzz5.8).
--
-- A sync already fetches the portfolio and reads the broker's quantity, its
-- current price and accrued coupon, its blocked flag and its blocked lots; it
-- then reduced all of that to one control claim per instrument and dropped
-- the rest. These tables keep the answer as the broker gave it, so an agent
-- can read "what does the broker say I hold now" without a second broker call
-- and without reconstructing the journal first.
--
-- It is deliberately NOT a journal event: it is not a fact about the owner's
-- money, it is a reading of the broker's opinion taken at a moment, and the
-- journal's own positions remain the valuation's source. One row per owner,
-- account and broker: the latest answer is the answer, and a sync that brings
-- an older answer (a cache served a yesterday response, `iaam-vg8te.1.1`)
-- must not displace it.
CREATE TABLE broker_portfolio_snapshots (
    id           TEXT PRIMARY KEY,
    owner        TEXT NOT NULL,
    account      TEXT NOT NULL,
    -- The broker code the sync opened its channel for.
    broker       TEXT NOT NULL CHECK (length(broker) > 0),
    -- The channel's source identity, as the app printed it.
    source       TEXT NOT NULL,
    -- 'requested' when the channel answered for the requested date, 'current'
    -- when it reports its present holdings whatever was requested.
    as_of        TEXT NOT NULL CHECK (as_of IN ('requested', 'current')),
    -- The answer's own UTC day, and the instant the transport first saw it in
    -- Unix nanoseconds: the moment is what makes the snapshot's age readable,
    -- and nanoseconds order two answers without the second-precision tie the
    -- written timestamps of this schema's other tables have.
    observed_on  TEXT,
    observed_at  INTEGER NOT NULL,
    recorded_at  TEXT NOT NULL,
    -- The interval the sync covered, ISO dates, inclusive ends.
    range_from   TEXT NOT NULL,
    range_to     TEXT NOT NULL
) STRICT;

CREATE UNIQUE INDEX broker_portfolio_snapshots_latest
    ON broker_portfolio_snapshots (owner, account, broker);

CREATE TABLE broker_portfolio_positions (
    snapshot               TEXT NOT NULL REFERENCES broker_portfolio_snapshots(id) ON DELETE CASCADE,
    instrument             TEXT NOT NULL,
    -- instrumentType as the broker named it, uninterpreted.
    instrument_type        TEXT,
    -- Quantity in instrument units, kept as the decimal text the broker stated.
    quantity               TEXT NOT NULL,
    quantity_lots          TEXT,
    -- The broker's blocked flag, in its own column and never folded into
    -- quantity, blocked_lots or the position's value: a zero valuation is easy
    -- to mistake for a zero quantity (iaam-xzz5.11).
    blocked                INTEGER CHECK (blocked IN (0, 1)),
    -- The blocked quantity in lots, the broker's own unit for the field.
    -- Kept apart from `quantity`: the answer carries no lot size, so the two
    -- must not be combined into a guess.
    blocked_lots           TEXT,
    -- The broker's current price and accrued coupon per unit, in decimal
    -- precision (a bond price is a percentage of nominal, not kopecks).
    current_price          TEXT,
    current_price_currency TEXT,
    accrued_coupon         TEXT,
    accrued_coupon_currency TEXT,
    PRIMARY KEY (snapshot, instrument)
) STRICT;

-- What happened to each blocked-asset arrival a sync derived or withheld
-- (iaam-xzz5.11). The reason used to live only in debug logs that rotate, so
-- investigating a blocked position needed another broker sync; this table
-- keeps one row per paired withdrawal of the last snapshot's sync, with the
-- outcome and its code.
CREATE TABLE broker_blocked_arrivals (
    snapshot                TEXT NOT NULL REFERENCES broker_portfolio_snapshots(id) ON DELETE CASCADE,
    instrument              TEXT NOT NULL,
    withdrawal_operation_id TEXT NOT NULL CHECK (length(withdrawal_operation_id) > 0),
    redemption_operation_id TEXT,
    -- recorded: the derived arrival was appended in this sync.
    -- already_recorded: it was already in the journal and the sync left it.
    -- set_aside: nothing was derived; `code` says why.
    outcome                 TEXT NOT NULL CHECK (outcome IN ('recorded', 'already_recorded', 'set_aside')),
    code                    TEXT,
    detail                  TEXT,
    recorded_at             TEXT NOT NULL,
    PRIMARY KEY (snapshot, withdrawal_operation_id)
) STRICT;

CREATE INDEX broker_blocked_arrivals_by_instrument
    ON broker_blocked_arrivals (snapshot, instrument);
