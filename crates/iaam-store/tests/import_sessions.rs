//! Import sessions: the store half of pre-journal state (iaam-3kru, iaam-6qsa).
//!
//! Nothing here is a fact, and the properties worth testing are the ones that
//! keep it that way: one session per declared import, a session that stops
//! accepting rows once it is closed, and an answer that reaches both the
//! question and the row it is about.
//!
//! Every account, label and identifier below is invented for this file.

use iaam_core::ids::{
    AccountId, ClassificationRuleId, ImportId, ImportQuestionId, ImportSessionId, OwnerId, SourceId,
};
use iaam_store::SqliteStore;
use iaam_store::import_session::{NewQuestion, SessionState, StoredAnswerRule};

fn store() -> SqliteStore {
    SqliteStore::open_in_memory().expect("in-memory database")
}

fn asking() -> NewQuestion {
    NewQuestion {
        question: r#"{"question":"unresolved_direction"}"#.to_owned(),
        alternatives: r#"["paid","received"]"#.to_owned(),
        prompt: "Which way did the money go?".to_owned(),
    }
}

#[test]
fn a_declaration_reaches_one_session_and_an_undeclared_batch_its_own() {
    // Two sessions over one statement would split its questions across two
    // places, and the owner would answer one of them.
    let mut store = store();
    let owner = OwnerId::new_random();
    let source = SourceId::new_random();
    let import = ImportId::new_random();
    let account = AccountId::new_random();

    let first = store
        .open_import_session(owner, Some(account), Some(source), Some(import))
        .expect("session opens");
    let again = store
        .open_import_session(owner, Some(account), Some(source), Some(import))
        .expect("the same import reaches the same session");

    assert_eq!(first.id, again.id);
    assert_eq!(first.state, SessionState::Open);

    // A declaration naming a source and no label names no import, and it is
    // recognised anyway — by the source (iaam-zv54). Keying reuse on the label
    // alone recognised such a declaration by nothing and opened a fresh session
    // on every call, splitting one declaration's questions across as many
    // sessions as the caller made calls, which is the failure the reuse exists
    // to prevent. It is still a session of its own and not the one above: that
    // one names an import, and this declaration does not name it.
    let unlabelled = store
        .open_import_session(owner, Some(account), Some(source), None)
        .expect("session opens");
    assert_ne!(unlabelled.id, first.id);
    let unlabelled_again = store
        .open_import_session(owner, Some(account), Some(source), None)
        .expect("the same declaration reaches the same session");
    assert_eq!(unlabelled.id, unlabelled_again.id);

    // A batch that declared nothing at all is recognisable by nothing, so it
    // gets its own every time. That is the honest answer rather than an
    // oversight: joining two undeclared batches would join two unrelated
    // exports.
    let undeclared = store
        .open_import_session(owner, None, None, None)
        .expect("session opens");
    let undeclared_again = store
        .open_import_session(owner, None, None, None)
        .expect("session opens");
    assert_ne!(undeclared.id, undeclared_again.id);
}

/// The account a declaration named is stored, and comes back on every read
/// (iaam-tmvz).
///
/// Without it a declared session could not check the rows fed to it: `source`
/// and `import` are one-way hashes of the account, so nothing read back
/// afterwards recovers which account the caller declared, and a row for another
/// account was held and committed under this import's identity.
///
/// The three reads are asserted together because they are three different
/// queries over the same table, and a column added to one of them is exactly
/// the kind of omission that leaves the check silently off on the path that
/// forgot it.
#[test]
fn a_declared_session_remembers_the_account_it_was_declared_for() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let import = ImportId::new_random();

    let opened = store
        .open_import_session(owner, Some(account), Some(source), Some(import))
        .expect("session opens");
    assert_eq!(opened.account, Some(account));

    let loaded = store
        .load_import_session(owner, opened.id)
        .expect("session read")
        .expect("session found");
    assert_eq!(loaded.account, Some(account));

    let listed = store.list_import_sessions(owner).expect("sessions listed");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session.account, Some(account));

    // Reuse returns the session that already exists, and it carries the account
    // it was opened with rather than a fresh reading of anything.
    let again = store
        .open_import_session(owner, Some(account), Some(source), Some(import))
        .expect("the same import reaches the same session");
    assert_eq!(again.id, opened.id);
    assert_eq!(again.account, Some(account));

    // A session opened without a declaration has no account, and that absence
    // is the state in which a session legitimately holds rows for several of
    // them.
    let free = store
        .open_import_session(owner, None, None, None)
        .expect("session opens");
    assert_eq!(free.account, None);
}

/// A key names one account, so the account `open_import_session` drops on reuse
/// cannot be a different one (iaam-tahg).
///
/// This is the invariant stated on the reuse dispatch, asserted where the
/// dispatch consumes it rather than only where the identifier is computed. It
/// lives in the derivation and not in this table, which is exactly why the store
/// can drop the argument — and exactly why nothing here would notice if the
/// derivation stopped carrying the account.
///
/// Both keys are exercised, because the reuse dispatch has two arms and they
/// rely on the property for the same reason: the source-only arm (iaam-zv54) is
/// the newer one and the doc comment defending the drop was written before it.
#[test]
fn one_declared_key_names_one_account() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let main = AccountId::new_random();
    let savings = AccountId::new_random();

    let on_main = SourceId::declared(owner, main, "file");
    let on_savings = SourceId::declared(owner, savings, "file");
    assert_ne!(
        on_main, on_savings,
        "one owner and one channel, two accounts: two sources"
    );

    let first = store
        .open_import_session(owner, Some(main), Some(on_main), None)
        .expect("session opens");
    let second = store
        .open_import_session(owner, Some(savings), Some(on_savings), None)
        .expect("session opens");
    assert_ne!(
        first.id, second.id,
        "a session opened for one account is not handed to a declaration for another"
    );
    assert_eq!(first.account, Some(main));
    assert_eq!(second.account, Some(savings));

    // Re-deriving the key from the same account reaches the session that
    // already exists, and it still carries the account the dropped argument
    // named.
    let again = store
        .open_import_session(
            owner,
            Some(main),
            Some(SourceId::declared(owner, main, "file")),
            None,
        )
        .expect("the same declaration reaches the same session");
    assert_eq!(again.id, first.id);
    assert_eq!(again.account, Some(main));

    // The import arm carries the account the same way, under one label.
    let march_on_main = ImportId::declared(owner, main, "file", "march");
    assert_ne!(
        march_on_main,
        ImportId::declared(owner, savings, "file", "march"),
        "one channel and one label, two accounts: two imports"
    );
    let labelled = store
        .open_import_session(owner, Some(main), Some(on_main), Some(march_on_main))
        .expect("session opens");
    let labelled_again = store
        .open_import_session(owner, Some(main), Some(on_main), Some(march_on_main))
        .expect("the same import reaches the same session");
    assert_eq!(labelled_again.id, labelled.id);
    assert_eq!(labelled_again.account, Some(main));
}

#[test]
fn a_row_resubmitted_under_its_own_key_occupies_the_row_it_already_had() {
    // Without this the same row opens a second question about the same money,
    // and the owner answers one of the two.
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    let first = store
        .add_import_observation(owner, session, Some("idempotency/inner"), false, "{}")
        .expect("row added");
    let again = store
        .add_import_observation(owner, session, Some("idempotency/inner"), false, "{}")
        .expect("row added");

    assert_eq!(first.row, again.row);
    assert_eq!(
        store.list_import_observations(session).expect("rows").len(),
        1
    );

    // A row the caller gave nothing stable for is numbered afresh: `None` is
    // honest about what the caller supplied rather than convenient.
    store
        .add_import_observation(owner, session, None, true, "{}")
        .expect("row added");
    store
        .add_import_observation(owner, session, None, true, "{}")
        .expect("row added");
    assert_eq!(
        store.list_import_observations(session).expect("rows").len(),
        3
    );
}

#[test]
fn an_answer_reaches_both_the_question_and_the_row_it_is_about() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let row = store
        .add_import_observation(owner, session, Some("row/1"), false, "{}")
        .expect("row added")
        .row;
    let question = store
        .record_import_question(owner, session, row, &asking())
        .expect("question recorded");
    assert!(question.is_open());

    // One question per row: a row asked about twice would be answered twice,
    // and the two answers could differ.
    let again = store
        .record_import_question(owner, session, row, &asking())
        .expect("question recorded");
    assert_eq!(question.id, again.id);

    let answered = store
        .answer_import_question(owner, session, question.id, r#"{"answer":"paid"}"#)
        .expect("answer recorded");
    assert!(!answered.is_open());
    assert_eq!(
        answered.rule, None,
        "the answer is written first and names no rule: the rule is a different \
         port's fact and does not exist yet (iaam-77hk)"
    );

    // Naming the rule is a second write, and it is the one that may fail without
    // taking the answer with it.
    let generalised = store
        .attach_import_question_rule(owner, session, question.id, "rule-1")
        .expect("rule attached");
    assert_eq!(generalised.rule.as_deref(), Some("rule-1"));
    assert!(
        store
            .attach_import_question_rule(owner, session, question.id, "rule-2")
            .is_err(),
        "a question already naming a rule is not renamed: the second write would \
         orphan the first rule silently"
    );

    let rows = store.list_import_observations(session).expect("rows");
    assert_eq!(
        rows[0].answer.as_deref(),
        Some(r#"{"answer":"paid"}"#),
        "commit reads the row, so the answer has to be on it"
    );

    // Answering twice is refused rather than overwriting: the owner changing
    // their mind is a different act, carried by the rule the first answer made.
    assert!(
        store
            .answer_import_question(owner, session, question.id, r#"{"answer":"received"}"#)
            .is_err()
    );
}

#[test]
fn withdrawing_a_retired_answer_reopens_question_and_clears_its_row() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let row = store
        .add_import_observation(owner, session, Some("row/withdraw"), false, "{}")
        .expect("row added")
        .row;
    let question = store
        .record_import_question(owner, session, row, &asking())
        .expect("question recorded");
    store
        .answer_import_question(owner, session, question.id, r#"{"answer":"paid"}"#)
        .expect("answer recorded");
    store
        .attach_import_question_rule(owner, session, question.id, "retired-rule")
        .expect("rule attached");

    let withdrawn = store
        .withdraw_import_answer(owner, session, question.id)
        .expect("withdrawal clears provisional state");
    assert!(withdrawn.is_open());
    assert_eq!(withdrawn.answer, None);
    assert_eq!(withdrawn.rule, None);
    let rows = store.list_import_observations(session).expect("rows");
    assert_eq!(rows[0].answer, None);
    assert_eq!(rows[0].answer_rule, None);

    // A second withdrawal cannot erase a different state or pretend the first
    // one was not already consumed.
    assert!(
        store
            .withdraw_import_answer(owner, session, question.id)
            .is_err()
    );
}

#[test]
fn withdrawal_refuses_when_a_rule_is_named_by_another_question() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let first_row = store
        .add_import_observation(owner, session, Some("row/shared-one"), false, "{}")
        .expect("row added")
        .row;
    let second_row = store
        .add_import_observation(owner, session, Some("row/shared-two"), false, "{}")
        .expect("row added")
        .row;
    let first = store
        .record_import_question(owner, session, first_row, &asking())
        .expect("question recorded");
    let second = store
        .record_import_question(owner, session, second_row, &asking())
        .expect("question recorded");
    for question in [first.id, second.id] {
        store
            .answer_import_question(owner, session, question, r#"{"answer":"paid"}"#)
            .expect("answer recorded");
        store
            .attach_import_question_rule(owner, session, question, "shared-rule")
            .expect("rule attached");
    }

    assert!(
        store
            .withdraw_import_answer(owner, session, first.id)
            .is_err(),
        "one minted rule must not make withdrawal clear another question's answer"
    );
}
#[test]
fn a_closed_session_takes_nothing_more_and_closes_once() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    let abandoned = store
        .close_import_session(owner, session, SessionState::Abandoned)
        .expect("session closes");
    assert_eq!(abandoned.state, SessionState::Abandoned);
    assert!(abandoned.closed_at.is_some());

    // A row added after the session closed would sit somewhere that will never
    // be written.
    assert!(
        store
            .add_import_observation(owner, session, None, true, "{}")
            .is_err()
    );
    // And a session leaves `open` once: committing what was abandoned would
    // write facts the owner rejected.
    assert!(
        store
            .close_import_session(owner, session, SessionState::Committed)
            .is_err()
    );
}

#[test]
fn another_owners_session_is_neither_read_nor_written() {
    // A session identifier is not an access right (§14).
    let mut store = store();
    let owner = OwnerId::new_random();
    let stranger = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    assert!(
        store
            .load_import_session(stranger, session)
            .expect("query runs")
            .is_none()
    );
    assert!(
        store
            .list_import_sessions(stranger)
            .expect("query runs")
            .is_empty()
    );
    assert!(
        store
            .add_import_observation(stranger, session, None, true, "{}")
            .is_err()
    );
    assert!(
        store
            .close_import_session(stranger, session, SessionState::Committed)
            .is_err()
    );
}

#[test]
fn a_payload_that_is_not_json_is_refused() {
    // A row the application cannot read must not be written silently: it would
    // become an unreadable line in an import that otherwise looks complete.
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    assert!(
        store
            .add_import_observation(owner, session, None, false, "not json")
            .is_err()
    );
    assert!(
        store
            .record_import_question(
                owner,
                session,
                1,
                &NewQuestion {
                    question: "not json".to_owned(),
                    ..asking()
                }
            )
            .is_err()
    );
}

/// A rule for an answer nobody gave would be a generalisation of nothing.
///
/// The ordering `iaam-77hk` introduced writes the answer first, so an open
/// question is one no rule has been derived from yet, and this refusal is what
/// keeps the two writes in that order rather than merely inviting it.
#[test]
fn an_open_question_cannot_be_told_which_rule_it_made() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let row = store
        .add_import_observation(owner, session, Some("row/1"), false, "{}")
        .expect("row added")
        .row;
    let question = store
        .record_import_question(owner, session, row, &asking())
        .expect("question recorded");

    assert!(
        store
            .attach_import_question_rule(owner, session, question.id, "rule-1")
            .is_err()
    );
}

#[test]
fn a_question_that_does_not_exist_cannot_be_answered() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    assert!(
        store
            .answer_import_question(
                owner,
                session,
                ImportQuestionId::new_random(),
                r#"{"answer":"paid"}"#
            )
            .is_err()
    );
}

#[test]
fn a_session_that_does_not_exist_is_not_found() {
    let store = store();
    let owner = OwnerId::new_random();
    assert!(
        store
            .load_import_session(owner, ImportSessionId::new_random())
            .expect("query runs")
            .is_none()
    );
}

/// The listing says how much each session holds without being asked again.
///
/// The counts are the whole point of the summary: a reader of the listing that
/// had to fetch the rows and the questions of every session to find out which
/// import is still under way is a reader that finds out about none of them.
///
/// Counted per session, and the second session is here to prove it: two
/// sessions in one listing must not both report the totals of the table.
#[test]
fn the_listing_counts_the_rows_and_the_open_questions_of_each_session() {
    let mut store = store();
    let owner = OwnerId::new_random();

    let held = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    for row in 0..3 {
        store
            .add_import_observation(owner, held, Some(&format!("row-{row}")), false, "{}")
            .expect("row held");
    }
    let asked = store
        .record_import_question(owner, held, 1, &asking())
        .expect("question recorded");
    store
        .record_import_question(owner, held, 2, &asking())
        .expect("question recorded");

    let empty = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    let listed = store.list_import_sessions(owner).expect("sessions listed");
    let of = |id| {
        listed
            .iter()
            .find(|summary| summary.session.id == id)
            .expect("the session is listed")
    };
    assert_eq!(of(held).row_count, 3);
    assert_eq!(of(held).unanswered, 2);
    // A session that holds nothing says so, and that is what tells a caller
    // retrying an open call from one that left a statement half imported.
    assert_eq!(of(empty).row_count, 0);
    assert_eq!(of(empty).unanswered, 0);

    // Answering lowers the unanswered count and leaves the rows where they are:
    // the two counts answer different questions.
    store
        .answer_import_question(owner, held, asked.id, r#"{"answer":"paid"}"#)
        .expect("question answered");
    let listed = store.list_import_sessions(owner).expect("sessions listed");
    let held = listed
        .iter()
        .find(|summary| summary.session.id == held)
        .expect("the session is listed");
    assert_eq!(held.unanswered, 1);
    assert_eq!(held.row_count, 3);
}

/// The rule one answer minted reaches every row that answer settled.
///
/// The rows are stamped together, in one call, because they are one decision.
/// Stamped one at a time by the caller, a failure half-way would leave the
/// group split between the rows that name the rule and the rows that do not,
/// and «show me everything this decision did» would answer with part of it.
#[test]
fn the_rule_an_answer_minted_is_stamped_on_every_row_that_answer_settled() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let mut answered = Vec::new();
    for key in ["row/1", "row/2"] {
        let row = store
            .add_import_observation(owner, session, Some(key), false, "{}")
            .expect("row added")
            .row;
        let question = store
            .record_import_question(owner, session, row, &asking())
            .expect("question recorded");
        store
            .answer_import_question(owner, session, question.id, r#"{"answer":"paid"}"#)
            .expect("answer recorded");
        answered.push(row);
    }
    // A third row nobody answered. It must come out of this untouched: an
    // answer speaks for the rows it settled and for no others.
    let untouched = store
        .add_import_observation(owner, session, Some("row/3"), false, "{}")
        .expect("row added")
        .row;

    let rule = ClassificationRuleId::new_random();
    store
        .attach_import_answer_rule(owner, session, &answered, rule, 1)
        .expect("the minted rule is stamped on the rows the answer settled");

    let rows = store.list_import_observations(session).expect("rows");
    for row in &rows {
        let stamped = row.answer_rule;
        if answered.contains(&row.row) {
            assert_eq!(
                stamped,
                Some(StoredAnswerRule { rule, version: 1 }),
                "the row the answer settled names the rule it minted"
            );
        } else {
            assert_eq!(row.row, untouched);
            assert_eq!(stamped, None, "no row carries a rule it did not get");
        }
    }
}

/// An unanswered row, and a row already naming a rule, are both refused — and
/// the refusal takes the whole call with it.
///
/// The same condition `attach_import_question_rule` writes under, for the same
/// reason: this may not invent a generalisation for a row nobody answered, and
/// it may not overwrite one already recorded. Refusing the whole call rather
/// than the offending row keeps the group whole either way.
#[test]
fn stamping_a_minted_rule_refuses_an_unanswered_row_and_writes_nothing() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let answered = store
        .add_import_observation(owner, session, Some("row/1"), false, "{}")
        .expect("row added")
        .row;
    let question = store
        .record_import_question(owner, session, answered, &asking())
        .expect("question recorded");
    store
        .answer_import_question(owner, session, question.id, r#"{"answer":"paid"}"#)
        .expect("answer recorded");
    let open = store
        .add_import_observation(owner, session, Some("row/2"), false, "{}")
        .expect("row added")
        .row;

    let rule = ClassificationRuleId::new_random();
    assert!(
        store
            .attach_import_answer_rule(owner, session, &[answered, open], rule, 1)
            .is_err(),
        "a row nobody answered is not a row an answer's rule may be stamped on"
    );
    let rows = store.list_import_observations(session).expect("rows");
    assert!(
        rows.iter().all(|row| row.answer_rule.is_none()),
        "the refusal left half the group stamped: {rows:?}"
    );

    store
        .attach_import_answer_rule(owner, session, &[answered], rule, 1)
        .expect("the answered row alone is stamped");
    assert!(
        store
            .attach_import_answer_rule(owner, session, &[answered], rule, 2)
            .is_err(),
        "a row already naming a minted rule is not renamed: the fact must record \
         the version it was filed under"
    );
}

/// A closed session takes no stamp, exactly as it takes no answer.
#[test]
fn a_closed_session_takes_no_minted_rule() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let row = store
        .add_import_observation(owner, session, Some("row/1"), false, "{}")
        .expect("row added")
        .row;
    let question = store
        .record_import_question(owner, session, row, &asking())
        .expect("question recorded");
    store
        .answer_import_question(owner, session, question.id, r#"{"answer":"paid"}"#)
        .expect("answer recorded");
    store
        .close_import_session(owner, session, SessionState::Committed)
        .expect("session closes");

    assert!(
        store
            .attach_import_answer_rule(
                owner,
                session,
                &[row],
                ClassificationRuleId::new_random(),
                1
            )
            .is_err()
    );
}

/// The answer a commit gave is kept with the session it closed, and nowhere
/// else (`iaam-mkbfh.4`, ADR 0042 point 4).
///
/// This is what lets a repeat of a commit whose response was lost be answered
/// rather than refused as «session not open»: the pair is read back under the
/// owner and the session, and an open session has none.
#[test]
fn a_committed_session_keeps_the_answer_its_commit_gave() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    assert_eq!(
        store
            .import_commit_receipt(owner, session)
            .expect("the query runs"),
        None,
        "an open session has no answer to give"
    );

    let closed = store
        .with_immediate_transaction(
            |error| error,
            |store| {
                store.commit_import_session_within(owner, session, "revision-1", r#"{"rows":[]}"#)
            },
        )
        .expect("the commit closes the session");
    assert_eq!(closed.state, SessionState::Committed);
    assert!(closed.closed_at.is_some());

    let receipt = store
        .import_commit_receipt(owner, session)
        .expect("the query runs")
        .expect("the answer is kept beside the session");
    assert_eq!(receipt.revision, "revision-1");
    assert_eq!(receipt.receipt, r#"{"rows":[]}"#);

    // A second commit of the same session is not what the retry is answered
    // from: the caller reads the answer this session already has.
    assert!(
        store
            .with_immediate_transaction(
                |error| error,
                |store| { store.commit_import_session_within(owner, session, "revision-2", "{}") }
            )
            .is_err(),
        "only an open session commits"
    );
    assert_eq!(
        store
            .import_commit_receipt(owner, session)
            .expect("the query runs")
            .expect("the first answer stands"),
        receipt,
        "the refusal changed nothing"
    );
}

/// The commit's close and answer write only inside a caller's transaction
/// (ADR 0042 points 1 and 4): outside one they would commit on their own, and
/// the answer would then be durable before the rows it names.
#[test]
fn a_commit_outside_a_transaction_refuses_to_run() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    assert!(
        matches!(
            store.commit_import_session_within(owner, session, "revision-1", "{}"),
            Err(iaam_store::StoreError::NoTransaction { .. })
        ),
        "the commit's close must not commit a transaction of its own"
    );
    assert_eq!(
        store
            .load_import_session(owner, session)
            .expect("the query runs")
            .expect("the session is still there")
            .state,
        SessionState::Open,
        "and the refusal left the session open"
    );
}

/// An answer the application could not read back must not be written: it would
/// be a closed session whose retry is answered with an unreadable receipt.
#[test]
fn a_receipt_that_is_not_json_is_refused() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    assert!(
        store
            .with_immediate_transaction(
                |error| error,
                |store| {
                    store.commit_import_session_within(owner, session, "revision-1", "not json")
                }
            )
            .is_err(),
        "a receipt that does not parse is refused"
    );
    assert_eq!(
        store
            .load_import_session(owner, session)
            .expect("the query runs")
            .expect("the session is still there")
            .state,
        SessionState::Open,
        "and nothing was closed by the refusal"
    );
}

/// Another owner's session keeps no answer this owner can read (§14).
#[test]
fn another_owners_receipt_is_not_read() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let stranger = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    store
        .with_immediate_transaction(
            |error| error,
            |store| store.commit_import_session_within(owner, session, "revision-1", "{}"),
        )
        .expect("the commit closes the session");

    assert_eq!(
        store
            .import_commit_receipt(stranger, session)
            .expect("the query runs"),
        None
    );
}

/// The answer one intake request gave for a row is kept with the row, and a
/// row no request answered yet has none (`iaam-mkbfh.9.1`, ADR 0042 point 4).
///
/// The row and its answer are written inside one caller's transaction, so a
/// repeat of the request finds both or neither. The key is what the row is in
/// the session — its own key — and the answer is opaque JSON here, exactly as
/// an observation's payload is.
#[test]
fn a_held_row_keeps_the_answer_its_intake_request_gave() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    let held = store
        .with_immediate_transaction(
            |error| error,
            |store| store.hold_import_row_within(owner, session, Some("row/1"), false, "{}"),
        )
        .expect("the row is held");
    assert_eq!(held.observation.row, 1);
    assert_eq!(
        held.receipt, None,
        "a row whose request has not answered it yet has no answer to give"
    );

    store
        .with_immediate_transaction(
            |error| error,
            |store| store.record_intake_receipt_within(owner, session, 1, r#"{"held":{"row":1}}"#),
        )
        .expect("the answer is kept beside the row");
    let again = store
        .with_immediate_transaction(
            |error| error,
            |store| store.hold_import_row_within(owner, session, Some("row/1"), false, "{}"),
        )
        .expect("the same key returns the row it already occupies");
    assert_eq!(again.observation.row, 1, "nothing was held a second time");
    assert_eq!(
        again.receipt.as_deref(),
        Some(r#"{"held":{"row":1}}"#),
        "the answer the first request gave comes back with the row"
    );
}

/// A held row and its answer are one write: outside a caller's transaction
/// they would commit on their own, and the answer could be durable before the
/// row it names (ADR 0042 point 1).
#[test]
fn holding_a_row_outside_a_transaction_refuses_to_run() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;

    assert!(
        matches!(
            store.hold_import_row_within(owner, session, Some("row/1"), false, "{}"),
            Err(iaam_store::StoreError::NoTransaction { .. })
        ),
        "the intake's write must not commit a transaction of its own"
    );
    assert!(
        store
            .list_import_observations(session)
            .expect("the query runs")
            .is_empty(),
        "and the refusal held nothing"
    );
}

/// An answer kept for one row does not parse as JSON is refused, exactly as a
/// payload is: a receipt nothing above can read must not be written silently.
#[test]
fn an_intake_answer_that_is_not_json_is_refused() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let row = store
        .with_immediate_transaction(
            |error| error,
            |store| store.hold_import_row_within(owner, session, Some("row/1"), false, "{}"),
        )
        .expect("the row is held")
        .observation
        .row;

    assert!(
        store
            .with_immediate_transaction(
                |error| error,
                |store| { store.record_intake_receipt_within(owner, session, row, "not json") }
            )
            .is_err(),
        "an answer that does not parse is refused"
    );
}

/// The answer one answer request gave is kept with the question it addressed,
/// and a question nobody has answered has none (`iaam-mkbfh.9.1`, ADR 0042
/// point 4).
///
/// This is what lets a repeat of an answer whose response was lost be answered
/// rather than refused as «already answered»: the pair is read back under the
/// owner, the session and the question.
#[test]
fn an_answered_question_keeps_the_answer_its_request_gave() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let row = store
        .add_import_observation(owner, session, Some("row/1"), false, "{}")
        .expect("row added")
        .row;
    let question = store
        .record_import_question(owner, session, row, &asking())
        .expect("question recorded")
        .id;

    assert_eq!(
        store
            .import_answer_receipt(owner, session, question)
            .expect("the query runs"),
        None,
        "an unanswered question has no answer to give"
    );

    store
        .with_immediate_transaction(
            |error| error,
            |store| {
                store.answer_import_question_within(
                    owner,
                    session,
                    question,
                    r#"{"answer":"paid"}"#,
                )
            },
        )
        .expect("the answer is recorded");
    store
        .with_immediate_transaction(
            |error| error,
            |store| {
                store.record_answer_receipt_within(owner, session, question, r#"{"settled":[]}"#)
            },
        )
        .expect("the answer it gave is kept beside it");

    assert_eq!(
        store
            .import_answer_receipt(owner, session, question)
            .expect("the query runs")
            .as_deref(),
        Some(r#"{"settled":[]}"#)
    );
    assert_eq!(
        store
            .import_answer_receipt(OwnerId::new_random(), session, question)
            .expect("the query runs"),
        None,
        "another owner reads none of it (§14)"
    );
}

/// Withdrawing an answer reopens the question, and the answer its request gave
/// goes with it: a question reopened is one a caller may answer again, and a
/// receipt left standing would answer a new request with the old answer.
#[test]
fn withdrawing_an_answer_clears_the_answer_its_request_gave() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let row = store
        .add_import_observation(owner, session, Some("row/withdraw"), false, "{}")
        .expect("row added")
        .row;
    let question = store
        .record_import_question(owner, session, row, &asking())
        .expect("question recorded")
        .id;
    store
        .answer_import_question(owner, session, question, r#"{"answer":"paid"}"#)
        .expect("answer recorded");
    store
        .attach_import_question_rule(owner, session, question, "retired-rule")
        .expect("rule attached");
    store
        .with_immediate_transaction(
            |error| error,
            |store| {
                store.record_answer_receipt_within(owner, session, question, r#"{"settled":[]}"#)
            },
        )
        .expect("the answer its request gave is kept");

    store
        .withdraw_import_answer(owner, session, question)
        .expect("withdrawal clears provisional state");
    assert_eq!(
        store
            .import_answer_receipt(owner, session, question)
            .expect("the query runs"),
        None,
        "the reopened question keeps no answer its last request gave"
    );
}

/// A request repeated after its session was committed is answered from what the
/// request wrote, not refused as «session not open» (`iaam-mkbfh.9.1`, ADR 0042
/// point 4).
///
/// The row's key is looked for before the session's state is consulted, and that
/// is what makes the recognition a recognition rather than another state check. A
/// row the session does not hold still needs an open session: a new line added
/// after commit would sit in a session whose facts are already written and would
/// never be written itself.
#[test]
fn a_held_row_is_recognised_after_its_session_was_committed() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    store
        .with_immediate_transaction(
            |error| error,
            |store| store.hold_import_row_within(owner, session, Some("row/1"), false, "{}"),
        )
        .expect("the row is held");
    store
        .with_immediate_transaction(
            |error| error,
            |store| store.record_intake_receipt_within(owner, session, 1, r#"{"held":{"row":1}}"#),
        )
        .expect("the answer is kept beside the row");
    store
        .close_import_session(owner, session, SessionState::Committed)
        .expect("session closes");

    let again = store
        .with_immediate_transaction(
            |error| error,
            |store| store.hold_import_row_within(owner, session, Some("row/1"), false, "{}"),
        )
        .expect("the row is recognised");
    assert_eq!(again.observation.row, 1);
    assert_eq!(
        again.receipt.as_deref(),
        Some(r#"{"held":{"row":1}}"#),
        "with the answer the request that wrote it gave"
    );
    assert!(
        store
            .with_immediate_transaction(
                |error| error,
                |store| {
                    store.hold_import_row_within(owner, session, Some("row/2"), false, "{}")
                }
            )
            .is_err(),
        "a row the closed session does not hold is still refused"
    );
}

#[test]
fn unruled_withdrawal_clears_single_and_grouped_answers_and_refuses_invalid_states() {
    let mut store = store();
    let owner = OwnerId::new_random();
    let session = store
        .open_import_session(owner, None, None, None)
        .expect("session opens")
        .id;
    let r1 = store
        .add_import_observation(owner, session, Some("row/u1"), false, "{}")
        .expect("r1")
        .row;
    let r2 = store
        .add_import_observation(owner, session, Some("row/u2"), false, "{}")
        .expect("r2")
        .row;
    let r3 = store
        .add_import_observation(owner, session, Some("row/u3"), false, "{}")
        .expect("r3")
        .row;
    let q1 = store
        .record_import_question(owner, session, r1, &asking())
        .expect("q1");
    let q2 = store
        .record_import_question(owner, session, r2, &asking())
        .expect("q2");
    let q3 = store
        .record_import_question(owner, session, r3, &asking())
        .expect("q3");

    // Single unruled answer + receipt cleared together.
    store
        .answer_import_question(owner, session, q1.id, r#"{"answer":"paid"}"#)
        .expect("answer q1");
    store
        .with_immediate_transaction(
            |e| e,
            |store| store.record_answer_receipt_within(owner, session, q1.id, r#"{"settled":[]}"#),
        )
        .expect("receipt q1");
    let reopened = store
        .with_immediate_transaction(
            |e| e,
            |store| store.withdraw_unruled_import_answer_within(owner, session, q1.id, &[q1.id]),
        )
        .expect("withdraw q1");
    assert!(reopened.is_open());
    assert_eq!(reopened.answer, None);
    assert!(
        store
            .import_answer_receipt(owner, session, q1.id)
            .expect("read receipt")
            .is_none()
    );
    let obs = store.list_import_observations(session).expect("obs");
    assert_eq!(obs[0].answer, None);

    // Repeat withdraw on already-open question returns AlreadyExists.
    assert!(matches!(
        store.with_immediate_transaction(
            |e| e,
            |store| store.withdraw_unruled_import_answer_within(owner, session, q1.id, &[q1.id]),
        ),
        Err(iaam_store::StoreError::AlreadyExists { .. })
    ));

    // Grouped unruled answer (q2 + q3) withdraws together, leaving receipt cleared.
    for q in [q2.id, q3.id] {
        store
            .answer_import_question(owner, session, q, r#"{"answer":"paid"}"#)
            .expect("answer group member");
    }
    store
        .with_immediate_transaction(
            |e| e,
            |store| store.record_answer_receipt_within(owner, session, q3.id, r#"{"settled":[]}"#),
        )
        .expect("receipt q3");
    let reopened_owner = store
        .with_immediate_transaction(
            |e| e,
            |store| {
                store.withdraw_unruled_import_answer_within(owner, session, q3.id, &[q2.id, q3.id])
            },
        )
        .expect("withdraw group");
    assert!(reopened_owner.is_open());
    let qs = store.list_import_questions(session).expect("questions");
    assert!(qs.iter().all(|q| q.is_open() && q.answer.is_none()));
    assert!(
        store
            .import_answer_receipt(owner, session, q3.id)
            .expect("read q3 receipt")
            .is_none()
    );
    let obs = store.list_import_observations(session).expect("obs");
    assert!(
        obs.iter()
            .all(|o| o.answer.is_none() && o.answer_rule.is_none())
    );

    // A question carrying a standing rule is refused as AlreadyExists.
    store
        .answer_import_question(owner, session, q1.id, r#"{"answer":"paid"}"#)
        .expect("re-answer q1");
    store
        .attach_import_question_rule(owner, session, q1.id, "standing-rule")
        .expect("attach rule");
    assert!(matches!(
        store.with_immediate_transaction(
            |e| e,
            |store| store.withdraw_unruled_import_answer_within(owner, session, q1.id, &[q1.id]),
        ),
        Err(iaam_store::StoreError::AlreadyExists { .. })
    ));

    // A closed session refuses withdrawal with NotFound.
    store
        .close_import_session(owner, session, SessionState::Abandoned)
        .expect("close session");
    assert!(matches!(
        store.with_immediate_transaction(
            |e| e,
            |store| store.withdraw_unruled_import_answer_within(owner, session, q1.id, &[q1.id]),
        ),
        Err(iaam_store::StoreError::NotFound { .. })
    ));
}
