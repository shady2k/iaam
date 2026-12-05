//! The returns answer over official CBR rates (iaam-1rr51.6).
//!
//! Which rate a day gets, and what stays a refusal, is decided here against a
//! real store and the real scenario: an exact observation of the day wins, a
//! day without one borrows the last earlier rate only when a successful revised
//! daily run proves the source published nothing in between, gold is never
//! borrowed from a currency rule, and a rate dated after the report day is
//! never used.

use std::str::FromStr;
use std::sync::Arc;

use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::ports::{AccountView, Clock, CustodyUpsert, InstrumentUpsert, Principal, Scope};
use iaam_app::scenarios::market_reference::{MarketFxQuery, list_market_fx};
use iaam_app::scenarios::reports::{HeldScope, ReturnsQuery, returns};
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::custody::CustodyOrigin;
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{AccountId, CustodyId, InstrumentId, OwnerId, SourceId};
use iaam_core::instrument::{CurrencyRoles, InstrumentKind};
use iaam_core::money::CurrencyCode;
use iaam_core::numeric::decimal::Dec;
use iaam_core::returns::{NotComputable, ReturnsReport};
use iaam_core::valuation::{FxSource, FxTable};
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::normalize;
use iaam_ingest::operation::{
    NormalizationContext, OperationDates, OperationKind, PARSER_VERSION, SubmittedOperation,
};
use iaam_store::SqliteStore;
use iaam_store::market::{Coverage, FixturePublication, FxRow, PriceRow, RunOutcome, SeriesKey};
use iaam_store::reference::{CustodyRecord, InstrumentRecord};
use rust_decimal::Decimal;
use time::macros::date;
use time::{Date, Duration, OffsetDateTime};
use uuid::Uuid;

/// The series the revised daily parser publishes under; the one whose runs are
/// evidence for a carried rate.
const VERIFIED_DAILY_SERIES: &str = iaam_market::cbr::fx::CBR_DAILY_SERIES;

struct FixedClock(Date);

impl Clock for FixedClock {
    fn today(&self) -> Date {
        self.0
    }
}

async fn services(custody_places: &[CustodyRecord]) -> AppServices {
    let store =
        SqliteStore::open_in_memory().unwrap_or_else(|error| panic!("memory store: {error}"));
    let adapter = Arc::new(SqliteAdapter::new(store));
    let services = AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock(date!(2026 - 08 - 26))),
    );
    for place in custody_places {
        services
            .directory
            .record_custody_place(
                place.owner,
                CustodyUpsert {
                    id: place.id,
                    title: place.title.clone(),
                    institution: place.institution.clone(),
                    origin: place.origin,
                },
            )
            .await
            .unwrap_or_else(|error| panic!("insert custody place: {error}"));
    }
    services
}

fn principal(owner: OwnerId) -> Principal {
    Principal {
        token_id: Uuid::new_v4(),
        owner,
        scope: Scope::Owner,
    }
}

fn dec(text: &str) -> Dec {
    Dec::new(Decimal::from_str(text).unwrap_or_else(|error| panic!("decimal {text}: {error}")))
}

async fn append(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
    kind: OperationKind,
    on: Date,
) {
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
        &NormalizationContext {
            owner,
            source: SourceId::new_random(),
            parser_version: ParserVersion(PARSER_VERSION.to_owned()),
        },
    )
    .unwrap_or_else(|error| panic!("normalize operation: {error:?}"))
    .event;
    services
        .store
        .append_events(vec![event], IdentityScope::Source)
        .await
        .unwrap_or_else(|error| panic!("append operation: {error}"));
}

async fn seed_position(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
    instrument: InstrumentId,
    custody: CustodyId,
) {
    let operation = SubmittedOperation {
        account,
        kind: OperationKind::OpeningPosition {
            instrument,
            custody: Some(custody),
            quantity: Dec::one(),
            cost_basis_minor: None,
            currency: CurrencyCode::Rub,
            assertions: None,
        },
        dates: OperationDates {
            trade: Some(date!(2026 - 08 - 03)),
            settled: Some(date!(2026 - 08 - 03)),
            cash_posted: Some(date!(2026 - 08 - 03)),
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
        &NormalizationContext {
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
        .unwrap_or_else(|error| panic!("append position: {error}"));
}

/// One market observation for the share, so the terminal position has a price
/// and the report has something to value that needs no exchange rate.
async fn seed_share(services: &AppServices, instrument: InstrumentId) {
    services
        .directory
        .record_instrument(InstrumentUpsert {
            id: instrument,
            kind: Some(InstrumentKind::Share),
            symbol: "SBER".to_owned(),
            title: "Sberbank".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
        })
        .await
        .unwrap_or_else(|error| panic!("insert instrument: {error}"));
    let from = date!(2026 - 08 - 01);
    let to = date!(2026 - 08 - 26);
    let mut store = services.market_store.lock().await;
    store
        .upsert_instrument(&InstrumentRecord {
            id: instrument,
            kind: Some(InstrumentKind::Share),
            symbol: "SBER".to_owned(),
            title: "Sberbank".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
            blocked_tca_flag: false,
        })
        .unwrap_or_else(|error| panic!("insert market instrument: {error}"));
    let run = store
        .begin_run(
            SeriesKey {
                source_id: "moex-iss".to_owned(),
                dataset: "prices".to_owned(),
                series_key: format!("{}:TQBR", instrument.inner()),
            },
            from,
            to,
            OffsetDateTime::now_utc() + Duration::hours(1),
        )
        .unwrap_or_else(|error| panic!("begin market run: {error}"));
    store
        .record_prices(
            &run,
            &"market-input-test".repeat(2),
            &[PriceRow {
                instrument_id: instrument.inner().to_string(),
                board: "TQBR".to_owned(),
                session: 3,
                trade_date: "2026-08-03".to_owned(),
                kind: "legal_close".to_owned(),
                observed_at: "2026-08-26T09:00:00Z".to_owned(),
                price: "281.39".to_owned(),
                currency: "RUB".to_owned(),
                quotation_basis: "money_per_unit".to_owned(),
                basis_evidence: "iss:engines/stock/markets/shares".to_owned(),
                executability: "indicative_previous_close".to_owned(),
            }],
        )
        .unwrap_or_else(|error| panic!("record market price: {error}"));
    store
        .finish_run(&run, RunOutcome::Succeeded, Some(Coverage { from, to }))
        .unwrap_or_else(|error| panic!("finish market run: {error}"));
}

/// Publish one CBR run: the rows it holds and the span its coverage claims.
///
/// The span is the evidence a carried rate rests on, so a test that wants no
/// evidence simply ends the coverage before the day under test.
async fn seed_rates(
    services: &AppServices,
    series_key: &str,
    pair: (CurrencyCode, CurrencyCode),
    coverage: (Date, Date),
    rows: &[(Date, &str)],
) {
    let mut store = services.market_store.lock().await;
    let run = store
        .begin_run(
            SeriesKey {
                source_id: "cbr".to_owned(),
                dataset: "fx".to_owned(),
                series_key: series_key.to_owned(),
            },
            coverage.0,
            coverage.1,
            OffsetDateTime::now_utc() + Duration::hours(1),
        )
        .unwrap_or_else(|error| panic!("begin rate run: {error}"));
    let rows: Vec<FxRow> = rows
        .iter()
        .map(|(day, value)| FxRow {
            from_code: pair.0.code().to_owned(),
            to_code: pair.1.code().to_owned(),
            trade_date: day.to_string(),
            observed_at: format!("{day}T12:00:00Z"),
            nominal: 1,
            value: (*value).to_owned(),
            unit_rate: (*value).to_owned(),
        })
        .collect();
    store
        .record_fx(&run, &"c".repeat(64), &rows)
        .unwrap_or_else(|error| panic!("record rates: {error}"));
    store
        .finish_run(
            &run,
            RunOutcome::Succeeded,
            Some(Coverage {
                from: coverage.0,
                to: coverage.1,
            }),
        )
        .unwrap_or_else(|error| panic!("finish rate run: {error}"));
}

/// One owner with one account, one share position and a dollar deposit: a
/// currency flow and a terminal position, the two things XIRR needs.
struct Fixture {
    owner: OwnerId,
    account: AccountId,
    contour: ContourDefinition,
    services: AppServices,
}

async fn fixture() -> Fixture {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let services = services(&[CustodyRecord {
        id: custody,
        owner,
        title: "Main Custody".to_owned(),
        institution: None,
        origin: CustodyOrigin::Declared,
    }])
    .await;
    let contour = ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [account]);
    services
        .store
        .upsert_account(
            owner,
            AccountView {
                id: account,
                title: "market".to_owned(),
                institution: None,
            },
        )
        .await
        .unwrap_or_else(|error| panic!("insert account: {error}"));
    services
        .store
        .insert_contour_version(owner, contour.clone(), "market".to_owned(), vec![account])
        .await
        .unwrap_or_else(|error| panic!("insert contour: {error}"));
    seed_share(&services, instrument).await;
    seed_position(&services, owner, account, instrument, custody).await;
    Fixture {
        owner,
        account,
        contour,
        services,
    }
}

impl Fixture {
    async fn deposit(&self, kind: OperationKind, on: Date) {
        append(&self.services, self.owner, self.account, kind, on).await;
    }

    async fn returns_as_of(&self, as_of: Date) -> ReturnsReport {
        returns(
            &self.services,
            &principal(self.owner),
            &ReturnsQuery {
                contour: self.contour.id(),
                contour_version: Some(self.contour.version()),
                as_of: Some(as_of),
                report_currency: CurrencyCode::Rub,
                fx: FxTable::new(FxSource::CbrOfficial),
                lot_rule: iaam_core::rules::LotRuleVersion(1),
                held: HeldScope::None,
            },
        )
        .await
        .unwrap_or_else(|error| panic!("report: {error}"))
        .report
    }
}

fn dollars(amount_minor: i64) -> OperationKind {
    OperationKind::Deposit {
        amount_minor,
        currency: CurrencyCode::Usd,
    }
}

fn missing(pair: (CurrencyCode, CurrencyCode), day: Date) -> NotComputable {
    NotComputable::MissingFxRate {
        from: pair.0,
        to: pair.1,
        date: day,
    }
}

#[tokio::test]
async fn a_currency_flow_and_a_terminal_position_give_terminal_value_and_xirr() {
    let fixture = fixture().await;
    // A thousand dollars arrive from outside the contour, and the journal's
    // opening position gives the report a terminal holding that needs no rate.
    fixture
        .deposit(dollars(100_000), date!(2026 - 08 - 03))
        .await;
    seed_rates(
        &fixture.services,
        VERIFIED_DAILY_SERIES,
        (CurrencyCode::Usd, CurrencyCode::Rub),
        (date!(2026 - 08 - 03), date!(2026 - 08 - 03)),
        &[(date!(2026 - 08 - 03), "80")],
    )
    .await;
    seed_rates(
        &fixture.services,
        VERIFIED_DAILY_SERIES,
        (CurrencyCode::Usd, CurrencyCode::Rub),
        (date!(2026 - 08 - 20), date!(2026 - 08 - 24)),
        &[
            (date!(2026 - 08 - 20), "80"),
            (date!(2026 - 08 - 21), "81"),
            (date!(2026 - 08 - 24), "85"),
        ],
    )
    .await;

    let report = fixture.returns_as_of(date!(2026 - 08 - 24)).await;

    // 1000 USD at Monday's rate plus the share's 281.39 roubles:
    // a currency position at its report-day rate, a rouble one at its own.
    assert_eq!(
        report.terminal_value,
        iaam_core::returns::Computed::Value(dec("85281.39"))
    );
    // The flow is converted at its own date's rate, not the report day's.
    assert_eq!(
        report.contributed,
        iaam_core::returns::Computed::Value(dec("80000"))
    );
    let xirr = report
        .xirr
        .value()
        .unwrap_or_else(|| panic!("no rate: {:?}", report.xirr));
    assert!(
        xirr.rate().value() > 0.0,
        "a gain over three weeks has a positive annualised rate: {}",
        xirr.rate().value()
    );
}

#[tokio::test]
async fn an_exact_weekend_rate_wins_over_the_carried_one() {
    let fixture = fixture().await;
    fixture
        .deposit(dollars(100_000), date!(2026 - 08 - 20))
        .await;
    seed_rates(
        &fixture.services,
        VERIFIED_DAILY_SERIES,
        (CurrencyCode::Usd, CurrencyCode::Rub),
        (date!(2026 - 08 - 20), date!(2026 - 08 - 24)),
        &[
            (date!(2026 - 08 - 20), "80"),
            (date!(2026 - 08 - 21), "81"),
            // The source published a Saturday effective rate of its own.
            (date!(2026 - 08 - 22), "90"),
            (date!(2026 - 08 - 24), "85"),
        ],
    )
    .await;

    let report = fixture.returns_as_of(date!(2026 - 08 - 22)).await;

    // 90, not Friday's 81: the day's own observation is the answer.
    assert_eq!(
        report.terminal_value,
        iaam_core::returns::Computed::Value(dec("90281.39"))
    );
}

#[tokio::test]
async fn a_verified_saturday_rate_applies_through_monday() {
    let fixture = fixture().await;
    fixture
        .deposit(dollars(100_000), date!(2026 - 08 - 03))
        .await;
    seed_rates(
        &fixture.services,
        VERIFIED_DAILY_SERIES,
        (CurrencyCode::Usd, CurrencyCode::Rub),
        (date!(2026 - 08 - 03), date!(2026 - 08 - 03)),
        &[(date!(2026 - 08 - 03), "80")],
    )
    .await;
    seed_rates(
        &fixture.services,
        VERIFIED_DAILY_SERIES,
        (CurrencyCode::Usd, CurrencyCode::Rub),
        // The run that published Saturday's rate settled through Monday, so the
        // source published nothing on Sunday or Monday.
        (date!(2026 - 08 - 22), date!(2026 - 08 - 24)),
        &[(date!(2026 - 08 - 22), "90")],
    )
    .await;

    let report = fixture.returns_as_of(date!(2026 - 08 - 24)).await;

    assert_eq!(
        report.terminal_value,
        iaam_core::returns::Computed::Value(dec("90281.39")),
        "Monday borrows Saturday's evidenced rate"
    );
    assert!(
        report.xirr.value().is_some(),
        "the carried rate is enough to compute the rate: {:?}",
        report.xirr
    );
}

#[tokio::test]
async fn an_unverified_saturday_stays_missing_fx_rate() {
    let fixture = fixture().await;
    fixture
        .deposit(dollars(100_000), date!(2026 - 08 - 20))
        .await;
    seed_rates(
        &fixture.services,
        // The old series cannot speak for Saturday: its parser dropped the
        // weekend effective dates, so its coverage proves nothing about them.
        "daily",
        (CurrencyCode::Usd, CurrencyCode::Rub),
        (date!(2026 - 08 - 20), date!(2026 - 08 - 23)),
        &[(date!(2026 - 08 - 20), "80"), (date!(2026 - 08 - 21), "81")],
    )
    .await;

    let report = fixture.returns_as_of(date!(2026 - 08 - 22)).await;

    let expected = missing(
        (CurrencyCode::Usd, CurrencyCode::Rub),
        date!(2026 - 08 - 22),
    );
    assert_eq!(report.terminal_value.reason(), Some(&expected));
    assert_eq!(report.xirr.reason(), Some(&expected));
}

#[tokio::test]
async fn a_missing_working_day_stays_missing_fx_rate() {
    let fixture = fixture().await;
    fixture
        .deposit(dollars(100_000), date!(2026 - 08 - 20))
        .await;
    seed_rates(
        &fixture.services,
        VERIFIED_DAILY_SERIES,
        (CurrencyCode::Usd, CurrencyCode::Rub),
        // The runs settled through Monday, and Tuesday's sheet is not in yet:
        // nothing proves what the source published on Tuesday.
        (date!(2026 - 08 - 20), date!(2026 - 08 - 24)),
        &[
            (date!(2026 - 08 - 20), "80"),
            (date!(2026 - 08 - 21), "81"),
            (date!(2026 - 08 - 24), "85"),
        ],
    )
    .await;

    let report = fixture.returns_as_of(date!(2026 - 08 - 25)).await;

    let expected = missing(
        (CurrencyCode::Usd, CurrencyCode::Rub),
        date!(2026 - 08 - 25),
    );
    assert_eq!(report.terminal_value.reason(), Some(&expected));
    assert_eq!(report.xirr.reason(), Some(&expected));
}

#[tokio::test]
async fn a_future_rate_is_never_used() {
    let fixture = fixture().await;
    fixture
        .deposit(dollars(100_000), date!(2026 - 08 - 20))
        .await;
    seed_rates(
        &fixture.services,
        VERIFIED_DAILY_SERIES,
        (CurrencyCode::Usd, CurrencyCode::Rub),
        (date!(2026 - 08 - 20), date!(2026 - 08 - 20)),
        &[(date!(2026 - 08 - 20), "80")],
    )
    .await;
    seed_rates(
        &fixture.services,
        VERIFIED_DAILY_SERIES,
        (CurrencyCode::Usd, CurrencyCode::Rub),
        (date!(2026 - 08 - 24), date!(2026 - 08 - 24)),
        &[(date!(2026 - 08 - 24), "85")],
    )
    .await;

    // Saturday has no rate of its own, and Monday's is after the report day.
    let report = fixture.returns_as_of(date!(2026 - 08 - 22)).await;

    let expected = missing(
        (CurrencyCode::Usd, CurrencyCode::Rub),
        date!(2026 - 08 - 22),
    );
    assert_eq!(report.terminal_value.reason(), Some(&expected));
    assert_eq!(report.xirr.reason(), Some(&expected));
}

#[tokio::test]
async fn gold_is_read_per_gram_and_never_carried() {
    let fixture = fixture().await;
    // A thousand dollars and one gram of gold, both from outside.
    fixture
        .deposit(dollars(100_000), date!(2026 - 08 - 20))
        .await;
    fixture
        .deposit(
            OperationKind::Deposit {
                amount_minor: 1,
                currency: CurrencyCode::Xau,
            },
            date!(2026 - 08 - 20),
        )
        .await;
    seed_rates(
        &fixture.services,
        VERIFIED_DAILY_SERIES,
        (CurrencyCode::Usd, CurrencyCode::Rub),
        (date!(2026 - 08 - 20), date!(2026 - 08 - 24)),
        &[
            (date!(2026 - 08 - 20), "80"),
            (date!(2026 - 08 - 21), "81"),
            (date!(2026 - 08 - 22), "82"),
        ],
    )
    .await;
    // The accounting price of one gram, published on Friday and evidenced
    // through Monday exactly as the currencies' run is.
    seed_rates(
        &fixture.services,
        "XAU:RUB",
        (CurrencyCode::Xau, CurrencyCode::Rub),
        (date!(2026 - 08 - 20), date!(2026 - 08 - 24)),
        &[(date!(2026 - 08 - 21), "5000")],
    )
    .await;

    let series = list_market_fx(
        &fixture.services,
        MarketFxQuery {
            base: CurrencyCode::Xau,
            quote: CurrencyCode::Rub,
            from: date!(2026 - 08 - 20),
            to: date!(2026 - 08 - 24),
            knowledge_as_of: OffsetDateTime::now_utc(),
        },
    )
    .await
    .unwrap_or_else(|error| panic!("gold series: {error}"));
    assert_eq!(series.rows.len(), 1, "{series:?}");
    assert_eq!(series.rows[0].nominal, 1, "one gram, not one kilogram");
    assert_eq!(
        series.rows[0].unit_rate, "5000",
        "market/fx answers roubles per gram"
    );

    // Saturday: the currencies would carry Friday's rate, gold must not.
    let report = fixture.returns_as_of(date!(2026 - 08 - 22)).await;

    assert_eq!(
        report.terminal_value.reason(),
        Some(&missing(
            (CurrencyCode::Xau, CurrencyCode::Rub),
            date!(2026 - 08 - 22)
        )),
        "a weekend without its own accounting price stays uncovered, whatever the currency run covers"
    );
}
