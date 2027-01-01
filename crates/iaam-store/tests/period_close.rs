//! Persistence tests for month-end period closes and no-activity confirmations (ALX-5813).

use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::ids::{AccountId, OwnerId};
use iaam_core::period_close::{ClosedPeriod, NoActivityConfirmation, Period};
use iaam_store::reference::AccountRecord;
use iaam_store::{SqliteStore, StoreError};
use time::OffsetDateTime;

fn setup() -> (SqliteStore, OwnerId, AccountId, ContourId) {
    let mut store = SqliteStore::open_in_memory().unwrap();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let contour = ContourId::new_random();
    store
        .upsert_account(&AccountRecord {
            id: account,
            owner,
            title: "Main Card".into(),
            institution: None,
        })
        .unwrap();
    let definition = ContourDefinition::new(contour, ContourVersion(1), [account]);
    store
        .insert_contour_version(owner, &definition, "Household", &[account])
        .unwrap();
    (store, owner, account, contour)
}

#[test]
fn period_close_records_lists_newest_first_and_rejects_duplicate() {
    let (store, owner, _account, contour) = setup();
    let nov = Period::parse("2026-11").unwrap();
    let dec = Period::parse("2026-12").unwrap();
    let now = OffsetDateTime::now_utc();

    assert!(
        store
            .get_period_close(owner, contour, dec)
            .unwrap()
            .is_none()
    );
    assert!(store.list_period_closes(owner, contour).unwrap().is_empty());

    let nov_close = ClosedPeriod {
        contour,
        contour_version: ContourVersion(1),
        period: nov,
        closed_at: now,
        note: Some("November verified".into()),
    };
    let dec_close = ClosedPeriod {
        contour,
        contour_version: ContourVersion(1),
        period: dec,
        closed_at: now,
        note: None,
    };
    store.record_period_close(owner, &nov_close).unwrap();
    store.record_period_close(owner, &dec_close).unwrap();

    let fetched = store
        .get_period_close(owner, contour, nov)
        .unwrap()
        .expect("nov close stored");
    assert_eq!(fetched.period, nov);
    assert_eq!(fetched.note.as_deref(), Some("November verified"));

    let listed = store.list_period_closes(owner, contour).unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].period, dec);
    assert_eq!(listed[1].period, nov);

    let err = store
        .record_period_close(owner, &dec_close)
        .expect_err("duplicate close must be rejected");
    assert!(matches!(err, StoreError::AlreadyExists { .. }));
}

#[test]
fn no_activity_confirmations_upsert_list_and_revoke() {
    let (store, owner, account, contour) = setup();
    let dec = Period::parse("2026-12").unwrap();
    let now = OffsetDateTime::now_utc();

    let first = NoActivityConfirmation {
        contour,
        account,
        period: dec,
        recorded_at: now,
        note: Some("no card spend after Dec 20".into()),
    };
    store
        .record_no_activity_confirmation(owner, &first)
        .unwrap();
    let list = store
        .list_no_activity_confirmations(owner, contour, dec)
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].note.as_deref(), Some("no card spend after Dec 20"));

    let updated = NoActivityConfirmation {
        note: Some("confirmed with bank statement".into()),
        ..first
    };
    store
        .record_no_activity_confirmation(owner, &updated)
        .unwrap();
    let list = store
        .list_no_activity_confirmations(owner, contour, dec)
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(
        list[0].note.as_deref(),
        Some("confirmed with bank statement")
    );

    assert!(
        store
            .delete_no_activity_confirmation(owner, contour, account, dec)
            .unwrap()
    );
    assert!(
        !store
            .delete_no_activity_confirmation(owner, contour, account, dec)
            .unwrap()
    );
    assert!(
        store
            .list_no_activity_confirmations(owner, contour, dec)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn bundle_round_trip_preserves_period_closes_and_no_activity_confirmations() {
    let (store, owner, account, contour) = setup();
    let nov = Period::parse("2026-11").unwrap();
    let dec = Period::parse("2026-12").unwrap();
    let now = OffsetDateTime::now_utc();

    let close = ClosedPeriod {
        contour,
        contour_version: ContourVersion(1),
        period: nov,
        closed_at: now,
        note: Some("November archived".into()),
    };
    let confirmation = NoActivityConfirmation {
        contour,
        account,
        period: dec,
        recorded_at: now,
        note: Some("No spend after Dec 15".into()),
    };
    store.record_period_close(owner, &close).unwrap();
    store
        .record_no_activity_confirmation(owner, &confirmation)
        .unwrap();

    let exported = store.export_bundle(owner).unwrap();
    assert_eq!(exported.period_closes.len(), 1);
    assert_eq!(exported.period_no_activity_confirmations.len(), 1);

    let mut restored = SqliteStore::open_in_memory().unwrap();
    restored.import_bundle(&exported).unwrap();

    let restored_close = restored
        .get_period_close(owner, contour, nov)
        .unwrap()
        .expect("closed period restored");
    assert_eq!(restored_close.period, nov);
    assert_eq!(restored_close.note.as_deref(), Some("November archived"));

    let restored_confirmations = restored
        .list_no_activity_confirmations(owner, contour, dec)
        .unwrap();
    assert_eq!(restored_confirmations.len(), 1);
    assert_eq!(restored_confirmations[0].account, account);
    assert_eq!(
        restored_confirmations[0].note.as_deref(),
        Some("No spend after Dec 15")
    );
}

#[test]
fn confirmations_cannot_be_recorded_or_deleted_after_close() {
    let (mut store, owner, account, contour) = setup();
    let dec = Period::parse("2026-12").unwrap();
    let now = OffsetDateTime::now_utc();

    let confirmation = NoActivityConfirmation {
        contour,
        account,
        period: dec,
        recorded_at: now,
        note: Some("pre-close confirmation".into()),
    };
    store
        .record_no_activity_confirmation_if_open(owner, &confirmation)
        .unwrap();

    store
        .record_period_close(
            owner,
            &ClosedPeriod {
                contour,
                contour_version: ContourVersion(1),
                period: dec,
                closed_at: now,
                note: None,
            },
        )
        .unwrap();

    let err = store
        .record_no_activity_confirmation_if_open(
            owner,
            &NoActivityConfirmation {
                note: Some("mutated after close".into()),
                ..confirmation
            },
        )
        .expect_err("PUT confirmation after close must fail");
    assert!(matches!(err, StoreError::AlreadyExists { .. }));

    let err = store
        .delete_no_activity_confirmation_if_open(owner, contour, account, dec)
        .expect_err("DELETE confirmation after close must fail");
    assert!(matches!(err, StoreError::AlreadyExists { .. }));

    let standing = store
        .list_no_activity_confirmations(owner, contour, dec)
        .unwrap();
    assert_eq!(standing.len(), 1);
    assert_eq!(standing[0].note.as_deref(), Some("pre-close confirmation"));
}
