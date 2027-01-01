//! HTTP integration tests for analytical category splits (ALX-5815, iaam-seeu9).

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::ingest::dedup::IdentityScope;
use iaam_app::ingest::operation::{OperationDates, OperationKind, PARSER_VERSION};
use iaam_app::ingest::{SubmittedOperation, normalize};
use iaam_app::ports::{AccountView, Clock, UnavailableOutboundHttp};
use iaam_app::storage::{SqliteStore, TokenRecord, TokenScope};
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{AccountId, OwnerId, SourceId};
use iaam_core::money::CurrencyCode;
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
    services: Arc<AppServices>,
    owner: OwnerId,
    owner_token: String,
    agent_token: String,
    read_only_token: String,
}

fn harness() -> Harness {
    let store = SqliteStore::open_in_memory().expect("in-memory database");
    let owner = OwnerId::new_random();
    let owner_token = "owner-secret-token";
    let agent_token = "agent-secret-token";
    let read_only_token = "read-only-secret-token";
    for (label, scope, token) in [
        ("owner", TokenScope::Owner, owner_token),
        ("agent", TokenScope::Agent, agent_token),
        ("read-only", TokenScope::ReadOnly, read_only_token),
    ] {
        store
            .insert_token(
                &TokenRecord {
                    id: Uuid::new_v4(),
                    owner,
                    label: label.into(),
                    scope,
                    revoked: false,
                },
                &hash_token(token),
            )
            .expect("token");
    }

    let adapter = Arc::new(SqliteAdapter::new(store));
    let services = Arc::new(AppServices {
        store: adapter.clone(),
        directory: adapter.clone(),
        broker: adapter.clone(),
        tokens: adapter.clone(),
        clock: Arc::new(FixedClock(date!(2026 - 08 - 31))),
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
        services.clone(),
        Arc::new(RateLimiter::new(1_000, Duration::from_secs(60))),
    ))
    .expect("build");

    Harness {
        router,
        services,
        owner,
        owner_token: owner_token.to_owned(),
        agent_token: agent_token.to_owned(),
        read_only_token: read_only_token.to_owned(),
    }
}

async fn call(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(request)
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

fn json_req(method: Method, path: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"));
    match body {
        Some(value) => builder
            .header("content-type", "application/json")
            .body(Body::from(value.to_string()))
            .expect("request"),
        None => builder.body(Body::empty()).expect("request"),
    }
}

async fn append_op(
    h: &Harness,
    account: AccountId,
    kind: OperationKind,
    on: Date,
    source_category: Option<&str>,
) -> Uuid {
    let operation = SubmittedOperation {
        account,
        kind,
        dates: OperationDates {
            trade: Some(on),
            settled: Some(on),
            cash_posted: Some(on),
            paid: None,
        },
        source_time: None,
        idempotency_key: Some(Uuid::new_v4().to_string()),
        source_operation_id: None,
        source_position_id: None,
        source_category: source_category.map(str::to_owned),
        owner_category: None,
        source_code: None,
        source_kind: None,
        description: None,
        counterparty: None,
    };
    let event = normalize(
        &operation,
        &iaam_app::ingest::operation::NormalizationContext {
            owner: h.owner,
            source: SourceId::new_random(),
            parser_version: ParserVersion(PARSER_VERSION.to_owned()),
        },
    )
    .expect("normalize")
    .event;
    let id = event.id.inner();
    h.services
        .store
        .append_events(vec![event], IdentityScope::Source)
        .await
        .expect("append");
    id
}

#[tokio::test]
async fn category_split_http_crud_and_flow_report() {
    let h = harness();
    let card = AccountId::new_random();
    h.services
        .store
        .upsert_account(
            h.owner,
            AccountView {
                id: card,
                title: "Card".into(),
                institution: None,
            },
        )
        .await
        .expect("account");
    let contour = ContourId::new_random();
    let def = ContourDefinition::new(contour, ContourVersion(1), [card]);
    h.services
        .store
        .insert_contour_version(h.owner, def, "Default".into(), vec![card])
        .await
        .expect("contour");

    let (status, group) = call(
        &h.router,
        json_req(
            Method::POST,
            "/v1/category-groups",
            &h.owner_token,
            Some(json!({ "title": "Expenses", "is_income": false })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "group: {group}");
    let group_id = group["id"].as_str().expect("group id");

    let create_cat = |title: &'static str| {
        let router = h.router.clone();
        let token = h.owner_token.clone();
        let group_id = group_id.to_owned();
        async move {
            let (status, body) = call(
                &router,
                json_req(
                    Method::POST,
                    "/v1/categories",
                    &token,
                    Some(json!({ "group": group_id, "title": title })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "cat {title}: {body}");
            body["id"].as_str().expect("category id").to_owned()
        }
    };
    let groceries = create_cat("Продукты").await;
    let electronics = create_cat("Быт и техника").await;
    let marketplace = create_cat("Маркетплейсы").await;

    let (status, _) = call(
        &h.router,
        json_req(
            Method::POST,
            "/v1/category-rules",
            &h.owner_token,
            Some(json!({
                "matcher": { "source_category": "Маркетплейсы" },
                "category": marketplace,
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let cash_out_id = append_op(
        &h,
        card,
        OperationKind::Withdrawal {
            amount_minor: 10_000,
            currency: CurrencyCode::Rub,
        },
        date!(2026 - 08 - 10),
        Some("Маркетплейсы"),
    )
    .await;
    let refund_id = append_op(
        &h,
        card,
        OperationKind::Refund {
            amount_minor: 2_000,
            currency: CurrencyCode::Rub,
        },
        date!(2026 - 08 - 12),
        None,
    )
    .await;
    let income_id = append_op(
        &h,
        card,
        OperationKind::Income {
            gross_minor: 1_001,
            currency: CurrencyCode::Rub,
            instrument: None,
            kind: None,
        },
        date!(2026 - 08 - 15),
        None,
    )
    .await;

    let before_event = h
        .services
        .store
        .load_event(h.owner, iaam_core::ids::EventId(cash_out_id))
        .await
        .expect("load before")
        .expect("exists");

    // GET absent split -> 404
    let (status, _) = call(
        &h.router,
        json_req(
            Method::GET,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.owner_token,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // PUT mismatched total -> 422
    let (status, _) = call(
        &h.router,
        json_req(
            Method::PUT,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.owner_token,
            Some(json!({
                "lines": [
                    { "category": groceries, "amount_minor": 6000 },
                    { "category": electronics, "amount_minor": 3000 }
                ]
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // PUT exact amounts for CashOut -> 200
    let (status, saved) = call(
        &h.router,
        json_req(
            Method::PUT,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.owner_token,
            Some(json!({
                "lines": [
                    { "category": groceries, "amount_minor": 6000 },
                    { "category": electronics, "amount_minor": 4000 }
                ]
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "saved: {saved}");

    // PUT exact amounts for Refund -> 200
    let (status, _) = call(
        &h.router,
        json_req(
            Method::PUT,
            &format!("/v1/events/{refund_id}/category-split"),
            &h.owner_token,
            Some(json!({
                "lines": [
                    { "category": groceries, "amount_minor": 1200 },
                    { "category": electronics, "amount_minor": 800 }
                ]
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // PUT share-based split for Income -> 200 (1001 split 60/40 => 601 / 400)
    let (status, income_saved) = call(
        &h.router,
        json_req(
            Method::PUT,
            &format!("/v1/events/{income_id}/category-split"),
            &h.owner_token,
            Some(json!({
                "shares": [
                    { "category": groceries, "share_bps": 6000 },
                    { "category": electronics, "share_bps": 4000 }
                ]
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "income saved: {income_saved}");
    assert_eq!(income_saved["lines"][0]["amount_minor"], 601);
    assert_eq!(income_saved["lines"][1]["amount_minor"], 400);

    // GET /v1/reports/flow verifies override, closed not_decomposed, and zero residual
    let (status, report) = call(
        &h.router,
        json_req(
            Method::GET,
            &format!(
                "/v1/reports/flow?contour={}&from=2026-08-01&to=2026-08-31",
                contour.0
            ),
            &h.owner_token,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "report: {report}");
    let rub = &report["currencies"][0];
    assert_eq!(rub["not_decomposed"]["count"], 0);
    assert_eq!(rub["residual"], "0.00");
    let cats = rub["went_out_by_category"].as_array().expect("cats");
    assert_eq!(cats.len(), 2, "cats: {cats:?}");
    let sources = rub["earned_by_capital_by_source"]
        .as_array()
        .expect("sources");
    assert_eq!(sources.len(), 2, "sources: {sources:?}");

    // Original event in journal is untouched
    let after_event = h
        .services
        .store
        .load_event(h.owner, iaam_core::ids::EventId(cash_out_id))
        .await
        .expect("load after")
        .expect("exists");
    assert_eq!(before_event, after_event);

    // DELETE removes split
    let (status, _) = call(
        &h.router,
        json_req(
            Method::DELETE,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.owner_token,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(
        &h.router,
        json_req(
            Method::GET,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.owner_token,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn category_split_agent_cycle_and_permission_boundaries() {
    let h = harness();
    let card = AccountId::new_random();
    h.services
        .store
        .upsert_account(
            h.owner,
            AccountView {
                id: card,
                title: "Card".into(),
                institution: None,
            },
        )
        .await
        .expect("account");
    let contour = ContourId::new_random();
    let def = ContourDefinition::new(contour, ContourVersion(1), [card]);
    h.services
        .store
        .insert_contour_version(h.owner, def, "Default".into(), vec![card])
        .await
        .expect("contour");

    let (status, group) = call(
        &h.router,
        json_req(
            Method::POST,
            "/v1/category-groups",
            &h.owner_token,
            Some(json!({ "title": "Expenses", "is_income": false })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "group: {group}");
    let group_id = group["id"].as_str().expect("group id");

    let create_cat = |title: &'static str| {
        let router = h.router.clone();
        let token = h.owner_token.clone();
        let group_id = group_id.to_owned();
        async move {
            let (status, body) = call(
                &router,
                json_req(
                    Method::POST,
                    "/v1/categories",
                    &token,
                    Some(json!({ "group": group_id, "title": title })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "cat {title}: {body}");
            body["id"].as_str().expect("category id").to_owned()
        }
    };
    let groceries = create_cat("Продукты").await;
    let electronics = create_cat("Быт и техника").await;

    let cash_out_id = append_op(
        &h,
        card,
        OperationKind::Withdrawal {
            amount_minor: 10_000,
            currency: CurrencyCode::Rub,
        },
        date!(2026 - 08 - 10),
        None,
    )
    .await;

    let before_event = h
        .services
        .store
        .load_event(h.owner, iaam_core::ids::EventId(cash_out_id))
        .await
        .expect("load before")
        .expect("exists");

    // Read-only token cannot PUT or DELETE a category split.
    let (status, _) = call(
        &h.router,
        json_req(
            Method::PUT,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.read_only_token,
            Some(json!({
                "lines": [
                    { "category": groceries, "amount_minor": 6000 },
                    { "category": electronics, "amount_minor": 4000 }
                ]
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &h.router,
        json_req(
            Method::DELETE,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.read_only_token,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Agent completes the full reversible cycle: PUT -> GET -> /v1/reports/flow -> DELETE.
    let (status, saved) = call(
        &h.router,
        json_req(
            Method::PUT,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.agent_token,
            Some(json!({
                "lines": [
                    { "category": groceries, "amount_minor": 6000 },
                    { "category": electronics, "amount_minor": 4000 }
                ]
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "agent put: {saved}");

    let (status, fetched) = call(
        &h.router,
        json_req(
            Method::GET,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.agent_token,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "agent get: {fetched}");
    assert_eq!(fetched["lines"].as_array().expect("lines").len(), 2);

    let (status, report) = call(
        &h.router,
        json_req(
            Method::GET,
            &format!(
                "/v1/reports/flow?contour={}&from=2026-08-01&to=2026-08-31",
                contour.0
            ),
            &h.agent_token,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "agent flow report: {report}");
    let rub = &report["currencies"][0];
    assert_eq!(rub["not_decomposed"]["count"], 0);
    assert_eq!(rub["residual"], "0.00");
    assert_eq!(
        rub["went_out_by_category"]
            .as_array()
            .expect("went_out_by_category")
            .len(),
        2
    );

    let (status, _) = call(
        &h.router,
        json_req(
            Method::DELETE,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.agent_token,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _) = call(
        &h.router,
        json_req(
            Method::GET,
            &format!("/v1/events/{cash_out_id}/category-split"),
            &h.agent_token,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Underlying journal event is untouched by the agent cycle.
    let after_event = h
        .services
        .store
        .load_event(h.owner, iaam_core::ids::EventId(cash_out_id))
        .await
        .expect("load after")
        .expect("exists");
    assert_eq!(before_event, after_event);

    // Owner-only delete operations remain forbidden for agent tokens.
    let (status, _) = call(
        &h.router,
        json_req(
            Method::DELETE,
            &format!("/v1/categories/{groceries}"),
            &h.agent_token,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
