//! End-to-end HTTP tests for month-end period close and its three hard gates (ALX-5813).
//!
//! All institutions, accounts, and amounts are invented fixtures.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::ports::{Clock, UnavailableOutboundHttp};
use iaam_app::storage::{SqliteStore, TokenRecord, TokenScope};
use iaam_core::ids::OwnerId;
use iaam_server::auth::hash_token;
use iaam_server::rate_limit::RateLimiter;
use iaam_server::{ServerState, build};
use serde_json::{Value, json};
use time::Date;
use time::macros::date;
use tower::ServiceExt;
use uuid::Uuid;

struct FixedClock(Date);

impl Clock for FixedClock {
    fn today(&self) -> Date {
        self.0
    }
}

struct Harness {
    router: Router,
    owner_token: String,
}

fn harness() -> Harness {
    let store = SqliteStore::open_in_memory().expect("in-memory database");
    let owner = OwnerId::new_random();
    let owner_token = "period-close-owner-token";
    store
        .insert_token(
            &TokenRecord {
                id: Uuid::new_v4(),
                owner,
                label: "owner".into(),
                scope: TokenScope::Owner,
                revoked: false,
            },
            &hash_token(owner_token),
        )
        .expect("owner token");

    let adapter = Arc::new(SqliteAdapter::new(store));
    let services = Arc::new(AppServices {
        store: adapter.clone(),
        directory: adapter.clone(),
        broker: adapter.clone(),
        tokens: adapter.clone(),
        clock: Arc::new(FixedClock(date!(2027 - 01 - 02))),
        channels: adapter.clone(),
        rules: adapter.clone(),
        categories: adapter.clone(),
        http: Arc::new(UnavailableOutboundHttp),
        broker_dictionary: adapter.clone(),
        market_store: Arc::new(tokio::sync::Mutex::new(
            SqliteStore::open_in_memory().expect("market store"),
        )),
        profiles: Arc::new(iaam_app::ingest::profile::ProfileCatalogue::bundled()),
        running_syncs: iaam_app::sync::RunningSyncs::default(),
    });
    let (router, _api) = build(ServerState::new(
        services,
        Arc::new(RateLimiter::new(1_000, Duration::from_secs(60))),
    ))
    .expect("build");

    Harness {
        router,
        owner_token: owner_token.to_owned(),
    }
}

async fn send(h: &Harness, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {}", h.owner_token));
    let payload = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&value).expect("serialize body"))
        }
        None => Body::empty(),
    };
    let response = h
        .router
        .clone()
        .oneshot(builder.body(payload).expect("build request"))
        .await
        .expect("handler responded");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

async fn create_account(h: &Harness, title: &str) -> String {
    let (status, body) = send(
        h,
        Method::POST,
        "/v1/accounts",
        Some(json!({ "title": title, "institution": "Test Bank" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create account: {body}");
    body["id"].as_str().expect("account id").to_owned()
}

async fn create_contour(h: &Harness, title: &str, accounts: &[String]) -> String {
    let (status, body) = send(
        h,
        Method::POST,
        "/v1/contours",
        Some(json!({ "title": title, "accounts": accounts })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create contour: {body}");
    body["contour"].as_str().expect("contour id").to_owned()
}

#[tokio::test]
async fn period_close_blocks_on_all_three_gates_and_closes_once_cleared() {
    let h = harness();
    let checking = create_account(&h, "Checking").await;
    let savings = create_account(&h, "Savings").await;
    let contour = create_contour(&h, "Household", &[checking.clone(), savings.clone()]).await;
    let period = "2026-12";

    // Ingest:
    // 1. An uncategorized withdrawal on checking at month end (2026-12-31) -> Gate 1 blocker.
    // 2. Savings has its last operation on 2026-12-15 -> Gate 2 blocker.
    // 3. Matching withdrawal (checking) and deposit (savings) on 2026-12-15 -> Gate 3 candidate pair.
    let (status, ingest) = send(
        &h,
        Method::POST,
        "/v1/ingest/operations",
        Some(json!({
            "source_label": "synthetic-dec-2026",
            "operations": [
                {
                    "account": checking,
                    "type": "withdrawal",
                    "amount": "100.00",
                    "currency": "RUB",
                    "dates": { "cash_posted": "2026-12-31" },
                    "source_category": "Groceries",
                    "idempotency_key": "shop-1"
                },
                {
                    "account": checking,
                    "type": "withdrawal",
                    "amount": "500.00",
                    "currency": "RUB",
                    "dates": { "cash_posted": "2026-12-15" },
                    "idempotency_key": "xfer-out-1"
                },
                {
                    "account": savings,
                    "type": "deposit",
                    "amount": "500.00",
                    "currency": "RUB",
                    "dates": { "cash_posted": "2026-12-15" },
                    "idempotency_key": "xfer-in-1"
                }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "ingest operations: {ingest}");
    for row in ingest.as_array().expect("verdict array") {
        assert_eq!(row["verdict"], json!("provisional"), "row verdict: {row}");
    }

    // Attempt to close -> 409 with all three gates populated.
    let (status, blocked) = send(
        &h,
        Method::POST,
        &format!("/v1/contours/{contour}/periods/{period}/close"),
        Some(json!({ "note": "attempt 1" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "expected 409: {blocked}");
    assert_eq!(blocked["can_close"], json!(false));
    assert!(blocked["closed"].is_null());
    assert!(
        !blocked["blockers"]["undecomposed_outflows"]
            .as_array()
            .unwrap()
            .is_empty(),
        "Gate 1 must report undecomposed outflows: {blocked}"
    );
    assert_eq!(
        blocked["blockers"]["stale_accounts"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "Gate 2 must report stale savings account: {blocked}"
    );
    assert!(
        !blocked["blockers"]["unpaired_transfers"]
            .as_array()
            .unwrap()
            .is_empty(),
        "Gate 3 must report unpaired transfer candidate pair: {blocked}"
    );

    // Clear Gate 2 via explicit no-activity confirmation on savings.
    let (status, confirm) = send(
        &h,
        Method::PUT,
        &format!("/v1/contours/{contour}/periods/{period}/no-activity/{savings}"),
        Some(json!({ "note": "no operations after Dec 15" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "confirm no-activity: {confirm}");

    // Confirm Gate 2 cleared while Gates 1 & 3 remain.
    let (status, after_g2) = send(
        &h,
        Method::GET,
        &format!("/v1/contours/{contour}/periods/{period}/close"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        after_g2["blockers"]["stale_accounts"]
            .as_array()
            .unwrap()
            .is_empty(),
        "Gate 2 should be clear after confirmation: {after_g2}"
    );

    // Revoke and verify Gate 2 returns.
    let (status, _) = send(
        &h,
        Method::DELETE,
        &format!("/v1/contours/{contour}/periods/{period}/no-activity/{savings}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, after_revoke) = send(
        &h,
        Method::GET,
        &format!("/v1/contours/{contour}/periods/{period}/close"),
        None,
    )
    .await;
    assert_eq!(
        after_revoke["blockers"]["stale_accounts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Re-confirm Gate 2.
    let (status, _) = send(
        &h,
        Method::PUT,
        &format!("/v1/contours/{contour}/periods/{period}/no-activity/{savings}"),
        Some(json!({ "note": "confirmed again" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Clear Gate 3 by confirming the proposed transfer pairing.
    let (status, pairings) = send(&h, Method::GET, "/v1/transfer-pairings", None).await;
    assert_eq!(status, StatusCode::OK, "list pairings: {pairings}");
    let pair = &pairings["candidates"][0];
    let outgoing = pair["outgoing"]["event"].as_str().expect("outgoing event");
    let incoming = pair["incoming"]["event"].as_str().expect("incoming event");
    let (status, paired) = send(
        &h,
        Method::POST,
        "/v1/transfer-pairings",
        Some(json!({
            "outgoing": outgoing,
            "incoming": incoming,
            "acknowledge_retraction": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "confirm pairing: {paired}");

    // Clear Gate 1 by adding a category group, category, and matching rule.
    let (status, grp) = send(
        &h,
        Method::POST,
        "/v1/category-groups",
        Some(json!({ "title": "Living" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create group: {grp}");
    let group_id = grp["id"].as_str().expect("group id");

    let (status, cat) = send(
        &h,
        Method::POST,
        "/v1/categories",
        Some(json!({ "title": "Groceries", "group": group_id })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create category: {cat}");
    let cat_id = cat["id"].as_str().expect("category id");

    let (status, rule) = send(
        &h,
        Method::POST,
        "/v1/category-rules",
        Some(json!({
            "matcher": { "source_category": "Groceries" },
            "category": cat_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create rule: {rule}");

    // All three gates clear -> close succeeds with 200 OK.
    let (status, closed) = send(
        &h,
        Method::POST,
        &format!("/v1/contours/{contour}/periods/{period}/close"),
        Some(json!({ "note": "December closed" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "expected close 200: {closed}");
    assert_eq!(closed["can_close"], json!(false));
    assert_eq!(closed["closed"]["period"], json!(period));
    assert_eq!(closed["closed"]["note"], json!("December closed"));

    // Listed in closed periods endpoint.
    let (status, list) = send(
        &h,
        Method::GET,
        &format!("/v1/contours/{contour}/periods"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["period"], json!(period));

    // Closing an already-closed period is refused with 409.
    let (status, dup) = send(
        &h,
        Method::POST,
        &format!("/v1/contours/{contour}/periods/{period}/close"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "duplicate close: {dup}");

    // Mutating or deleting no-activity confirmations after close is refused with 409.
    let (status, put_after) = send(
        &h,
        Method::PUT,
        &format!("/v1/contours/{contour}/periods/{period}/no-activity/{savings}"),
        Some(json!({ "note": "late edit" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "PUT after close: {put_after}");

    let (status, del_after) = send(
        &h,
        Method::DELETE,
        &format!("/v1/contours/{contour}/periods/{period}/no-activity/{savings}"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "DELETE after close: {del_after}"
    );
}

#[tokio::test]
async fn gate_two_uses_full_effective_history_beyond_pairing_window() {
    let h = harness();
    let covered_jan4 = create_account(&h, "Card Jan4").await;
    let stale_dec20 = create_account(&h, "Card Dec20").await;
    let contour = create_contour(&h, "Cards", &[covered_jan4.clone(), stale_dec20.clone()]).await;

    let (status, ingest) = send(
        &h,
        Method::POST,
        "/v1/ingest/operations",
        Some(json!({
            "source_label": "synthetic-jan-4",
            "operations": [
                {
                    "account": covered_jan4,
                    "type": "deposit",
                    "amount": "10.00",
                    "currency": "RUB",
                    "dates": { "cash_posted": "2026-12-20" },
                    "idempotency_key": "jan4-dec20"
                },
                {
                    "account": covered_jan4,
                    "type": "deposit",
                    "amount": "10.00",
                    "currency": "RUB",
                    "dates": { "cash_posted": "2027-01-04" },
                    "idempotency_key": "jan4-next"
                },
                {
                    "account": stale_dec20,
                    "type": "deposit",
                    "amount": "10.00",
                    "currency": "RUB",
                    "dates": { "cash_posted": "2026-12-20" },
                    "idempotency_key": "dec20-only"
                }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "ingest: {ingest}");

    let (status, status_body) = send(
        &h,
        Method::GET,
        &format!("/v1/contours/{contour}/periods/2026-12/close"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "status: {status_body}");
    let stale = status_body["blockers"]["stale_accounts"]
        .as_array()
        .expect("stale_accounts array");
    assert_eq!(
        stale.len(),
        1,
        "only stale_dec20 should block: {status_body}"
    );
    assert_eq!(stale[0]["account"], json!(stale_dec20));
}

#[tokio::test]
async fn gate_two_ignores_reversed_event_on_period_end() {
    let h = harness();
    let card = create_account(&h, "Card").await;
    let contour = create_contour(&h, "Solo", std::slice::from_ref(&card)).await;

    let (status, ingest) = send(
        &h,
        Method::POST,
        "/v1/ingest/operations",
        Some(json!({
            "source_label": "synthetic-reversal",
            "operations": [
                {
                    "account": card,
                    "type": "deposit",
                    "amount": "100.00",
                    "currency": "RUB",
                    "dates": { "cash_posted": "2026-12-20" },
                    "idempotency_key": "keep-dec20"
                },
                {
                    "account": card,
                    "type": "deposit",
                    "amount": "50.00",
                    "currency": "RUB",
                    "dates": { "cash_posted": "2026-12-31" },
                    "idempotency_key": "reverse-dec31"
                }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "ingest: {ingest}");
    let dec31_event = ingest[1]["event_id"].as_str().expect("dec31 event id");

    let (status, rev) = send(
        &h,
        Method::POST,
        "/v1/corrections",
        Some(json!({
            "acknowledge_retraction": true,
            "corrections": [
                { "relation": "reversal", "target": dec31_event }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "reversal: {rev}");

    let (status, status_body) = send(
        &h,
        Method::GET,
        &format!("/v1/contours/{contour}/periods/2026-12/close"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "status: {status_body}");
    let stale = status_body["blockers"]["stale_accounts"]
        .as_array()
        .expect("stale_accounts array");
    assert_eq!(
        stale.len(),
        1,
        "reversed Dec 31 event must not satisfy Gate 2: {status_body}"
    );
    assert_eq!(stale[0]["last_effective_date"], json!("2026-12-20"));
}

#[tokio::test]
async fn gate_two_ignores_import_coverage_gap_on_period_end() {
    use iaam_app::ingest::dedup::IdentityScope;
    use iaam_app::storage::AccountRecord;
    use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
    use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates};
    use iaam_core::event::kind::EventKind;
    use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
    use iaam_core::event::source_row::{RefusedRow, RowName, SourceRowKey};
    use iaam_core::event::{Confidence, Event, Relation};
    use iaam_core::ids::{AccountId, EventId, SourceId};
    use iaam_core::reconciliation::Dimension;
    use iaam_core::reconciliation::claim::AssertionPeriod;

    let mut store = SqliteStore::open_in_memory().expect("in-memory database");
    let owner = OwnerId::new_random();
    let owner_token = "period-close-gap-token";
    store
        .insert_token(
            &TokenRecord {
                id: Uuid::new_v4(),
                owner,
                label: "owner".into(),
                scope: TokenScope::Owner,
                revoked: false,
            },
            &hash_token(owner_token),
        )
        .expect("owner token");

    let card = AccountId::new_random();
    let contour = ContourId::new_random();
    store
        .upsert_account(&AccountRecord {
            id: card,
            owner,
            title: "Gap Card".into(),
            institution: Some("Test Bank".into()),
        })
        .expect("insert account");
    let definition = ContourDefinition::new(contour, ContourVersion(1), [card]);
    store
        .insert_contour_version(owner, &definition, "Solo", &[card])
        .expect("insert contour");

    let dec31 = date!(2026 - 12 - 31);
    let source = SourceId::new_random();
    let gap_event = Event {
        id: EventId::new_random(),
        owner,
        account: card,
        kind: EventKind::ImportCoverageGap {
            period: AssertionPeriod::between(dec31, dec31).expect("valid period"),
            dimensions: [Dimension::Cash].into(),
            refused: 1,
            rows: vec![RefusedRow {
                key: SourceRowKey {
                    source,
                    row: RowName::Given("gap-row-1".to_owned()),
                },
                dimensions: [Dimension::Cash].into(),
                split: None,
            }],
        },
        dates: EventDates::for_cash(CashPostedDate(dec31)),
        order: EffectiveOrder::new(dec31, 0),
        legs: Vec::new(),
        provenance: Provenance::new(
            source,
            RawHash::parse(&"0".repeat(64)).expect("valid hash"),
            ParserVersion("test-1".to_owned()),
        ),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some("gap-dec31".to_owned()),
    };
    gap_event.validate_structure().expect("valid gap event");
    store
        .append_event_in_order(&gap_event, IdentityScope::Source)
        .expect("append gap event");

    let adapter = Arc::new(SqliteAdapter::new(store));
    let services = Arc::new(AppServices {
        store: adapter.clone(),
        directory: adapter.clone(),
        broker: adapter.clone(),
        tokens: adapter.clone(),
        clock: Arc::new(FixedClock(date!(2027 - 01 - 02))),
        channels: adapter.clone(),
        rules: adapter.clone(),
        categories: adapter.clone(),
        http: Arc::new(UnavailableOutboundHttp),
        broker_dictionary: adapter.clone(),
        market_store: Arc::new(tokio::sync::Mutex::new(
            SqliteStore::open_in_memory().expect("market store"),
        )),
        profiles: Arc::new(iaam_app::ingest::profile::ProfileCatalogue::bundled()),
        running_syncs: iaam_app::sync::RunningSyncs::default(),
    });
    let (router, _api) = build(ServerState::new(
        services,
        Arc::new(RateLimiter::new(1_000, Duration::from_secs(60))),
    ))
    .expect("build");
    let h = Harness {
        router,
        owner_token: owner_token.to_owned(),
    };

    // Last effective operation on the account is 2026-12-20.
    let (status, ingest) = send(
        &h,
        Method::POST,
        "/v1/ingest/operations",
        Some(json!({
            "source_label": "synthetic-dec20",
            "operations": [
                {
                    "account": card.inner(),
                    "type": "deposit",
                    "amount": "100.00",
                    "currency": "RUB",
                    "dates": { "cash_posted": "2026-12-20" },
                    "idempotency_key": "keep-dec20-gap"
                }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "ingest: {ingest}");

    // ImportCoverageGap on 2026-12-31 must NOT satisfy Gate 2.
    let (status, blocked) = send(
        &h,
        Method::POST,
        &format!("/v1/contours/{}/periods/2026-12/close", contour.0),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "expected 409: {blocked}");
    let stale = blocked["blockers"]["stale_accounts"]
        .as_array()
        .expect("stale_accounts array");
    assert_eq!(
        stale.len(),
        1,
        "ImportCoverageGap on Dec 31 must not satisfy Gate 2: {blocked}"
    );
    assert_eq!(stale[0]["account"], json!(card.inner()));
    assert_eq!(stale[0]["last_effective_date"], json!("2026-12-20"));
}

#[tokio::test]
async fn period_close_lists_confirmations_and_rejects_invalid_inputs() {
    let h = harness();
    let member = create_account(&h, "Member").await;
    let outsider = create_account(&h, "Outsider").await;
    let contour = create_contour(&h, "Scoped", std::slice::from_ref(&member)).await;

    // Invalid period format returns 422 via parse_period_param.
    let (status, bad_period) = send(
        &h,
        Method::GET,
        &format!("/v1/contours/{contour}/periods/not-a-period/close"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad_period}");

    // Account outside the contour cannot receive a no-activity confirmation.
    let (status, bad_account) = send(
        &h,
        Method::PUT,
        &format!("/v1/contours/{contour}/periods/2026-12/no-activity/{outsider}"),
        Some(json!({ "note": "wrong contour" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad_account}");

    // Record confirmation and read it back via GET /no-activity.
    let (status, put_ok) = send(
        &h,
        Method::PUT,
        &format!("/v1/contours/{contour}/periods/2026-12/no-activity/{member}"),
        Some(json!({ "note": "verified quiet" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{put_ok}");

    let (status, listed) = send(
        &h,
        Method::GET,
        &format!("/v1/contours/{contour}/periods/2026-12/no-activity"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed.as_array().expect("confirmation list");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["account"], json!(member));
    assert_eq!(items[0]["note"], json!("verified quiet"));

    // Unknown contour returns 404.
    let (status, missing) = send(
        &h,
        Method::GET,
        &format!(
            "/v1/contours/{}/periods/2026-12/no-activity",
            Uuid::new_v4()
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
}

#[tokio::test]
async fn gate_two_accepts_control_assertion_through_period_end() {
    use iaam_app::ingest::dedup::IdentityScope;
    use iaam_app::storage::AccountRecord;
    use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
    use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates};
    use iaam_core::event::kind::EventKind;
    use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
    use iaam_core::event::{Confidence, Event, Relation};
    use iaam_core::ids::{AccountId, EventId, SourceId};
    use iaam_core::money::{CurrencyCode, PostedMinor};
    use iaam_core::reconciliation::claim::{AssertionPeriod, BalancePoint, ControlClaim};

    let mut store = SqliteStore::open_in_memory().expect("in-memory database");
    let owner = OwnerId::new_random();
    let owner_token = "period-close-assertion-token";
    store
        .insert_token(
            &TokenRecord {
                id: Uuid::new_v4(),
                owner,
                label: "owner".into(),
                scope: TokenScope::Owner,
                revoked: false,
            },
            &hash_token(owner_token),
        )
        .expect("owner token");

    let card = AccountId::new_random();
    let contour = ContourId::new_random();
    store
        .upsert_account(&AccountRecord {
            id: card,
            owner,
            title: "Asserted Card".into(),
            institution: Some("Test Bank".into()),
        })
        .expect("insert account");
    let definition = ContourDefinition::new(contour, ContourVersion(1), [card]);
    store
        .insert_contour_version(owner, &definition, "Solo", &[card])
        .expect("insert contour");

    let dec01 = date!(2026 - 12 - 01);
    let dec31 = date!(2026 - 12 - 31);
    let source = SourceId::new_random();
    let assertion = Event {
        id: EventId::new_random(),
        owner,
        account: card,
        kind: EventKind::ControlAssertion {
            period: AssertionPeriod::between(dec01, dec31).expect("valid period"),
            claim: ControlClaim::CashBalance {
                currency: CurrencyCode::Rub,
                amount: PostedMinor::new(10_000),
                at: BalancePoint::Closing,
            },
        },
        dates: EventDates::for_cash(CashPostedDate(dec31)),
        order: EffectiveOrder::new(dec31, 0),
        legs: Vec::new(),
        provenance: Provenance::new(
            source,
            RawHash::parse(&"1".repeat(64)).expect("valid hash"),
            ParserVersion("test-1".to_owned()),
        ),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some("assertion-dec31".to_owned()),
    };
    assertion.validate_structure().expect("valid assertion");
    store
        .append_event_in_order(&assertion, IdentityScope::Source)
        .expect("append assertion");

    let adapter = Arc::new(SqliteAdapter::new(store));
    let services = Arc::new(AppServices {
        store: adapter.clone(),
        directory: adapter.clone(),
        broker: adapter.clone(),
        tokens: adapter.clone(),
        clock: Arc::new(FixedClock(date!(2027 - 01 - 02))),
        channels: adapter.clone(),
        rules: adapter.clone(),
        categories: adapter.clone(),
        http: Arc::new(UnavailableOutboundHttp),
        broker_dictionary: adapter.clone(),
        market_store: Arc::new(tokio::sync::Mutex::new(
            SqliteStore::open_in_memory().expect("market store"),
        )),
        profiles: Arc::new(iaam_app::ingest::profile::ProfileCatalogue::bundled()),
        running_syncs: iaam_app::sync::RunningSyncs::default(),
    });
    let (router, _api) = build(ServerState::new(
        services,
        Arc::new(RateLimiter::new(1_000, Duration::from_secs(60))),
    ))
    .expect("build");
    let h = Harness {
        router,
        owner_token: owner_token.to_owned(),
    };

    // Last operation is 2026-12-20, but closing balance assertion covers 2026-12-31.
    let (status, ingest) = send(
        &h,
        Method::POST,
        "/v1/ingest/operations",
        Some(json!({
            "source_label": "synthetic-dec20-asserted",
            "operations": [
                {
                    "account": card.inner(),
                    "type": "deposit",
                    "amount": "100.00",
                    "currency": "RUB",
                    "dates": { "cash_posted": "2026-12-20" },
                    "idempotency_key": "dec20-asserted"
                }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "ingest: {ingest}");

    let (status, status_body) = send(
        &h,
        Method::GET,
        &format!("/v1/contours/{}/periods/2026-12/close", contour.0),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{status_body}");
    assert!(
        status_body["blockers"]["stale_accounts"]
            .as_array()
            .unwrap()
            .is_empty(),
        "ControlAssertion covering Dec 31 must satisfy Gate 2: {status_body}"
    );
    assert_eq!(status_body["can_close"], json!(true));
}
