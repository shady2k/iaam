//! Archived bundle: export, import, corruption.

use iaam_core::category::CategoryMatcher;
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::custody::CustodyOrigin;
use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates};
use iaam_core::event::corporate_action::{
    BasisTransferRule, CorporateAction, FractionalTreatment, MOEX_ISS_SPLIT_SOURCE, SplitIdentity,
    SplitRatio,
};
use iaam_core::event::kind::{EventKind, IncomeKind};
use iaam_core::event::leg::Leg;
use iaam_core::event::offer::{OfferExerciseAction, OfferSubmissionId, OfferWindowId};
use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash, RuleSettlement};
use iaam_core::event::source_row::{
    RefusedRow, RowName, SourceRowKey, SplitRefusal, SplitRefusalReason,
};
use iaam_core::event::{Confidence, Event, Relation};
use iaam_core::ids::{
    AccountId, ClassificationRuleId, CustodyId, EventId, ImportSessionId, InstrumentId, OwnerId,
    PrincipalId, SourceId,
};
use iaam_core::instrument::{AliasInterval, AliasNamespace, CurrencyRoles, Lineage, LineageReason};
use iaam_core::money::{CurrencyCode, Money, PerUnitAmount, PostedMinor, Quantity};
use iaam_core::numeric::decimal::Dec;
use iaam_core::reconciliation::Dimension;
use iaam_core::reconciliation::claim::AssertionPeriod;
use iaam_core::reconciliation::evidence::IdentityScope;
use iaam_core::retirement::AccountRetirement;
use iaam_store::broker_operation_kinds::BrokerOperationKind;
use iaam_store::bundle::{Bundle, ContourReportDefaultSection, ImportOutcome};
use iaam_store::categories::NewCategoryRule;
use iaam_store::documents::{BrokerCode, NewDocument, RawRow, ReportFormat, RowStatus};
use iaam_store::import_session::{NewQuestion, StoredControlFigures};
use iaam_store::market::{
    AccruedInterestRow, FixturePublication, FxRow, KeyRateRow, PriceRow, RunOutcome, SeriesKey,
};
use iaam_store::market_source_codes::SourceCodeEntry;
use iaam_store::reference::{
    AccountAliasRecord, AccountDetailRecord, AccountRecord, AccountScopeExclusionRecord,
    AliasRecord, CustodyRecord, InstrumentRecord,
};
use iaam_store::rules::NewRule;
use iaam_store::schedule::IssueTermsRow;
use iaam_store::{SqliteStore, StoreError};
use time::macros::date;

fn deposit(owner: OwnerId, account: AccountId, sequence: u32, minor: i64) -> Event {
    let amount = Money::new(PostedMinor::new(minor), CurrencyCode::Rub);
    let day = date!(2026 - 05 - 05);
    Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::CashIn { amount },
        dates: EventDates::for_cash(CashPostedDate(day)),
        order: EffectiveOrder::new(day, sequence),
        legs: vec![Leg::cash(account, amount)],
        provenance: Provenance::new(
            SourceId::new_random(),
            RawHash::parse(&"7".repeat(64)).unwrap(),
            ParserVersion("manual/1".into()),
        ),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: None,
    }
}

fn populated() -> (SqliteStore, OwnerId, AccountId, ContourId) {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    store
        .upsert_account(&AccountRecord {
            id: account,
            owner,
            title: "Brokerage".into(),
            institution: Some("T-Bank".into()),
        })
        .unwrap();
    let contour = ContourId::new_random();
    store
        .insert_contour_version(
            owner,
            &ContourDefinition::new(contour, ContourVersion(1), [account]),
            "My portfolio",
            &[account],
        )
        .unwrap();
    store
        .append_event(&deposit(owner, account, 1, 100_000), IdentityScope::Source)
        .unwrap();
    store
        .append_event(&deposit(owner, account, 2, 250_000), IdentityScope::Source)
        .unwrap();
    (store, owner, account, contour)
}

#[test]
fn a_bundle_restores_a_complete_working_state() {
    // Exporting events alone is not a backup: it produces
    // different projections because the set of scopes remains external.
    let (source, owner, account, contour) = populated();
    let bundle = source.export_bundle(owner).unwrap();
    assert_eq!(bundle.events.len(), 2);
    assert_eq!(bundle.accounts.len(), 1);
    assert_eq!(bundle.contours.len(), 1);
    assert_eq!(bundle.contours[0].accounts, vec![account.inner()]);

    let mut restored = SqliteStore::open_in_memory().unwrap();
    assert_eq!(
        restored.import_bundle(&bundle).unwrap(),
        ImportOutcome::Applied {
            inserted: 2,
            duplicates: 0
        }
    );
    assert_eq!(
        restored.load_events(owner).unwrap(),
        source.load_events(owner).unwrap()
    );
    assert_eq!(restored.list_accounts(owner).unwrap().len(), 1);
    assert!(
        restored
            .load_contour(owner, contour, ContourVersion(1))
            .unwrap()
            .unwrap()
            .contains(account)
    );
}

#[test]
fn securities_lending_income_and_its_classification_rule_survive_a_bundle() {
    let (mut source, owner, account, _) = populated();
    let mut event = deposit(owner, account, 3, 700);
    event.kind = EventKind::Income {
        instrument: None,
        gross: Money::new(PostedMinor::new(700), CurrencyCode::Rub),
        kind: Some(IncomeKind::SecuritiesLendingIncome),
    };
    source.append_event(&event, IdentityScope::Source).unwrap();
    let rule = source
        .insert_rule(
            owner,
            NewRule {
                counterparty_account: None,
                description_contains: Some("Securities lending".into()),
                source_kind: None,
                source_category: None,
                owner_category: None,
                source_code: None,
                movement: None,
                outcome_kind: "income".into(),
                to_account: None,
                fee_origin: None,
                income_kind: Some("securities_lending_income".into()),
            },
        )
        .unwrap();
    let bundle = source.export_bundle(owner).unwrap();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();
    assert_eq!(
        restored.load_events(owner).unwrap(),
        source.load_events(owner).unwrap()
    );
    assert_eq!(restored.list_active_rules(owner).unwrap(), vec![rule]);
}

#[test]
fn event_category_splits_survive_a_bundle() {
    let (mut source, owner, account, _) = populated();
    let amount = Money::new(PostedMinor::new(-10_000), CurrencyCode::Rub);
    let day = date!(2026 - 05 - 06);
    let expense = Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::CashOut { amount },
        dates: EventDates::for_cash(CashPostedDate(day)),
        order: EffectiveOrder::new(day, 1),
        legs: vec![Leg::cash(account, amount)],
        provenance: Provenance::new(
            SourceId::new_random(),
            RawHash::parse(&"8".repeat(64)).unwrap(),
            ParserVersion("manual/1".into()),
        ),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: None,
    };
    source
        .append_event(&expense, IdentityScope::Source)
        .unwrap();
    let group = source.insert_category_group(owner, "Expenses").unwrap();
    let groceries = source.insert_category(owner, group, "Groceries").unwrap();
    let electronics = source.insert_category(owner, group, "Electronics").unwrap();
    let lines = vec![
        iaam_core::category::CategorySplitLine {
            category: iaam_core::ids::CategoryId(groceries),
            amount: PostedMinor::new(6_000),
        },
        iaam_core::category::CategorySplitLine {
            category: iaam_core::ids::CategoryId(electronics),
            amount: PostedMinor::new(4_000),
        },
    ];
    source
        .put_event_category_split(owner, expense.id, CurrencyCode::Rub, &lines)
        .unwrap();

    let bundle = source.export_bundle(owner).unwrap();
    assert_eq!(bundle.event_category_splits.len(), 2);

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();
    let restored_rows = restored
        .get_event_category_split(owner, expense.id)
        .unwrap();
    assert_eq!(restored_rows.len(), 2);
    assert_eq!(restored_rows[0].category.inner(), groceries);
    assert_eq!(restored_rows[0].amount, PostedMinor::new(6_000));
    assert_eq!(restored_rows[0].currency, CurrencyCode::Rub);
    assert_eq!(restored_rows[0].position, 0);
    assert_eq!(restored_rows[1].category.inner(), electronics);
    assert_eq!(restored_rows[1].amount, PostedMinor::new(4_000));
    assert_eq!(restored_rows[1].position, 1);

    // Re-importing the same bundle is idempotent.
    restored.import_bundle(&bundle).unwrap();
    assert_eq!(
        restored
            .get_event_category_split(owner, expense.id)
            .unwrap()
            .len(),
        2
    );

    // Merging a bundle with a different valid split for the same event keeps
    // the destination's existing split intact as a whole (never merges lines into 140).
    let home = source.insert_category(owner, group, "Home").unwrap();
    source
        .put_event_category_split(
            owner,
            expense.id,
            CurrencyCode::Rub,
            &[
                iaam_core::category::CategorySplitLine {
                    category: iaam_core::ids::CategoryId(groceries),
                    amount: PostedMinor::new(6_000),
                },
                iaam_core::category::CategorySplitLine {
                    category: iaam_core::ids::CategoryId(home),
                    amount: PostedMinor::new(4_000),
                },
            ],
        )
        .unwrap();
    let other_bundle = source.export_bundle(owner).unwrap();
    restored.import_bundle(&other_bundle).unwrap();
    let after_merge = restored
        .get_event_category_split(owner, expense.id)
        .unwrap();
    assert_eq!(after_merge.len(), 2);
    assert_eq!(after_merge[0].category.inner(), groceries);
    assert_eq!(after_merge[0].amount, PostedMinor::new(6_000));
    assert_eq!(after_merge[1].category.inner(), electronics);
    assert_eq!(after_merge[1].amount, PostedMinor::new(4_000));
}

#[test]
fn importing_the_same_bundle_twice_changes_nothing() {
    let (source, owner, _, _) = populated();
    let bundle = source.export_bundle(owner).unwrap();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();
    assert_eq!(
        restored.import_bundle(&bundle).unwrap(),
        ImportOutcome::Applied {
            inserted: 0,
            duplicates: 2
        }
    );
    assert_eq!(restored.load_events(owner).unwrap().len(), 2);
}

#[test]
fn a_tampered_bundle_is_refused() {
    // A corrupted archive is worse than a missing one: it looks intact.
    let (source, owner, _, _) = populated();
    let mut bundle = source.export_bundle(owner).unwrap();
    bundle.events.truncate(1);
    let mut restored = SqliteStore::open_in_memory().unwrap();
    assert!(restored.import_bundle(&bundle).is_err());
}

#[test]
fn a_changed_amount_breaks_the_checksum() {
    // The first version of the checksum hashed only event identifiers:
    // a substituted monetary value passed verification, and an archive
    // with incorrect amounts looked intact.
    let (source, owner, account, _) = populated();
    let mut bundle = source.export_bundle(owner).unwrap();
    bundle.events[0] = Event {
        kind: EventKind::CashIn {
            amount: Money::new(PostedMinor::new(999_999_999), CurrencyCode::Rub),
        },
        legs: vec![Leg::cash(
            account,
            Money::new(PostedMinor::new(999_999_999), CurrencyCode::Rub),
        )],
        ..bundle.events[0].clone()
    };
    let mut restored = SqliteStore::open_in_memory().unwrap();
    assert!(
        restored.import_bundle(&bundle).is_err(),
        "the substituted amount must invalidate the checksum"
    );
}

#[test]
fn a_bundle_carrying_a_foreign_event_is_refused() {
    let (source, owner, account, _) = populated();
    let mut bundle = source.export_bundle(owner).unwrap();
    bundle.events[0] = Event {
        owner: OwnerId::new_random(),
        ..bundle.events[0].clone()
    };
    bundle.checksum = bundle.compute_checksum();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    assert!(restored.import_bundle(&bundle).is_err());
    // Nothing was written: the import runs in a single transaction.
    assert!(restored.load_events(owner).unwrap().is_empty());
    assert!(restored.list_accounts(owner).unwrap().is_empty());
    let _ = account;
}

#[test]
fn a_bundle_written_by_a_newer_schema_is_refused() {
    let (source, owner, _, _) = populated();
    let mut bundle = source.export_bundle(owner).unwrap();
    bundle.schema_version = iaam_store::schema::SCHEMA_VERSION + 1;
    bundle.checksum = bundle.compute_checksum();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    assert!(restored.import_bundle(&bundle).is_err());
}

#[test]
fn a_bundle_of_a_newer_format_is_refused() {
    let (source, owner, _, _) = populated();
    let mut bundle = source.export_bundle(owner).unwrap();
    bundle.bundle_version = iaam_store::bundle::BUNDLE_VERSION + 1;
    bundle.checksum = bundle.compute_checksum();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    assert!(restored.import_bundle(&bundle).is_err());
}

// --- iaam-k3gh.9.5: a version refusal distinguishes a newer build from ----
// --- the numbering the schema collapse abandoned --------------------------

#[test]
fn a_bundle_written_under_an_abandoned_schema_generation_is_refused_by_name() {
    // The exact false acceptance this task exists to close: an archive
    // claiming the SAME schema_version this build currently uses, but
    // written under the numbering the collapse discarded. Comparing
    // schema_version alone (the old check) would accept this outright,
    // because `found == supported` never trips `>`. Comparing generation
    // first is what catches it.
    let (source, owner, _, _) = populated();
    let mut bundle = source.export_bundle(owner).unwrap();
    assert_eq!(
        bundle.schema_version,
        iaam_store::schema::SCHEMA_VERSION,
        "the fixture must actually collide on schema_version, or this test proves nothing \
         about telling generations apart"
    );
    bundle.schema_generation = Some(0);
    bundle.checksum = bundle.compute_checksum();

    let mut restored = SqliteStore::open_in_memory().unwrap();
    let error = restored
        .import_bundle(&bundle)
        .expect_err("an archive from an abandoned schema numbering must be refused");
    let message = error.to_string();
    assert!(
        message.contains("numbering") || message.contains("generation"),
        "the refusal must name the reason — a discarded numbering — not just report two \
         numbers that happen to collide: {message}"
    );
}

#[test]
fn a_bundle_of_a_genuinely_newer_generation_is_refused_too() {
    // The mismatch is symmetric: a generation this build has never heard of
    // is just as incomparable as one it has already left behind, even
    // though "newer" is not "abandoned."
    let (source, owner, _, _) = populated();
    let mut bundle = source.export_bundle(owner).unwrap();
    bundle.schema_generation = Some(iaam_store::schema::SCHEMA_GENERATION + 1);
    bundle.checksum = bundle.compute_checksum();

    let mut restored = SqliteStore::open_in_memory().unwrap();
    assert!(restored.import_bundle(&bundle).is_err());
}

#[test]
fn an_unmarked_archive_within_the_unmarked_numbering_still_restores() {
    // An archive written before the marker existed records no generation at
    // all, and must not be refused on that account alone: while it claims a
    // `schema_version` no unmarked build ever exceeded, it is an archive of
    // this numbering and nothing about it is ambiguous.
    let bundle: Bundle = serde_json::from_str(ARCHIVE_WITHOUT_REFERENCE_SECTIONS)
        .expect("an old archive still reads");
    assert_eq!(bundle.schema_generation(), None);
    assert!(bundle.schema_version <= iaam_store::schema::LAST_UNMARKED_SCHEMA_VERSION);

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored
        .import_bundle(&bundle)
        .expect("an archive predating the generation marker must still restore");
}

#[test]
fn an_unmarked_archive_from_the_discarded_numbering_is_refused() {
    // The archive iaam-k3gh.9.5 is actually about, and the one the first
    // attempt at this fix let through: written by this codebase's own export
    // before the collapse, under a counter from the discarded numbering, and
    // carrying no generation marker because nobody was writing one yet. It
    // cannot declare that it differs. Reading its silence as agreement
    // accepts a description of a schema that no longer exists — and the
    // sharpest version of that failure is exactly this one, where the archive's
    // bare `schema_version` happens to equal this build's own current counter,
    // so nothing but the marker's absence tells the two numbering schemes
    // apart. `SCHEMA_VERSION` is read live rather than restated as a literal,
    // because it moves with ordinary migrations and this case is about the
    // *coincidence*, not about any particular integer.
    let mut bundle: Bundle = serde_json::from_str(ARCHIVE_WITHOUT_REFERENCE_SECTIONS)
        .expect("an old archive still reads");
    assert_eq!(bundle.schema_generation(), None);
    bundle.schema_version = iaam_store::schema::SCHEMA_VERSION;
    assert!(
        bundle.schema_version > iaam_store::schema::LAST_UNMARKED_SCHEMA_VERSION,
        "the case requires the coincidence to also be beyond the unmarked numbering"
    );
    bundle.checksum = bundle.compute_checksum();

    let mut restored = SqliteStore::open_in_memory().unwrap();
    let error = restored
        .import_bundle(&bundle)
        .expect_err("an unmarked archive beyond the unmarked numbering must be refused");
    assert!(
        format!("{error}").contains("discarded"),
        "the refusal must name the reason rather than report two numbers: {error}"
    );
}

#[test]
fn a_bundle_survives_json() {
    // A bundle is a portable archive: it must survive a text format.
    let (source, owner, _, _) = populated();
    let bundle = source.export_bundle(owner).unwrap();
    let json = serde_json::to_string(&bundle).unwrap();
    let back: iaam_store::bundle::Bundle = serde_json::from_str(&json).unwrap();
    assert_eq!(back, bundle);
}

#[test]
fn versions_of_a_contour_are_exported_as_separate_sections_with_all_their_accounts() {
    // The scope composition is exported one line at a time: one line per account. Rebuilding
    // the section must distinguish BOTH the scope AND the version — otherwise accounts
    // from different versions are merged into one, and the restored scope gets a composition
    // it never had. The report figures look normal after such a restoration and are incorrect.
    // recoveries look normal but are incorrect.
    let (mut store, owner, first_account, contour) = populated();

    let second_account = AccountId::new_random();
    store
        .upsert_account(&AccountRecord {
            id: second_account,
            owner,
            title: "Second brokerage".into(),
            institution: None,
        })
        .unwrap();

    // Version 2 of the same scope: the account was added.
    store
        .insert_contour_version(
            owner,
            &ContourDefinition::new(contour, ContourVersion(2), [first_account, second_account]),
            "My portfolio",
            &[first_account, second_account],
        )
        .unwrap();

    // And a separate scope consisting of one account.
    let other = ContourId::new_random();
    store
        .insert_contour_version(
            owner,
            &ContourDefinition::new(other, ContourVersion(1), [second_account]),
            "Only the second",
            &[second_account],
        )
        .unwrap();

    let bundle = store.export_bundle(owner).unwrap();
    assert_eq!(
        bundle.contours.len(),
        3,
        "two versions of the first scope and one of the second — three sections, not fewer"
    );

    let section = |id: ContourId, version: u32| {
        bundle
            .contours
            .iter()
            .find(|section| section.contour == id.0 && section.version == version)
            .unwrap_or_else(|| panic!("section {id:?} of version {version} not found"))
    };
    assert_eq!(section(contour, 1).accounts, vec![first_account.inner()]);
    assert_eq!(section(contour, 2).accounts.len(), 2);
    assert!(
        section(contour, 2)
            .accounts
            .contains(&second_account.inner())
    );
    assert_eq!(section(other, 1).accounts, vec![second_account.inner()]);

    // And all of this survives a round trip through the archive.
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();
    let back = restored.export_bundle(owner).unwrap();
    assert_eq!(back.contours.len(), 3);
    let version_two = restored
        .load_contour(owner, contour, ContourVersion(2))
        .unwrap()
        .expect("version 2 restored");
    assert!(version_two.contains(first_account));
    assert!(version_two.contains(second_account));

    let version_one = restored
        .load_contour(owner, contour, ContourVersion(1))
        .unwrap()
        .expect("version 1 restored");
    assert!(version_one.contains(first_account));
    assert!(
        !version_one.contains(second_account),
        "the account from version 2 must not leak into version 1"
    );
}

// --- new E3.4 facts ---

fn bond_event(
    owner: OwnerId,
    account: AccountId,
    sequence: u32,
    kind: EventKind,
    legs: Vec<Leg>,
) -> Event {
    let day = date!(2026 - 06 - 15);
    Event {
        id: EventId::new_random(),
        owner,
        account,
        kind,
        dates: EventDates::for_cash(CashPostedDate(day)),
        order: EffectiveOrder::new(day, sequence),
        legs,
        provenance: Provenance::new(
            SourceId::new_random(),
            RawHash::parse(&"9".repeat(64)).unwrap(),
            ParserVersion("manual/1".into()),
        ),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: None,
    }
}

/// The instrument and custody place `every_new_fact`'s events name.
///
/// `event_legs.instrument` and `.custody` are real, undeferred foreign keys
/// (relational journal design §4.2), so a fact naming an instrument or
/// custody place is only writable where that reference data already exists.
/// On `source`, that means registering it here, before the fact is appended
/// — nothing else would populate it. On `restored`, it no longer does: the
/// bundle now carries a `custody_places` section (every `declared` row and
/// the `minted` rows the exported events reach) and an `instruments` section
/// (the closure those events reach, plus `lineage_parent` transitively), and
/// `import_bundle` writes both before the events loop (design §7). A restore
/// into a genuinely empty store is exactly what this is meant to prove, so
/// `register_in` is called on `source` only — never on `restored`.
struct BondReferenceData {
    instrument: InstrumentId,
    successor: InstrumentId,
    custody: CustodyId,
}

impl BondReferenceData {
    fn new() -> Self {
        Self {
            instrument: InstrumentId::new_random(),
            successor: InstrumentId::new_random(),
            custody: CustodyId::new_random(),
        }
    }

    fn register_in(&self, store: &SqliteStore, owner: OwnerId) {
        store
            .upsert_instrument(&InstrumentRecord {
                id: self.instrument,
                kind: None,
                symbol: "TESTBOND".to_owned(),
                title: "Test Bond".to_owned(),
                currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                lineage: None,
                metadata: None,
                blocked_tca_flag: false,
            })
            .unwrap();
        store
            .upsert_instrument(&InstrumentRecord {
                id: self.successor,
                kind: None,
                symbol: "TESTBOND2".to_owned(),
                title: "Test Bond, Successor".to_owned(),
                currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                lineage: None,
                metadata: None,
                blocked_tca_flag: false,
            })
            .unwrap();
        store
            .upsert_custody_place(&CustodyRecord {
                id: self.custody,
                owner,
                title: "Shop One Custody".to_owned(),
                institution: None,
                origin: CustodyOrigin::Declared,
            })
            .unwrap();
    }
}

fn record_split_aliases(store: &SqliteStore, instrument: InstrumentId) {
    let day = date!(2026 - 06 - 15);
    for (namespace, value) in [
        (AliasNamespace::MoexSecid, "TESTEQ"),
        (AliasNamespace::Isin, "RU000A001234"),
    ] {
        store
            .record_alias(&AliasRecord {
                namespace,
                value: value.to_owned(),
                instrument,
                interval: AliasInterval {
                    valid_from: day,
                    valid_to: day.next_day(),
                },
                source: MOEX_ISS_SPLIT_SOURCE,
            })
            .unwrap();
    }
}

fn iss_split(
    owner: OwnerId,
    account: AccountId,
    instrument: InstrumentId,
    ratio: SplitRatio,
) -> Event {
    let day = date!(2026 - 06 - 15);
    let identity = SplitIdentity {
        secid: "TESTEQ".to_owned(),
        isin: "RU000A001234".to_owned(),
        reference: SplitIdentity::catalogue_reference("TESTEQ", day),
    };
    let provenance = Provenance::new(
        MOEX_ISS_SPLIT_SOURCE,
        RawHash::parse(&"9".repeat(64)).unwrap(),
        ParserVersion("iss-splits/1".into()),
    )
    .with_source_operation_id(identity.row_key(day));
    let idempotency_key = Some(identity.idempotency_key(account, day));
    Event {
        dates: EventDates::empty(),
        provenance,
        idempotency_key,
        ..bond_event(
            owner,
            account,
            1,
            EventKind::CorporateAction {
                action: CorporateAction::Split {
                    instrument,
                    effective_date: day,
                    ratio,
                    identity: Some(identity),
                },
            },
            vec![],
        )
    }
}

#[test]
fn iss_split_round_trips_for_two_accounts_and_remains_retracted_after_restore() {
    let (mut source, owner, account, _) = populated();
    let refs = BondReferenceData::new();
    refs.register_in(&source, owner);
    let other_account = AccountId::new_random();
    source
        .upsert_account(&AccountRecord {
            id: other_account,
            owner,
            title: "Second account".into(),
            institution: None,
        })
        .unwrap();
    let ratio = SplitRatio::new(5000, 1).unwrap();
    let first = iss_split(owner, account, refs.instrument, ratio);
    let second = iss_split(owner, other_account, refs.instrument, ratio);
    assert!(matches!(
        source.append_event_in_order(&first, IdentityScope::Account),
        Err(StoreError::SplitConflict { .. })
    ));
    record_split_aliases(&source, refs.instrument);
    source
        .append_event_in_order(&first, IdentityScope::Source)
        .unwrap();
    source
        .append_event_in_order(&second, IdentityScope::Source)
        .unwrap();
    let retry = iss_split(owner, account, refs.instrument, ratio);
    assert_eq!(
        source
            .append_event_in_order(&retry, IdentityScope::Source)
            .unwrap(),
        iaam_store::journal::Appended::Duplicate { existing: first.id }
    );
    let mut reversal = first.clone();
    reversal.id = EventId::new_random();
    reversal.relation = Relation::Reversal { target: first.id };
    reversal.idempotency_key = None;
    reversal.provenance = deposit(owner, account, 4, 1).provenance;
    source
        .append_event_in_order(&reversal, IdentityScope::Source)
        .unwrap();

    let bundle = source.export_bundle(owner).unwrap();
    let archive = serde_json::to_string(&bundle).unwrap();
    let bundle: Bundle = serde_json::from_str(&archive).unwrap();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();
    assert_eq!(
        restored.load_events(owner).unwrap(),
        source.load_events(owner).unwrap()
    );
    assert!(matches!(
        restored.append_event_in_order(&retry, IdentityScope::Source),
        Err(StoreError::SplitConflict { .. })
    ));
    assert_eq!(
        restored.import_bundle(&bundle).unwrap(),
        ImportOutcome::Applied {
            inserted: 0,
            duplicates: 5
        }
    );
}

#[test]
fn a_split_boundary_refusal_survives_the_same_v8_bundle_as_plain_refused_rows() {
    let (mut source, owner, account, _) = populated();
    let refs = BondReferenceData::new();
    refs.register_in(&source, owner);
    let day = date!(2026 - 06 - 15);
    let row = |name: &str, split| RefusedRow {
        key: SourceRowKey {
            source: MOEX_ISS_SPLIT_SOURCE,
            row: RowName::Given(name.to_owned()),
        },
        dimensions: [Dimension::Positions].into(),
        split,
    };
    for (sequence, refused) in [
        (2, row("plain", None)),
        (
            3,
            row(
                "dated",
                Some(SplitRefusal {
                    instrument: refs.instrument,
                    effective_date: day,
                    reason: SplitRefusalReason::LotNotRepresentable,
                }),
            ),
        ),
    ] {
        let mut event = bond_event(
            owner,
            account,
            sequence,
            EventKind::ImportCoverageGap {
                period: AssertionPeriod::between(day, day).unwrap(),
                dimensions: [Dimension::Positions].into(),
                refused: 1,
                rows: vec![refused],
            },
            vec![],
        );
        event.dates = EventDates::empty();
        event.validate_structure().unwrap();
        source
            .append_event_in_order(&event, IdentityScope::Source)
            .unwrap();
    }

    let encoded = serde_json::to_value(source.export_bundle(owner).unwrap()).unwrap();
    assert_eq!(
        encoded["bundle_version"],
        iaam_store::bundle::BUNDLE_VERSION
    );
    let gap_rows: Vec<_> = encoded["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|event| event["kind"]["ImportCoverageGap"]["rows"].as_array())
        .flatten()
        .collect();
    assert_eq!(gap_rows.len(), 2);
    assert_eq!(
        gap_rows
            .iter()
            .filter(|row| row.get("split").is_some())
            .count(),
        1,
        "only the dated refusal may change the legacy checksum representation"
    );

    let mut restored = SqliteStore::open_in_memory().unwrap();
    let bundle: Bundle = serde_json::from_value(encoded).unwrap();
    assert_eq!(
        bundle.instruments.len(),
        1,
        "the refusal is the only reference"
    );
    restored.import_bundle(&bundle).unwrap();
    assert_eq!(
        restored.load_events(owner).unwrap(),
        source.load_events(owner).unwrap()
    );
}

fn legacy_split_conversion(
    owner: OwnerId,
    account: AccountId,
    refs: &BondReferenceData,
    day: time::Date,
) -> Event {
    let quantity = |value| Quantity(Dec::new(rust_decimal::Decimal::from(value)));
    bond_event(
        owner,
        account,
        2,
        EventKind::CorporateAction {
            action: CorporateAction::Conversion {
                predecessor: refs.instrument,
                successor: refs.instrument,
                custody: refs.custody,
                ratio: quantity(10).0,
                quantity_in: quantity(2),
                quantity_out: quantity(20),
                fractional: FractionalTreatment::NotApplicable,
                compensation: None,
                effective_date: day,
                record_date: None,
                grounds: None,
                basis_transfer: BasisTransferRule::CarryOver,
            },
        },
        vec![
            Leg::security(account, refs.custody, refs.instrument, quantity(-2)),
            Leg::security(account, refs.custody, refs.instrument, quantity(20)),
        ],
    )
}

#[test]
fn concurrent_split_and_legacy_conversion_cannot_both_take_effect() {
    use std::path::PathBuf;
    use std::sync::mpsc::channel;
    use std::thread;
    use std::time::Duration;

    use iaam_core::event::kind::OpeningAssertions;
    use iaam_store::journal::Appended;

    struct TempDatabase(PathBuf);
    impl Drop for TempDatabase {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("sqlite-wal"));
            let _ = std::fs::remove_file(self.0.with_extension("sqlite-shm"));
        }
    }

    for split_wins in [true, false] {
        let (mut source, owner, account, _) = populated();
        let refs = BondReferenceData::new();
        refs.register_in(&source, owner);
        record_split_aliases(&source, refs.instrument);
        let split = iss_split(
            owner,
            account,
            refs.instrument,
            SplitRatio::new(1, 10).unwrap(),
        );
        let day = split.order.date();
        let mut conversion = legacy_split_conversion(owner, account, &refs, day);
        conversion.dates = EventDates::empty();
        conversion.validate_structure().unwrap();
        let quantity = Quantity(Dec::new(rust_decimal::Decimal::from(2)));
        let mut opening = bond_event(
            owner,
            account,
            0,
            EventKind::OpeningPosition {
                instrument: refs.instrument,
                quantity,
                cost_basis: None,
                assertions: OpeningAssertions::default(),
            },
            vec![Leg::security(
                account,
                refs.custody,
                refs.instrument,
                quantity,
            )],
        );
        opening.dates = EventDates::empty();
        opening.order = EffectiveOrder::new(day.previous_day().unwrap(), 0);
        source
            .append_event_in_order(&opening, IdentityScope::Account)
            .unwrap();

        let (winner, loser) = if split_wins {
            (split, conversion)
        } else {
            (conversion, split)
        };
        let winner_id = winner.id;
        let loser_id = loser.id;
        let path = TempDatabase(std::env::temp_dir().join(format!(
            "iaam-store-split-concurrent-{}.sqlite",
            owner.inner()
        )));
        let mut first = SqliteStore::open(&path.0).unwrap();
        first
            .import_bundle(&source.export_bundle(owner).unwrap())
            .unwrap();
        let mut second = SqliteStore::open(&path.0).unwrap();
        let (start_tx, start_rx) = channel();
        let (busy_tx, busy_rx) = channel();
        let (retry_tx, retry_rx) = channel();
        let grace = Duration::from_secs(5);
        second
            .connection_mut()
            .busy_handler(Some(move |attempt| {
                // No sleeps: prove SQLite actually saw the competing lock, then
                // retry only after the first writer has committed.
                attempt == 0 && busy_tx.send(()).is_ok() && retry_rx.recv_timeout(grace).is_ok()
            }))
            .unwrap();

        let competing = thread::spawn(move || {
            start_rx
                .recv_timeout(grace)
                .expect("first writer holds the lock");
            second.append_event_in_order(&loser, IdentityScope::Account)
        });
        let winning_result = first.with_immediate_transaction(
            |error| error,
            |tx| {
                let written = tx.append_event_in_order_within(&winner, IdentityScope::Account)?;
                start_tx.send(()).unwrap();
                busy_rx
                    .recv_timeout(grace)
                    .expect("second connection hit SQLITE_BUSY");
                Ok(written)
            },
        );
        retry_tx.send(()).unwrap();
        assert_eq!(
            winning_result.unwrap(),
            Appended::Inserted { id: winner_id }
        );
        let refused = competing.join().unwrap();
        assert!(
            matches!(refused, Err(StoreError::SplitConflict { .. })),
            "split_wins={split_wins}: {refused:?}"
        );

        let journal = first.load_events(owner).unwrap();
        assert!(!journal.iter().any(|event| event.id == loser_id));
        let effective = iaam_core::event::correction::resolve(&journal).unwrap();
        let actions: Vec<_> = effective
            .iter()
            .filter_map(|event| {
                matches!(event.kind, EventKind::CorporateAction { .. }).then_some(event.id)
            })
            .collect();
        assert_eq!(actions, [winner_id]);
    }
}

#[test]
fn split_guard_refuses_remaps_and_overlapping_effects_but_accepts_a_batch_correction() {
    let (mut source, owner, account, _) = populated();
    let refs = BondReferenceData::new();
    refs.register_in(&source, owner);
    let ratio = SplitRatio::new(1, 10).unwrap();
    let original = iss_split(owner, account, refs.instrument, ratio);
    record_split_aliases(&source, refs.instrument);
    source
        .append_event_in_order(&original, IdentityScope::Account)
        .unwrap();
    for changed in [
        iss_split(owner, account, refs.successor, ratio),
        iss_split(
            owner,
            account,
            refs.instrument,
            SplitRatio::new(1, 11).unwrap(),
        ),
    ] {
        assert!(matches!(
            source.append_event_in_order(&changed, IdentityScope::Account),
            Err(StoreError::SplitConflict { .. })
        ));
    }
    let conversion = legacy_split_conversion(owner, account, &refs, original.order.date());
    let mut target = SqliteStore::open_in_memory().unwrap();
    target
        .import_bundle(&source.export_bundle(owner).unwrap())
        .unwrap();
    assert!(matches!(
        source.append_event_in_order(&conversion, IdentityScope::Account),
        Err(StoreError::SplitConflict { .. })
    ));
    assert_eq!(source.load_events(owner).unwrap().len(), 3);

    let mut reversal = deposit(owner, account, 4, 0);
    reversal.relation = Relation::Reversal {
        target: original.id,
    };
    source
        .with_immediate_transaction(
            |error| error,
            |tx| {
                tx.load_events_for_append_within(owner)?;
                tx.append_events_in_order_within(
                    &[conversion.clone(), reversal],
                    IdentityScope::Account,
                )
            },
        )
        .unwrap();
    assert_eq!(source.load_events(owner).unwrap().len(), 5);
    target
        .import_bundle(&source.export_bundle(owner).unwrap())
        .unwrap();
    assert_eq!(
        target.load_events(owner).unwrap(),
        source.load_events(owner).unwrap()
    );
    // The restored archive keeps the same one effect: the proven conversion
    // replaces the retracted ISS fact, so nothing about the position is hidden
    // by the round trip.
    let journal = target.load_events(owner).unwrap();
    let restored = iaam_core::event::correction::resolve(&journal).expect("effective history");
    let actions: Vec<_> = restored
        .iter()
        .filter_map(|event| {
            matches!(event.kind, EventKind::CorporateAction { .. }).then_some(event.id)
        })
        .collect();
    assert_eq!(actions, [conversion.id]);

    // An independent archive has the conversion but not the reversal; the
    // destination must refuse the merge rather than keep both effects.
    let mut independent = SqliteStore::open_in_memory().unwrap();
    let mut bundle = source.export_bundle(owner).unwrap();
    bundle.events.retain(|event| {
        !matches!(event.relation, Relation::Reversal { .. }) && event.id != original.id
    });
    bundle.checksum = bundle.compute_checksum();
    independent.import_bundle(&bundle).unwrap();
    let other_split = iss_split(owner, account, refs.instrument, ratio);
    assert!(matches!(
        independent.append_event_in_order(&other_split, IdentityScope::Account),
        Err(StoreError::SplitConflict { .. })
    ));
    let mut standalone = source.export_bundle(owner).unwrap();
    standalone.events.retain(|event| event.id == original.id);
    standalone.checksum = standalone.compute_checksum();
    assert!(matches!(
        independent.import_bundle(&standalone),
        Err(StoreError::SplitConflict { .. })
    ));
}

/// One event of each new kind. The test must fail when
/// a member is added to the family: an archive that has lost a fact looks intact.
fn every_new_fact(owner: OwnerId, account: AccountId, refs: &BondReferenceData) -> Vec<Event> {
    let instrument = refs.instrument;
    let successor = refs.successor;
    let custody = refs.custody;
    let submission = OfferSubmissionId::new_random();
    let money = |minor| Money::new(PostedMinor::new(minor), CurrencyCode::Rub);
    // `rust_decimal` is not a dependency of this crate, and adding it
    // just for the test would modify Cargo.toml, which is the policy file. The number
    // arrives through the same serde that the storage reads it with.
    let dec = |text: &str| serde_json::from_str::<Dec>(text).unwrap();
    let qty = |text: &str| Quantity(dec(text));
    let per_unit = |text: &str| PerUnitAmount::new(dec(text), CurrencyCode::Rub);

    vec![
        bond_event(
            owner,
            account,
            10,
            EventKind::CorporateAction {
                action: CorporateAction::PartialRedemption {
                    instrument,
                    custody: Some(custody),
                    quantity: qty("10"),
                    principal_returned_per_unit: per_unit("200"),
                    compensation: money(200_000),
                    effective_date: date!(2026 - 06 - 15),
                    record_date: Some(date!(2026 - 06 - 13)),
                    grounds: Some("issuer decision no. 4".to_owned()),
                    basis_allocation: iaam_core::event::allocation::BasisAllocation::default(),
                },
            },
            vec![Leg::principal(account, instrument, money(200_000))],
        ),
        bond_event(
            owner,
            account,
            11,
            EventKind::CorporateAction {
                action: CorporateAction::Redemption {
                    instrument,
                    custody: Some(custody),
                    quantity: qty("10"),
                    principal_returned_per_unit: iaam_core::money::ReturnedPrincipal::PerUnit(
                        per_unit("800"),
                    ),
                    compensation: money(800_000),
                    effective_date: date!(2026 - 06 - 15),
                    record_date: None,
                    grounds: None,
                },
            },
            vec![
                Leg::principal(account, instrument, money(800_000)),
                Leg::security(account, custody, instrument, qty("-10")),
            ],
        ),
        bond_event(
            owner,
            account,
            12,
            EventKind::CorporateAction {
                action: CorporateAction::Conversion {
                    predecessor: instrument,
                    successor,
                    custody,
                    ratio: Dec::one(),
                    quantity_in: qty("10"),
                    quantity_out: qty("10"),
                    fractional: FractionalTreatment::NotApplicable,
                    compensation: None,
                    effective_date: date!(2026 - 06 - 15),
                    record_date: None,
                    grounds: None,
                    basis_transfer: BasisTransferRule::CarryOver,
                },
            },
            vec![
                Leg::security(account, custody, instrument, qty("-10")),
                Leg::security(account, custody, successor, qty("10")),
            ],
        ),
        bond_event(
            owner,
            account,
            13,
            EventKind::OfferExercise {
                action: OfferExerciseAction::Submitted {
                    submission,
                    window: OfferWindowId::new_random(),
                    instrument,
                    quantity: qty("10"),
                },
            },
            Vec::new(),
        ),
        bond_event(
            owner,
            account,
            14,
            EventKind::OfferExercise {
                action: OfferExerciseAction::Cancelled {
                    submission,
                    quantity: qty("4"),
                },
            },
            Vec::new(),
        ),
        bond_event(
            owner,
            account,
            15,
            EventKind::OfferExercise {
                action: OfferExerciseAction::Settled {
                    submission,
                    instrument,
                    custody,
                    quantity: qty("6"),
                    gross: money(600_000),
                    fee: Some(money(1_000)),
                    accrued_interest: Some(money(12_345)),
                },
            },
            vec![
                Leg::cash(account, money(611_345)),
                Leg::security(account, custody, instrument, qty("-6")),
            ],
        ),
        bond_event(
            owner,
            account,
            16,
            EventKind::Income {
                instrument: Some(instrument),
                gross: money(70_000),
                kind: Some(IncomeKind::Coupon),
            },
            vec![Leg::cash(account, money(70_000))],
        ),
        bond_event(
            owner,
            account,
            17,
            EventKind::CorporateAction {
                action: CorporateAction::Redemption {
                    instrument,
                    custody: None,
                    quantity: qty("10"),
                    principal_returned_per_unit: iaam_core::money::ReturnedPrincipal::PerUnit(
                        per_unit("800"),
                    ),
                    compensation: money(800_000),
                    effective_date: date!(2026 - 06 - 15),
                    record_date: None,
                    grounds: None,
                },
            },
            vec![
                Leg::principal(account, instrument, money(800_000)),
                Leg::security_without_custody(account, instrument, qty("-10")),
            ],
        ),
        bond_event(
            owner,
            account,
            18,
            EventKind::CorporateAction {
                action: CorporateAction::Redemption {
                    instrument,
                    custody: None,
                    quantity: qty("3"),
                    principal_returned_per_unit: iaam_core::money::ReturnedPrincipal::Posted(
                        money(100),
                    ),
                    compensation: money(100),
                    effective_date: date!(2026 - 06 - 15),
                    record_date: None,
                    grounds: None,
                },
            },
            vec![
                Leg::principal(account, instrument, money(100)),
                Leg::security_without_custody(account, instrument, qty("-3")),
            ],
        ),
    ]
}

#[test]
fn a_bundle_round_trip_keeps_the_new_facts() {
    // An archive that has lost a new fact looks intact—and will be detected
    // only during restoration, when the original database is no longer available.
    let (mut source, owner, account, _) = populated();
    let refs = BondReferenceData::new();
    refs.register_in(&source, owner);
    let facts = every_new_fact(owner, account, &refs);
    for event in &facts {
        source.append_event(event, IdentityScope::Source).unwrap();
    }

    let bundle = source.export_bundle(owner).unwrap();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    // Genuinely empty: no pre-seeding. The bundle's own custody_places and
    // instruments sections are what makes a security leg writable here.
    restored.import_bundle(&bundle).unwrap();

    assert_eq!(
        restored.load_events(owner).unwrap(),
        source.load_events(owner).unwrap()
    );
    let stored = restored.load_events(owner).unwrap();
    for event in &facts {
        assert!(
            stored.iter().any(|kept| kept == event),
            "fact {} did not survive a round trip through the archive",
            event.kind.discriminant()
        );
    }
}

// --- Task 7: reference data a restore into an empty database needs -------

/// A store holding exactly one event that names an instrument and a custody
/// place: `every_new_fact`'s first fact, `PartialRedemption`, references
/// both through its `CorporateAction` variant regardless of what its legs
/// carry (`Event::referenced_custodies` matches the variant, not the legs).
fn a_store_holding_one_security_event() -> (SqliteStore, OwnerId, BondReferenceData) {
    let (mut store, owner, account, _) = populated();
    let refs = BondReferenceData::new();
    refs.register_in(&store, owner);
    let event = every_new_fact(owner, account, &refs)
        .into_iter()
        .next()
        .expect("every_new_fact always yields at least one fact");
    store.append_event(&event, IdentityScope::Source).unwrap();
    (store, owner, refs)
}

/// A bundle as the previous build produced it: no `custody_places` key, no
/// `instruments` key. Produced with the version-1 serialiser — `git stash`
/// on this change, `cargo test -p iaam-store --test _tmp -- --nocapture`
/// against a throwaway test exporting a store with one invented cash-in
/// event, paste, `git stash pop`, delete the throwaway test — rather than by
/// exporting with the current code and deleting the two keys: that would
/// yield `bundle_version: 2` and a checksum that never matched anything
/// real, proving only that a version-2 object with empty skipped fields
/// works, which is not the claim. Every value below — the owner, the
/// account, the event — is invented; none of it is derived from a real
/// export.
const ARCHIVE_WITHOUT_REFERENCE_SECTIONS: &str = r#"{"bundle_version":1,"schema_version":1,"exported_at":"2026-09-09T08:31:19.115697019Z","owner":"1a85610c-2e6f-4844-999a-cad3bf831ef8","events":[{"id":"072ca098-ea42-489e-b8ba-313e5d117b92","owner":"1a85610c-2e6f-4844-999a-cad3bf831ef8","account":"37a8b6c4-3d54-4e07-a9fa-fa9509a03cfd","kind":{"CashIn":{"amount":{"amount":150000,"currency":"Rub"}}},"dates":{"trade":null,"settled":null,"cash_posted":[2026,91],"entitlement":null,"paid":null,"tax_period_override":null},"order":{"date":[2026,91],"source_time":null,"sequence":1},"legs":[{"kind":"Cash","account":"37a8b6c4-3d54-4e07-a9fa-fa9509a03cfd","custody":null,"instrument":null,"money":{"amount":150000,"currency":"Rub"},"quantity":null}],"provenance":{"source":"4351072a-7e4e-44c9-bf5d-3462f8cf30ec","raw_hash":"3333333333333333333333333333333333333333333333333333333333333333","parser_version":"manual/1","source_operation_id":null,"row":null},"relation":"None","confidence":"Known","idempotency_key":null}],"accounts":[{"id":"37a8b6c4-3d54-4e07-a9fa-fa9509a03cfd","title":"Main","institution":"Broker One"}],"contours":[{"contour":"0cc213b0-cf7b-4d45-b6b8-b563ba04e078","version":1,"title":"My portfolio","accounts":["37a8b6c4-3d54-4e07-a9fa-fa9509a03cfd"]}],"checksum":"286f4c4daa9115c206e3dff80b2f6806d2cb7a39ecbc765f144363f0f1bcad5d"}"#;

#[test]
fn an_archive_written_before_the_reference_sections_still_verifies() {
    // A bundle as the previous build produced it: no custody_places key, no
    // instruments key. Deserialising it must yield empty sections, and its
    // checksum must still match — a section nobody wrote contributes no bytes.
    let bundle: Bundle = serde_json::from_str(ARCHIVE_WITHOUT_REFERENCE_SECTIONS)
        .expect("an old archive still reads");
    assert!(bundle.custody_places.is_empty());
    assert!(bundle.instruments.is_empty());
    assert_eq!(bundle.checksum, bundle.compute_checksum());
}

#[test]
fn a_tampered_custody_place_breaks_the_checksum() {
    let (store, owner, _refs) = a_store_holding_one_security_event();
    let mut bundle = store.export_bundle(owner).expect("export");
    assert!(!bundle.custody_places.is_empty());
    bundle.custody_places[0].title.push_str(" (substituted)");
    assert_ne!(bundle.checksum, bundle.compute_checksum());
}

#[test]
fn broker_block_survives_bundle_restore() {
    let (store, owner, refs) = a_store_holding_one_security_event();
    store
        .update_blocked_tca_flag(refs.instrument, "tinkoff:uid:invented", true)
        .unwrap();
    let bundle = store.export_bundle(owner).unwrap();
    assert!(
        bundle
            .instruments
            .iter()
            .find(|row| row.id == refs.instrument.inner())
            .unwrap()
            .blocked_tca_flag
    );
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();
    assert!(
        restored
            .instrument(refs.instrument)
            .unwrap()
            .unwrap()
            .blocked_tca_flag
    );
}

#[test]
fn restored_broker_handle_evidence_can_clear_without_clearing_another_handle() {
    let (store, owner, refs) = a_store_holding_one_security_event();
    store
        .update_blocked_tca_flag(refs.instrument, "tinkoff:uid:blocked", true)
        .unwrap();
    store
        .update_blocked_tca_flag(refs.instrument, "tinkoff:uid:ordinary", false)
        .unwrap();
    let bundle = store.export_bundle(owner).unwrap();
    let section = bundle
        .instruments
        .iter()
        .find(|row| row.id == refs.instrument.inner())
        .unwrap();
    assert_eq!(section.broker_block_flags.len(), 2);
    let json = serde_json::to_string(&bundle).unwrap();
    let decoded: Bundle = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.checksum, decoded.compute_checksum());
    let mut tampered = decoded.clone();
    tampered
        .instruments
        .iter_mut()
        .find(|row| row.id == refs.instrument.inner())
        .unwrap()
        .broker_block_flags
        .insert("tinkoff:uid:ordinary".into(), true);
    assert_ne!(tampered.checksum, tampered.compute_checksum());
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&decoded).unwrap();
    assert_eq!(
        restored.export_bundle(owner).unwrap().instruments,
        bundle.instruments
    );
    restored
        .update_blocked_tca_flag(refs.instrument, "tinkoff:uid:ordinary", false)
        .unwrap();
    assert!(
        restored
            .instrument(refs.instrument)
            .unwrap()
            .unwrap()
            .blocked_tca_flag
    );
    restored
        .update_blocked_tca_flag(refs.instrument, "tinkoff:uid:blocked", false)
        .unwrap();
    assert!(
        !restored
            .instrument(refs.instrument)
            .unwrap()
            .unwrap()
            .blocked_tca_flag
    );
}

#[test]
fn an_old_aggregate_only_bundle_keeps_its_flag_until_a_handle_is_refreshed() {
    let (store, owner, refs) = a_store_holding_one_security_event();
    let mut bundle = store.export_bundle(owner).unwrap();
    bundle.schema_version = 17;
    bundle
        .instruments
        .iter_mut()
        .find(|row| row.id == refs.instrument.inner())
        .unwrap()
        .blocked_tca_flag = true;
    bundle.checksum = bundle.compute_checksum();
    let json = serde_json::to_string(&bundle).unwrap();
    assert!(!json.contains("broker_block_flags"));
    let decoded: Bundle = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.checksum, decoded.compute_checksum());
    assert!(
        decoded
            .instruments
            .iter()
            .all(|row| row.broker_block_flags.is_empty())
    );
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&decoded).unwrap();
    assert!(
        restored
            .instrument(refs.instrument)
            .unwrap()
            .unwrap()
            .blocked_tca_flag
    );
    restored
        .update_blocked_tca_flag(refs.instrument, "tinkoff:uid:known", false)
        .unwrap();
    assert!(
        !restored
            .instrument(refs.instrument)
            .unwrap()
            .unwrap()
            .blocked_tca_flag
    );
}

#[test]
fn restoring_older_handle_evidence_does_not_overwrite_a_live_instrument() {
    let (source, owner, refs) = a_store_holding_one_security_event();
    source
        .update_blocked_tca_flag(refs.instrument, "tinkoff:uid:archived", true)
        .unwrap();
    let bundle = source.export_bundle(owner).unwrap();
    let mut target = SqliteStore::open_in_memory().unwrap();
    let record = source.instrument(refs.instrument).unwrap().unwrap();
    target.upsert_instrument(&record).unwrap();
    target
        .update_blocked_tca_flag(refs.instrument, "tinkoff:uid:live", false)
        .unwrap();
    target.import_bundle(&bundle).unwrap();
    assert!(
        !target
            .instrument(refs.instrument)
            .unwrap()
            .unwrap()
            .blocked_tca_flag
    );
    let exported = target.export_bundle(owner).unwrap();
    let flags = &exported
        .instruments
        .iter()
        .find(|row| row.id == refs.instrument.inner())
        .unwrap()
        .broker_block_flags;
    assert_eq!(flags.len(), 1);
    assert_eq!(flags.get("tinkoff:uid:live"), Some(&false));
    assert!(!flags.contains_key("tinkoff:uid:archived"));
}

#[test]
fn a_restore_does_not_overwrite_an_instrument_already_in_the_target() {
    // Instruments are global reference data shared with whatever else the
    // target database holds. Unlike accounts and custody places, which are
    // the owner's own and do update on conflict, an archive supplies what is
    // missing and never overwrites what is there: `ON CONFLICT DO NOTHING`.
    let (store, owner, refs) = a_store_holding_one_security_event();
    let bundle = store.export_bundle(owner).expect("export");
    assert!(
        bundle
            .instruments
            .iter()
            .any(|section| section.id == refs.instrument.inner())
    );

    let mut restored = SqliteStore::open_in_memory().unwrap();
    // A live market sync already knows this instrument, under a title the
    // archive does not carry.
    restored
        .upsert_instrument(&InstrumentRecord {
            id: refs.instrument,
            kind: None,
            symbol: "TESTBOND".to_owned(),
            title: "Already Known Title".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
            blocked_tca_flag: false,
        })
        .unwrap();

    restored.import_bundle(&bundle).unwrap();

    let after = restored
        .instrument(refs.instrument)
        .unwrap()
        .expect("the instrument is still there");
    assert_eq!(
        after.title, "Already Known Title",
        "the archive's own title for this instrument must not overwrite what \
         the target already had"
    );
}

#[test]
fn a_security_event_restores_into_a_genuinely_empty_store() {
    // The claim this task exists to prove: a bundle holding one security
    // leg restores into a database with no custody place and no instrument
    // in it at all — no pre-seeding, no market sync first.
    let (store, owner, _refs) = a_store_holding_one_security_event();
    let bundle = store.export_bundle(owner).expect("export");
    assert!(!bundle.custody_places.is_empty());
    assert!(!bundle.instruments.is_empty());

    let mut restored = SqliteStore::open_in_memory().unwrap();
    let outcome = restored
        .import_bundle(&bundle)
        .expect("a bundle carrying its own reference data must restore into an empty store");
    assert_eq!(
        outcome,
        ImportOutcome::Applied {
            inserted: bundle.events.len(),
            duplicates: 0
        }
    );
}

#[test]
fn a_lineage_chain_two_deep_imports_regardless_of_the_sections_own_order() {
    // instruments.lineage_parent is a self-referencing foreign key: an
    // instrument whose parent is also in the bundle's instruments section
    // must be inserted after it. Symbols are chosen so ORDER BY symbol (the
    // closure query's own order) lists the child before the parent before
    // the grandparent — the worst order for a single insertion pass, and
    // exactly the case a naive one-level-of-indirection fix would miss.
    let (mut store, owner, account, _) = populated();
    let grandparent = InstrumentId::new_random();
    let parent = InstrumentId::new_random();
    let child = InstrumentId::new_random();
    store
        .upsert_instrument(&InstrumentRecord {
            id: grandparent,
            kind: None,
            symbol: "CCC-GRANDPARENT".to_owned(),
            title: "Grandparent Bond".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
            blocked_tca_flag: false,
        })
        .unwrap();
    store
        .upsert_instrument(&InstrumentRecord {
            id: parent,
            kind: None,
            symbol: "BBB-PARENT".to_owned(),
            title: "Parent Bond".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: Some(Lineage {
                parent: grandparent,
                reason: LineageReason::Replacement,
            }),
            metadata: None,
            blocked_tca_flag: false,
        })
        .unwrap();
    store
        .upsert_instrument(&InstrumentRecord {
            id: child,
            kind: None,
            symbol: "AAA-CHILD".to_owned(),
            title: "Child Bond".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: Some(Lineage {
                parent,
                reason: LineageReason::Replacement,
            }),
            metadata: None,
            blocked_tca_flag: false,
        })
        .unwrap();

    let event = Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::Income {
            instrument: Some(child),
            gross: Money::new(PostedMinor::new(1_000), CurrencyCode::Rub),
            kind: Some(IncomeKind::Coupon),
        },
        dates: EventDates::for_cash(CashPostedDate(date!(2026 - 07 - 01))),
        order: EffectiveOrder::new(date!(2026 - 07 - 01), 30),
        legs: vec![Leg::cash(
            account,
            Money::new(PostedMinor::new(1_000), CurrencyCode::Rub),
        )],
        provenance: Provenance::new(
            SourceId::new_random(),
            RawHash::parse(&"6".repeat(64)).unwrap(),
            ParserVersion("manual/1".into()),
        ),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: None,
    };
    store.append_event(&event, IdentityScope::Source).unwrap();

    let bundle = store.export_bundle(owner).unwrap();
    let ids: Vec<uuid::Uuid> = bundle
        .instruments
        .iter()
        .map(|section| section.id)
        .collect();
    assert!(ids.contains(&child.inner()), "the named instrument travels");
    assert!(
        ids.contains(&parent.inner()),
        "lineage_parent must be walked one level"
    );
    assert!(
        ids.contains(&grandparent.inner()),
        "lineage_parent must be walked transitively, not just one level"
    );
    assert_eq!(
        bundle.instruments[0].id,
        child.inner(),
        "ORDER BY symbol must put the child ahead of its own parent, or this \
         test is not exercising the ordering fix at all"
    );

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored
        .import_bundle(&bundle)
        .expect("a lineage chain two deep must import regardless of the section's own order");
    let restored_child = restored
        .instrument(child)
        .unwrap()
        .expect("child instrument restored");
    let restored_parent = restored
        .instrument(parent)
        .unwrap()
        .expect("parent instrument restored");
    assert_eq!(restored_child.lineage.map(|l| l.parent), Some(parent));
    assert_eq!(restored_parent.lineage.map(|l| l.parent), Some(grandparent));
}

// --- Task 10: relation_target carries no key, deferred or otherwise -------

#[test]
fn a_bundle_whose_replacement_precedes_its_target_imports_cleanly() {
    // An earlier draft of the design gave `relation_target` a deferred
    // `(owner, relation_target)` key so a bundle could import a graph whose
    // replacement precedes its target. That key was removed: `events` has no
    // key on `relation_target` at all, deferred or not, so there is nothing
    // left to order around — a replacement ahead of its target in the
    // bundle's event list must import exactly as cleanly as one behind it.
    let (source, owner, account, _) = populated();
    let target = deposit(owner, account, 3, 100_000);
    let replacement = Event {
        relation: Relation::Replacement { target: target.id },
        ..deposit(owner, account, 4, 100_000)
    };

    let mut bundle = source.export_bundle(owner).unwrap();
    bundle.events = vec![replacement.clone(), target.clone()];
    bundle.checksum = bundle.compute_checksum();

    let mut restored = SqliteStore::open_in_memory().unwrap();
    let outcome = restored
        .import_bundle(&bundle)
        .expect("a replacement ahead of its target must not be refused");
    assert_eq!(
        outcome,
        ImportOutcome::Applied {
            inserted: 2,
            duplicates: 0
        }
    );
}

#[test]
fn a_bundle_import_of_a_replacement_naming_a_target_it_never_held_succeeds() {
    // The journal has a named state for a correction whose target it does
    // not hold: `resolve_with_unheld_targets` resolves such a chain and
    // `HistoryAct::Arrived` publishes it — a fact naming a target outside the
    // journal is where its history begins. A key on `relation_target` would
    // make that state unwritable by any path, including a bundle import, so
    // this must succeed rather than merely survive.
    let (source, owner, account, _) = populated();
    let unheld_target = EventId::new_random();
    let replacement = Event {
        relation: Relation::Replacement {
            target: unheld_target,
        },
        ..deposit(owner, account, 3, 100_000)
    };

    let mut bundle = source.export_bundle(owner).unwrap();
    bundle.events.push(replacement.clone());
    bundle.checksum = bundle.compute_checksum();

    let mut restored = SqliteStore::open_in_memory().unwrap();
    let outcome = restored
        .import_bundle(&bundle)
        .expect("an unheld target must not be a reason to refuse the import");
    assert_eq!(
        outcome,
        ImportOutcome::Applied {
            inserted: 3,
            duplicates: 0
        }
    );
    let stored = restored.load_events(owner).unwrap();
    assert!(stored.iter().any(|kept| kept.id == replacement.id));
}

#[test]
fn an_import_of_an_event_carrying_import_session_and_rule_identifiers_the_bundle_does_not_hold_succeeds()
 {
    // `import_session` and `settled_by_rule` look like foreign keys and are
    // deliberately not: the bundle carries events, accounts and contours and
    // nothing else (design §4.1), so an archive restore must not depend on
    // an import session or a classification rule existing anywhere.
    let (source, owner, account, _) = populated();
    let session = ImportSessionId::new_random();
    let rule = ClassificationRuleId::new_random();
    let event = Event {
        provenance: Provenance::new(
            SourceId::new_random(),
            RawHash::parse(&"5".repeat(64)).unwrap(),
            ParserVersion("manual/1".into()),
        )
        .with_import_session(session)
        .with_rule_settlement(RuleSettlement::Rule { rule, version: 1 }),
        ..deposit(owner, account, 3, 50_000)
    };

    let mut bundle = source.export_bundle(owner).unwrap();
    bundle.events.push(event.clone());
    bundle.checksum = bundle.compute_checksum();

    let mut restored = SqliteStore::open_in_memory().unwrap();
    let outcome = restored
        .import_bundle(&bundle)
        .expect("neither import_session nor settled_by_rule is a foreign key");
    assert_eq!(
        outcome,
        ImportOutcome::Applied {
            inserted: 3,
            duplicates: 0
        }
    );
    let stored = restored.load_events(owner).unwrap();
    let kept = stored
        .iter()
        .find(|kept| kept.id == event.id)
        .expect("the event carrying the dangling identifiers was imported");
    assert_eq!(kept.provenance.import_session(), Some(session));
    assert_eq!(
        kept.provenance.rule_settlement(),
        Some(&RuleSettlement::Rule { rule, version: 1 })
    );
}

// --- iaam-k3gh.9.2: the owner's decisions travel --------------------------

/// A minimal, always-valid classification rule: one condition
/// (`description_contains`) and an outcome (`external_flow`) that needs none
/// of the fields the schema's `CHECK` makes conditional on the others.
fn invented_classification_rule() -> NewRule {
    NewRule {
        counterparty_account: None,
        description_contains: Some("Coffee".to_owned()),
        source_kind: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        movement: None,
        outcome_kind: "external_flow".to_owned(),
        to_account: None,
        fee_origin: None,
        income_kind: None,
    }
}

/// A store touching every table iaam-k3gh.9.2 carries: account aliases, a
/// scope exclusion, a transfer statement with a partner, a retirement
/// history two revisions deep, a declined account name, a recorded decision,
/// a category group and category, a classification rule that has been
/// amended once (so `retired_at` and `replaces` are both exercised), a
/// category rule amended the same way, and the category-assignment
/// projection rebuilt over an event that matches it.
///
/// Every value here is invented for this test; none of it is derived from a
/// real export.
fn owner_decisions_fixture() -> (SqliteStore, OwnerId, AccountId, uuid::Uuid) {
    let (mut store, owner, account, _contour) = populated();
    let partner = AccountId::new_random();
    store
        .upsert_account(&AccountRecord {
            id: partner,
            owner,
            title: "Savings".into(),
            institution: None,
        })
        .unwrap();

    store
        .replace_account_aliases(
            owner,
            account,
            &[AccountAliasRecord {
                value: "**** 0001".into(),
                interval: AliasInterval {
                    valid_from: date!(2026 - 01 - 01),
                    valid_to: None,
                },
            }],
        )
        .unwrap();

    store
        .record_account_scope_exclusion(
            owner,
            &AccountScopeExclusionRecord {
                account: partner,
                reason: "a gift card, not really his money".into(),
            },
        )
        .unwrap();

    store
        .record_account_transfer_statement(owner, account, &[partner])
        .unwrap();

    // Two revisions: a retirement, then its withdrawal — the append-only
    // history a round trip must keep both rows of.
    store
        .record_account_retirement(
            owner,
            &AccountRetirement {
                account: partner,
                effective_on: date!(2026 - 06 - 01),
            },
        )
        .unwrap();
    store.withdraw_account_retirement(owner, partner).unwrap();

    store
        .decline_account_name(owner, "SOME BANK CARD ****9999", "not one of his cards")
        .unwrap();

    store
        .record_decision(
            owner,
            Some(PrincipalId::new_random()),
            "test_decision",
            "invented-subject",
            &serde_json::json!({"invented": true}),
            "undo_test_decision",
        )
        .unwrap();

    let group = store
        .insert_category_group_of_kind(owner, "Groceries", false)
        .unwrap();
    let category = store.insert_category(owner, group, "Coffee").unwrap();

    let rule = store
        .insert_rule(owner, invented_classification_rule())
        .unwrap();
    store
        .amend_rule(owner, rule.id, invented_classification_rule())
        .unwrap();

    let category_rule = store
        .insert_category_rule(
            owner,
            NewCategoryRule {
                matcher: CategoryMatcher::DescriptionContains {
                    text: "Coffee".to_owned(),
                },
                category,
                valid_from: None,
                valid_to: None,
            },
            None,
        )
        .unwrap();
    store
        .amend_category_rule(
            owner,
            category_rule.id,
            NewCategoryRule {
                matcher: CategoryMatcher::DescriptionContains {
                    text: "Coffee Shop".to_owned(),
                },
                category,
                valid_from: None,
                valid_to: None,
            },
        )
        .unwrap();

    let matching_event = Event {
        provenance: Provenance::new(
            SourceId::new_random(),
            RawHash::parse(&"8".repeat(64)).unwrap(),
            ParserVersion("manual/1".into()),
        )
        .with_description("Coffee Shop purchase"),
        ..deposit(owner, account, 3, 5_000)
    };
    store
        .append_event(&matching_event, IdentityScope::Source)
        .unwrap();
    let decomposed = store.rebuild_category_index(owner).unwrap();
    assert_eq!(
        decomposed, 1,
        "the fixture event must actually match the active category rule, or this test proves \
         nothing about event_category_assignments"
    );

    (store, owner, account, category)
}

#[test]
fn the_owners_decisions_round_trip_into_a_genuinely_empty_database() {
    let (source, owner, _account, _category) = owner_decisions_fixture();
    let bundle = source.export_bundle(owner).unwrap();

    assert_eq!(bundle.account_aliases.len(), 1);
    assert_eq!(bundle.account_scope_exclusions.len(), 1);
    assert_eq!(bundle.account_transfers.len(), 1);
    assert_eq!(
        bundle.account_retirements.len(),
        2,
        "both the retirement and its withdrawal must travel — the append-only history, not \
         only the state in force"
    );
    assert_eq!(bundle.declined_account_names.len(), 1);
    assert_eq!(bundle.decision_history.len(), 1);
    assert_eq!(bundle.category_groups.len(), 1);
    assert_eq!(bundle.categories.len(), 1);
    assert_eq!(
        bundle.classification_rules.len(),
        2,
        "the original rule and the one that replaced it — retirement does not delete a row"
    );
    assert_eq!(bundle.category_rules.len(), 2);
    assert_eq!(bundle.event_category_assignments.len(), 1);

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored
        .import_bundle(&bundle)
        .expect("the owner's decisions must restore into a genuinely empty database");

    let back = restored.export_bundle(owner).unwrap();
    assert_eq!(back.account_aliases, bundle.account_aliases);
    assert_eq!(
        back.account_scope_exclusions,
        bundle.account_scope_exclusions
    );
    assert_eq!(back.account_transfers, bundle.account_transfers);
    assert_eq!(back.account_retirements, bundle.account_retirements);
    assert_eq!(back.declined_account_names, bundle.declined_account_names);
    assert_eq!(back.decision_history, bundle.decision_history);
    assert_eq!(back.category_groups, bundle.category_groups);
    assert_eq!(back.categories, bundle.categories);
    assert_eq!(back.classification_rules, bundle.classification_rules);
    assert_eq!(back.category_rules, bundle.category_rules);
    assert_eq!(
        back.event_category_assignments,
        bundle.event_category_assignments
    );
}

#[test]
fn a_retired_classification_rule_is_not_live_after_a_round_trip() {
    // The failure this exists to catch: dropping `retired_at` on restore
    // would leave both the original and its replacement active, and a
    // classification computed afterward would see two rules answer to one
    // decision instead of one.
    let (source, owner, _account, _category) = owner_decisions_fixture();
    let bundle = source.export_bundle(owner).unwrap();
    let retired = bundle
        .classification_rules
        .iter()
        .find(|rule| rule.retired_at.is_some())
        .expect("amend_rule must have retired the original rule");
    assert!(retired.replaces.is_none());
    let replacement = bundle
        .classification_rules
        .iter()
        .find(|rule| rule.replaces == Some(retired.id))
        .expect("the amended rule must name the one it replaces");
    assert!(replacement.retired_at.is_none());

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();
    let active = restored.list_active_rules(owner).unwrap();
    assert_eq!(
        active.len(),
        1,
        "exactly one rule must be active after the restore, matching the source"
    );
    assert_eq!(active[0].id, ClassificationRuleId(replacement.id));
}

#[test]
fn a_withdrawn_account_retirement_is_not_in_force_after_a_round_trip() {
    // The failure this exists to catch: if only the "in force" state
    // travelled, this fixture's account has none — the retirement was
    // withdrawn — so the case worth proving is that a round trip does not
    // resurrect the withdrawn retirement by dropping the second revision.
    let (source, owner, _account, _category) = owner_decisions_fixture();
    let bundle = source.export_bundle(owner).unwrap();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();

    let in_force = restored.list_account_retirements(owner).unwrap();
    assert!(
        in_force.statements.is_empty(),
        "the retirement was withdrawn in the source; it must not be in force after restore"
    );
    assert_eq!(
        in_force.revision.0, 2,
        "the revision counter must reflect both rows the history carried, not just the one \
         in force"
    );
}

#[test]
fn declined_account_names_and_decision_history_round_trip() {
    let (source, owner, _account, _category) = owner_decisions_fixture();
    let bundle = source.export_bundle(owner).unwrap();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();

    let declined = restored.list_declined_account_names(owner).unwrap();
    assert_eq!(declined.len(), 1);
    assert_eq!(declined[0].printed, "SOME BANK CARD ****9999");

    let decisions = restored.list_decisions(owner, None, None).unwrap();
    assert!(
        decisions
            .iter()
            .any(|decision| decision.subject == "invented-subject"),
        "the recorded decision must be readable back through the ordinary decision API"
    );
}

#[test]
fn an_accounts_declaring_principal_round_trips() {
    // An account created under a credential, beside one nobody attributed —
    // the export must carry the first's `declared_by` and the second's
    // absence, and a restore into an empty database must read both back
    // exactly as recorded.
    let mut store = SqliteStore::open_in_memory().unwrap();
    let owner = OwnerId::new_random();
    let agent = PrincipalId::new_random();
    store
        .create_account(&AccountDetailRecord {
            id: AccountId::new_random(),
            owner,
            title: "Opened by an agent".into(),
            institution: None,
            identity: None,
            cash_class: None,
            negative_balance_expectation: None,
            aliases: Vec::new(),
            declared_by: Some(agent),
        })
        .unwrap();
    store
        .upsert_account(&AccountRecord {
            id: AccountId::new_random(),
            owner,
            title: "Pre-existing".into(),
            institution: None,
        })
        .unwrap();

    let bundle = store.export_bundle(owner).unwrap();
    let attributed = bundle
        .accounts
        .iter()
        .find(|account| account.title == "Opened by an agent")
        .expect("the agent's account is in the export");
    assert_eq!(attributed.declared_by, Some(agent.inner()));
    let unattributed = bundle
        .accounts
        .iter()
        .find(|account| account.title == "Pre-existing")
        .expect("the pre-existing account is in the export");
    assert_eq!(unattributed.declared_by, None);

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();
    let accounts = restored.list_account_details(owner).unwrap();
    let attributed = accounts
        .iter()
        .find(|account| account.title == "Opened by an agent")
        .expect("restored");
    assert_eq!(attributed.declared_by, Some(agent));
    let unattributed = accounts
        .iter()
        .find(|account| account.title == "Pre-existing")
        .expect("restored");
    assert_eq!(unattributed.declared_by, None);
}

#[test]
fn importing_the_owners_decisions_twice_changes_nothing() {
    let (source, owner, _account, _category) = owner_decisions_fixture();
    let bundle = source.export_bundle(owner).unwrap();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();
    restored.import_bundle(&bundle).unwrap();

    let back = restored.export_bundle(owner).unwrap();
    assert_eq!(back.account_aliases, bundle.account_aliases);
    assert_eq!(back.account_retirements, bundle.account_retirements);
    assert_eq!(
        back.decision_history.len(),
        1,
        "decision_history has no natural key beyond the id this section does not carry — a \
         repeat import must not duplicate the row"
    );
    assert_eq!(back.classification_rules, bundle.classification_rules);
    assert_eq!(back.category_rules, bundle.category_rules);
}

#[test]
fn an_archive_written_before_the_owners_decisions_existed_still_verifies_and_restores() {
    // The same pre-existing archive `an_archive_written_before_the_reference_sections_still_verifies`
    // reads, extended one claim further: it must not merely deserialize —
    // `import_bundle` must actually restore it, exactly as it did before any
    // of the sections this task added existed.
    let bundle: Bundle = serde_json::from_str(ARCHIVE_WITHOUT_REFERENCE_SECTIONS)
        .expect("an old archive still reads");
    assert!(bundle.classification_rules.is_empty());
    assert!(bundle.category_groups.is_empty());
    assert!(bundle.categories.is_empty());
    assert!(bundle.category_rules.is_empty());
    assert!(bundle.event_category_assignments.is_empty());
    assert!(bundle.account_scope_exclusions.is_empty());
    assert!(bundle.account_transfers.is_empty());
    assert!(bundle.account_retirements.is_empty());
    assert!(bundle.account_aliases.is_empty());
    assert!(bundle.declined_account_names.is_empty());
    assert!(bundle.decision_history.is_empty());
    assert_eq!(bundle.checksum, bundle.compute_checksum());

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored
        .import_bundle(&bundle)
        .expect("an archive written before the owner's decisions travelled must still restore");
    assert_eq!(restored.load_events(bundle.owner).unwrap().len(), 1);
}

#[test]
fn an_archive_written_before_account_attribution_existed_still_verifies_and_restores() {
    // The same fixed archive every other "still verifies" test in this file
    // reads: its one account carries no `declared_by` key at all, because the
    // column did not exist when it was written (iaam-7ffl). The absence must
    // read as "not recorded", the checksum computed under the old shape must
    // still match, and the restore must still go through.
    let bundle: Bundle = serde_json::from_str(ARCHIVE_WITHOUT_REFERENCE_SECTIONS)
        .expect("an old archive still reads");
    assert_eq!(bundle.accounts.len(), 1);
    assert_eq!(
        bundle.accounts[0].declared_by, None,
        "an account exported before attribution existed carries none"
    );
    assert_eq!(
        bundle.checksum,
        bundle.compute_checksum(),
        "a field nobody wrote must contribute no bytes"
    );

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored
        .import_bundle(&bundle)
        .expect("an archive written before attribution existed must still restore");
    let accounts = restored.list_account_details(bundle.owner).unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(
        accounts[0].declared_by, None,
        "the restored account reads as unknown, never as the owner's own"
    );
}

// --- iaam-14is.4: the reporting-contour declaration travels --------------

/// The bundle version at which the archive first carries
/// `contour_report_defaults`, written as a literal on purpose: the rule the
/// tests below prove is about the boundary between versions — an archive
/// below it cannot say what its own emptiness means. `BUNDLE_VERSION` moves
/// with every later section and would say nothing about where this one began.
const FIRST_VERSION_CARRYING_THE_DECLARATION: u32 = 7;

/// What an archive says about the contour the owner's reports are about, in
/// the three states the version mechanism separates (iaam-14is.4, criterion
/// 2). Two of them are an absent section and carry different answers.
#[derive(Debug, PartialEq)]
enum DeclaredContour {
    /// Written before the section existed: nobody recorded a declaration,
    /// and the archive cannot say whether the owner had one.
    NotRecorded,
    /// Written by a build that knows the section: the owner has declared no
    /// contour for his reports, and that is his answer rather than silence.
    None,
    One(uuid::Uuid),
}

fn declared_contour(bundle: &Bundle) -> DeclaredContour {
    if bundle.bundle_version < FIRST_VERSION_CARRYING_THE_DECLARATION {
        return DeclaredContour::NotRecorded;
    }
    match bundle.contour_report_defaults.as_slice() {
        [] => DeclaredContour::None,
        [section] => DeclaredContour::One(section.contour),
        several => panic!(
            "a bundle carries at most one declaration — the table is keyed by owner — and this \
             one carries {}",
            several.len()
        ),
    }
}

#[test]
fn a_declared_contour_round_trips_into_a_genuinely_empty_database() {
    let (source, owner, _account, contour) = populated();
    assert!(
        source
            .record_report_default_contour(owner, contour)
            .unwrap(),
        "the fixture must actually declare a contour, or this test proves nothing"
    );
    let bundle = source.export_bundle(owner).unwrap();
    assert_eq!(bundle.contour_report_defaults.len(), 1);
    assert_eq!(bundle.contour_report_defaults[0].contour, contour.0);

    // This restore is also the ordering test: `contour_report_defaults_name_a_held_contour`
    // refuses a declaration naming a contour this owner holds no version of,
    // so an import that wrote the declaration before the versions — the
    // placement its neighbours among the standing decisions would suggest —
    // would abort here rather than restore.
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored
        .import_bundle(&bundle)
        .expect("a declaration must restore after the contour versions it names");
    assert_eq!(
        restored.report_default_contour(owner).unwrap(),
        Some(contour),
        "the restored instance must name the same contour, not merely hold a row"
    );
    assert_eq!(
        restored
            .export_bundle(owner)
            .unwrap()
            .contour_report_defaults,
        bundle.contour_report_defaults
    );
}

#[test]
fn an_archive_of_an_undeclared_contour_says_so_where_an_older_one_cannot() {
    // Criterion 2 in one test: two archives carry no declaration and both
    // restore into no declaration, and the version is what separates the two
    // readings. The export below was written by a build that knows the
    // section exists and would have written it, so its emptiness is the
    // owner's own statement that he has declared none. The fixed archive
    // predates the section, so its identical emptiness is «nobody wrote it
    // down» — and a reader that took it for a declaration would turn a fact
    // nobody recorded into a decision the owner never took.
    let (source, owner, _, _) = populated();
    let exported = source.export_bundle(owner).unwrap();
    assert!(exported.contour_report_defaults.is_empty());
    assert_eq!(
        declared_contour(&exported),
        DeclaredContour::None,
        "an instance with no declaration exports an archive that states so"
    );

    let old: Bundle = serde_json::from_str(ARCHIVE_WITHOUT_REFERENCE_SECTIONS)
        .expect("an old archive still reads");
    assert!(old.contour_report_defaults.is_empty());
    assert_eq!(
        declared_contour(&old),
        DeclaredContour::NotRecorded,
        "an archive written before the section existed cannot be read as «he declared none»"
    );
    assert!(exported.bundle_version >= FIRST_VERSION_CARRYING_THE_DECLARATION);
    assert!(old.bundle_version < FIRST_VERSION_CARRYING_THE_DECLARATION);

    // Both still restore, and both leave the instance with nothing declared:
    // what the version separates is what may be concluded about the owner,
    // not the row a restore writes.
    let mut from_export = SqliteStore::open_in_memory().unwrap();
    from_export.import_bundle(&exported).unwrap();
    assert_eq!(from_export.report_default_contour(owner).unwrap(), None);
    assert!(
        from_export
            .export_bundle(owner)
            .unwrap()
            .contour_report_defaults
            .is_empty(),
        "and re-exporting must still carry no declaration"
    );
    let mut from_old = SqliteStore::open_in_memory().unwrap();
    from_old.import_bundle(&old).unwrap();
    assert_eq!(from_old.report_default_contour(old.owner).unwrap(), None);
}

#[test]
fn a_declaration_naming_a_contour_the_archive_does_not_carry_is_refused_by_name() {
    let (source, owner, _, _) = populated();
    let mut bundle = source.export_bundle(owner).unwrap();
    let absent = ContourId::new_random();
    bundle.contour_report_defaults = vec![ContourReportDefaultSection {
        contour: absent.0,
        recorded_at: "2026-09-13T00:00:00Z".into(),
    }];
    bundle.checksum = bundle.compute_checksum();

    let mut restored = SqliteStore::open_in_memory().unwrap();
    let error = restored
        .import_bundle(&bundle)
        .expect_err("a declaration whose contour the archive never carried must be refused");
    let message = error.to_string();
    assert!(
        message.contains(&absent.0.to_string()),
        "the refusal must name the contour the archive failed to carry: {message}"
    );
    assert!(
        !message.contains("SQLite") && !message.contains("trigger"),
        "the refusal must be the restore path's own, not the table's trigger surfacing as a \
         constraint: {message}"
    );
    assert!(
        restored.load_events(owner).unwrap().is_empty(),
        "nothing of an archive refused before it is applied may be in the instance"
    );
}

#[test]
fn a_declaration_is_refused_even_when_the_destination_already_holds_that_contour() {
    // The trigger on its own would let this one through: the destination
    // holds the contour, so SQLite has nothing to object to. But the archive
    // never brought it, and accepting the declaration on the strength of a
    // row the archive did not carry is precisely the silent acceptance the
    // refusal exists to prevent — the destination's contour is a different
    // fact that happens to share an identifier.
    let (source, owner, account, _contour) = populated();
    let mut bundle = source.export_bundle(owner).unwrap();
    let elsewhere = ContourId::new_random();
    bundle.contour_report_defaults = vec![ContourReportDefaultSection {
        contour: elsewhere.0,
        recorded_at: "2026-09-13T00:00:00Z".into(),
    }];
    bundle.checksum = bundle.compute_checksum();

    let mut destination = SqliteStore::open_in_memory().unwrap();
    destination
        .upsert_account(&AccountRecord {
            id: account,
            owner,
            title: "Brokerage".into(),
            institution: None,
        })
        .unwrap();
    destination
        .insert_contour_version(
            owner,
            &ContourDefinition::new(elsewhere, ContourVersion(1), [account]),
            "Somewhere else entirely",
            &[account],
        )
        .unwrap();

    let error = destination
        .import_bundle(&bundle)
        .expect_err("the archive must carry the contour it declares, not borrow one");
    assert!(
        format!("{error}").contains(&elsewhere.0.to_string()),
        "the refusal must name the contour the archive failed to carry: {error}"
    );
}

#[test]
fn an_archive_carrying_two_declarations_is_refused_rather_than_reduced_to_one() {
    // Both contours below are in the archive, so the presence check passes and
    // only the count can refuse this one. Without it, `ON CONFLICT (owner) DO
    // NOTHING` would keep the first declaration and drop the other without a
    // word — the archive's own second answer discarded in silence, and the
    // reader unable to tell which of the owner's two perimeters the instance
    // ended up on.
    let (mut source, owner, account, contour) = populated();
    let other = ContourId::new_random();
    source
        .insert_contour_version(
            owner,
            &ContourDefinition::new(other, ContourVersion(1), [account]),
            "Also held",
            &[account],
        )
        .unwrap();
    let mut bundle = source.export_bundle(owner).unwrap();
    assert_eq!(
        bundle
            .contours
            .iter()
            .filter(|section| section.contour == contour.0 || section.contour == other.0)
            .count(),
        2,
        "both declared contours must be in the archive, or the presence check would be the one \
         refusing and this test would prove nothing about the count"
    );
    bundle.contour_report_defaults = vec![
        ContourReportDefaultSection {
            contour: contour.0,
            recorded_at: "2026-09-13T00:00:00Z".into(),
        },
        ContourReportDefaultSection {
            contour: other.0,
            recorded_at: "2026-09-13T00:00:01Z".into(),
        },
    ];
    bundle.checksum = bundle.compute_checksum();

    let mut restored = SqliteStore::open_in_memory().unwrap();
    let error = restored
        .import_bundle(&bundle)
        .expect_err("an archive answering twice must be refused, not reduced to one answer");
    let message = error.to_string();
    assert!(
        message.contains("2 declarations"),
        "the refusal must name how many answers the archive carries: {message}"
    );
    assert!(
        !message.contains("SQLite"),
        "the refusal must be the restore path's own, not a constraint surfacing: {message}"
    );
    assert!(
        restored.load_events(owner).unwrap().is_empty(),
        "nothing of an archive refused before it is applied may be in the instance"
    );
}

#[test]
fn a_restore_does_not_overwrite_a_declaration_already_in_the_target() {
    // An archive supplies what is missing and never restates what is there,
    // the rule every other standing decision in the restore follows. The
    // declaration is a statement about the machine the owner is on now, and
    // an older archive is not evidence about it.
    let (source, owner, account, contour) = populated();
    assert!(
        source
            .record_report_default_contour(owner, contour)
            .unwrap()
    );
    let bundle = source.export_bundle(owner).unwrap();

    let mut destination = SqliteStore::open_in_memory().unwrap();
    destination.import_bundle(&bundle).unwrap();
    let since = ContourId::new_random();
    destination
        .insert_contour_version(
            owner,
            &ContourDefinition::new(since, ContourVersion(1), [account]),
            "Widened since",
            &[account],
        )
        .unwrap();
    assert!(
        destination
            .record_report_default_contour(owner, since)
            .unwrap(),
        "the target must have moved on to another contour, or this test proves nothing"
    );

    destination.import_bundle(&bundle).unwrap();
    assert_eq!(
        destination.report_default_contour(owner).unwrap(),
        Some(since),
        "the archive must not restate a declaration over the one standing"
    );
}

// --- iaam-k3gh.9.3: evidence he acquired and cannot fetch again -----------

/// A store touching every table iaam-k3gh.9.3 carries: an instrument alias
/// and a reading of issue terms on the instrument one security event already
/// reaches; an uploaded document with its raw row; an import session holding
/// an observation, a question and a control section, plus an unresolved
/// account name recorded against it; a source-profile version binding; a
/// broker operation kind and a market source code; and one synchronization
/// run whose price, FX, key-rate and accrued-interest observations are what
/// `finish_run` also publishes as series completeness.
///
/// Every value here is invented for this test; none of it is derived from a
/// real export.
fn evidence_fixture() -> (SqliteStore, OwnerId, BondReferenceData) {
    let (mut store, owner, account, _contour) = populated();
    let refs = BondReferenceData::new();
    refs.register_in(&store, owner);
    let event = every_new_fact(owner, account, &refs)
        .into_iter()
        .next()
        .expect("every_new_fact always yields at least one fact");
    store.append_event(&event, IdentityScope::Source).unwrap();

    store
        .record_alias(&AliasRecord {
            namespace: AliasNamespace::Isin,
            value: "XS0000000001".to_owned(),
            instrument: refs.instrument,
            interval: AliasInterval {
                valid_from: date!(2020 - 01 - 01),
                valid_to: None,
            },
            source: SourceId::new_random(),
        })
        .unwrap();

    store
        .record_issue_terms(&IssueTermsRow {
            instrument_id: refs.instrument.inner().to_string(),
            source_id: "invented-source".to_owned(),
            observed_at: "2026-06-01T00:00:00Z".to_owned(),
            effective_from: Some("2020-01-01".to_owned()),
            maturity_date: Some("2030-01-01".to_owned()),
            initial_face_value: Some("1000".to_owned()),
            current_face_value: None,
            face_value_type: None,
            face_currency_code: Some("RUB".to_owned()),
            coupon_periods_per_year: Some(2),
            day_count: Some("actual/365".to_owned()),
            calendar: Some("invented-calendar".to_owned()),
            default_declared: false,
            default_technical: false,
        })
        .unwrap();

    let document_hash = RawHash::parse(&"2".repeat(64)).unwrap();
    let document_id = SourceId::new_random();
    store
        .insert_document(&NewDocument {
            id: document_id,
            owner,
            broker: BrokerCode::parse("invented-broker").unwrap(),
            format: ReportFormat::parse("csv").unwrap(),
            parser_version: ParserVersion("ingest/manual/1".to_owned()),
            document_hash: document_hash.clone(),
            body: b"invented,statement,contents".to_vec(),
        })
        .unwrap();
    store
        .insert_rows(
            owner,
            document_id,
            &[RawRow {
                sheet: None,
                row: 1,
                payload: "{\"invented\":true}".to_owned(),
                status: RowStatus::Parsed,
            }],
        )
        .unwrap();

    let session = store
        .open_import_session(owner, Some(account), None, None)
        .unwrap();
    store
        .record_unresolved_accounts(
            owner,
            &document_hash,
            session.id.inner(),
            &[("SOME PRINTED NAME".to_owned(), 3)],
        )
        .unwrap();
    store
        .add_import_observation(
            owner,
            session.id,
            Some("row-1"),
            true,
            "{\"invented\":true}",
        )
        .unwrap();
    let question = store
        .record_import_question(
            owner,
            session.id,
            1,
            &NewQuestion {
                question: "\"invented_question\"".to_owned(),
                alternatives: "[\"a\",\"b\"]".to_owned(),
                prompt: "which one?".to_owned(),
            },
        )
        .unwrap();
    // The answers the requests over this session gave, which a restore must
    // carry too: a session restored without them answers a repeat of either
    // request with nothing (`iaam-mkbfh.9.1`, ADR 0042 point 4).
    store
        .with_immediate_transaction(
            |error| error,
            |store| {
                store.record_intake_receipt_within(
                    owner,
                    session.id,
                    1,
                    r#"{"held":{"row":1}}"#,
                )?;
                store.record_import_document_receipt_within(
                    owner,
                    session.id,
                    &document_hash,
                    r#"{"document":"invented","rows":[]}"#,
                    &[("SOME PRINTED NAME".to_owned(), 3)],
                )?;
                store.record_answer_receipt_within(
                    owner,
                    session.id,
                    question.id,
                    r#"{"settled":[]}"#,
                )
            },
        )
        .unwrap();
    store
        .state_import_control_figures(
            owner,
            session.id,
            &[StoredControlFigures {
                account: "PRINTED ACCOUNT".to_owned(),
                currency: "RUB".to_owned(),
                period_from: "2026-01-01".to_owned(),
                period_to: "2026-01-31".to_owned(),
                opening: Some(100_000),
                closing: Some(200_000),
                debit_turnover: Some(50_000),
                credit_turnover: Some(150_000),
            }],
        )
        .unwrap();

    // The command a commit was asked and the answer it gave, kept beside the
    // session it closed: a restore that lost them answers a repeat of the commit
    // with «session not open» instead of the answer it earned (`iaam-mkbfh.4`,
    // ADR 0042 point 4). Non-empty here, because a pair of `NULL`s is what an
    // abandoned session carries and would round-trip without the fields ever
    // being read.
    store
        .with_immediate_transaction(
            |error| error,
            |store| {
                store.commit_import_session_within(
                    owner,
                    session.id,
                    "invented-revision",
                    "{\"stated\":\"invented-revision\",\"accept_control_mismatch\":true,\"answer\":{\"revision\":\"invented-revision\",\"verdicts\":[],\"control_assertions\":[],\"coverage_gaps\":[]}}",
                )
            },
        )
        .unwrap();

    store
        .bind_source_profile_version("invented-profile", 1, "invented-digest")
        .unwrap();

    store
        .extend_broker_operation_kinds(
            &BrokerCode::parse("invented-broker").unwrap(),
            "invented-dictionary",
            &[BrokerOperationKind {
                source_kind: "invented_code".to_owned(),
                kind: "buy".to_owned(),
            }],
        )
        .unwrap();
    store
        .extend_market_source_codes(
            "invented-source",
            "invented-dictionary",
            &[SourceCodeEntry {
                domain: "currency".to_owned(),
                source_code: "invented_rub".to_owned(),
                meaning: "RUB".to_owned(),
            }],
        )
        .unwrap();

    let series = SeriesKey {
        source_id: "invented-source".to_owned(),
        dataset: "prices".to_owned(),
        series_key: "invented-series".to_owned(),
    };
    let run = store
        .begin_run(
            series,
            date!(2026 - 06 - 01),
            date!(2026 - 06 - 01),
            time::OffsetDateTime::now_utc() + time::Duration::hours(1),
        )
        .unwrap();
    store
        .record_prices(
            &run,
            &"3".repeat(64),
            &[PriceRow {
                instrument_id: refs.instrument.inner().to_string(),
                board: "TQCB".to_owned(),
                session: 1,
                trade_date: "2026-06-01".to_owned(),
                kind: "close".to_owned(),
                observed_at: "2026-06-01T18:45:00Z".to_owned(),
                price: "1005.5".to_owned(),
                currency: "RUB".to_owned(),
                quotation_basis: "percent_of_remaining_face".to_owned(),
                basis_evidence: "invented".to_owned(),
                executability: "executable".to_owned(),
            }],
        )
        .unwrap();
    store
        .record_fx(
            &run,
            &"4".repeat(64),
            &[FxRow {
                from_code: "USD".to_owned(),
                to_code: "RUB".to_owned(),
                trade_date: "2026-06-01".to_owned(),
                observed_at: "2026-06-01T18:45:00Z".to_owned(),
                nominal: 1,
                value: "90.5".to_owned(),
                unit_rate: "90.5".to_owned(),
            }],
        )
        .unwrap();
    store
        .record_key_rate(
            &run,
            &"5".repeat(64),
            &[KeyRateRow {
                trade_date: "2026-06-01".to_owned(),
                observed_at: "2026-06-01T18:45:00Z".to_owned(),
                rate: "18.0".to_owned(),
            }],
        )
        .unwrap();
    store
        .record_accrued_interest(
            &run,
            &"6".repeat(64),
            &[AccruedInterestRow {
                instrument_id: refs.instrument.inner().to_string(),
                board: "TQCB".to_owned(),
                session: 1,
                trade_date: "2026-06-01".to_owned(),
                observed_at: "2026-06-01T18:45:00Z".to_owned(),
                per_unit: "12.34".to_owned(),
                currency: "RUB".to_owned(),
            }],
        )
        .unwrap();
    store.finish_run(&run, RunOutcome::Succeeded, None).unwrap();

    (store, owner, refs)
}

#[test]
fn the_evidence_he_acquired_round_trips_into_a_genuinely_empty_database() {
    let (source, owner, _refs) = evidence_fixture();
    let bundle = source.export_bundle(owner).unwrap();

    assert_eq!(bundle.instrument_aliases.len(), 1);
    assert_eq!(bundle.issue_terms.len(), 1);
    assert_eq!(bundle.source_documents.len(), 1);
    assert_eq!(bundle.raw_rows.len(), 1);
    assert_eq!(bundle.document_unresolved_accounts.len(), 1);
    assert_eq!(bundle.import_sessions.len(), 1);
    assert_eq!(bundle.import_observations.len(), 1);
    assert_eq!(bundle.import_document_receipts.len(), 1);
    assert_eq!(bundle.import_questions.len(), 1);
    assert_eq!(bundle.import_control_figures.len(), 1);
    assert_eq!(bundle.source_profile_versions.len(), 1);
    assert_eq!(bundle.broker_operation_kinds.len(), 1);
    assert_eq!(bundle.market_source_codes.len(), 1);
    assert_eq!(bundle.sync_runs.len(), 1);
    assert_eq!(bundle.price_observations.len(), 1);
    assert_eq!(bundle.fx_observations.len(), 1);
    assert_eq!(bundle.key_rate_observations.len(), 1);
    assert_eq!(bundle.series_completeness.len(), 1);
    assert_eq!(bundle.accrued_interest_observations.len(), 1);

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored
        .import_bundle(&bundle)
        .expect("the evidence he acquired must restore into a genuinely empty database");

    let back = restored.export_bundle(owner).unwrap();
    assert_eq!(back.instrument_aliases, bundle.instrument_aliases);
    assert_eq!(back.issue_terms, bundle.issue_terms);
    assert_eq!(back.source_documents, bundle.source_documents);
    assert_eq!(back.raw_rows, bundle.raw_rows);
    assert_eq!(
        back.document_unresolved_accounts,
        bundle.document_unresolved_accounts
    );
    assert_eq!(back.import_sessions, bundle.import_sessions);
    assert_eq!(back.import_observations, bundle.import_observations);
    assert_eq!(
        back.import_document_receipts,
        bundle.import_document_receipts
    );
    assert_eq!(back.import_questions, bundle.import_questions);
    assert_eq!(
        back.import_observations[0].intake_receipt.as_deref(),
        Some(r#"{"held":{"row":1}}"#),
        "the answer the intake request gave survives the round trip"
    );
    assert_eq!(
        back.import_questions[0].answer_receipt.as_deref(),
        Some(r#"{"settled":[]}"#),
        "and so does the one the answer request gave"
    );
    assert_eq!(
        back.import_sessions[0].commit_revision.as_deref(),
        Some("invented-revision"),
        "the revision a commit was asked for survives the round trip"
    );
    assert!(
        back.import_sessions[0].commit_receipt.is_some(),
        "the fixture committed the session, so the pair is not two NULLs"
    );
    assert_eq!(
        back.import_sessions[0].commit_receipt.as_deref(),
        bundle.import_sessions[0].commit_receipt.as_deref(),
        "and so does the answer it gave, which is what a repeated commit is read from"
    );
    assert_eq!(back.import_control_figures, bundle.import_control_figures);
    assert_eq!(back.source_profile_versions, bundle.source_profile_versions);
    assert_eq!(back.broker_operation_kinds, bundle.broker_operation_kinds);
    assert_eq!(back.market_source_codes, bundle.market_source_codes);
    assert_eq!(back.sync_runs, bundle.sync_runs);
    assert_eq!(back.price_observations, bundle.price_observations);
    assert_eq!(back.fx_observations, bundle.fx_observations);
    assert_eq!(back.key_rate_observations, bundle.key_rate_observations);
    assert_eq!(back.series_completeness, bundle.series_completeness);
    assert_eq!(
        back.accrued_interest_observations,
        bundle.accrued_interest_observations
    );
}

#[test]
fn importing_the_evidence_he_acquired_twice_changes_nothing() {
    let (source, owner, _refs) = evidence_fixture();
    let bundle = source.export_bundle(owner).unwrap();
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&bundle).unwrap();
    restored.import_bundle(&bundle).unwrap();

    let back = restored.export_bundle(owner).unwrap();
    assert_eq!(back.instrument_aliases, bundle.instrument_aliases);
    assert_eq!(back.raw_rows, bundle.raw_rows);
    assert_eq!(
        back.accrued_interest_observations,
        bundle.accrued_interest_observations
    );
    assert_eq!(
        back.price_observations.len(),
        1,
        "a repeat import must not duplicate an observation"
    );
    assert_eq!(
        back.import_sessions.len(),
        1,
        "a repeat import must not duplicate a session"
    );
}

#[test]
fn an_archive_written_before_the_evidence_sections_existed_still_verifies_and_restores() {
    // The same pre-existing archive the reference-sections and owner's-
    // decisions tests read, extended one claim further: every section this
    // task added must default to empty on an archive that predates it, and
    // the checksum computed over that (now larger) shape must still match
    // what the archive itself carries — a section nobody wrote contributes
    // no bytes.
    let bundle: Bundle = serde_json::from_str(ARCHIVE_WITHOUT_REFERENCE_SECTIONS)
        .expect("an old archive still reads");
    assert!(bundle.instrument_aliases.is_empty());
    assert!(bundle.issue_terms.is_empty());
    assert!(bundle.source_documents.is_empty());
    assert!(bundle.raw_rows.is_empty());
    assert!(bundle.document_unresolved_accounts.is_empty());
    assert!(bundle.import_sessions.is_empty());
    assert!(bundle.import_observations.is_empty());
    assert!(bundle.import_questions.is_empty());
    assert!(bundle.import_control_figures.is_empty());
    assert!(bundle.source_profile_versions.is_empty());
    assert!(bundle.broker_operation_kinds.is_empty());
    assert!(bundle.market_source_codes.is_empty());
    assert!(bundle.sync_runs.is_empty());
    assert!(bundle.price_observations.is_empty());
    assert!(bundle.fx_observations.is_empty());
    assert!(bundle.key_rate_observations.is_empty());
    assert!(bundle.series_completeness.is_empty());
    assert!(bundle.accrued_interest_observations.is_empty());
    assert_eq!(bundle.checksum, bundle.compute_checksum());

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored
        .import_bundle(&bundle)
        .expect("an archive predating this task's sections must still restore");
    assert_eq!(restored.load_events(bundle.owner).unwrap().len(), 1);
}

/// A deterministic-looking but entirely synthetic date string. Not calendar-
/// accurate (months are treated as 28 days) — nothing downstream parses it,
/// the storage keeps every date and timestamp as an opaque string (see
/// `market.rs`'s own doc comment) — only distinct and increasing in `offset`,
/// which is what a primary key spanning `trade_date` needs.
fn synthetic_date(offset: u32) -> String {
    let day_in_month = offset % 28 + 1;
    let month = (offset / 28) % 12 + 1;
    let year = 2015 + offset / (28 * 12);
    format!("{year:04}-{month:02}-{day_in_month:02}")
}

/// Measures what an export of a realistically sized instance weighs.
///
/// Not part of the default suite: it seeds several thousand rows, which
/// takes real wall-clock time and has nothing to regress against — its job
/// is to answer "how big," once, for the record, and to stay runnable so the
/// answer can be checked again after a change that might affect it. Run
/// with:
/// `cargo test -p iaam-store --test bundle -- --ignored --nocapture measure`
#[test]
#[ignore = "seeds thousands of rows to measure export size; not a regression test"]
fn measure_the_size_of_a_realistic_export() {
    let (mut store, owner, account, _contour) = populated();

    // Ten instruments, each carrying three years of daily price, FX-unrelated
    // accrued-interest readings, an alias and a reading of issue terms — the
    // shape one owner's bond-heavy portfolio takes over a few years of
    // holding.
    const INSTRUMENT_COUNT: usize = 10;
    const TRADING_DAYS: u32 = 3 * 260; // ~3 years, ~260 trading days/year.
    const DOCUMENT_COUNT: usize = 24; // two years of monthly broker statements.
    const DOCUMENT_ROWS: u32 = 80; // rows per statement.
    const DOCUMENT_BODY_BYTES: usize = 150_000; // a realistic statement export.
    const IMPORT_SESSION_COUNT: usize = 24;
    const EVENT_COUNT: u32 = 1_500;

    let mut instruments = Vec::new();
    for index in 0..INSTRUMENT_COUNT {
        let instrument = InstrumentId::new_random();
        store
            .upsert_instrument(&InstrumentRecord {
                id: instrument,
                kind: None,
                symbol: format!("SYNT-{index}"),
                title: format!("Synthetic Bond {index}"),
                currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                lineage: None,
                metadata: None,
                blocked_tca_flag: false,
            })
            .unwrap();
        store
            .record_alias(&AliasRecord {
                namespace: AliasNamespace::Isin,
                value: format!("XS{index:010}"),
                instrument,
                interval: AliasInterval {
                    valid_from: date!(2015 - 01 - 01),
                    valid_to: None,
                },
                source: SourceId::new_random(),
            })
            .unwrap();
        store
            .record_issue_terms(&IssueTermsRow {
                instrument_id: instrument.inner().to_string(),
                source_id: "invented-source".to_owned(),
                observed_at: "2015-01-01T00:00:00Z".to_owned(),
                effective_from: Some("2015-01-01".to_owned()),
                maturity_date: Some("2030-01-01".to_owned()),
                initial_face_value: Some("1000".to_owned()),
                current_face_value: None,
                face_value_type: None,
                face_currency_code: Some("RUB".to_owned()),
                coupon_periods_per_year: Some(2),
                day_count: Some("actual/365".to_owned()),
                calendar: Some("invented-calendar".to_owned()),
                default_declared: false,
                default_technical: false,
            })
            .unwrap();
        instruments.push(instrument);
    }

    // `instrument_aliases`, `issue_terms`, `price_observations` and
    // `accrued_interest_observations` are scoped to the instrument closure
    // `export_bundle` computes from the owner's own events (see the module
    // doc comment on `bundle.rs`) — an instrument nothing in the journal
    // reaches does not travel, on the same principle that keeps the bundle
    // from carrying "the exchange's entire universe". One coupon income
    // event per instrument, naming it, is what pulls each of the ten into
    // that closure — the shape a bond-heavy portfolio's journal actually
    // takes.
    for (index, &instrument) in instruments.iter().enumerate() {
        let coupon = Event {
            id: EventId::new_random(),
            owner,
            account,
            kind: EventKind::Income {
                instrument: Some(instrument),
                gross: Money::new(PostedMinor::new(70_000), CurrencyCode::Rub),
                kind: Some(IncomeKind::Coupon),
            },
            dates: EventDates::for_cash(CashPostedDate(date!(2026 - 06 - 15))),
            order: EffectiveOrder::new(
                date!(2026 - 06 - 15),
                1_000 + u32::try_from(index).unwrap(),
            ),
            legs: vec![Leg::cash(
                account,
                Money::new(PostedMinor::new(70_000), CurrencyCode::Rub),
            )],
            provenance: Provenance::new(
                SourceId::new_random(),
                RawHash::parse(&format!("{index:064x}")).unwrap(),
                ParserVersion("ingest/manual/1".to_owned()),
            ),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: None,
        };
        store.append_event(&coupon, IdentityScope::Source).unwrap();
    }

    // One synchronization run per instrument, each publishing a full run of
    // daily prices and accrued-interest readings.
    for (index, &instrument) in instruments.iter().enumerate() {
        let series = SeriesKey {
            source_id: "invented-source".to_owned(),
            dataset: "prices".to_owned(),
            series_key: format!("SYNT-{index}"),
        };
        let run = store
            .begin_run(
                series,
                date!(2015 - 01 - 01),
                date!(2018 - 01 - 01),
                time::OffsetDateTime::now_utc() + time::Duration::hours(1),
            )
            .unwrap();
        let prices: Vec<PriceRow> = (0..TRADING_DAYS)
            .map(|day| PriceRow {
                instrument_id: instrument.inner().to_string(),
                board: "TQCB".to_owned(),
                session: 1,
                trade_date: synthetic_date(day),
                kind: "close".to_owned(),
                observed_at: format!("{}T18:45:00.{day:06}Z", synthetic_date(day)),
                price: "1005.5".to_owned(),
                currency: "RUB".to_owned(),
                quotation_basis: "percent_of_remaining_face".to_owned(),
                basis_evidence: "invented".to_owned(),
                executability: "executable".to_owned(),
            })
            .collect();
        store.record_prices(&run, &"3".repeat(64), &prices).unwrap();
        let accrued: Vec<AccruedInterestRow> = (0..TRADING_DAYS)
            .map(|day| AccruedInterestRow {
                instrument_id: instrument.inner().to_string(),
                board: "TQCB".to_owned(),
                session: 1,
                trade_date: synthetic_date(day),
                observed_at: format!("{}T18:45:00.{day:06}Z", synthetic_date(day)),
                per_unit: "12.34".to_owned(),
                currency: "RUB".to_owned(),
            })
            .collect();
        store
            .record_accrued_interest(&run, &"6".repeat(64), &accrued)
            .unwrap();
        store.finish_run(&run, RunOutcome::Succeeded, None).unwrap();
    }

    // One global FX series and one key-rate series, three years daily.
    let fx_series = SeriesKey {
        source_id: "invented-source".to_owned(),
        dataset: "fx".to_owned(),
        series_key: "USD/RUB".to_owned(),
    };
    let fx_run = store
        .begin_run(
            fx_series,
            date!(2015 - 01 - 01),
            date!(2018 - 01 - 01),
            time::OffsetDateTime::now_utc() + time::Duration::hours(1),
        )
        .unwrap();
    let fx_rows: Vec<FxRow> = (0..TRADING_DAYS)
        .map(|day| FxRow {
            from_code: "USD".to_owned(),
            to_code: "RUB".to_owned(),
            trade_date: synthetic_date(day),
            observed_at: format!("{}T18:45:00.{day:06}Z", synthetic_date(day)),
            nominal: 1,
            value: "90.5".to_owned(),
            unit_rate: "90.5".to_owned(),
        })
        .collect();
    store.record_fx(&fx_run, &"4".repeat(64), &fx_rows).unwrap();
    store
        .finish_run(&fx_run, RunOutcome::Succeeded, None)
        .unwrap();

    let key_rate_series = SeriesKey {
        source_id: "invented-source".to_owned(),
        dataset: "key_rate".to_owned(),
        series_key: "cbr".to_owned(),
    };
    let key_rate_run = store
        .begin_run(
            key_rate_series,
            date!(2015 - 01 - 01),
            date!(2018 - 01 - 01),
            time::OffsetDateTime::now_utc() + time::Duration::hours(1),
        )
        .unwrap();
    let key_rate_rows: Vec<KeyRateRow> = (0..TRADING_DAYS)
        .map(|day| KeyRateRow {
            trade_date: synthetic_date(day),
            observed_at: format!("{}T18:45:00.{day:06}Z", synthetic_date(day)),
            rate: "18.0".to_owned(),
        })
        .collect();
    store
        .record_key_rate(&key_rate_run, &"5".repeat(64), &key_rate_rows)
        .unwrap();
    store
        .finish_run(&key_rate_run, RunOutcome::Succeeded, None)
        .unwrap();

    // Two years of monthly broker statements, each with a realistic body
    // size and a page of raw rows, each read through its own import session.
    let body = vec![b'x'; DOCUMENT_BODY_BYTES];
    for index in 0..DOCUMENT_COUNT {
        let document_id = SourceId::new_random();
        let document_hash = RawHash::parse(&format!("{index:064x}")).unwrap();
        store
            .insert_document(&NewDocument {
                id: document_id,
                owner,
                broker: BrokerCode::parse("invented-broker").unwrap(),
                format: ReportFormat::parse("csv").unwrap(),
                parser_version: ParserVersion("ingest/manual/1".to_owned()),
                document_hash: document_hash.clone(),
                body: body.clone(),
            })
            .unwrap();
        let rows: Vec<RawRow> = (0..DOCUMENT_ROWS)
            .map(|row| RawRow {
                sheet: None,
                row: u64::from(row),
                payload: format!("{{\"invented\":true,\"row\":{row}}}"),
                status: RowStatus::Parsed,
            })
            .collect();
        store.insert_rows(owner, document_id, &rows).unwrap();

        if index < IMPORT_SESSION_COUNT {
            let session = store
                .open_import_session(owner, Some(account), None, None)
                .unwrap();
            for row in 0..10 {
                store
                    .add_import_observation(
                        owner,
                        session.id,
                        None,
                        true,
                        &format!("{{\"invented\":true,\"row\":{row}}}"),
                    )
                    .unwrap();
            }
        }
    }

    // `populated()` above already appended two events at sequence 1 and 2 on
    // this same synthetic day; starting well clear of those avoids colliding
    // with `events (owner, effective_date, sequence)`'s own uniqueness.
    for sequence in 100..100 + EVENT_COUNT {
        store
            .append_event(
                &deposit(owner, account, sequence, 10_000 + i64::from(sequence)),
                IdentityScope::Source,
            )
            .unwrap();
    }

    let bundle = store.export_bundle(owner).unwrap();
    let json = serde_json::to_vec(&bundle).unwrap();
    println!(
        "synthetic export: {} events, {} price observations, {} accrued-interest \
         observations, {} fx observations, {} key-rate observations, {} documents \
         ({} bytes of body each), {} raw rows, {} import sessions -> {} bytes ({:.2} MiB)",
        bundle.events.len(),
        bundle.price_observations.len(),
        bundle.accrued_interest_observations.len(),
        bundle.fx_observations.len(),
        bundle.key_rate_observations.len(),
        bundle.source_documents.len(),
        DOCUMENT_BODY_BYTES,
        bundle.raw_rows.len(),
        bundle.import_sessions.len(),
        json.len(),
        f64::from(u32::try_from(json.len()).unwrap_or(u32::MAX)) / (1024.0 * 1024.0)
    );
}

// --- iaam-xzz5.3.2: the broker account binding travels -------------------

/// The bundle version at which the archive first carries
/// `broker_account_bindings`, a literal for the same reason
/// `FIRST_VERSION_CARRYING_THE_DECLARATION` is: the rule is about the
/// boundary, and `BUNDLE_VERSION` has moved on.
const FIRST_VERSION_CARRYING_A_BINDING: u32 = 8;

/// What an archive says about the owner's broker account bindings, in the
/// three states the version mechanism separates.
#[derive(Debug, PartialEq)]
enum DeclaredBindings {
    /// Written before the section existed: nobody recorded whether the
    /// owner had bound an account.
    NotRecorded,
    /// Written by a build that knows the section: he holds none.
    None,
    One,
}

fn declared_bindings(bundle: &Bundle) -> DeclaredBindings {
    if bundle.bundle_version < FIRST_VERSION_CARRYING_A_BINDING {
        return DeclaredBindings::NotRecorded;
    }
    match bundle.broker_account_bindings.as_slice() {
        [] => DeclaredBindings::None,
        [..] => DeclaredBindings::One,
    }
}

fn tinkoff() -> BrokerCode {
    BrokerCode::parse("tinkoff").expect("broker code")
}

#[test]
fn a_binding_round_trips_into_a_genuinely_empty_database() {
    let (source, owner, account, _) = populated();
    source
        .record_broker_account_binding(owner, account, &tinkoff(), "invented-one")
        .expect("the fixture must actually bind the account, or this test proves nothing");
    let bundle = source.export_bundle(owner).unwrap();
    assert_eq!(bundle.broker_account_bindings.len(), 1);
    assert_eq!(bundle.broker_account_bindings[0].account, account.inner());
    assert_eq!(bundle.broker_account_bindings[0].broker, "tinkoff");
    assert_eq!(
        bundle.broker_account_bindings[0].broker_account,
        "invented-one"
    );

    // This restore is also the ordering test:
    // `broker_account_bindings_name_a_held_account` refuses a binding whose
    // account this owner does not hold, so an import that wrote the binding
    // before the accounts would abort here rather than restore.
    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored
        .import_bundle(&bundle)
        .expect("a binding must restore after the accounts it names");
    assert_eq!(
        restored
            .broker_account_binding(owner, account, &tinkoff())
            .unwrap(),
        Some("invented-one".to_owned()),
        "the restored instance must name the same number, not merely hold a row"
    );
    assert_eq!(
        restored
            .export_bundle(owner)
            .unwrap()
            .broker_account_bindings,
        bundle.broker_account_bindings
    );
}

#[test]
fn an_archive_without_bindings_says_so_where_an_older_one_cannot() {
    // The version separates the two readings of an absent section, exactly
    // as it does for the contour declaration: a fresh export states «this
    // owner holds no binding», the fixed old archive predates the section
    // and says nothing at all. Both restore to no binding; what differs is
    // what a reader may conclude about the owner's intent.
    let (source, owner, account, _) = populated();
    let exported = source.export_bundle(owner).unwrap();
    assert!(exported.broker_account_bindings.is_empty());
    assert_eq!(
        declared_bindings(&exported),
        DeclaredBindings::None,
        "an instance with no binding exports an archive that states so"
    );

    let old: Bundle = serde_json::from_str(ARCHIVE_WITHOUT_REFERENCE_SECTIONS)
        .expect("an old archive still reads");
    assert!(old.broker_account_bindings.is_empty());
    assert_eq!(
        declared_bindings(&old),
        DeclaredBindings::NotRecorded,
        "an archive written before the section existed cannot be read as «he bound none»"
    );
    assert!(exported.bundle_version >= FIRST_VERSION_CARRYING_A_BINDING);
    assert!(old.bundle_version < FIRST_VERSION_CARRYING_A_BINDING);

    let mut from_export = SqliteStore::open_in_memory().unwrap();
    from_export.import_bundle(&exported).unwrap();
    assert_eq!(
        from_export
            .broker_account_binding(owner, account, &tinkoff())
            .unwrap(),
        None
    );
    let mut from_old = SqliteStore::open_in_memory().unwrap();
    from_old.import_bundle(&old).unwrap();
}

#[test]
fn an_archive_binding_an_empty_number_is_refused_by_name() {
    // The schema's CHECK refuses an empty number from inside the restore;
    // this refusal says the same thing before it, naming the binding, the
    // way every other structural contradiction here is named.
    let (source, owner, account, _) = populated();
    let bundle = source.export_bundle(owner).unwrap();
    let mut corrupt = bundle;
    corrupt.broker_account_bindings = vec![iaam_store::bundle::BrokerAccountBindingSection {
        account: account.inner(),
        broker: "tinkoff".into(),
        broker_account: String::new(),
        recorded_at: "2026-09-27T00:00:00Z".into(),
    }];
    corrupt.checksum = corrupt.compute_checksum();
    let error = SqliteStore::open_in_memory()
        .unwrap()
        .import_bundle(&corrupt)
        .expect_err("an empty number is not the owner's word");
    let StoreError::BundleCorrupted { detail } = error else {
        panic!("expected a corruption refusal, got {error}");
    };
    assert!(
        detail.contains("empty number") && detail.contains("tinkoff"),
        "the refusal names the binding and the forbidden value: {detail}"
    );
    assert!(!detail.contains("SQLite") && !detail.contains("trigger"));
}

#[test]
fn an_archive_binding_one_broker_number_to_two_accounts_is_refused_by_name() {
    let (source, owner, account, _) = populated();
    let other = AccountId::new_random();
    let bundle = source.export_bundle(owner).unwrap();
    let mut corrupt = bundle.clone();
    corrupt.broker_account_bindings = vec![
        iaam_store::bundle::BrokerAccountBindingSection {
            account: account.inner(),
            broker: "tinkoff".into(),
            broker_account: "invented-one".into(),
            recorded_at: "2026-09-27T00:00:00Z".into(),
        },
        iaam_store::bundle::BrokerAccountBindingSection {
            account: other.inner(),
            broker: "tinkoff".into(),
            broker_account: "invented-one".into(),
            recorded_at: "2026-09-27T00:00:00Z".into(),
        },
    ];
    corrupt.checksum = corrupt.compute_checksum();
    let error = SqliteStore::open_in_memory()
        .unwrap()
        .import_bundle(&corrupt)
        .expect_err("one number, two accounts: the archive is refused");
    let StoreError::BundleCorrupted { detail } = error else {
        panic!("expected a corruption refusal, got {error}");
    };
    assert!(
        detail.contains("invented-one") && detail.contains("more than one"),
        "the refusal names the number and the contradiction: {detail}"
    );
    assert!(!detail.contains("SQLite") && !detail.contains("trigger"));
}

#[test]
fn an_archive_naming_one_binding_twice_is_refused_by_name() {
    let (source, owner, account, _) = populated();
    let bundle = source.export_bundle(owner).unwrap();
    let mut corrupt = bundle;
    corrupt.broker_account_bindings = vec![
        iaam_store::bundle::BrokerAccountBindingSection {
            account: account.inner(),
            broker: "tinkoff".into(),
            broker_account: "invented-one".into(),
            recorded_at: "2026-09-27T00:00:00Z".into(),
        },
        iaam_store::bundle::BrokerAccountBindingSection {
            account: account.inner(),
            broker: "tinkoff".into(),
            broker_account: "invented-two".into(),
            recorded_at: "2026-09-27T00:00:00Z".into(),
        },
    ];
    corrupt.checksum = corrupt.compute_checksum();
    let error = SqliteStore::open_in_memory()
        .unwrap()
        .import_bundle(&corrupt)
        .expect_err("one account, one broker, two numbers: the archive is refused");
    let StoreError::BundleCorrupted { detail } = error else {
        panic!("expected a corruption refusal, got {error}");
    };
    assert!(
        detail.contains("twice"),
        "the refusal names the contradiction: {detail}"
    );
    assert!(!detail.contains("SQLite") && !detail.contains("trigger"));
}

#[test]
fn a_binding_naming_an_account_the_archive_does_not_carry_is_refused_by_name() {
    let (source, owner, _, _) = populated();
    let bundle = source.export_bundle(owner).unwrap();
    let absent = AccountId::new_random();
    let mut corrupt = bundle;
    corrupt.broker_account_bindings = vec![iaam_store::bundle::BrokerAccountBindingSection {
        account: absent.inner(),
        broker: "tinkoff".into(),
        broker_account: "invented-one".into(),
        recorded_at: "2026-09-27T00:00:00Z".into(),
    }];
    corrupt.checksum = corrupt.compute_checksum();
    let error = SqliteStore::open_in_memory()
        .unwrap()
        .import_bundle(&corrupt)
        .expect_err("a binding naming no carried account is refused");
    let StoreError::BundleCorrupted { detail } = error else {
        panic!("expected a corruption refusal, got {error}");
    };
    assert!(
        detail.contains(&absent.inner().to_string()),
        "the refusal names the account the archive does not hold: {detail}"
    );
    assert!(!detail.contains("SQLite") && !detail.contains("trigger"));
}

/// An archive written before the receipt fields existed still restores.
///
/// The file beside this test is **not** something this build exports: it was
/// written by the build at `2924582b`, from rows invented for it end to end, and
/// it keeps the checksum that build computed. That is the whole point — an
/// archive re-exported by this build would only prove that two readings of one
/// build agree, while the archive the owner actually holds was written by the
/// build that was in front of him when he took it.
///
/// The fields that make this a regression are the three receipts and the
/// revision a commit was planned from (`iaam-mkbfh.4`, `iaam-mkbfh.9.1`). They
/// are absent from this archive and default to `None`; with `#[serde(default)]`
/// alone, re-serializing for the checksum wrote them back as `null` keys and the
/// archive refused itself as `checksum does not match contents` — every archive
/// with an import session in it, which is every archive taken while a statement
/// was half-answered (ALX-2713 finding 1).
#[test]
fn an_archive_written_before_the_receipt_fields_existed_still_restores() {
    let archive: Bundle = serde_json::from_str(include_str!(
        "fixtures/bundle-schema-21-with-an-import-session.json"
    ))
    .expect("the archived JSON is the shape the exporter writes");

    assert_eq!(
        archive.schema_version, 21,
        "the archive predates this build"
    );
    assert_eq!(archive.import_sessions.len(), 1);
    assert_eq!(archive.import_observations.len(), 1);
    assert_eq!(archive.import_questions.len(), 1);
    assert_eq!(
        archive.import_sessions[0].commit_revision, None,
        "the build that wrote it could not state a commit revision"
    );
    assert_eq!(archive.import_sessions[0].commit_receipt, None);
    assert_eq!(archive.import_observations[0].intake_receipt, None);
    assert_eq!(archive.import_questions[0].answer_receipt, None);

    assert_eq!(
        archive.checksum,
        archive.compute_checksum(),
        "the checksum describes what this archive holds, and a field it never carried \
         must not appear in it as a null key"
    );

    let mut restored = SqliteStore::open_in_memory().expect("memory store");
    let outcome = restored
        .import_bundle(&archive)
        .expect("an archive carrying an import session must restore");
    assert_eq!(
        outcome,
        ImportOutcome::Applied {
            inserted: 0,
            duplicates: 0
        },
        "the archive holds pre-journal state and no facts"
    );

    let back = restored.export_bundle(archive.owner).expect("export");
    assert_eq!(back.import_sessions, archive.import_sessions);
    assert_eq!(back.import_observations, archive.import_observations);
    assert_eq!(back.import_questions, archive.import_questions);
}

#[test]
fn an_archive_written_at_schema_26_with_issue_terms_still_restores() {
    use serde::Serialize;
    use sha2::{Digest, Sha256};

    /// Exact schema-26 `IssueTermsSection` shape (no `current_face_value`,
    /// no `face_value_type`), serialized with CBOR just as a schema-26 build
    /// computed its bundle checksum.
    #[derive(Serialize)]
    struct LegacyIssueTermsV26<'a> {
        instrument_id: uuid::Uuid,
        source_id: &'a str,
        observed_at: &'a str,
        effective_from: Option<&'a str>,
        maturity_date: Option<&'a str>,
        initial_face_value: Option<&'a str>,
        face_currency_code: Option<&'a str>,
        coupon_periods_per_year: Option<i64>,
        day_count: Option<&'a str>,
        calendar: Option<&'a str>,
        default_declared: bool,
        default_technical: bool,
        recorded_at: &'a str,
    }

    #[derive(Serialize)]
    struct LegacyInstrumentV26<'a> {
        id: uuid::Uuid,
        kind: Option<&'a str>,
        symbol: &'a str,
        title: &'a str,
        denomination_currency: &'a str,
        settlement_currency: &'a str,
        quote_currency: &'a str,
        lineage_parent: Option<uuid::Uuid>,
        lineage_reason: Option<&'a str>,
    }

    #[derive(Serialize)]
    struct LegacyBundleContentV26<'a> {
        bundle_version: u32,
        schema_version: u32,
        schema_generation: Option<u32>,
        owner: OwnerId,
        events: &'a [iaam_core::event::Event],
        accounts: &'a [iaam_store::bundle::AccountSection],
        contours: &'a [iaam_store::bundle::ContourSection],
        instruments: &'a [LegacyInstrumentV26<'a>],
        issue_terms: &'a [LegacyIssueTermsV26<'a>],
    }

    let owner = OwnerId::new_random();
    let instrument = uuid::Uuid::new_v4();
    let instruments = [LegacyInstrumentV26 {
        id: instrument,
        kind: Some("bond"),
        symbol: "SU0000V26",
        title: "Legacy V26 Bond",
        denomination_currency: "RUB",
        settlement_currency: "RUB",
        quote_currency: "RUB",
        lineage_parent: None,
        lineage_reason: None,
    }];
    let issue_terms = [LegacyIssueTermsV26 {
        instrument_id: instrument,
        source_id: "moex-iss",
        observed_at: "2026-06-01T10:00:00Z",
        effective_from: None,
        maturity_date: Some("2028-02-02"),
        initial_face_value: Some("1000"),
        face_currency_code: Some("RUB"),
        coupon_periods_per_year: Some(2),
        day_count: None,
        calendar: None,
        default_declared: false,
        default_technical: false,
        recorded_at: "2026-06-01T10:00:00Z",
    }];
    let legacy_content = LegacyBundleContentV26 {
        bundle_version: 8,
        schema_version: 26,
        schema_generation: Some(1),
        owner,
        events: &[],
        accounts: &[],
        contours: &[],
        instruments: &instruments,
        issue_terms: &issue_terms,
    };
    let mut cbor_body = Vec::new();
    ciborium::into_writer(&legacy_content, &mut cbor_body).expect("cbor serialize");
    let digest = Sha256::digest(&cbor_body);
    let legacy_checksum: String = digest.iter().map(|b| format!("{b:02x}")).collect();

    let legacy_json = format!(
        r#"{{"bundle_version":8,"schema_version":26,"schema_generation":1,"exported_at":"2026-06-01T10:05:00Z","owner":"{}","events":[],"accounts":[],"contours":[],"instruments":[{{"id":"{instrument}","kind":"bond","symbol":"SU0000V26","title":"Legacy V26 Bond","denomination_currency":"RUB","settlement_currency":"RUB","quote_currency":"RUB","lineage_parent":null,"lineage_reason":null}}],"issue_terms":[{{"instrument_id":"{instrument}","source_id":"moex-iss","observed_at":"2026-06-01T10:00:00Z","effective_from":null,"maturity_date":"2028-02-02","initial_face_value":"1000","face_currency_code":"RUB","coupon_periods_per_year":2,"day_count":null,"calendar":null,"default_declared":false,"default_technical":false,"recorded_at":"2026-06-01T10:00:00Z"}}],"checksum":"{legacy_checksum}"}}"#,
        owner.inner()
    );
    assert!(!legacy_json.contains("\"current_face_value\""));
    assert!(!legacy_json.contains("\"face_value_type\""));

    let archive: Bundle = serde_json::from_str(&legacy_json).expect("deserialize schema-26 bundle");
    assert_eq!(archive.schema_version, 26);
    assert_eq!(archive.issue_terms.len(), 1);
    assert_eq!(archive.issue_terms[0].current_face_value, None);
    assert_eq!(archive.issue_terms[0].face_value_type, None);
    assert_eq!(
        archive.checksum,
        archive.compute_checksum(),
        "schema-26 archive checksum must remain valid without the new issue_terms fields"
    );

    let mut restored = SqliteStore::open_in_memory().expect("memory store");
    restored
        .import_bundle(&archive)
        .expect("schema-26 archive with issue_terms must restore");
    let restored_terms = restored
        .issue_terms_at_or_before(&instrument.to_string(), "moex-iss", "2026-06-02T00:00:00Z")
        .expect("query restored issue_terms")
        .expect("restored issue_terms row must exist");
    assert_eq!(restored_terms.initial_face_value.as_deref(), Some("1000"));
    assert_eq!(restored_terms.current_face_value, None);
    assert_eq!(restored_terms.face_value_type, None);
    let serialized = serde_json::to_string(&archive).expect("serialize archive");
    assert!(
        !serialized.contains("\"current_face_value\""),
        "absent current_face_value must not be serialized as null"
    );
    assert!(
        !serialized.contains("\"face_value_type\""),
        "absent face_value_type must not be serialized as null"
    );
}
