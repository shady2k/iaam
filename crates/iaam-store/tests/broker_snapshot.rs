//! The broker's portfolio answer is kept beside the journal, one per account
//! and broker, and an older answer never displaces a newer one
//! (`iaam-xzz5.8`, `iaam-xzz5.11`).

use iaam_core::ids::{AccountId, InstrumentId, OwnerId};
use iaam_core::money::CurrencyCode;
use iaam_store::SqliteStore;
use iaam_store::broker_snapshot::{
    BlockedArrivalOutcome, BrokerBlockedArrivalRecord, BrokerPortfolioPositionRecord,
    BrokerPortfolioSnapshotRecord, SnapshotAsOf,
};
use time::macros::date;
use uuid::Uuid;

fn snapshot(
    owner: OwnerId,
    account: AccountId,
    observed_at_ns: i64,
    as_of: SnapshotAsOf,
) -> BrokerPortfolioSnapshotRecord {
    BrokerPortfolioSnapshotRecord {
        id: Uuid::new_v4(),
        owner,
        account,
        broker: "tinkoff".to_owned(),
        source: "source-1".to_owned(),
        as_of,
        observed_on: Some(date!(2026 - 12 - 03)),
        observed_at_ns,
        receipt_proven: true,
        position_effective_at: None,
        position_window_start: Some(observed_at_ns - 200),
        position_window_end: Some(observed_at_ns - 100),
        operation_coverage: true,
        range_from: date!(2026 - 11 - 01),
        range_to: date!(2026 - 12 - 03),
    }
}

fn position(instrument: InstrumentId, quantity: &str) -> BrokerPortfolioPositionRecord {
    BrokerPortfolioPositionRecord {
        instrument,
        instrument_type: Some("share".to_owned()),
        quantity: quantity.to_owned(),
        quantity_lots: Some("2".to_owned()),
        blocked: Some(true),
        blocked_lots: Some("1".to_owned()),
        current_price: Some("125.5".to_owned()),
        current_price_currency: Some(CurrencyCode::Rub),
        accrued_coupon: Some("0.42".to_owned()),
        accrued_coupon_currency: Some(CurrencyCode::Rub),
    }
}

fn arrival(instrument: InstrumentId, withdrawal: &str) -> BrokerBlockedArrivalRecord {
    BrokerBlockedArrivalRecord {
        instrument,
        withdrawal_operation_id: Some(withdrawal.to_owned()),
        redemption_operation_id: Some(format!("redemption-for-{withdrawal}")),
        outcome: BlockedArrivalOutcome::Recorded,
        code: None,
        detail: None,
    }
}

#[test]
fn the_answer_round_trips_with_its_positions_and_arrivals() {
    let mut store = SqliteStore::open_in_memory().expect("memory store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let header = snapshot(
        owner,
        account,
        1_787_000_000_000_000_000,
        SnapshotAsOf::Current,
    );
    store
        .record_broker_portfolio_snapshot(
            &header,
            &[position(instrument, "10")],
            &[arrival(instrument, "withdrawal-1")],
        )
        .expect("stored");

    let stored = store
        .latest_broker_portfolio_snapshot(owner, account, "tinkoff")
        .expect("read")
        .expect("a snapshot");
    assert_eq!(stored.snapshot, header);
    assert_eq!(stored.snapshot.as_of, SnapshotAsOf::Current);
    assert_eq!(stored.snapshot.observed_on, Some(date!(2026 - 12 - 03)));
    assert_eq!(stored.positions.len(), 1);
    let line = &stored.positions[0];
    assert_eq!(line.instrument, instrument);
    assert_eq!(line.quantity, "10");
    assert_eq!(line.blocked, Some(true));
    assert_eq!(line.blocked_lots.as_deref(), Some("1"));
    assert_eq!(line.current_price.as_deref(), Some("125.5"));
    assert_eq!(line.current_price_currency, Some(CurrencyCode::Rub));
    assert_eq!(line.accrued_coupon.as_deref(), Some("0.42"));

    let arrivals = store
        .broker_blocked_arrivals(owner, account, "tinkoff", instrument)
        .expect("read");
    assert_eq!(arrivals.len(), 1);
    assert_eq!(
        arrivals[0].withdrawal_operation_id.as_deref(),
        Some("withdrawal-1")
    );
    assert_eq!(arrivals[0].outcome, BlockedArrivalOutcome::Recorded);
}

#[test]
fn an_older_answer_does_not_displace_the_newer_one() {
    let mut store = SqliteStore::open_in_memory().expect("memory store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let newer = snapshot(owner, account, 2_000, SnapshotAsOf::Current);
    store
        .record_broker_portfolio_snapshot(
            &newer,
            &[position(instrument, "10")],
            &[arrival(instrument, "withdrawal-new")],
        )
        .expect("stored");
    // The transport served a cached answer from before the one already kept:
    // storing it would make the account look older than it is (`iaam-vg8te.1.1`).
    let older = snapshot(owner, account, 1_000, SnapshotAsOf::Current);
    store
        .record_broker_portfolio_snapshot(
            &older,
            &[position(instrument, "7")],
            &[arrival(instrument, "withdrawal-old")],
        )
        .expect("only the operation diagnostics are stored");

    let stored = store
        .latest_broker_portfolio_snapshot(owner, account, "tinkoff")
        .expect("read")
        .expect("a snapshot");
    assert_eq!(stored.snapshot.id, newer.id);
    assert_eq!(stored.positions[0].quantity, "10");
    let arrivals = store
        .broker_blocked_arrivals(owner, account, "tinkoff", instrument)
        .expect("read");
    assert_eq!(
        arrivals,
        vec![
            arrival(instrument, "withdrawal-new"),
            arrival(instrument, "withdrawal-old")
        ]
    );
}

#[test]
fn a_newer_answer_replaces_the_previous_one_whole() {
    let mut store = SqliteStore::open_in_memory().expect("memory store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let first_instrument = InstrumentId::new_random();
    let second_instrument = InstrumentId::new_random();
    let first = snapshot(owner, account, 1_000, SnapshotAsOf::Current);
    store
        .record_broker_portfolio_snapshot(
            &first,
            &[position(first_instrument, "10")],
            &[arrival(first_instrument, "withdrawal-1")],
        )
        .expect("stored");
    let second = snapshot(owner, account, 2_000, SnapshotAsOf::Requested);
    store
        .record_broker_portfolio_snapshot(&second, &[position(second_instrument, "3")], &[])
        .expect("stored");

    let stored = store
        .latest_broker_portfolio_snapshot(owner, account, "tinkoff")
        .expect("read")
        .expect("a snapshot");
    assert_eq!(stored.snapshot.id, second.id);
    assert_eq!(stored.snapshot.as_of, SnapshotAsOf::Requested);
    assert_eq!(stored.positions.len(), 1);
    assert_eq!(stored.positions[0].instrument, second_instrument);
    assert_eq!(
        store
            .broker_blocked_arrivals(owner, account, "tinkoff", first_instrument)
            .expect("read"),
        vec![arrival(first_instrument, "withdrawal-1")]
    );
}

#[test]
fn an_answer_is_invisible_to_another_owner() {
    let mut store = SqliteStore::open_in_memory().expect("memory store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let header = snapshot(owner, account, 1_000, SnapshotAsOf::Current);
    store
        .record_broker_portfolio_snapshot(&header, &[], &[])
        .expect("stored");
    assert!(
        store
            .latest_broker_portfolio_snapshot(OwnerId::new_random(), account, "tinkoff")
            .expect("read")
            .is_none()
    );
}

#[test]
fn a_snapshot_is_read_only_until_the_next_sync() {
    // Nothing writes on the read path: two reads in a row see the same answer.
    let mut store = SqliteStore::open_in_memory().expect("memory store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let header = snapshot(owner, account, 1_000, SnapshotAsOf::Current);
    store
        .record_broker_portfolio_snapshot(&header, &[], &[])
        .expect("stored");
    let first = store
        .latest_broker_portfolio_snapshot(owner, account, "tinkoff")
        .expect("read");
    let second = store
        .latest_broker_portfolio_snapshot(owner, account, "tinkoff")
        .expect("read");
    assert_eq!(first, second);
}

#[test]
fn a_concurrent_older_writer_checks_freshness_after_the_newer_writer_commits() {
    use std::sync::{Mutex, OnceLock, mpsc};
    use std::time::Duration;

    // SQLite calls this when the second connection tries to take the write
    // lock. Release the first writer precisely then, regardless of scheduling.
    static WAITING: OnceLock<mpsc::Sender<()>> = OnceLock::new();
    static COMMITTED: OnceLock<Mutex<mpsc::Receiver<()>>> = OnceLock::new();
    let (waiting, wait_for_old_writer) = mpsc::channel();
    let (release_old_writer, committed) = mpsc::channel();
    WAITING.set(waiting).unwrap();
    COMMITTED.set(Mutex::new(committed)).unwrap();

    struct TempDirectory(std::path::PathBuf);
    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = TempDirectory(std::env::temp_dir().join(format!("iaam-snapshot-{}", Uuid::new_v4())));
    std::fs::create_dir(&dir.0).unwrap();
    let path = dir.0.join("snapshot.db");
    let mut newer = SqliteStore::open(&path).unwrap();
    let mut older = SqliteStore::open(&path).unwrap();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let initial = snapshot(owner, account, 1_000, SnapshotAsOf::Current);
    newer
        .record_broker_portfolio_snapshot(&initial, &[], &[])
        .unwrap();
    older
        .connection_mut()
        .busy_handler(Some(|_| {
            WAITING.get().unwrap().send(()).is_ok()
                && COMMITTED
                    .get()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .is_ok()
        }))
        .unwrap();

    newer
        .connection()
        .execute_batch(
            "BEGIN IMMEDIATE;
         UPDATE broker_portfolio_snapshots SET observed_at = 3000;",
        )
        .unwrap();
    let old_reply = snapshot(owner, account, 2_000, SnapshotAsOf::Current);
    let old_write =
        std::thread::spawn(move || older.record_broker_portfolio_snapshot(&old_reply, &[], &[]));
    wait_for_old_writer
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    newer.connection().execute_batch("COMMIT").unwrap();
    release_old_writer.send(()).unwrap();
    old_write.join().unwrap().unwrap();

    let stored = newer
        .latest_broker_portfolio_snapshot(owner, account, "tinkoff")
        .unwrap()
        .unwrap();
    assert_eq!(stored.snapshot.observed_at_ns, 3_000);
    assert_eq!(stored.snapshot.id, initial.id);
}

#[test]
fn a_snapshot_write_outside_the_callers_transaction_is_refused_by_name() {
    // The sync keeps its answer, the arrival history and the facts they
    // describe in one transaction (ADR 0042 point 1). Reached without one, this
    // write would commit the portfolio row on its own and a later refusal of an
    // arrival — the one naming neither identifier — would leave a position whose
    // arrival was never recorded. So it refuses instead, and writes nothing.
    let mut store = SqliteStore::open_in_memory().expect("memory store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let header = snapshot(owner, account, 1_000, SnapshotAsOf::Current);
    let refusal = store
        .record_broker_portfolio_snapshot_within(
            &header,
            &[position(instrument, "1")],
            &[arrival(instrument, "withdrawal-1")],
        )
        .expect_err("no transaction is open");
    assert!(
        matches!(&refusal, iaam_store::StoreError::NoTransaction { method }
            if *method == "record_broker_portfolio_snapshot_within"),
        "{refusal}"
    );
    assert!(
        store
            .latest_broker_portfolio_snapshot(owner, account, "tinkoff")
            .expect("read")
            .is_none(),
        "the refused call wrote no answer"
    );
    assert!(
        store
            .broker_blocked_arrivals(owner, account, "tinkoff", instrument)
            .expect("read")
            .is_empty(),
        "and no arrival"
    );

    // Inside the caller's transaction the same write lands, so the refusal is
    // about the missing transaction and not about the values.
    store
        .with_immediate_transaction(std::convert::identity, |store| {
            store.record_broker_portfolio_snapshot_within(
                &header,
                &[position(instrument, "1")],
                &[arrival(instrument, "withdrawal-1")],
            )
        })
        .expect("inside the caller's transaction it is the same write");
    assert!(
        store
            .latest_broker_portfolio_snapshot(owner, account, "tinkoff")
            .expect("read")
            .is_some()
    );
}
