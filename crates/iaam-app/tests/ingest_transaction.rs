//! ADR 0042 points 1, 2 and 4 for operation and journal ingest: a request's
//! rows are one transaction, schedule reads are taken inside it, and a retry
//! after a kill on the second row finds neither partial state nor a duplicate
//! after it completes. Every account, instrument, hash and identifier here is
//! invented for this file.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::ports::{Clock, Principal, Scope};
use iaam_app::scenarios::ingest::{RowOrigin, submit_journal_events, submit_operations};
use iaam_app::storage::SqliteStore;
use iaam_core::event::allocation::BasisAllocation;
use iaam_core::event::corporate_action::CorporateAction;
use iaam_core::event::kind::EventKind;
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{AccountId, InstrumentId, OwnerId, SourceId};
use iaam_core::money::{CurrencyCode, Money, PerUnitAmount, PostedMinor, Quantity};
use iaam_ingest::operation::{OperationDates, OperationKind, SubmittedOperation};
use iaam_ingest::{JournalFact, SubmittedJournalEvent, Verdict};
use iaam_store::fault::{self, KillAt};
use iaam_store::schedule::{IssueTermsRow, PrincipalRepaymentRow, ScheduleSnapshotRow};
use time::Date;
use time::macros::date;
use uuid::Uuid;

const OWNER_VARIABLE: &str = "IAAM_INGEST_FAULT_OWNER";
const TOKEN_VARIABLE: &str = "IAAM_INGEST_FAULT_TOKEN";
const ACCOUNT_VARIABLE: &str = "IAAM_INGEST_FAULT_ACCOUNT";

struct FixedClock;

impl Clock for FixedClock {
    fn today(&self) -> time::Date {
        date!(2026 - 03 - 31)
    }
}

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "iaam-app-ingest-transaction-{label}-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).expect("temporary directory");
        Self(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn services_from_store(store: SqliteStore) -> AppServices {
    let adapter = Arc::new(SqliteAdapter::new(store));
    AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock),
    )
}

fn services_at(database: &Path, create: bool) -> AppServices {
    let store = if create {
        SqliteStore::open(database).expect("create database")
    } else {
        SqliteStore::open_existing(database).expect("open database")
    };
    services_from_store(store)
}

fn principal(owner: OwnerId, token_id: Uuid) -> Principal {
    Principal {
        token_id,
        owner,
        scope: Scope::Owner,
    }
}

fn seed_account(store: &SqliteStore, owner: OwnerId, account: AccountId) {
    store
        .upsert_account(&iaam_store::reference::AccountRecord {
            id: account,
            owner,
            title: "Main".to_owned(),
            institution: Some("Invented Bank".to_owned()),
        })
        .expect("seed account");
}

fn seed_instrument(store: &SqliteStore, instrument: InstrumentId) {
    store
        .upsert_instrument(&iaam_store::reference::InstrumentRecord {
            id: instrument,
            kind: None,
            symbol: "INVENTEDAMORTISINGBOND".to_owned(),
            title: "Invented amortising bond".to_owned(),
            blocked_tca_flag: false,
            currencies: iaam_core::instrument::CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
        })
        .expect("seed instrument");
}

/// The payment schedule and terms are seeded on the main connection, and the
/// market connection is left empty: a reader still opening the market handle
/// finds no schedule and answers `Unknown(ScheduleMissing)`.
fn seed_schedule(store: &mut SqliteStore, instrument: InstrumentId) {
    let instrument_id = instrument.inner().to_string();
    let snapshot = store
        .record_schedule_snapshot(
            &ScheduleSnapshotRow {
                instrument_id: instrument_id.clone(),
                source_id: "moex-iss".to_owned(),
                observed_at: "2026-03-01T00:00:00Z".to_owned(),
                content_hash: "invented-ingest-transaction-schedule".to_owned(),
            },
            &[],
            &[
                PrincipalRepaymentRow {
                    repayment_date: "2026-03-15".to_owned(),
                    share_percent: "20".to_owned(),
                    source_kind: "maturity".to_owned(),
                    source_entry_id: Some("invented-first-repayment".to_owned()),
                },
                PrincipalRepaymentRow {
                    repayment_date: "2026-12-15".to_owned(),
                    share_percent: "80".to_owned(),
                    source_kind: "maturity".to_owned(),
                    source_entry_id: Some("invented-final-repayment".to_owned()),
                },
            ],
            &[],
        )
        .expect("schedule snapshot");
    store
        .record_schedule_completeness(&snapshot.snapshot_id, true, true, None, &[0])
        .expect("schedule completeness");
    store
        .record_issue_terms(&IssueTermsRow {
            instrument_id,
            source_id: "moex-iss".to_owned(),
            observed_at: "2026-03-01T00:00:00Z".to_owned(),
            effective_from: Some("2026-03-01".to_owned()),
            maturity_date: Some("2026-12-15".to_owned()),
            initial_face_value: Some("1000".to_owned()),
            current_face_value: None,
            face_value_type: None,
            face_currency_code: Some("RUB".to_owned()),
            coupon_periods_per_year: None,
            day_count: None,
            calendar: None,
            default_declared: false,
            default_technical: false,
        })
        .expect("issue terms");
}

fn table_count(store: &SqliteStore, table: &str) -> i64 {
    store
        .connection()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count rows")
}

fn operations(owner: OwnerId, account: AccountId) -> Vec<(RowOrigin, SubmittedOperation)> {
    let origin = RowOrigin {
        source: SourceId::declared(owner, account, "ingest-fault"),
        import: None,
    };
    [(1, date!(2026 - 01 - 02)), (2, date!(2026 - 01 - 03))]
        .into_iter()
        .map(|(index, day)| {
            let operation = SubmittedOperation {
                account,
                kind: OperationKind::Deposit {
                    amount_minor: 10_000,
                    currency: CurrencyCode::Rub,
                },
                dates: OperationDates {
                    cash_posted: Some(day),
                    ..OperationDates::default()
                },
                source_time: None,
                idempotency_key: Some(format!("ingest-fault-{index}")),
                source_operation_id: None,
                source_position_id: None,
                source_category: None,
                owner_category: None,
                source_code: None,
                source_kind: None,
                description: None,
                counterparty: None,
            };
            (origin, operation)
        })
        .collect()
}

struct ChildArgs {
    database: PathBuf,
    owner: OwnerId,
    token_id: Uuid,
    account: AccountId,
}

fn child_args() -> ChildArgs {
    ChildArgs {
        database: PathBuf::from(std::env::var_os(fault::DATABASE_VARIABLE).expect("database")),
        owner: OwnerId(Uuid::parse_str(&std::env::var(OWNER_VARIABLE).expect("owner")).unwrap()),
        token_id: Uuid::parse_str(&std::env::var(TOKEN_VARIABLE).expect("token")).unwrap(),
        account: AccountId(
            Uuid::parse_str(&std::env::var(ACCOUNT_VARIABLE).expect("account")).unwrap(),
        ),
    }
}

fn run_child_operations(args: &ChildArgs) {
    let services = services_at(&args.database, false);
    let principal = principal(args.owner, args.token_id);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("child runtime");
    runtime.block_on(async {
        let _ = submit_operations(
            &services,
            &principal,
            &ParserVersion("ingest-fault/1".to_owned()),
            &operations(args.owner, args.account),
        )
        .await;
    });
}

#[test]
fn killed_mid_operation_batch_child() {
    if !fault::arm_child_barrier() {
        return;
    }
    run_child_operations(&child_args());
}

struct KillSpec<'a> {
    child_test: &'a str,
    point: &'a str,
    after_write: Option<usize>,
    owner: OwnerId,
    token_id: Uuid,
    account: AccountId,
}

fn spawn_and_kill(directory: &TempDirectory, database: &Path, spec: KillSpec<'_>) -> KillAt {
    let owner_text = spec.owner.inner().to_string();
    let token_text = spec.token_id.to_string();
    let account_text = spec.account.inner().to_string();
    fault::kill_at(
        spec.child_test,
        spec.point,
        spec.after_write,
        &directory.file("barrier-reached"),
        database,
        &[
            (OWNER_VARIABLE, OsStr::new(&owner_text)),
            (TOKEN_VARIABLE, OsStr::new(&token_text)),
            (ACCOUNT_VARIABLE, OsStr::new(&account_text)),
        ],
    )
}

#[tokio::test]
async fn a_kill_on_the_second_row_leaves_nothing_and_the_identical_retry_completes() {
    let directory = TempDirectory::new("operation-batch");
    let database = directory.file("iaam.sqlite");
    let owner = OwnerId::new_random();
    let token_id = Uuid::new_v4();
    let account = AccountId::new_random();
    {
        let store = SqliteStore::open(&database).expect("create database");
        seed_account(&store, owner, account);
    }

    // Threshold 2: the second row is written and the process dies before
    // COMMIT. A writer committing row by row leaves the first deposit behind.
    let KillAt { store, child } = spawn_and_kill(
        &directory,
        &database,
        KillSpec {
            child_test: "killed_mid_operation_batch_child",
            point: fault::BEFORE_COMMIT,
            after_write: Some(2),
            owner,
            token_id,
            account,
        },
    );
    assert!(
        child.marker.exists(),
        "the child was killed after writing the second row, before COMMIT"
    );
    assert_eq!(
        table_count(&store, "events"),
        0,
        "no partial batch survives"
    );

    let services = services_from_store(store);
    let retried = submit_operations(
        &services,
        &principal(owner, token_id),
        &ParserVersion("ingest-fault/1".to_owned()),
        &operations(owner, account),
    )
    .await
    .expect("identical retry after pre-commit kill completes");
    assert_eq!(retried.len(), 2);
    assert!(
        retried
            .iter()
            .all(|verdict| matches!(verdict, Verdict::Provisional { .. })),
        "fresh retry writes both rows: {retried:?}"
    );
    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(table_count(&reopened, "events"), 2);

    let repeated = submit_operations(
        &services,
        &principal(owner, token_id),
        &ParserVersion("ingest-fault/1".to_owned()),
        &operations(owner, account),
    )
    .await
    .expect("repeat of a committed batch is recognised");
    assert_eq!(repeated.len(), 2);
    for (again, first) in repeated.iter().zip(retried.iter()) {
        match (again, first) {
            (
                Verdict::Provisional {
                    event: repeated_event,
                },
                Verdict::Provisional { event: first_event },
            ) => assert_eq!(
                repeated_event, first_event,
                "the identical retry repeats the first answer and writes nothing"
            ),
            other => panic!("identical retry must repeat the first verdict: {other:?}"),
        }
    }
    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(table_count(&reopened, "events"), 2);
}

#[tokio::test]
async fn a_different_payload_under_the_same_idempotency_key_is_refused() {
    let directory = TempDirectory::new("key-conflict");
    let database = directory.file("iaam.sqlite");
    let owner = OwnerId::new_random();
    let token_id = Uuid::new_v4();
    let account = AccountId::new_random();
    {
        let store = SqliteStore::open(&database).expect("create database");
        seed_account(&store, owner, account);
    }
    let services = services_at(&database, false);
    let principal = principal(owner, token_id);
    let first = submit_operations(
        &services,
        &principal,
        &ParserVersion("ingest-fault/1".to_owned()),
        &operations(owner, account),
    )
    .await
    .expect("first batch writes");
    assert!(
        first
            .iter()
            .all(|verdict| matches!(verdict, Verdict::Provisional { .. })),
        "{first:?}"
    );

    let mut changed = operations(owner, account);
    changed[0].1.kind = OperationKind::Deposit {
        amount_minor: 20_000,
        currency: CurrencyCode::Rub,
    };
    let refused = submit_operations(
        &services,
        &principal,
        &ParserVersion("ingest-fault/1".to_owned()),
        &changed,
    )
    .await;
    assert!(
        matches!(refused, Err(AppError::IdempotencyKeyReused { .. })),
        "a different payload under a held idempotency key is refused, not answered duplicate: {refused:?}"
    );
    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(
        table_count(&reopened, "events"),
        2,
        "the refusal wrote nothing"
    );
}

fn redemption_fact(account: AccountId, instrument: InstrumentId) -> SubmittedJournalEvent {
    SubmittedJournalEvent {
        account,
        fact: JournalFact::CorporateAction(CorporateAction::PartialRedemption {
            instrument,
            custody: None,
            quantity: Quantity(iaam_core::numeric::decimal::Dec::new(
                rust_decimal::Decimal::from(2),
            )),
            principal_returned_per_unit: PerUnitAmount::new(
                iaam_core::numeric::decimal::Dec::new(rust_decimal::Decimal::from(200)),
                CurrencyCode::Rub,
            ),
            compensation: Money::new(PostedMinor::new(40_000), CurrencyCode::Rub),
            effective_date: date!(2026 - 03 - 15),
            record_date: None,
            grounds: None,
            basis_allocation: BasisAllocation::default(),
        }),
        idempotency_key: Some("ingest-schedule-fact-1".to_owned()),
        source_operation_id: Some("invented-redemption-1".to_owned()),
    }
}

#[tokio::test]
async fn journal_ingest_reads_the_schedule_from_the_main_connection_inside_its_transaction() {
    let directory = TempDirectory::new("schedule-main");
    let database = directory.file("iaam.sqlite");
    let owner = OwnerId::new_random();
    let token_id = Uuid::new_v4();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    {
        let mut store = SqliteStore::open(&database).expect("create database");
        seed_account(&store, owner, account);
        seed_instrument(&store, instrument);
        seed_schedule(&mut store, instrument);
    }

    let services = services_at(&database, false);
    let verdicts = submit_journal_events(
        &services,
        &principal(owner, token_id),
        SourceId::new_random(),
        None,
        &[redemption_fact(account, instrument)],
    )
    .await
    .expect("journal ingest with schedule on the main connection");
    assert!(
        matches!(verdicts.as_slice(), [Verdict::Provisional { .. }]),
        "{verdicts:?}"
    );

    let events = services
        .store
        .load_events_through(owner, Date::MAX)
        .await
        .expect("load journal");
    let allocation = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::CorporateAction {
                action:
                    CorporateAction::PartialRedemption {
                        basis_allocation, ..
                    },
            } => Some(basis_allocation),
            _ => None,
        })
        .expect("partial redemption fact");
    match allocation {
        BasisAllocation::Known { share, .. } => assert_eq!(
            share.inner(),
            iaam_core::numeric::decimal::Dec::new(rust_decimal::Decimal::new(2, 1)),
            "twenty percent repayment on a known schedule yields share 0.2"
        ),
        other => panic!("schedule from the main connection was not read: {other:?}"),
    }
}
