//! Synthetic regression tests for the one-shot redemption `cash_posted` repair.
//!
//! All data here is invented. Covers:
//! - skipping already-replaced (outside a short window), reversed (`Reversal`),
//!   already-dated, unmatched, missing-source-id, and ambiguous redemptions;
//! - dry-run default (no writes) vs `--apply`, and idempotent rerun (0 writes);
//! - safe same-day pair (timed neighbour before untimed redemption) and skip on
//!   order change under both `compare_for_replay` and `compare_for_quantity`;
//! - full batch rollback when post-write order verification fails inside the
//!   transaction;
//! - subsequent broker resync after repair deduplicating cleanly against the
//!   original replaced row without duplicating or conflicting;
//! - `IncomeLedger` / projection / balance / cost-basis equivalence with
//!   `payment_date_unknown` cleared after repair.

use std::collections::BTreeMap;
use std::path::PathBuf;

use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::ports::{Recorded, Store};
use iaam_app::scenarios::redemption_repair::{
    ConfirmedKind, ConfirmedRedemption, REPAIR_IDEMPOTENCY_PREFIX, run_redemption_repair,
    run_redemption_repair_in_tx_with_hook,
};
use iaam_app::storage::SqliteStore;
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::custody::CustodyOrigin;
use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates, SettledDate, TradeDate};
use iaam_core::event::allocation::BasisAllocation;
use iaam_core::event::corporate_action::CorporateAction;
use iaam_core::event::kind::{EventKind, IncomeKind, TradeSide};
use iaam_core::event::leg::Leg;
use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
use iaam_core::event::{Confidence, Event, Relation};
use iaam_core::ids::{AccountId, CustodyId, EventId, InstrumentId, OwnerId, SourceId};
use iaam_core::instrument::{CurrencyRoles, InstrumentKind};
use iaam_core::money::{CurrencyCode, Money, PerUnitAmount, PostedMinor, Quantity};
use iaam_core::numeric::decimal::Dec;
use iaam_core::projection::income::IncomeGap;
use iaam_core::projection::{ProjectionContext, project};
use iaam_core::reconciliation::evidence::IdentityScope;
use iaam_core::rules::{LotRuleVersion, RuleRegistry};
use iaam_store::reference::{AccountRecord, CustodyRecord, InstrumentRecord};
use rust_decimal::Decimal;
use time::Date;
use time::macros::{date, time};
use uuid::Uuid;

struct TempDb {
    dir: PathBuf,
    path: PathBuf,
}

impl TempDb {
    fn new(label: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("iaam-redemption-repair-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("iaam.sqlite");
        Self { dir, path }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn hash(ch: char) -> RawHash {
    RawHash::parse(&ch.to_string().repeat(64)).expect("valid hash")
}

fn seed_fixture(
    store: &SqliteStore,
    owner: OwnerId,
    account: AccountId,
    instrument: InstrumentId,
    custody: CustodyId,
) {
    store
        .upsert_account(&AccountRecord {
            id: account,
            owner,
            title: "Main".to_owned(),
            institution: Some("Invented Broker".to_owned()),
        })
        .expect("seed account");
    store
        .upsert_instrument(&InstrumentRecord {
            id: instrument,
            kind: Some(InstrumentKind::Bond),
            symbol: "SU00000TEST1".to_owned(),
            title: "Invented Bond".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
            blocked_tca_flag: false,
        })
        .expect("seed instrument");
    store
        .upsert_custody_place(&CustodyRecord {
            id: custody,
            owner,
            title: "Main Custody".to_owned(),
            institution: Some("Invented Broker".to_owned()),
            origin: CustodyOrigin::Declared,
        })
        .expect("seed custody");
}

#[derive(Clone, Copy)]
struct Fixture {
    owner: OwnerId,
    account: AccountId,
    source: SourceId,
    instrument: InstrumentId,
    custody: CustodyId,
}

fn make_redemption(
    f: Fixture,
    day: Date,
    sequence: u32,
    source_op_id: Option<&str>,
    cash_posted: Option<Date>,
    source_time: Option<time::Time>,
) -> Event {
    let Fixture {
        owner,
        account,
        source,
        instrument,
        custody,
    } = f;
    let compensation = Money::new(PostedMinor::new(100_000), CurrencyCode::Rub);
    let mut provenance =
        Provenance::new(source, hash('a'), ParserVersion("tinkoff-api/7".to_owned()));
    if let Some(op_id) = source_op_id {
        provenance = provenance.with_source_operation_id(op_id);
    }
    let order = source_time.map_or_else(
        || EffectiveOrder::new(day, sequence),
        |t| EffectiveOrder::with_source_time(day, t, sequence),
    );
    Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::CorporateAction {
            action: CorporateAction::PartialRedemption {
                instrument,
                custody: Some(custody),
                quantity: Quantity(Dec::new(Decimal::from(10))),
                principal_returned_per_unit: PerUnitAmount::new(
                    Dec::new(Decimal::from(100)),
                    CurrencyCode::Rub,
                ),
                compensation,
                effective_date: day,
                record_date: None,
                grounds: None,
                basis_allocation: BasisAllocation::default(),
            },
        },
        dates: EventDates {
            settled: Some(SettledDate(day)),
            cash_posted: cash_posted.map(CashPostedDate),
            ..EventDates::empty()
        },
        order,
        legs: vec![Leg::principal(account, instrument, compensation)],
        provenance,
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: source_op_id.map(|id| format!("tinkoff/{id}")),
    }
}

fn make_coupon(
    f: Fixture,
    day: Date,
    sequence: u32,
    source_time: Option<time::Time>,
    op_id: &str,
) -> Event {
    let Fixture {
        owner,
        account,
        source,
        instrument,
        ..
    } = f;
    let amount = Money::new(PostedMinor::new(5_000), CurrencyCode::Rub);
    let order = source_time.map_or_else(
        || EffectiveOrder::new(day, sequence),
        |t| EffectiveOrder::with_source_time(day, t, sequence),
    );
    Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::Income {
            instrument: Some(instrument),
            gross: amount,
            kind: Some(IncomeKind::Coupon),
        },
        dates: EventDates {
            cash_posted: Some(CashPostedDate(day)),
            ..EventDates::empty()
        },
        order,
        legs: vec![Leg::cash(account, amount)],
        provenance: Provenance::new(source, hash('b'), ParserVersion("tinkoff-api/7".to_owned()))
            .with_source_operation_id(op_id),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some(format!("tinkoff/{op_id}")),
    }
}

fn make_buy(f: Fixture, day: Date, sequence: u32, op_id: &str) -> Event {
    let Fixture {
        owner,
        account,
        source,
        instrument,
        custody,
    } = f;
    let cost = Money::new(PostedMinor::new(-100_000), CurrencyCode::Rub);
    let quantity = Quantity(Dec::new(Decimal::from(10)));
    Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::Trade {
            side: TradeSide::Buy,
            instrument,
            quantity,
            gross: Money::new(PostedMinor::new(100_000), CurrencyCode::Rub),
            fee: None,
            basis_fee: None,
            basis_fee_exact: None,
            accrued_interest: None,
        },
        dates: EventDates {
            trade: Some(TradeDate(day)),
            cash_posted: Some(CashPostedDate(day)),
            ..EventDates::empty()
        },
        order: EffectiveOrder::new(day, sequence),
        legs: vec![
            Leg::security(account, custody, instrument, quantity),
            Leg::cash(account, cost),
        ],
        provenance: Provenance::new(source, hash('c'), ParserVersion("tinkoff-api/8".to_owned()))
            .with_source_operation_id(op_id),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some(format!("tinkoff/{op_id}")),
    }
}

#[tokio::test]
async fn skips_replaced_reversed_dated_unmatched_ambiguous_and_is_idempotent() {
    let db = TempDb::new("skips-and-idempotent");
    let mut store = SqliteStore::open(&db.path).expect("open store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    seed_fixture(&store, owner, account, instrument, custody);

    // 1. Valid candidate
    let valid = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 05 - 01),
        1,
        Some("op-valid"),
        None,
        None,
    );
    // 2. Already replaced (by a later event far outside a narrow window)
    let replaced_orig = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 01 - 10),
        1,
        Some("op-replaced"),
        None,
        None,
    );
    let mut replacing = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 06 - 20),
        1,
        None,
        Some(date!(2026 - 06 - 21)),
        None,
    );
    replacing.relation = Relation::Replacement {
        target: replaced_orig.id,
    };
    replacing.idempotency_key = Some("prior-replacement".to_owned());
    // 3. Reversed
    let reversed_orig = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 02 - 10),
        1,
        Some("op-reversed"),
        None,
        None,
    );
    let reversal = Event {
        id: EventId::new_random(),
        relation: Relation::Reversal {
            target: reversed_orig.id,
        },
        idempotency_key: Some("reversal-1".to_owned()),
        order: EffectiveOrder::new(date!(2026 - 02 - 11), 1),
        provenance: Provenance::new(source, hash('d'), ParserVersion("tinkoff-api/7".to_owned())),
        ..reversed_orig.clone()
    };
    // 4. Already dated
    let already_dated = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 03 - 01),
        1,
        Some("op-dated"),
        Some(date!(2026 - 03 - 02)),
        None,
    );
    // 5. Missing source_operation_id
    let missing_op = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 03 - 10),
        1,
        None,
        None,
        None,
    );
    // 6. Unmatched
    let unmatched = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 03 - 20),
        1,
        Some("op-unmatched"),
        None,
        None,
    );
    // 7. Ambiguous
    let ambiguous = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 04 - 01),
        1,
        Some("op-ambiguous"),
        None,
        None,
    );

    let initial = vec![
        valid.clone(),
        replaced_orig,
        replacing,
        reversed_orig,
        reversal,
        already_dated,
        missing_op,
        unmatched,
        ambiguous,
    ];
    for event in &initial {
        store
            .append_event(event, IdentityScope::Account)
            .expect("seed event");
    }

    let compensation = Money::new(PostedMinor::new(100_000), CurrencyCode::Rub);
    let confirmed = vec![
        ConfirmedRedemption {
            account,
            source_operation_id: "op-valid".to_owned(),
            cash_posted: date!(2026 - 05 - 02),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-replaced".to_owned(),
            cash_posted: date!(2026 - 01 - 11),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-reversed".to_owned(),
            cash_posted: date!(2026 - 02 - 11),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-ambiguous".to_owned(),
            cash_posted: date!(2026 - 04 - 02),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-ambiguous".to_owned(),
            cash_posted: date!(2026 - 04 - 03),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
    ];

    let adapter = SqliteAdapter::new(store);

    // Dry-run writes nothing
    let dry = run_redemption_repair(&adapter, owner, confirmed.clone(), false)
        .await
        .expect("dry run");
    assert_eq!(dry.mode, "dry_run");
    assert_eq!(dry.planned, 1);
    assert_eq!(dry.written, 0);
    assert_eq!(dry.skipped.replaced, 1);
    // Both the reversed target and its Reversal row are non-standing redemptions.
    assert_eq!(dry.skipped.reversed, 2);
    assert_eq!(dry.skipped.already_dated, 2);
    assert_eq!(dry.skipped.missing_source_operation_id, 1);
    assert_eq!(dry.skipped.unmatched, 1);
    assert_eq!(dry.skipped.ambiguous, 1);
    assert_eq!(dry.skipped.order_conflict, 0);

    // Apply writes exactly 1 Replacement
    let applied = run_redemption_repair(&adapter, owner, confirmed.clone(), true)
        .await
        .expect("apply");
    assert_eq!(applied.mode, "applied");
    assert_eq!(applied.planned, 1);
    assert_eq!(applied.written, 1);

    // Verify replacement fields & subsequent broker resync deduplication
    let verify_store = SqliteStore::open_read_only(&db.path).expect("reopen ro");
    let events = verify_store.load_events(owner).expect("load events");
    assert_eq!(events.len(), initial.len() + 1);
    let rep = events
        .iter()
        .find(|event| event.relation == Relation::Replacement { target: valid.id })
        .expect("replacement row");
    assert_eq!(rep.relation, Relation::Replacement { target: valid.id });
    assert_eq!(
        rep.dates.cash_posted,
        Some(CashPostedDate(date!(2026 - 05 - 02)))
    );
    assert_eq!(rep.provenance.source_operation_id(), None);
    assert_eq!(
        rep.idempotency_key.as_deref(),
        Some(format!("{REPAIR_IDEMPOTENCY_PREFIX}{}", valid.id.inner()).as_str())
    );
    drop(verify_store);

    // Rerun is strictly idempotent (writes nothing)
    let rerun = run_redemption_repair(&adapter, owner, confirmed, true)
        .await
        .expect("rerun");
    assert_eq!(rerun.planned, 0);
    assert_eq!(rerun.written, 0);
    assert_eq!(rerun.skipped.replaced, 2);

    // Subsequent broker sync of the same operation deduplicates against the original row
    let resync_store = SqliteStore::open(&db.path).expect("reopen rw");
    let mut resync = valid.clone();
    resync.id = EventId::new_random();
    resync.dates.cash_posted = Some(CashPostedDate(date!(2026 - 05 - 02)));
    let resync_adapter = SqliteAdapter::new(resync_store);
    let outcome = resync_adapter
        .transact(Box::new(move |tx| {
            let recorded = tx.append_events_in_order(vec![resync], IdentityScope::Account)?;
            Ok(Box::new(recorded))
        }))
        .await
        .expect("resync tx")
        .downcast::<Vec<Recorded>>()
        .expect("downcast");
    assert_eq!(
        outcome[0],
        Recorded::Duplicate { existing: valid.id },
        "original replaced row must still deduplicate repeated broker syncs"
    );
}

#[tokio::test]
async fn same_day_order_safe_vs_conflict_and_rollback() {
    let db = TempDb::new("same-day-order");
    let mut store = SqliteStore::open(&db.path).expect("open store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    seed_fixture(&store, owner, account, instrument, custody);

    // Day 1 (safe): timed coupon comes before untimed redemption in both comparators.
    let safe_day = date!(2026 - 06 - 01);
    let timed_coupon = make_coupon(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        safe_day,
        1,
        Some(time!(10:00:00)),
        "op-safe-coupon",
    );
    let safe_redemption = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        safe_day,
        2,
        Some("op-safe-redemption"),
        None,
        None,
    );

    // Day 2 (conflict): untimed redemption at seq 1 before untimed coupon at seq 2.
    // Moving redemption to seq 3 flips order in both compare_for_replay and compare_for_quantity.
    let conflict_day = date!(2026 - 06 - 02);
    let conflict_redemption = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        conflict_day,
        1,
        Some("op-conflict-redemption"),
        None,
        None,
    );
    let untimed_coupon = make_coupon(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        conflict_day,
        2,
        None,
        "op-untimed-coupon",
    );

    for event in [
        &timed_coupon,
        &safe_redemption,
        &conflict_redemption,
        &untimed_coupon,
    ] {
        store
            .append_event(event, IdentityScope::Account)
            .expect("seed event");
    }

    let compensation = Money::new(PostedMinor::new(100_000), CurrencyCode::Rub);
    let confirmed = vec![
        ConfirmedRedemption {
            account,
            source_operation_id: "op-safe-redemption".to_owned(),
            cash_posted: date!(2026 - 06 - 01),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-conflict-redemption".to_owned(),
            cash_posted: date!(2026 - 06 - 02),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
    ];

    let adapter = SqliteAdapter::new(store);
    let report = run_redemption_repair(&adapter, owner, confirmed, true)
        .await
        .expect("repair");
    assert_eq!(report.written, 1);
    assert_eq!(report.skipped.order_conflict, 1);

    // Verify rollback when post-write verification detects an order mismatch inside the tx.
    let db2 = TempDb::new("rollback");
    let mut store2 = SqliteStore::open(&db2.path).expect("open store2");
    seed_fixture(&store2, owner, account, instrument, custody);
    store2
        .append_event(&safe_redemption, IdentityScope::Account)
        .expect("seed");
    let adapter2 = SqliteAdapter::new(store2);
    let confirmed2 = vec![ConfirmedRedemption {
        account,
        source_operation_id: "op-safe-redemption".to_owned(),
        cash_posted: date!(2026 - 06 - 01),
        kind: Some(ConfirmedKind::PartialRedemption),
        instrument: Some(instrument),
        amount: Some(compensation),
    }];
    let injected_day = safe_day;
    let err = adapter2
        .transact(Box::new(move |tx| {
            run_redemption_repair_in_tx_with_hook(
                tx,
                owner,
                &confirmed2,
                true,
                |tx, _accepted| {
                    let extra = make_coupon(
                        Fixture {
                            owner,
                            account,
                            source,
                            instrument,
                            custody,
                        },
                        injected_day,
                        99,
                        None,
                        "op-injected",
                    );
                    tx.append_events_in_order(vec![extra], IdentityScope::Account)?;
                    Ok(())
                },
            )?;
            Ok(Box::new(()))
        }))
        .await;
    assert!(
        matches!(err, Err(AppError::Invalid { .. })),
        "expected rollback error, got {err:?}"
    );
    let check_store = SqliteStore::open_read_only(&db2.path).expect("ro check");
    let after = check_store.load_events(owner).expect("load");
    assert_eq!(after.len(), 1, "entire batch must roll back on mismatch");
}

#[tokio::test]
async fn repair_clears_payment_date_unknown_and_preserves_projection_invariants() {
    let db = TempDb::new("returns-invariants");
    let mut store = SqliteStore::open(&db.path).expect("open store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    seed_fixture(&store, owner, account, instrument, custody);

    let buy = make_buy(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 05 - 01),
        1,
        "op-buy",
    );
    let redemption = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 05 - 20),
        1,
        Some("op-redemption"),
        None,
        None,
    );
    store
        .append_event(&buy, IdentityScope::Account)
        .expect("seed buy");
    store
        .append_event(&redemption, IdentityScope::Account)
        .expect("seed redemption");

    let contour = ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [account]);
    let rules = RuleRegistry::with_defaults();
    let kinds = BTreeMap::new();
    let ctx = ProjectionContext {
        contour: &contour,
        rules: &rules,
        lot_rule: LotRuleVersion(1),
        instrument_kinds: &kinds,
    };

    let before_events = store.load_events(owner).expect("load before");
    let before_proj = project(&before_events, &ctx).expect("proj before");
    assert!(
        before_proj
            .state()
            .income()
            .gapped()
            .any(|(_, gap)| gap == IncomeGap::PaymentDateUnknown),
        "undated redemption must produce PaymentDateUnknown before repair"
    );

    let compensation = Money::new(PostedMinor::new(100_000), CurrencyCode::Rub);
    let adapter = SqliteAdapter::new(store);
    let report = run_redemption_repair(
        &adapter,
        owner,
        vec![ConfirmedRedemption {
            account,
            source_operation_id: "op-redemption".to_owned(),
            cash_posted: date!(2026 - 05 - 21),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        }],
        true,
    )
    .await
    .expect("repair");
    assert_eq!(report.written, 1);

    let after_store = SqliteStore::open_read_only(&db.path).expect("reopen ro");
    let after_events = after_store.load_events(owner).expect("load after");
    let after_proj = project(&after_events, &ctx).expect("proj after");

    assert!(
        !after_proj
            .state()
            .income()
            .gapped()
            .any(|(_, gap)| gap == IncomeGap::PaymentDateUnknown),
        "repaired redemption must clear PaymentDateUnknown"
    );
    assert_eq!(
        after_proj.state().balances(),
        before_proj.state().balances()
    );
    assert_eq!(after_proj.state().book(), before_proj.state().book());
}

#[tokio::test]
async fn skips_payload_mismatch_for_changed_amount_kind_or_instrument() {
    let db = TempDb::new("payload-mismatch");
    let mut store = SqliteStore::open(&db.path).expect("open store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let instrument = InstrumentId::new_random();
    let other_instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    seed_fixture(&store, owner, account, instrument, custody);

    let r_amount = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 05 - 01),
        1,
        Some("op-amount"),
        None,
        None,
    );
    let r_kind = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 05 - 02),
        1,
        Some("op-kind"),
        None,
        None,
    );
    let r_instrument = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 05 - 03),
        1,
        Some("op-instrument"),
        None,
        None,
    );
    let r_other_kind = make_redemption(
        Fixture {
            owner,
            account,
            source,
            instrument,
            custody,
        },
        date!(2026 - 05 - 04),
        1,
        Some("op-non-redemption"),
        None,
        None,
    );
    for event in [&r_amount, &r_kind, &r_instrument, &r_other_kind] {
        store
            .append_event(event, IdentityScope::Account)
            .expect("seed event");
    }

    let compensation = Money::new(PostedMinor::new(100_000), CurrencyCode::Rub);
    let changed_amount = Money::new(PostedMinor::new(99_999), CurrencyCode::Rub);
    let confirmed = vec![
        ConfirmedRedemption {
            account,
            source_operation_id: "op-amount".to_owned(),
            cash_posted: date!(2026 - 05 - 01),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(changed_amount),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-kind".to_owned(),
            cash_posted: date!(2026 - 05 - 02),
            kind: Some(ConfirmedKind::Redemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-instrument".to_owned(),
            cash_posted: date!(2026 - 05 - 03),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(other_instrument),
            amount: Some(compensation),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-non-redemption".to_owned(),
            cash_posted: date!(2026 - 05 - 04),
            kind: None,
            instrument: Some(instrument),
            amount: Some(compensation),
        },
    ];

    let adapter = SqliteAdapter::new(store);
    let report = run_redemption_repair(&adapter, owner, confirmed, true)
        .await
        .expect("repair");
    assert_eq!(report.candidates, 4);
    assert_eq!(report.matched, 0);
    assert_eq!(report.planned, 0);
    assert_eq!(report.written, 0);
    assert_eq!(report.skipped.payload_mismatch, 4);

    let check = SqliteStore::open_read_only(&db.path).expect("ro check");
    assert_eq!(check.load_events(owner).expect("load").len(), 4);
}

#[tokio::test]
async fn bond_redemption_matches_unit_redemption_and_partial_mismatch_stays_skipped() {
    let db = TempDb::new("unit-redemption-kind");
    let mut store = SqliteStore::open(&db.path).expect("open store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    seed_fixture(&store, owner, account, instrument, custody);

    let compensation = Money::new(PostedMinor::new(100_000), CurrencyCode::Rub);
    let make_unit = |day: Date, op_id: &str| Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::CorporateAction {
            action: CorporateAction::UnitRedemption {
                instrument,
                custody: Some(custody),
                quantity: Quantity(Dec::new(Decimal::from(1))),
                principal_returned_per_unit: iaam_core::money::ReturnedPrincipal::PerUnit(
                    PerUnitAmount::new(Dec::new(Decimal::from(1000)), CurrencyCode::Rub),
                ),
                compensation,
                effective_date: day,
                record_date: None,
                grounds: None,
            },
        },
        dates: EventDates {
            settled: Some(SettledDate(day)),
            ..EventDates::empty()
        },
        order: EffectiveOrder::new(day, 1),
        legs: vec![
            Leg::security(
                account,
                custody,
                instrument,
                Quantity(Dec::new(Decimal::from(-1))),
            ),
            Leg::principal(account, instrument, compensation),
        ],
        provenance: Provenance::new(source, hash('e'), ParserVersion("tinkoff-api/7".to_owned()))
            .with_source_operation_id(op_id),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some(format!("tinkoff/{op_id}")),
    };

    let matched_unit = make_unit(date!(2026 - 07 - 01), "op-unit-full");
    let skipped_unit = make_unit(date!(2026 - 07 - 02), "op-unit-partial");
    store
        .append_event(&matched_unit, IdentityScope::Account)
        .expect("seed matched unit");
    store
        .append_event(&skipped_unit, IdentityScope::Account)
        .expect("seed skipped unit");

    let confirmed = vec![
        ConfirmedRedemption {
            account,
            source_operation_id: "op-unit-full".to_owned(),
            cash_posted: date!(2026 - 07 - 02),
            kind: Some(ConfirmedKind::Redemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-unit-partial".to_owned(),
            cash_posted: date!(2026 - 07 - 03),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
    ];

    let adapter = SqliteAdapter::new(store);
    let report = run_redemption_repair(&adapter, owner, confirmed, true)
        .await
        .expect("repair");
    assert_eq!(report.candidates, 2);
    assert_eq!(report.matched, 1);
    assert_eq!(report.planned, 1);
    assert_eq!(report.written, 1);
    assert_eq!(report.skipped.payload_mismatch, 1);
}

#[tokio::test]
async fn covers_full_redemption_timed_order_already_repaired_and_max_sequence() {
    let db = TempDb::new("extra-coverage");
    let mut store = SqliteStore::open(&db.path).expect("open store");
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    seed_fixture(&store, owner, account, instrument, custody);
    let f = Fixture {
        owner,
        account,
        source,
        instrument,
        custody,
    };

    let compensation = Money::new(PostedMinor::new(100_000), CurrencyCode::Rub);

    // 1. Full Redemption with explicit source_time (covers Redemption arm + source_time replacement)
    let full_day = date!(2026 - 09 - 01);
    let full_redemption = Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::CorporateAction {
            action: CorporateAction::Redemption {
                instrument,
                custody: Some(custody),
                quantity: Quantity(Dec::new(Decimal::from(10))),
                principal_returned_per_unit: iaam_core::money::ReturnedPrincipal::PerUnit(
                    PerUnitAmount::new(Dec::new(Decimal::from(100)), CurrencyCode::Rub),
                ),
                compensation,
                effective_date: full_day,
                record_date: None,
                grounds: None,
            },
        },
        dates: EventDates {
            settled: Some(SettledDate(full_day)),
            ..EventDates::empty()
        },
        order: EffectiveOrder::with_source_time(full_day, time!(11:30:00), 1),
        legs: vec![
            Leg::security(
                account,
                custody,
                instrument,
                Quantity(Dec::new(Decimal::from(-10))),
            ),
            Leg::principal(account, instrument, compensation),
        ],
        provenance: Provenance::new(source, hash('f'), ParserVersion("tinkoff-api/7".to_owned()))
            .with_source_operation_id("op-full-timed"),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some("tinkoff/op-full-timed".to_owned()),
    };

    // 2. Candidate whose repair idempotency_key already exists on another row (skipped.already_repaired)
    let prerepaired = make_redemption(
        f,
        date!(2026 - 09 - 02),
        1,
        Some("op-prerepaired"),
        None,
        None,
    );
    let mut dummy_holder = make_coupon(f, date!(2026 - 09 - 03), 1, None, "op-dummy-key");
    dummy_holder.idempotency_key = Some(format!(
        "{REPAIR_IDEMPOTENCY_PREFIX}{}",
        prerepaired.id.inner()
    ));

    for event in [&full_redemption, &prerepaired, &dummy_holder] {
        store
            .append_event(event, IdentityScope::Account)
            .expect("seed event");
    }

    // Duplicate identical ConfirmedRedemption entries must stay Confirmed (not Ambiguous).
    let confirmed = vec![
        ConfirmedRedemption {
            account,
            source_operation_id: "op-full-timed".to_owned(),
            cash_posted: date!(2026 - 09 - 02),
            kind: Some(ConfirmedKind::Redemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-full-timed".to_owned(),
            cash_posted: date!(2026 - 09 - 02),
            kind: Some(ConfirmedKind::Redemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
        ConfirmedRedemption {
            account,
            source_operation_id: "op-prerepaired".to_owned(),
            cash_posted: date!(2026 - 09 - 03),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        },
    ];

    let adapter = SqliteAdapter::new(store);
    let report = run_redemption_repair(&adapter, owner, confirmed, true)
        .await
        .expect("repair");
    assert_eq!(report.written, 1);
    assert_eq!(report.skipped.already_repaired, 1);

    // 3. u32::MAX sequence refusal
    let max_seq_event = make_redemption(
        f,
        date!(2026 - 09 - 10),
        u32::MAX,
        Some("op-max-seq"),
        None,
        None,
    );
    let err = iaam_app::scenarios::redemption_repair::preview_redemption_repair(
        &[max_seq_event],
        &[ConfirmedRedemption {
            account,
            source_operation_id: "op-max-seq".to_owned(),
            cash_posted: date!(2026 - 09 - 11),
            kind: Some(ConfirmedKind::PartialRedemption),
            instrument: Some(instrument),
            amount: Some(compensation),
        }],
    )
    .expect_err("u32::MAX sequence must fail");
    assert!(matches!(err, AppError::Invalid { .. }));
}
