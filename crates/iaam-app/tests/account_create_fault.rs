//! ADR 0042 points 1 and 4 for account creation: the account, its
//! `decision_history` entry and its `Idempotency-Key` receipt are one
//! transaction. Killing the process between any two writes leaves nothing;
//! killing after commit and retrying with the same key returns the stored
//! first response without creating a duplicate account or decision.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::ports::{AccountCreated, AccountDetailView, Clock, Principal, Scope};
use iaam_app::scenarios::accounts::{
    BatchAccountInput, BatchAccountOutcome, CreatedAccountOutcome, IdempotencyRequest,
    IdempotentResponse, create_account, create_accounts_batch,
};
use iaam_app::storage::SqliteStore;
use iaam_core::ids::{AccountId, OwnerId, PrincipalId};
use iaam_store::fault::{self, KillAt};
use time::macros::date;
use uuid::Uuid;

const OWNER_VARIABLE: &str = "IAAM_ACCOUNT_FAULT_OWNER";
const TOKEN_VARIABLE: &str = "IAAM_ACCOUNT_FAULT_TOKEN";
const KEY_VARIABLE: &str = "IAAM_ACCOUNT_FAULT_KEY";
const HASH_VARIABLE: &str = "IAAM_ACCOUNT_FAULT_HASH";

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
            "iaam-app-account-create-fault-{label}-{}",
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

fn account_view(
    title: &str,
    token_id: Uuid,
    provider_account_id: Option<&str>,
) -> AccountDetailView {
    AccountDetailView {
        id: AccountId::new_random(),
        title: title.to_owned(),
        institution: Some("Invented Bank".to_owned()),
        provider: provider_account_id.map(|_| "invented-bank".to_owned()),
        provider_account_id: provider_account_id.map(str::to_owned),
        cash_class: None,
        negative_balance_expectation: None,
        aliases: Vec::new(),
        declared_by: Some(PrincipalId(token_id)),
    }
}

fn encode_single(outcome: &CreatedAccountOutcome) -> Result<(u16, String), AppError> {
    let (status, account) = match &outcome.created {
        AccountCreated::Created(account) => (201, account),
        AccountCreated::Existing(account) => (200, account),
    };
    Ok((
        status,
        serde_json::json!({
            "id": account.id.inner(),
            "title": account.title,
            "retracted": outcome.retracted,
        })
        .to_string(),
    ))
}

fn encode_batch(outcomes: &[BatchAccountOutcome<String>]) -> Result<(u16, String), AppError> {
    let rows: Vec<serde_json::Value> = outcomes
        .iter()
        .map(|outcome| match outcome {
            BatchAccountOutcome::Accepted {
                row,
                created,
                retracted,
            } => serde_json::json!({
                "row": row,
                "outcome": if matches!(created, AccountCreated::Created(_)) {
                    "created"
                } else {
                    "existing"
                },
                "id": created.account().id.inner(),
                "retracted": retracted,
            }),
            BatchAccountOutcome::Rejected { row, rejection } => serde_json::json!({
                "row": row,
                "outcome": "rejected",
                "error": rejection,
            }),
        })
        .collect();
    Ok((200, serde_json::Value::Array(rows).to_string()))
}

fn table_count(store: &SqliteStore, table: &str) -> i64 {
    store
        .connection()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count rows")
}

struct ChildArgs {
    database: PathBuf,
    owner: OwnerId,
    token_id: Uuid,
    key: String,
    hash: String,
}

fn child_args() -> ChildArgs {
    ChildArgs {
        database: PathBuf::from(std::env::var_os(fault::DATABASE_VARIABLE).expect("database")),
        owner: OwnerId(Uuid::parse_str(&std::env::var(OWNER_VARIABLE).expect("owner")).unwrap()),
        token_id: Uuid::parse_str(&std::env::var(TOKEN_VARIABLE).expect("token")).unwrap(),
        key: std::env::var(KEY_VARIABLE).expect("key"),
        hash: std::env::var(HASH_VARIABLE).expect("hash"),
    }
}

fn run_child_single(args: &ChildArgs) {
    let services = services_at(&args.database, false);
    let principal = principal(args.owner, args.token_id);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("child runtime");
    runtime.block_on(async {
        let _ = create_account(
            &services,
            &principal,
            account_view("Main", args.token_id, None),
            Some(IdempotencyRequest {
                key: args.key.clone(),
                request_hash: args.hash.clone(),
            }),
            encode_single,
        )
        .await;
    });
}

fn run_child_batch(args: &ChildArgs) {
    let services = services_at(&args.database, false);
    let principal = principal(args.owner, args.token_id);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("child runtime");
    runtime.block_on(async {
        let _ = create_accounts_batch(
            &services,
            &principal,
            vec![
                BatchAccountInput::Valid(account_view("One", args.token_id, None)),
                BatchAccountInput::Rejected("missing provider_account_id".to_owned()),
                BatchAccountInput::Valid(account_view("Three", args.token_id, None)),
            ],
            Some(IdempotencyRequest {
                key: args.key.clone(),
                request_hash: args.hash.clone(),
            }),
            encode_batch,
        )
        .await;
    });
}

#[test]
fn killed_single_create_child() {
    if !fault::arm_child_barrier() {
        return;
    }
    run_child_single(&child_args());
}

#[test]
fn killed_batch_create_child() {
    if !fault::arm_child_barrier() {
        return;
    }
    run_child_batch(&child_args());
}

struct KillSpec<'a> {
    child_test: &'a str,
    point: &'a str,
    after_write: Option<usize>,
    owner: OwnerId,
    token_id: Uuid,
    key: &'a str,
    hash: &'a str,
}

fn spawn_and_kill(directory: &TempDirectory, database: &Path, spec: KillSpec<'_>) -> KillAt {
    let owner_text = spec.owner.inner().to_string();
    let token_text = spec.token_id.to_string();
    let marker = directory.file("marker");
    fault::kill_at(
        spec.child_test,
        spec.point,
        spec.after_write,
        &marker,
        database,
        &[
            (OWNER_VARIABLE, OsStr::new(&owner_text)),
            (TOKEN_VARIABLE, OsStr::new(&token_text)),
            (KEY_VARIABLE, OsStr::new(spec.key)),
            (HASH_VARIABLE, OsStr::new(spec.hash)),
        ],
    )
}

#[tokio::test]
async fn killed_between_account_and_decision_leaves_neither() {
    let directory = TempDirectory::new("between-account-and-decision");
    let database = directory.file("iaam.db");
    let owner = OwnerId::new_random();
    let token_id = Uuid::new_v4();
    let key = "retry-key-1";
    let hash = IdempotencyRequest::from_canonical_json(key.to_owned(), br#"{"title":"Main"}"#)
        .request_hash;
    drop(services_at(&database, true));

    // Write 1 = accounts insert, write 2 = decision_history insert, write 3 = receipt insert.
    let killed = spawn_and_kill(
        &directory,
        &database,
        KillSpec {
            child_test: "killed_single_create_child",
            point: fault::BEFORE_COMMIT,
            after_write: Some(1),
            owner,
            token_id,
            key,
            hash: &hash,
        },
    );
    assert_eq!(table_count(&killed.store, "accounts"), 0);
    assert_eq!(table_count(&killed.store, "decision_history"), 0);
    assert_eq!(table_count(&killed.store, "request_receipts"), 0);
    drop(killed);

    let services = services_at(&database, false);
    let outcome = create_account(
        &services,
        &principal(owner, token_id),
        account_view("Main", token_id, None),
        Some(IdempotencyRequest {
            key: key.to_owned(),
            request_hash: hash,
        }),
        encode_single,
    )
    .await
    .expect("retry after kill succeeds");
    assert!(matches!(
        outcome,
        IdempotentResponse::Executed(CreatedAccountOutcome {
            created: AccountCreated::Created(_),
            retracted: false,
        })
    ));

    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(table_count(&reopened, "accounts"), 1);
    assert_eq!(table_count(&reopened, "decision_history"), 1);
    assert_eq!(table_count(&reopened, "request_receipts"), 1);
}

#[tokio::test]
async fn killed_between_decision_and_receipt_leaves_none() {
    let directory = TempDirectory::new("between-decision-and-receipt");
    let database = directory.file("iaam.db");
    let owner = OwnerId::new_random();
    let token_id = Uuid::new_v4();
    let key = "retry-key-2";
    let hash = IdempotencyRequest::from_canonical_json(key.to_owned(), br#"{"title":"Main"}"#)
        .request_hash;
    drop(services_at(&database, true));

    let killed = spawn_and_kill(
        &directory,
        &database,
        KillSpec {
            child_test: "killed_single_create_child",
            point: fault::BEFORE_COMMIT,
            after_write: Some(2),
            owner,
            token_id,
            key,
            hash: &hash,
        },
    );
    assert_eq!(table_count(&killed.store, "accounts"), 0);
    assert_eq!(table_count(&killed.store, "decision_history"), 0);
    assert_eq!(table_count(&killed.store, "request_receipts"), 0);
}

#[tokio::test]
async fn killed_after_commit_and_retried_returns_first_response_without_duplicate() {
    let directory = TempDirectory::new("after-commit-retry");
    let database = directory.file("iaam.db");
    let owner = OwnerId::new_random();
    let token_id = Uuid::new_v4();
    let key = "retry-key-3";
    let hash = IdempotencyRequest::from_canonical_json(key.to_owned(), br#"{"title":"Main"}"#)
        .request_hash;
    drop(services_at(&database, true));

    let killed = spawn_and_kill(
        &directory,
        &database,
        KillSpec {
            child_test: "killed_single_create_child",
            point: fault::AFTER_COMMIT,
            after_write: None,
            owner,
            token_id,
            key,
            hash: &hash,
        },
    );
    assert_eq!(table_count(&killed.store, "accounts"), 1);
    assert_eq!(table_count(&killed.store, "decision_history"), 1);
    assert_eq!(table_count(&killed.store, "request_receipts"), 1);
    let stored_id: String = killed
        .store
        .connection()
        .query_row("SELECT id FROM accounts", [], |row| row.get(0))
        .expect("read stored account id");
    drop(killed);

    let services = services_at(&database, false);
    let replayed = create_account(
        &services,
        &principal(owner, token_id),
        account_view("Main", token_id, None),
        Some(IdempotencyRequest {
            key: key.to_owned(),
            request_hash: hash,
        }),
        encode_single,
    )
    .await
    .expect("retry after commit replays stored answer");
    match replayed {
        IdempotentResponse::Replayed { status, body } => {
            assert_eq!(status, 201);
            let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid json");
            assert_eq!(parsed["id"], stored_id);
        }
        IdempotentResponse::Executed(_) => panic!("retry must replay the stored receipt"),
    }

    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(table_count(&reopened, "accounts"), 1);
    assert_eq!(table_count(&reopened, "decision_history"), 1);
    assert_eq!(table_count(&reopened, "request_receipts"), 1);
}

#[tokio::test]
async fn batch_killed_mid_batch_leaves_no_accounts_decisions_or_receipt() {
    let directory = TempDirectory::new("batch-mid-kill");
    let database = directory.file("iaam.db");
    let owner = OwnerId::new_random();
    let token_id = Uuid::new_v4();
    let key = "batch-key-1";
    let hash =
        IdempotencyRequest::from_canonical_json(key.to_owned(), br#"{"accounts":[]}"#).request_hash;
    drop(services_at(&database, true));

    // Write 1 = row 1 account, write 2 = row 1 decision, write 3 = row 3 account.
    let killed = spawn_and_kill(
        &directory,
        &database,
        KillSpec {
            child_test: "killed_batch_create_child",
            point: fault::BEFORE_COMMIT,
            after_write: Some(3),
            owner,
            token_id,
            key,
            hash: &hash,
        },
    );
    assert_eq!(table_count(&killed.store, "accounts"), 0);
    assert_eq!(table_count(&killed.store, "decision_history"), 0);
    assert_eq!(table_count(&killed.store, "request_receipts"), 0);
}

#[tokio::test]
async fn batch_store_failure_rolls_back_the_whole_batch() {
    let directory = TempDirectory::new("batch-store-failure");
    let database = directory.file("iaam.db");
    let owner = OwnerId::new_random();
    let token_id = Uuid::new_v4();
    let store = SqliteStore::open(&database).expect("create database");
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_second_decision
             BEFORE INSERT ON decision_history
             WHEN (SELECT COUNT(*) FROM decision_history) >= 1
             BEGIN
                 SELECT RAISE(ABORT, 'simulated decision failure');
             END;",
        )
        .expect("install trigger");
    drop(store);

    let services = services_at(&database, false);
    let error = create_accounts_batch(
        &services,
        &principal(owner, token_id),
        vec![
            BatchAccountInput::Valid(account_view("One", token_id, None)),
            BatchAccountInput::Valid(account_view("Two", token_id, None)),
        ],
        Some(IdempotencyRequest::from_canonical_json(
            "batch-fail".to_owned(),
            br#"{"accounts":[{"title":"One"},{"title":"Two"}]}"#,
        )),
        encode_batch,
    )
    .await
    .expect_err("store failure must fail the whole batch");
    assert!(matches!(error, AppError::Store(_)), "{error}");

    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(table_count(&reopened, "accounts"), 0);
    assert_eq!(table_count(&reopened, "decision_history"), 0);
    assert_eq!(table_count(&reopened, "request_receipts"), 0);
}

#[tokio::test]
async fn idempotency_key_reused_with_different_hash_is_refused_without_writing() {
    let directory = TempDirectory::new("key-reused");
    let database = directory.file("iaam.db");
    let owner = OwnerId::new_random();
    let token_id = Uuid::new_v4();
    let services = services_at(&database, true);
    let p = principal(owner, token_id);

    let first = create_account(
        &services,
        &p,
        account_view("One", token_id, None),
        Some(IdempotencyRequest::from_canonical_json(
            "k-1".to_owned(),
            br#"{"title":"One"}"#,
        )),
        encode_single,
    )
    .await
    .expect("first create");
    assert!(matches!(first, IdempotentResponse::Executed(_)));

    let conflict = create_account(
        &services,
        &p,
        account_view("Two", token_id, None),
        Some(IdempotencyRequest::from_canonical_json(
            "k-1".to_owned(),
            br#"{"title":"Two"}"#,
        )),
        encode_single,
    )
    .await
    .expect_err("different body must fail");
    assert!(
        matches!(conflict, AppError::IdempotencyKeyReused { .. }),
        "{conflict}"
    );

    let reopened = SqliteStore::open_existing(&database).expect("reopen");
    assert_eq!(table_count(&reopened, "accounts"), 1);
    assert_eq!(table_count(&reopened, "decision_history"), 1);
    assert_eq!(table_count(&reopened, "request_receipts"), 1);
}
