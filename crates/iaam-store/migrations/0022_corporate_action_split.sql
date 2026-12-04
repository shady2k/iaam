-- A split changes position units without cash or fixed security quantities.
CREATE TABLE event_corporate_action_new (
    event         TEXT PRIMARY KEY REFERENCES events (id),
    action_kind   TEXT NOT NULL,
    -- partial_redemption, redemption.
    instrument    TEXT REFERENCES instruments (id),
    -- conversion.
    predecessor   TEXT REFERENCES instruments (id),
    successor     TEXT REFERENCES instruments (id),
    custody       TEXT REFERENCES custody_places (id),
    -- partial_redemption, redemption.
    quantity      TEXT,
    -- conversion.
    quantity_in   TEXT,
    quantity_out  TEXT,
    ratio         TEXT,
    -- partial_redemption, redemption: PerUnitAmount.
    principal_returned_per_unit_value    TEXT,
    principal_returned_per_unit_currency TEXT,
    -- redemption only: exact source-posted principal.
    posted_principal_minor INTEGER,
    posted_principal_currency TEXT,
    -- conversion only.
    fractional      TEXT,
    basis_transfer  TEXT,
    effective_date  TEXT NOT NULL,
    record_date     TEXT,
    grounds         TEXT,
    -- BasisAllocation, partial_redemption only (spec §4.3): four columns of
    -- meaning, six of storage, because `Known` carries `share` and an
    -- `AllocationEvidence { inputs_hash, knowledge_as_of, algorithm_version }`
    -- — dropping the evidence loses the audit of how the share was computed.
    allocation_kind        TEXT,
    allocation_gap         TEXT,
    allocation_share       TEXT,
    allocation_inputs_hash TEXT,
    allocation_known_as_of TEXT,
    allocation_algorithm   INTEGER,

    split_before    INTEGER,
    split_after     INTEGER,
    split_secid     TEXT,
    split_isin      TEXT,
    split_reference TEXT,

    CHECK ((split_before IS NOT NULL) = (action_kind = 'split')),
    CHECK ((split_after IS NOT NULL) = (action_kind = 'split')),
    CHECK (split_before IS NULL OR split_before BETWEEN 1 AND 4294967295),
    CHECK (split_after IS NULL OR split_after BETWEEN 1 AND 4294967295),
    CHECK (split_before != split_after),
    CHECK ((split_secid IS NULL) = (split_isin IS NULL)),
    CHECK ((split_secid IS NULL) = (split_reference IS NULL)),
    CHECK (action_kind = 'split' OR split_secid IS NULL),
    CHECK (action_kind IN ('partial_redemption', 'redemption', 'conversion', 'split')),
    CHECK (action_kind != 'conversion' OR custody IS NOT NULL),
    CHECK ((principal_returned_per_unit_value IS NULL) = (principal_returned_per_unit_currency IS NULL)),
    CHECK ((posted_principal_minor IS NULL) = (posted_principal_currency IS NULL)),
    CHECK (action_kind = 'redemption' OR posted_principal_minor IS NULL),
    CHECK (fractional IS NULL OR fractional IN ('cash_compensated', 'rounded_down', 'not_applicable')),
    CHECK (basis_transfer IS NULL OR basis_transfer IN ('carry_over', 'restart')),
    CHECK (allocation_kind IS NULL OR allocation_kind IN ('unknown', 'known')),
    CHECK (allocation_gap IS NULL OR allocation_gap IN (
        'not_computed', 'schedule_missing', 'schedule_not_validated', 'no_repayment_on_date',
        'amount_mismatch', 'currency_mismatch', 'ambiguous_same_date_repayments', 'invalid_prefix'
    )),
    CHECK ((allocation_kind = 'unknown') = (allocation_gap IS NOT NULL)),
    CHECK ((allocation_kind = 'known')   = (allocation_share IS NOT NULL)),
    CHECK ((allocation_kind = 'known')   = (allocation_inputs_hash IS NOT NULL)),
    CHECK ((allocation_kind = 'known')   = (allocation_known_as_of IS NOT NULL)),
    CHECK ((allocation_kind = 'known')   = (allocation_algorithm IS NOT NULL)),
    CHECK (
        CASE action_kind
            WHEN 'partial_redemption' THEN
                instrument IS NOT NULL AND quantity IS NOT NULL
                AND principal_returned_per_unit_value IS NOT NULL
                AND allocation_kind IS NOT NULL
                AND predecessor IS NULL AND successor IS NULL
                AND quantity_in IS NULL AND quantity_out IS NULL AND ratio IS NULL
                AND fractional IS NULL AND basis_transfer IS NULL
            WHEN 'redemption' THEN
                instrument IS NOT NULL AND quantity IS NOT NULL
                AND ((principal_returned_per_unit_value IS NOT NULL) != (posted_principal_minor IS NOT NULL))
                AND allocation_kind IS NULL
                AND predecessor IS NULL AND successor IS NULL
                AND quantity_in IS NULL AND quantity_out IS NULL AND ratio IS NULL
                AND fractional IS NULL AND basis_transfer IS NULL
            WHEN 'split' THEN
                instrument IS NOT NULL AND quantity IS NULL AND custody IS NULL
                AND predecessor IS NULL AND successor IS NULL
                AND quantity_in IS NULL AND quantity_out IS NULL AND ratio IS NULL
                AND fractional IS NULL AND basis_transfer IS NULL
                AND principal_returned_per_unit_value IS NULL
                AND record_date IS NULL AND grounds IS NULL AND allocation_kind IS NULL
            WHEN 'conversion' THEN
                predecessor IS NOT NULL AND successor IS NOT NULL
                AND ratio IS NOT NULL AND quantity_in IS NOT NULL AND quantity_out IS NOT NULL
                AND fractional IS NOT NULL AND basis_transfer IS NOT NULL
                AND allocation_kind IS NULL
                AND instrument IS NULL AND quantity IS NULL
                AND principal_returned_per_unit_value IS NULL
        END
    )
) STRICT;

INSERT INTO event_corporate_action_new SELECT *, NULL, NULL, NULL, NULL, NULL FROM event_corporate_action;
DROP TABLE event_corporate_action;
ALTER TABLE event_corporate_action_new RENAME TO event_corporate_action;

-- An observation receipt is not proof of the broker's position-effective cut.
ALTER TABLE broker_portfolio_snapshots ADD COLUMN
    receipt_proven INTEGER NOT NULL DEFAULT 0 CHECK (receipt_proven IN (0, 1));
ALTER TABLE broker_portfolio_snapshots ADD COLUMN position_effective_at INTEGER;
ALTER TABLE broker_portfolio_snapshots ADD COLUMN position_window_start INTEGER;
ALTER TABLE broker_portfolio_snapshots ADD COLUMN position_window_end INTEGER;
ALTER TABLE broker_portfolio_snapshots ADD COLUMN
    operation_coverage INTEGER NOT NULL DEFAULT 0 CHECK (operation_coverage IN (0, 1));

-- Refusal metadata for one dated split boundary, absent on other refused rows.
ALTER TABLE event_coverage_gap_rows ADD COLUMN split_json TEXT
    CHECK (split_json IS NULL OR json_valid(split_json));
