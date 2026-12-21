//! ADR 0042 point 4 for corrections: a repeat of one correction is recognised
//! as the same command and answered as the first call answered it.
//!
//! What a retry must not do: write a second fact, refuse the state its own
//! first call created, or claim «normal» about a fact a later correction
//! removed. What a different command under one key must do: be refused.

use std::path::PathBuf;
use std::sync::Arc;

use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::ports::{AccountView, Clock, Principal, Scope};
use iaam_app::scenarios::correction::{CorrectionOutcome, CorrectionRequest, correct_events};
use iaam_app::storage::SqliteStore;
use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates};
use iaam_core::event::kind::EventKind;
use iaam_core::event::leg::Leg;
use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash, RuleSettlement};
use iaam_core::event::{Confidence, Event, Relation};
use iaam_core::ids::{AccountId, ClassificationRuleId, EventId, OwnerId, SourceId};
use iaam_core::money::{CurrencyCode, Money, PostedMinor};
use iaam_ingest::Verdict;
use iaam_ingest::classification::Classification;
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::operation::{OperationDates, OperationKind, SubmittedOperation};
use time::macros::{date, time};
use uuid::Uuid;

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
            "iaam-app-correction-retry-{label}-{}",
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).expect("temporary directory");
        Self(path)
    }

    fn database(&self) -> PathBuf {
        self.0.join("iaam.sqlite")
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn services(database: &std::path::Path) -> AppServices {
    let adapter = Arc::new(SqliteAdapter::new(
        SqliteStore::open(database).expect("create database"),
    ));
    AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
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

/// A cash deposit filed by a standing rule, on `account`.
///
/// The rule makes the standing-decision notice part of every answer about this
/// row, and the second row filed by the same rule keeps that notice's count
/// from being zero by accident.
fn deposit(
    owner: OwnerId,
    account: AccountId,
    key: &str,
    rule: ClassificationRuleId,
    rule_version: u32,
) -> Event {
    let money = Money::new(PostedMinor::new(10_000), CurrencyCode::Rub);
    Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::CashIn { amount: money },
        dates: EventDates::for_cash(CashPostedDate(date!(2026 - 08 - 01))),
        order: EffectiveOrder::new(date!(2026 - 08 - 01), 1),
        legs: vec![Leg::cash(account, money)],
        provenance: Provenance::new(
            SourceId::declared(owner, account, "file"),
            RawHash::parse(&"d".repeat(64)).expect("invented hash"),
            ParserVersion("correction-retry/1".to_owned()),
        )
        .with_rule_settlement(RuleSettlement::Rule {
            rule,
            version: rule_version,
        }),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some(key.to_owned()),
    }
}

/// One owner, two accounts, one rule, and the two deposits the rule filed.
async fn seed(services: &AppServices, owner: OwnerId) -> (AccountId, AccountId, EventId) {
    let account = AccountId::new_random();
    let other = AccountId::new_random();
    for (id, title) in [(account, "Main"), (other, "Savings")] {
        services
            .store
            .upsert_account(
                owner,
                AccountView {
                    id,
                    title: title.to_owned(),
                    institution: Some("Invented Bank".to_owned()),
                },
            )
            .await
            .expect("seed account");
    }
    let rule = ClassificationRuleId::new_random();
    let corrected = deposit(owner, account, "correction-retry-target", rule, 3);
    let sibling = deposit(owner, other, "correction-retry-sibling", rule, 3);
    services
        .store
        .append_events(vec![corrected.clone(), sibling], IdentityScope::Source)
        .await
        .expect("seed the journal");
    (account, other, corrected.id)
}

fn reclassify(target: EventId, to: AccountId) -> CorrectionRequest {
    CorrectionRequest::Reclassification {
        target,
        classification: Classification::InternalTransfer { to },
    }
}

/// A replacement of `target` with a fresh deposit stated at `at`.
fn replace(target: EventId, account: AccountId, key: &str, at: time::Time) -> CorrectionRequest {
    CorrectionRequest::Replacement {
        target,
        operation: Box::new(SubmittedOperation {
            account,
            kind: OperationKind::Deposit {
                amount_minor: 10_000,
                currency: CurrencyCode::Rub,
            },
            dates: OperationDates {
                trade: None,
                settled: None,
                cash_posted: Some(date!(2026 - 08 - 01)),
                paid: None,
            },
            source_time: Some(at),
            idempotency_key: Some(key.to_owned()),
            source_operation_id: None,
            source_position_id: None,
            source_category: None,
            owner_category: None,
            source_code: None,
            source_kind: None,
            description: None,
            counterparty: None,
        }),
    }
}

async fn journal(services: &AppServices, owner: OwnerId) -> Vec<Event> {
    services
        .store
        .load_events_through(owner, time::Date::MAX)
        .await
        .expect("read the journal")
}

/// What one correction answered, without the identifiers a fresh attempt
/// generates for facts it writes: the verdict's kind, and the standing notice.
fn answer_shape(
    outcome: &CorrectionOutcome,
) -> (String, Option<(ClassificationRuleId, u32, usize)>) {
    let kind = match &outcome.verdict {
        Verdict::Provisional { .. } => "provisional".to_owned(),
        Verdict::Duplicate { .. } => "duplicate".to_owned(),
        other => format!("{other:?}"),
    };
    (
        kind,
        outcome
            .standing_rule
            .map(|standing| (standing.rule, standing.version, standing.still_filed)),
    )
}

#[tokio::test]
async fn a_retry_under_another_token_is_the_same_command() {
    let directory = TempDirectory::new("other-token");
    let services = services(&directory.database());
    let owner = OwnerId::new_random();
    let (_, other, target) = seed(&services, owner).await;

    let first_token = Uuid::new_v4();
    let first = correct_events(
        &services,
        &principal(owner, first_token),
        true,
        &[reclassify(target, other)],
    )
    .await
    .expect("the first correction commits");
    assert!(
        matches!(first[0].verdict, Verdict::Provisional { .. }),
        "{first:?}"
    );
    let written = journal(&services, owner).await.len();

    // A rotated token, or the owner's own after the agent's: who presented the
    // command is not part of it (ADR 0021, ADR 0042 point 4).
    let second = correct_events(
        &services,
        &principal(owner, Uuid::new_v4()),
        true,
        &[reclassify(target, other)],
    )
    .await
    .expect("the same command under another token is recognised");
    assert_eq!(
        second[0].verdict, first[0].verdict,
        "the retry answers what the first call answered"
    );
    assert_eq!(
        journal(&services, owner).await.len(),
        written,
        "the retry writes nothing"
    );
}

#[tokio::test]
async fn one_key_with_two_source_times_is_two_commands_and_is_refused() {
    let directory = TempDirectory::new("source-time");
    let services = services(&directory.database());
    let owner = OwnerId::new_random();
    let (account, _, target) = seed(&services, owner).await;
    let token = Uuid::new_v4();
    let key = "correction-retry-replacement";

    let first = correct_events(
        &services,
        &principal(owner, token),
        true,
        &[replace(target, account, key, time!(10:00))],
    )
    .await
    .expect("the first replacement commits");
    assert!(
        matches!(first[0].verdict, Verdict::Provisional { .. }),
        "{first:?}"
    );
    let written = journal(&services, owner).await.len();

    // The same key, the same amount and the same day, stated at another moment:
    // the source's time of day is what the command says, and is not in the
    // fingerprint that a key stands for.
    let refused = correct_events(
        &services,
        &principal(owner, token),
        true,
        &[replace(target, account, key, time!(11:00))],
    )
    .await
    .expect_err("a different command under one key is refused, not answered as a retry");
    assert!(
        matches!(refused, AppError::Conflict { .. }),
        "expected a conflict, got {refused:?}"
    );
    assert_eq!(
        journal(&services, owner).await.len(),
        written,
        "the refusal writes nothing"
    );
}

#[tokio::test]
async fn a_retry_of_a_key_whose_fact_was_reversed_is_refused_with_the_remedy() {
    let directory = TempDirectory::new("reversed-key");
    let services = services(&directory.database());
    let owner = OwnerId::new_random();
    let (account, _, target) = seed(&services, owner).await;
    let token = Uuid::new_v4();
    let key = "correction-retry-reversed";

    let first = correct_events(
        &services,
        &principal(owner, token),
        true,
        &[replace(target, account, key, time!(10:00))],
    )
    .await
    .expect("the first replacement commits");
    let replacement = match &first[0].verdict {
        Verdict::Provisional { event } => *event,
        other => panic!("the first answer records the replacement: {other:?}"),
    };

    // The fact under the key is retracted afterwards, which is what makes a
    // later repeat of the same correction a question rather than a retry.
    correct_events(
        &services,
        &principal(owner, token),
        true,
        &[CorrectionRequest::Reversal {
            target: replacement,
        }],
    )
    .await
    .expect("the replacement is reversed");
    let written = journal(&services, owner).await.len();

    let refused = correct_events(
        &services,
        &principal(owner, token),
        true,
        &[replace(target, account, key, time!(10:00))],
    )
    .await
    .expect_err("a key whose fact was withdrawn still gets the refusal of the write path");
    match refused {
        AppError::Conflict { what } => {
            assert!(what.contains("withdrawn"), "{what}");
            assert!(what.contains("relation: replacement"), "{what}");
        }
        other => panic!("expected a conflict with its remedy, got {other:?}"),
    }
    assert_eq!(
        journal(&services, owner).await.len(),
        written,
        "the refusal writes nothing"
    );
}

#[tokio::test]
async fn a_retry_answers_duplicate_where_the_first_call_answered_duplicate() {
    let directory = TempDirectory::new("duplicate-answer");
    let services = services(&directory.database());
    let owner = OwnerId::new_random();
    let (_, other, target) = seed(&services, owner).await;
    let token = Uuid::new_v4();
    let principal = principal(owner, token);

    // One batch naming the same fact twice: the first reversal is written and
    // the second is the duplicate the store reports.
    let batch = || {
        [
            reclassify(target, other),
            CorrectionRequest::Reversal { target },
        ]
    };
    let first = correct_events(&services, &principal, true, &batch())
        .await
        .expect("the batch commits");
    assert!(
        matches!(first[0].verdict, Verdict::Provisional { .. }),
        "the reclassification's replacement is written: {first:?}"
    );
    assert!(
        matches!(first[1].verdict, Verdict::Duplicate { .. }),
        "the second reversal of the target finds the first one's fact: {first:?}"
    );
    let written = journal(&services, owner).await.len();

    let retried = correct_events(&services, &principal, true, &batch())
        .await
        .expect("the identical retry is answered, not refused");
    assert_eq!(
        retried.iter().map(answer_shape).collect::<Vec<_>>(),
        first.iter().map(answer_shape).collect::<Vec<_>>(),
        "the retry answers what the first call answered, the standing notice included"
    );
    assert_eq!(
        journal(&services, owner).await.len(),
        written,
        "the retry writes nothing"
    );
}

/// A key an ordinary fact holds is not this correction's retry. The retry path
/// leaves it to the write path, whose refusal names the event that holds it —
/// answering «provisional» here would report a write the caller's key did not
/// produce.
#[tokio::test]
async fn a_key_held_by_an_ordinary_fact_is_refused_rather_than_answered_as_a_retry() {
    let directory = TempDirectory::new("occupied-by-ordinary");
    let services = services(&directory.database());
    let owner = OwnerId::new_random();
    let (account, _, target) = seed(&services, owner).await;
    let before = journal(&services, owner).await;

    // The seed's deposit is an ordinary fact under this key: no relation, so
    // it is not the replacement the request describes.
    let key = "correction-retry-target";
    let refused = correct_events(
        &services,
        &principal(owner, Uuid::new_v4()),
        true,
        &[replace(target, account, key, time!(10:00))],
    )
    .await
    .expect_err("a key an ordinary fact holds is occupied, not this correction's");

    let AppError::Conflict { what } = refused else {
        panic!("expected a conflict, got {refused:?}");
    };
    let holder = before
        .iter()
        .find(|event| event.idempotency_key.as_deref() == Some(key))
        .expect("an ordinary fact holds the key");
    assert!(what.contains("not this correction"), "{what}");
    assert!(
        what.contains(&holder.id.inner().to_string()),
        "the refusal names the event that holds the key: {what}"
    );
    assert_eq!(
        journal(&services, owner).await.len(),
        before.len(),
        "the refusal writes nothing"
    );
}

/// Seed two deposits filed by one standing rule and return both event ids so
/// tests can mutate the sibling between a first call and its retry.
async fn seed_pair(
    services: &AppServices,
    owner: OwnerId,
) -> (AccountId, AccountId, EventId, EventId) {
    let account = AccountId::new_random();
    let other = AccountId::new_random();
    for (id, title) in [(account, "Main"), (other, "Savings")] {
        services
            .store
            .upsert_account(
                owner,
                AccountView {
                    id,
                    title: title.to_owned(),
                    institution: Some("Invented Bank".to_owned()),
                },
            )
            .await
            .expect("seed account");
    }
    let rule = ClassificationRuleId::new_random();
    let corrected = deposit(owner, account, "correction-retry-target", rule, 3);
    let sibling = deposit(owner, other, "correction-retry-sibling", rule, 3);
    services
        .store
        .append_events(
            vec![corrected.clone(), sibling.clone()],
            IdentityScope::Source,
        )
        .await
        .expect("seed the journal");
    (account, other, corrected.id, sibling.id)
}

fn agent_principal(owner: OwnerId, token_id: Uuid) -> Principal {
    Principal {
        token_id,
        owner,
        scope: Scope::Agent,
    }
}

fn replace_unkeyed(target: EventId, account: AccountId, at: time::Time) -> CorrectionRequest {
    CorrectionRequest::Replacement {
        target,
        operation: Box::new(SubmittedOperation {
            account,
            kind: OperationKind::Deposit {
                amount_minor: 10_000,
                currency: CurrencyCode::Rub,
            },
            dates: OperationDates {
                trade: None,
                settled: None,
                cash_posted: Some(date!(2026 - 08 - 01)),
                paid: None,
            },
            source_time: Some(at),
            idempotency_key: None,
            source_operation_id: None,
            source_position_id: None,
            source_category: None,
            owner_category: None,
            source_code: None,
            source_kind: None,
            description: None,
            counterparty: None,
        }),
    }
}

#[tokio::test]
async fn a_retried_batch_naming_an_already_held_correction_twice_returns_the_first_calls_answers() {
    let directory = TempDirectory::new("held-duplicate-batch");
    let services = services(&directory.database());
    let owner = OwnerId::new_random();
    let (_, _, target, sibling) = seed_pair(&services, owner).await;
    let owner_principal = principal(owner, Uuid::new_v4());

    // Occupy the reversal key before the batch call arrives.
    let prior = correct_events(
        &services,
        &owner_principal,
        true,
        &[CorrectionRequest::Reversal { target }],
    )
    .await
    .expect("prior reversal commits");
    let prior_id = match prior[0].verdict {
        Verdict::Provisional { event } => event,
        ref other => panic!("expected provisional verdict, got {other:?}"),
    };

    // First call of a batch naming the same already-held correction twice:
    // on 3f9ea793 `recorded_corrections` already tracks `claimed` and writes no
    // new facts, so both calls produce `[Provisional, Duplicate]` on their own.
    // The stored receipt is still required so this zero-write batch replays the
    // exact first `CorrectionOutcome` (verdicts, ids, and standing-rule notice)
    // rather than recomputing a drifted answer from the later journal.
    let batch = [
        CorrectionRequest::Reversal { target },
        CorrectionRequest::Reversal { target },
    ];
    let first = correct_events(&services, &owner_principal, true, &batch)
        .await
        .expect("zero-write duplicate batch succeeds");
    assert_eq!(first.len(), 2);
    assert_eq!(first[0].verdict, Verdict::Provisional { event: prior_id });
    assert_eq!(first[1].verdict, Verdict::Duplicate { existing: prior_id });
    assert_eq!(
        first[0].standing_rule.map(|rule| rule.still_filed),
        Some(1),
        "sibling is still effective at the time of the first batch call"
    );

    // Mutate the sibling row so a journal-reconstructed retry would compute a
    // different standing-rule count than the first call returned.
    correct_events(
        &services,
        &owner_principal,
        true,
        &[CorrectionRequest::Reversal { target: sibling }],
    )
    .await
    .expect("sibling reversal commits");
    let written = journal(&services, owner).await.len();

    let retried = correct_events(&services, &owner_principal, true, &batch)
        .await
        .expect("retry replays stored receipt");
    assert_eq!(
        retried, first,
        "retry must return the exact verdicts and standing notices of the first call"
    );
    assert_eq!(
        journal(&services, owner).await.len(),
        written,
        "retry writes nothing"
    );
}

#[tokio::test]
async fn a_retried_unkeyed_replacement_batch_returns_the_first_calls_answer() {
    let directory = TempDirectory::new("unkeyed-replacement");
    let services = services(&directory.database());
    let owner = OwnerId::new_random();
    let (account, _, target) = seed(&services, owner).await;
    let owner_principal = principal(owner, Uuid::new_v4());

    // On 3f9ea793 an unkeyed replacement cannot be reconstructed from the
    // journal: the first call returns `Provisional { event: first_id }`, while
    // the retry fails in `resolve` instead of returning that verdict and id.
    let batch = [replace_unkeyed(target, account, time!(10:00))];
    let first = correct_events(&services, &owner_principal, true, &batch)
        .await
        .expect("unkeyed replacement commits");
    let first_id = match first[0].verdict {
        Verdict::Provisional { event } => event,
        ref other => panic!("expected provisional verdict, got {other:?}"),
    };
    let written = journal(&services, owner).await.len();

    let retried = correct_events(&services, &owner_principal, true, &batch)
        .await
        .expect("identical retry of unkeyed replacement replays its stored receipt");
    assert_eq!(retried[0].verdict, Verdict::Provisional { event: first_id });
    assert_eq!(retried, first);
    assert_eq!(
        journal(&services, owner).await.len(),
        written,
        "retry writes nothing"
    );
}

#[tokio::test]
async fn a_retried_unkeyed_replacement_whose_fact_was_reversed_does_not_replay_a_stale_receipt() {
    let directory = TempDirectory::new("unkeyed-replacement-reversed");
    let services = services(&directory.database());
    let owner = OwnerId::new_random();
    let (account, _, target) = seed(&services, owner).await;
    let owner_principal = principal(owner, Uuid::new_v4());

    let batch = [replace_unkeyed(target, account, time!(10:00))];
    let first = correct_events(&services, &owner_principal, true, &batch)
        .await
        .expect("unkeyed replacement commits");
    let replacement = match first[0].verdict {
        Verdict::Provisional { event } => event,
        ref other => panic!("expected provisional verdict, got {other:?}"),
    };

    correct_events(
        &services,
        &owner_principal,
        true,
        &[CorrectionRequest::Reversal {
            target: replacement,
        }],
    )
    .await
    .expect("replacement reversal commits");
    let written = journal(&services, owner).await.len();

    let refused = correct_events(&services, &owner_principal, true, &batch)
        .await
        .expect_err("a receipt naming a withdrawn fact must not be replayed as provisional");
    assert!(
        matches!(refused, AppError::Invalid { .. }),
        "expected resolve refusal after withdrawing the recorded replacement, got {refused:?}"
    );
    assert_eq!(
        journal(&services, owner).await.len(),
        written,
        "the refusal writes nothing"
    );
}

#[tokio::test]
async fn a_correction_receipt_is_scoped_by_batch_owner_and_agent() {
    let directory = TempDirectory::new("receipt-scoping");
    let services = services(&directory.database());
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let other = AccountId::new_random();
    for (id, title) in [(account, "Main"), (other, "Savings")] {
        services
            .store
            .upsert_account(
                owner,
                AccountView {
                    id,
                    title: title.to_owned(),
                    institution: Some("Invented Bank".to_owned()),
                },
            )
            .await
            .expect("seed account");
    }
    let rule = ClassificationRuleId::new_random();
    let target_event = deposit(owner, account, "scoping-target", rule, 3);
    let sibling_1 = deposit(owner, other, "scoping-sibling-1", rule, 3);
    let sibling_2 = deposit(owner, other, "scoping-sibling-2", rule, 3);
    let target = target_event.id;
    let sibling_1_id = sibling_1.id;
    let sibling_2_id = sibling_2.id;
    services
        .store
        .append_events(
            vec![target_event, sibling_1, sibling_2],
            IdentityScope::Source,
        )
        .await
        .expect("seed three ruled deposits");

    let owner_a = principal(owner, Uuid::new_v4());
    let owner_b = principal(owner, Uuid::new_v4());
    let agent_a = agent_principal(owner, Uuid::new_v4());
    let agent_b = agent_principal(owner, Uuid::new_v4());

    let batch = [
        CorrectionRequest::Reversal { target },
        CorrectionRequest::Reversal { target },
    ];
    let owner_first = correct_events(&services, &owner_a, true, &batch)
        .await
        .expect("owner batch commits");
    assert_eq!(
        owner_first[0].standing_rule.map(|rule| rule.still_filed),
        Some(2)
    );

    // Reverse sibling_1 so any fresh evaluation observes still_filed = 1.
    correct_events(
        &services,
        &owner_a,
        true,
        &[CorrectionRequest::Reversal {
            target: sibling_1_id,
        }],
    )
    .await
    .expect("first sibling reversal commits");

    // Another owner token shares the owner receipt scope (still_filed = 2).
    let owner_retry = correct_events(&services, &owner_b, true, &batch)
        .await
        .expect("second owner token replays owner receipt");
    assert_eq!(owner_retry, owner_first);

    // A different batch (single reversal instead of duplicate pair) does not
    // hit the two-element batch receipt and computes live still_filed = 1.
    let different_batch = correct_events(
        &services,
        &owner_a,
        true,
        &[CorrectionRequest::Reversal { target }],
    )
    .await
    .expect("different batch computes its own answer");
    assert_eq!(different_batch.len(), 1);
    assert_eq!(
        different_batch[0]
            .standing_rule
            .map(|rule| rule.still_filed),
        Some(1),
        "different batch must not replay the two-element batch receipt"
    );

    // Agent A must not read the owner's receipt (still_filed = 2); it computes
    // live still_filed = 1 and records its own agent-scoped receipt.
    let agent_a_first = correct_events(&services, &agent_a, true, &batch)
        .await
        .expect("agent A runs under its own receipt scope");
    assert_eq!(
        agent_a_first[0].standing_rule.map(|rule| rule.still_filed),
        Some(1),
        "agent A must not read owner's stored receipt"
    );

    // Reverse sibling_2 so live still_filed drops to 0.
    correct_events(
        &services,
        &owner_a,
        true,
        &[CorrectionRequest::Reversal {
            target: sibling_2_id,
        }],
    )
    .await
    .expect("second sibling reversal commits");

    // Agent A retrying replays its own stored receipt (still_filed = 1).
    let agent_a_retry = correct_events(&services, &agent_a, true, &batch)
        .await
        .expect("agent A replays its own receipt");
    assert_eq!(agent_a_retry, agent_a_first);

    // Agent B must not read either Owner's (2) or Agent A's (1) receipt.
    let agent_b_first = correct_events(&services, &agent_b, true, &batch)
        .await
        .expect("agent B runs under its own receipt scope");
    assert_eq!(
        agent_b_first[0].standing_rule.map(|rule| rule.still_filed),
        Some(0),
        "agent B must not read owner's or agent A's stored receipt"
    );

    // A different owner cannot read owner 1's receipt and gets an unknown-target error.
    let other_owner = OwnerId::new_random();
    let foreign_err = correct_events(
        &services,
        &principal(other_owner, Uuid::new_v4()),
        true,
        &batch,
    )
    .await
    .expect_err("another owner must not read owner 1's receipt");
    assert!(
        matches!(foreign_err, AppError::Invalid { .. }),
        "expected invalid target for foreign owner, got {foreign_err:?}"
    );
}
