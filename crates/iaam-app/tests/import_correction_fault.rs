//! ADR 0042 points 1, 2 and 4 for import retractions (`correct_import`):
//! validation, reversal append and `Idempotency-Key` receipt commit in one
//! transaction. Killing the process mid-batch leaves nothing; killing after
//! commit and retrying with the same key returns the stored first response
//! without writing again; a plan invalidated by a concurrent write is refused
//! inside the transaction and writes nothing.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::ports::{AccountView, Clock, Principal, Scope};
use iaam_app::scenarios::accounts::{IdempotencyRequest, IdempotentResponse};
use iaam_app::scenarios::correction::{
    ImportCorrectionOutcome, ImportCorrectionRequest, ImportCorrectionTarget, ImportTarget,
    correct_import,
};
use iaam_app::storage::SqliteStore;
use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates};
use iaam_core::event::kind::EventKind;
use iaam_core::event::leg::Leg;
use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
use iaam_core::event::{Confidence, Event, Relation};
use iaam_core::ids::{AccountId, EventId, ImportId, OwnerId, PrincipalId, SourceId};
use iaam_core::money::{CurrencyCode, Money, PostedMinor};
use iaam_core::reconciliation::claim::{AssertionPeriod, BalancePoint, ControlClaim};
use iaam_ingest::dedup::IdentityScope;
use iaam_store::fault::{self, KillAt};
use time::macros::date;
use uuid::Uuid;

const OWNER_VARIABLE: &str = "IAAM_IMPORT_CORR_FAULT_OWNER";
const TOKEN_VARIABLE: &str = "IAAM_IMPORT_CORR_FAULT_TOKEN";
const ACCOUNT_VARIABLE: &str = "IAAM_IMPORT_CORR_FAULT_ACCOUNT";
const SCOPE_VARIABLE: &str = "IAAM_IMPORT_CORR_FAULT_SCOPE";
const LABEL_VARIABLE: &str = "IAAM_IMPORT_CORR_FAULT_LABEL";
const KEY_VARIABLE: &str = "IAAM_IMPORT_CORR_FAULT_KEY";
const HASH_VARIABLE: &str = "IAAM_IMPORT_CORR_FAULT_HASH";

struct FixedClock;

impl Clock for FixedClock {
    fn today(&self) -> time::Date {
        date!(2026 - 08 - 31)
    }
}

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "iaam-app-import-corr-fault-{label}-{}",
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

fn principal(owner: OwnerId, token_id: Uuid, scope: Scope) -> Principal {
    Principal {
        token_id,
        owner,
        scope,
    }
}

fn declared_target(owner: OwnerId, account: AccountId, label: &str) -> ImportTarget {
    ImportTarget::Named {
        source: SourceId::declared(owner, account, "file"),
        import: ImportId::declared(owner, account, "file", label),
    }
}

fn deposit(
    owner: OwnerId,
    account: AccountId,
    origin: (SourceId, ImportId),
    declared_by: PrincipalId,
    amount_minor: i64,
    idempotency_key: &str,
) -> Event {
    let (source, import) = origin;
    let money = Money::new(PostedMinor::new(amount_minor), CurrencyCode::Rub);
    Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::CashIn { amount: money },
        dates: EventDates::for_cash(CashPostedDate(date!(2026 - 08 - 05))),
        order: EffectiveOrder::new(date!(2026 - 08 - 05), 1),
        legs: vec![Leg::cash(account, money)],
        provenance: Provenance::new(
            source,
            RawHash::parse(&"d".repeat(64)).expect("invented hash"),
            ParserVersion("import-corr-fault/1".to_owned()),
        )
        .with_import(import)
        .with_declared_by(declared_by),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some(idempotency_key.to_owned()),
    }
}

async fn seed_two_row_import(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
    declared_by: Uuid,
    label: &str,
) -> (ImportTarget, Vec<Event>) {
    services
        .store
        .upsert_account(
            owner,
            AccountView {
                id: account,
                title: "Main".to_owned(),
                institution: Some("Invented Bank".to_owned()),
            },
        )
        .await
        .expect("seed account");
    let target = declared_target(owner, account, label);
    let ImportTarget::Named { source, import } = target else {
        unreachable!("named target");
    };
    let rows = vec![
        deposit(
            owner,
            account,
            (source, import),
            PrincipalId(declared_by),
            10_000,
            &format!("{label}-row-1"),
        ),
        deposit(
            owner,
            account,
            (source, import),
            PrincipalId(declared_by),
            20_000,
            &format!("{label}-row-2"),
        ),
    ];
    services
        .store
        .append_events(rows.clone(), IdentityScope::Source)
        .await
        .expect("seed import rows");
    (target, rows)
}

fn encode_outcome(outcome: &ImportCorrectionOutcome) -> Result<(u16, String), AppError> {
    let preview_accounts: Vec<serde_json::Value> = outcome
        .preview
        .accounts
        .iter()
        .map(|account| {
            let figures: Vec<serde_json::Value> = account
                .figures
                .iter()
                .map(|figure| {
                    serde_json::json!({
                        "currency": format!("{:?}", figure.currency),
                        "before": figure.before.amount().raw(),
                        "after": figure.after.amount().raw(),
                    })
                })
                .collect();
            serde_json::json!({
                "account": account.account.inner(),
                "facts": account.facts,
                "figures": figures,
            })
        })
        .collect();
    Ok((
        200,
        serde_json::json!({
            "source": outcome.source.inner(),
            "import": outcome.import.map(|id| id.inner()),
            "affected": outcome.affected,
            "already_reversed": outcome.already_reversed,
            "written": outcome.written,
            "dry_run": outcome.dry_run,
            "preview_accounts": preview_accounts,
        })
        .to_string(),
    ))
}

fn table_count(store: &SqliteStore, table: &str) -> i64 {
    store
        .connection()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count rows")
}

fn reversal_count(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event.relation, Relation::Reversal { .. }))
        .count()
}

struct ChildArgs {
    database: PathBuf,
    owner: OwnerId,
    token_id: Uuid,
    account: AccountId,
    scope: Scope,
    label: String,
    idempotency: Option<IdempotencyRequest>,
}

fn child_args() -> ChildArgs {
    let scope = match std::env::var(SCOPE_VARIABLE).expect("scope").as_str() {
        "owner" => Scope::Owner,
        "agent" => Scope::Agent,
        other => panic!("unexpected scope {other}"),
    };
    let key = std::env::var(KEY_VARIABLE).ok().filter(|v| !v.is_empty());
    let hash = std::env::var(HASH_VARIABLE).ok().filter(|v| !v.is_empty());
    let idempotency = key.map(|key| IdempotencyRequest {
        key,
        request_hash: hash.expect("hash required when key is set"),
    });
    ChildArgs {
        database: PathBuf::from(std::env::var_os(fault::DATABASE_VARIABLE).expect("database")),
        owner: OwnerId(Uuid::parse_str(&std::env::var(OWNER_VARIABLE).expect("owner")).unwrap()),
        token_id: Uuid::parse_str(&std::env::var(TOKEN_VARIABLE).expect("token")).unwrap(),
        account: AccountId(
            Uuid::parse_str(&std::env::var(ACCOUNT_VARIABLE).expect("account")).unwrap(),
        ),
        scope,
        label: std::env::var(LABEL_VARIABLE).expect("label"),
        idempotency,
    }
}

fn run_child(args: &ChildArgs) {
    let services = services_at(&args.database, false);
    let principal = principal(args.owner, args.token_id, args.scope);
    let target =
        ImportCorrectionTarget::Resolved(declared_target(args.owner, args.account, &args.label));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("child runtime");
    runtime.block_on(async {
        let _ = correct_import(
            &services,
            &principal,
            ImportCorrectionRequest {
                acknowledge_retraction: true,
                dry_run: false,
                target,
            },
            args.idempotency.clone(),
            encode_outcome,
        )
        .await;
    });
}

#[test]
fn killed_mid_batch_import_correction_child() {
    if !fault::arm_child_barrier() {
        return;
    }
    run_child(&child_args());
}

#[test]
fn killed_after_commit_import_correction_child() {
    if !fault::arm_child_barrier() {
        return;
    }
    run_child(&child_args());
}

struct KillSpec<'a> {
    child_test: &'a str,
    point: &'a str,
    after_write: Option<usize>,
    owner: OwnerId,
    token_id: Uuid,
    account: AccountId,
    scope: &'a str,
    label: &'a str,
    key: &'a str,
    hash: &'a str,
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
            (SCOPE_VARIABLE, OsStr::new(spec.scope)),
            (LABEL_VARIABLE, OsStr::new(spec.label)),
            (KEY_VARIABLE, OsStr::new(spec.key)),
            (HASH_VARIABLE, OsStr::new(spec.hash)),
        ],
    )
}

#[tokio::test]
async fn a_kill_mid_batch_leaves_no_reversals_or_receipt_and_the_retry_matches_a_clean_run() {
    let directory = TempDirectory::new("mid-batch");
    let database = directory.file("iaam.sqlite");
    let services = services_at(&database, true);
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let token_id = Uuid::new_v4();
    let label = "august-statement";
    let (target, _) = seed_two_row_import(&services, owner, account, token_id, label).await;

    let idempotency = IdempotencyRequest::from_canonical_json(
        "import-corr-mid-batch".to_owned(),
        br#"{"acknowledge_retraction":true,"dry_run":false,"label":"august-statement"}"#,
    );

    // Threshold 2: both reversal events have been written inside the transaction,
    // before COMMIT. A non-atomic implementation would leave reversals behind.
    let KillAt { store, child } = spawn_and_kill(
        &directory,
        &database,
        KillSpec {
            child_test: "killed_mid_batch_import_correction_child",
            point: fault::BEFORE_COMMIT,
            after_write: Some(2),
            owner,
            token_id,
            account,
            scope: "owner",
            label,
            key: &idempotency.key,
            hash: &idempotency.request_hash,
        },
    );
    assert!(
        child.marker.exists(),
        "the child was killed after writing both reversals, before COMMIT"
    );
    assert_eq!(
        table_count(&store, "request_receipts"),
        0,
        "no receipt survives a kill before COMMIT"
    );
    let reopened = {
        let adapter = Arc::new(SqliteAdapter::new(store));
        AppServices::new(
            adapter.clone(),
            adapter.clone(),
            adapter.clone(),
            adapter,
            Arc::new(FixedClock),
        )
    };
    let journal = reopened
        .store
        .load_events_through(owner, time::Date::MAX)
        .await
        .expect("reopened journal");
    assert_eq!(
        reversal_count(&journal),
        0,
        "no reversal survives a kill before COMMIT"
    );
    assert_eq!(journal.len(), 2, "only the two imported rows remain");

    let retried = correct_import(
        &reopened,
        &principal(owner, token_id, Scope::Owner),
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(idempotency.clone()),
        encode_outcome,
    )
    .await
    .expect("retry after kill before COMMIT succeeds");
    let IdempotentResponse::Executed(retried_outcome) = retried else {
        panic!("expected fresh execution after rollback, got {retried:?}");
    };
    assert_eq!(retried_outcome.affected, 2);
    assert_eq!(retried_outcome.already_reversed, 0);
    assert_eq!(retried_outcome.written, 2);

    let clean_db = directory.file("clean.sqlite");
    let clean_services = services_at(&clean_db, true);
    let (clean_target, _) =
        seed_two_row_import(&clean_services, owner, account, token_id, label).await;
    let clean = correct_import(
        &clean_services,
        &principal(owner, token_id, Scope::Owner),
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(clean_target),
        },
        Some(idempotency),
        encode_outcome,
    )
    .await
    .expect("clean run succeeds");
    let IdempotentResponse::Executed(clean_outcome) = clean else {
        panic!("expected executed clean outcome, got {clean:?}");
    };
    assert_eq!(
        retried_outcome, clean_outcome,
        "retry after pre-commit kill matches a clean run"
    );
}

#[tokio::test]
async fn a_kill_after_commit_keeps_reversals_and_receipt_and_the_identical_retry_returns_the_first_answer()
 {
    let directory = TempDirectory::new("after-commit");
    let database = directory.file("iaam.sqlite");
    let services = services_at(&database, true);
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let agent_token = Uuid::new_v4();
    let label = "agent-august";
    let (target, _) = seed_two_row_import(&services, owner, account, agent_token, label).await;

    let idempotency = IdempotencyRequest::from_canonical_json(
        "import-corr-after-commit".to_owned(),
        br#"{"acknowledge_retraction":true,"dry_run":false,"label":"agent-august"}"#,
    );

    let KillAt { store, child } = spawn_and_kill(
        &directory,
        &database,
        KillSpec {
            child_test: "killed_after_commit_import_correction_child",
            point: fault::AFTER_COMMIT,
            after_write: None,
            owner,
            token_id: agent_token,
            account,
            scope: "agent",
            label,
            key: &idempotency.key,
            hash: &idempotency.request_hash,
        },
    );
    assert!(
        child.marker.exists(),
        "the child was killed after COMMIT before returning the response"
    );
    assert_eq!(
        table_count(&store, "request_receipts"),
        2,
        "both the natural-key receipt and the Idempotency-Key receipt committed atomically with the reversals"
    );

    let reopened = {
        let adapter = Arc::new(SqliteAdapter::new(store));
        AppServices::new(
            adapter.clone(),
            adapter.clone(),
            adapter.clone(),
            adapter,
            Arc::new(FixedClock),
        )
    };
    let journal = reopened
        .store
        .load_events_through(owner, time::Date::MAX)
        .await
        .expect("reopened journal");
    assert_eq!(journal.len(), 4, "2 imported rows + 2 reversals committed");
    assert_eq!(reversal_count(&journal), 2);

    // Another agent token must NEVER read this agent's stored receipt, even
    // with the exact same Idempotency-Key and request body.
    let foreign_agent = Uuid::new_v4();
    let foreign_err = correct_import(
        &reopened,
        &principal(owner, foreign_agent, Scope::Agent),
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(idempotency.clone()),
        encode_outcome,
    )
    .await
    .expect_err("another agent token must not receive a stored receipt");
    assert!(
        matches!(foreign_err, AppError::Invalid { ref field, .. } if field == "source"),
        "expected Invalid(source) for foreign agent token, got {foreign_err:?}"
    );

    // Retry as the same agent: without receipt recognition, condition 3
    // ("rows are no longer effective") would refuse this with 422.
    let replayed = correct_import(
        &reopened,
        &principal(owner, agent_token, Scope::Agent),
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(idempotency.clone()),
        encode_outcome,
    )
    .await
    .expect("identical retry after commit returns stored first response");
    let IdempotentResponse::Replayed { status, body } = replayed else {
        panic!("expected replayed receipt, got {replayed:?}");
    };
    assert_eq!(status, 200);
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid JSON receipt");
    assert_eq!(parsed["affected"], 2);
    assert_eq!(parsed["already_reversed"], 0);
    assert_eq!(parsed["written"], 2);
    assert_eq!(parsed["dry_run"], false);
    assert_eq!(
        parsed["preview_accounts"][0]["figures"][0]["before"], 30_000,
        "replayed preview preserves the pre-retraction balance: {parsed}"
    );
    assert_eq!(
        parsed["preview_accounts"][0]["figures"][0]["after"], 0,
        "replayed preview preserves the post-retraction balance: {parsed}"
    );

    // Retrying WITHOUT Idempotency-Key as the same agent also replays the exact
    // first response by natural key (ADR 0042 point 4).
    let natural_replayed = correct_import(
        &reopened,
        &principal(owner, agent_token, Scope::Agent),
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        None,
        encode_outcome,
    )
    .await
    .expect("identical retry without Idempotency-Key replays by natural key");
    assert_eq!(
        natural_replayed,
        IdempotentResponse::Replayed {
            status: 200,
            body: body.clone(),
        }
    );

    // Reusing the same Idempotency-Key with acknowledge_retraction=false must
    // fail with 409 IdempotencyKeyReused (before acknowledge_retraction 422).
    let unacked_different = IdempotencyRequest::from_canonical_json(
        idempotency.key.clone(),
        br#"{"acknowledge_retraction":false,"dry_run":false,"label":"agent-august"}"#,
    );
    let unacked_err = correct_import(
        &reopened,
        &principal(owner, agent_token, Scope::Agent),
        ImportCorrectionRequest {
            acknowledge_retraction: false,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(unacked_different),
        encode_outcome,
    )
    .await
    .expect_err("reusing Idempotency-Key with acknowledge_retraction=false is 409");
    assert!(
        matches!(unacked_err, AppError::IdempotencyKeyReused { .. }),
        "expected IdempotencyKeyReused, got {unacked_err:?}"
    );

    assert_eq!(
        reopened
            .store
            .load_events_through(owner, time::Date::MAX)
            .await
            .expect("journal after replay")
            .len(),
        4,
        "replay writes nothing"
    );

    // Reusing the same key with a different canonical body is refused with
    // IdempotencyKeyReused and writes nothing.
    let different = IdempotencyRequest::from_canonical_json(
        idempotency.key.clone(),
        br#"{"acknowledge_retraction":true,"dry_run":false,"label":"other-month"}"#,
    );
    let err = correct_import(
        &reopened,
        &principal(owner, agent_token, Scope::Agent),
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(different),
        encode_outcome,
    )
    .await
    .expect_err("reusing Idempotency-Key with a different body is refused");
    assert!(
        matches!(err, AppError::IdempotencyKeyReused { .. }),
        "expected IdempotencyKeyReused, got {err:?}"
    );
    assert_eq!(
        reopened
            .store
            .load_events_through(owner, time::Date::MAX)
            .await
            .expect("journal after conflict")
            .len(),
        4,
        "refused conflict writes nothing"
    );
}

#[tokio::test]
async fn a_stale_plan_invalidated_by_concurrent_writes_is_refused_inside_the_transaction() {
    // Case A: Agent previews a 2-row import, then a concurrent control
    // assertion is recorded covering those rows before the retraction executes.
    {
        let directory = TempDirectory::new("stale-assertion");
        let database = directory.file("iaam.sqlite");
        let services = services_at(&database, true);
        let owner = OwnerId::new_random();
        let account = AccountId::new_random();
        let agent_token = Uuid::new_v4();
        let (target, _) =
            seed_two_row_import(&services, owner, account, agent_token, "stale-assert").await;

        let preview = correct_import(
            &services,
            &principal(owner, agent_token, Scope::Agent),
            ImportCorrectionRequest {
                acknowledge_retraction: false,
                dry_run: true,
                target: ImportCorrectionTarget::Resolved(target),
            },
            None,
            encode_outcome,
        )
        .await
        .expect("dry_run succeeds before concurrent assertion");
        let IdempotentResponse::Executed(preview_outcome) = preview else {
            panic!("expected executed preview");
        };
        assert_eq!(preview_outcome.affected, 2);

        // Concurrent write: owner records a control assertion covering 2026-08-01..=2026-08-31.
        let assertion = Event {
            id: EventId::new_random(),
            owner,
            account,
            kind: EventKind::ControlAssertion {
                period: AssertionPeriod::between(date!(2026 - 08 - 01), date!(2026 - 08 - 31))
                    .expect("valid period"),
                claim: ControlClaim::CashBalance {
                    currency: CurrencyCode::Rub,
                    amount: PostedMinor::new(30_000),
                    at: BalancePoint::Closing,
                },
            },
            dates: EventDates::for_cash(CashPostedDate(date!(2026 - 08 - 31))),
            order: EffectiveOrder::new(date!(2026 - 08 - 31), 1),
            legs: Vec::new(),
            provenance: Provenance::new(
                SourceId::declared(owner, account, "manual"),
                RawHash::parse(&"b".repeat(64)).expect("hash"),
                ParserVersion("test/1".to_owned()),
            ),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: Some("concurrent-assertion".to_owned()),
        };
        services
            .store
            .append_events(vec![assertion], IdentityScope::Source)
            .await
            .expect("append concurrent assertion");

        let idempotency = IdempotencyRequest::from_canonical_json(
            "stale-assertion-key".to_owned(),
            br#"{"acknowledge_retraction":true,"dry_run":false,"label":"stale-assert"}"#,
        );
        let refused = correct_import(
            &services,
            &principal(owner, agent_token, Scope::Agent),
            ImportCorrectionRequest {
                acknowledge_retraction: true,
                dry_run: false,
                target: ImportCorrectionTarget::Resolved(target),
            },
            Some(idempotency),
            encode_outcome,
        )
        .await
        .expect_err("stale plan is refused inside the transaction");
        assert!(
            matches!(refused, AppError::Invalid { ref field, .. } if field == "source"),
            "expected Invalid(source), got {refused:?}"
        );

        let journal = services
            .store
            .load_events_through(owner, time::Date::MAX)
            .await
            .expect("journal after refusal");
        assert_eq!(reversal_count(&journal), 0, "refusal writes no reversals");
        let store = SqliteStore::open_existing(&database).expect("reopen store");
        assert_eq!(
            table_count(&store, "request_receipts"),
            0,
            "refused request stores no receipt"
        );
    }

    // Case B: Owner previews a 2-row import, then a concurrent write occupies
    // the second row's reversal idempotency key with an unrelated fact. Inside
    // the transaction, neither row is reversed and no receipt is stored.
    {
        let directory = TempDirectory::new("stale-occupied-key");
        let database = directory.file("iaam.sqlite");
        let services = services_at(&database, true);
        let owner = OwnerId::new_random();
        let account = AccountId::new_random();
        let owner_token = Uuid::new_v4();
        let (target, rows) =
            seed_two_row_import(&services, owner, account, owner_token, "stale-key").await;

        let occupied_key = format!("correction/reversal/{}", rows[1].id.inner());
        let collider = deposit(
            owner,
            account,
            (
                SourceId::declared(owner, account, "manual"),
                ImportId::new_random(),
            ),
            PrincipalId(owner_token),
            500,
            &occupied_key,
        );
        services
            .store
            .append_events(vec![collider], IdentityScope::Source)
            .await
            .expect("append colliding event");

        let idempotency = IdempotencyRequest::from_canonical_json(
            "stale-occupied-key".to_owned(),
            br#"{"acknowledge_retraction":true,"dry_run":false,"label":"stale-key"}"#,
        );
        let refused = correct_import(
            &services,
            &principal(owner, owner_token, Scope::Owner),
            ImportCorrectionRequest {
                acknowledge_retraction: true,
                dry_run: false,
                target: ImportCorrectionTarget::Resolved(target),
            },
            Some(idempotency),
            encode_outcome,
        )
        .await
        .expect_err("occupied reversal key refuses the entire import retraction");
        assert!(
            matches!(refused, AppError::Conflict { .. }),
            "expected Conflict, got {refused:?}"
        );

        let journal = services
            .store
            .load_events_through(owner, time::Date::MAX)
            .await
            .expect("journal after conflict");
        assert_eq!(
            reversal_count(&journal),
            0,
            "neither the first nor the second row is reversed"
        );
        let store = SqliteStore::open_existing(&database).expect("reopen store");
        assert_eq!(
            table_count(&store, "request_receipts"),
            0,
            "refused request stores no receipt"
        );
    }
}

#[tokio::test]
async fn dry_run_writes_no_receipt_and_reusing_committed_key_for_dry_run_is_refused() {
    let directory = TempDirectory::new("dry-run-receipt");
    let database = directory.file("iaam.sqlite");
    let services = services_at(&database, true);
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let owner_token = Uuid::new_v4();
    let (target, _) = seed_two_row_import(&services, owner, account, owner_token, "dry-run").await;

    let dry_idempotency = IdempotencyRequest::from_canonical_json(
        "shared-key".to_owned(),
        br#"{"acknowledge_retraction":false,"dry_run":true,"label":"dry-run"}"#,
    );
    let real_idempotency = IdempotencyRequest::from_canonical_json(
        "shared-key".to_owned(),
        br#"{"acknowledge_retraction":true,"dry_run":false,"label":"dry-run"}"#,
    );

    let preview = correct_import(
        &services,
        &principal(owner, owner_token, Scope::Owner),
        ImportCorrectionRequest {
            acknowledge_retraction: false,
            dry_run: true,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(dry_idempotency.clone()),
        encode_outcome,
    )
    .await
    .expect("dry_run succeeds");
    assert!(matches!(preview, IdempotentResponse::Executed(o) if o.dry_run && o.written == 0));

    let store = SqliteStore::open_existing(&database).expect("reopen store");
    assert_eq!(
        table_count(&store, "request_receipts"),
        0,
        "dry_run must not write a receipt"
    );

    let committed = correct_import(
        &services,
        &principal(owner, owner_token, Scope::Owner),
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(real_idempotency),
        encode_outcome,
    )
    .await
    .expect("real run with same key succeeds after dry_run");
    assert!(matches!(committed, IdempotentResponse::Executed(o) if !o.dry_run && o.written == 2));
    assert_eq!(table_count(&store, "request_receipts"), 2);

    // An agent must NOT receive the owner's stored receipt even with the same
    // Idempotency-Key and body.
    let agent_err = correct_import(
        &services,
        &principal(owner, Uuid::new_v4(), Scope::Agent),
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(IdempotencyRequest::from_canonical_json(
            "shared-key".to_owned(),
            br#"{"acknowledge_retraction":true,"dry_run":false,"label":"dry-run"}"#,
        )),
        encode_outcome,
    )
    .await
    .expect_err("agent cannot read owner's stored receipt");
    assert!(
        matches!(agent_err, AppError::Invalid { ref field, .. } if field == "source"),
        "expected Invalid(source), got {agent_err:?}"
    );

    let reused = correct_import(
        &services,
        &principal(owner, owner_token, Scope::Owner),
        ImportCorrectionRequest {
            acknowledge_retraction: false,
            dry_run: true,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(dry_idempotency),
        encode_outcome,
    )
    .await
    .expect_err("reusing a committed key with dry_run=true is refused");
    assert!(
        matches!(reused, AppError::IdempotencyKeyReused { .. }),
        "expected IdempotencyKeyReused, got {reused:?}"
    );
}

#[tokio::test]
async fn a_kill_after_commit_without_idempotency_key_replays_by_natural_key() {
    let directory = TempDirectory::new("after-commit-natural");
    let database = directory.file("iaam.sqlite");
    let services = services_at(&database, true);
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let owner_token = Uuid::new_v4();
    let label = "natural-august";
    let (target, _) = seed_two_row_import(&services, owner, account, owner_token, label).await;

    let KillAt { store, child } = spawn_and_kill(
        &directory,
        &database,
        KillSpec {
            child_test: "killed_after_commit_import_correction_child",
            point: fault::AFTER_COMMIT,
            after_write: None,
            owner,
            token_id: owner_token,
            account,
            scope: "owner",
            label,
            key: "",
            hash: "",
        },
    );
    assert!(
        child.marker.exists(),
        "the child was killed after COMMIT before returning the response"
    );
    assert_eq!(
        table_count(&store, "request_receipts"),
        1,
        "natural-key receipt committed atomically with the reversals"
    );

    let reopened = {
        let adapter = Arc::new(SqliteAdapter::new(store));
        AppServices::new(
            adapter.clone(),
            adapter.clone(),
            adapter.clone(),
            adapter,
            Arc::new(FixedClock),
        )
    };
    let replayed = correct_import(
        &reopened,
        &principal(owner, owner_token, Scope::Owner),
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        None,
        encode_outcome,
    )
    .await
    .expect("identical retry without Idempotency-Key returns first response");
    let IdempotentResponse::Replayed { status, body } = replayed else {
        panic!("expected replayed natural-key receipt, got {replayed:?}");
    };
    assert_eq!(status, 200);
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid JSON receipt");
    assert_eq!(parsed["affected"], 2);
    assert_eq!(parsed["already_reversed"], 0);
    assert_eq!(parsed["written"], 2);
    assert_eq!(
        parsed["preview_accounts"][0]["figures"][0]["before"],
        30_000
    );
    assert_eq!(parsed["preview_accounts"][0]["figures"][0]["after"], 0);

    // An agent must not receive the owner's natural-key receipt either.
    let agent_err = correct_import(
        &reopened,
        &principal(owner, Uuid::new_v4(), Scope::Agent),
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        None,
        encode_outcome,
    )
    .await
    .expect_err("agent cannot replay owner's natural-key receipt");
    assert!(
        matches!(agent_err, AppError::Invalid { ref field, .. } if field == "source"),
        "expected Invalid(source), got {agent_err:?}"
    );
}

#[tokio::test]
async fn declared_account_is_resolved_inside_the_transaction_not_before_it() {
    let directory = TempDirectory::new("stale-declared-account");
    let database = directory.file("iaam.sqlite");
    let services = services_at(&database, true);
    let owner = OwnerId::new_random();
    let account_a = AccountId::new_random();
    let account_b = AccountId::new_random();
    let owner_token = Uuid::new_v4();
    let label = "stale-alias";

    let (_target_a, _) = seed_two_row_import(&services, owner, account_a, owner_token, label).await;
    services
        .store
        .upsert_account(
            owner,
            AccountView {
                id: account_b,
                title: "Secondary".to_owned(),
                institution: Some("Invented Bank".to_owned()),
            },
        )
        .await
        .expect("seed second account");

    // Hold a concurrent write transaction on a second SQLite connection that
    // moves the title "Main" from account_a to account_b. In WAL mode, any
    // pre-transaction directory SELECT would read the old snapshot ("Main" ->
    // account_a) and then wait on BEGIN IMMEDIATE, retracting account_a's rows
    // after the rename committed. Resolving inside the transaction waits on
    // BEGIN IMMEDIATE first and observes the post-commit binding ("Main" ->
    // account_b).
    let writer = SqliteStore::open_existing(&database).expect("second writer connection");
    writer
        .connection()
        .execute_batch(&format!(
            "BEGIN IMMEDIATE;
             UPDATE accounts SET title = 'Archived' WHERE id = '{}';
             UPDATE accounts SET title = 'Main' WHERE id = '{}';",
            account_a.inner(),
            account_b.inner(),
        ))
        .expect("begin concurrent account rename");

    let services = Arc::new(services);
    let services_for_call = Arc::clone(&services);
    let call_handle = tokio::spawn(async move {
        correct_import(
            &services_for_call,
            &principal(owner, owner_token, Scope::Owner),
            ImportCorrectionRequest {
                acknowledge_retraction: true,
                dry_run: false,
                target: ImportCorrectionTarget::Declared {
                    account: "Main".to_owned(),
                    channel: "file".to_owned(),
                    label: Some(label.to_owned()),
                },
            },
            None,
            encode_outcome,
        )
        .await
    });

    // Give the spawned call enough time to reach BEGIN IMMEDIATE (and, in a
    // broken implementation that reads the directory outside the transaction,
    // to finish reading the stale "Main" -> account_a binding).
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    writer
        .connection()
        .execute_batch("COMMIT;")
        .expect("commit concurrent account rename");

    let response = call_handle
        .await
        .expect("join correct_import")
        .expect("correct_import succeeds against post-commit binding");
    let IdempotentResponse::Executed(outcome) = response else {
        panic!("expected fresh execution against account_b, got {response:?}");
    };
    assert_eq!(
        outcome.source,
        SourceId::declared(owner, account_b, "file"),
        "declared account must resolve inside the transaction to account_b"
    );
    assert_eq!(outcome.written, 0, "account_b has no rows to retract");
    assert_eq!(outcome.affected, 0);

    let journal = services
        .store
        .load_events_through(owner, time::Date::MAX)
        .await
        .expect("journal after concurrent rename");
    assert_eq!(
        reversal_count(&journal),
        0,
        "account_a's rows must remain untouched after 'Main' was reassigned"
    );
}

#[tokio::test]
async fn declared_channel_and_label_validation_rejects_blank_and_overlong_values() {
    let directory = TempDirectory::new("declared-validation");
    let database = directory.file("iaam.sqlite");
    let services = services_at(&database, true);
    let owner = OwnerId::new_random();
    let owner_token = Uuid::new_v4();
    let caller = principal(owner, owner_token, Scope::Owner);

    for bad_channel in ["   ".to_owned(), "c".repeat(33)] {
        let err = correct_import(
            &services,
            &caller,
            ImportCorrectionRequest {
                acknowledge_retraction: true,
                dry_run: false,
                target: ImportCorrectionTarget::Declared {
                    account: "Main".to_owned(),
                    channel: bad_channel,
                    label: None,
                },
            },
            None,
            encode_outcome,
        )
        .await
        .expect_err("blank or overlong channel must be rejected");
        assert!(
            matches!(err, AppError::Invalid { ref field, .. } if field == "source.channel"),
            "expected Invalid(source.channel), got {err:?}"
        );
    }

    for bad_label in ["   ".to_owned(), "l".repeat(129)] {
        let err = correct_import(
            &services,
            &caller,
            ImportCorrectionRequest {
                acknowledge_retraction: true,
                dry_run: false,
                target: ImportCorrectionTarget::Declared {
                    account: "Main".to_owned(),
                    channel: "file".to_owned(),
                    label: Some(bad_label),
                },
            },
            None,
            encode_outcome,
        )
        .await
        .expect_err("blank or overlong label must be rejected");
        assert!(
            matches!(err, AppError::Invalid { ref field, .. } if field == "source.label"),
            "expected Invalid(source.label), got {err:?}"
        );
    }
}

#[tokio::test]
async fn natural_key_replay_with_fresh_idempotency_key_records_the_new_key() {
    let directory = TempDirectory::new("natural-replay-fresh-key");
    let database = directory.file("iaam.sqlite");
    let services = services_at(&database, true);
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let owner_token = Uuid::new_v4();
    let caller = principal(owner, owner_token, Scope::Owner);
    let (target, _) =
        seed_two_row_import(&services, owner, account, owner_token, "fresh-key").await;

    // First retraction commits without an Idempotency-Key, storing only the
    // natural-key receipt.
    let first = correct_import(
        &services,
        &caller,
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        None,
        encode_outcome,
    )
    .await
    .expect("initial retraction succeeds");
    assert!(matches!(first, IdempotentResponse::Executed(o) if o.written == 2));

    let store = SqliteStore::open_existing(&database).expect("reopen store");
    assert_eq!(table_count(&store, "request_receipts"), 1);

    // Retrying the same retraction with a fresh Idempotency-Key hits the
    // natural-key receipt and records the replayed answer under the new key.
    let retry_key = IdempotencyRequest::from_canonical_json(
        "late-retry-key".to_owned(),
        br#"{"acknowledge_retraction":true,"dry_run":false,"label":"fresh-key"}"#,
    );
    let replayed = correct_import(
        &services,
        &caller,
        ImportCorrectionRequest {
            acknowledge_retraction: true,
            dry_run: false,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(retry_key),
        encode_outcome,
    )
    .await
    .expect("retry with fresh key replays via natural key");
    let IdempotentResponse::Replayed { status, body } = replayed else {
        panic!("expected replayed natural-key receipt, got {replayed:?}");
    };
    assert_eq!(status, 200);
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid JSON receipt");
    assert_eq!(parsed["affected"], 2);
    assert_eq!(parsed["already_reversed"], 0);
    assert_eq!(parsed["written"], 2);
    assert_eq!(
        table_count(&store, "request_receipts"),
        2,
        "natural-key replay with a fresh Idempotency-Key must persist the new key's receipt"
    );

    // Reusing that newly recorded key with a different body is now rejected.
    let reused = correct_import(
        &services,
        &caller,
        ImportCorrectionRequest {
            acknowledge_retraction: false,
            dry_run: true,
            target: ImportCorrectionTarget::Resolved(target),
        },
        Some(IdempotencyRequest::from_canonical_json(
            "late-retry-key".to_owned(),
            br#"{"acknowledge_retraction":false,"dry_run":true,"label":"fresh-key"}"#,
        )),
        encode_outcome,
    )
    .await
    .expect_err("reusing the recorded key with a different body must fail");
    assert!(
        matches!(reused, AppError::IdempotencyKeyReused { .. }),
        "expected IdempotencyKeyReused, got {reused:?}"
    );
}
