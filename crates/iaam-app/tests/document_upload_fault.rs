//! ADR 0042 points 1 and 4 for document uploads and reparses: the document row,
//! its parsed operation rows, its control assertions and its replay receipt
//! commit in one transaction. Killing the process between any two writes leaves
//! nothing; killing after commit and retrying returns the first response
//! verbatim without duplicating any row or control assertion, even after later
//! withdrawals or directory changes.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::ports::{Clock, Principal, Scope};
use iaam_app::scenarios::documents::{UploadedDocument, reparse_report, upload_report};
use iaam_app::scenarios::ingest::append_checked;
use iaam_app::storage::SqliteStore;
use iaam_core::custody::CustodyOrigin;
use iaam_core::dates::EffectiveOrder;
use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
use iaam_core::event::{Event, Relation};
use iaam_core::ids::{AccountId, CustodyId, EventId, InstrumentId, OwnerId, PrincipalId, SourceId};
use iaam_core::instrument::{AliasInterval, AliasNamespace, CurrencyRoles};
use iaam_core::money::CurrencyCode;
use iaam_ingest::Verdict;
use iaam_ingest::dedup::IdentityScope;
use iaam_store::documents::{BrokerCode, NewDocument, ReportFormat};
use iaam_store::fault::{self, KillAt};
use iaam_store::reference::{AccountRecord, AliasRecord, CustodyRecord, InstrumentRecord};
use sha2::{Digest, Sha256};
use time::macros::date;
use uuid::Uuid;

const SYNTHETIC_REPORT: &[u8] =
    include_bytes!("../../../tests/fixtures/reports/tinkoff-synthetic.xlsx").as_slice();

const OWNER_VARIABLE: &str = "IAAM_DOCUMENT_FAULT_OWNER";
const TOKEN_VARIABLE: &str = "IAAM_DOCUMENT_FAULT_TOKEN";
const ACCOUNT_VARIABLE: &str = "IAAM_DOCUMENT_FAULT_ACCOUNT";
const CUSTODY_VARIABLE: &str = "IAAM_DOCUMENT_FAULT_CUSTODY";
const INSTRUMENT_VARIABLE: &str = "IAAM_DOCUMENT_FAULT_INSTRUMENT";
const MODE_VARIABLE: &str = "IAAM_DOCUMENT_FAULT_MODE";

const MODE_UPLOAD: &str = "upload";
const MODE_REPARSE_WITH_BYTES: &str = "reparse-with-bytes";

struct FixedClock;

impl Clock for FixedClock {
    fn today(&self) -> time::Date {
        date!(2026 - 02 - 01)
    }
}

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "iaam-app-document-upload-fault-{label}-{}",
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

fn services_at(database: &Path, create: bool) -> AppServices {
    let store = if create {
        SqliteStore::open(database).expect("create database")
    } else {
        SqliteStore::open_existing(database).expect("open database")
    };
    let adapter = Arc::new(SqliteAdapter::new(store));
    AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock),
    )
}

fn principal(owner: OwnerId, token_id: Uuid) -> Principal {
    Principal {
        token_id,
        owner,
        scope: Scope::Owner,
    }
}

fn report_hash() -> RawHash {
    let digest = Sha256::digest(SYNTHETIC_REPORT);
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    RawHash::parse(&hex).expect("SHA-256 digest")
}

fn table_count(store: &SqliteStore, table: &str) -> i64 {
    store
        .connection()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count rows")
}

fn key_count(store: &SqliteStore, pattern: &str) -> i64 {
    store
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE idempotency_key LIKE ?1",
            [pattern],
            |row| row.get(0),
        )
        .expect("count keyed events")
}

fn assert_clean_database(store: &SqliteStore) {
    assert_eq!(table_count(store, "source_documents"), 0);
    assert_eq!(table_count(store, "events"), 0);
    assert_eq!(table_count(store, "request_receipts"), 0);
}

fn load_event_by_id(store: &SqliteStore, owner: OwnerId, event: EventId) -> Event {
    store
        .event_by_id(owner, event)
        .expect("load event")
        .expect("event exists")
}

struct Fixture {
    owner: OwnerId,
    token_id: Uuid,
    account: AccountId,
    custody: CustodyId,
    instrument: InstrumentId,
}

impl Fixture {
    fn random() -> Self {
        Self {
            owner: OwnerId::new_random(),
            token_id: Uuid::new_v4(),
            account: AccountId::new_random(),
            custody: CustodyId::new_random(),
            instrument: InstrumentId::new_random(),
        }
    }

    fn principal(&self) -> Principal {
        principal(self.owner, self.token_id)
    }

    fn seed(&self, store: &SqliteStore) {
        self.seed_without_alias(store);
        self.seed_bond_alias(store);
    }

    fn seed_without_alias(&self, store: &SqliteStore) {
        store
            .upsert_account(&AccountRecord {
                id: self.account,
                owner: self.owner,
                title: "INVEST-001".to_owned(),
                institution: Some("Invented Broker".to_owned()),
            })
            .expect("seed account");
        store
            .upsert_custody_place(&CustodyRecord {
                id: self.custody,
                owner: self.owner,
                title: "НРД".to_owned(),
                institution: Some("Invented Depository".to_owned()),
                origin: CustodyOrigin::Declared,
            })
            .expect("seed custody");
        store
            .upsert_instrument(&InstrumentRecord {
                id: self.instrument,
                kind: None,
                symbol: "BOND-X".to_owned(),
                title: "Invented Bond X".to_owned(),
                blocked_tca_flag: false,
                currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                lineage: None,
                metadata: None,
            })
            .expect("seed instrument");
    }

    fn seed_bond_alias(&self, store: &SqliteStore) {
        store
            .record_alias(&AliasRecord {
                namespace: AliasNamespace::Ticker,
                value: "BOND-X".to_owned(),
                instrument: self.instrument,
                interval: AliasInterval {
                    valid_from: date!(1900 - 01 - 01),
                    valid_to: None,
                },
                source: SourceId::declared(self.owner, self.account, "seed"),
            })
            .expect("seed bond alias");
    }
}

fn create_seeded_db(database: &Path, fixture: &Fixture) {
    let store = SqliteStore::open(database).expect("create database");
    fixture.seed(&store);
}

struct ExpectedCounts {
    rows: usize,
    controls: usize,
}

async fn measure_clean_counts() -> ExpectedCounts {
    let directory = TempDirectory::new("measure");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    create_seeded_db(&database, &fixture);
    let services = services_at(&database, false);
    let hash = report_hash();
    let _uploaded = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("baseline upload");
    let store = SqliteStore::open_existing(&database).expect("reopen baseline");
    let rows = key_count(&store, &format!("report:{}:row:%", hash.as_str())) as usize;
    let controls = key_count(&store, &format!("report:{}:control:%", hash.as_str())) as usize;
    assert!(rows > 0, "fixture must produce inserted row events");
    assert!(
        controls > 0,
        "fixture must produce inserted control assertion events"
    );
    ExpectedCounts { rows, controls }
}

fn spawn_and_kill(
    directory: &TempDirectory,
    database: &Path,
    fixture: &Fixture,
    mode: &str,
    point: &str,
    after_write: Option<usize>,
) -> KillAt {
    let owner_text = fixture.owner.inner().to_string();
    let token_text = fixture.token_id.to_string();
    let account_text = fixture.account.inner().to_string();
    let custody_text = fixture.custody.inner().to_string();
    let instrument_text = fixture.instrument.inner().to_string();
    let marker = directory.file("marker");
    fault::kill_at(
        "killed_document_child",
        point,
        after_write,
        &marker,
        database,
        &[
            (OWNER_VARIABLE, OsStr::new(&owner_text)),
            (TOKEN_VARIABLE, OsStr::new(&token_text)),
            (ACCOUNT_VARIABLE, OsStr::new(&account_text)),
            (CUSTODY_VARIABLE, OsStr::new(&custody_text)),
            (INSTRUMENT_VARIABLE, OsStr::new(&instrument_text)),
            (MODE_VARIABLE, OsStr::new(mode)),
        ],
    )
}

#[test]
fn killed_document_child() {
    if !fault::arm_child_barrier() {
        return;
    }
    let database = PathBuf::from(std::env::var_os(fault::DATABASE_VARIABLE).expect("database"));
    let fixture = Fixture {
        owner: OwnerId(Uuid::parse_str(&std::env::var(OWNER_VARIABLE).expect("owner")).unwrap()),
        token_id: Uuid::parse_str(&std::env::var(TOKEN_VARIABLE).expect("token")).unwrap(),
        account: AccountId(
            Uuid::parse_str(&std::env::var(ACCOUNT_VARIABLE).expect("account")).unwrap(),
        ),
        custody: CustodyId(
            Uuid::parse_str(&std::env::var(CUSTODY_VARIABLE).expect("custody")).unwrap(),
        ),
        instrument: InstrumentId(
            Uuid::parse_str(&std::env::var(INSTRUMENT_VARIABLE).expect("instrument")).unwrap(),
        ),
    };
    let mode = std::env::var(MODE_VARIABLE).expect("mode");
    let services = services_at(&database, false);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("child runtime");
    runtime.block_on(async {
        let _ = match mode.as_str() {
            MODE_UPLOAD => {
                upload_report(
                    &services,
                    &fixture.principal(),
                    SYNTHETIC_REPORT,
                    Some(fixture.account),
                )
                .await
            }
            MODE_REPARSE_WITH_BYTES => {
                let hash = report_hash();
                reparse_report(
                    &services,
                    &fixture.principal(),
                    hash.as_str(),
                    Some(SYNTHETIC_REPORT),
                    Some(fixture.account),
                )
                .await
            }
            other => panic!("unknown child mode: {other}"),
        };
    });
}

fn assert_all_inserted_rows_are_provisional(uploaded: &UploadedDocument, expected_rows: usize) {
    let provisional = uploaded
        .rows
        .iter()
        .filter(|row| matches!(row.verdict, Verdict::Provisional { .. }))
        .count();
    assert_eq!(
        provisional, expected_rows,
        "expected every inserted row to return provisional: {:?}",
        uploaded.rows
    );
}

fn provisional_event_ids(uploaded: &UploadedDocument) -> Vec<(u64, EventId)> {
    uploaded
        .rows
        .iter()
        .filter_map(|row| match row.verdict {
            Verdict::Provisional { event } => Some((row.row, event)),
            _ => None,
        })
        .collect()
}

fn assert_inserted_rows_are_duplicates(uploaded: &UploadedDocument, expected: &[(u64, EventId)]) {
    let duplicates: std::collections::BTreeSet<(u64, EventId)> = uploaded
        .rows
        .iter()
        .filter_map(|row| match row.verdict {
            Verdict::Duplicate { existing } => Some((row.row, existing)),
            _ => None,
        })
        .collect();
    let expected_set: std::collections::BTreeSet<(u64, EventId)> =
        expected.iter().copied().collect();
    assert_eq!(
        duplicates, expected_set,
        "expected every previously inserted row to return duplicate of the first event: {:?}",
        uploaded.rows
    );
    assert!(
        provisional_event_ids(uploaded).is_empty(),
        "did not expect new provisional rows: {:?}",
        uploaded.rows
    );
}

#[tokio::test]
async fn killed_between_document_and_rows_leaves_nothing() {
    let counts = measure_clean_counts().await;
    let directory = TempDirectory::new("between-document-and-rows");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    create_seeded_db(&database, &fixture);

    // Write 1 = source_documents insert, before any parsed row or control assertion.
    let killed = spawn_and_kill(
        &directory,
        &database,
        &fixture,
        MODE_UPLOAD,
        fault::BEFORE_COMMIT,
        Some(1),
    );
    assert_clean_database(&killed.store);
    drop(killed);

    let services = services_at(&database, false);
    let uploaded = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("retry after rollback succeeds");
    assert_all_inserted_rows_are_provisional(&uploaded, counts.rows);

    let hash = report_hash();
    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(table_count(&reopened, "source_documents"), 1);
    assert_eq!(
        key_count(&reopened, &format!("report:{}:row:%", hash.as_str())),
        counts.rows as i64
    );
    assert_eq!(
        key_count(&reopened, &format!("report:{}:control:%", hash.as_str())),
        counts.controls as i64
    );
    assert_eq!(table_count(&reopened, "request_receipts"), 1);
}

#[tokio::test]
async fn killed_between_rows_and_control_assertions_leaves_nothing() {
    let counts = measure_clean_counts().await;
    let directory = TempDirectory::new("between-rows-and-controls");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    create_seeded_db(&database, &fixture);

    let killed = spawn_and_kill(
        &directory,
        &database,
        &fixture,
        MODE_UPLOAD,
        fault::BEFORE_COMMIT,
        Some(1 + counts.rows),
    );
    assert_clean_database(&killed.store);
}

#[tokio::test]
async fn killed_between_control_assertions_and_receipt_leaves_nothing() {
    let counts = measure_clean_counts().await;
    let directory = TempDirectory::new("between-controls-and-receipt");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    create_seeded_db(&database, &fixture);

    let killed = spawn_and_kill(
        &directory,
        &database,
        &fixture,
        MODE_UPLOAD,
        fault::BEFORE_COMMIT,
        Some(1 + counts.rows + counts.controls),
    );
    assert_clean_database(&killed.store);
}

#[tokio::test]
async fn killed_reparse_with_bytes_between_document_and_rows_leaves_nothing() {
    let directory = TempDirectory::new("reparse-between-document-and-rows");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    create_seeded_db(&database, &fixture);

    let killed = spawn_and_kill(
        &directory,
        &database,
        &fixture,
        MODE_REPARSE_WITH_BYTES,
        fault::BEFORE_COMMIT,
        Some(1),
    );
    assert_clean_database(&killed.store);
}

#[tokio::test]
async fn killed_after_commit_retry_returns_first_answer_without_duplicates() {
    let counts = measure_clean_counts().await;
    let directory = TempDirectory::new("after-commit-retry");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    let hash = report_hash();
    create_seeded_db(&database, &fixture);

    let killed = spawn_and_kill(
        &directory,
        &database,
        &fixture,
        MODE_UPLOAD,
        fault::AFTER_COMMIT,
        None,
    );
    assert_eq!(table_count(&killed.store, "source_documents"), 1);
    assert_eq!(
        key_count(&killed.store, &format!("report:{}:row:%", hash.as_str())),
        counts.rows as i64
    );
    assert_eq!(
        key_count(
            &killed.store,
            &format!("report:{}:control:%", hash.as_str())
        ),
        counts.controls as i64
    );
    assert_eq!(table_count(&killed.store, "request_receipts"), 1);
    drop(killed);

    let services = services_at(&database, false);
    let first = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("identical upload retry returns first answer");
    assert_all_inserted_rows_are_provisional(&first, counts.rows);
    let inserted = provisional_event_ids(&first);

    let second_upload = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("second upload retry returns first answer");
    assert_eq!(second_upload, first);

    let reparsed_with_bytes = reparse_report(
        &services,
        &fixture.principal(),
        hash.as_str(),
        Some(SYNTHETIC_REPORT),
        Some(fixture.account),
    )
    .await
    .expect("explicit reparse with bytes deduplicates existing rows");
    assert_eq!(reparsed_with_bytes.source, first.source);
    assert_eq!(reparsed_with_bytes.document_hash, first.document_hash);
    assert_eq!(reparsed_with_bytes.broker, first.broker);
    assert_eq!(reparsed_with_bytes.format, first.format);
    assert_eq!(reparsed_with_bytes.parser_version, first.parser_version);
    assert_eq!(reparsed_with_bytes.period, first.period);
    assert_inserted_rows_are_duplicates(&reparsed_with_bytes, &inserted);

    let reparsed_without_bytes = reparse_report(
        &services,
        &fixture.principal(),
        hash.as_str(),
        None,
        Some(fixture.account),
    )
    .await
    .expect("explicit reparse without bytes matches reparse with bytes");
    assert_eq!(reparsed_without_bytes, reparsed_with_bytes);

    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(table_count(&reopened, "source_documents"), 1);
    assert_eq!(
        key_count(&reopened, &format!("report:{}:row:%", hash.as_str())),
        counts.rows as i64
    );
    assert_eq!(
        key_count(&reopened, &format!("report:{}:control:%", hash.as_str())),
        counts.controls as i64
    );
    assert_eq!(table_count(&reopened, "request_receipts"), 1);
}

#[tokio::test]
async fn identical_retry_after_withdrawal_and_directory_change_returns_first_answer() {
    let counts = measure_clean_counts().await;
    let directory = TempDirectory::new("retry-after-state-change");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    create_seeded_db(&database, &fixture);
    let services = services_at(&database, false);
    let hash = report_hash();

    let first = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("first upload");
    assert_all_inserted_rows_are_provisional(&first, counts.rows);

    let first_event_id = first
        .rows
        .iter()
        .find_map(|row| match row.verdict {
            Verdict::Provisional { event } => Some(event),
            _ => None,
        })
        .expect("at least one provisional event");

    let original = {
        let store = SqliteStore::open_existing(&database).expect("reopen for reversal");
        load_event_by_id(&store, fixture.owner, first_event_id)
    };
    let reversal = Event {
        id: EventId::new_random(),
        owner: original.owner,
        account: original.account,
        kind: original.kind.clone(),
        dates: original.dates,
        order: EffectiveOrder::new(original.order.date(), 0),
        legs: original.legs.clone(),
        provenance: Provenance::new(
            SourceId::declared(original.owner, original.account, "correction"),
            report_hash(),
            ParserVersion("correction/1".to_owned()),
        )
        .with_declared_by(PrincipalId(fixture.token_id)),
        relation: Relation::Reversal {
            target: original.id,
        },
        confidence: original.confidence,
        idempotency_key: Some(format!("reversal:{}", original.id.inner())),
    };
    append_checked(&services, vec![reversal], IdentityScope::Source)
        .await
        .expect("withdraw recorded row");

    {
        let store = SqliteStore::open_existing(&database).expect("reopen to mutate directory");
        store
            .connection()
            .execute("DELETE FROM instrument_aliases", [])
            .expect("clear aliases");
    }
    let replayed = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("retry after withdrawal and directory change replays first answer");
    assert_eq!(replayed, first);

    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(table_count(&reopened, "source_documents"), 1);
    assert_eq!(
        key_count(&reopened, &format!("report:{}:row:%", hash.as_str())),
        counts.rows as i64
    );
    assert_eq!(
        key_count(&reopened, &format!("report:{}:control:%", hash.as_str())),
        counts.controls as i64
    );
    assert_eq!(table_count(&reopened, "request_receipts"), 1);
}

#[tokio::test]
async fn same_document_under_different_account_is_refused_before_account_validation() {
    let directory = TempDirectory::new("different-account");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    create_seeded_db(&database, &fixture);
    let services = services_at(&database, false);
    let other_account = AccountId::new_random();

    let first = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("first upload");

    let different = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(other_account),
    )
    .await;
    assert!(
        matches!(different, Err(AppError::Conflict { .. })),
        "expected conflict for different account: {different:?}"
    );

    // Even `account: None` (which would otherwise fail validation for control sections)
    // must hit the stored receipt first and return Conflict.
    let omitted = upload_report(&services, &fixture.principal(), SYNTHETIC_REPORT, None).await;
    assert!(
        matches!(omitted, Err(AppError::Conflict { .. })),
        "expected conflict for omitted account after upload with account: {omitted:?}"
    );

    let replayed = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("original account still replays");
    assert_eq!(replayed, first);
}

#[tokio::test]
async fn missing_account_for_control_sections_writes_nothing() {
    let directory = TempDirectory::new("missing-account");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    create_seeded_db(&database, &fixture);
    let services = services_at(&database, false);

    let refused = upload_report(&services, &fixture.principal(), SYNTHETIC_REPORT, None).await;
    assert!(
        matches!(refused, Err(AppError::Invalid { ref field, .. }) if field == "account"),
        "expected invalid account refusal: {refused:?}"
    );

    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_clean_database(&reopened);
}

#[tokio::test]
async fn pre_existing_document_without_receipt_deduplicates_without_freezing_duplicate() {
    let counts = measure_clean_counts().await;
    let directory = TempDirectory::new("pre-existing-without-receipt");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    let hash = report_hash();
    let existing_source = SourceId::new_random();
    {
        let mut store = SqliteStore::open(&database).expect("create database");
        fixture.seed(&store);
        store
            .insert_document(&NewDocument {
                id: existing_source,
                owner: fixture.owner,
                broker: BrokerCode::parse("tinkoff").expect("broker"),
                format: ReportFormat::parse("xlsx").expect("format"),
                parser_version: ParserVersion("tinkoff-xlsx/1".to_owned()),
                document_hash: hash.clone(),
                body: SYNTHETIC_REPORT.to_vec(),
            })
            .expect("seed pre-existing document");
    }

    let services = services_at(&database, false);
    let uploaded = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("upload over pre-existing document succeeds");
    assert_eq!(uploaded.source, existing_source);
    assert_all_inserted_rows_are_provisional(&uploaded, counts.rows);
    let inserted = provisional_event_ids(&uploaded);

    let repeated_upload = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("second upload over pre-existing document deduplicates");
    assert_eq!(repeated_upload.source, existing_source);
    assert_inserted_rows_are_duplicates(&repeated_upload, &inserted);

    let repeated_reparse = reparse_report(
        &services,
        &fixture.principal(),
        hash.as_str(),
        None,
        Some(fixture.account),
    )
    .await
    .expect("reparse over pre-existing document deduplicates");
    assert_eq!(repeated_reparse.source, existing_source);
    assert_inserted_rows_are_duplicates(&repeated_reparse, &inserted);

    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(table_count(&reopened, "source_documents"), 1);
    assert_eq!(
        key_count(&reopened, &format!("report:{}:row:%", hash.as_str())),
        counts.rows as i64
    );
    assert_eq!(
        key_count(&reopened, &format!("report:{}:control:%", hash.as_str())),
        counts.controls as i64
    );
    assert_eq!(table_count(&reopened, "request_receipts"), 0);
}

fn crc32(data: &[u8]) -> u32 {
    let mut state = u32::MAX;
    for &byte in data {
        state ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (state & 1).wrapping_neg();
            state = (state >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !state
}

fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = Vec::new();
    let mut central = Vec::new();
    for (name, body) in files {
        let offset = u32::try_from(archive.len()).expect("zip offset fits u32");
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).expect("entry name fits u16");
        let size = u32::try_from(body.len()).expect("entry body fits u32");
        let checksum = crc32(body);

        archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        archive.extend_from_slice(&20u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&checksum.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&name_len.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(name_bytes);
        archive.extend_from_slice(body);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&checksum.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = u32::try_from(archive.len()).expect("cd offset fits u32");
    let cd_size = u32::try_from(central.len()).expect("cd size fits u32");
    let count = u16::try_from(files.len()).expect("entry count fits u16");
    archive.extend_from_slice(&central);
    archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&count.to_le_bytes());
    archive.extend_from_slice(&count.to_le_bytes());
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive
}

fn inline_sheet_xml(rows: &[&[&str]]) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
         <sheetData>",
    );
    for (r_idx, row) in rows.iter().enumerate() {
        let r_num = r_idx + 1;
        xml.push_str(&format!("<row r=\"{r_num}\">"));
        for (c_idx, value) in row.iter().enumerate() {
            let col = char::from(b'A' + u8::try_from(c_idx).expect("col index"));
            xml.push_str(&format!(
                "<c r=\"{col}{r_num}\" t=\"inlineStr\"><is><t>{value}</t></is></c>"
            ));
        }
        xml.push_str("</row>");
    }
    xml.push_str("</sheetData></worksheet>");
    xml
}

/// Builds a minimal invented Tinkoff workbook with a single trade row on row 2
/// and no cash rows, so the trade row does not collide with cash row 2 under
/// the separate `iaam-uav91` key-shape issue.
fn single_trade_workbook() -> Vec<u8> {
    let content_types = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
        <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
        <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
        <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
        <Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>\
        <Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\
        <Override PartName=\"/xl/worksheets/sheet2.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\
        <Override PartName=\"/xl/worksheets/sheet3.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\
        </Types>";
    let root_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
        <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
        <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\
        </Relationships>";
    let workbook = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
        <workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
                  xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
        <sheets>\
        <sheet name=\"Общие сведения\" sheetId=\"1\" r:id=\"rId1\"/>\
        <sheet name=\"Сделки\" sheetId=\"2\" r:id=\"rId2\"/>\
        <sheet name=\"Денежные операции\" sheetId=\"3\" r:id=\"rId3\"/>\
        </sheets></workbook>";
    let wb_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
        <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
        <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/>\
        <Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet2.xml\"/>\
        <Relationship Id=\"rId3\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet3.xml\"/>\
        </Relationships>";
    let info = inline_sheet_xml(&[
        &["БРОКЕРСКИЙ ОТЧЕТ"],
        &["Период отчета", "01.01.2026", "31.01.2026"],
    ]);
    let trades = inline_sheet_xml(&[
        &[
            "Номер сделки",
            "Дата",
            "Операция",
            "Счет",
            "Тикер",
            "Место хранения",
            "Количество",
            "Сумма сделки",
            "Валюта",
        ],
        &[
            "T-1",
            "15.01.2026",
            "Покупка",
            "INVEST-001",
            "BOND-X",
            "НРД",
            "1",
            "1000.00",
            "RUB",
        ],
    ]);
    let cash = inline_sheet_xml(&[&["Дата", "Операция", "Сумма", "Валюта", "Счет"]]);
    stored_zip(&[
        ("[Content_Types].xml", content_types.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
        ("xl/worksheets/sheet1.xml", info.as_bytes()),
        ("xl/worksheets/sheet2.xml", trades.as_bytes()),
        ("xl/worksheets/sheet3.xml", cash.as_bytes()),
    ])
}

#[tokio::test]
async fn reparse_after_adding_missing_alias_records_missed_row_and_is_idempotent() {
    let workbook = single_trade_workbook();
    let hash = {
        let digest = Sha256::digest(&workbook);
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        RawHash::parse(&hex).expect("SHA-256 digest")
    };
    let directory = TempDirectory::new("reparse-after-alias");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    {
        let store = SqliteStore::open(&database).expect("create database");
        fixture.seed_without_alias(&store);
    }
    let services = services_at(&database, false);

    let first = upload_report(
        &services,
        &fixture.principal(),
        &workbook,
        Some(fixture.account),
    )
    .await
    .expect("upload with missing alias succeeds per row");
    assert_eq!(first.rows.len(), 1);
    assert!(
        matches!(first.rows[0].verdict, Verdict::Rejected { .. }),
        "missing BOND-X alias must reject the trade row: {:?}",
        first.rows
    );
    {
        let reopened = SqliteStore::open_existing(&database).expect("reopen after upload");
        assert_eq!(table_count(&reopened, "source_documents"), 1);
        assert_eq!(table_count(&reopened, "request_receipts"), 1);
        assert_eq!(
            key_count(&reopened, &format!("report:{}:row:%", hash.as_str())),
            0
        );
    }

    let upload_retry_before_alias = upload_report(
        &services,
        &fixture.principal(),
        &workbook,
        Some(fixture.account),
    )
    .await
    .expect("upload retry replays original rejected answer");
    assert_eq!(upload_retry_before_alias, first);

    {
        let store = SqliteStore::open_existing(&database).expect("reopen to add alias");
        fixture.seed_bond_alias(&store);
    }

    let reparsed = reparse_report(
        &services,
        &fixture.principal(),
        hash.as_str(),
        None,
        Some(fixture.account),
    )
    .await
    .expect("reparse after adding alias succeeds");
    assert_eq!(reparsed.source, first.source);
    let inserted = provisional_event_ids(&reparsed);
    assert_eq!(
        inserted.len(),
        1,
        "reparse must insert the previously skipped trade row: {:?}",
        reparsed.rows
    );

    let upload_retry_after_reparse = upload_report(
        &services,
        &fixture.principal(),
        &workbook,
        Some(fixture.account),
    )
    .await
    .expect("upload retry still returns first answer after reparse");
    assert_eq!(upload_retry_after_reparse, first);

    let reparsed_again = reparse_report(
        &services,
        &fixture.principal(),
        hash.as_str(),
        None,
        Some(fixture.account),
    )
    .await
    .expect("second reparse is idempotent");
    assert_inserted_rows_are_duplicates(&reparsed_again, &inserted);

    let reopened = SqliteStore::open_existing(&database).expect("reopen final");
    assert_eq!(table_count(&reopened, "source_documents"), 1);
    assert_eq!(
        key_count(&reopened, &format!("report:{}:row:%", hash.as_str())),
        1
    );
    assert_eq!(table_count(&reopened, "request_receipts"), 1);
}

#[tokio::test]
async fn upload_retry_replays_receipt_without_reading_directory() {
    let directory = TempDirectory::new("retry-without-directory");
    let database = directory.file("iaam.db");
    let fixture = Fixture::random();
    create_seeded_db(&database, &fixture);
    let services = services_at(&database, false);

    let first = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("first upload");

    {
        let store = SqliteStore::open_existing(&database).expect("reopen to break directory");
        store
            .connection()
            .execute("DROP TABLE instrument_aliases", [])
            .expect("drop aliases table");
    }

    let replayed = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(fixture.account),
    )
    .await
    .expect("receipt replay must not read instrument_aliases");
    assert_eq!(replayed, first);

    let conflict = upload_report(
        &services,
        &fixture.principal(),
        SYNTHETIC_REPORT,
        Some(AccountId::new_random()),
    )
    .await;
    assert!(
        matches!(conflict, Err(AppError::Conflict { .. })),
        "conflicting account must be refused without reading directory: {conflict:?}"
    );
}
