//! Idempotency and deduplication (§10.6).
//!
//! Five hierarchy levels and the rule they exist for:
//! a probable duplicate is shown to the owner rather than deleted.

use iaam_core::event::provenance::RawHash;
use iaam_core::ids::{AccountId, EventId, InstrumentId, SourceId};
use iaam_core::money::CurrencyCode;
use iaam_ingest::dedup::{
    DedupDecision, DedupKey, DedupLevel, DocumentContext, IdentityScope, KnownRecord,
    StatementRowKey, assess, canonical_form, choose_key, fingerprint, stamp_statement_row_keys,
};
use iaam_ingest::{OperationDates, OperationKind, SubmittedOperation};
use time::macros::date;
use uuid::Uuid;

fn hash(seed: &str) -> RawHash {
    RawHash::parse(&seed.repeat(64)).unwrap()
}

fn deposit(account: AccountId, minor: i64) -> SubmittedOperation {
    SubmittedOperation {
        account,
        kind: OperationKind::Deposit {
            amount_minor: minor,
            currency: CurrencyCode::Rub,
        },
        dates: OperationDates {
            cash_posted: Some(date!(2026 - 04 - 01)),
            ..OperationDates::default()
        },
        source_time: None,
        idempotency_key: None,
        source_operation_id: None,
        source_position_id: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        source_kind: None,
        description: None,
        counterparty: None,
    }
}

/// Document row: both the document and locator are known.
fn from_row(account: AccountId, document: &RawHash, row: u64) -> DocumentContext {
    DocumentContext {
        broker_api_source: None,
        account,
        document: Some(document.clone()),
        sheet: Some("Сделки".to_owned()),
        row: Some(row),
        identity_scope: IdentityScope::Source,
    }
}

/// Channel without a file: broker API.
fn from_stream(account: AccountId) -> DocumentContext {
    DocumentContext {
        broker_api_source: Some(SourceId(Uuid::from_u128(10))),
        account,
        document: None,
        sheet: None,
        row: None,
        identity_scope: IdentityScope::Source,
    }
}

fn recorded(operation: &SubmittedOperation, context: &DocumentContext) -> KnownRecord {
    KnownRecord {
        fact: None,
        event: EventId::new_random(),
        source: context
            .broker_api_source
            .unwrap_or(SourceId(Uuid::from_u128(20))),
        account: operation.account,
        source_operation_id: operation.source_operation_id.clone(),
        idempotency_key: operation.idempotency_key.clone(),
        fingerprint: fingerprint(operation),
        document: context.document.clone(),
        sheet: context.sheet.clone(),
        row: context.row,
    }
}

#[test]
fn fingerprint_diagnostics_name_present_fields_without_exposing_values() {
    let mut operation = deposit(AccountId::new_random(), 987_654_321);
    operation.source_operation_id = Some("private-source-id".to_owned());
    operation.idempotency_key = Some("private-client-key".to_owned());
    let before = fingerprint(&operation);

    assert_eq!(
        iaam_ingest::dedup::fingerprint_fields(&operation),
        [
            "account",
            "dates.cash_posted",
            "kind.Deposit.amount_minor",
            "kind.Deposit.currency",
        ]
    );
    assert_eq!(fingerprint(&operation), before);

    operation.kind = OperationKind::Income {
        instrument: None,
        gross_minor: 123_456,
        currency: CurrencyCode::Rub,
        kind: None,
    };
    assert_eq!(
        iaam_ingest::dedup::fingerprint_fields(&operation),
        [
            "account",
            "dates.cash_posted",
            "kind.Income.currency",
            "kind.Income.gross_minor",
        ]
    );
    operation.kind = OperationKind::Income {
        instrument: Some(InstrumentId::new_random()),
        gross_minor: 123_456,
        currency: CurrencyCode::Rub,
        kind: None,
    };
    assert!(
        iaam_ingest::dedup::fingerprint_fields(&operation)
            .contains(&"kind.Income.instrument".to_owned())
    );
}

#[test]
fn journal_fingerprint_diagnostics_follow_the_fact_schema() {
    use iaam_core::event::offer::{OfferExerciseAction, OfferSubmissionId};
    use iaam_core::money::Quantity;
    use iaam_ingest::journal_event::{JournalFact, SubmittedJournalEvent};

    let submitted = SubmittedJournalEvent {
        account: AccountId::new_random(),
        fact: JournalFact::OfferExercise {
            action: OfferExerciseAction::Cancelled {
                submission: OfferSubmissionId::new_random(),
                quantity: Quantity::zero(),
            },
            day: date!(2026 - 04 - 01),
        },
        cash_posted: None,
        idempotency_key: Some("private-client-key".to_owned()),
        source_operation_id: Some("private-source-id".to_owned()),
    };
    let before = iaam_ingest::dedup::fingerprint_journal_event(&submitted);
    assert_eq!(
        iaam_ingest::dedup::journal_fingerprint_fields(&submitted),
        [
            "account",
            "fact.OfferExercise.action.Cancelled.quantity",
            "fact.OfferExercise.action.Cancelled.submission",
            "fact.OfferExercise.day",
        ]
    );
    assert_eq!(
        iaam_ingest::dedup::fingerprint_journal_event(&submitted),
        before
    );
}

#[test]
fn the_strongest_available_key_wins() {
    // Hierarchy from strongest to weakest: a stable source identifier
    // is stronger than a client key, and a client key is stronger than a file location.
    // Using a weak key when a strong one is available means losing deduplication
    // accuracy for no reason.
    let mut operation = deposit(AccountId::new_random(), 100_000);
    operation.source_operation_id = Some("OP-4417".to_owned());
    operation.idempotency_key = Some("client-1".to_owned());
    let document = hash("a");

    assert_eq!(
        choose_key(&operation, &from_row(operation.account, &document, 7)),
        Some(DedupKey::SourceOperationId("OP-4417".to_owned()))
    );
}

#[test]
fn the_client_key_is_taken_when_the_source_names_nothing() {
    let mut operation = deposit(AccountId::new_random(), 100_000);
    operation.idempotency_key = Some("client-1".to_owned());

    assert_eq!(
        choose_key(&operation, &from_stream(operation.account)),
        Some(DedupKey::IdempotencyKey("client-1".to_owned()))
    );
}

#[test]
fn the_row_locator_outranks_a_bare_fingerprint() {
    // A fingerprint is not identity: two legitimate identical purchases
    // produce one fingerprint. A locator is identity.
    let operation = deposit(AccountId::new_random(), 100_000);
    let document = hash("b");

    assert_eq!(
        choose_key(&operation, &from_row(operation.account, &document, 7)),
        Some(DedupKey::DocumentRow {
            document,
            sheet: Some("Сделки".to_owned()),
            row: 7,
        })
    );
}

#[test]
fn a_channel_without_a_row_number_falls_back_to_the_fingerprint() {
    // A statement parsed without a table: the document exists, but there is no row number.
    // This is level 3 of §10.6.
    let operation = deposit(AccountId::new_random(), 100_000);
    let document = hash("c");
    let context = DocumentContext {
        broker_api_source: None,
        account: operation.account,
        document: Some(document.clone()),
        sheet: None,
        row: None,
        identity_scope: IdentityScope::Source,
    };

    assert_eq!(
        choose_key(&operation, &context),
        Some(DedupKey::NormalizedFingerprint {
            document,
            fingerprint: fingerprint(&operation),
        })
    );
}

#[test]
fn a_submission_that_nothing_identifies_has_no_key() {
    // A channel without a file or identifiers: there is no hard key, and
    // one must not be invented—the probabilistic level remains.
    let operation = deposit(AccountId::new_random(), 100_000);
    assert_eq!(
        choose_key(&operation, &from_stream(operation.account)),
        None
    );
}

#[test]
fn two_identical_purchases_on_one_day_are_not_a_duplicate() {
    // Direct requirement of §10.6. The natural key “account + date + amount”
    // would declare them to be the same transaction, and the second purchase would disappear
    // from the portfolio—silently and forever.
    let account = AccountId::new_random();
    let document = hash("d");
    let first = deposit(account, 100_000);
    let first_context = from_row(account, &document, 7);
    let known = vec![recorded(&first, &first_context)];

    // Same operation, but a different row of the same document.
    let second = deposit(account, 100_000);
    let second_context = from_row(account, &document, 8);
    let key = choose_key(&second, &second_context);

    assert_eq!(
        assess(key.as_ref(), &fingerprint(&second), &second_context, &known),
        DedupDecision::Fresh,
        "the document itself is evidence that there were two operations"
    );
}

#[test]
fn reloading_the_same_document_duplicates_every_row() {
    // Same file, same rows: the normal path is that the owner uploaded
    // the report twice.
    let account = AccountId::new_random();
    let document = hash("e");
    let rows = [7_u64, 8, 9];
    let known: Vec<KnownRecord> = rows
        .iter()
        .map(|row| {
            recorded(
                &deposit(account, 100_000),
                &from_row(account, &document, *row),
            )
        })
        .collect();

    for row in rows {
        let operation = deposit(account, 100_000);
        let context = from_row(account, &document, row);
        let key = choose_key(&operation, &context);
        let decision = assess(key.as_ref(), &fingerprint(&operation), &context, &known);
        let DedupDecision::Duplicate { key, .. } = decision else {
            panic!("reloading row {row} must be a duplicate: {decision:?}");
        };
        assert_eq!(key.level(), DedupLevel::DocumentRow);
    }
}

#[test]
fn the_same_fingerprint_across_documents_is_only_a_hint() {
    // The fingerprint matched, but the documents differ: this may be a legitimate
    // identical operation. Show it, do not delete it.
    let account = AccountId::new_random();
    let earlier = deposit(account, 100_000);
    let known = vec![recorded(&earlier, &from_row(account, &hash("a"), 7))];

    let later = deposit(account, 100_000);
    let context = from_row(account, &hash("b"), 3);
    let key = choose_key(&later, &context);
    let decision = assess(key.as_ref(), &fingerprint(&later), &context, &known);

    assert_eq!(
        decision,
        DedupDecision::PossibleDuplicate {
            of: known[0].event,
            level: DedupLevel::Probabilistic,
        }
    );
}

#[test]
fn a_possible_duplicate_is_still_recorded() {
    // A probabilistic assessment does not result in automatic deletion
    // (§10.6): the decision must differ from `Duplicate` precisely in that
    // it does not cancel the record.
    let account = AccountId::new_random();
    let known = vec![recorded(&deposit(account, 100_000), &from_stream(account))];
    let operation = deposit(account, 100_000);
    let context = from_row(account, &hash("f"), 1);
    let key = choose_key(&operation, &context);

    let decision = assess(key.as_ref(), &fingerprint(&operation), &context, &known);
    assert!(
        decision.records_the_row(),
        "probable duplicate is recorded: {decision:?}"
    );
    assert!(
        !DedupDecision::Duplicate {
            key: DedupKey::IdempotencyKey("k".to_owned()),
            existing: EventId::new_random(),
        }
        .records_the_row()
    );
    assert!(DedupDecision::Fresh.records_the_row());
}

#[test]
fn two_identical_submissions_from_a_stream_are_a_hint() {
    // A channel without a file has no evidence that there were two operations:
    // there is no document showing two rows. Silently treating this as
    // `Fresh` would double the position, and §10.6 requires showing it.
    let account = AccountId::new_random();
    let known = vec![recorded(&deposit(account, 100_000), &from_stream(account))];
    let repeat = deposit(account, 100_000);
    let context = from_stream(account);

    assert_eq!(
        assess(
            choose_key(&repeat, &context).as_ref(),
            &fingerprint(&repeat),
            &context,
            &known
        ),
        DedupDecision::PossibleDuplicate {
            of: known[0].event,
            level: DedupLevel::Probabilistic,
        }
    );
}

#[test]
fn the_client_key_catches_a_resubmission_without_a_document() {
    let account = AccountId::new_random();
    let mut operation = deposit(account, 100_000);
    operation.idempotency_key = Some("client-1".to_owned());
    let context = from_stream(account);
    let known = vec![recorded(&operation, &context)];

    // A repeat with the same key but a different amount: the client repeated the request,
    // rather than submitting a new operation.
    let mut repeat = deposit(account, 999_000);
    repeat.idempotency_key = Some("client-1".to_owned());
    let key = choose_key(&repeat, &context);

    assert_eq!(
        assess(key.as_ref(), &fingerprint(&repeat), &context, &known),
        DedupDecision::Duplicate {
            key: DedupKey::IdempotencyKey("client-1".to_owned()),
            existing: known[0].event,
        }
    );
}

#[test]
fn repeated_source_wins_locator_and_becomes_duplicate() {
    let account = AccountId::new_random();
    let document = hash("1");
    let mut first = deposit(account, 100_000);
    first.source_operation_id = Some("OP-4417".to_owned());
    let known = vec![recorded(&first, &from_row(account, &document, 7))];

    let mut repeat = deposit(account, 999_000);
    repeat.source_operation_id = Some("OP-4417".to_owned());
    let context = from_row(account, &document, 8);
    let key = choose_key(&repeat, &context);

    assert_eq!(
        assess(key.as_ref(), &fingerprint(&repeat), &context, &known),
        DedupDecision::Duplicate {
            key: DedupKey::SourceOperationId("OP-4417".to_owned()),
            existing: known[0].event,
        }
    );
}

#[test]
fn different_source_identifiers_do_not_merge() {
    let account = AccountId::new_random();
    let mut first = deposit(account, 100_000);
    first.source_operation_id = Some("OP-1".to_owned());
    let known = vec![recorded(&first, &from_stream(account))];

    let mut incoming = deposit(account, 100_001);
    incoming.source_operation_id = Some("OP-2".to_owned());
    let context = from_stream(account);
    let key = choose_key(&incoming, &context);

    assert_eq!(
        assess(key.as_ref(), &fingerprint(&incoming), &context, &known),
        DedupDecision::Fresh
    );
}

#[test]
fn distinct_api_keys_with_equal_fingerprints_are_fresh_but_repeated_keys_are_duplicates() {
    let account = AccountId::new_random();
    let context = from_stream(account);
    let mut first = deposit(account, 100_000);
    first.source_operation_id = Some("first".to_owned());
    let known = vec![recorded(&first, &context)];
    let mut incoming = first.clone();
    incoming.source_operation_id = Some("second".to_owned());
    let (decision, rule) = iaam_ingest::dedup::assess_with_rule(
        choose_key(&incoming, &context).as_ref(),
        &fingerprint(&incoming),
        &context,
        &known,
    );
    assert_eq!(decision, DedupDecision::Fresh);
    assert_eq!(
        rule,
        iaam_ingest::dedup::DedupRule::DistinctSourceKeysWithinChannel
    );
    assert_eq!(
        iaam_ingest::dedup::assess_with_rule(
            choose_key(&first, &context).as_ref(),
            &fingerprint(&first),
            &context,
            &known,
        ),
        (
            DedupDecision::Duplicate {
                key: DedupKey::SourceOperationId("first".to_owned()),
                existing: known[0].event,
            },
            iaam_ingest::dedup::DedupRule::KeyMatch
        )
    );
}

#[test]
fn independent_sources_and_missing_keys_retain_fingerprint_hints() {
    let account = AccountId::new_random();
    let context = from_stream(account);
    let mut first = deposit(account, 100_000);
    first.source_operation_id = Some("first".to_owned());
    let known = recorded(&first, &context);
    let mut incoming = first.clone();
    incoming.source_operation_id = Some("second".to_owned());

    let mut another_source = known.clone();
    another_source.source = SourceId::new_random();
    let mut manual = context.clone();
    manual.broker_api_source = None;
    let mut profile = known.clone();
    profile.document = Some(hash("b"));
    let mut missing_known_key = known.clone();
    missing_known_key.source_operation_id = None;
    let mut empty_known_key = known.clone();
    empty_known_key.source_operation_id = Some(String::new());
    let mut other_account = known.clone();
    other_account.account = AccountId::new_random();
    // Force the same fingerprint to isolate the account-evidence guard.
    for (candidate, incoming_context, source_key) in [
        (another_source, context.clone(), Some("second")),
        (known.clone(), manual, Some("second")),
        (profile, context.clone(), Some("second")),
        (missing_known_key, context.clone(), Some("second")),
        (empty_known_key, context.clone(), Some("second")),
        (known.clone(), context.clone(), None),
        (known.clone(), context.clone(), Some("")),
        (other_account, context.clone(), Some("second")),
    ] {
        incoming.source_operation_id = source_key.map(str::to_owned);
        let (decision, rule) = iaam_ingest::dedup::assess_with_rule(
            choose_key(&incoming, &incoming_context).as_ref(),
            &fingerprint(&incoming),
            &incoming_context,
            std::slice::from_ref(&candidate),
        );
        assert_eq!(
            decision,
            DedupDecision::PossibleDuplicate {
                of: candidate.event,
                level: DedupLevel::Probabilistic,
            }
        );
        assert_eq!(
            rule,
            iaam_ingest::dedup::DedupRule::FingerprintAcrossSources
        );
    }
}

#[test]
fn same_channel_distinct_keys_do_not_hide_an_independent_fingerprint_match() {
    let account = AccountId::new_random();
    let context = from_stream(account);
    let mut first = deposit(account, 100_000);
    first.source_operation_id = Some("first".to_owned());
    let same_channel = recorded(&first, &context);
    let mut independent = same_channel.clone();
    independent.event = EventId::new_random();
    independent.source = SourceId::new_random();
    let mut incoming = first;
    incoming.source_operation_id = Some("second".to_owned());
    for known in [
        vec![same_channel.clone(), independent.clone()],
        vec![independent.clone(), same_channel],
    ] {
        assert_eq!(
            assess(
                choose_key(&incoming, &context).as_ref(),
                &fingerprint(&incoming),
                &context,
                &known
            ),
            DedupDecision::PossibleDuplicate {
                of: independent.event,
                level: DedupLevel::Probabilistic
            }
        );
    }
}

#[test]
fn account_scope_allows_reused_source_identifier_across_accounts() {
    let first_account = AccountId::new_random();
    let second_account = AccountId::new_random();
    let mut first = deposit(first_account, 100_000);
    first.source_operation_id = Some("OP-ACCOUNT-1".to_owned());
    let context = DocumentContext {
        broker_api_source: None,
        account: second_account,
        document: None,
        sheet: None,
        row: None,
        identity_scope: IdentityScope::Account,
    };
    let known = vec![recorded(&first, &context)];

    let mut incoming = deposit(second_account, 100_000);
    incoming.source_operation_id = Some("OP-ACCOUNT-1".to_owned());
    let key = choose_key(&incoming, &context);

    assert_eq!(
        assess(key.as_ref(), &fingerprint(&incoming), &context, &known),
        DedupDecision::Fresh
    );
}

#[test]
fn account_scope_repeats_same_account_source_identifier_as_duplicate() {
    let account = AccountId::new_random();
    let mut first = deposit(account, 100_000);
    first.source_operation_id = Some("OP-ACCOUNT-2".to_owned());
    let context = DocumentContext {
        broker_api_source: None,
        account,
        document: None,
        sheet: None,
        row: None,
        identity_scope: IdentityScope::Account,
    };
    let known = vec![recorded(&first, &context)];

    let mut incoming = deposit(account, 999_000);
    incoming.source_operation_id = Some("OP-ACCOUNT-2".to_owned());
    let key = choose_key(&incoming, &context);

    assert!(matches!(
        assess(key.as_ref(), &fingerprint(&incoming), &context, &known),
        DedupDecision::Duplicate {
            key: DedupKey::SourceOperationId(id),
            existing,
        } if id == "OP-ACCOUNT-2" && existing == known[0].event
    ));
}

#[test]
fn source_scope_reused_identifier_across_accounts_remains_duplicate() {
    let first_account = AccountId::new_random();
    let second_account = AccountId::new_random();
    let mut first = deposit(first_account, 100_000);
    first.source_operation_id = Some("OP-SOURCE-1".to_owned());
    let context = DocumentContext {
        broker_api_source: None,
        account: second_account,
        document: None,
        sheet: None,
        row: None,
        identity_scope: IdentityScope::Source,
    };
    let known = vec![recorded(&first, &context)];

    let mut incoming = deposit(second_account, 100_000);
    incoming.source_operation_id = Some("OP-SOURCE-1".to_owned());
    let key = choose_key(&incoming, &context);

    assert!(matches!(
        assess(key.as_ref(), &fingerprint(&incoming), &context, &known),
        DedupDecision::Duplicate { existing, .. } if existing == known[0].event
    ));
}

#[test]
fn source_scope_repeated_identifier_same_account_remains_duplicate() {
    let account = AccountId::new_random();
    let mut first = deposit(account, 100_000);
    first.source_operation_id = Some("OP-SOURCE-2".to_owned());
    let context = DocumentContext {
        broker_api_source: None,
        account,
        document: None,
        sheet: None,
        row: None,
        identity_scope: IdentityScope::Source,
    };
    let known = vec![recorded(&first, &context)];

    let mut incoming = deposit(account, 999_000);
    incoming.source_operation_id = Some("OP-SOURCE-2".to_owned());
    let key = choose_key(&incoming, &context);

    assert!(matches!(
        assess(key.as_ref(), &fingerprint(&incoming), &context, &known),
        DedupDecision::Duplicate { existing, .. } if existing == known[0].event
    ));
}

#[test]
fn same_document_and_fingerprint_become_duplicate() {
    let account = AccountId::new_random();
    let document = hash("2");
    let context = DocumentContext {
        broker_api_source: None,
        account,
        document: Some(document.clone()),
        sheet: None,
        row: None,
        identity_scope: IdentityScope::Source,
    };
    let first = deposit(account, 100_000);
    let known = vec![recorded(&first, &context)];
    let repeat = deposit(account, 100_000);
    let key = choose_key(&repeat, &context);

    assert_eq!(
        assess(key.as_ref(), &fingerprint(&repeat), &context, &known),
        DedupDecision::Duplicate {
            key: DedupKey::NormalizedFingerprint {
                document,
                fingerprint: fingerprint(&repeat),
            },
            existing: known[0].event,
        }
    );
}

#[test]
fn same_document_with_different_fingerprint_enters_journal() {
    let account = AccountId::new_random();
    let document = hash("3");
    let context = DocumentContext {
        broker_api_source: None,
        account,
        document: Some(document),
        sheet: None,
        row: None,
        identity_scope: IdentityScope::Source,
    };
    let known = vec![recorded(&deposit(account, 100_000), &context)];
    let incoming = deposit(account, 100_001);
    let key = choose_key(&incoming, &context);

    assert_eq!(
        assess(key.as_ref(), &fingerprint(&incoming), &context, &known),
        DedupDecision::Fresh
    );
}

#[test]
fn different_document_with_same_fingerprint_remains_a_hint() {
    let account = AccountId::new_random();
    let known_context = DocumentContext {
        broker_api_source: None,
        account,
        document: Some(hash("4")),
        sheet: None,
        row: None,
        identity_scope: IdentityScope::Source,
    };
    let incoming_context = DocumentContext {
        broker_api_source: None,
        account,
        document: Some(hash("5")),
        sheet: None,
        row: None,
        identity_scope: IdentityScope::Source,
    };
    let first = deposit(account, 100_000);
    let known = vec![recorded(&first, &known_context)];
    let incoming = deposit(account, 100_000);
    let key = choose_key(&incoming, &incoming_context);

    assert_eq!(
        assess(
            key.as_ref(),
            &fingerprint(&incoming),
            &incoming_context,
            &known
        ),
        DedupDecision::PossibleDuplicate {
            of: known[0].event,
            level: DedupLevel::Probabilistic,
        }
    );
}

#[test]
fn owner_hint_contains_fifth_level() {
    let account = AccountId::new_random();
    let known_context = from_row(account, &hash("6"), 7);
    let incoming_context = from_row(account, &hash("7"), 8);
    let first = deposit(account, 100_000);
    let known = vec![recorded(&first, &known_context)];
    let incoming = deposit(account, 100_000);
    let key = choose_key(&incoming, &incoming_context);

    let DedupDecision::PossibleDuplicate { level, .. } = assess(
        key.as_ref(),
        &fingerprint(&incoming),
        &incoming_context,
        &known,
    ) else {
        panic!("a fingerprint match across different documents must become a hint");
    };
    assert_eq!(
        level,
        DedupLevel::Probabilistic,
        "the owner must see the probabilistic level"
    );
    assert_eq!(
        level.number(),
        5,
        "the level number is part of the decision explanation"
    );
}

#[test]
fn the_fingerprint_ignores_the_keys_that_name_the_submission() {
    // The idempotency key identifies the submission, not the operation: one and the same
    // An operation sent with different keys must produce the same
    // fingerprint—otherwise level 3 will catch nothing.
    let account = AccountId::new_random();
    let mut named = deposit(account, 100_000);
    named.idempotency_key = Some("client-1".to_owned());
    named.source_operation_id = Some("OP-1".to_owned());

    assert_eq!(fingerprint(&named), fingerprint(&deposit(account, 100_000)));
}

#[test]
fn different_operations_have_different_fingerprints() {
    let account = AccountId::new_random();
    assert_ne!(
        fingerprint(&deposit(account, 100_000)),
        fingerprint(&deposit(account, 100_001))
    );
    assert_ne!(
        fingerprint(&deposit(account, 100_000)),
        fingerprint(&deposit(AccountId::new_random(), 100_000))
    );
    let mut other_kind = deposit(account, 100_000);
    other_kind.kind = OperationKind::Income {
        instrument: Some(InstrumentId::new_random()),
        gross_minor: 100_000,
        currency: CurrencyCode::Rub,
        kind: None,
    };
    assert_ne!(
        fingerprint(&other_kind),
        fingerprint(&deposit(account, 100_000))
    );
}

/// Canonical form used to compute the fingerprint.
///
/// Written here verbatim and **manually**: deduplication has already been performed against it,
/// and silently changing the form would devalue all previous fingerprints.
const FROZEN_CANONICAL: &str = concat!(
    r#"{"v":1,"account":"00000000-0000-0000-0000-000000000001","#,
    r#""kind":{"Deposit":{"amount_minor":100000,"currency":"Rub"}},"#,
    r#""dates":{"trade":null,"settled":null,"cash_posted":"2026-04-01","paid":null}}"#,
);

#[test]
fn the_canonical_form_is_the_frozen_one() {
    let operation = deposit(AccountId(Uuid::from_u128(1)), 100_000);
    assert_eq!(canonical_form(&operation), FROZEN_CANONICAL);
}

#[test]
fn the_canonical_fingerprint_is_frozen() {
    // The value was computed independently of the program (§15.5):
    //
    //   printf '%s' "$FROZEN_CANONICAL" | sha256sum
    //
    // If this test fails, the canonical form has changed, and
    // previous fingerprints no longer match the new ones. Fixing it
    // by substituting a new value is not allowed: the format is versioned by
    // `v`, and changing the form must bump the version.
    let operation = deposit(AccountId(Uuid::from_u128(1)), 100_000);
    assert_eq!(
        fingerprint(&operation).as_str(),
        "366eff5d4b6007730b75786c85d7d9fc73d317e48b1df5c71545dafa3eb3831c"
    );
}

/// A key of this form is the one a channel that states its order issued, and the
/// recognition is the shape, not the string: a stored key is read back as text.
#[test]
fn a_statement_row_key_is_recognised_only_in_its_own_form() {
    let account = AccountId::new_random();
    let content = fingerprint(&deposit(account, 100_000));
    let key = StatementRowKey::of(SourceId(Uuid::from_u128(7)), account, &content, 2);

    assert_eq!(StatementRowKey::parse(key.as_str()).as_ref(), Some(&key));
    assert_eq!(StatementRowKey::parse("client-1"), None);
    // A different occurrence is a different row.
    let other = StatementRowKey::of(SourceId(Uuid::from_u128(7)), account, &content, 3);
    assert_ne!(key, other);
}

/// Two rows identical in content are two rows: the second occurrence gets its own
/// key. The same list stamped twice gives the same keys, which is what makes a
/// repeat of the answer recognisable (ADR 0042 point 4).
#[test]
fn stamping_indexes_identical_rows_and_leaves_named_rows_alone() {
    let account = AccountId::new_random();
    let source = SourceId(Uuid::from_u128(9));
    let keyless = deposit(account, 100_000);
    let mut named = deposit(account, 100_000);
    named.source_operation_id = Some("source-1".to_owned());
    let mut rows = vec![keyless.clone(), keyless.clone(), named];

    assert_eq!(stamp_statement_row_keys(&mut rows, source), 2);

    let keys: Vec<Option<&str>> = rows
        .iter()
        .map(|operation| operation.idempotency_key.as_deref())
        .collect();
    assert_ne!(keys[0], keys[1], "two occurrences are two rows: {keys:?}");
    assert!(keys[0].is_some() && keys[1].is_some());
    assert_eq!(keys[2], None, "a source identifier outranks a derived key");

    let mut again = vec![keyless.clone(), keyless];
    assert_eq!(stamp_statement_row_keys(&mut again, source), 2);
    assert_eq!(
        again
            .iter()
            .map(|operation| operation.idempotency_key.clone())
            .collect::<Vec<_>>(),
        rows.iter()
            .take(2)
            .map(|operation| operation.idempotency_key.clone())
            .collect::<Vec<_>>(),
        "the same statement derives the same keys"
    );
}

/// Two keys a channel issued inside one channel and one account prove two rows,
/// exactly as two source identifiers do; a key a client chose proves nothing.
#[test]
fn two_statement_keys_in_one_channel_do_not_read_as_one_row() {
    let account = AccountId::new_random();
    let context = from_stream(account);
    let content = fingerprint(&deposit(account, 100_000));
    let source = context.broker_api_source.expect("channel");
    let first = StatementRowKey::of(source, account, &content, 0);
    let second = StatementRowKey::of(source, account, &content, 1);

    let known = vec![KnownRecord {
        fact: None,
        idempotency_key: Some(first.as_str().to_owned()),
        source_operation_id: None,
        ..recorded(&deposit(account, 100_000), &context)
    }];
    let mut incoming = deposit(account, 100_000);
    incoming.idempotency_key = Some(second.as_str().to_owned());
    let (decision, rule) = iaam_ingest::dedup::assess_with_rule(
        choose_key(&incoming, &context).as_ref(),
        &fingerprint(&incoming),
        &context,
        &known,
    );
    assert_eq!(decision, DedupDecision::Fresh);
    assert_eq!(
        rule,
        iaam_ingest::dedup::DedupRule::DistinctSourceKeysWithinChannel
    );

    // A client's own key is not that evidence: two of them leave the fingerprint
    // match a hint, as before.
    let mut client = known[0].clone();
    client.idempotency_key = Some("client-1".to_owned());
    let mut incoming = deposit(account, 100_000);
    incoming.idempotency_key = Some("client-2".to_owned());
    assert_eq!(
        assess(
            choose_key(&incoming, &context).as_ref(),
            &fingerprint(&incoming),
            &context,
            std::slice::from_ref(&client)
        ),
        DedupDecision::PossibleDuplicate {
            of: client.event,
            level: DedupLevel::Probabilistic,
        }
    );
}

#[test]
fn a_changed_amount_under_a_recorded_identifier_is_a_conflict_and_not_a_duplicate() {
    // A broker that corrects an amount keeps the identifier it already used. The
    // identifier says *which* fact this is; the journal's fingerprint says what
    // the fact was. Answering the corrected row with the first one's verdict
    // leaves the wrong number in the journal and tells the caller the repeat
    // landed (`iaam-mkbfh.9`, ALX-2713 finding 2).
    let account = AccountId::new_random();
    let context = from_stream(account);
    let mut first = deposit(account, 100_000);
    first.source_operation_id = Some("OP-corrected".to_owned());
    let known = vec![recorded(&first, &context)];

    let mut corrected = first.clone();
    corrected.kind = OperationKind::Deposit {
        amount_minor: 125_000,
        currency: CurrencyCode::Rub,
    };

    let (decision, rule) = iaam_ingest::dedup::assess_operation(&corrected, &context, &known, None);
    assert_eq!(
        decision,
        DedupDecision::Conflict {
            key: DedupKey::SourceOperationId("OP-corrected".to_owned()),
            existing: known[0].event,
        },
        "the same identifier with another amount is a different fact"
    );
    assert_eq!(
        rule,
        iaam_ingest::dedup::DedupRule::SameIdentityChangedContent
    );
    assert!(
        !decision.records_the_row(),
        "a conflict is not recorded and is not silently skipped either"
    );

    // The unchanged repeat is still the recorded fact: the content decides, and
    // an equal content under the same name stays a duplicate.
    let (same, rule) = iaam_ingest::dedup::assess_operation(&first, &context, &known, None);
    assert_eq!(
        same,
        DedupDecision::Duplicate {
            key: DedupKey::SourceOperationId("OP-corrected".to_owned()),
            existing: known[0].event,
        }
    );
    assert_eq!(rule, iaam_ingest::dedup::DedupRule::KeyMatch);
}

#[test]
fn a_historical_fingerprint_requires_proof_from_the_recorded_fact() {
    use iaam_core::event::kind::TaxOrigin;
    use iaam_core::event::provenance::ParserVersion;
    use iaam_core::ids::OwnerId;
    use iaam_core::numeric::decimal::Dec;
    use iaam_ingest::dedup::{DedupRule, RecordedFact, assess_operation};
    use iaam_ingest::operation::{NormalizationContext, normalize};

    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let other = InstrumentId::new_random();
    let context = from_stream(account);
    let normalization = NormalizationContext {
        owner: OwnerId::new_random(),
        source: context.broker_api_source.unwrap(),
        parser_version: ParserVersion("invented/1".to_owned()),
    };
    let mut operation = deposit(account, 1_300);
    operation.source_operation_id = Some("historical-key".to_owned());
    let tax = |instrument| OperationKind::Tax {
        amount_minor: 1_300,
        currency: CurrencyCode::Rub,
        origin: TaxOrigin::WithheldAtSource,
        instrument,
    };
    let buy = |fee_minor| OperationKind::Buy {
        instrument,
        custody: None,
        quantity: Dec::one(),
        gross_minor: 1_300,
        fee_minor,
        basis_fee: None,
        accrued_interest_minor: None,
        currency: CurrencyCode::Rub,
    };

    for (prior, fresh, changes_date, expected) in [
        (tax(None), tax(None), false, DedupRule::KeyMatchRecordedFact),
        (
            tax(None),
            tax(Some(instrument)),
            false,
            DedupRule::KeyMatchRecordedFact,
        ),
        (
            tax(Some(instrument)),
            tax(Some(other)),
            false,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            tax(Some(instrument)),
            tax(None),
            false,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            tax(None),
            tax(None),
            true,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            buy(None),
            buy(Some(100)),
            false,
            DedupRule::SameIdentityChangedContent,
        ),
    ] {
        operation.kind = prior;
        operation.dates.cash_posted = Some(date!(2026 - 04 - 01));
        let original = normalize(&operation, &normalization).unwrap().event;
        let mut known = recorded(&operation, &context);
        known.fingerprint = hash("a");

        operation.kind = fresh;
        if changes_date {
            operation.dates.cash_posted = Some(date!(2026 - 04 - 02));
        }
        let event = normalize(&operation, &normalization).unwrap().event;
        assert_eq!(
            assess_operation(
                &operation,
                &context,
                std::slice::from_ref(&known),
                Some(&event)
            )
            .1,
            DedupRule::SameIdentityChangedContent,
            "a key and an incomparable fingerprint are insufficient without the recorded fact"
        );

        known.fact = Some(RecordedFact::of(&original));
        let (decision, rule) = assess_operation(&operation, &context, &[known], Some(&event));
        assert_eq!(rule, expected, "{operation:?}");
        assert_eq!(
            matches!(decision, DedupDecision::Duplicate { .. }),
            expected == DedupRule::KeyMatchRecordedFact
        );
    }
}

#[test]
fn a_legacy_cash_movement_with_only_trade_date_matches_when_cash_posted_matches_trade() {
    use iaam_core::dates::TaxPeriod;
    use iaam_core::event::kind::TaxOrigin;
    use iaam_core::event::provenance::ParserVersion;
    use iaam_core::ids::OwnerId;
    use iaam_ingest::classification::Movement;
    use iaam_ingest::dedup::{DedupRule, RecordedFact, assess_operation};
    use iaam_ingest::operation::{NormalizationContext, normalize};

    let account = AccountId::new_random();
    let other_account = AccountId::new_random();
    let context = from_stream(account);
    let normalization = NormalizationContext {
        owner: OwnerId::new_random(),
        source: context.broker_api_source.unwrap(),
        parser_version: ParserVersion("invented/1".to_owned()),
    };
    let day = date!(2026 - 03 - 15);
    let next_day = date!(2026 - 03 - 16);
    let trade_only = OperationDates {
        trade: Some(day),
        ..OperationDates::default()
    };
    let trade_and_posted = |trade, posted| OperationDates {
        trade: Some(trade),
        cash_posted: Some(posted),
        ..OperationDates::default()
    };
    let deposit_op = |amount_minor, currency| OperationKind::Deposit {
        amount_minor,
        currency,
    };
    let withdrawal_op = |amount_minor, currency| OperationKind::Withdrawal {
        amount_minor,
        currency,
    };

    let cases = [
        (
            "deposit fills matching cash_posted",
            deposit_op(100_000, CurrencyCode::Rub),
            trade_only,
            deposit_op(100_000, CurrencyCode::Rub),
            trade_and_posted(day, day),
            None,
            account,
            DedupRule::KeyMatchRecordedFact,
        ),
        (
            "withdrawal fills matching cash_posted",
            withdrawal_op(40_000, CurrencyCode::Rub),
            trade_only,
            withdrawal_op(40_000, CurrencyCode::Rub),
            trade_and_posted(day, day),
            None,
            account,
            DedupRule::KeyMatchRecordedFact,
        ),
        (
            "changed trade and cash_posted date conflicts",
            deposit_op(100_000, CurrencyCode::Rub),
            trade_only,
            deposit_op(100_000, CurrencyCode::Rub),
            trade_and_posted(next_day, next_day),
            None,
            account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "cash_posted differing from trade conflicts",
            deposit_op(100_000, CurrencyCode::Rub),
            trade_only,
            deposit_op(100_000, CurrencyCode::Rub),
            trade_and_posted(day, next_day),
            None,
            account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "changed amount conflicts",
            deposit_op(100_000, CurrencyCode::Rub),
            trade_only,
            deposit_op(100_100, CurrencyCode::Rub),
            trade_and_posted(day, day),
            None,
            account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "changed currency conflicts",
            deposit_op(100_000, CurrencyCode::Rub),
            trade_only,
            deposit_op(100_000, CurrencyCode::Usd),
            trade_and_posted(day, day),
            None,
            account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "changed kind conflicts",
            deposit_op(100_000, CurrencyCode::Rub),
            trade_only,
            withdrawal_op(100_000, CurrencyCode::Rub),
            trade_and_posted(day, day),
            None,
            account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "dropping recorded cash_posted conflicts",
            deposit_op(100_000, CurrencyCode::Rub),
            trade_and_posted(day, day),
            deposit_op(100_000, CurrencyCode::Rub),
            trade_only,
            None,
            account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "legacy row with settled date conflicts",
            deposit_op(100_000, CurrencyCode::Rub),
            OperationDates {
                trade: Some(day),
                settled: Some(next_day),
                ..OperationDates::default()
            },
            deposit_op(100_000, CurrencyCode::Rub),
            OperationDates {
                trade: Some(day),
                settled: Some(next_day),
                cash_posted: Some(day),
                ..OperationDates::default()
            },
            None,
            account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "legacy row with tax_period_override conflicts",
            deposit_op(100_000, CurrencyCode::Rub),
            trade_only,
            deposit_op(100_000, CurrencyCode::Rub),
            trade_and_posted(day, day),
            Some(TaxPeriod(2026)),
            account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "different account conflicts",
            deposit_op(100_000, CurrencyCode::Rub),
            trade_only,
            deposit_op(100_000, CurrencyCode::Rub),
            trade_and_posted(day, day),
            None,
            other_account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "fee adding cash_posted conflicts",
            OperationKind::Fee {
                amount_minor: 1_500,
                currency: CurrencyCode::Rub,
                origin: iaam_core::event::kind::FeeOrigin::Brokerage,
            },
            trade_only,
            OperationKind::Fee {
                amount_minor: 1_500,
                currency: CurrencyCode::Rub,
                origin: iaam_core::event::kind::FeeOrigin::Brokerage,
            },
            trade_and_posted(day, day),
            None,
            account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "tax adding cash_posted conflicts",
            OperationKind::Tax {
                amount_minor: 1_300,
                currency: CurrencyCode::Rub,
                origin: TaxOrigin::WithheldAtSource,
                instrument: None,
            },
            trade_only,
            OperationKind::Tax {
                amount_minor: 1_300,
                currency: CurrencyCode::Rub,
                origin: TaxOrigin::WithheldAtSource,
                instrument: None,
            },
            trade_and_posted(day, day),
            None,
            account,
            DedupRule::SameIdentityChangedContent,
        ),
        (
            "own account movement adding cash_posted conflicts",
            OperationKind::OwnAccountMovement {
                movement: Some(Movement::In),
                amount_minor: 100_000,
                currency: CurrencyCode::Rub,
            },
            trade_only,
            OperationKind::OwnAccountMovement {
                movement: Some(Movement::In),
                amount_minor: 100_000,
                currency: CurrencyCode::Rub,
            },
            trade_and_posted(day, day),
            None,
            account,
            DedupRule::SameIdentityChangedContent,
        ),
    ];

    for (
        label,
        prior_kind,
        prior_dates,
        fresh_kind,
        fresh_dates,
        tax_override,
        fresh_account,
        expected,
    ) in cases
    {
        let mut operation = deposit(account, 100_000);
        operation.source_operation_id = Some(format!("legacy-cash-{label}"));
        operation.kind = prior_kind;
        operation.dates = prior_dates;
        let mut original = normalize(&operation, &normalization).unwrap().event;
        original.dates.tax_period_override = tax_override;
        let mut known = recorded(&operation, &context);
        known.fingerprint = hash("a");

        operation.account = fresh_account;
        operation.kind = fresh_kind;
        operation.dates = fresh_dates;
        let event = normalize(&operation, &normalization).unwrap().event;
        assert_eq!(
            assess_operation(
                &operation,
                &context,
                std::slice::from_ref(&known),
                Some(&event),
            )
            .1,
            DedupRule::SameIdentityChangedContent,
            "{label}: incomparable fingerprint must conflict without recorded fact"
        );

        known.fact = Some(RecordedFact::of(&original));
        let (decision, rule) = assess_operation(&operation, &context, &[known], Some(&event));
        assert_eq!(rule, expected, "{label}");
        assert_eq!(
            matches!(decision, DedupDecision::Duplicate { .. }),
            expected == DedupRule::KeyMatchRecordedFact,
            "{label}"
        );
    }
}

#[test]
fn a_recorded_fill_states_its_commission_apart_from_the_order_split() {
    use iaam_core::event::provenance::ParserVersion;
    use iaam_core::ids::OwnerId;
    use iaam_core::money::{CalcMoney, PostedMinor};
    use iaam_core::numeric::decimal::Dec;
    use iaam_ingest::dedup::matching_fill_commissions;
    use iaam_ingest::operation::{NormalizationContext, normalize};

    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let normalization = NormalizationContext {
        owner: OwnerId::new_random(),
        source: SourceId::new_random(),
        parser_version: ParserVersion("invented/1".to_owned()),
    };
    let fee = |minor: i64| {
        CalcMoney::new(
            Dec::new(rust_decimal::Decimal::new(minor, 2)),
            CurrencyCode::Rub,
        )
    };
    let fill = |basis_fee: Option<i64>, gross_minor: i64, quantity: u64, day: time::Date| {
        SubmittedOperation {
            account,
            kind: OperationKind::Sell {
                instrument,
                custody: None,
                quantity: Dec::new(rust_decimal::Decimal::from(quantity)),
                gross_minor,
                fee_minor: None,
                basis_fee: basis_fee.map(fee),
                accrued_interest_minor: None,
                currency: CurrencyCode::Rub,
            },
            dates: OperationDates {
                trade: Some(day),
                ..OperationDates::default()
            },
            source_time: None,
            idempotency_key: Some("invented-order#fill".to_owned()),
            source_operation_id: Some("invented-order#fill".to_owned()),
            source_position_id: None,
            source_category: None,
            owner_category: None,
            source_code: None,
            source_kind: None,
            description: None,
            counterparty: None,
        }
    };
    let day = date!(2026 - 03 - 15);
    let recorded = normalize(&fill(Some(285), 1_000, 1, day), &normalization)
        .unwrap()
        .event;
    let compare = |recorded: &iaam_core::event::Event, fresh: &SubmittedOperation| {
        let fresh = normalize(fresh, &normalization).unwrap().event;
        matching_fill_commissions(recorded, &fresh)
    };

    // Another rounding of the same order commission is still this fill.
    assert_eq!(
        compare(&recorded, &fill(Some(286), 1_000, 1, day)),
        Some((PostedMinor::new(285), PostedMinor::new(286)))
    );
    // A fill recorded without a commission states a zero one.
    assert_eq!(
        compare(&recorded, &fill(None, 1_000, 1, day)),
        Some((PostedMinor::new(285), PostedMinor::new(0)))
    );
    let mut free_recorded = recorded.clone();
    free_recorded.kind = normalize(&fill(None, 1_000, 1, day), &normalization)
        .unwrap()
        .event
        .kind;
    assert_eq!(
        compare(&free_recorded, &fill(Some(0), 1_000, 1, day)),
        Some((PostedMinor::new(0), PostedMinor::new(0)))
    );

    // Everything else about the fill must be equal, and only a fill answers.
    let elsewhere = date!(2026 - 03 - 16);
    for (fresh, why) in [
        (fill(Some(285), 1_100, 1, day), "changed gross"),
        (fill(Some(285), 1_000, 2, day), "changed quantity"),
        (fill(Some(285), 1_000, 1, elsewhere), "changed day"),
        (deposit(account, 1_000), "not a fill"),
    ] {
        assert_eq!(
            compare(&recorded, &fresh),
            None,
            "{why}: the record is not this fill beyond its order's split"
        );
    }
    let mut buy = fill(Some(285), 1_000, 1, day);
    buy.kind = OperationKind::Buy {
        instrument,
        custody: None,
        quantity: Dec::new(rust_decimal::Decimal::from(1)),
        gross_minor: 1_000,
        fee_minor: None,
        basis_fee: Some(fee(285)),
        accrued_interest_minor: None,
        currency: CurrencyCode::Rub,
    };
    assert_eq!(compare(&recorded, &buy), None);
}

#[test]
fn a_legacy_trade_without_accrued_interest_matches_when_repeat_states_explicit_zero() {
    use iaam_core::event::provenance::ParserVersion;
    use iaam_core::ids::{InstrumentId, OwnerId};
    use iaam_core::numeric::decimal::Dec;
    use iaam_ingest::dedup::{DedupRule, RecordedFact, assess_operation};
    use iaam_ingest::operation::{NormalizationContext, normalize};

    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let other_instrument = InstrumentId::new_random();
    let context = from_stream(account);
    let normalization = NormalizationContext {
        owner: OwnerId::new_random(),
        source: context.broker_api_source.unwrap(),
        parser_version: ParserVersion("finam-api/1".to_owned()),
    };
    let day = date!(2026 - 03 - 15);
    let trade = |instrument, gross_minor, accrued_interest_minor, currency| SubmittedOperation {
        account,
        kind: OperationKind::Buy {
            instrument,
            custody: None,
            quantity: Dec::new(rust_decimal::Decimal::from(1)),
            gross_minor,
            fee_minor: None,
            basis_fee: None,
            accrued_interest_minor,
            currency,
        },
        dates: OperationDates {
            trade: Some(day),
            ..OperationDates::default()
        },
        source_time: None,
        idempotency_key: Some("trade:finam-1".to_owned()),
        source_operation_id: Some("trade:finam-1".to_owned()),
        source_position_id: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        source_kind: Some("BUY".to_owned()),
        description: None,
        counterparty: None,
    };

    let recorded_none = normalize(
        &trade(instrument, 10_000, None, CurrencyCode::Rub),
        &normalization,
    )
    .unwrap()
    .event;
    let recorded_zero = normalize(
        &trade(instrument, 10_000, Some(0), CurrencyCode::Rub),
        &normalization,
    )
    .unwrap()
    .event;
    let known_from = |event: &iaam_core::event::Event,
                      kind: Option<iaam_core::instrument::InstrumentKind>| {
        KnownRecord {
            event: event.id,
            source: event.provenance.source(),
            account: event.account,
            source_operation_id: event.provenance.source_operation_id().map(str::to_owned),
            idempotency_key: event.idempotency_key.clone(),
            fingerprint: event.provenance.raw_hash().clone(),
            fact: Some(RecordedFact::of_with_instrument_kind(event, kind)),
            document: None,
            sheet: None,
            row: None,
        }
    };

    let cases = [
        (
            "none recorded for untyped instrument, explicit zero repeat matches recorded fact",
            &recorded_none,
            None,
            trade(instrument, 10_000, Some(0), CurrencyCode::Rub),
            DedupRule::KeyMatchRecordedFact,
            false,
        ),
        (
            "none recorded for share, explicit zero repeat matches recorded fact",
            &recorded_none,
            Some(iaam_core::instrument::InstrumentKind::Share),
            trade(instrument, 10_000, Some(0), CurrencyCode::Rub),
            DedupRule::KeyMatchRecordedFact,
            false,
        ),
        (
            "none recorded for bond, explicit zero repeat conflicts so unknown NKD can be refined",
            &recorded_none,
            Some(iaam_core::instrument::InstrumentKind::Bond),
            trade(instrument, 10_000, Some(0), CurrencyCode::Rub),
            DedupRule::SameIdentityChangedContent,
            true,
        ),
        (
            "none recorded, non-zero accrued repeat conflicts",
            &recorded_none,
            Some(iaam_core::instrument::InstrumentKind::Share),
            trade(instrument, 10_000, Some(500), CurrencyCode::Rub),
            DedupRule::SameIdentityChangedContent,
            true,
        ),
        (
            "none recorded, changed instrument with zero accrued conflicts",
            &recorded_none,
            Some(iaam_core::instrument::InstrumentKind::Share),
            trade(other_instrument, 10_000, Some(0), CurrencyCode::Rub),
            DedupRule::SameIdentityChangedContent,
            true,
        ),
        (
            "none recorded, changed currency with zero accrued conflicts",
            &recorded_none,
            Some(iaam_core::instrument::InstrumentKind::Share),
            trade(instrument, 10_000, Some(0), CurrencyCode::Usd),
            DedupRule::SameIdentityChangedContent,
            true,
        ),
        (
            "explicit zero recorded, absent repeat conflicts",
            &recorded_zero,
            Some(iaam_core::instrument::InstrumentKind::Share),
            trade(instrument, 10_000, None, CurrencyCode::Rub),
            DedupRule::SameIdentityChangedContent,
            true,
        ),
    ];

    for (label, recorded, kind, fresh_op, expected_rule, expect_conflict) in cases {
        let fresh_event = normalize(&fresh_op, &normalization).unwrap().event;
        let (decision, rule) = assess_operation(
            &fresh_op,
            &context,
            &[known_from(recorded, kind)],
            Some(&fresh_event),
        );
        assert_eq!(rule, expected_rule, "{label}");
        assert_eq!(
            matches!(decision, DedupDecision::Conflict { .. }),
            expect_conflict,
            "{label}: {decision:?}"
        );
    }
}
