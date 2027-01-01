//! Storage contract for `request_receipts` and the transactional account and
//! decision write methods (ADR 0042 points 1 and 4).

use iaam_core::ids::{AccountId, OwnerId, PrincipalId};
use iaam_store::decisions::NewDecision;
use iaam_store::reference::{AccountCreation, AccountDetailRecord, AccountIdentity};
use iaam_store::request_receipts::RequestReceipt;
use iaam_store::schema::{MIGRATIONS, SCHEMA_VERSION, migrate};
use iaam_store::{SqliteStore, StoreError};
use serde_json::json;

fn plain_account(owner: OwnerId, title: &str) -> AccountDetailRecord {
    AccountDetailRecord {
        id: AccountId::new_random(),
        owner,
        title: title.to_owned(),
        institution: None,
        identity: None,
        cash_class: None,
        negative_balance_expectation: None,
        aliases: Vec::new(),
        declared_by: None,
    }
}

#[test]
fn transactional_writers_refuse_to_run_outside_a_transaction() {
    let mut store = SqliteStore::open_in_memory().expect("open store");
    let owner = OwnerId::new_random();
    let account = plain_account(owner, "Outside");
    let payload = json!({ "account": account.id.inner() });
    let decision = NewDecision {
        owner,
        declared_by: Some(PrincipalId::new_random()),
        operation: "create_account",
        subject: "outside",
        decision: &payload,
        undo: "retire",
    };
    let receipt = RequestReceipt {
        request_hash: "abc".to_owned(),
        response_status: 201,
        response_body: "{}".to_owned(),
    };

    assert!(matches!(
        store.create_account_within(&account),
        Err(StoreError::NoTransaction {
            method: "create_account_within"
        })
    ));
    assert!(matches!(
        store.record_decision_within(&decision),
        Err(StoreError::NoTransaction {
            method: "record_decision_within"
        })
    ));
    assert!(matches!(
        store.record_request_receipt_within(owner, "POST /v1/accounts", "k-1", &receipt),
        Err(StoreError::NoTransaction {
            method: "record_request_receipt_within"
        })
    ));
}

#[test]
fn request_receipts_are_scoped_by_owner_route_and_key() {
    let mut store = SqliteStore::open_in_memory().expect("open store");
    let owner_a = OwnerId::new_random();
    let owner_b = OwnerId::new_random();
    let receipt_a = RequestReceipt {
        request_hash: "hash-a".to_owned(),
        response_status: 201,
        response_body: r#"{"id":"a"}"#.to_owned(),
    };
    let receipt_batch = RequestReceipt {
        request_hash: "hash-batch".to_owned(),
        response_status: 200,
        response_body: "[]".to_owned(),
    };

    store
        .with_immediate_transaction(
            |error| error,
            |store| {
                store.record_request_receipt_within(
                    owner_a,
                    "POST /v1/accounts",
                    "same-key",
                    &receipt_a,
                )?;
                store.record_request_receipt_within(
                    owner_a,
                    "POST /v1/accounts/batch",
                    "same-key",
                    &receipt_batch,
                )?;
                Ok(())
            },
        )
        .expect("record receipts");

    assert_eq!(
        store
            .request_receipt(owner_a, "POST /v1/accounts", "same-key")
            .expect("read receipt"),
        Some(receipt_a)
    );
    assert_eq!(
        store
            .request_receipt(owner_a, "POST /v1/accounts/batch", "same-key")
            .expect("read batch receipt"),
        Some(receipt_batch)
    );
    assert_eq!(
        store
            .request_receipt(owner_b, "POST /v1/accounts", "same-key")
            .expect("read other owner"),
        None
    );
}

#[test]
fn create_account_within_sees_an_earlier_row_in_the_same_transaction() {
    let mut store = SqliteStore::open_in_memory().expect("open store");
    let owner = OwnerId::new_random();
    let identity = AccountIdentity {
        provider: "bank-one".to_owned(),
        provider_account_id: "acct-1".to_owned(),
    };
    let first = AccountDetailRecord {
        identity: Some(identity.clone()),
        ..plain_account(owner, "First")
    };
    let second = AccountDetailRecord {
        identity: Some(identity),
        ..plain_account(owner, "Second")
    };

    let (one, two) = store
        .with_immediate_transaction(
            |error| error,
            |store| {
                Ok((
                    store.create_account_within(&first)?,
                    store.create_account_within(&second)?,
                ))
            },
        )
        .expect("transact");

    let AccountCreation::Created(created) = one else {
        panic!("first row must create");
    };
    assert_eq!(two, AccountCreation::Existing(created));
    assert_eq!(store.list_account_details(owner).unwrap().len(), 1);
}

#[test]
fn schema_twenty_seven_upgrades_to_request_receipts_and_keeps_existing_rows() {
    let conn = rusqlite::Connection::open_in_memory().expect("open memory db");
    for (version, sql) in MIGRATIONS {
        if version <= 27 {
            conn.execute_batch(sql).expect("apply migration");
        }
    }
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         INSERT INTO accounts (id, owner, title, created_at)
         VALUES ('existing-acct', 'o', 'Existing', '2026-04-01T00:00:00Z');
         PRAGMA user_version = 27;",
    )
    .expect("seed schema 27");

    migrate(&conn).expect("upgrade to latest schema");
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, SCHEMA_VERSION);

    let title: String = conn
        .query_row(
            "SELECT title FROM accounts WHERE id = 'existing-acct'",
            [],
            |row| row.get(0),
        )
        .expect("existing account survives upgrade");
    assert_eq!(title, "Existing");
    let receipt_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM request_receipts", [], |row| {
            row.get(0)
        })
        .expect("request_receipts table exists");
    assert_eq!(receipt_count, 0);
}
