//! A database written before a column existed gains it, rather than being
//! expected to have had it all along.
//!
//! `0001_schema.sql` is the collapse of thirty-one migrations, and it was
//! collapsible only because the database was empty when it happened. It is not
//! empty now: the owner's journal is in it. So a column added to that file
//! would be applied to a database created afterwards and skipped entirely by
//! one already at `user_version = 1` — which is every database that holds
//! anything — and the first statement naming the column would fail at run time
//! on his own data.
//!
//! This test stands in for the owner's file. It cannot open a database written
//! by an older build, so it makes one: a current database with the column
//! dropped, the table `0003_event_stated_securities_value.sql` adds removed,
//! and the version wound back — the shape a version-1 database actually has.

use iaam_core::ids::{AccountId, OwnerId};
use iaam_store::SqliteStore;
use iaam_store::schema::{SCHEMA_VERSION, migrate};
use iaam_store::sync_refusals::{SyncRefusalFilter, SyncRefusalRecord};
use uuid::Uuid;

/// Wind a current database back to the shape a version-1 build left behind.
///
/// Everything a migration after the first added and a catch-up `migrate` must
/// therefore add again: the tables, the columns and the rebuilt
/// `event_corporate_action`. A database opened by `SqliteStore::open` already
/// holds all of it, and `migrate` would stop on the first `CREATE TABLE`,
/// `ADD COLUMN` or rebuild naming something that is there — so **every
/// migration that adds a column or a table belongs here too**, in the same
/// commit as the migration.
fn rewind_later_migrations(conn: &rusqlite::Connection) {
    conn.execute_batch("DROP TABLE event_category_splits;")
        .expect("remove version-31 event category splits table");
    conn.execute_batch("DROP TABLE request_receipts;")
        .expect("remove version-28 request receipts table");
    conn.execute_batch(
        "ALTER TABLE issue_terms DROP COLUMN current_face_value; \
         ALTER TABLE issue_terms DROP COLUMN face_value_type;",
    )
    .expect("remove version-27 indexed face value columns");
    conn.execute_batch("ALTER TABLE event_coverage_gap_rows DROP COLUMN split_json;")
        .expect("remove version-25 split refusal metadata");
    conn.execute_batch(
        "DROP TABLE broker_blocked_arrivals; \
         DROP TABLE broker_portfolio_positions; \
         DROP TABLE broker_portfolio_snapshots;",
    )
    .expect("remove version-20 broker portfolio snapshots");
    conn.execute_batch(
        "DROP TABLE import_document_receipts; \
         ALTER TABLE import_observations DROP COLUMN intake_receipt; \
         ALTER TABLE import_questions DROP COLUMN answer_receipt; \
         ALTER TABLE import_sessions DROP COLUMN commit_revision; \
         ALTER TABLE import_sessions DROP COLUMN commit_receipt;",
    )
    .expect("remove the import receipts of migrations 0022 through 0024");
    conn.execute_batch("DROP TABLE instrument_broker_blocks;")
        .expect("remove version-18 broker handle evidence");
    conn.execute_batch("ALTER TABLE instruments DROP COLUMN blocked_tca_flag;")
        .expect("remove version-17 broker trading block");
    conn.execute_batch(
        "DROP TABLE event_currency_exchange; DROP TABLE event_securities_transfer_out;",
    )
    .expect("remove version-15 and version-16 detail tables");
    conn.execute_batch("ALTER TABLE event_tax DROP COLUMN instrument;")
        .expect("remove the version-13 tax instrument");
    let legacy = include_str!("../migrations/0001_schema.sql");
    let start = legacy
        .find("CREATE TABLE event_corporate_action (")
        .unwrap();
    let end = start + legacy[start..].find(") STRICT;").unwrap() + ") STRICT;".len();
    let create = legacy[start..end].replace(
        "CREATE TABLE event_corporate_action (",
        "CREATE TABLE event_corporate_action_old (",
    );
    conn.execute_batch(&create)
        .expect("restore the pre-version-11 corporate-action shape");
    conn.execute_batch(
        "INSERT INTO event_corporate_action_old (
             event, action_kind, instrument, predecessor, successor, custody,
             quantity, quantity_in, quantity_out, ratio,
             principal_returned_per_unit_value, principal_returned_per_unit_currency,
             fractional, basis_transfer, effective_date, record_date, grounds,
             allocation_kind, allocation_gap, allocation_share,
             allocation_inputs_hash, allocation_known_as_of, allocation_algorithm
         ) SELECT
             event, action_kind, instrument, predecessor, successor, custody,
             quantity, quantity_in, quantity_out, ratio,
             principal_returned_per_unit_value, principal_returned_per_unit_currency,
             fractional, basis_transfer, effective_date, record_date, grounds,
             allocation_kind, allocation_gap, allocation_share,
             allocation_inputs_hash, allocation_known_as_of, allocation_algorithm
         FROM event_corporate_action;
         DROP TABLE event_corporate_action;
         ALTER TABLE event_corporate_action_old RENAME TO event_corporate_action;",
    )
    .expect("remove the version-14 posted-principal columns");
}

#[test]
fn version_twenty_five_preserves_redemption_and_accepts_unit_redemption() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for (version, sql) in iaam_store::schema::MIGRATIONS {
        if version <= 25 {
            conn.execute_batch(sql).unwrap();
        }
    }
    conn.execute_batch(
        "INSERT INTO accounts (id, owner, title, created_at) VALUES ('a', 'o', 'Account', '2026-01-01T00:00:00Z');
         INSERT INTO instruments (id, kind, symbol, title, denomination_currency, settlement_currency, quote_currency, created_at) VALUES ('i', 'bond', 'BOND', 'Bond', 'RUB', 'RUB', 'RUB', '2026-01-01T00:00:00Z');
         INSERT INTO events (id, owner, account, kind, effective_date, sequence, confidence, relation_kind, recorded_at, source, raw_hash, parser_version)
         VALUES ('old', 'o', 'a', 'corporate_action', '2026-01-02', 1, 'known', 'none', '2026-01-02T00:00:00Z', 'file', 'hash', 'v1'),
                ('new', 'o', 'a', 'corporate_action', '2026-01-02', 2, 'known', 'none', '2026-01-02T00:00:00Z', 'file', 'hash2', 'v1');
         INSERT INTO event_corporate_action (event, action_kind, instrument, quantity, principal_returned_per_unit_value, principal_returned_per_unit_currency, effective_date)
         VALUES ('old', 'redemption', 'i', '10', '100', 'RUB', '2026-01-02');
         PRAGMA user_version = 25;",
    ).unwrap();
    migrate(&conn).unwrap();
    let old: String = conn
        .query_row(
            "SELECT action_kind FROM event_corporate_action WHERE event = 'old'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(old, "redemption");
    conn.execute_batch(
        "INSERT INTO event_corporate_action (event, action_kind, instrument, quantity, posted_principal_minor, posted_principal_currency, effective_date)
         VALUES ('new', 'unit_redemption', 'i', '3', 100, 'RUB', '2026-01-02');",
    ).unwrap();
    let new: String = conn
        .query_row(
            "SELECT action_kind FROM event_corporate_action WHERE event = 'new'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(new, "unit_redemption");
    assert!(
        conn.execute(
            "UPDATE event_corporate_action SET instrument = NULL WHERE event = 'new'",
            []
        )
        .is_err()
    );
    assert!(conn.execute("UPDATE event_corporate_action SET posted_principal_minor = NULL, posted_principal_currency = NULL WHERE event = 'new'", []).is_err());
}

#[test]
fn version_nineteen_gains_the_broker_portfolio_snapshot_tables() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for (version, sql) in iaam_store::schema::MIGRATIONS {
        if version <= 19 {
            conn.execute_batch(sql).unwrap();
        }
    }
    conn.execute_batch("PRAGMA user_version = 19;").unwrap();
    migrate(&conn).unwrap();
    // A database that predates the snapshot, positions and arrival history
    // gains all three.
    conn.execute_batch(
        "INSERT INTO broker_portfolio_snapshots
             (id, owner, account, broker, source, as_of, observed_on,
              observed_at, recorded_at, range_from, range_to)
         VALUES ('s', 'o', 'a', 'tinkoff', 'src', 'current', '2026-12-03',
                 1, '2026-12-03T00:00:00Z', '2026-12-01', '2026-12-03');
         INSERT INTO broker_portfolio_positions
             (snapshot, instrument, quantity, blocked, blocked_lots,
              current_price, current_price_currency)
         VALUES ('s', 'i', '10', 1, '4', '125.5', 'RUB');
         INSERT INTO broker_blocked_arrivals
             (owner, account, broker, instrument, operation_key, withdrawal_operation_id,
              outcome, code, recorded_at)
         VALUES ('o', 'a', 'tinkoff', 'i', 'withdrawal/w', 'w', 'set_aside',
                 'instrument_not_blocked', '2026-12-03T00:00:00Z');",
    )
    .expect("the gained tables accept the answer they exist for");
}

#[test]
fn version_twenty_preserves_arrivals_when_their_original_snapshot_is_deleted() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for (version, sql) in iaam_store::schema::MIGRATIONS {
        if version <= 20 {
            conn.execute_batch(sql).unwrap();
        }
    }
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         INSERT INTO broker_portfolio_snapshots
             (id, owner, account, broker, source, as_of, observed_at, recorded_at, range_from, range_to)
         VALUES ('s', 'o', 'a', 'tinkoff', 'src', 'current', 1,
                 '2026-12-03T00:00:00Z', '2026-12-01', '2026-12-03');
         INSERT INTO broker_blocked_arrivals
             (snapshot, instrument, withdrawal_operation_id, redemption_operation_id,
              outcome, recorded_at)
         VALUES ('s', 'i', 'w', 'r', 'recorded', '2026-12-03T00:00:00Z');
         PRAGMA user_version = 20;",
    ).unwrap();
    migrate(&conn).unwrap();
    conn.execute("DELETE FROM broker_portfolio_snapshots WHERE id = 's'", [])
        .unwrap();
    let kept = conn
        .query_row(
            "SELECT operation_key, withdrawal_operation_id, outcome FROM broker_blocked_arrivals
         WHERE owner = 'o' AND account = 'a' AND broker = 'tinkoff' AND instrument = 'i'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        kept,
        (
            "redemption/r".to_owned(),
            "w".to_owned(),
            "recorded".to_owned()
        )
    );
}

/// A database written before the import kept its answers gains that place, and
/// one written by the build that shipped the broker snapshot gains it too: the
/// deployment's schema and the older one both reach the same shape.
#[test]
fn an_older_database_gains_the_saved_import_responses() {
    for (from, label) in [
        (19, "the deployment's previous schema"),
        (21, "after PR #28"),
        (23, "with row receipts already installed"),
    ] {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for (version, sql) in iaam_store::schema::MIGRATIONS {
            if version <= from {
                conn.execute_batch(sql).unwrap();
            }
        }
        conn.execute_batch(&format!(
            "PRAGMA user_version = {from};
             INSERT INTO import_sessions (id, owner, state, opened_at)
             VALUES ('s', 'o', 'committed', '2026-12-03T00:00:00Z');
             INSERT INTO import_observations (session, row, concluded, payload)
             VALUES ('s', 1, 0, '{{}}');"
        ))
        .unwrap();
        migrate(&conn).unwrap();
        // Nothing is back-filled: rows written before the migration keep
        // silence rather than claiming an answer nobody gave.
        let kept: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT commit_revision, commit_receipt FROM import_sessions WHERE id = 's'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            kept,
            (None, None),
            "a reopened session records no answer ({label})"
        );
        conn.execute(
            "UPDATE import_sessions SET commit_revision = 'r', commit_receipt = '{}' WHERE id = 's'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE import_observations SET intake_receipt = '{}' WHERE session = 's' AND row = 1",
            [],
        )
        .unwrap();
        let document_receipts: u32 = conn
            .query_row("SELECT COUNT(*) FROM import_document_receipts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            document_receipts, 0,
            "a prior document has no invented receipt ({label})"
        );
    }
}

#[test]
fn version_seventeen_rebuilds_unverifiable_blocks_from_handle_evidence() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for (version, sql) in iaam_store::schema::MIGRATIONS {
        if version <= 17 {
            conn.execute_batch(sql).unwrap();
        }
    }
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         INSERT INTO instruments (id, kind, symbol, title, denomination_currency, settlement_currency, quote_currency, created_at, blocked_tca_flag)
         VALUES ('i', 'bond', 'BOND', 'Bond', 'RUB', 'RUB', 'RUB', '2026-01-01T00:00:00Z', 1);
         PRAGMA user_version = 17;"
    ).unwrap();
    migrate(&conn).unwrap();
    let blocked: bool = conn
        .query_row(
            "SELECT blocked_tca_flag FROM instruments WHERE id = 'i'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !blocked,
        "the old last-write-wins aggregate has no known handle"
    );
    let count: i64 = conn
        .query_row("SELECT count(*) FROM instrument_broker_blocks", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0, "migration must not invent handle evidence");
    conn.execute(
        "INSERT INTO instrument_broker_blocks VALUES ('i', 'tinkoff:uid:test', 1)",
        [],
    )
    .unwrap();
    for sql in [
        "INSERT INTO instrument_broker_blocks VALUES ('i', 'tinkoff:uid:test', 0)",
        "INSERT INTO instrument_broker_blocks VALUES ('i', '', 0)",
        "INSERT INTO instrument_broker_blocks VALUES ('i', 'other', 2)",
        "INSERT INTO instrument_broker_blocks VALUES ('missing', 'other', 0)",
    ] {
        assert!(conn.execute(sql, []).is_err());
    }
    let title: String = conn
        .query_row("SELECT title FROM instruments WHERE id = 'i'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(title, "Bond");
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
}

#[test]
fn version_sixteen_instruments_gain_an_unblocked_default() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for (version, sql) in iaam_store::schema::MIGRATIONS {
        if version <= 16 {
            conn.execute_batch(sql).unwrap();
        }
    }
    conn.execute_batch(
        "INSERT INTO instruments (id, kind, symbol, title, denomination_currency, settlement_currency, quote_currency, created_at)
         VALUES ('i', 'bond', 'BOND', 'Bond', 'RUB', 'RUB', 'RUB', '2026-01-01T00:00:00Z');
         PRAGMA user_version = 16;",
    ).unwrap();
    migrate(&conn).unwrap();
    let blocked: bool = conn
        .query_row(
            "SELECT blocked_tca_flag FROM instruments WHERE id = 'i'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!blocked);
    assert!(
        conn.execute("UPDATE instruments SET blocked_tca_flag = 2", [])
            .is_err()
    );
}

#[test]
fn version_fourteen_upgrade_preserves_journal_and_foreign_keys() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for (version, sql) in iaam_store::schema::MIGRATIONS {
        if version <= 14 {
            conn.execute_batch(sql).unwrap();
        }
    }
    conn.execute_batch(
        "PRAGMA user_version = 14;
         PRAGMA foreign_keys = ON;
         INSERT INTO accounts (id, owner, title, created_at)
         VALUES ('a', 'o', 'Account', '2026-01-01T00:00:00Z');
         INSERT INTO events (id, owner, account, kind, effective_date, sequence, confidence, relation_kind, recorded_at, source, raw_hash, parser_version)
         VALUES ('e', 'o', 'a', 'cash_in', '2026-01-02', 1, 'known', 'none', '2026-01-02T00:00:00Z', 'file', 'hash', 'v1');
         INSERT INTO event_legs (event, ordinal, kind, account, amount, currency)
         VALUES ('e', 0, 'cash', 'a', 100, 'RUB');"
    ).unwrap();
    migrate(&conn).expect("upgrade populated version fourteen");
    let amount: i64 = conn
        .query_row(
            "SELECT amount FROM event_legs WHERE event = 'e'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(amount, 100);
    let violations: i64 = conn
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(violations, 0);
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
}

fn user_version(store: &SqliteStore) -> u32 {
    store
        .connection()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("reading the schema version")
}

fn events_has_counterparty(store: &SqliteStore) -> bool {
    store
        .connection()
        .prepare("SELECT source_counterparty FROM events LIMIT 0")
        .is_ok()
}

fn has_stated_securities_value_table(store: &SqliteStore) -> bool {
    store
        .connection()
        .prepare("SELECT event FROM event_stated_securities_value LIMIT 0")
        .is_ok()
}

fn accounts_has_declared_by(store: &SqliteStore) -> bool {
    store
        .connection()
        .prepare("SELECT declared_by FROM accounts LIMIT 0")
        .is_ok()
}

fn has_account_retractions_table(store: &SqliteStore) -> bool {
    store
        .connection()
        .prepare("SELECT account FROM account_retractions LIMIT 0")
        .is_ok()
}

fn has_contour_report_defaults_table(store: &SqliteStore) -> bool {
    store
        .connection()
        .prepare("SELECT contour FROM contour_report_defaults LIMIT 0")
        .is_ok()
}

fn has_broker_account_bindings_table(store: &SqliteStore) -> bool {
    store
        .connection()
        .prepare("SELECT broker_account FROM broker_account_bindings LIMIT 0")
        .is_ok()
}

fn has_broker_egress_table(store: &SqliteStore) -> bool {
    store
        .connection()
        .prepare("SELECT setting FROM broker_egress LIMIT 0")
        .is_ok()
}

fn has_sync_refusals_table(store: &SqliteStore) -> bool {
    store
        .connection()
        .prepare("SELECT row_key FROM sync_refusals LIMIT 0")
        .is_ok()
}

#[test]
fn a_database_left_at_version_one_gains_the_counterparty_column() {
    let store = SqliteStore::open_in_memory().expect("open");
    assert_eq!(
        user_version(&store),
        SCHEMA_VERSION,
        "a database this build created is at this build's version"
    );

    rewind_later_migrations(store.connection());
    store
        .connection()
        .execute_batch(
            "ALTER TABLE events DROP COLUMN source_counterparty; \
             DROP TABLE event_stated_securities_value; \
             ALTER TABLE accounts DROP COLUMN declared_by; \
             DROP TABLE account_retractions; \
             DROP TABLE contour_report_defaults; \
             DROP TABLE broker_account_bindings; \
             DROP TABLE broker_egress; \
             DROP TABLE sync_refusals; \
             ALTER TABLE instruments DROP COLUMN metadata; \
             PRAGMA user_version = 1;",
        )
        .expect("winding the database back to version 1");
    assert!(
        !events_has_counterparty(&store),
        "the column must be gone for this test to be about anything"
    );
    assert!(
        !has_stated_securities_value_table(&store),
        "the table must be gone too, or migration 0003 is not actually being exercised"
    );
    assert!(
        !accounts_has_declared_by(&store),
        "and this column too, or migration 0004 is not actually being exercised"
    );
    assert!(
        !has_account_retractions_table(&store),
        "and this table too, or migration 0005 is not actually being exercised"
    );
    assert!(
        !has_contour_report_defaults_table(&store),
        "and this table too, or migration 0006 is not actually being exercised"
    );
    assert!(
        !has_broker_account_bindings_table(&store),
        "and this table too, or migration 0007 is not actually being exercised"
    );
    assert!(
        !has_broker_egress_table(&store),
        "and this table too, or migration 0008 is not actually being exercised"
    );
    assert!(
        !has_sync_refusals_table(&store),
        "and this table too, or migration 0009 is not actually being exercised"
    );

    migrate(store.connection()).expect("migrating the wound-back database");

    assert!(
        events_has_counterparty(&store),
        "an existing database must gain the column, not be assumed to have had it: a column \
         added to 0001_schema.sql would be skipped by every database already at version 1"
    );
    assert!(
        has_stated_securities_value_table(&store),
        "and it must gain the table 0003 adds, by rebuilding events under a widened CHECK \
         rather than failing to rebuild it a second time"
    );
    assert!(
        accounts_has_declared_by(&store),
        "and it must gain the column 0004 adds, for the same reason as source_counterparty"
    );
    assert!(
        has_account_retractions_table(&store),
        "and it must gain the table 0005 adds, for the same reason"
    );
    assert!(
        has_contour_report_defaults_table(&store),
        "and the table 0006 adds, for the same reason"
    );
    assert!(
        has_broker_account_bindings_table(&store),
        "and the table 0007 adds, for the same reason"
    );
    assert!(
        has_broker_egress_table(&store),
        "and the table 0008 adds, for the same reason"
    );
    assert!(
        has_sync_refusals_table(&store),
        "and the table 0009 adds, for the same reason"
    );
    assert_eq!(
        user_version(&store),
        SCHEMA_VERSION,
        "and it must be left at this build's version, so the next migration is not reapplied"
    );
}

/// The rebuild that widened `events.kind` copies a journal that has rows in
/// it, and leaves nothing pointing at a parent that is gone.
///
/// Migration 0003 rebuilds `events` — creates a replacement, copies every row
/// across, drops the original and renames — because SQLite cannot widen a
/// `CHECK`. Fifteen tables reference `events`, so it runs with
/// `PRAGMA foreign_keys` off; that is what makes the drop possible and also
/// what means nothing would notice a row left behind. Every other test of
/// this migration runs it against an empty journal, where a copy that dropped
/// every row would still pass.
///
/// So this one gives the database an event with a leg on it, winds the version
/// back, and migrates again: the copy has something to lose, and
/// `pragma_foreign_key_check` is asked whether it lost it.
#[test]
fn the_events_rebuild_carries_a_populated_journal_and_its_children() {
    let store = SqliteStore::open_in_memory().expect("open");
    let connection = store.connection();

    // Invented throughout: an owner, an account of his, one event and one leg
    // hanging off it. The values say nothing about anybody's money.
    connection
        .execute_batch(
            "INSERT INTO accounts (id, owner, title, institution, created_at)
             VALUES ('account-1', 'owner-1', 'Main', NULL, '2026-01-01T00:00:00Z');
             INSERT INTO events (
                 id, owner, account, kind, effective_date, sequence, confidence,
                 relation_kind, recorded_at, source, raw_hash, parser_version
             ) VALUES (
                 'event-1', 'owner-1', 'account-1', 'cash_in', '2026-01-02', 1, 'known',
                 'none', '2026-01-02T00:00:00Z', 'file', 'hash-1', 'v1'
             );
             INSERT INTO event_legs (event, ordinal, kind, account, amount, currency)
             VALUES ('event-1', 0, 'cash', 'account-1', 1000, 'RUB');",
        )
        .expect("seeding an invented journal");

    // Back to the version before the rebuild, so `migrate` performs it again —
    // this time over a journal that is not empty. `accounts.declared_by`,
    // `account_retractions`, `contour_report_defaults`,
    // `broker_account_bindings`, `broker_egress` and `sync_refusals` are
    // dropped too: `migrate` still catches this database up to the current
    // `SCHEMA_VERSION` afterwards, and migrations 0004 to 0009 would otherwise
    // find the column and the tables already there from the initial
    // `open_in_memory` and fail on a name that already exists.
    rewind_later_migrations(connection);
    connection
        .execute_batch(
            "DROP TABLE event_stated_securities_value; \
             ALTER TABLE accounts DROP COLUMN declared_by; \
             DROP TABLE account_retractions; \
             DROP TABLE contour_report_defaults; \
             DROP TABLE broker_account_bindings; \
             DROP TABLE broker_egress; \
             DROP TABLE sync_refusals; \
             ALTER TABLE instruments DROP COLUMN metadata; \
             PRAGMA user_version = 2;",
        )
        .expect("winding the database back to version 2");
    assert!(
        !has_sync_refusals_table(&store),
        "the sync_refusals table must be gone too, or migration 0009 is not actually being exercised"
    );

    migrate(connection).expect("migrating a populated database");

    let events: i64 = connection
        .query_row("SELECT count(*) FROM events", [], |row| row.get(0))
        .expect("counting events");
    assert_eq!(events, 1, "the rebuild must carry every row it copied");

    let legs: i64 = connection
        .query_row("SELECT count(*) FROM event_legs", [], |row| row.get(0))
        .expect("counting legs");
    assert_eq!(legs, 1, "and leave the children that reference them alone");

    let orphans: i64 = connection
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .expect("checking references");
    assert_eq!(
        orphans, 0,
        "a rebuild run with the foreign-key guard off must leave nothing pointing at a \
         parent that is not there"
    );
}

/// A database built at version 8 — before `sync_refusals` existed — gains the
/// table and its methods work on it.
///
/// The sync-refusals table was first appended to `0001_schema.sql`, which
/// every database already at version 1 skips: an existing instance would
/// never re-apply it, and the first `settle_sync_refusals_besides` would
/// fail with "no such table" even when nothing was refused
/// (iaam-vg8te.1.2). A database that build never sees again is produced the
/// way every migration test here produces one: current database, the new
/// migration's table dropped, the version wound back to where that build
/// left it.
#[test]
fn a_version_eight_database_gains_the_sync_refusals_table() {
    let store = SqliteStore::open_in_memory().expect("open");
    assert!(
        has_sync_refusals_table(&store),
        "a database this build creates has the table, or the test is not about a fresh one"
    );

    // The shape a version-8 build actually leaves behind: everything of
    // migrations 1 to 8, nothing of 0009, and the version number it wrote.
    rewind_later_migrations(store.connection());
    store
        .connection()
        .execute_batch(
            "DROP TABLE sync_refusals; \
             ALTER TABLE instruments DROP COLUMN metadata; \
             PRAGMA user_version = 8;",
        )
        .expect("winding the database back to version 8");
    assert!(
        !has_sync_refusals_table(&store),
        "the table must be gone, or the upgrade is not actually being exercised"
    );
    assert_eq!(
        user_version(&store),
        8,
        "the wound-back database must claim exactly the version of the last migration it has"
    );

    migrate(store.connection()).expect("migrating the version-8 database");

    assert!(
        has_sync_refusals_table(&store),
        "an existing database must gain the table, not be expected to have had it all along"
    );
    assert_eq!(
        user_version(&store),
        SCHEMA_VERSION,
        "it must be left at this build's version, so the next migration is not reapplied"
    );

    // The store's own methods work over the migrated table: a refusal is
    // recorded, listed as the owner's question, and settled again by a later
    // sync that covers its whole interval and does not list it.
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let record = SyncRefusalRecord {
        id: Uuid::new_v4(),
        owner,
        account,
        source: "finam".to_owned(),
        row_key: "row-1".to_owned(),
        range_from: "2026-03-01".to_owned(),
        range_to: "2026-03-31".to_owned(),
        dimensions: "positions".to_owned(),
        reason: "no instrument carries ISIN RU000AFIXTUR".to_owned(),
        payload: r#"{"symbol":"FIXT@MISX"}"#.to_owned(),
        settled: false,
    };
    store
        .upsert_sync_refusal(&record)
        .expect("the migrated table records a refusal");
    let listed = store
        .list_open_sync_refusals(owner, account, "finam", "2026-03-01", "2026-03-31")
        .expect("the migrated table lists open refusals");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].reason, "no instrument carries ISIN RU000AFIXTUR");

    store
        .settle_sync_refusals_besides(
            &SyncRefusalFilter {
                owner,
                account,
                source: "finam".to_owned(),
                from: "2026-03-01".to_owned(),
                to: "2026-03-31".to_owned(),
            },
            &[],
        )
        .expect("the migrated table settles covered refusals");
    assert!(
        store
            .list_open_sync_refusals(owner, account, "finam", "2026-03-01", "2026-03-31")
            .expect("list after settling")
            .is_empty(),
        "the refusal settled through the migrated table"
    );
}

#[test]
fn version_twenty_one_keeps_existing_conversion_and_does_not_certify_old_snapshots() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for (version, sql) in iaam_store::schema::MIGRATIONS {
        if version <= 21 {
            conn.execute_batch(sql).unwrap();
        }
    }
    conn.execute_batch(
        "INSERT INTO accounts (id, owner, title, created_at) VALUES ('a', 'o', 'Account', '2026-01-01T00:00:00Z');
         INSERT INTO instruments (id, kind, symbol, title, denomination_currency, settlement_currency, quote_currency, created_at) VALUES
             ('i', 'bond', 'BOND', 'Bond', 'RUB', 'RUB', 'RUB', '2026-01-01T00:00:00Z'),
             ('j', 'bond', 'JOND', 'Other bond', 'RUB', 'RUB', 'RUB', '2026-01-01T00:00:00Z');
         INSERT INTO custody_places (id, owner, title, origin, created_at) VALUES ('c', 'o', 'Custody', 'declared', '2026-01-01T00:00:00Z');
         INSERT INTO events (id, owner, account, kind, effective_date, sequence, confidence, relation_kind, recorded_at, source, raw_hash, parser_version)
             VALUES ('e', 'o', 'a', 'corporate_action', '2026-01-02', 1, 'known', 'none', '2026-01-02T00:00:00Z', 'file', 'hash', 'v1');
         INSERT INTO event_corporate_action (event, action_kind, predecessor, successor, custody, quantity_in, quantity_out, ratio, fractional, basis_transfer, effective_date)
             VALUES ('e', 'conversion', 'i', 'j', 'c', '10', '15', '1.5', 'not_applicable', 'carry_over', '2026-01-02');
         INSERT INTO broker_portfolio_snapshots (id, owner, account, broker, source, as_of, observed_at, recorded_at, range_from, range_to)
             VALUES ('s', 'o', 'a', 'tinkoff', 'src', 'current', 99, '2026-01-02T00:00:00Z', '2026-01-01', '2026-01-02');
         PRAGMA user_version = 21;",
    ).unwrap();
    migrate(&conn).unwrap();
    let old_row: (String, String, String, Option<i64>) = conn.query_row(
        "SELECT predecessor, successor, ratio, split_before FROM event_corporate_action WHERE event = 'e'",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    assert_eq!(old_row, ("i".into(), "j".into(), "1.5".into(), None));
    let proof: (i64, bool, Option<i64>, bool) = conn.query_row(
        "SELECT observed_at, receipt_proven, position_effective_at, operation_coverage FROM broker_portfolio_snapshots WHERE id = 's'",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).unwrap();
    assert_eq!(proof, (99, false, None, false));
}

#[test]
fn version_ten_redemption_rows_survive_optional_custody_migration() {
    let store = SqliteStore::open_in_memory().expect("open");
    let conn = store.connection();
    rewind_later_migrations(conn);
    conn.execute_batch(
        "INSERT INTO accounts (id, owner, title, created_at) VALUES ('a', 'o', 'Account', '2026-01-01T00:00:00Z');
         INSERT INTO instruments (id, kind, symbol, title, denomination_currency, settlement_currency, quote_currency, created_at) VALUES ('i', 'bond', 'BOND', 'Bond', 'RUB', 'RUB', 'RUB', '2026-01-01T00:00:00Z');
         INSERT INTO custody_places (id, owner, title, origin, created_at) VALUES ('c', 'o', 'Custody', 'declared', '2026-01-01T00:00:00Z');
         INSERT INTO events (id, owner, account, kind, effective_date, sequence, confidence, relation_kind, recorded_at, source, raw_hash, parser_version)
         VALUES ('e', 'o', 'a', 'corporate_action', '2026-01-02', 1, 'known', 'none', '2026-01-02T00:00:00Z', 'file', 'hash', 'v1');
         INSERT INTO event_corporate_action (event, action_kind, instrument, custody, quantity, principal_returned_per_unit_value, principal_returned_per_unit_currency, effective_date)
         VALUES ('e', 'redemption', 'i', 'c', '10', '1000', 'RUB', '2026-01-02');
         PRAGMA user_version = 10;"
    ).unwrap();
    migrate(conn).expect("migrate populated version ten");
    let custody: Option<String> = conn
        .query_row(
            "SELECT custody FROM event_corporate_action WHERE event = 'e'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(custody.as_deref(), Some("c"));
    conn.execute(
        "UPDATE event_corporate_action SET custody = NULL WHERE event = 'e'",
        [],
    )
    .expect("redemption accepts no custody");
    assert!(
        conn.execute(
            "UPDATE event_corporate_action SET action_kind = 'conversion' WHERE event = 'e'",
            []
        )
        .is_err()
    );
    assert!(conn.execute(
        "UPDATE event_corporate_action SET principal_returned_per_unit_value = NULL, principal_returned_per_unit_currency = NULL WHERE event = 'e'", [],
    ).is_err(), "neither principal representation is invalid");
    assert!(conn.execute(
        "UPDATE event_corporate_action SET posted_principal_minor = 100, posted_principal_currency = 'RUB' WHERE event = 'e'", [],
    ).is_err(), "both principal representations are invalid");
    conn.execute(
        "UPDATE event_corporate_action SET quantity = '3', principal_returned_per_unit_value = NULL, principal_returned_per_unit_currency = NULL, posted_principal_minor = 100, posted_principal_currency = 'RUB' WHERE event = 'e'", [],
    ).expect("posted principal is preserved without a rounded quotient");
    let posted: i64 = conn
        .query_row(
            "SELECT posted_principal_minor FROM event_corporate_action WHERE event = 'e'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(posted, 100);
    assert_eq!(user_version(&store), SCHEMA_VERSION);
}

#[test]
fn version_eleven_income_rows_and_rule_history_survive_the_widened_checks() {
    use rusqlite::{Connection, types::Value};

    fn rows(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
        let mut statement = conn
            .prepare(&format!("SELECT * FROM {table} ORDER BY 1"))
            .unwrap();
        let columns = statement.column_count();
        statement
            .query_map([], |row| {
                (0..columns).map(|column| row.get(column)).collect()
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    let conn = Connection::open_in_memory().unwrap();
    for (version, sql) in iaam_store::schema::MIGRATIONS {
        if version <= 11 {
            conn.execute_batch(sql).unwrap();
        }
    }
    conn.execute_batch(
        "PRAGMA user_version = 11;
         PRAGMA foreign_keys = ON;
         INSERT INTO accounts (id, owner, title, created_at)
         VALUES ('a', 'o', 'Account', '2026-01-01T00:00:00Z');
         INSERT INTO instruments (id, kind, symbol, title, denomination_currency, settlement_currency, quote_currency, created_at)
         VALUES ('i', 'bond', 'BOND', 'Bond', 'RUB', 'RUB', 'RUB', '2026-01-01T00:00:00Z');"
    ).unwrap();
    for (index, kind) in [
        None,
        Some("coupon"),
        Some("dividend"),
        Some("deposit_interest"),
    ]
    .into_iter()
    .enumerate()
    {
        let event = format!("e{index}");
        conn.execute(
            "INSERT INTO events (id, owner, account, kind, effective_date, sequence, confidence, relation_kind, recorded_at, source, raw_hash, parser_version)
             VALUES (?1, 'o', 'a', 'income', '2026-01-02', ?2, 'known', 'none', '2026-01-02T00:00:00Z', 'file', ?1, 'v1')",
            rusqlite::params![event, i64::try_from(index).unwrap()],
        ).unwrap();
        conn.execute(
            "INSERT INTO event_income (event, instrument, income_kind) VALUES (?1, 'i', ?2)",
            rusqlite::params![event, kind],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO classification_rules (id, owner, version, description_contains, outcome_kind, income_kind, created_at, retired_at, replaces)
             VALUES (?1, 'o', ?2, 'Income', 'income', ?3, '2026-01-01T00:00:00Z', ?4, ?5)",
            rusqlite::params![format!("r{index}"), i64::try_from(index + 1).unwrap(), kind,
                (index < 3).then_some("2026-01-02T00:00:00Z"),
                index.checked_sub(1).map(|previous| format!("r{previous}"))],
        ).unwrap();
    }
    let income_before = rows(&conn, "event_income");
    let rules_before = rows(&conn, "classification_rules");
    assert!(
        conn.execute(
            "UPDATE event_income SET income_kind = 'securities_lending_income'",
            []
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE classification_rules SET income_kind = 'securities_lending_income'",
            []
        )
        .is_err()
    );

    migrate(&conn).expect("migrate populated version eleven");

    assert_eq!(rows(&conn, "event_income"), income_before);
    assert_eq!(rows(&conn, "classification_rules"), rules_before);
    conn.execute(
        "UPDATE event_income SET income_kind = 'securities_lending_income' WHERE event = 'e0'",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE classification_rules SET income_kind = 'securities_lending_income' WHERE id = 'r3'",
        [],
    )
    .unwrap();
    for table in ["event_income", "classification_rules"] {
        assert!(
            conn.execute(
                &format!("UPDATE {table} SET income_kind = 'unknown_kind'"),
                []
            )
            .is_err()
        );
    }
    assert!(
        conn.execute(
            "UPDATE classification_rules SET outcome_kind = 'external_flow' WHERE id = 'r3'",
            []
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE classification_rules SET description_contains = NULL WHERE id = 'r3'",
            []
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE classification_rules SET version = 1 WHERE id = 'r3'",
            []
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE event_income SET instrument = 'missing' WHERE event = 'e0'",
            []
        )
        .is_err()
    );
    let indexes: i64 = conn.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name IN ('classification_rules_by_version', 'classification_rules_by_owner')", [], |row| row.get(0)).unwrap();
    assert_eq!(indexes, 2);
    let violations: i64 = conn
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(violations, 0);
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
}

/// The deployment's schema 21 carrying what PR #28 wrote into it: a broker
/// portfolio answer, its positions and the blocked-arrival history beside them,
/// and an import that had already recorded rows and asked one question. The
/// upgrade to 23 must keep every one of those rows: the receipt columns it adds
/// are nullable and nothing is back-filled, so a filled database gains silence
/// where it gained a place to keep answers (`iaam-mkbfh.9`, ALX-2712 finding 6).
#[test]
fn a_filled_schema_twenty_one_keeps_its_rows_across_the_upgrade() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for (version, sql) in iaam_store::schema::MIGRATIONS {
        if version <= 21 {
            conn.execute_batch(sql).unwrap();
        }
    }
    // The same invented account, instrument and operation key throughout: this
    // file never held a real broker answer.
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         INSERT INTO broker_portfolio_snapshots
             (id, owner, account, broker, source, as_of, observed_on, observed_at,
              recorded_at, range_from, range_to)
         VALUES ('snap', 'o', 'a', 'tinkoff', 'src', 'current', '2026-03-03', 1,
                 '2026-03-03T00:00:00Z', '2026-03-01', '2026-03-03');
         INSERT INTO broker_portfolio_positions
             (snapshot, instrument, instrument_type, quantity, quantity_lots,
              blocked, blocked_lots, current_price, current_price_currency)
         VALUES ('snap', 'i', 'bond', '10', '1', 1, '4', '125.5', 'RUB');
         INSERT INTO broker_blocked_arrivals
             (owner, account, broker, instrument, operation_key,
              withdrawal_operation_id, redemption_operation_id, outcome, code,
              detail, recorded_at)
         VALUES ('o', 'a', 'tinkoff', 'i', 'withdrawal/w', 'w', 'r',
                 'set_aside', 'instrument_not_blocked', 'invented detail',
                 '2026-03-03T00:00:00Z');
         INSERT INTO import_sessions (id, owner, state, opened_at)
         VALUES ('s', 'o', 'committed', '2026-03-02T00:00:00Z');
         INSERT INTO import_observations (session, row, concluded, payload)
         VALUES ('s', 1, 1, '{}');
         INSERT INTO import_questions
             (id, session, row, question, alternatives, prompt, asked_at)
         VALUES ('q', 's', 2, 'invented-question', '[]', 'Invented prompt',
                 '2026-03-02T00:00:00Z');
         PRAGMA user_version = 21;",
    )
    .expect("the filled schema-21 database holds what PR #28 wrote");

    migrate(&conn).expect("the upgrade reaches the current schema");
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);

    let snapshot: (String, String, String) = conn
        .query_row(
            "SELECT as_of, range_from, range_to FROM broker_portfolio_snapshots WHERE id = 'snap'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the broker's answer survives the upgrade");
    assert_eq!(
        snapshot,
        (
            "current".to_owned(),
            "2026-03-01".to_owned(),
            "2026-03-03".to_owned()
        )
    );
    let position: (String, Option<i64>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT quantity, blocked, blocked_lots, current_price
             FROM broker_portfolio_positions WHERE snapshot = 'snap' AND instrument = 'i'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("the position beside it survives");
    assert_eq!(
        position,
        (
            "10".to_owned(),
            Some(1),
            Some("4".to_owned()),
            Some("125.5".to_owned())
        )
    );
    let arrival: (String, String, String, Option<String>) = conn
        .query_row(
            "SELECT operation_key, withdrawal_operation_id, outcome, code
             FROM broker_blocked_arrivals
             WHERE owner = 'o' AND account = 'a' AND broker = 'tinkoff' AND instrument = 'i'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("the arrival history survives");
    assert_eq!(
        arrival,
        (
            "withdrawal/w".to_owned(),
            "w".to_owned(),
            "set_aside".to_owned(),
            Some("instrument_not_blocked".to_owned())
        )
    );
    let import: (String, String, String) = conn
        .query_row(
            "SELECT s.state, o.payload, q.prompt
             FROM import_sessions s
             JOIN import_observations o ON o.session = s.id
             JOIN import_questions q ON q.session = s.id
             WHERE s.id = 's' AND o.row = 1 AND q.id = 'q'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the imported observation and its question survive");
    assert_eq!(
        import,
        (
            "committed".to_owned(),
            "{}".to_owned(),
            "Invented prompt".to_owned()
        )
    );

    let receipts: (Option<String>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT s.commit_receipt, o.intake_receipt, q.answer_receipt
             FROM import_sessions s
             JOIN import_observations o ON o.session = s.id
             JOIN import_questions q ON q.session = s.id
             WHERE s.id = 's' AND o.row = 1 AND q.id = 'q'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the old import rows have no receipts");
    assert_eq!(receipts, (None, None, None));
}
