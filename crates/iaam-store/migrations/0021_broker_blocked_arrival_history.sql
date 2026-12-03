-- Portfolio replies expire independently of the operations that explained an
-- arrival. Keep the diagnosis in the account's broker history.
ALTER TABLE broker_blocked_arrivals RENAME TO previous_broker_blocked_arrivals;

CREATE TABLE broker_blocked_arrivals (
    owner                   TEXT NOT NULL,
    account                 TEXT NOT NULL,
    broker                  TEXT NOT NULL CHECK (length(broker) > 0),
    instrument              TEXT NOT NULL,
    operation_key           TEXT NOT NULL,
    withdrawal_operation_id TEXT CHECK (length(withdrawal_operation_id) > 0),
    redemption_operation_id TEXT CHECK (length(redemption_operation_id) > 0),
    outcome                 TEXT NOT NULL CHECK (outcome IN ('recorded', 'already_recorded', 'set_aside')),
    code                    TEXT,
    detail                  TEXT,
    recorded_at             TEXT NOT NULL,
    CHECK (withdrawal_operation_id IS NOT NULL OR redemption_operation_id IS NOT NULL),
    PRIMARY KEY (owner, account, broker, instrument, operation_key)
) STRICT;

INSERT INTO broker_blocked_arrivals
    (owner, account, broker, instrument, operation_key, withdrawal_operation_id,
     redemption_operation_id, outcome, code, detail, recorded_at)
SELECT s.owner, s.account, s.broker, a.instrument,
       coalesce('redemption/' || nullif(a.redemption_operation_id, ''),
                'withdrawal/' || a.withdrawal_operation_id),
       a.withdrawal_operation_id, nullif(a.redemption_operation_id, ''),
       a.outcome, a.code, a.detail, a.recorded_at
FROM previous_broker_blocked_arrivals a
JOIN broker_portfolio_snapshots s ON s.id = a.snapshot;

DROP TABLE previous_broker_blocked_arrivals;
