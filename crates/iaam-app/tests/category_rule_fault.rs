//! ADR 0042 point 1 for category rules: creating, amending (`replaces`) or
//! retiring a category rule and rebuilding `event_category_assignments` run in
//! one `Store::transact`. Killing the process between the rule write and the
//! projection rebuild leaves neither visible; killing after commit leaves both
//! visible; retrying after a kill converges without duplicates.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::ports::{AccountView, Clock, Principal, Scope};
use iaam_app::scenarios::categories::{
    CategoryRuleInput, create_category, create_category_rule, create_group, retire_category_rule,
};
use iaam_app::storage::SqliteStore;
use iaam_core::category::{CategoryInterval, CategoryMatcher};
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{AccountId, CategoryId, CategoryRuleId, EventId, OwnerId, SourceId};
use iaam_core::money::CurrencyCode;
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::operation::{OperationDates, OperationKind, PARSER_VERSION};
use iaam_ingest::{SubmittedOperation, normalize};
use iaam_store::fault::{self, KillAt};
use time::Date;
use time::macros::date;
use uuid::Uuid;

const OWNER_VARIABLE: &str = "IAAM_CATEGORY_FAULT_OWNER";
const TOKEN_VARIABLE: &str = "IAAM_CATEGORY_FAULT_TOKEN";
const CATEGORY_VARIABLE: &str = "IAAM_CATEGORY_FAULT_CATEGORY";
const REPLACES_VARIABLE: &str = "IAAM_CATEGORY_FAULT_REPLACES";
const RETIRE_RULE_VARIABLE: &str = "IAAM_CATEGORY_FAULT_RETIRE_RULE";

struct FixedClock;

impl Clock for FixedClock {
    fn today(&self) -> Date {
        date!(2026 - 08 - 31)
    }
}

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "iaam-app-category-rule-fault-{label}-{}",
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
    let mut services = AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        Arc::new(FixedClock),
    );
    services.categories = adapter;
    services
}

fn principal(owner: OwnerId, token_id: Uuid) -> Principal {
    Principal {
        token_id,
        owner,
        scope: Scope::Owner,
    }
}

struct SeededFixture {
    owner: OwnerId,
    token_id: Uuid,
    event_id: EventId,
    food: CategoryId,
    household: CategoryId,
}

async fn seed_fixture(database: &Path) -> SeededFixture {
    let services = services_at(database, true);
    let owner = OwnerId::new_random();
    let token_id = Uuid::new_v4();
    let principal = principal(owner, token_id);

    let account = AccountId::new_random();
    services
        .store
        .upsert_account(
            owner,
            AccountView {
                id: account,
                title: "Invented Card".to_owned(),
                institution: Some("Invented Bank".to_owned()),
            },
        )
        .await
        .expect("insert account");

    let day = date!(2026 - 08 - 05);
    let operation = SubmittedOperation {
        account,
        kind: OperationKind::Withdrawal {
            amount_minor: 30_000,
            currency: CurrencyCode::Rub,
        },
        dates: OperationDates {
            trade: Some(day),
            settled: Some(day),
            cash_posted: Some(day),
            paid: None,
        },
        source_time: None,
        idempotency_key: None,
        source_operation_id: Some("invented-op-1".to_owned()),
        source_position_id: None,
        source_category: Some("Groceries".to_owned()),
        owner_category: None,
        source_code: None,
        source_kind: None,
        description: Some("Invented Market".to_owned()),
        counterparty: None,
    };
    let event = normalize(
        &operation,
        &iaam_ingest::operation::NormalizationContext {
            owner,
            source: SourceId::new_random(),
            parser_version: ParserVersion(PARSER_VERSION.to_owned()),
        },
    )
    .expect("normalize operation")
    .event;
    let event_id = event.id;
    services
        .store
        .append_events(vec![event], IdentityScope::Source)
        .await
        .expect("append event");

    let group = create_group(&services, &principal, "Spending", false)
        .await
        .expect("create group");
    let food = create_category(&services, &principal, group, "Food")
        .await
        .expect("create Food category");
    let household = create_category(&services, &principal, group, "Household")
        .await
        .expect("create Household category");

    SeededFixture {
        owner,
        token_id,
        event_id,
        food,
        household,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct AssignmentRow {
    event: String,
    category: String,
    rule: String,
    rules_revision: i64,
}

fn assignments_for(store: &SqliteStore, owner: OwnerId) -> Vec<AssignmentRow> {
    let mut statement = store
        .connection()
        .prepare(
            "SELECT event, category, rule, rules_revision
             FROM event_category_assignments
             WHERE owner = ?1
             ORDER BY event",
        )
        .expect("prepare assignments query");
    statement
        .query_map([owner.inner().to_string()], |row| {
            Ok(AssignmentRow {
                event: row.get(0)?,
                category: row.get(1)?,
                rule: row.get(2)?,
                rules_revision: row.get(3)?,
            })
        })
        .expect("query assignments")
        .map(|row| row.expect("assignment row"))
        .collect()
}

fn groceries_rule_input(
    category: CategoryId,
    replaces: Option<CategoryRuleId>,
) -> CategoryRuleInput {
    CategoryRuleInput {
        matcher: CategoryMatcher::SourceCategory {
            value: "Groceries".to_owned(),
        },
        category,
        interval: CategoryInterval {
            from: None,
            to: None,
        },
        replaces,
    }
}

#[test]
fn killed_create_category_rule_child() {
    if !fault::arm_child_barrier() {
        return;
    }
    let database = PathBuf::from(std::env::var_os(fault::DATABASE_VARIABLE).expect("database"));
    let owner = OwnerId(Uuid::parse_str(&std::env::var(OWNER_VARIABLE).expect("owner")).unwrap());
    let token_id = Uuid::parse_str(&std::env::var(TOKEN_VARIABLE).expect("token")).unwrap();
    let category =
        CategoryId(Uuid::parse_str(&std::env::var(CATEGORY_VARIABLE).expect("category")).unwrap());
    let replaces = std::env::var(REPLACES_VARIABLE)
        .ok()
        .filter(|value| !value.is_empty())
        .map(|value| CategoryRuleId(Uuid::parse_str(&value).unwrap()));

    let services = services_at(&database, false);
    let principal = principal(owner, token_id);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("child runtime");
    runtime.block_on(async {
        let _ = create_category_rule(
            &services,
            &principal,
            groceries_rule_input(category, replaces),
        )
        .await;
    });
}

#[test]
fn killed_retire_category_rule_child() {
    if !fault::arm_child_barrier() {
        return;
    }
    let database = PathBuf::from(std::env::var_os(fault::DATABASE_VARIABLE).expect("database"));
    let owner = OwnerId(Uuid::parse_str(&std::env::var(OWNER_VARIABLE).expect("owner")).unwrap());
    let token_id = Uuid::parse_str(&std::env::var(TOKEN_VARIABLE).expect("token")).unwrap();
    let rule = CategoryRuleId(
        Uuid::parse_str(&std::env::var(RETIRE_RULE_VARIABLE).expect("retire rule")).unwrap(),
    );

    let services = services_at(&database, false);
    let principal = principal(owner, token_id);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("child runtime");
    runtime.block_on(async {
        let _ = retire_category_rule(&services, &principal, rule).await;
    });
}

struct CreateKillSpec<'a> {
    marker_name: &'a str,
    point: &'a str,
    after_write: Option<usize>,
    category: CategoryId,
    replaces: Option<CategoryRuleId>,
}

struct RetireKillSpec<'a> {
    marker_name: &'a str,
    point: &'a str,
    after_write: Option<usize>,
    rule: CategoryRuleId,
}

fn spawn_create_and_kill(
    directory: &TempDirectory,
    database: &Path,
    fixture: &SeededFixture,
    spec: CreateKillSpec<'_>,
) -> KillAt {
    let owner_text = fixture.owner.inner().to_string();
    let token_text = fixture.token_id.to_string();
    let category_text = spec.category.inner().to_string();
    let replaces_text = spec
        .replaces
        .map_or_else(String::new, |id| id.inner().to_string());
    let marker = directory.file(spec.marker_name);
    fault::kill_at(
        "killed_create_category_rule_child",
        spec.point,
        spec.after_write,
        &marker,
        database,
        &[
            (OWNER_VARIABLE, OsStr::new(&owner_text)),
            (TOKEN_VARIABLE, OsStr::new(&token_text)),
            (CATEGORY_VARIABLE, OsStr::new(&category_text)),
            (REPLACES_VARIABLE, OsStr::new(&replaces_text)),
        ],
    )
}

fn spawn_retire_and_kill(
    directory: &TempDirectory,
    database: &Path,
    fixture: &SeededFixture,
    spec: RetireKillSpec<'_>,
) -> KillAt {
    let owner_text = fixture.owner.inner().to_string();
    let token_text = fixture.token_id.to_string();
    let rule_text = spec.rule.inner().to_string();
    let marker = directory.file(spec.marker_name);
    fault::kill_at(
        "killed_retire_category_rule_child",
        spec.point,
        spec.after_write,
        &marker,
        database,
        &[
            (OWNER_VARIABLE, OsStr::new(&owner_text)),
            (TOKEN_VARIABLE, OsStr::new(&token_text)),
            (RETIRE_RULE_VARIABLE, OsStr::new(&rule_text)),
        ],
    )
}

#[tokio::test]
async fn killed_between_create_rule_and_rebuild_leaves_neither_and_retry_converges() {
    let directory = TempDirectory::new("create-before-rebuild");
    let database = directory.file("iaam.db");
    let fixture = seed_fixture(&database).await;

    // Write 1 = category_rules insert, Write 2 = event_category_assignments rebuild.
    let killed = spawn_create_and_kill(
        &directory,
        &database,
        &fixture,
        CreateKillSpec {
            marker_name: "marker-create-before-commit",
            point: fault::BEFORE_COMMIT,
            after_write: Some(1),
            category: fixture.food,
            replaces: None,
        },
    );
    assert!(
        killed
            .store
            .list_category_rules(fixture.owner)
            .expect("list rules")
            .is_empty(),
        "killed between rule insert and projection rebuild must leave no rule"
    );
    assert!(
        assignments_for(&killed.store, fixture.owner).is_empty(),
        "killed between rule insert and projection rebuild must leave no assignments"
    );
    drop(killed);

    // Retry after kill converges: one rule and one matching assignment, no duplicates.
    let services = services_at(&database, false);
    let created = create_category_rule(
        &services,
        &principal(fixture.owner, fixture.token_id),
        groceries_rule_input(fixture.food, None),
    )
    .await
    .expect("retry create_category_rule succeeds");
    assert_eq!(created.version, 1);
    assert_eq!(created.category, fixture.food);
    assert!(created.retired_at.is_none());
    drop(services);

    let expected_assignment = vec![AssignmentRow {
        event: fixture.event_id.inner().to_string(),
        category: fixture.food.inner().to_string(),
        rule: created.id.inner().to_string(),
        rules_revision: 1,
    }];

    // Verify full rule and assignment row immediately after retry, before any explicit rebuild.
    let store = SqliteStore::open_existing(&database).expect("reopen store after retry");
    let rules = store
        .list_category_rules(fixture.owner)
        .expect("list rules after retry");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].id, created.id);
    assert!(rules[0].retired_at.is_none());
    assert_eq!(
        assignments_for(&store, fixture.owner),
        expected_assignment,
        "retry itself must populate event_category_assignments without a manual rebuild"
    );
    drop(store);

    // Repeated explicit rebuild is idempotent and preserves the exact assignment row.
    let services = services_at(&database, false);
    let decomposed = services
        .categories
        .rebuild_category_index(fixture.owner)
        .await
        .expect("idempotent rebuild");
    assert_eq!(decomposed, 1);
    drop(services);

    let store = SqliteStore::open_existing(&database).expect("reopen store after explicit rebuild");
    let rules = store
        .list_category_rules(fixture.owner)
        .expect("list rules after explicit rebuild");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].id, created.id);
    assert!(rules[0].retired_at.is_none());
    assert_eq!(
        assignments_for(&store, fixture.owner),
        expected_assignment,
        "explicit rebuild must leave the exact assignment row unchanged"
    );
}

#[tokio::test]
async fn killed_between_amend_rule_and_rebuild_leaves_previous_intact_and_retry_converges() {
    let directory = TempDirectory::new("amend-before-rebuild");
    let database = directory.file("iaam.db");
    let fixture = seed_fixture(&database).await;

    let services = services_at(&database, false);
    let initial = create_category_rule(
        &services,
        &principal(fixture.owner, fixture.token_id),
        groceries_rule_input(fixture.food, None),
    )
    .await
    .expect("initial rule");
    drop(services);

    // Write 1 = retire old rule, Write 2 = insert replacement rule, Write 3 = rebuild projection.
    for (label, after_write) in [
        ("between-retire-and-insert", 1),
        ("between-amend-and-rebuild", 2),
    ] {
        let killed = spawn_create_and_kill(
            &directory,
            &database,
            &fixture,
            CreateKillSpec {
                marker_name: label,
                point: fault::BEFORE_COMMIT,
                after_write: Some(after_write),
                category: fixture.household,
                replaces: Some(initial.id),
            },
        );
        let rules = killed
            .store
            .list_category_rules(fixture.owner)
            .expect("list rules after killed amend");
        assert_eq!(
            rules.len(),
            1,
            "killed amend ({label}) must not leave replacement rule visible"
        );
        assert_eq!(rules[0].id, initial.id);
        assert!(
            rules[0].retired_at.is_none(),
            "killed amend ({label}) must leave previous rule active"
        );
        assert_eq!(
            assignments_for(&killed.store, fixture.owner),
            vec![AssignmentRow {
                event: fixture.event_id.inner().to_string(),
                category: fixture.food.inner().to_string(),
                rule: initial.id.inner().to_string(),
                rules_revision: 1,
            }],
            "killed amend ({label}) must leave previous projection intact"
        );
    }

    // Retry after kill converges: previous rule retired, replacement active, projection updated.
    let services = services_at(&database, false);
    let amended = create_category_rule(
        &services,
        &principal(fixture.owner, fixture.token_id),
        groceries_rule_input(fixture.household, Some(initial.id)),
    )
    .await
    .expect("retry amend succeeds");
    assert_eq!(amended.version, 2);
    assert_eq!(amended.replaces, Some(initial.id));
    assert_eq!(amended.category, fixture.household);
    drop(services);

    let store = SqliteStore::open_existing(&database).expect("reopen store");
    let rules = store
        .list_category_rules(fixture.owner)
        .expect("list rules after retry amend");
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].id, initial.id);
    assert!(rules[0].retired_at.is_some());
    assert_eq!(rules[1].id, amended.id);
    assert!(rules[1].retired_at.is_none());
    assert_eq!(rules[1].replaces, Some(initial.id));
    assert_eq!(
        assignments_for(&store, fixture.owner),
        vec![AssignmentRow {
            event: fixture.event_id.inner().to_string(),
            category: fixture.household.inner().to_string(),
            rule: amended.id.inner().to_string(),
            rules_revision: 2,
        }]
    );
}

#[tokio::test]
async fn killed_between_retire_rule_and_rebuild_leaves_both_intact_and_retry_converges() {
    let directory = TempDirectory::new("retire-before-rebuild");
    let database = directory.file("iaam.db");
    let fixture = seed_fixture(&database).await;

    let services = services_at(&database, false);
    let initial = create_category_rule(
        &services,
        &principal(fixture.owner, fixture.token_id),
        groceries_rule_input(fixture.food, None),
    )
    .await
    .expect("initial rule");
    drop(services);

    // Write 1 = retire rule, Write 2 = rebuild projection.
    let killed = spawn_retire_and_kill(
        &directory,
        &database,
        &fixture,
        RetireKillSpec {
            marker_name: "marker-retire-before-commit",
            point: fault::BEFORE_COMMIT,
            after_write: Some(1),
            rule: initial.id,
        },
    );
    let rules = killed
        .store
        .list_category_rules(fixture.owner)
        .expect("list rules after killed retire");
    assert_eq!(rules.len(), 1);
    assert!(
        rules[0].retired_at.is_none(),
        "killed between retire and rebuild must leave rule active"
    );
    assert_eq!(
        assignments_for(&killed.store, fixture.owner),
        vec![AssignmentRow {
            event: fixture.event_id.inner().to_string(),
            category: fixture.food.inner().to_string(),
            rule: initial.id.inner().to_string(),
            rules_revision: 1,
        }],
        "killed between retire and rebuild must leave projection intact"
    );
    drop(killed);

    // Retry after kill converges: rule retired and projection cleared.
    let services = services_at(&database, false);
    retire_category_rule(
        &services,
        &principal(fixture.owner, fixture.token_id),
        initial.id,
    )
    .await
    .expect("retry retire succeeds");

    // Repeating retire after commit returns NotFound and leaves projection consistent.
    let repeat = retire_category_rule(
        &services,
        &principal(fixture.owner, fixture.token_id),
        initial.id,
    )
    .await
    .expect_err("retiring already-retired rule returns NotFound");
    assert!(matches!(
        repeat,
        AppError::NotFound {
            what: "active category rule",
            ..
        }
    ));
    drop(services);

    let store = SqliteStore::open_existing(&database).expect("reopen store");
    let rules = store
        .list_category_rules(fixture.owner)
        .expect("list rules after retire");
    assert_eq!(rules.len(), 1);
    assert!(rules[0].retired_at.is_some());
    assert!(assignments_for(&store, fixture.owner).is_empty());
}

#[tokio::test]
async fn killed_after_commit_leaves_both_rule_and_projection_visible() {
    let directory = TempDirectory::new("after-commit");
    let database = directory.file("iaam.db");
    let fixture = seed_fixture(&database).await;

    // 1. Create killed right after commit: both rule and assignment are visible.
    let killed_create = spawn_create_and_kill(
        &directory,
        &database,
        &fixture,
        CreateKillSpec {
            marker_name: "marker-create-after-commit",
            point: fault::AFTER_COMMIT,
            after_write: None,
            category: fixture.food,
            replaces: None,
        },
    );
    let rules = killed_create
        .store
        .list_category_rules(fixture.owner)
        .expect("list rules after create commit");
    assert_eq!(rules.len(), 1);
    let created_id = rules[0].id;
    assert!(rules[0].retired_at.is_none());
    assert_eq!(
        assignments_for(&killed_create.store, fixture.owner),
        vec![AssignmentRow {
            event: fixture.event_id.inner().to_string(),
            category: fixture.food.inner().to_string(),
            rule: created_id.inner().to_string(),
            rules_revision: 1,
        }]
    );
    drop(killed_create);

    // 2. Amend killed right after commit: old retired, new active, projection updated.
    let killed_amend = spawn_create_and_kill(
        &directory,
        &database,
        &fixture,
        CreateKillSpec {
            marker_name: "marker-amend-after-commit",
            point: fault::AFTER_COMMIT,
            after_write: None,
            category: fixture.household,
            replaces: Some(created_id),
        },
    );
    let rules = killed_amend
        .store
        .list_category_rules(fixture.owner)
        .expect("list rules after amend commit");
    assert_eq!(rules.len(), 2);
    assert!(rules[0].retired_at.is_some());
    let amended_id = rules[1].id;
    assert!(rules[1].retired_at.is_none());
    assert_eq!(
        assignments_for(&killed_amend.store, fixture.owner),
        vec![AssignmentRow {
            event: fixture.event_id.inner().to_string(),
            category: fixture.household.inner().to_string(),
            rule: amended_id.inner().to_string(),
            rules_revision: 2,
        }]
    );
    drop(killed_amend);

    // 3. Retire killed right after commit: rule retired and projection cleared.
    let killed_retire = spawn_retire_and_kill(
        &directory,
        &database,
        &fixture,
        RetireKillSpec {
            marker_name: "marker-retire-after-commit",
            point: fault::AFTER_COMMIT,
            after_write: None,
            rule: amended_id,
        },
    );
    let rules = killed_retire
        .store
        .list_category_rules(fixture.owner)
        .expect("list rules after retire commit");
    assert_eq!(rules.len(), 2);
    assert!(rules[1].retired_at.is_some());
    assert!(assignments_for(&killed_retire.store, fixture.owner).is_empty());
}

fn install_projection_failure_triggers(database: &Path) {
    let store = SqliteStore::open_existing(database).expect("open database for triggers");
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_projection_insert
             BEFORE INSERT ON event_category_assignments
             BEGIN
                 SELECT RAISE(ABORT, 'simulated projection insert failure');
             END;
             CREATE TRIGGER fail_projection_delete
             BEFORE DELETE ON event_category_assignments
             BEGIN
                 SELECT RAISE(ABORT, 'simulated projection delete failure');
             END;",
        )
        .expect("install projection failure triggers");
}

fn drop_projection_failure_triggers(database: &Path) {
    let store = SqliteStore::open_existing(database).expect("open database to drop triggers");
    store
        .connection()
        .execute_batch(
            "DROP TRIGGER IF EXISTS fail_projection_insert;
             DROP TRIGGER IF EXISTS fail_projection_delete;",
        )
        .expect("drop projection failure triggers");
}

/// Regression scenario that hits the exact same SQLite failure point on both
/// the pre-fix baseline (where rule write and projection rebuild used separate
/// transactions) and the fixed implementation: aborting writes to
/// `event_category_assignments` must roll back the rule change as well.
#[tokio::test]
async fn projection_write_failure_rolls_back_create_amend_and_retire() {
    let directory = TempDirectory::new("projection-write-failure");
    let database = directory.file("iaam.db");
    let fixture = seed_fixture(&database).await;
    let owner_principal = principal(fixture.owner, fixture.token_id);

    // 1. Create: failing projection insert must roll back the rule insert too.
    install_projection_failure_triggers(&database);
    let services = services_at(&database, false);
    let create_err = create_category_rule(
        &services,
        &owner_principal,
        groceries_rule_input(fixture.food, None),
    )
    .await
    .expect_err("create_category_rule must fail when projection write aborts");
    assert!(matches!(create_err, AppError::Store(_)));
    drop(services);

    let store = SqliteStore::open_existing(&database).expect("reopen after failed create");
    assert!(
        store
            .list_category_rules(fixture.owner)
            .expect("list rules after failed create")
            .is_empty(),
        "failed projection rebuild must roll back the newly created rule"
    );
    assert!(
        assignments_for(&store, fixture.owner).is_empty(),
        "projection must remain empty after failed create"
    );
    drop(store);

    // Clear triggers and create the initial rule cleanly.
    drop_projection_failure_triggers(&database);
    let services = services_at(&database, false);
    let initial = create_category_rule(
        &services,
        &owner_principal,
        groceries_rule_input(fixture.food, None),
    )
    .await
    .expect("initial create succeeds once projection writes work");
    drop(services);

    let initial_assignment = vec![AssignmentRow {
        event: fixture.event_id.inner().to_string(),
        category: fixture.food.inner().to_string(),
        rule: initial.id.inner().to_string(),
        rules_revision: 1,
    }];
    let store = SqliteStore::open_existing(&database).expect("reopen after initial create");
    assert_eq!(assignments_for(&store, fixture.owner), initial_assignment);
    drop(store);

    // 2. Amend (`replaces`): failing projection rebuild must leave initial rule active and no replacement.
    install_projection_failure_triggers(&database);
    let services = services_at(&database, false);
    let amend_err = create_category_rule(
        &services,
        &owner_principal,
        groceries_rule_input(fixture.household, Some(initial.id)),
    )
    .await
    .expect_err("amend must fail when projection write aborts");
    assert!(matches!(amend_err, AppError::Store(_)));
    drop(services);

    let store = SqliteStore::open_existing(&database).expect("reopen after failed amend");
    let rules = store
        .list_category_rules(fixture.owner)
        .expect("list rules after failed amend");
    assert_eq!(
        rules.len(),
        1,
        "failed projection rebuild must roll back replacement rule insert"
    );
    assert_eq!(rules[0].id, initial.id);
    assert!(
        rules[0].retired_at.is_none(),
        "failed projection rebuild must roll back retirement of replaced rule"
    );
    assert_eq!(
        assignments_for(&store, fixture.owner),
        initial_assignment,
        "projection must remain unchanged after failed amend"
    );
    drop(store);

    // 3. Retire: failing projection delete must leave the rule active and projection intact.
    let services = services_at(&database, false);
    let retire_err = retire_category_rule(&services, &owner_principal, initial.id)
        .await
        .expect_err("retire must fail when projection delete aborts");
    assert!(matches!(retire_err, AppError::Store(_)));
    drop(services);

    let store = SqliteStore::open_existing(&database).expect("reopen after failed retire");
    let rules = store
        .list_category_rules(fixture.owner)
        .expect("list rules after failed retire");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].id, initial.id);
    assert!(
        rules[0].retired_at.is_none(),
        "failed projection rebuild must roll back rule retirement"
    );
    assert_eq!(
        assignments_for(&store, fixture.owner),
        initial_assignment,
        "projection must remain unchanged after failed retire"
    );
    drop(store);

    // Clear triggers and verify amend + retire both succeed and converge.
    drop_projection_failure_triggers(&database);
    let services = services_at(&database, false);
    let amended = create_category_rule(
        &services,
        &owner_principal,
        groceries_rule_input(fixture.household, Some(initial.id)),
    )
    .await
    .expect("amend succeeds once triggers are removed");
    drop(services);

    let store = SqliteStore::open_existing(&database).expect("reopen after amend");
    assert_eq!(
        assignments_for(&store, fixture.owner),
        vec![AssignmentRow {
            event: fixture.event_id.inner().to_string(),
            category: fixture.household.inner().to_string(),
            rule: amended.id.inner().to_string(),
            rules_revision: 2,
        }]
    );
    drop(store);

    let services = services_at(&database, false);
    retire_category_rule(&services, &owner_principal, amended.id)
        .await
        .expect("retire succeeds once triggers are removed");
    drop(services);

    let store = SqliteStore::open_existing(&database).expect("reopen after retire");
    let rules = store
        .list_category_rules(fixture.owner)
        .expect("list rules after final retire");
    assert_eq!(rules.len(), 2);
    assert!(rules[0].retired_at.is_some());
    assert!(rules[1].retired_at.is_some());
    assert!(assignments_for(&store, fixture.owner).is_empty());
}
