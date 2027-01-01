//! A bond's market sync reads the evidence its price is quoted against.
//!
//! The price of a bond is a percentage of a principal that only the payment
//! schedule and the issue terms name, and its money value includes the coupon
//! accrued by the report date. This test runs the standard market sync against
//! a fully synthetic issue and reads both reports back: the assets snapshot
//! carries the money value, and the returns report values the same holding on
//! its remaining face without counting the accrued coupon twice.

use std::sync::Arc;

use async_trait::async_trait;
use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::ports::{
    AccountView, Clock, CustodyUpsert, InstrumentUpsert, OutboundHttp, OutboundResponse, Principal,
    Scope,
};
use iaam_app::scenarios::reports::{HeldScope, ReturnsQuery, asset_snapshot, returns};
use iaam_app::sync::{MarketSource, MarketSyncRequest, sync_market};
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::custody::CustodyOrigin;
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{AccountId, CustodyId, InstrumentId, OwnerId, SourceId};
use iaam_core::instrument::{CurrencyRoles, InstrumentKind};
use iaam_core::money::CurrencyCode;
use iaam_core::numeric::decimal::Dec;
use iaam_core::valuation::{FxSource, FxTable};
use iaam_http::HttpRequest;
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::operation::{OperationDates, OperationKind, PARSER_VERSION};
use iaam_ingest::{SubmittedOperation, normalize};
use iaam_store::SqliteStore;
use iaam_store::market::{Coverage, FixturePublication, FxRow, RunOutcome, SeriesKey};
use rust_decimal::Decimal;
use time::macros::date;
use time::{Date, Duration, OffsetDateTime};
use uuid::Uuid;

/// The issue these fixtures describe. Fictional from end to end: no owner's
/// data and no real security.
const SECID: &str = "SU0000TEST01";

/// One trading day, quoted as a percentage of the remaining face value.
///
/// `ACCINT` is what the exchange stated; the assets snapshot computes the
/// accrued coupon from the schedule instead, and the two are deliberately not
/// assumed equal.
const HISTORY: &str = r#"{
  "history": {
    "columns": ["BOARDID", "TRADEDATE", "CLOSE", "CURRENCYID", "TRADINGSESSION",
                "ACCINT", "FACEUNIT"],
    "data": [["TQOB", "2026-08-26", 53.199, "SUR", 3, 2.09, "SUR"]]
  }
}"#;

/// Two coupon periods and two principal returns.
///
/// The closed chain, the tail meeting the last return, and shares summing to
/// 100% are the three structural invariants of the MOEX profile: the schedule
/// validates, so the issue may be valued. The first return falls before the
/// report date, so the remaining face is 500 rather than 1000.
const BONDIZATION: &str = r#"{
  "amortizations": {
    "columns": ["isin", "amortdate", "facevalue", "initialfacevalue", "faceunit",
                "valueprc", "value", "data_source", "secid", "primary_boardid"],
    "data": [
      ["RU000TEST0001", "2026-08-15", 1000, 1000, "RUB", 50, 500, "amortization",
       "SU0000TEST01", "TQOB"],
      ["RU000TEST0001", "2027-02-15", 1000, 1000, "RUB", 50, 500, "amortization",
       "SU0000TEST01", "TQOB"]
    ]
  },
  "coupons": {
    "columns": ["isin", "coupondate", "recorddate", "startdate", "value",
                "valueprc", "faceunit", "secid", "primary_boardid"],
    "data": [
      ["RU000TEST0001", "2026-08-15", "2026-08-13", "2026-02-15", 35, 7, "RUB",
       "SU0000TEST01", "TQOB"],
      ["RU000TEST0001", "2027-02-15", "2027-02-13", "2026-08-15", 35, 7, "RUB",
       "SU0000TEST01", "TQOB"]
    ]
  },
  "offers": {
    "columns": ["offerdate", "offertype"],
    "data": []
  }
}"#;

/// The issue terms: the initial face value and the source's own currency code.
///
/// `SUR` is the exchange's code for the rouble; only the seeded dictionary
/// turns it into money.
const DESCRIPTION: &str = r#"{
  "description": {
    "columns": ["name", "value", "type"],
    "data": [
      ["SECID", "SU0000TEST01", "string"],
      ["ISIN", "RU000TEST0001", "string"],
      ["MATDATE", "2027-02-15", "date"],
      ["INITIALFACEVALUE", "1000", "number"],
      ["FACEUNIT", "SUR", "string"],
      ["HASDEFAULT", "0", "boolean"],
      ["HASTECHNICALDEFAULT", "0", "boolean"]
    ]
  }
}"#;

/// What the exchange answers beyond the result set: every block empty, which
/// is the only way the shared offset says the schedule ended.
const EMPTY_BONDIZATION: &str = r#"{
  "amortizations": {
    "columns": ["amortdate", "valueprc", "data_source"],
    "data": []
  },
  "coupons": {
    "columns": ["coupondate", "startdate", "value", "valueprc", "faceunit"],
    "data": []
  },
  "offers": {
    "columns": ["offerdate", "offertype"],
    "data": []
  }
}"#;

struct BondSource;

#[async_trait]
impl OutboundHttp for BondSource {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        let url = request.url();
        let body = if url.contains("/bondization.json") {
            if url.contains("start=0") {
                BONDIZATION
            } else {
                EMPTY_BONDIZATION
            }
        } else if url.contains("iss.only=description") {
            DESCRIPTION
        } else if url.contains("/history/engines/stock/markets/bonds/boards/TQOB/securities/") {
            HISTORY
        } else {
            panic!("unexpected request: {url}");
        };
        Ok(OutboundResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            raw_hash: format!("{:064x}", body.len()),
        })
    }
}

struct FixedClock(Date);

impl Clock for FixedClock {
    fn today(&self) -> Date {
        self.0
    }
}

fn dec(text: &str) -> Dec {
    Dec::new(Decimal::from_str_exact(text).expect("decimal literal"))
}

fn principal(owner: OwnerId) -> Principal {
    Principal {
        token_id: Uuid::new_v4(),
        owner,
        scope: Scope::Owner,
    }
}

/// Everything one run needs: a file-backed store (report reads use a second
/// connection), one bond position, and the fixtures as the only source.
async fn services(path: &std::path::Path) -> AppServices {
    let mut store = SqliteStore::open(path).expect("market writer");
    // The same seed the instance applies when it opens a database: without it
    // no source code is a rouble, and no schedule is accepted.
    iaam_app::adapters::sqlite::refresh_market_source_codes(&mut store).expect("dictionary seeded");
    let market_store = SqliteStore::open_existing(path).expect("market reader");
    let adapter = Arc::new(SqliteAdapter::new(store));
    let mut services = AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock(date!(2026 - 08 - 26))),
    );
    services.http = Arc::new(BondSource);
    services.market_store = Arc::new(tokio::sync::Mutex::new(market_store));
    services
}

async fn seed_position(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
    custody: CustodyId,
    instrument: InstrumentId,
    quantity: &str,
) {
    let operation = SubmittedOperation {
        account,
        kind: OperationKind::OpeningPosition {
            instrument,
            custody: Some(custody),
            quantity: dec(quantity),
            cost_basis_minor: None,
            currency: CurrencyCode::Rub,
            assertions: None,
        },
        dates: OperationDates {
            trade: Some(date!(2026 - 08 - 01)),
            settled: Some(date!(2026 - 08 - 01)),
            cash_posted: Some(date!(2026 - 08 - 01)),
            paid: None,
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
    };
    let event = normalize(
        &operation,
        &iaam_ingest::operation::NormalizationContext {
            owner,
            source: SourceId::new_random(),
            parser_version: ParserVersion(PARSER_VERSION.to_owned()),
        },
    )
    .unwrap_or_else(|error| panic!("normalize position: {error:?}"))
    .event;
    services
        .store
        .append_events(vec![event], IdentityScope::Source)
        .await
        .expect("position appended");
}

struct Fixture {
    owner: OwnerId,
    instrument: InstrumentId,
    contour: ContourDefinition,
    services: AppServices,
    path: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let mut file = self.path.clone().into_os_string();
            file.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(file));
        }
    }
}

async fn fixture() -> Fixture {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let path = std::env::temp_dir().join(format!("iaam-bond-valuation-{}.db", Uuid::new_v4()));
    let services = services(&path).await;
    services
        .directory
        .record_custody_place(
            owner,
            CustodyUpsert {
                id: custody,
                title: "Main Custody".to_owned(),
                institution: None,
                origin: CustodyOrigin::Declared,
            },
        )
        .await
        .expect("custody place");
    services
        .store
        .upsert_account(
            owner,
            AccountView {
                id: account,
                title: "broker".to_owned(),
                institution: None,
            },
        )
        .await
        .expect("account");
    let contour = ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [account]);
    services
        .store
        .insert_contour_version(owner, contour.clone(), "bond".to_owned(), vec![account])
        .await
        .expect("contour");
    services
        .directory
        .record_instrument(InstrumentUpsert {
            id: instrument,
            kind: Some(InstrumentKind::Bond),
            symbol: SECID.to_owned(),
            title: "Test bond".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
        })
        .await
        .expect("instrument");
    seed_position(&services, owner, account, custody, instrument, "10").await;
    Fixture {
        owner,
        instrument,
        contour,
        services,
        path,
    }
}

fn sync_request(instrument: InstrumentId) -> MarketSyncRequest {
    MarketSyncRequest {
        source: MarketSource::Moex {
            engine: "stock".to_owned(),
            market: "bonds".to_owned(),
            board: "TQOB".to_owned(),
            secid: SECID.to_owned(),
            instrument,
        },
        from: date!(2026 - 08 - 26),
        to: date!(2026 - 08 - 26),
    }
}

fn returns_query(contour: &ContourDefinition) -> ReturnsQuery {
    ReturnsQuery {
        contour: contour.id(),
        contour_version: Some(contour.version()),
        as_of: Some(date!(2026 - 08 - 26)),
        report_currency: CurrencyCode::Rub,
        fx: FxTable::new(FxSource::OwnerSupplied),
        lot_rule: iaam_core::rules::LotRuleVersion(1),
        held: HeldScope::None,
    }
}

#[tokio::test]
async fn one_market_sync_makes_a_bond_worth_money_in_assets_and_returns() {
    let fixture = fixture().await;
    let result = sync_market(
        fixture.services.store.as_ref(),
        fixture.services.http.as_ref(),
        sync_request(fixture.instrument),
    )
    .await
    .expect("market sync");
    assert!(result.published(), "{result:?}");

    let assets = asset_snapshot(
        &fixture.services,
        &principal(fixture.owner),
        fixture.contour.id(),
        Some(fixture.contour.version()),
        date!(2026 - 08 - 26),
        &HeldScope::None,
    )
    .await
    .expect("assets")
    .snapshot;
    let holding = assets
        .positions
        .holdings
        .iter()
        .find(|holding| holding.instrument == fixture.instrument)
        .expect("the bond is in the snapshot");
    // 53.199% of the remaining 500 = 265.995, plus the coupon accrued over
    // 11 of the period's 184 days (35 × 11/184 = 2.09), for 10 bonds.
    let expected = iaam_core::money::CalcMoney::new(dec("2680.85"), CurrencyCode::Rub);
    assert_eq!(
        holding.value,
        Some(expected),
        "the bond is worth money, principal plus accrued coupon: {holding:?}"
    );
    assert_eq!(assets.positions.totals, vec![expected]);
    assert_eq!(assets.total, vec![expected]);

    let report = returns(
        &fixture.services,
        &principal(fixture.owner),
        &returns_query(&fixture.contour),
    )
    .await
    .expect("returns")
    .report;
    assert_eq!(
        report.data_quality.position_coverage.evaluated_positions, 1,
        "the bond is valued: {:?}",
        report.data_quality.position_coverage
    );
    // The returns contract keeps `terminal_value` on the clean price: the
    // accrued coupon is a separate, realizable-only field, never added here.
    assert_eq!(
        report.terminal_value.value(),
        Some(&dec("2659.95")),
        "terminal value is the clean price on the remaining face: {:?}",
        report.terminal_value
    );
    // The accrued coupon lives in its own field and is never folded into the
    // terminal value. A closing price is indicative, not an exit price, so the
    // field states why it is not realizable instead of naming a figure a sale
    // could not produce — and the terminal value above stays clean.
    assert!(
        matches!(
            report
                .liquidation_value_before_exit_costs_and_tax
                .accrued_interest_payable_on_termination,
            iaam_core::returns::Computed::NotComputable {
                reason: iaam_core::returns::NotComputable::ExitNotExecutable
            }
        ),
        "the separate accrued-interest field survives with its own reason: {:?}",
        report.liquidation_value_before_exit_costs_and_tax
    );
}

/// The same issue, but the source's last page lost its final coupon. The
/// period chain closes early and no longer meets the last principal return —
/// exactly the truncation the structural profile exists to catch.
const TRUNCATED_BONDIZATION: &str = r#"{
  "amortizations": {
    "columns": ["isin", "amortdate", "facevalue", "initialfacevalue", "faceunit",
                "valueprc", "value", "data_source", "secid", "primary_boardid"],
    "data": [
      ["RU000TEST0001", "2026-08-15", 1000, 1000, "RUB", 50, 500, "amortization",
       "SU0000TEST01", "TQOB"],
      ["RU000TEST0001", "2027-02-15", 1000, 1000, "RUB", 50, 500, "amortization",
       "SU0000TEST01", "TQOB"]
    ]
  },
  "coupons": {
    "columns": ["isin", "coupondate", "recorddate", "startdate", "value",
                "valueprc", "faceunit", "secid", "primary_boardid"],
    "data": [
      ["RU000TEST0001", "2026-08-15", "2026-08-13", "2026-02-15", 35, 7, "RUB",
       "SU0000TEST01", "TQOB"]
    ]
  },
  "offers": {
    "columns": ["offerdate", "offertype"],
    "data": []
  }
}"#;

struct TruncatedSource;

#[async_trait]
impl OutboundHttp for TruncatedSource {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        let url = request.url();
        let body = if url.contains("/bondization.json") {
            if url.contains("start=0") {
                TRUNCATED_BONDIZATION
            } else {
                EMPTY_BONDIZATION
            }
        } else if url.contains("iss.only=description") {
            DESCRIPTION
        } else {
            HISTORY
        };
        Ok(OutboundResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            raw_hash: format!("{:064x}", body.len()),
        })
    }
}

#[tokio::test]
async fn an_incomplete_schedule_is_evidence_and_does_not_withhold_the_prices() {
    let fixture = fixture().await;
    let result = sync_market(
        fixture.services.store.as_ref(),
        &TruncatedSource,
        sync_request(fixture.instrument),
    )
    .await
    .expect("market sync");
    assert!(
        result.published(),
        "a truncated schedule does not block valid prices: {result:?}"
    );

    let store = fixture.services.market_store.lock().await;
    let prices: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM price_observations", [], |row| {
            row.get(0)
        })
        .expect("price count");
    assert!(prices > 0, "the price the source answered for is published");
    let snapshots: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM schedule_snapshots", [], |row| {
            row.get(0)
        })
        .expect("snapshot count");
    assert_eq!(snapshots, 1, "the truncated schedule is kept as evidence");
    let validated: i64 = store
        .connection()
        .query_row(
            "SELECT structurally_validated FROM schedule_completeness LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("completeness verdict");
    assert_eq!(validated, 0, "and is not usable for calculation");
    drop(store);

    let assets = asset_snapshot(
        &fixture.services,
        &principal(fixture.owner),
        fixture.contour.id(),
        Some(fixture.contour.version()),
        date!(2026 - 08 - 26),
        &HeldScope::None,
    )
    .await
    .expect("assets")
    .snapshot;
    let holding = assets
        .positions
        .holdings
        .iter()
        .find(|holding| holding.instrument == fixture.instrument)
        .expect("the bond is in the snapshot");
    assert_eq!(
        holding.value, None,
        "no principal is invented for a schedule that does not prove one: {holding:?}"
    );
    assert!(assets.positions.totals.is_empty());
    assert!(assets.total.is_empty());
}

/// The same issue, with two codes this build's dictionary has never seen: an
/// offer wording the exchange may change (the seed itself says so) and a face
/// currency with no row. Both parse fine; only the translation refuses.
const UNKNOWN_CODES_BONDIZATION: &str = r#"{
  "amortizations": {
    "columns": ["isin", "amortdate", "facevalue", "initialfacevalue", "faceunit",
                "valueprc", "value", "data_source", "secid", "primary_boardid"],
    "data": [
      ["RU000TEST0001", "2026-08-15", 1000, 1000, "RUB", 50, 500, "amortization",
       "SU0000TEST01", "TQOB"],
      ["RU000TEST0001", "2027-02-15", 1000, 1000, "RUB", 50, 500, "amortization",
       "SU0000TEST01", "TQOB"]
    ]
  },
  "coupons": {
    "columns": ["isin", "coupondate", "recorddate", "startdate", "value",
                "valueprc", "faceunit", "secid", "primary_boardid"],
    "data": [
      ["RU000TEST0001", "2026-08-15", "2026-08-13", "2026-02-15", 35, 7, "RUB",
       "SU0000TEST01", "TQOB"],
      ["RU000TEST0001", "2027-02-15", "2027-02-13", "2026-08-15", 35, 7, "RUB",
       "SU0000TEST01", "TQOB"]
    ]
  },
  "offers": {
    "columns": ["offerdate", "offertype"],
    "data": [["2026-12-20", "Досрочное погашение"]]
  }
}"#;

/// `CNY` is not in the seeded currency dictionary.
const UNKNOWN_CURRENCY_DESCRIPTION: &str = r#"{
  "description": {
    "columns": ["name", "value", "type"],
    "data": [
      ["SECID", "SU0000TEST01", "string"],
      ["ISIN", "RU000TEST0001", "string"],
      ["MATDATE", "2027-02-15", "date"],
      ["INITIALFACEVALUE", "1000", "number"],
      ["FACEUNIT", "CNY", "string"],
      ["HASDEFAULT", "0", "boolean"],
      ["HASTECHNICALDEFAULT", "0", "boolean"]
    ]
  }
}"#;

struct UnknownCodesSource;

#[async_trait]
impl OutboundHttp for UnknownCodesSource {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        let url = request.url();
        let body = if url.contains("/bondization.json") {
            if url.contains("start=0") {
                UNKNOWN_CODES_BONDIZATION
            } else {
                EMPTY_BONDIZATION
            }
        } else if url.contains("iss.only=description") {
            UNKNOWN_CURRENCY_DESCRIPTION
        } else {
            HISTORY
        };
        Ok(OutboundResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            raw_hash: format!("{:064x}", body.len()),
        })
    }
}

/// A code the dictionary cannot translate unvalues the issue; it never
/// withholds the prices and never writes the unknown code.
///
/// The publication is one transaction, so the failure had to be narrowed
/// there: an `Invalid` translation skips only its own evidence, while a store
/// failure still rolls everything back. Before this, a corporate issue whose
/// offer wording the exchange changed — or one stating its face in a currency
/// the dictionary lacks — made the whole sync answer `400` and published
/// nothing.
#[tokio::test]
async fn an_unknown_source_code_skips_only_its_own_evidence_and_keeps_the_prices() {
    let fixture = fixture().await;
    let result = sync_market(
        fixture.services.store.as_ref(),
        &UnknownCodesSource,
        sync_request(fixture.instrument),
    )
    .await
    .expect("an untranslated code is not a reason to fail the run");
    assert!(
        result.published(),
        "the prices the source answered for are published: {result:?}"
    );

    let store = fixture.services.market_store.lock().await;
    let prices: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM price_observations", [], |row| {
            row.get(0)
        })
        .expect("price count");
    assert!(prices > 0, "the price observations are published");
    let snapshots: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM schedule_snapshots", [], |row| {
            row.get(0)
        })
        .expect("snapshot count");
    assert_eq!(
        snapshots, 0,
        "a schedule with an untranslated code is not written"
    );
    let terms: i64 = store
        .connection()
        .query_row("SELECT COUNT(*) FROM issue_terms", [], |row| row.get(0))
        .expect("terms count");
    assert_eq!(
        terms, 0,
        "terms with an untranslated currency are not written"
    );
    drop(store);

    let assets = asset_snapshot(
        &fixture.services,
        &principal(fixture.owner),
        fixture.contour.id(),
        Some(fixture.contour.version()),
        date!(2026 - 08 - 26),
        &HeldScope::None,
    )
    .await
    .expect("assets")
    .snapshot;
    let holding = assets
        .positions
        .holdings
        .iter()
        .find(|holding| holding.instrument == fixture.instrument)
        .expect("the bond is in the snapshot");
    assert!(
        matches!(
            holding.price,
            iaam_core::valuation::PriceDecision::Selected(_)
        ),
        "the price is there; what is missing is the principal: {holding:?}"
    );
    assert_eq!(
        holding.value, None,
        "no principal is invented from a code the dictionary cannot read: {holding:?}"
    );
    assert!(assets.positions.totals.is_empty());
    assert!(assets.total.is_empty());
}

#[tokio::test]
async fn indexed_bond_sync_values_assets_and_returns_without_schedule_missing() {
    let today = time::OffsetDateTime::now_utc().date();
    let period_start = today - time::Duration::days(90);
    let coupon_1 = today + time::Duration::days(90);
    let maturity = today + time::Duration::days(270);
    let opening_date = today - time::Duration::days(30);

    let history = format!(
        r#"{{
          "history": {{
            "columns": ["BOARDID", "TRADEDATE", "CLOSE", "CURRENCYID", "TRADINGSESSION", "ACCINT", "FACEUNIT"],
            "data": [["TQOB", "{today}", 93.057, "SUR", 3, 11.06, "SUR"]]
          }}
        }}"#
    );
    let bondization = format!(
        r#"{{
          "amortizations": {{
            "columns": ["isin", "amortdate", "facevalue", "initialfacevalue", "faceunit",
                        "valueprc", "value", "data_source", "secid", "primary_boardid"],
            "data": [
              ["RU000TESTIN01", "{maturity}", 1784.9, 1000, "RUB", 178.49, 1784.9, "maturity",
               "SU52002TEST1", "TQOB"]
            ]
          }},
          "coupons": {{
            "columns": ["isin", "coupondate", "recorddate", "startdate", "value",
                        "valueprc", "faceunit", "secid", "primary_boardid"],
            "data": [
              ["RU000TESTIN01", "{coupon_1}", "{coupon_1}", "{period_start}", 22.13, 2.5, "RUB",
               "SU52002TEST1", "TQOB"],
              ["RU000TESTIN01", "{maturity}", "{maturity}", "{coupon_1}", 22.13, 2.5, "RUB",
               "SU52002TEST1", "TQOB"]
            ]
          }},
          "offers": {{
            "columns": ["offerdate", "offertype"],
            "data": []
          }}
        }}"#
    );
    let description = format!(
        r#"{{
          "description": {{
            "columns": ["name", "value", "type"],
            "data": [
              ["SECID", "SU52002TEST1", "string"],
              ["ISIN", "RU000TESTIN01", "string"],
              ["MATDATE", "{maturity}", "date"],
              ["INITIALFACEVALUE", "1000", "number"],
              ["FACEVALUE", "1784.9", "number"],
              ["FACEVALUE_TYPE", "Индексированный", "string"],
              ["FACEUNIT", "SUR", "string"],
              ["COUPONFREQUENCY", "2", "number"],
              ["HASDEFAULT", "0", "boolean"],
              ["HASTECHNICALDEFAULT", "0", "boolean"]
            ]
          }}
        }}"#
    );

    struct IndexedBondSource {
        history: String,
        bondization: String,
        description: String,
    }

    #[async_trait]
    impl OutboundHttp for IndexedBondSource {
        async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
            let url = request.url();
            let body = if url.contains("/bondization.json") {
                if url.contains("start=0") {
                    self.bondization.as_str()
                } else {
                    EMPTY_BONDIZATION
                }
            } else if url.contains("iss.only=description") {
                self.description.as_str()
            } else if url.contains("/history/engines/stock/markets/bonds/boards/TQOB/securities/") {
                self.history.as_str()
            } else {
                panic!("unexpected request: {url}");
            };
            Ok(OutboundResponse {
                status: 200,
                body: body.as_bytes().to_vec(),
                raw_hash: format!("{:064x}", body.len()),
            })
        }
    }

    let path = std::env::temp_dir().join(format!("iaam-indexed-bond-{}.db", Uuid::new_v4()));
    let mut store = SqliteStore::open(&path).expect("market writer");
    iaam_app::adapters::sqlite::refresh_market_source_codes(&mut store).expect("dictionary seeded");
    let market_store = SqliteStore::open_existing(&path).expect("market reader");
    let adapter = Arc::new(SqliteAdapter::new(store));
    let mut services = AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock(today)),
    );
    services.http = Arc::new(IndexedBondSource {
        history,
        bondization,
        description,
    });
    services.market_store = Arc::new(tokio::sync::Mutex::new(market_store));

    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let custody = CustodyId::new_random();
    let instrument = InstrumentId::new_random();
    services
        .directory
        .record_custody_place(
            owner,
            CustodyUpsert {
                id: custody,
                title: "Depo".to_owned(),
                institution: None,
                origin: CustodyOrigin::Declared,
            },
        )
        .await
        .expect("custody");
    services
        .store
        .upsert_account(
            owner,
            AccountView {
                id: account,
                title: "Broker".to_owned(),
                institution: Some("Broker".to_owned()),
            },
        )
        .await
        .expect("account");
    let contour = ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [account]);
    services
        .store
        .insert_contour_version(owner, contour.clone(), "Main".to_owned(), vec![account])
        .await
        .expect("contour");
    services
        .directory
        .record_instrument(InstrumentUpsert {
            id: instrument,
            kind: Some(InstrumentKind::Bond),
            symbol: "SU52002TEST1".to_owned(),
            title: "OFZ-IN Test".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
        })
        .await
        .expect("instrument");

    let fixture = Fixture {
        owner,
        instrument,
        contour,
        services,
        path,
    };

    let operation = SubmittedOperation {
        account,
        kind: OperationKind::OpeningPosition {
            instrument,
            custody: Some(custody),
            quantity: dec("10"),
            cost_basis_minor: None,
            currency: CurrencyCode::Rub,
            assertions: None,
        },
        dates: OperationDates {
            trade: Some(opening_date),
            settled: Some(opening_date),
            cash_posted: Some(opening_date),
            paid: None,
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
    };
    let event = normalize(
        &operation,
        &iaam_ingest::operation::NormalizationContext {
            owner,
            source: SourceId::new_random(),
            parser_version: ParserVersion(PARSER_VERSION.to_owned()),
        },
    )
    .expect("normalize")
    .event;
    fixture
        .services
        .store
        .append_events(vec![event], IdentityScope::Source)
        .await
        .expect("append");

    let sync_result = sync_market(
        fixture.services.store.as_ref(),
        fixture.services.http.as_ref(),
        MarketSyncRequest {
            source: MarketSource::Moex {
                instrument: fixture.instrument,
                engine: "stock".into(),
                market: "bonds".into(),
                board: "TQOB".into(),
                secid: "SU52002TEST1".into(),
            },
            from: today,
            to: today,
        },
    )
    .await
    .expect("sync indexed bond");
    assert!(sync_result.published(), "{sync_result:?}");

    let assets = asset_snapshot(
        &fixture.services,
        &principal(fixture.owner),
        fixture.contour.id(),
        Some(fixture.contour.version()),
        today,
        &HeldScope::None,
    )
    .await
    .expect("assets")
    .snapshot;
    let holding = assets
        .positions
        .holdings
        .iter()
        .find(|holding| holding.instrument == fixture.instrument)
        .expect("indexed bond holding");
    let value = holding
        .value
        .expect("indexed bond must be valued in assets");
    // 10 * (93.057% * 1784.9 + accrued) > 16_600 RUB
    assert!(
        value.value().inner() > Decimal::from(16_600),
        "expected indexed valuation > 16600 RUB, got {:?}",
        value
    );
    assert_eq!(assets.positions.totals, vec![value]);
    assert_eq!(assets.total, vec![value]);

    let report = returns(
        &fixture.services,
        &principal(fixture.owner),
        &ReturnsQuery {
            contour: fixture.contour.id(),
            contour_version: Some(fixture.contour.version()),
            as_of: Some(today),
            report_currency: CurrencyCode::Rub,
            fx: FxTable::new(FxSource::OwnerSupplied),
            lot_rule: iaam_core::rules::LotRuleVersion(1),
            held: HeldScope::None,
        },
    )
    .await
    .expect("returns")
    .report;
    assert!(
        report.terminal_value.value().is_some(),
        "indexed bond terminal_value must be computable without schedule_missing: {:?}",
        report.terminal_value
    );
    assert_eq!(report.bond_metrics.len(), 1);
    assert_eq!(
        report.bond_metrics[0].scenarios[0].prospective.metrics,
        iaam_core::returns::Computed::NotComputable {
            reason: iaam_core::returns::NotComputable::PrincipalUnknown {
                cause: iaam_core::returns::PrincipalUnknownReason::IndexedFaceValueToMaturity,
            },
        },
        "indexed bond future redemption is still indexed, so prospective YTM must not treat today's indexed principal as fixed"
    );
}

/// A substituted USD bond's market data, synthetic end to end. The face and
/// coupons are in USD; TQCB settles and states ACCINT in roubles while TQOD
/// settles and states it in dollars.
const USD_DESCRIPTION: &str = r#"{
  "description": {
    "columns": ["name", "value", "type"],
    "data": [
      ["SECID", "SU0000TEST01", "string"],
      ["ISIN", "RU000TEST0001", "string"],
      ["MATDATE", "2026-12-24", "date"],
      ["INITIALFACEVALUE", "1000", "number"],
      ["FACEVALUE", "1000", "number"],
      ["FACEVALUE_TYPE", "Фиксированный", "string"],
      ["FACEUNIT", "USD", "string"],
      ["COUPONFREQUENCY", "2", "number"],
      ["HASDEFAULT", "0", "boolean"],
      ["HASTECHNICALDEFAULT", "0", "boolean"]
    ]
  }
}"#;

const USD_BONDIZATION: &str = r#"{
  "amortizations": {
    "columns": ["isin", "amortdate", "facevalue", "initialfacevalue", "faceunit",
                "valueprc", "value", "data_source", "secid", "primary_boardid"],
    "data": [
      ["RU000TEST0001", "2026-12-24", 1000, 1000, "USD", 100, 1000, "maturity",
       "SU0000TEST01", "TQCB"]
    ]
  },
  "coupons": {
    "columns": ["isin", "coupondate", "recorddate", "startdate", "value",
                "valueprc", "faceunit", "secid", "primary_boardid"],
    "data": [
      ["RU000TEST0001", "2026-06-24", "2026-06-22", "2025-12-24", 63.75, 6.375, "USD",
       "SU0000TEST01", "TQCB"],
      ["RU000TEST0001", "2026-12-24", "2026-12-22", "2026-06-24", 63.75, 6.375, "USD",
       "SU0000TEST01", "TQCB"]
    ]
  },
  "offers": {
    "columns": ["offerdate", "offertype"],
    "data": []
  }
}"#;

const USD_HISTORY_TQCB: &str = r#"{
  "history": {
    "columns": ["BOARDID", "TRADEDATE", "CLOSE", "CURRENCYID", "TRADINGSESSION",
                "ACCINT", "FACEUNIT"],
    "data": [["TQCB", "2026-12-18", 107.3732, "SUR", 3, 5260.423232, "USD"]]
  }
}"#;

const USD_HISTORY_TQOD: &str = r#"{
  "history": {
    "columns": ["BOARDID", "TRADEDATE", "CLOSE", "CURRENCYID", "TRADINGSESSION",
                "ACCINT", "FACEUNIT"],
    "data": [["TQOD", "2026-12-18", 107.3732, "USD", 3, 63.04, "USD"]]
  }
}"#;

struct UsdBondSource;

#[async_trait]
impl OutboundHttp for UsdBondSource {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        let url = request.url();
        let body = if url.contains("/bondization.json") {
            if url.contains("start=0") {
                USD_BONDIZATION
            } else {
                EMPTY_BONDIZATION
            }
        } else if url.contains("iss.only=description") {
            USD_DESCRIPTION
        } else if url.contains("/boards/TQCB/securities/") {
            USD_HISTORY_TQCB
        } else if url.contains("/boards/TQOD/securities/") {
            USD_HISTORY_TQOD
        } else {
            panic!("unexpected request: {url}");
        };
        Ok(OutboundResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            raw_hash: format!("{:064x}", body.len()),
        })
    }
}

/// The same portfolio the bug report described before the fix: the catalogue
/// row was registered by a broker as all-rouble, two bonds are held, and the
/// official USD rate is published for the report date.
async fn usd_fixture() -> Fixture {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let as_of = date!(2026 - 12 - 18);
    let path = std::env::temp_dir().join(format!("iaam-usd-bond-valuation-{}.db", Uuid::new_v4()));
    let services = services(&path).await;
    services
        .directory
        .record_custody_place(
            owner,
            CustodyUpsert {
                id: custody,
                title: "Main Custody".to_owned(),
                institution: None,
                origin: CustodyOrigin::Declared,
            },
        )
        .await
        .expect("custody place");
    services
        .store
        .upsert_account(
            owner,
            AccountView {
                id: account,
                title: "broker".to_owned(),
                institution: None,
            },
        )
        .await
        .expect("account");
    let contour = ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [account]);
    services
        .store
        .insert_contour_version(owner, contour.clone(), "bond".to_owned(), vec![account])
        .await
        .expect("contour");
    services
        .directory
        .record_instrument(InstrumentUpsert {
            id: instrument,
            kind: Some(InstrumentKind::Bond),
            symbol: SECID.to_owned(),
            title: "Substituted USD bond".to_owned(),
            // What broker registration used to record: settlement currency
            // copied into all three roles.
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
        })
        .await
        .expect("instrument");
    seed_position(&services, owner, account, custody, instrument, "2").await;
    {
        let mut store = services.market_store.lock().await;
        let run = store
            .begin_run(
                SeriesKey {
                    source_id: "cbr".to_owned(),
                    dataset: "fx".to_owned(),
                    series_key: "USD/RUB".to_owned(),
                },
                as_of,
                as_of,
                OffsetDateTime::now_utc() + Duration::hours(1),
            )
            .expect("begin rate run");
        let rows = vec![FxRow {
            from_code: "USD".to_owned(),
            to_code: "RUB".to_owned(),
            trade_date: "2026-12-18".to_owned(),
            observed_at: "2026-12-18T12:00:00Z".to_owned(),
            nominal: 1,
            value: "83.4458".to_owned(),
            unit_rate: "83.4458".to_owned(),
        }];
        store
            .record_fx(&run, &"c".repeat(64), &rows)
            .expect("record rates");
        store
            .finish_run(
                &run,
                RunOutcome::Succeeded,
                Some(Coverage {
                    from: as_of,
                    to: as_of,
                }),
            )
            .expect("finish rate run");
    }
    let mut services = services;
    services.http = Arc::new(UsdBondSource);
    Fixture {
        owner,
        instrument,
        contour,
        services,
        path,
    }
}

fn usd_sync_request(instrument: InstrumentId, board: &str) -> MarketSyncRequest {
    MarketSyncRequest {
        source: MarketSource::Moex {
            engine: "stock".to_owned(),
            market: "bonds".to_owned(),
            board: board.to_owned(),
            secid: SECID.to_owned(),
            instrument,
        },
        from: date!(2026 - 12 - 18),
        to: date!(2026 - 12 - 18),
    }
}

async fn assert_usd_bond_value(fixture: &Fixture, board: &str) {
    let result = sync_market(
        fixture.services.store.as_ref(),
        fixture.services.http.as_ref(),
        usd_sync_request(fixture.instrument, board),
    )
    .await
    .expect("market sync");
    assert!(result.published(), "{result:?}");

    let instrument = fixture
        .services
        .directory
        .instrument(fixture.instrument)
        .await
        .expect("catalogue read")
        .expect("instrument exists");
    assert_eq!(instrument.denomination_currency, "USD");
    assert_eq!(instrument.settlement_currency, "RUB");
    assert_eq!(instrument.quote_currency, "RUB");

    let assets = asset_snapshot(
        &fixture.services,
        &principal(fixture.owner),
        fixture.contour.id(),
        Some(fixture.contour.version()),
        date!(2026 - 12 - 18),
        &HeldScope::None,
    )
    .await
    .expect("assets")
    .snapshot;
    let holding = assets
        .positions
        .holdings
        .iter()
        .find(|holding| holding.instrument == fixture.instrument)
        .expect("the bond is in the snapshot");
    // 2 * (107.3732% of 1000 USD = 1073.732 USD, plus the schedule's
    // 61.66 USD accrued coupon rounded to the kopeck) at 83.4458 RUB/USD.
    // Both parts are converted once, in roubles; the TQCB ACCINT observation
    // (already roubles) is never treated as USD and converted again.
    let expected = iaam_core::money::CalcMoney::new(dec("189487.3875072000"), CurrencyCode::Rub);
    assert_eq!(
        holding.value,
        Some(expected),
        "the USD face is converted at the CBR rate and accrued coupon is added once: {holding:?}"
    );
    assert_eq!(assets.positions.totals, vec![expected]);
    assert_eq!(assets.total, vec![expected]);
}

#[tokio::test]
async fn substituted_usd_bond_tqcb_is_valued_in_rubles_without_double_converting_accrued() {
    let fixture = usd_fixture().await;
    assert_usd_bond_value(&fixture, "TQCB").await;
}

#[tokio::test]
async fn substituted_usd_bond_tqod_is_valued_in_rubles_without_double_converting_accrued() {
    let fixture = usd_fixture().await;
    assert_usd_bond_value(&fixture, "TQOD").await;
}

/// Same substituted USD bond, except the current coupon amount is unknown
/// (`value: null`, `valueprc: null`), forcing valuation down the real
/// `CouponUndetermined` -> `accrued_observations` branch.
const USD_BONDIZATION_UNDETERMINED_COUPON: &str = r#"{
  "amortizations": {
    "columns": ["isin", "amortdate", "facevalue", "initialfacevalue", "faceunit",
                "valueprc", "value", "data_source", "secid", "primary_boardid"],
    "data": [
      ["RU000TEST0001", "2026-12-24", 1000, 1000, "USD", 100, 1000, "maturity",
       "SU0000TEST01", "TQCB"]
    ]
  },
  "coupons": {
    "columns": ["isin", "coupondate", "recorddate", "startdate", "value",
                "valueprc", "faceunit", "secid", "primary_boardid"],
    "data": [
      ["RU000TEST0001", "2026-06-24", "2026-06-22", "2025-12-24", 63.75, 6.375, "USD",
       "SU0000TEST01", "TQCB"],
      ["RU000TEST0001", "2026-12-24", "2026-12-22", "2026-06-24", null, null, "USD",
       "SU0000TEST01", "TQCB"]
    ]
  },
  "offers": {
    "columns": ["offerdate", "offertype"],
    "data": []
  }
}"#;

struct UsdUndeterminedCouponSource;

#[async_trait]
impl OutboundHttp for UsdUndeterminedCouponSource {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        let url = request.url();
        let body = if url.contains("/bondization.json") {
            if url.contains("start=0") {
                USD_BONDIZATION_UNDETERMINED_COUPON
            } else {
                EMPTY_BONDIZATION
            }
        } else if url.contains("iss.only=description") {
            USD_DESCRIPTION
        } else if url.contains("/boards/TQCB/securities/") {
            USD_HISTORY_TQCB
        } else if url.contains("/boards/TQOD/securities/") {
            USD_HISTORY_TQOD
        } else {
            panic!("unexpected request: {url}");
        };
        Ok(OutboundResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            raw_hash: format!("{:064x}", body.len()),
        })
    }
}

async fn assert_usd_bond_accint_branch(board: &str) {
    let mut fixture = usd_fixture().await;
    fixture.services.http = Arc::new(UsdUndeterminedCouponSource);
    let result = sync_market(
        fixture.services.store.as_ref(),
        fixture.services.http.as_ref(),
        usd_sync_request(fixture.instrument, board),
    )
    .await
    .expect("market sync");
    assert!(result.published(), "{result:?}");

    let assets = asset_snapshot(
        &fixture.services,
        &principal(fixture.owner),
        fixture.contour.id(),
        Some(fixture.contour.version()),
        date!(2026 - 12 - 18),
        &HeldScope::None,
    )
    .await
    .expect("assets")
    .snapshot;
    let holding = assets
        .positions
        .holdings
        .iter()
        .find(|holding| holding.instrument == fixture.instrument)
        .expect("the bond is in the snapshot");
    // 2 * (107.3732% * 1000 USD * 83.4458 + ACCINT_in_RUB), where:
    // - TQCB states ACCINT directly as 5260.423232 RUB (not converted again),
    // - TQOD states ACCINT as 63.04 USD, converted once: 63.04 * 83.4458 = 5260.423232 RUB.
    let expected = iaam_core::money::CalcMoney::new(dec("189717.6979152"), CurrencyCode::Rub);
    assert_eq!(
        holding.value,
        Some(expected),
        "ACCINT branch on {board} must convert USD face once and accrued coupon to RUB once: {holding:?}"
    );
    assert_eq!(assets.positions.totals, vec![expected]);
    assert_eq!(assets.total, vec![expected]);
}

#[tokio::test]
async fn substituted_usd_bond_tqcb_uses_ruble_accint_without_reconverting_when_coupon_is_null() {
    assert_usd_bond_accint_branch("TQCB").await;
}

#[tokio::test]
async fn substituted_usd_bond_tqod_converts_usd_accint_once_when_coupon_is_null() {
    assert_usd_bond_accint_branch("TQOD").await;
}
