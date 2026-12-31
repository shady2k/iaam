use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::adapters::tinkoff::TinkoffChannel;
use iaam_app::error::AppError;
use iaam_app::ports::{
    BrokerChannel, BrokerError, BrokerRequestContext, Clock, CustodyUpsert, ParsedOperations,
    PortfolioAsOf, PortfolioSnapshot, Principal, Scope, Store,
};
use iaam_app::scenarios::ingest::append_checked;
use iaam_app::sync::{AssertionsWithheld, SYNC_DEADLINE};
use iaam_broker::credentials::{Key, open, seal};
use iaam_broker::environment::Environment;
use iaam_broker::operation_kind::{OperationKindDictionary, seed_for};
use iaam_broker::tinkoff::{ReportRead, TinkoffClient};
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::custody::CustodyOrigin;
use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates};
use iaam_core::event::kind::EventKind;
use iaam_core::event::provenance::{ParserVersion, Provenance};
use iaam_core::event::{Confidence, Event, Relation};
use iaam_core::ids::{AccountId, CustodyId, EventId, InstrumentId, OwnerId, SourceId};
use iaam_core::money::{CurrencyCode, PostedMinor};
use iaam_core::numeric::decimal::Dec;
use iaam_core::projection::{ProjectionContext, project};
use iaam_core::reconciliation::Dimension;
use iaam_core::reconciliation::claim::{AssertionPeriod, BalancePoint, ControlClaim};
use iaam_core::reconciliation::evidence::SourceChannel;
use iaam_core::rules::{LotRuleVersion, RuleRegistry};
use iaam_http::gateway::{BUDGETS, Clock as GatewayClock, Sleeper, Transport};
use iaam_http::{Gateway, HttpError, HttpRequest, HttpResponse, Outbound, RequestAllowance};
use iaam_ingest::dedup::DedupLevel;
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::operation::{OperationDates, OperationKind, PARSER_VERSION};
use iaam_ingest::{SubmittedOperation, Verdict};
use iaam_store::SqliteStore;
use time::Date;
use time::macros::{date, datetime};
use tokio::sync::Notify;

struct FixedClock(Date);

impl Clock for FixedClock {
    fn today(&self) -> Date {
        self.0
    }
}

struct FakeBroker {
    source: SourceChannel,
    identity_scope: IdentityScope,
    operations: Result<ParsedOperations, BrokerError>,
    portfolio: Result<PortfolioSnapshot, BrokerError>,
    /// Whether this double states that its identical rows keep one order inside
    /// a day. `false` everywhere but the tests that speak for such a channel:
    /// both channels this repository ships name every row, so a keyless row is a
    /// statement about the channel that only the channel can make.
    same_day_rows_keep_their_order: bool,
    /// The account numbers the access sees. Empty is empty: the access sees
    /// none, and a sync that asks is refused rather than left to guess.
    accounts: Vec<String>,
    /// The broker numbers the double was actually asked for, in order.
    requested_numbers: Mutex<Vec<String>>,
    /// How many times the access was asked what it sees.
    accounts_requests: AtomicUsize,
    /// Whether this double speaks for a channel whose operation stream needs
    /// MOEX's exchange-day quantity processing — the T-Invest channel does, and
    /// that is the path a repeat sync projects through.
    moex_splits: bool,
}

#[async_trait]
impl BrokerChannel for FakeBroker {
    fn uses_moex_splits(&self) -> bool {
        self.moex_splits
    }

    async fn fetch_accounts(
        &self,
        _context: BrokerRequestContext<'_>,
    ) -> Result<Vec<iaam_app::ports::BrokerAccountDescription>, BrokerError> {
        self.accounts_requests.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .accounts
            .iter()
            .map(|number| iaam_app::ports::BrokerAccountDescription {
                broker_account: number.clone(),
                ..Default::default()
            })
            .collect())
    }

    async fn fetch_operations(
        &self,
        _account: AccountId,
        broker_account: &str,
        _from: Date,
        _to: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<ParsedOperations, BrokerError> {
        self.requested_numbers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(broker_account.to_owned());
        self.operations.clone()
    }

    async fn fetch_portfolio(
        &self,
        _account: AccountId,
        broker_account: &str,
        _at: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<PortfolioSnapshot, BrokerError> {
        self.requested_numbers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(broker_account.to_owned());
        self.portfolio.clone()
    }

    fn channel(&self) -> SourceChannel {
        self.source.clone()
    }

    fn identity_scope(&self) -> IdentityScope {
        self.identity_scope
    }

    fn same_day_rows_keep_their_order(&self) -> bool {
        self.same_day_rows_keep_their_order
    }
}

fn broker_code() -> iaam_store::documents::BrokerCode {
    iaam_store::documents::BrokerCode::parse("tinkoff").expect("broker code")
}

/// The old one-account shape every existing test was written against, kept
/// as a harness helper: the binding the scenario now reads is pre-recorded
/// (seeding the account row it needs), so these tests go on exercising the
/// fetch path and nothing else. The binding behaviours themselves are tested
/// against [`iaam_app::sync::sync_broker`] directly, below.
async fn sync_broker(
    services: &AppServices,
    principal: &Principal,
    broker: &impl BrokerChannel,
    account: AccountId,
    from: Date,
    to: Date,
) -> Result<iaam_app::sync::SyncOutcome, AppError> {
    let code = broker_code();
    if services
        .store
        .broker_account_binding(principal.owner, account, &code)
        .await
        .unwrap_or_else(|error| panic!("binding read: {error}"))
        .is_none()
    {
        services
            .store
            .upsert_account(
                principal.owner,
                iaam_app::ports::AccountView {
                    id: account,
                    title: "Main".to_owned(),
                    institution: Some("Test Bank".to_owned()),
                },
            )
            .await
            .unwrap_or_else(|error| panic!("seed account: {error}"));
        services
            .store
            .record_broker_account_binding(
                principal.owner,
                account,
                &code,
                // Per-account, because one broker number is bound to at most
                // one iaam account and a helper shared by tests syncing two
                // accounts must not bind the same number twice. The value is
                // invented either way: the doubles never read it.
                account.inner().to_string(),
            )
            .await
            .unwrap_or_else(|error| panic!("seed binding: {error}"));
    }
    let request = iaam_app::sync::BrokerSyncRequest {
        broker_code: code,
        account,
        from,
        to,
    };
    iaam_app::sync::sync_broker(services, principal, broker, request).await
}

fn principal(owner: OwnerId) -> Principal {
    Principal {
        token_id: uuid::Uuid::new_v4(),
        owner,
        scope: Scope::Owner,
    }
}

fn services() -> AppServices {
    services_at(date!(2026 - 03 - 31))
}

fn services_at(today: Date) -> AppServices {
    services_with(today, |_store| {})
}

/// Builds the store, lets `setup` seed reference rows on it, then wraps it
/// into `SqliteAdapter`.
///
/// The write path now checks that every account, custody place and
/// instrument an event or its detail row names exists (and, for accounts and
/// custody places, belongs to the event's owner) — real foreign keys in the
/// relational journal. Instruments are still seeded on the raw store here,
/// before the wrap; custody places no longer are — `seed_custody` goes
/// through `InstrumentDirectory::record_custody_place` on the returned
/// `AppServices` instead.
fn services_with(today: Date, setup: impl FnOnce(&mut SqliteStore)) -> AppServices {
    let mut store =
        SqliteStore::open_in_memory().unwrap_or_else(|error| panic!("memory store: {error}"));
    setup(&mut store);
    let adapter = Arc::new(SqliteAdapter::new(store));
    let mut services = AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock(today)),
    );
    services.http = Arc::new(EmptySplitRegister);
    services
}

// These broker fixtures do not carry split cases. Each real T-Invest sync
// still fetches the public input through the split transport port.
struct EmptySplitRegister;

#[async_trait]
impl iaam_app::ports::OutboundHttp for EmptySplitRegister {
    async fn send(
        &self,
        request: HttpRequest,
    ) -> Result<iaam_app::ports::OutboundResponse, AppError> {
        assert_eq!(request.destination(), iaam_http::Destination::MoexIss);
        Ok(iaam_app::ports::OutboundResponse {
            status: 200,
            body: br#"{"splits":{"columns":["tradedate","secid","before","after"],"data":[]}}"#
                .to_vec(),
            raw_hash: String::new(),
        })
    }
}

fn seed_account(store: &SqliteStore, owner: OwnerId, account: AccountId, title: &str) {
    store
        .upsert_account(&iaam_store::reference::AccountRecord {
            id: account,
            owner,
            title: title.to_owned(),
            institution: Some("Test Bank".to_owned()),
        })
        .unwrap_or_else(|error| panic!("seed account: {error}"));
}

async fn seed_custody(services: &AppServices, owner: OwnerId, custody: CustodyId, title: &str) {
    services
        .directory
        .record_custody_place(
            owner,
            CustodyUpsert {
                id: custody,
                title: title.to_owned(),
                institution: None,
                origin: CustodyOrigin::Declared,
            },
        )
        .await
        .unwrap_or_else(|error| panic!("seed custody place: {error}"));
}

fn seed_instrument(store: &SqliteStore, instrument: InstrumentId, symbol: &str) {
    seed_instrument_from(store, instrument, symbol, date!(2026 - 01 - 01));
}

fn seed_instrument_from(
    store: &SqliteStore,
    instrument: InstrumentId,
    symbol: &str,
    valid_from: Date,
) {
    store
        .upsert_instrument(&iaam_store::reference::InstrumentRecord {
            id: instrument,
            kind: None,
            symbol: symbol.to_owned(),
            title: symbol.to_owned(),
            blocked_tca_flag: false,
            currencies: iaam_core::instrument::CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
        })
        .unwrap_or_else(|error| panic!("seed instrument: {error}"));
    store
        .record_alias(&iaam_store::reference::AliasRecord {
            namespace: iaam_core::instrument::AliasNamespace::Isin,
            value: invented_isin(instrument),
            instrument,
            interval: iaam_core::instrument::AliasInterval {
                valid_from,
                valid_to: None,
            },
            source: SourceId::new_random(),
        })
        .unwrap_or_else(|error| panic!("seed instrument ISIN: {error}"));
}

fn invented_isin(instrument: InstrumentId) -> String {
    format!("XX{:010X}", instrument.inner().as_u128() & 0xff_ffff_ffff)
}

fn invented_description(request: &HttpRequest) -> String {
    let body: serde_json::Value =
        serde_json::from_str(request.body().expect("description request body").payload())
            .expect("description request JSON");
    let uid = body["id"].as_str().expect("instrument handle");
    let instrument = InstrumentId(uuid::Uuid::parse_str(uid).expect("invented UID"));
    serde_json::json!({"instrument":{
        "isin": invented_isin(instrument), "ticker":"TESTSHARE",
        "name":"Invented security", "instrumentType":"share",
        "currency":"rub", "classCode":"TQBR", "lot":1
    }})
    .to_string()
}

/// `InstrumentsService/CurrencyBy` (`CurrencyResponse` in the published
/// contract): the currency instrument itself, whose `isoCurrencyName` and
/// `nominal` name the currency the position holds — not the currency its
/// quote is printed in. An invented rouble instrument answers for every
/// handle, so a scripted portfolio needs one more answer per currency
/// handle rather than a bank of them.
fn invented_currency_description(request: &HttpRequest) -> String {
    let body: serde_json::Value =
        serde_json::from_str(request.body().expect("currency request body").payload())
            .expect("currency request JSON");
    let uid = body["id"].as_str().expect("currency handle");
    serde_json::json!({"instrument":{
        "uid": uid, "figi":"", "ticker":"RUB", "classCode":"CURRENCY",
        "isin":"", "lot":1, "currency":"rub", "isoCurrencyName":"RUB",
        "name":"Invented rouble", "nominal":{"currency":"rub","units":"1","nano":0}
    }})
    .to_string()
}

fn trade(account: AccountId, instrument: InstrumentId, custody: CustodyId) -> SubmittedOperation {
    SubmittedOperation {
        account,
        kind: OperationKind::Buy {
            instrument,
            custody: Some(custody),
            quantity: Dec::one(),
            gross_minor: 10_000,
            fee_minor: None,
            basis_fee: None,
            accrued_interest_minor: None,
            currency: CurrencyCode::Rub,
        },
        dates: OperationDates {
            trade: Some(date!(2026 - 03 - 15)),
            settled: Some(date!(2026 - 03 - 17)),
            cash_posted: Some(date!(2026 - 03 - 17)),
            paid: None,
        },
        source_time: None,
        idempotency_key: None,
        source_operation_id: Some("TRADE-MARCH-1".to_owned()),
        source_position_id: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        source_kind: None,
        description: None,
        counterparty: None,
    }
}

/// A trade as the API broker channel actually produces one: no custody
/// stated at all, since the channel names none — only its own opaque
/// position handle, which the caller sets on `source_position_id`.
fn trade_without_custody(account: AccountId, instrument: InstrumentId) -> SubmittedOperation {
    SubmittedOperation {
        account,
        kind: OperationKind::Buy {
            instrument,
            custody: None,
            quantity: Dec::one(),
            gross_minor: 10_000,
            fee_minor: None,
            basis_fee: None,
            accrued_interest_minor: None,
            currency: CurrencyCode::Rub,
        },
        dates: OperationDates {
            trade: Some(date!(2026 - 03 - 15)),
            settled: Some(date!(2026 - 03 - 17)),
            cash_posted: Some(date!(2026 - 03 - 17)),
            paid: None,
        },
        source_time: None,
        idempotency_key: None,
        source_operation_id: Some("TRADE-MARCH-1".to_owned()),
        source_position_id: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        source_kind: None,
        description: None,
        counterparty: None,
    }
}

fn report_trade_event(
    owner: OwnerId,
    operation: &SubmittedOperation,
    report_source: SourceId,
) -> Event {
    let normalized = iaam_ingest::normalize(
        operation,
        &iaam_ingest::operation::NormalizationContext {
            owner,
            source: report_source,
            parser_version: ParserVersion(PARSER_VERSION.to_owned()),
        },
    )
    .unwrap_or_else(|error| panic!("report trade: {error:?}"));
    Event {
        provenance: Provenance::new(
            report_source,
            normalized.event.provenance.raw_hash().clone(),
            ParserVersion("finam-xlsx/1".to_owned()),
        )
        .with_source_operation_id("TRADE-MARCH-1"),
        ..normalized.event
    }
}

/// The opening half of a control section, for cash and for the holding.
///
/// Present wherever a closing figure is expected to be compared at all: without
/// an opening the source reaches back over, the closing figure is a sum from a
/// start nothing states and the outcome is `OpeningNotAsserted` rather than a
/// match (`iaam-d7hn`). Both are zero, because each account here is opened by
/// the March trade itself.
fn cash_opening_claim() -> ControlClaim {
    ControlClaim::CashBalance {
        currency: CurrencyCode::Rub,
        amount: PostedMinor::new(0),
        at: BalancePoint::Opening,
    }
}

fn position_opening_claim(instrument: InstrumentId) -> ControlClaim {
    ControlClaim::PositionQuantity {
        instrument,
        quantity: iaam_core::money::Quantity::zero(),
        at: BalancePoint::Opening,
    }
}

/// The same opening claims, as the report channel's own events.
fn report_opening_assertions(
    owner: OwnerId,
    account: AccountId,
    source: SourceId,
    holding: Option<InstrumentId>,
) -> Vec<Event> {
    let period = AssertionPeriod::between(date!(2026 - 03 - 01), date!(2026 - 03 - 31))
        .unwrap_or_else(|| panic!("March period"));
    let mut claims = vec![cash_opening_claim()];
    claims.extend(holding.map(position_opening_claim));
    claims
        .into_iter()
        .enumerate()
        .map(|(index, claim)| Event {
            id: EventId::new_random(),
            owner,
            account,
            kind: EventKind::ControlAssertion { period, claim },
            dates: EventDates::for_cash(CashPostedDate(period.from)),
            order: EffectiveOrder::new(period.from, u32::try_from(index).unwrap()),
            legs: Vec::new(),
            provenance: Provenance::new(
                source,
                iaam_core::event::provenance::RawHash::parse(&"a".repeat(64))
                    .unwrap_or_else(|| panic!("report hash")),
                ParserVersion("finam-xlsx/1".to_owned()),
            ),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: Some(format!("report-opening-march-{index}")),
        })
        .collect()
}

fn report_cash_assertion(owner: OwnerId, account: AccountId, source: SourceId) -> Event {
    let period = AssertionPeriod::between(date!(2026 - 03 - 01), date!(2026 - 03 - 31))
        .unwrap_or_else(|| panic!("March period"));
    Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::ControlAssertion {
            period,
            claim: ControlClaim::CashBalance {
                currency: CurrencyCode::Rub,
                amount: PostedMinor::new(-10_000),
                at: BalancePoint::Closing,
            },
        },
        dates: EventDates::for_cash(CashPostedDate(period.to)),
        order: EffectiveOrder::new(period.to, 2),
        legs: Vec::new(),
        provenance: Provenance::new(
            source,
            iaam_core::event::provenance::RawHash::parse(&"a".repeat(64))
                .unwrap_or_else(|| panic!("report hash")),
            ParserVersion("finam-xlsx/1".to_owned()),
        ),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some("report-cash-march".to_owned()),
    }
}
fn report_position_assertion(
    owner: OwnerId,
    account: AccountId,
    source: SourceId,
    instrument: InstrumentId,
) -> Event {
    let period = AssertionPeriod::between(date!(2026 - 03 - 01), date!(2026 - 03 - 31))
        .unwrap_or_else(|| panic!("March period"));
    Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: EventKind::ControlAssertion {
            period,
            claim: ControlClaim::PositionQuantity {
                instrument,
                quantity: iaam_core::money::Quantity(Dec::one()),
                at: BalancePoint::Closing,
            },
        },
        dates: EventDates::for_cash(CashPostedDate(period.to)),
        order: EffectiveOrder::new(period.to, 3),
        legs: Vec::new(),
        provenance: Provenance::new(
            source,
            iaam_core::event::provenance::RawHash::parse(&"b".repeat(64))
                .unwrap_or_else(|| panic!("report hash")),
            ParserVersion("finam-xlsx/1".to_owned()),
        ),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some("report-position-march".to_owned()),
    }
}

fn api(_account: AccountId, source: SourceId, operation: SubmittedOperation) -> FakeBroker {
    api_with_claims(
        source,
        operation,
        vec![ControlClaim::CashBalance {
            currency: CurrencyCode::Rub,
            amount: PostedMinor::new(-10_000),
            at: BalancePoint::Closing,
        }],
    )
}

fn api_with_claims(
    source: SourceId,
    operation: SubmittedOperation,
    claims: Vec<ControlClaim>,
) -> FakeBroker {
    FakeBroker {
        same_day_rows_keep_their_order: false,
        accounts: vec!["invented-one".to_owned()],
        requested_numbers: Mutex::new(Vec::new()),
        accounts_requests: AtomicUsize::new(0),
        moex_splits: false,
        source: SourceChannel {
            source,
            parser_version: ParserVersion("finam-api/1".to_owned()),
            document: None,
        },
        identity_scope: IdentityScope::Source,
        operations: Ok(ParsedOperations {
            has_out_of_interval_trade: false,
            report_backed_fills: Default::default(),
            fill_commission_orders: Vec::new(),
            journal: Vec::new(),
            pending_redemptions: Vec::new(),
            accepted: vec![operation],
            quarantined: Vec::new(),
        }),
        portfolio: Ok(PortfolioSnapshot {
            as_of: PortfolioAsOf::Current,
            claims,
            refused: Vec::new(),
            observed_on: None,
            positions: Vec::new(),
            observed_at: None,
            position_time: None,
        }),
    }
}
fn dimensions(values: &[Dimension]) -> BTreeSet<Dimension> {
    values.iter().copied().collect()
}

async fn load(services: &AppServices, owner: OwnerId) -> Vec<Event> {
    services
        .store
        .load_events_through(owner, date!(2026 - 04 - 01))
        .await
        .unwrap_or_else(|error| panic!("load events: {error}"))
}

async fn load_all(services: &AppServices, owner: OwnerId) -> Vec<Event> {
    services
        .store
        .load_events_through(owner, Date::MAX)
        .await
        .unwrap_or_else(|error| panic!("load all events: {error}"))
}

/// **The operations loop writes `positionUid` as provenance, not as a
/// custody place, and mints nothing.** A position is an account and an
/// instrument (`iaam-xep0`); the channel's own handle is carried on
/// `Provenance::source_position_id`, and the leg it appends names no
/// custody at all — there is nothing left to register.
#[tokio::test]
async fn a_sync_writes_the_position_handle_as_provenance_and_registers_no_custody() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let mut operation = trade_without_custody(account, instrument);
    operation.source_position_id = Some("f1a60ae6-3f1e-43c8-8d46-042df0fdc97a".to_owned());
    let broker = api(account, SourceId::new_random(), operation);
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("sync with no custody stated: {error}"));

    assert!(matches!(
        outcome.recorded.first(),
        Some(Verdict::Provisional { .. })
    ));
    let events = load_all(&services, owner).await;
    let trade_event = events
        .iter()
        .find(|event| matches!(event.kind, EventKind::Trade { .. }))
        .expect("trade event recorded");
    assert!(
        trade_event.legs.iter().all(|leg| leg.custody.is_none()),
        "a broker sync must not mint a leg's custody"
    );
    assert_eq!(
        trade_event.provenance.source_position_id(),
        Some("f1a60ae6-3f1e-43c8-8d46-042df0fdc97a")
    );
    let places = services
        .directory
        .list_custody_places(owner)
        .await
        .expect("list custody places");
    assert!(places.is_empty(), "no sync may create a custody_places row");
}

/// **The portfolio loop is the second, independent append path, and it
/// mints nothing either.** A holding the broker reports but that saw no
/// trade in the interval reaches this loop with no operation behind it at
/// all — and, since a position claim carries no custody field any more,
/// there is nothing here to register in the first place.
#[tokio::test]
async fn a_position_with_no_trade_in_the_interval_registers_no_custody() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let broker = FakeBroker {
        same_day_rows_keep_their_order: false,
        accounts: vec!["invented-one".to_owned()],
        requested_numbers: Mutex::new(Vec::new()),
        accounts_requests: AtomicUsize::new(0),
        moex_splits: false,
        source: SourceChannel {
            source: SourceId::new_random(),
            parser_version: ParserVersion("finam-api/1".to_owned()),
            document: None,
        },
        identity_scope: IdentityScope::Source,
        operations: Ok(ParsedOperations {
            has_out_of_interval_trade: false,
            report_backed_fills: Default::default(),
            fill_commission_orders: Vec::new(),
            journal: Vec::new(),
            pending_redemptions: Vec::new(),
            accepted: Vec::new(),
            quarantined: Vec::new(),
        }),
        portfolio: Ok(PortfolioSnapshot {
            as_of: PortfolioAsOf::Current,
            claims: vec![ControlClaim::PositionQuantity {
                instrument,
                quantity: iaam_core::money::Quantity(Dec::one()),
                at: BalancePoint::Closing,
            }],
            refused: Vec::new(),
            observed_on: None,
            positions: Vec::new(),
            observed_at: None,
            position_time: None,
        }),
    };

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("portfolio-only sync with no custody stated: {error}"));

    assert_eq!(outcome.assertions, 1);
    let places = services
        .directory
        .list_custody_places(owner)
        .await
        .expect("list custody places");
    assert!(places.is_empty(), "no sync may create a custody_places row");
}

#[tokio::test]
async fn account_scope_sync_records_same_source_identifier_for_two_accounts() {
    let owner = OwnerId::new_random();
    let source = SourceId::new_random();
    let instrument = InstrumentId::new_random();
    let first_account = AccountId::new_random();
    let second_account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, first_account, "Main");
        seed_account(store, owner, second_account, "Savings");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let first_operation = trade_without_custody(first_account, instrument);
    let second_operation = trade_without_custody(second_account, instrument);
    let make_broker = |operation| FakeBroker {
        same_day_rows_keep_their_order: false,
        accounts: vec!["invented-one".to_owned()],
        requested_numbers: Mutex::new(Vec::new()),
        accounts_requests: AtomicUsize::new(0),
        moex_splits: false,
        source: SourceChannel {
            source,
            parser_version: ParserVersion("account-scoped/1".to_owned()),
            document: None,
        },
        identity_scope: IdentityScope::Account,
        operations: Ok(ParsedOperations {
            has_out_of_interval_trade: false,
            report_backed_fills: Default::default(),
            fill_commission_orders: Vec::new(),
            journal: Vec::new(),
            pending_redemptions: Vec::new(),
            accepted: vec![operation],
            quarantined: Vec::new(),
        }),
        portfolio: Ok(PortfolioSnapshot {
            as_of: PortfolioAsOf::Current,
            claims: Vec::new(),
            refused: Vec::new(),
            observed_on: None,
            positions: Vec::new(),
            observed_at: None,
            position_time: None,
        }),
    };

    let first = sync_broker(
        &services,
        &principal(owner),
        &make_broker(first_operation),
        first_account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first account sync: {error}"));
    let second = sync_broker(
        &services,
        &principal(owner),
        &make_broker(second_operation),
        second_account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("second account sync: {error}"));

    assert_eq!(first.duplicates, 0);
    assert_eq!(second.duplicates, 0);
    assert_eq!(
        load(&services, owner)
            .await
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
            .count(),
        2
    );
}

#[tokio::test]
async fn api_and_report_trade_is_one_fact_and_independent_cash_is_accepted() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    // Declared: this place backs a fact appended directly below, outside
    // the sync under test, so the sync's own registration never reaches it.
    seed_custody(&services, owner, custody, "Test Custody").await;

    let operation = trade(account, instrument, custody);
    let report_source = SourceId::new_random();
    let existing = report_trade_event(owner, &operation, report_source);
    services
        .store
        .append_events(
            [
                vec![
                    existing.clone(),
                    report_cash_assertion(owner, account, report_source),
                ],
                report_opening_assertions(owner, account, report_source, None),
            ]
            .concat(),
            IdentityScope::Source,
        )
        .await
        .unwrap_or_else(|error| panic!("seed report: {error}"));

    let broker = api_with_claims(
        SourceId::new_random(),
        operation,
        vec![
            cash_opening_claim(),
            ControlClaim::CashBalance {
                currency: CurrencyCode::Rub,
                amount: PostedMinor::new(-10_000),
                at: BalancePoint::Closing,
            },
        ],
    );
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));

    assert_eq!(outcome.duplicates, 1);
    assert_eq!(outcome.possible_duplicates, 0);
    assert!(matches!(
        outcome.recorded.first(),
        Some(Verdict::Duplicate { existing: id }) if *id == existing.id
    ));
    // Two: the opening balance the source states as well as the closing one.
    assert_eq!(outcome.assertions, 2);
    assert_eq!(outcome.assertions_withheld, None);
    let events = load(&services, owner).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. }))
    );

    let ledger = iaam_core::reconciliation::ReconciliationLedger::build(&events)
        .unwrap_or_else(|error| panic!("ledger: {error}"));
    assert_eq!(
        ledger.status_for(
            account,
            date!(2026 - 03 - 15),
            iaam_core::reconciliation::Dimension::Cash,
        ),
        iaam_core::reconciliation::DimensionStatus::AcceptedIndependent,
    );
}

#[tokio::test]
async fn a_refused_commission_records_a_cash_gap_but_preserves_position_evidence() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    // Declared: this place backs a fact appended directly below, outside
    // the sync under test, so the sync's own registration never reaches it.
    seed_custody(&services, owner, custody, "Test Custody").await;

    let operation = trade(account, instrument, custody);
    let report_source = SourceId::new_random();
    let existing = report_trade_event(owner, &operation, report_source);
    services
        .store
        .append_events(
            [
                vec![
                    existing,
                    report_cash_assertion(owner, account, report_source),
                    report_position_assertion(owner, account, report_source, instrument),
                ],
                report_opening_assertions(owner, account, report_source, Some(instrument)),
            ]
            .concat(),
            IdentityScope::Source,
        )
        .await
        .unwrap_or_else(|error| panic!("seed report: {error}"));

    let api_source = SourceId::new_random();
    let mut broker = api_with_claims(
        api_source,
        operation,
        vec![
            cash_opening_claim(),
            position_opening_claim(instrument),
            ControlClaim::CashBalance {
                currency: CurrencyCode::Rub,
                amount: PostedMinor::new(-10_000),
                at: BalancePoint::Closing,
            },
            ControlClaim::PositionQuantity {
                instrument,
                quantity: iaam_core::money::Quantity(Dec::one()),
                at: BalancePoint::Closing,
            },
        ],
    );
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: broker
            .operations
            .as_ref()
            .expect("operations")
            .accepted
            .clone(),
        quarantined: vec![iaam_app::ports::Quarantined {
            raw: serde_json::json!({"commission": "too precise"}),
            reason: "commission cannot be represented".to_owned(),
            dimensions: dimensions(&[Dimension::Cash]),
        }],
    });

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));

    // Four: an opening and a closing figure for cash and for the holding.
    assert_eq!(outcome.assertions, 4);
    let events = load_all(&services, owner).await;
    let gap = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::ImportCoverageGap {
                period,
                dimensions,
                refused,
                ..
            } => Some((event, period, dimensions, refused)),
            _ => None,
        })
        .expect("coverage gap");
    assert_eq!(gap.1.from, date!(2026 - 03 - 01));
    assert_eq!(gap.1.to, date!(2026 - 03 - 31));
    assert_eq!(gap.2, &dimensions(&[Dimension::Cash]));
    assert_eq!(*gap.3, 1);
    assert_eq!(gap.0.provenance.source(), api_source);
    assert_eq!(gap.0.provenance.parser_version().0, "finam-api/1");

    let ledger = iaam_core::reconciliation::ReconciliationLedger::build(&events)
        .unwrap_or_else(|error| panic!("ledger: {error}"));
    assert_eq!(
        ledger.status_for(account, date!(2026 - 03 - 15), Dimension::Positions,),
        iaam_core::reconciliation::DimensionStatus::AcceptedIndependent
    );
    assert_ne!(
        ledger.status_for(account, date!(2026 - 03 - 15), Dimension::Cash),
        iaam_core::reconciliation::DimensionStatus::AcceptedIndependent
    );
}

/// A portfolio row the channel reported and this system could not turn into
/// a claim is set aside like a quarantined operation: it reaches the owner
/// in the sync's answer with its reason, the answer counts it, the readable
/// claims still import, and the row stands in the journal as a coverage gap
/// naming the positions dimension (iaam-vg8te.1.2).
#[tokio::test]
async fn a_refused_position_reaches_the_owner_counted_and_gapped() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let operation = trade_without_custody(account, instrument);
    let mut broker = api(account, SourceId::new_random(), operation);
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: Vec::new(),
        quarantined: Vec::new(),
    });
    broker.portfolio = Ok(PortfolioSnapshot {
        as_of: PortfolioAsOf::Current,
        claims: vec![cash_opening_claim()],
        refused: vec![iaam_app::ports::Quarantined {
            raw: serde_json::json!({"symbol": "SBER@MISX", "quantity": {"value": "10"}}),
            reason: "symbol SBER@MISX is not resolved to an instrument".to_owned(),
            dimensions: dimensions(&[Dimension::Positions]),
        }],
        observed_on: None,

        positions: Vec::new(),
        observed_at: None,
        position_time: None,
    });

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));

    // The set-aside row reaches the owner in the sync's answer, with its
    // reason.
    assert!(
        outcome.recorded.iter().any(|verdict| matches!(
            verdict,
            Verdict::Quarantined { reason }
                if reason.contains("not resolved to an instrument")
        )),
        "{:?}",
        outcome.recorded
    );
    // The answer counts every row set aside.
    assert_eq!(outcome.set_aside, 1);
    // And the queue's stable reason names that, not the rows themselves.
    assert_eq!(outcome.partial_reason(), Some("rows_set_aside"));
    // The readable claim still imported.
    assert_eq!(outcome.assertions, 1);
    // And the row stands in the journal as a coverage gap naming positions.
    let events = load_all(&services, owner).await;
    let gap = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::ImportCoverageGap {
                dimensions,
                refused,
                ..
            } => Some((dimensions, refused)),
            _ => None,
        })
        .expect("coverage gap");
    assert_eq!(gap.0, &dimensions(&[Dimension::Positions]));
    assert_eq!(*gap.1, 1);
}

#[tokio::test]
async fn repeating_refused_sync_appends_one_coverage_gap() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let operation = trade_without_custody(account, instrument);
    let mut broker = api(account, SourceId::new_random(), operation);
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: broker
            .operations
            .as_ref()
            .expect("operations")
            .accepted
            .clone(),
        quarantined: vec![iaam_app::ports::Quarantined {
            raw: serde_json::Value::Null,
            reason: "commission cannot be represented".to_owned(),
            dimensions: dimensions(&[Dimension::Cash]),
        }],
    });

    let first = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first refused sync: {error}"));
    let second = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("second refused sync: {error}"));

    assert_eq!(first.assertions, 1);
    assert_eq!(second.assertions, 0);
    assert_eq!(
        load_all(&services, owner)
            .await
            .iter()
            .filter(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. }))
            .count(),
        1
    );
}

/// A sync whose every row is refused and whose portfolio is withheld writes one
/// coverage gap and nothing else, so the account's data-coverage dates — the
/// global bounds and the per-account ones — do not move: a gap says an attempt
/// refused rows, which is the opposite of a day the account's data covers
/// (iaam-y07x).
#[tokio::test]
async fn a_gap_only_sync_does_not_move_the_coverage_dates() {
    let owner = OwnerId::new_random();
    let covered = AccountId::new_random();
    let gap_only = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    // A day past the interval: the channel reports its present portfolio, so
    // the answer describes another day, is withheld, and only the gap is
    // written.
    let services = services_with(date!(2026 - 04 - 01), |store| {
        seed_account(store, owner, covered, "Main");
        seed_account(store, owner, gap_only, "Savings");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let covered_broker = api(
        covered,
        SourceId::new_random(),
        trade_without_custody(covered, instrument),
    );
    sync_broker(
        &services,
        &principal(owner),
        &covered_broker,
        covered,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("covered account sync: {error}"));

    let mut refused_broker = api(
        gap_only,
        SourceId::new_random(),
        trade_without_custody(gap_only, instrument),
    );
    refused_broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: Vec::new(),
        quarantined: vec![iaam_app::ports::Quarantined {
            raw: serde_json::json!({"operationId": "invented-1", "payment": {"units": "1", "nano": 5}}),
            reason: "payment has a fraction below the currency's smallest unit".to_owned(),
            dimensions: dimensions(&[Dimension::Cash]),
        }],
    });
    let gap_sync = sync_broker(
        &services,
        &principal(owner),
        &refused_broker,
        gap_only,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("refused account sync: {error}"));
    assert_eq!(gap_sync.assertions, 0);
    assert_eq!(
        gap_sync.assertions_withheld,
        Some(AssertionsWithheld::PortfolioDescribesAnotherDay {
            as_of: date!(2026 - 04 - 01)
        })
    );

    let events = load_all(&services, owner).await;
    let trade_day = events
        .iter()
        .find_map(|event| match event.kind {
            EventKind::Trade { .. } => event.dates.effective_date(),
            _ => None,
        })
        .expect("the covered account's trade");
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. }))
            .count(),
        1,
        "the attempt left one gap"
    );

    let rules = RuleRegistry::with_defaults();
    let contour = ContourDefinition::new(
        ContourId::new_random(),
        ContourVersion(1),
        [covered, gap_only],
    );
    let context = ProjectionContext {
        contour: &contour,
        rules: &rules,
        lot_rule: LotRuleVersion(1),
        instrument_kinds: &std::collections::BTreeMap::new(),
    };
    let projection =
        project(&events, &context).unwrap_or_else(|error| panic!("projection: {error}"));
    let coverage = projection.state().coverage();
    assert_eq!(coverage.first_event(), Some(trade_day));
    assert_eq!(
        coverage.last_event(),
        Some(trade_day),
        "a refused attempt is not a day the journal's data reaches"
    );
    assert_eq!(coverage.first_event_for(covered), Some(trade_day));
    assert_eq!(
        coverage.first_event_for(gap_only),
        None,
        "an account whose only event is a gap covers no day"
    );

    // The store's own account bounds already answer this way; the projection is
    // what a report reads, and it must agree.
    let activity = services
        .store
        .list_account_activity(owner)
        .await
        .unwrap_or_else(|error| panic!("account activity: {error}"));
    let refused = activity
        .iter()
        .find(|row| row.account == gap_only)
        .expect("the account whose attempt refused every row");
    assert!(!refused.has_business_fact);
    assert_eq!(refused.first_effective_date, None);
    assert_eq!(refused.last_effective_date, None);
}

/// A sync that records **only a control assertion** moves no data-coverage
/// date, for the same reason a gap does not: an assertion is a claim about a
/// point, not a day the account's data reaches (iaam-y07x). Two separate cases
/// and not one: the gap was already excluded, and the projection used to count
/// the assertion the store's own bounds leave out, so a report started from the
/// last day of a period whose rows had all been refused.
#[tokio::test]
async fn an_assertion_only_sync_does_not_move_the_coverage_dates() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });

    let mut broker = api(
        account,
        SourceId::new_random(),
        trade_without_custody(account, InstrumentId::new_random()),
    );
    // No operations at all, and a portfolio that answers: the attempt writes
    // its control assertions and nothing else.
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: Vec::new(),
        quarantined: Vec::new(),
    });
    broker.portfolio = Ok(PortfolioSnapshot {
        as_of: PortfolioAsOf::Current,
        claims: vec![cash_opening_claim()],
        refused: Vec::new(),
        positions: Vec::new(),
        observed_at: None,
        observed_on: None,
        position_time: None,
    });

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("assertion-only sync: {error}"));
    assert_eq!(outcome.assertions, 1, "the attempt states one assertion");

    let events = load_all(&services, owner).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::ControlAssertion { .. }))
            .count(),
        1,
        "the assertion the test is about is in the journal"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. })),
        "and the attempt refused no rows, so there is no gap beside it"
    );

    let rules = RuleRegistry::with_defaults();
    let contour = ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [account]);
    let context = ProjectionContext {
        contour: &contour,
        rules: &rules,
        lot_rule: LotRuleVersion(1),
        instrument_kinds: &std::collections::BTreeMap::new(),
    };
    let projection =
        project(&events, &context).unwrap_or_else(|error| panic!("projection: {error}"));
    let coverage = projection.state().coverage();
    assert_eq!(
        coverage.first_event(),
        None,
        "an assertion is not a day the journal's data reaches"
    );
    assert_eq!(coverage.last_event(), None);
    assert_eq!(
        coverage.first_event_for(account),
        None,
        "nor a day this account's data reaches"
    );

    // The store's bounds answer the same way, which is what the projection is
    // being kept in step with.
    let activity = services
        .store
        .list_account_activity(owner)
        .await
        .unwrap_or_else(|error| panic!("account activity: {error}"));
    let stated = activity
        .iter()
        .find(|row| row.account == account)
        .expect("the account the assertion was about");
    assert!(!stated.has_business_fact);
    assert_eq!(stated.first_effective_date, None);
    assert_eq!(stated.last_effective_date, None);
}

/// A T-Invest that answers each RPC from the path in the request URL: the
/// accounts listing, one empty operations page, and one portfolio answer.
struct ScriptedTinvest {
    accounts: &'static str,
    operations: &'static str,
    portfolio: String,
}

impl Transport for ScriptedTinvest {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let url = request.url();
        let description;
        let body = if url.ends_with("InstrumentsService/GetInstrumentBy") {
            description = invented_description(request);
            description.as_str()
        } else if url.ends_with("InstrumentsService/CurrencyBy") {
            description = invented_currency_description(request);
            description.as_str()
        } else if url.ends_with("UsersService/GetAccounts") {
            self.accounts
        } else if url.ends_with("OperationsService/GetOperationsByCursor") {
            self.operations
        } else if url.ends_with("OperationsService/GetPortfolio") {
            self.portfolio.as_str()
        } else {
            return Err(HttpError::Network);
        };
        Ok(HttpResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            retry_after: None,
            ..Default::default()
        })
    }
}

/// A refused T-Invest currency row is cash, never a position: the row whose
/// quantity cannot be read stands in the journal as a coverage gap naming
/// Cash only, the readable RUB row beside it still imports, and the
/// reconciliation evidence from the same attempt does not confirm Cash —
/// while the readable security row still lets positions reconcile
/// (iaam-vg8te.1.2).
#[tokio::test]
async fn a_refused_t_invest_cash_row_gaps_cash_instead_of_positions() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    // Declared: this place backs a fact appended directly below, outside
    // the sync under test, so the sync's own registration never reaches it.
    seed_custody(&services, owner, custody, "Test Custody").await;

    // An independent report states the trade and both closing figures the
    // readable rows will state too — cash spent ten thousand, the holding
    // one share — so both dimensions would reconcile if every broker row
    // had been readable.
    let operation = trade(account, instrument, custody);
    let report_source = SourceId::new_random();
    services
        .store
        .append_events(
            [
                vec![
                    report_trade_event(owner, &operation, report_source),
                    report_cash_assertion(owner, account, report_source),
                    report_position_assertion(owner, account, report_source, instrument),
                ],
                report_opening_assertions(owner, account, report_source, Some(instrument)),
            ]
            .concat(),
            IdentityScope::Source,
        )
        .await
        .unwrap_or_else(|error| panic!("seed report: {error}"));

    let portfolio = format!(
        r#"{{"positions":[
            {{
                "instrumentType": "currency",
                "quantity": {{"units": "-100", "nano": 0}},
                "positionUid": "aaaaaaaa-0000-0000-0000-0000000000c1",
                "instrumentUid": "bbbbbbbb-0000-0000-0000-0000000000c2",
                "currentPrice": {{"units": "1", "nano": 0, "currency": "rub"}},
                "averagePositionPrice": {{"units": "1", "nano": 0, "currency": "rub"}}
            }},
            {{
                "instrumentType": "currency",
                "quantity": {{"nano": 500000000}},
                "positionUid": "aaaaaaaa-0000-0000-0000-0000000000c3",
                "instrumentUid": "bbbbbbbb-0000-0000-0000-0000000000c4",
                "currentPrice": {{"units": "1", "nano": 0, "currency": "rub"}}
            }},
            {{
                "instrumentType": "share",
                "quantity": {{"units": "1", "nano": 0}},
                "positionUid": "aaaaaaaa-0000-0000-0000-0000000000c5",
                "instrumentUid": "{instrument_uid}",
                "blocked": false
            }}
        ]}}"#,
        instrument_uid = instrument.inner(),
    );
    let channel = channel_over(
        ScriptedTinvest {
            accounts: r#"{"accounts":[{"id":"solo"}]}"#,
            operations: r#"{"hasNext":false,"items":[]}"#,
            portfolio,
        },
        &services,
    );

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));

    // The malformed currency row still taints cash only. A receipt does not
    // turn the readable rows into independent closing assertions, so the
    // security row is withheld; the readable currency row is still a cash
    // observation this sync made, and it is recorded rather than dropped with
    // the position claims. Nothing about the day's close is affirmed, and the
    // refused row stays an open question.
    assert_eq!(outcome.set_aside, 1, "{:?}", outcome.recorded);
    assert_eq!(outcome.assertions, 1, "{:?}", outcome.recorded);
    assert_eq!(
        outcome.assertions_withheld.map(AssertionsWithheld::code),
        Some("portfolio_observation_not_closing")
    );
    let events = load_all(&services, owner).await;
    let gap = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::ImportCoverageGap {
                dimensions,
                refused,
                ..
            } => Some((dimensions, refused)),
            _ => None,
        })
        .expect("coverage gap");
    assert_eq!(gap.0, &dimensions(&[Dimension::Cash]));
    assert_eq!(*gap.1, 1);

    let ledger = iaam_core::reconciliation::ReconciliationLedger::build(&events)
        .unwrap_or_else(|error| panic!("ledger: {error}"));
    for dimension in [Dimension::Positions, Dimension::Cash] {
        assert_ne!(
            ledger.status_for(account, date!(2026 - 03 - 15), dimension),
            iaam_core::reconciliation::DimensionStatus::AcceptedIndependent
        );
    }
    let observation = iaam_app::scenarios::broker_snapshot::broker_portfolio_snapshot(
        &services,
        &principal(owner),
        account,
        broker_code().as_str(),
    )
    .await
    .unwrap();
    assert_eq!(
        observation.comparisons[&instrument].status.code(),
        "incomparable"
    );
}

/// A refused row of a real T-Invest channel over the scripted transport
/// reaches the owner as a question he can act on: the reconciliation report
/// carries the row with the reason it was set aside and the row as it
/// arrived, and a later sync of the same range through the same channel that
/// imports the row settles the question so its reason no longer appears
/// (iaam-vg8te.1.2).
#[tokio::test]
async fn a_refused_row_reaches_the_owner_and_an_unproven_read_does_not_settle_it() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    // One channel identity shared by both syncs below: the second may settle
    // the first's refusal only because it speaks for the same source.
    let source = SourceId::new_random();

    // The first sync is handed a currency row whose quantity cannot be read
    // (it states a nano without its units) beside a readable security row: the
    // currency row is set aside with its reason and original JSON, the
    // security row still imports.
    let channel = channel_over_with(
        ScriptedTinvest {
            accounts: r#"{"accounts":[{"id":"solo"}]}"#,
            operations: r#"{"hasNext":false,"items":[]}"#,
            portfolio: format!(
                r#"{{"positions":[
                    {{
                        "instrumentType": "currency",
                        "quantity": {{"nano": 500000000}},
                        "positionUid": "aaaaaaaa-0000-0000-0000-0000000000c3",
                        "instrumentUid": "bbbbbbbb-0000-0000-0000-0000000000c4",
                        "currentPrice": {{"units": "1", "nano": 0, "currency": "rub"}}
                    }},
                    {{
                        "instrumentType": "share",
                        "quantity": {{"units": "1", "nano": 0}},
                        "positionUid": "aaaaaaaa-0000-0000-0000-0000000000c5",
                        "instrumentUid": "{instrument_uid}",
                        "blocked": false
                    }}
                ]}}"#,
                instrument_uid = instrument.inner(),
            ),
        },
        source,
        &services,
    );

    let first = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first sync: {error}"));
    // One row refused, one row imported.
    assert_eq!(first.set_aside, 1, "{:?}", first.recorded);

    // The store now holds the row as the owner's question: key, reason and
    // the original payload, under the channel's own source identity.
    let source_text = source.inner().to_string();
    let open = services
        .store
        .list_open_sync_refusals(
            owner,
            account,
            &source_text,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap_or_else(|error| panic!("list refusals: {error}"));
    assert_eq!(open.len(), 1, "one set-aside row, one question");
    assert!(!open[0].reason.is_empty(), "{:?}", open[0]);
    let payload: serde_json::Value = serde_json::from_str(&open[0].payload)
        .unwrap_or_else(|error| panic!("stored payload is JSON: {error}"));
    assert_eq!(payload["instrumentType"], "currency");

    // The owner-facing read — the reconciliation report for the period —
    // carries the refusal with its reason and the row as it arrived.
    let report = iaam_app::scenarios::reconciliation::report(
        &services,
        &principal(owner),
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("report: {error}"));
    let action = report
        .actions
        .iter()
        .find(|action| action.kind() == iaam_app::actions::ActionKind::CoverageGapUnrepaired)
        .unwrap_or_else(|| panic!("no coverage gap action in {report:#?}"));
    assert!(
        action.reason().contains(&open[0].reason),
        "the reason reaches the owner: {}",
        action.reason()
    );
    assert!(
        action.reason().contains(&open[0].payload),
        "the payload reaches the owner: {}",
        action.reason()
    );

    // The second sync can read the row but cannot verify a current position
    // cut. It must not settle the outstanding refusal on the strength of receipt.
    let fixed = channel_over_with(
        ScriptedTinvest {
            accounts: r#"{"accounts":[{"id":"solo"}]}"#,
            operations: r#"{"hasNext":false,"items":[]}"#,
            portfolio: format!(
                r#"{{"positions":[
                    {{
                        "instrumentType": "currency",
                        "quantity": {{"units": "-100", "nano": 0}},
                        "positionUid": "aaaaaaaa-0000-0000-0000-0000000000c3",
                        "instrumentUid": "bbbbbbbb-0000-0000-0000-0000000000c4",
                        "currentPrice": {{"units": "1", "nano": 0, "currency": "rub"}}
                    }},
                    {{
                        "instrumentType": "share",
                        "quantity": {{"units": "1", "nano": 0}},
                        "positionUid": "aaaaaaaa-0000-0000-0000-0000000000c5",
                        "instrumentUid": "{instrument_uid}",
                        "blocked": false
                    }}
                ]}}"#,
                instrument_uid = instrument.inner(),
            ),
        },
        source,
        &services,
    );
    let second = sync_broker(
        &services,
        &principal(owner),
        &fixed,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("second sync: {error}"));
    assert_eq!(second.set_aside, 0, "{:?}", second.recorded);

    let still_open = services
        .store
        .list_open_sync_refusals(
            owner,
            account,
            &source_text,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap_or_else(|error| panic!("list refusals after the second sync: {error}"));
    assert_eq!(still_open, open);

    let after = iaam_app::scenarios::reconciliation::report(
        &services,
        &principal(owner),
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("report after the second sync: {error}"));
    let action = after
        .actions
        .iter()
        .find(|action| action.kind() == iaam_app::actions::ActionKind::CoverageGapUnrepaired)
        .expect("the refusal still needs evidence");
    assert!(action.reason().contains(&open[0].reason));
    assert!(action.reason().contains(&open[0].payload));
}

/// A sync that never re-read the portfolio settles nothing, however wide its
/// interval (iaam-vg8te.1.2).
///
/// The position refusal recorded by a full March 1–31 sync is a record whose
/// whole interval a later March 1–31 sync covers — but that later sync had an
/// out-of-interval trade, so its portfolio was never fetched, its assertions
/// were withheld, and the refused row's absence from its refusal list proves
/// nothing. Settling on such a sync would close the owner's question on
/// silence.
#[tokio::test]
async fn a_partial_sync_never_settles_an_existing_refusal() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    // One channel identity for both syncs: only the same source could ever
    // settle the first sync's question.
    let source = SourceId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    // First sync: full, and one refused position. The row becomes the
    // owner's question for the whole March interval.
    let mut first_broker = api(account, source, trade_without_custody(account, instrument));
    first_broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: Vec::new(),
        quarantined: Vec::new(),
    });
    first_broker.portfolio = Ok(PortfolioSnapshot {
        as_of: PortfolioAsOf::Current,
        claims: vec![cash_opening_claim()],
        refused: vec![iaam_app::ports::Quarantined {
            raw: serde_json::json!({ "symbol": "SBER@MISX", "quantity": { "value": "10" } }),
            reason: "symbol SBER@MISX is not resolved to an instrument".to_owned(),
            dimensions: dimensions(&[Dimension::Positions]),
        }],
        observed_on: None,

        positions: Vec::new(),
        observed_at: None,
        position_time: None,
    });
    let first = sync_broker(
        &services,
        &principal(owner),
        &first_broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first sync: {error}"));
    assert_eq!(first.set_aside, 1, "{:?}", first.recorded);

    let source_text = source.inner().to_string();
    let open = services
        .store
        .list_open_sync_refusals(
            owner,
            account,
            &source_text,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap_or_else(|error| panic!("list refusals: {error}"));
    assert_eq!(open.len(), 1, "one set-aside row, one question");

    // Second sync: same channel, same interval — but an operation dated
    // outside it, which withholds the portfolio (snapshot None) and the
    // assertions. Nothing is refused, and the portfolio rows were never
    // re-read, so the first sync's question must stay open.
    let mut operation = trade_without_custody(account, instrument);
    operation.dates.trade = Some(date!(2026 - 04 - 02));
    let second_broker = api(account, source, operation);
    let second = sync_broker(
        &services,
        &principal(owner),
        &second_broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("second sync: {error}"));
    assert_eq!(second.set_aside, 0, "{:?}", second.recorded);
    assert_eq!(second.assertions, 0);
    assert_eq!(second.assertions_withheld, None);

    let still_open = services
        .store
        .list_open_sync_refusals(
            owner,
            account,
            &source_text,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap_or_else(|error| panic!("list refusals after the partial sync: {error}"));
    assert_eq!(
        still_open.len(),
        1,
        "a sync that never re-read the portfolio must not settle the position question"
    );
    assert_eq!(still_open[0].row_key, open[0].row_key);
}

#[tokio::test]
async fn a_later_refusal_widens_the_existing_gap_for_reconciliation() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    // Declared: this place backs a fact appended directly below, outside
    // the sync under test, so the sync's own registration never reaches it.
    seed_custody(&services, owner, custody, "Test Custody").await;

    let operation = trade(account, instrument, custody);
    let report_source = SourceId::new_random();
    services
        .store
        .append_events(
            [
                vec![
                    report_trade_event(owner, &operation, report_source),
                    report_cash_assertion(owner, account, report_source),
                    report_position_assertion(owner, account, report_source, instrument),
                ],
                report_opening_assertions(owner, account, report_source, Some(instrument)),
            ]
            .concat(),
            IdentityScope::Source,
        )
        .await
        .unwrap_or_else(|error| panic!("seed report: {error}"));

    let api_source = SourceId::new_random();
    let mut broker = api_with_claims(
        api_source,
        operation,
        vec![
            cash_opening_claim(),
            position_opening_claim(instrument),
            ControlClaim::CashBalance {
                currency: CurrencyCode::Rub,
                amount: PostedMinor::new(-10_000),
                at: BalancePoint::Closing,
            },
            ControlClaim::PositionQuantity {
                instrument,
                quantity: iaam_core::money::Quantity(Dec::one()),
                at: BalancePoint::Closing,
            },
        ],
    );
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: broker
            .operations
            .as_ref()
            .expect("operations")
            .accepted
            .clone(),
        quarantined: vec![iaam_app::ports::Quarantined {
            raw: serde_json::Value::Null,
            reason: "commission cannot be represented".to_owned(),
            dimensions: dimensions(&[Dimension::Cash]),
        }],
    });

    sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first sync: {error}"));
    let first_events = load_all(&services, owner).await;
    let first_ledger = iaam_core::reconciliation::ReconciliationLedger::build(&first_events)
        .unwrap_or_else(|error| panic!("first ledger: {error}"));
    assert_eq!(
        first_ledger.status_for(account, date!(2026 - 03 - 15), Dimension::Positions),
        iaam_core::reconciliation::DimensionStatus::AcceptedIndependent
    );

    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: broker
            .operations
            .as_ref()
            .expect("operations")
            .accepted
            .clone(),
        quarantined: vec![
            iaam_app::ports::Quarantined {
                raw: serde_json::Value::Null,
                reason: "commission cannot be represented".to_owned(),
                dimensions: dimensions(&[Dimension::Cash]),
            },
            iaam_app::ports::Quarantined {
                raw: serde_json::Value::Null,
                reason: "inbound securities transfer".to_owned(),
                dimensions: dimensions(&[Dimension::Positions, Dimension::TaxBasis]),
            },
        ],
    });
    sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("widening sync: {error}"));

    let events = load_all(&services, owner).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. }))
            .count(),
        2
    );
    let ledger = iaam_core::reconciliation::ReconciliationLedger::build(&events)
        .unwrap_or_else(|error| panic!("widened ledger: {error}"));
    assert_ne!(
        ledger.status_for(account, date!(2026 - 03 - 15), Dimension::Positions),
        iaam_core::reconciliation::DimensionStatus::AcceptedIndependent
    );
}

#[tokio::test]
async fn a_keyless_fingerprint_match_is_set_aside_rather_than_written() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    // Declared: this place backs a fact appended directly below, outside
    // the sync under test, so the sync's own registration never reaches it.
    seed_custody(&services, owner, custody, "Test Custody").await;

    let mut operation = trade(account, instrument, custody);
    operation.source_operation_id = None;
    let report_source = SourceId::new_random();
    let existing = report_trade_event(owner, &operation, report_source);
    services
        .store
        .append_events(vec![existing.clone()], IdentityScope::Source)
        .await
        .unwrap_or_else(|error| panic!("seed report: {error}"));

    let broker = api(account, SourceId::new_random(), operation);
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));

    assert_eq!(outcome.possible_duplicates, 0);
    // The row names no identity of its own and the channel states no order for
    // identical rows, so the fingerprint match is a hint and not an identity:
    // it is refused with its reason, which is what asks the owner to settle it
    // (ADR 0042 point 4). Writing it would have recorded one line twice.
    let Verdict::Quarantined { reason } = &outcome.recorded[0] else {
        panic!(
            "a keyless ambiguous row is set aside, not written: {:?}",
            outcome.recorded[0]
        );
    };
    assert!(
        reason.contains("no identity of its own"),
        "the refusal says why the row could not be placed: {reason}"
    );
    let events = load(&services, owner).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. })),
        "the set-aside row is disclosed as a gap beside the refusal"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::Trade { .. }) && event.id != existing.id),
        "no second copy of the line enters the journal"
    );
}

#[tokio::test]
async fn a_renumbered_operation_is_recorded_as_a_possible_duplicate() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    // Declared: this place backs a fact appended directly below, outside
    // the sync under test, so the sync's own registration never reaches it.
    seed_custody(&services, owner, custody, "Test Custody").await;

    let mut operation = trade(account, instrument, custody);
    operation.source_operation_id = Some("REN_NUMBERED-2".to_owned());
    // Unlike distinct keys within one API channel, different source IDs leave
    // this report/API fingerprint match ambiguous, even with both keys present.
    let report_source = SourceId::new_random();
    let existing = report_trade_event(owner, &operation, report_source);
    services
        .store
        .append_events(vec![existing.clone()], IdentityScope::Source)
        .await
        .unwrap_or_else(|error| panic!("seed report: {error}"));
    assert_ne!(
        operation.source_operation_id.as_deref(),
        existing.provenance.source_operation_id()
    );

    let amount_values = match &operation.kind {
        OperationKind::Buy {
            gross_minor,
            fee_minor,
            ..
        } => [Some(*gross_minor), *fee_minor],
        _ => panic!("fixture must be a trade"),
    };
    let _log = iaam_app::test_log::Log::capture(tracing::Level::DEBUG);
    let broker = api(account, SourceId::new_random(), operation);
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));

    assert_eq!(outcome.possible_duplicates, 1);
    let Verdict::PossibleDuplicate { event, of, level } = &outcome.recorded[0] else {
        panic!(
            "expected possible duplicate verdict: {:?}",
            outcome.recorded[0]
        );
    };
    assert_ne!(*event, existing.id);
    assert_eq!(*of, existing.id);
    assert_eq!(*level, DedupLevel::Probabilistic);
    assert!(
        load(&services, owner)
            .await
            .iter()
            .any(|record| record.id == *event),
        "possible duplicate event must be recorded"
    );

    let logs = _log.text();
    let line = logs
        .lines()
        .find(|line| {
            line.contains("verdict=\"possible_duplicate\"") && line.contains("matched_fields=")
        })
        .unwrap_or_else(|| panic!("missing possible duplicate diagnostic: {logs}"));
    for field in [
        "dedup_level=5",
        "rule=\"fingerprint_across_sources\"",
        "match_basis=\"canonical_fingerprint\"",
        "REN_NUMBERED-2",
        "matched_fields=",
        "account",
        "dates.trade",
        "kind.Buy.instrument",
        "kind.Buy.gross_minor",
        "kind.Buy.currency",
    ] {
        assert!(line.contains(field), "missing {field}: {line}");
    }
    assert!(
        !line.contains("dates.paid"),
        "absent date must not be claimed: {line}"
    );
    assert!(
        !line.contains("kind.Buy.basis_fee"),
        "absent fee must not be claimed: {line}"
    );
    for amount in amount_values.into_iter().flatten() {
        assert!(
            !line.contains(&amount.to_string()),
            "amount value leaked: {line}"
        );
    }
}

#[tokio::test]
async fn mixed_sync_counts_possible_duplicates_separately_from_duplicates() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let fresh_instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
        seed_instrument(store, fresh_instrument, "FRESHSHARE");
    });
    // Declared: this place backs a fact appended directly below, outside
    // the sync under test, so the sync's own registration never reaches it.
    seed_custody(&services, owner, custody, "Test Custody").await;

    let duplicate = trade(account, instrument, custody);
    let existing = report_trade_event(owner, &duplicate, SourceId::new_random());
    services
        .store
        .append_events(vec![existing.clone()], IdentityScope::Source)
        .await
        .unwrap_or_else(|error| panic!("seed report: {error}"));

    let mut possible = duplicate.clone();
    // A **keyed** row: the renumbering is an identity, and the fingerprint
    // match against a fact from an independent source stays a hint beside it.
    possible.source_operation_id = Some("RENUMBERED-1".to_owned());
    let mut fresh = trade_without_custody(account, fresh_instrument);
    fresh.source_operation_id = Some("FRESH-1".to_owned());
    let mut broker = api(account, SourceId::new_random(), possible.clone());
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: vec![possible, duplicate, fresh],
        quarantined: Vec::new(),
    });

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));

    assert_eq!(outcome.possible_duplicates, 1);
    assert_eq!(outcome.duplicates, 1);
    assert!(matches!(
        outcome.recorded.first(),
        Some(Verdict::PossibleDuplicate { of, .. }) if *of == existing.id
    ));
    assert!(matches!(
        outcome.recorded.get(1),
        Some(Verdict::Duplicate { existing: id }) if *id == existing.id
    ));
    assert!(matches!(
        outcome.recorded.get(2),
        Some(Verdict::Provisional { .. })
    ));
    assert_eq!(load(&services, owner).await.len(), 4);
}

/// A row that names neither a source identifier nor a key of its own has no
/// identity to be recognised by, so a repeat of the answer that carried it used
/// to record it again. Where the channel states that its identical rows keep one
/// order inside a day, the row is given the occurrence key that order implies,
/// and the repeat answers `duplicate` (ADR 0042 point 4, iaam-mkbfh.2).
#[tokio::test]
async fn a_keyless_row_of_a_channel_that_states_its_order_is_recorded_once_by_a_repeat() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let mut operation = trade_without_custody(account, instrument);
    operation.source_operation_id = None;
    operation.idempotency_key = None;
    let mut broker = api(account, SourceId::new_random(), operation);
    broker.same_day_rows_keep_their_order = true;

    let first = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first sync: {error}"));
    let recorded = match first.recorded.first() {
        Some(Verdict::Provisional { event }) => *event,
        other => panic!("the keyless row is recorded the first time: {other:?}"),
    };
    assert_eq!(first.duplicates, 0);
    assert_eq!(first.possible_duplicates, 0);

    let second = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("repeat sync: {error}"));

    assert_eq!(
        second.possible_duplicates, 0,
        "the repeat is recognised, not left as a hint: {:?}",
        second.recorded
    );
    assert!(
        second
            .recorded
            .contains(&Verdict::Duplicate { existing: recorded }),
        "the repeat answers with the row the first sync recorded: {:?}",
        second.recorded
    );
    let trades: Vec<_> = load_all(&services, owner)
        .await
        .into_iter()
        .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
        .collect();
    assert_eq!(trades.len(), 1, "the row is recorded once: {trades:?}");
}

/// Two identical rows of one statement are two operations, not one: the second
/// occurrence has its own key, so both are kept and a repeat of the statement
/// recognises both rather than guessing between them (ADR 0042 point 4).
#[tokio::test]
async fn two_identical_keyless_rows_of_one_statement_are_both_kept() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let mut operation = trade_without_custody(account, instrument);
    operation.source_operation_id = None;
    operation.idempotency_key = None;
    let mut broker = api(account, SourceId::new_random(), operation.clone());
    broker.same_day_rows_keep_their_order = true;
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: vec![operation.clone(), operation],
        quarantined: Vec::new(),
    });

    let first = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first sync: {error}"));
    assert_eq!(
        first.possible_duplicates, 0,
        "two occurrences of one row are not each other's hint: {:?}",
        first.recorded
    );
    let trades: Vec<EventId> = load_all(&services, owner)
        .await
        .into_iter()
        .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
        .map(|event| event.id)
        .collect();
    assert_eq!(trades.len(), 2, "both identical rows are kept: {trades:?}");

    let second = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("repeat sync: {error}"));
    assert_eq!(second.possible_duplicates, 0, "{:?}", second.recorded);
    for trade in &trades {
        assert!(
            second
                .recorded
                .contains(&Verdict::Duplicate { existing: *trade }),
            "the repeat recognises the row it recorded: {trade:?} {:?}",
            second.recorded
        );
    }
    assert_eq!(
        load_all(&services, owner)
            .await
            .into_iter()
            .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
            .count(),
        2,
        "the repeat keeps the two rows and writes no third"
    );
}

/// A channel that states no order leaves its keyless row exactly as §10.6 has
/// it: the repeat is a hint the owner settles, never a key this system guessed.
/// This is the guard on the derivation above — it must stay conditional.
#[tokio::test]
async fn a_keyless_row_of_a_channel_without_a_stated_order_stays_a_hint() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let mut operation = trade_without_custody(account, instrument);
    operation.source_operation_id = None;
    operation.idempotency_key = None;
    let broker = api(account, SourceId::new_random(), operation);

    sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first sync: {error}"));
    let second = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("repeat sync: {error}"));

    assert_eq!(
        second.possible_duplicates, 0,
        "the ambiguity is not written as a fact: {:?}",
        second.recorded
    );
    // ADR 0042 point 4: the row names no identity and the channel states no
    // order, so the second answer's identical row is a hint and not an identity.
    // It is set aside with its reason — the owner is told, and the line is not
    // recorded twice — instead of entering the journal as a second fact wearing
    // a `possible_duplicate` verdict.
    assert!(
        matches!(
            second.recorded.first(),
            Some(Verdict::Quarantined { reason }) if reason.contains("no identity of its own")
        ),
        "the repeat is set aside with its reason: {:?}",
        second.recorded
    );
    let events = load_all(&services, owner).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
            .count(),
        1,
        "the repeat does not record the line a second time"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. })),
        "and the set-aside row is disclosed as a gap"
    );
}

#[tokio::test]
async fn corrected_parser_records_new_assertion_while_document_hash_stays_parser_independent() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let operation = trade_without_custody(account, instrument);
    let mut broker = api(account, SourceId::new_random(), operation);

    let first = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first sync: {error}"));

    broker.source.parser_version = ParserVersion("finam-api/2".to_owned());
    let second = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("corrected parser sync: {error}"));

    assert_eq!(first.assertions, 1);
    assert_eq!(second.assertions, 1);
    assert_eq!(second.duplicates, 1);
    assert!(matches!(
        second.recorded.last(),
        Some(Verdict::Provisional { .. })
    ));

    let events = load_all(&services, owner).await;
    let assertions: Vec<&Event> = events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::ControlAssertion { .. }))
        .collect();
    assert_eq!(assertions.len(), 2);
    assert_eq!(
        assertions[0].provenance.raw_hash(),
        assertions[1].provenance.raw_hash(),
        "reparsing changes the parser version, not the source document"
    );
}

#[tokio::test]
async fn repeating_sync_is_idempotent_for_operations_and_assertions() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let operation = trade_without_custody(account, instrument);
    let broker = api(account, SourceId::new_random(), operation);
    let first = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first sync: {error}"));
    let second = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("second sync: {error}"));

    assert_eq!(first.assertions, 1);
    assert_eq!(second.duplicates, 2);
    assert_eq!(second.assertions, 0);
    assert_eq!(load(&services, owner).await.len(), 2);
}

#[tokio::test]
async fn partial_operations_record_control_assertion_and_coverage_gap() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let operation = trade_without_custody(account, instrument);
    let mut broker = api(account, SourceId::new_random(), operation);
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: broker
            .operations
            .as_ref()
            .unwrap_or_else(|error| panic!("operations: {error}"))
            .accepted
            .clone(),
        quarantined: vec![iaam_app::ports::Quarantined {
            raw: serde_json::json!({"row": "bad"}),
            reason: "incomplete export".to_owned(),
            dimensions: dimensions(&[Dimension::Cash]),
        }],
    });

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("partial sync: {error}"));

    assert_eq!(outcome.assertions, 1);
    assert_eq!(load(&services, owner).await.len(), 3);
}

#[tokio::test]
async fn a_transfer_refusal_becomes_a_quarantined_verdict_without_losing_other_rows() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let first_instrument = InstrumentId::new_random();
    let second_instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, first_instrument, "SHAREONE");
        seed_instrument(store, second_instrument, "SHARETWO");
    });

    let first = trade_without_custody(account, first_instrument);
    let mut second = trade_without_custody(account, second_instrument);
    second.source_operation_id = Some("TRADE-MARCH-2".to_owned());
    let mut broker = api(account, SourceId::new_random(), first);
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: vec![
            broker.operations.as_ref().expect("operations").accepted[0].clone(),
            second,
        ],
        quarantined: vec![iaam_app::ports::Quarantined {
            raw: serde_json::Value::Null,
            reason: "transfer does not contain a recipient account".to_owned(),
            dimensions: dimensions(&[Dimension::Cash]),
        }],
    });

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("partial transfer sync: {error}"));

    assert_eq!(outcome.recorded.len(), 5);
    assert!(outcome.recorded.iter().any(|verdict| {
        matches!(
            verdict,
            Verdict::Quarantined { reason }
                if reason == "transfer does not contain a recipient account"
        )
    }));
    assert_eq!(load_all(&services, owner).await.len(), 4);
}

#[tokio::test]
async fn bond_amortisation_and_unknown_rows_become_quarantined_verdicts() {
    for reason in [
        "bond amortisation: the channel does not report the returned face value per unit",
        "unsupported operation kind: OPERATION_TYPE_UNKNOWN",
    ] {
        let owner = OwnerId::new_random();
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let services = services_with(date!(2026 - 03 - 31), |store| {
            seed_account(store, owner, account, "Main");
            seed_instrument(store, instrument, "TESTSHARE");
        });

        let broker_operation = trade_without_custody(account, instrument);
        let mut broker = api(account, SourceId::new_random(), broker_operation);
        broker.operations = Ok(ParsedOperations {
            has_out_of_interval_trade: false,
            report_backed_fills: Default::default(),
            fill_commission_orders: Vec::new(),
            journal: Vec::new(),
            pending_redemptions: Vec::new(),
            accepted: broker
                .operations
                .as_ref()
                .expect("operations")
                .accepted
                .clone(),
            quarantined: vec![iaam_app::ports::Quarantined {
                raw: serde_json::Value::Null,
                reason: reason.to_owned(),
                dimensions: if reason.starts_with("bond amortisation") {
                    dimensions(&[Dimension::Cash])
                } else {
                    dimensions(&Dimension::all())
                },
            }],
        });

        let outcome = sync_broker(
            &services,
            &principal(owner),
            &broker,
            account,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap_or_else(|error| panic!("partial corporate action sync: {error}"));

        assert!(outcome.recorded.iter().any(|verdict| {
            matches!(verdict, Verdict::Quarantined { reason: actual } if actual == reason)
        }));
        assert_eq!(load_all(&services, owner).await.len(), 3);
    }
}

#[tokio::test]
async fn a_normalisation_rejection_stops_one_row_and_records_the_other_rows() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let valid = trade_without_custody(account, instrument);
    let mut invalid = trade_without_custody(account, InstrumentId::new_random());
    invalid.dates = OperationDates::default();
    invalid.source_operation_id = Some("INVALID-MARCH-1".to_owned());
    let mut broker = api(account, SourceId::new_random(), valid.clone());
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: vec![valid, invalid],
        quarantined: Vec::new(),
    });

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("normalisation rejection sync: {error}"));

    assert!(outcome.recorded.iter().any(|verdict| {
        matches!(
            verdict,
            Verdict::Rejected { rejection } if rejection.field == "dates"
        )
    }));
    assert_eq!(outcome.assertions, 1);
    let gap_dimensions = load_all(&services, owner)
        .await
        .into_iter()
        .find_map(|event| match event.kind {
            EventKind::ImportCoverageGap { dimensions, .. } => Some(dimensions),
            _ => None,
        })
        .expect("normalisation rejection coverage gap");
    assert_eq!(
        gap_dimensions,
        dimensions(&[Dimension::Cash, Dimension::Positions])
    );
    assert_eq!(load_all(&services, owner).await.len(), 3);
}

#[tokio::test]
async fn a_structural_rejection_stops_one_operation_and_records_its_dimensions() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });
    let mut invalid = trade(account, InstrumentId::new_random(), CustodyId::new_random());
    let OperationKind::Buy { quantity, .. } = &mut invalid.kind else {
        panic!("trade fixture must be a buy");
    };
    *quantity = Dec::zero();
    let mut broker = api(
        account,
        SourceId::new_random(),
        trade(account, InstrumentId::new_random(), CustodyId::new_random()),
    );
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: vec![invalid],
        quarantined: Vec::new(),
    });

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("structural rejection sync: {error}"));

    assert!(outcome.recorded.iter().any(|verdict| {
        matches!(
            verdict,
            Verdict::Rejected { rejection }
                if rejection.field == "operation"
                    && rejection.expected == "event shape matching its type"
        )
    }));
    let events = load_all(&services, owner).await;
    let gap_dimensions = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::ImportCoverageGap { dimensions, .. } => Some(dimensions),
            _ => None,
        })
        .expect("structural rejection coverage gap");
    assert_eq!(
        gap_dimensions,
        &dimensions(&[Dimension::Cash, Dimension::Positions])
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
            .count(),
        0
    );
}

#[tokio::test]
async fn append_checked_rejects_a_batch_before_any_event_is_written() {
    let services = services();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let mut invalid_operation = trade(account, instrument, custody);
    let OperationKind::Buy { quantity, .. } = &mut invalid_operation.kind else {
        panic!("trade fixture must be a buy");
    };
    *quantity = Dec::zero();
    let invalid = iaam_ingest::normalize(
        &invalid_operation,
        &iaam_ingest::operation::NormalizationContext {
            owner,
            source: SourceId::new_random(),
            parser_version: ParserVersion(PARSER_VERSION.to_owned()),
        },
    )
    .unwrap_or_else(|error| panic!("invalid fixture normalisation: {error:?}"))
    .event;
    let valid = iaam_ingest::normalize(
        &trade(account, instrument, custody),
        &iaam_ingest::operation::NormalizationContext {
            owner,
            source: SourceId::new_random(),
            parser_version: ParserVersion(PARSER_VERSION.to_owned()),
        },
    )
    .unwrap_or_else(|error| panic!("valid fixture normalisation: {error:?}"))
    .event;

    let error = append_checked(&services, vec![invalid, valid], IdentityScope::Source)
        .await
        .expect_err("invalid batch must be refused");
    assert!(matches!(
        error,
        AppError::Invalid {
            field,
            expected,
            actual,
        } if field == "event[0]"
            && expected == "event shape matching its type"
            && actual.contains("quantity")
    ));
    assert!(load_all(&services, owner).await.is_empty());
}

struct LendingIncomeFinam;

impl Transport for LendingIncomeFinam {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let body = if request.path().ends_with("/v1/sessions") {
            r#"{"token":"invented-finam-session"}"#
        } else if request.path().contains("/trades") {
            r#"{"trades":[]}"#
        } else if request.path().contains("/transactions") {
            r#"{"transactions":[{"id":"invented-lending-income",
                "timestamp":"2026-03-15T10:00:00Z", "category":"INCOME",
                "transaction_name":"Доход по предоставлениям займа",
                "change":{"units":"23","nanos":0,"currency_code":"RUB"}}]}"#
        } else if request.path().ends_with("/v1/accounts/invented-account") {
            r#"{"cash":[{"units":"23","nanos":0,"currency_code":"RUB"}],"positions":[]}"#
        } else {
            panic!(
                "unexpected Finam lending income request: {}",
                request.path()
            );
        };
        Ok(HttpResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn finam_securities_lending_income_without_symbol_is_persisted_as_gross_cash() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });
    let code = iaam_store::documents::BrokerCode::parse("finam").expect("Finam code");
    services
        .store
        .record_broker_account_binding(owner, account, &code, "invented-account".to_owned())
        .await
        .expect("Finam account binding");
    let time = Arc::new(FakeTime {
        now: Mutex::new(Instant::now()),
        wall: Mutex::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_774_958_400)),
    });
    let gateway = Gateway::with_parts_for_database(
        LendingIncomeFinam,
        BUDGETS,
        Arc::clone(&time) as Arc<dyn GatewayClock>,
        time as Arc<dyn Sleeper>,
        iaam_http::BrokerEgress::On,
        &broker_egress_database(),
    )
    .expect("gateway");
    let key = Key::from_bytes([5; 32]);
    let token = open(&key, &seal(&key, "invented-finam-token")).expect("token");
    let (_, seed) = seed_for("finam").expect("Finam dictionary");
    let (dictionary, unreadable) = OperationKindDictionary::build(seed.iter().copied());
    assert!(unreadable.is_empty());
    let source = SourceId::new_random();
    let channel = iaam_app::adapters::finam::FinamChannel::new(
        iaam_broker::finam::FinamClient::new(token, Arc::new(gateway)),
        source,
        dictionary,
        Arc::clone(&services.directory),
    );
    let outcome = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &channel,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: code,
            account,
            from: date!(2026 - 03 - 01),
            to: date!(2026 - 03 - 31),
        },
    )
    .await
    .expect("Finam lending income sync");

    assert_eq!(outcome.set_aside, 0, "{:?}", outcome.recorded);
    let events = load_all(&services, owner).await;
    let incomes: Vec<_> = events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::Income { .. }))
        .collect();
    assert_eq!(incomes.len(), 1, "{events:?}");
    let event = incomes[0];
    let EventKind::Income {
        instrument,
        gross,
        kind,
    } = &event.kind
    else {
        panic!("persisted income");
    };
    assert_eq!(*instrument, None);
    assert_eq!(
        *kind,
        Some(iaam_core::event::kind::IncomeKind::SecuritiesLendingIncome)
    );
    assert_eq!(gross.amount().raw(), 2_300);
    assert_eq!(gross.currency(), CurrencyCode::Rub);
    assert_eq!(event.account, account);
    assert_eq!(
        event.provenance.source_operation_id(),
        Some("invented-lending-income")
    );
    assert_eq!(event.legs.len(), 1);
    assert_eq!(
        event.legs[0],
        iaam_core::event::leg::Leg::cash(account, *gross)
    );
    assert!(
        services
            .directory
            .list_instruments()
            .await
            .expect("catalogue")
            .is_empty()
    );
}

// --- iaam-fq7qb review: the account number stays out of the adapter's log ---

/// The real Finam adapter over a synthetic transport: the asset read takes the
/// account scope in its query, and its refusal quotes the number back — in the
/// body literally and in `Location` percent-encoded. Every request the transport
/// saw is kept, so the test can prove the number did reach the wire.
#[derive(Clone)]
struct QuotingFinam {
    requests: Arc<Mutex<Vec<String>>>,
}

/// The invented broker account of this test. A dash keeps Finam's path rules
/// happy and still has two spellings — the literal `INV-42-7` and the encoded
/// `INV%2D42%2D7` a `Location` header carries — which is the case the
/// literal-only cut missed.
const QUOTED_ACCOUNT: &str = "INV-42-7";

impl Transport for QuotingFinam {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request.url());
        if request.path().ends_with("/v1/sessions") {
            return Ok(HttpResponse {
                status: 200,
                body: br#"{"token":"invented-finam-session"}"#.to_vec(),
                ..Default::default()
            });
        }
        if request.path().contains("/trades") {
            return Ok(HttpResponse {
                status: 200,
                body: br#"{"trades":[]}"#.to_vec(),
                ..Default::default()
            });
        }
        if request.path().contains("/transactions") {
            return Ok(HttpResponse {
                status: 200,
                body: br#"{"transactions":[{"id":"cccccccc-0000-0000-0000-000000000009",
                    "timestamp":"2026-03-15T10:00:00Z", "category":"DIVIDEND",
                    "symbol":"INVENTED@MISX",
                    "change":{"units":"25","nanos":0,"currencyCode":"rub"}}]}"#
                    .to_vec(),
                ..Default::default()
            });
        }
        if request.path().contains("/assets/") {
            // The refusal Finam gives an asset read it will not answer, quoting
            // the account it was asked about in both spellings.
            return Ok(HttpResponse {
                status: 404,
                body: format!(
                    r#"{{"message":"Invalid arguments: account_id {QUOTED_ACCOUNT} is not known","code":"40002"}}"#
                )
                .into_bytes(),
                location: Some(
                    "https://api.finam.ru/v1/accounts/INV%2D42%2D7/assets/INVENTED%40MISX"
                        .to_owned(),
                ),
                content_type: Some("application/json".to_owned()),
                ..Default::default()
            });
        }
        panic!("unexpected Finam request: {}", request.path());
    }
}

#[tokio::test]
async fn a_finam_asset_read_and_its_refusal_keep_the_account_out_of_the_log() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });
    let time = Arc::new(FakeTime {
        now: Mutex::new(Instant::now()),
        wall: Mutex::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_774_958_400)),
    });
    let transport = QuotingFinam {
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let gateway = Gateway::with_parts_for_database(
        transport.clone(),
        BUDGETS,
        Arc::clone(&time) as Arc<dyn GatewayClock>,
        time as Arc<dyn Sleeper>,
        iaam_http::BrokerEgress::On,
        &broker_egress_database(),
    )
    .expect("gateway");
    let key = Key::from_bytes([5; 32]);
    let token = open(&key, &seal(&key, "invented-finam-token")).expect("token");
    let (_, seed) = seed_for("finam").expect("Finam dictionary");
    let (dictionary, unreadable) = OperationKindDictionary::build(seed.iter().copied());
    assert!(unreadable.is_empty());
    let channel = iaam_app::adapters::finam::FinamChannel::new(
        iaam_broker::finam::FinamClient::new(token, Arc::new(gateway)),
        SourceId::new_random(),
        dictionary,
        Arc::clone(&services.directory),
    );

    let _log = iaam_app::test_log::Log::capture(tracing::Level::TRACE);
    let parsed = channel
        .fetch_operations(
            account,
            QUOTED_ACCOUNT,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
            BrokerRequestContext {
                deadline: None,
                allowance: &RequestAllowance::new(16),
                known: &[],
            },
        )
        .await
        .expect("the page is read even when one row is set aside");
    _log.stop();

    assert_eq!(
        parsed.quarantined.len(),
        1,
        "the row whose symbol could not be described is set aside: {parsed:?}"
    );
    assert!(
        parsed.quarantined[0]
            .reason
            .contains("not resolved to an instrument"),
        "{:?}",
        parsed.quarantined[0].reason
    );

    let requests = transport
        .requests
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    assert!(
        requests
            .iter()
            .any(|url| url.contains("/v1/assets/INVENTED@MISX?account_id=")
                && url.contains("INV-42")),
        "the account number reaches the wire in the asset query: {requests:?}"
    );

    let log = _log.text();
    for spelling in ["INV-42-7", "INV%2D42%2D7", "INV%2d42%2d7", "INV-42"] {
        assert!(
            !log.contains(spelling),
            "the account number {spelling} reached the log:\n{log}"
        );
    }
    assert!(
        !log.contains(&format!("account_id {QUOTED_ACCOUNT}")),
        "the refusal body reached the log with the account in it:\n{log}"
    );
    assert!(
        log.contains("broker instrument refused") || log.contains("description failed"),
        "the refusal is still reported as a code:\n{log}"
    );
}

struct CatalogueFinam;

impl Transport for CatalogueFinam {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let body = if request.path().ends_with("/v1/sessions") {
            r#"{"token":"invented-finam-session"}"#
        } else if request.path().contains("/trades") {
            r#"{"trades":[]}"#
        } else if request.path().contains("/transactions") {
            r#"{"transactions":[{"id":"cccccccc-0000-0000-0000-000000000001",
                "timestamp":"2026-03-15T10:00:00Z", "category":"DIVIDEND",
                "symbol":"INVENTED@MISX",
                "change":{"units":"25","nanos":0,"currencyCode":"rub"}}]}"#
        } else if request.path().contains("/assets/") {
            r#"{"isin":"XX0000000001","ticker":"INVENTEDBOND","name":"Invented bond",
                "type":"BOND","quote_currency":"RUB"}"#
        } else {
            panic!("unexpected Finam catalogue request: {}", request.path());
        };
        Ok(HttpResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            ..Default::default()
        })
    }
}

async fn record_finam_description(services: &AppServices, account: AccountId) -> InstrumentId {
    let time = Arc::new(FakeTime {
        now: Mutex::new(Instant::now()),
        wall: Mutex::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_774_958_400)),
    });
    let gateway = Gateway::with_parts_for_database(
        CatalogueFinam,
        BUDGETS,
        Arc::clone(&time) as Arc<dyn GatewayClock>,
        time as Arc<dyn Sleeper>,
        iaam_http::BrokerEgress::On,
        &broker_egress_database(),
    )
    .expect("gateway");
    let key = Key::from_bytes([5; 32]);
    let token = open(&key, &seal(&key, "invented-finam-token")).expect("token");
    let (_, seed) = seed_for("finam").expect("Finam dictionary");
    let (dictionary, unreadable) = OperationKindDictionary::build(seed.iter().copied());
    assert!(unreadable.is_empty());
    let channel = iaam_app::adapters::finam::FinamChannel::new(
        iaam_broker::finam::FinamClient::new(token, Arc::new(gateway)),
        SourceId::new_random(),
        dictionary,
        Arc::clone(&services.directory),
    );
    let operations = channel
        .fetch_operations(
            account,
            "invented-account",
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
            BrokerRequestContext {
                deadline: None,
                allowance: &RequestAllowance::new(20),
                known: &[],
            },
        )
        .await
        .expect("Finam describes the security");
    assert!(
        operations.quarantined.is_empty(),
        "{:?}",
        operations.quarantined
    );
    assert_eq!(operations.accepted.len(), 1);
    services
        .directory
        .resolve("isin", "XX0000000001", date!(2026 - 03 - 15))
        .await
        .expect("Finam registered ISIN")
}

struct MissingInstrumentTinvest;

impl Transport for MissingInstrumentTinvest {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        if request
            .path()
            .ends_with("InstrumentsService/FindInstrument")
        {
            let body: serde_json::Value =
                serde_json::from_str(request.body().expect("search body").payload())
                    .expect("search JSON");
            assert!(
                body["query"]
                    .as_str()
                    .expect("search UID")
                    .eq_ignore_ascii_case("bbbbbbbb-0000-0000-0000-000000000001")
            );
            return Ok(HttpResponse {
                status: 200,
                body: br#"{"instruments":[]}"#.to_vec(),
                ..Default::default()
            });
        }
        if request
            .path()
            .ends_with("InstrumentsService/GetInstrumentBy")
        {
            let body: serde_json::Value =
                serde_json::from_str(request.body().expect("description body").payload())
                    .expect("description JSON");
            if body["id"]
                .as_str()
                .expect("UID")
                .eq_ignore_ascii_case("bbbbbbbb-0000-0000-0000-000000000001")
                || body["id"] == "aaaaaaaa-0000-0000-0000-000000000001"
            {
                return Ok(HttpResponse {
                    status: 404,
                    body:
                        br#"{"code":5,"message":"invented broker: instrument UID is unavailable"}"#
                            .to_vec(),
                    ..Default::default()
                });
            }
        }
        ScriptedTinvest {
            accounts: r#"{"accounts":[{"id":"solo"}]}"#,
            operations: r#"{"hasNext":false,"items":[
                {"cursor":"missing","brokerAccountId":"solo","id":"missing-coupon","date":"2026-03-15T10:00:00Z",
                 "type":"OPERATION_TYPE_COUPON","state":"OPERATION_STATE_EXECUTED",
                 "instrumentUid":"bbbbbbbb-0000-0000-0000-000000000001",
                 "payment":{"units":"25","nano":0,"currency":"rub"}},
                {"cursor":"good","brokerAccountId":"solo","id":"good-coupon","date":"2026-03-15T10:01:00Z",
                 "type":"OPERATION_TYPE_COUPON","state":"OPERATION_STATE_EXECUTED",
                 "instrumentUid":"bbbbbbbb-0000-0000-0000-000000000002",
                 "payment":{"units":"15","nano":0,"currency":"rub"}},
                {"cursor":"cash","brokerAccountId":"solo","id":"good-deposit","date":"2026-03-15T11:00:00Z",
                 "type":"OPERATION_TYPE_INPUT","state":"OPERATION_STATE_EXECUTED",
                 "payment":{"units":"100","nano":0,"currency":"rub"}}
            ]}"#,
            portfolio: r#"{"positions":[
                {"instrumentType":"bond","quantity":{"units":"1","nano":0},
                 "positionUid":"aaaaaaaa-0000-0000-0000-000000000001",
                 "instrumentUid":"BBBBBBBB-0000-0000-0000-000000000001","blocked":false},
                {"instrumentType":"share","quantity":{"units":"1","nano":0},
                 "positionUid":"aaaaaaaa-0000-0000-0000-000000000002",
                 "instrumentUid":"bbbbbbbb-0000-0000-0000-000000000002","blocked":false}
            ]}"#
            .to_owned(),
        }
        .send(request)
        .await
    }
}

#[tokio::test]
async fn an_instrument_404_holds_only_its_rows_and_keeps_the_brokers_message() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });
    let source = SourceId::new_random();
    let channel = channel_over_with(MissingInstrumentTinvest, source, &services);
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("a missing instrument does not abort other rows");
    assert_eq!(outcome.set_aside, 2, "{:?}", outcome.recorded);
    let refusals = services
        .store
        .list_open_sync_refusals(
            owner,
            account,
            &source.inner().to_string(),
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .expect("stored refusals");
    assert_eq!(refusals.len(), 2);
    for refusal in &refusals {
        assert!(
            refusal
                .reason
                .contains("invented broker: instrument UID is unavailable"),
            "{}",
            refusal.reason
        );
        assert!(
            refusal
                .payload
                .to_lowercase()
                .contains("bbbbbbbb-0000-0000-0000-000000000001")
        );
        assert!(!refusal.payload.contains("good-coupon"));
        assert!(!refusal.payload.contains("good-deposit"));
    }
    let events = load_all(&services, owner).await;
    for operation in ["good-coupon", "good-deposit"] {
        assert!(
            events
                .iter()
                .any(|event| event.provenance.source_operation_id() == Some(operation)),
            "readable operation {operation} was not imported: {events:?}"
        );
    }
    assert!(
        !events
            .iter()
            .any(|event| event.provenance.source_operation_id() == Some("missing-coupon"))
    );
    assert_eq!(
        services
            .directory
            .list_instruments()
            .await
            .expect("catalogue")
            .len(),
        1
    );
}

struct CatalogueTinvest {
    inner: ScriptedTinvest,
    description: String,
    descriptions_asked: Arc<AtomicUsize>,
}

impl Transport for CatalogueTinvest {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        if request
            .path()
            .ends_with("InstrumentsService/GetInstrumentBy")
        {
            self.descriptions_asked.fetch_add(1, Ordering::SeqCst);
            return Ok(HttpResponse {
                status: 200,
                body: self.description.as_bytes().to_vec(),
                ..Default::default()
            });
        }
        self.inner.send(request).await
    }
}

#[tokio::test]
async fn an_unrecorded_coupon_instrument_is_described_and_recorded_once_across_both_fetches() {
    coupon_catalogue_sync(true, false).await;
}

#[tokio::test]
async fn a_description_without_isin_refuses_the_security_but_records_the_deposit() {
    coupon_catalogue_sync(false, false).await;
}

#[tokio::test]
async fn finam_and_tinkoff_descriptions_of_one_isin_share_one_instrument() {
    coupon_catalogue_sync(true, true).await;
}

async fn coupon_catalogue_sync(with_isin: bool, finam_first: bool) {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });
    let finam_instrument = if finam_first {
        Some(record_finam_description(&services, account).await)
    } else {
        None
    };
    let source = SourceId::new_random();
    let uid = "bbbbbbbb-0000-0000-0000-000000000001";
    let descriptions_asked = Arc::new(AtomicUsize::new(0));
    let description = serde_json::json!({"instrument": {
        "isin": if with_isin { "XX0000000001" } else { "" },
        "ticker":"INVENTEDBOND", "name":"Invented bond", "instrumentType":"bond",
        "currency":"rub", "classCode":"TQOB", "lot":1
    }})
    .to_string();
    let channel = channel_over_with(
        CatalogueTinvest {
            descriptions_asked: Arc::clone(&descriptions_asked),
            description,
            inner: ScriptedTinvest {
                accounts: r#"{"accounts":[{"id":"solo"}]}"#,
                operations: r#"{"hasNext":false,"items":[
                {
                    "cursor":"coupon-cursor", "brokerAccountId":"solo",
                    "id":"invented-coupon", "date":"2026-03-15T10:00:00Z",
                    "type":"OPERATION_TYPE_COUPON", "state":"OPERATION_STATE_EXECUTED",
                    "instrumentUid":"bbbbbbbb-0000-0000-0000-000000000001",
                    "figi":"BBG_INVENTED_BOND",
                    "payment":{"units":"25","nano":0,"currency":"rub"}
                },
                {
                    "cursor":"deposit-cursor", "brokerAccountId":"solo",
                    "id":"invented-deposit", "date":"2026-03-15T11:00:00Z",
                    "type":"OPERATION_TYPE_INPUT", "state":"OPERATION_STATE_EXECUTED",
                    "payment":{"units":"100","nano":0,"currency":"rub"}
                }
            ]}"#,
                portfolio: format!(
                    r#"{{"positions":[{{
                    "instrumentType":"bond", "quantity":{{"units":"1","nano":0}},
                    "positionUid":"aaaaaaaa-0000-0000-0000-000000000001",
                    "instrumentUid":"{portfolio_uid}", "figi":"BBG_INVENTED_BOND", "blocked":false
                }}]}}"#,
                    portfolio_uid = uid.to_uppercase()
                ),
            },
        },
        source,
        &services,
    );

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("missing reference data must not abort the sync");

    assert_eq!(descriptions_asked.load(Ordering::SeqCst), 1);
    let instruments = services
        .directory
        .list_instruments()
        .await
        .expect("catalogue");
    let events = load_all(&services, owner).await;
    let deposits: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::CashIn { amount } => Some(amount),
            _ => None,
        })
        .collect();
    assert_eq!(deposits.len(), 1, "{events:?}");
    assert_eq!(deposits[0].amount().raw(), 10_000);
    let refusals = services
        .store
        .list_open_sync_refusals(
            owner,
            account,
            &source.inner().to_string(),
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .expect("stored refusals");
    if with_isin {
        assert_eq!(outcome.set_aside, 0, "{:?}", outcome.recorded);
        assert_eq!(outcome.assertions, 0, "{:?}", outcome.recorded);
        assert_eq!(instruments.len(), 1);
        assert_eq!(instruments[0].title, "Invented bond");
        if let Some(finam_instrument) = finam_instrument {
            assert_eq!(instruments[0].id, finam_instrument);
        }
        let canonical = services
            .directory
            .resolve("isin", "XX0000000001", date!(2026 - 03 - 15))
            .await
            .expect("registered ISIN");
        assert_eq!(canonical, instruments[0].id);
        assert_ne!(canonical.inner().to_string(), uid);
        assert!(events.iter().any(|event| matches!(event.kind,
            EventKind::Income { instrument: Some(id), .. } if id == canonical)));
        assert!(refusals.is_empty(), "{refusals:?}");
        let observation = iaam_app::scenarios::broker_snapshot::broker_portfolio_snapshot(
            &services,
            &principal(owner),
            account,
            broker_code().as_str(),
        )
        .await
        .unwrap();
        assert!(observation.comparisons[&canonical].observed.is_some());
    } else {
        assert_eq!(outcome.set_aside, 2, "{:?}", outcome.recorded);
        assert_eq!(outcome.assertions, 0, "{:?}", outcome.recorded);
        assert!(instruments.is_empty());
        assert_eq!(refusals.len(), 2);
        for refusal in &refusals {
            assert!(
                refusal.reason.to_lowercase().contains("isin"),
                "{}",
                refusal.reason
            );
        }
        assert!(
            refusals
                .iter()
                .any(|refusal| refusal.payload.contains("invented-coupon"))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.kind, EventKind::ControlAssertion { .. }))
        );
    }
}

#[tokio::test]
async fn a_refused_portfolio_quantity_keeps_the_brokers_uid_after_catalogue_resolution() {
    refused_portfolio_keeps_original_rows(false).await;
}

#[tokio::test]
async fn duplicate_portfolio_positions_keep_both_original_rows_after_catalogue_resolution() {
    refused_portfolio_keeps_original_rows(true).await;
}

async fn refused_portfolio_keeps_original_rows(duplicate: bool) {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });
    let uid = "bbbbbbbb-0000-0000-0000-000000000003";
    let original = serde_json::json!({
        "instrumentType":"share", "quantity":{"units": if duplicate { "1" } else { "not-a-number" },"nano":0},
        "positionUid":"aaaaaaaa-0000-0000-0000-000000000003",
        "instrumentUid":uid, "blocked":false
    });
    let mut rows = vec![original.clone()];
    if duplicate {
        let mut second = original.clone();
        second["instrumentUid"] = serde_json::json!(uid.to_uppercase());
        second["positionUid"] = serde_json::json!("aaaaaaaa-0000-0000-0000-000000000004");
        second["blocked"] = serde_json::json!(true);
        rows.push(second);
    }
    let channel = channel_over(
        ScriptedTinvest {
            accounts: r#"{"accounts":[{"id":"solo"}]}"#,
            operations: r#"{"hasNext":false,"items":[]}"#,
            portfolio: serde_json::json!({"positions":rows.clone()}).to_string(),
        },
        &services,
    );
    let snapshot = channel
        .fetch_portfolio(
            account,
            "solo",
            date!(2026 - 03 - 31),
            BrokerRequestContext {
                deadline: None,
                allowance: &RequestAllowance::new(20),
                known: &[],
            },
        )
        .await
        .expect("portfolio with one refused quantity");
    let instruments = services
        .directory
        .list_instruments()
        .await
        .expect("catalogue");
    assert_eq!(
        instruments.len(),
        1,
        "description was successfully registered"
    );
    assert_ne!(instruments[0].id.inner().to_string(), uid);
    assert!(snapshot.claims.is_empty());
    assert_eq!(snapshot.refused.len(), 1);
    let expected = if duplicate {
        serde_json::json!({"positions": rows})
    } else {
        original
    };
    assert_eq!(snapshot.refused[0].raw, expected);
}

#[tokio::test]
async fn a_full_bond_repayment_persists_principal_and_removes_quantity_only_once() {
    use iaam_core::event::corporate_action::CorporateAction;
    use iaam_core::event::leg::LegKind;

    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });
    let descriptions_asked = Arc::new(AtomicUsize::new(0));
    let channel = channel_over(
        CatalogueTinvest {
            descriptions_asked: Arc::clone(&descriptions_asked),
            description: serde_json::json!({"instrument": {
                "isin":"XX0000000004", "ticker":"INVENTEDBOND",
                "name":"Invented redeemed bond", "instrumentType":"bond",
                "currency":"rub", "classCode":"TQOB", "lot":1
            }})
            .to_string(),
            inner: ScriptedTinvest {
                accounts: r#"{"accounts":[{"id":"solo"}]}"#,
                operations: r#"{"hasNext":false,"items":[{
                    "cursor":"redemption-cursor", "brokerAccountId":"solo",
                    "id":"invented-full-repayment", "date":"2026-03-15T10:00:00Z",
                    "type":"OPERATION_TYPE_BOND_REPAYMENT_FULL",
                    "state":"OPERATION_STATE_EXECUTED",
                    "instrumentUid":"bbbbbbbb-0000-0000-0000-000000000004",
                    "positionUid":"aaaaaaaa-0000-0000-0000-000000000004",
                    "quantity":"2", "quantityDone":"2", "quantityRest":"0",
                    "payment":{"units":"2000","nano":0,"currency":"rub"}
                }]}"#,
                portfolio: r#"{"positions":[]}"#.to_owned(),
            },
        },
        &services,
    );
    let first = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("full repayment sync");
    assert_eq!(first.set_aside, 0, "{:?}", first.recorded);
    assert_eq!(first.duplicates, 0, "{:?}", first.recorded);

    let instrument = services
        .directory
        .resolve("isin", "XX0000000004", date!(2026 - 03 - 15))
        .await
        .expect("repayment instrument registered from its description");
    assert_ne!(
        instrument.inner().to_string(),
        "bbbbbbbb-0000-0000-0000-000000000004"
    );
    assert_eq!(descriptions_asked.load(Ordering::SeqCst), 1);
    let events = load_all(&services, owner).await;
    let redemptions: Vec<_> = events
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::CorporateAction {
                    action: CorporateAction::Redemption { .. }
                }
            )
        })
        .collect();
    assert_eq!(redemptions.len(), 1, "{events:?}");
    let redemption = redemptions[0];
    let positive_quantity = iaam_core::money::Quantity(Dec::new(rust_decimal::Decimal::from(2)));
    match &redemption.kind {
        EventKind::CorporateAction {
            action:
                CorporateAction::Redemption {
                    instrument: actual_instrument,
                    custody,
                    quantity,
                    principal_returned_per_unit,
                    compensation,
                    effective_date,
                    ..
                },
        } => {
            assert_eq!(*actual_instrument, instrument);
            assert_eq!(*custody, None, "an opaque position UID is not custody");
            assert_eq!(*quantity, positive_quantity);
            assert_eq!(
                principal_returned_per_unit
                    .per_unit_exact(*quantity)
                    .unwrap(),
                iaam_core::numeric::exact::Exact::from_int(1000)
            );
            assert_eq!(principal_returned_per_unit.currency(), CurrencyCode::Rub);
            assert_eq!(compensation.amount().raw(), 200_000);
            assert_eq!(compensation.currency(), CurrencyCode::Rub);
            assert_eq!(*effective_date, date!(2026 - 03 - 15));
        }
        other => panic!("expected redemption, got {other:?}"),
    }
    assert_eq!(redemption.legs.len(), 2);
    let principal_leg = redemption
        .legs
        .iter()
        .find(|leg| leg.kind == LegKind::Principal)
        .expect("returned principal cash leg");
    assert_eq!(principal_leg.account, account);
    assert_eq!(principal_leg.instrument, Some(instrument));
    assert_eq!(
        principal_leg
            .cash_effect()
            .expect("cash inflow")
            .amount()
            .raw(),
        200_000
    );
    let security_leg = redemption
        .legs
        .iter()
        .find(|leg| leg.kind == LegKind::SecurityQuantity)
        .expect("redeemed quantity leg");
    assert_eq!(security_leg.account, account);
    assert_eq!(security_leg.instrument, Some(instrument));
    assert_eq!(security_leg.custody, None);
    assert_eq!(
        security_leg.quantity,
        Some(iaam_core::money::Quantity(Dec::new(
            rust_decimal::Decimal::from(-2)
        )))
    );
    assert!(!events.iter().any(|event| matches!(
        event.kind,
        EventKind::Income { .. } | EventKind::CashIn { .. }
    )));
    let redemption_id = redemption.id;

    let second = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("repeat full repayment sync");
    assert_eq!(second.set_aside, 0, "{:?}", second.recorded);
    assert_eq!(second.duplicates, 1, "{:?}", second.recorded);
    assert!(second.recorded.iter().any(|verdict| matches!(
        verdict, Verdict::Duplicate { existing } if *existing == redemption_id
    )));
    let after = load_all(&services, owner).await;
    let redemptions_after: Vec<_> = after
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::CorporateAction {
                    action: CorporateAction::Redemption { .. }
                }
            )
        })
        .collect();
    assert_eq!(redemptions_after, vec![redemption]);
}

#[tokio::test]
async fn a_partial_bond_repayment_preserves_quantity_and_is_recorded_only_once() {
    use iaam_core::event::corporate_action::CorporateAction;
    use iaam_core::event::leg::LegKind;
    use iaam_core::projection::lots::{LotBook, LotKey};

    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId(
        uuid::Uuid::parse_str("bbbbbbbb-0000-0000-0000-000000000006").expect("invented bond UID"),
    );
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDAMORTISINGBOND");
        let snapshot = store
            .record_schedule_snapshot(
                &iaam_store::schedule::ScheduleSnapshotRow {
                    instrument_id: instrument.inner().to_string(),
                    source_id: "moex-iss".to_owned(),
                    observed_at: "2026-03-01T00:00:00Z".to_owned(),
                    content_hash: "invented-amortising-bond-schedule".to_owned(),
                },
                &[],
                &[
                    iaam_store::schedule::PrincipalRepaymentRow {
                        repayment_date: "2026-03-15".to_owned(),
                        share_percent: "20".to_owned(),
                        source_kind: "maturity".to_owned(),
                        source_entry_id: Some("invented-first-repayment".to_owned()),
                    },
                    iaam_store::schedule::PrincipalRepaymentRow {
                        repayment_date: "2026-12-15".to_owned(),
                        share_percent: "80".to_owned(),
                        source_kind: "maturity".to_owned(),
                        source_entry_id: Some("invented-final-repayment".to_owned()),
                    },
                ],
                &[],
            )
            .expect("invented repayment schedule");
        store
            .record_schedule_completeness(&snapshot.snapshot_id, true, true, None, &[0])
            .expect("validated invented schedule");
        store
            .record_issue_terms(&iaam_store::schedule::IssueTermsRow {
                instrument_id: instrument.inner().to_string(),
                source_id: "moex-iss".to_owned(),
                observed_at: "2026-03-01T00:00:00Z".to_owned(),
                effective_from: Some("2026-03-01".to_owned()),
                maturity_date: Some("2026-12-15".to_owned()),
                initial_face_value: Some("1000".to_owned()),
                current_face_value: None,
                face_value_type: None,
                face_currency_code: Some("RUB".to_owned()),
                coupon_periods_per_year: None,
                day_count: None,
                calendar: None,
                default_declared: false,
                default_technical: false,
            })
            .expect("invented initial principal");
    });
    seed_redemption_history(
        &services,
        owner,
        account,
        instrument,
        &[(date!(2026 - 03 - 01), 2)],
    )
    .await;
    let channel = channel_over(
        CatalogueTinvest {
            descriptions_asked: Arc::new(AtomicUsize::new(0)),
            description: serde_json::json!({"instrument": {
                "isin":invented_isin(instrument), "ticker":"INVENTEDAMORTISINGBOND",
                "name":"Invented amortising bond", "instrumentType":"bond",
                "currency":"rub", "classCode":"TQOB", "lot":1
            }})
            .to_string(),
            inner: ScriptedTinvest {
                accounts: r#"{"accounts":[{"id":"solo"}]}"#,
                operations: r#"{"hasNext":false,"items":[{
                    "cursor":"amortisation-cursor", "brokerAccountId":"solo",
                    "id":"invented-partial-repayment", "date":"2026-03-15T10:00:00Z",
                    "type":"OPERATION_TYPE_BOND_REPAYMENT",
                    "state":"OPERATION_STATE_EXECUTED",
                    "instrumentUid":"bbbbbbbb-0000-0000-0000-000000000006",
                    "positionUid":"aaaaaaaa-0000-0000-0000-000000000006",
                    "quantity":"2", "quantityDone":"2", "quantityRest":"0",
                    "payment":{"units":"400","nano":0,"currency":"rub"}
                }]}"#,
                portfolio: r#"{"positions":[]}"#.to_owned(),
            },
        },
        &services,
    );
    let first = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("partial repayment sync");
    assert_eq!(first.set_aside, 0, "{:?}", first.recorded);
    assert_eq!(first.duplicates, 0, "{:?}", first.recorded);
    let events = load_all(&services, owner).await;
    let amortisations: Vec<_> = events
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::CorporateAction {
                    action: CorporateAction::PartialRedemption { .. }
                }
            )
        })
        .collect();
    assert_eq!(amortisations.len(), 1, "{events:?}");
    let amortisation = amortisations[0];
    let held = iaam_core::money::Quantity(Dec::new(rust_decimal::Decimal::from(2)));
    match &amortisation.kind {
        EventKind::CorporateAction {
            action:
                CorporateAction::PartialRedemption {
                    instrument: actual_instrument,
                    custody,
                    quantity,
                    principal_returned_per_unit,
                    compensation,
                    effective_date,
                    basis_allocation,
                    ..
                },
        } => {
            assert_eq!(*actual_instrument, instrument);
            assert_eq!(*custody, None, "an opaque position UID is not custody");
            assert_eq!(*quantity, held);
            assert_eq!(
                principal_returned_per_unit.value(),
                Dec::new(rust_decimal::Decimal::from(200))
            );
            assert_eq!(principal_returned_per_unit.currency(), CurrencyCode::Rub);
            assert_eq!(compensation.amount().raw(), 40_000);
            assert_eq!(compensation.currency(), CurrencyCode::Rub);
            assert_eq!(*effective_date, date!(2026 - 03 - 15));
            match basis_allocation {
                iaam_core::event::allocation::BasisAllocation::Known { share, .. } => {
                    assert_eq!(
                        share.inner(),
                        Dec::new(rust_decimal::Decimal::new(2, 1)),
                        "the schedule seeded on the main connection yields share 0.2"
                    );
                }
                other => panic!("schedule read outside the transaction: {other:?}"),
            }
        }
        other => panic!("expected partial redemption, got {other:?}"),
    }
    assert_eq!(amortisation.legs.len(), 1);
    let leg = &amortisation.legs[0];
    assert_eq!(leg.kind, LegKind::Principal);
    assert_eq!(leg.account, account);
    assert_eq!(leg.instrument, Some(instrument));
    assert_eq!(
        leg.cash_effect().expect("principal inflow").amount().raw(),
        40_000
    );
    assert!(!events.iter().any(|event| matches!(
        event.kind,
        EventKind::Income { .. } | EventKind::CashIn { .. }
    )));
    let mut book = LotBook::new(iaam_core::rules::LotRuleVersion(1));
    let rules = iaam_core::rules::RuleRegistry::with_defaults();
    let mut ordered: Vec<_> = events.iter().collect();
    ordered.sort_by_key(|event| event.dates.effective_date());
    for event in ordered {
        book.apply(event, &rules)
            .expect("project invented bond history");
    }
    let entry = book
        .entry(&LotKey {
            account,
            instrument,
        })
        .expect("bond position");
    assert_eq!(entry.quantity().unwrap(), held);
    assert_eq!(entry.gap(), None);
    assert_eq!(
        entry.remaining_basis().unwrap().unwrap().amount().raw(),
        160_000
    );
    assert_eq!(entry.released_basis().unwrap().amount().raw(), 40_000);

    let second = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("repeat partial repayment sync");
    assert_eq!(second.set_aside, 0, "{:?}", second.recorded);
    assert_eq!(second.duplicates, 1, "{:?}", second.recorded);
    assert!(second.recorded.iter().any(|verdict| matches!(verdict,
        Verdict::Duplicate { existing } if *existing == amortisation.id
    )));
    let after = load_all(&services, owner).await;
    let amortisations_after: Vec<_> = after
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::CorporateAction {
                    action: CorporateAction::PartialRedemption { .. }
                }
            )
        })
        .collect();
    assert_eq!(amortisations_after, vec![amortisation]);
}

fn zero_quantity_repayment_channel(services: &AppServices) -> TinkoffChannel {
    let instrument = InstrumentId(
        uuid::Uuid::parse_str("bbbbbbbb-0000-0000-0000-000000000005").expect("invented bond UID"),
    );
    channel_over(
        CatalogueTinvest {
            descriptions_asked: Arc::new(AtomicUsize::new(0)),
            description: serde_json::json!({"instrument": {
                "isin":invented_isin(instrument), "ticker":"INVENTEDBOND",
                "name":"Invented redeemed bond", "instrumentType":"bond",
                "currency":"rub", "classCode":"TQOB", "lot":1
            }})
            .to_string(),
            inner: ScriptedTinvest {
                accounts: r#"{"accounts":[{"id":"solo"}]}"#,
                operations: r#"{"hasNext":false,"items":[{
                    "cursor":"zero-redemption-cursor", "brokerAccountId":"solo",
                    "id":"invented-zero-full-repayment", "date":"2026-03-15T10:00:00Z",
                    "type":"OPERATION_TYPE_BOND_REPAYMENT_FULL",
                    "state":"OPERATION_STATE_EXECUTED",
                    "instrumentUid":"bbbbbbbb-0000-0000-0000-000000000005",
                    "positionUid":"aaaaaaaa-0000-0000-0000-000000000005",
                    "quantity":"0", "quantityDone":"0", "quantityRest":"0",
                    "payment":{"units":"2000","nano":0,"currency":"rub"}
                }]}"#,
                portfolio: r#"{"positions":[]}"#.to_owned(),
            },
        },
        services,
    )
}

async fn seed_redemption_history(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
    instrument: InstrumentId,
    history: &[(Date, i64)],
) {
    let source = SourceId::new_random();
    let events = history
        .iter()
        .enumerate()
        .map(|(index, &(at, quantity))| {
            let quantity_value = Dec::new(rust_decimal::Decimal::from(quantity.abs()));
            let mut operation = trade_without_custody(account, instrument);
            operation.kind = if quantity > 0 {
                OperationKind::Buy {
                    instrument,
                    custody: None,
                    quantity: quantity_value,
                    gross_minor: quantity.abs() * 100_000,
                    fee_minor: None,
                    basis_fee: None,
                    accrued_interest_minor: None,
                    currency: CurrencyCode::Rub,
                }
            } else {
                OperationKind::Sell {
                    instrument,
                    custody: None,
                    quantity: quantity_value,
                    gross_minor: quantity.abs() * 100_000,
                    fee_minor: None,
                    basis_fee: None,
                    accrued_interest_minor: None,
                    currency: CurrencyCode::Rub,
                }
            };
            operation.dates = OperationDates {
                trade: Some(at),
                settled: Some(at),
                cash_posted: Some(at),
                paid: None,
            };
            operation.source_operation_id = Some(format!("invented-bond-trade-{index}"));
            iaam_ingest::normalize(
                &operation,
                &iaam_ingest::operation::NormalizationContext {
                    owner,
                    source,
                    parser_version: ParserVersion(PARSER_VERSION.to_owned()),
                },
            )
            .expect("invented bond trade")
            .event
        })
        .collect();
    services
        .store
        .append_events(events, IdentityScope::Source)
        .await
        .expect("seed journal position history");
}

#[tokio::test]
async fn a_zero_quantity_full_repayment_retires_the_position_at_its_date_only_once() {
    use iaam_core::event::corporate_action::CorporateAction;
    use iaam_core::event::leg::LegKind;

    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId(
        uuid::Uuid::parse_str("bbbbbbbb-0000-0000-0000-000000000005").expect("invented bond UID"),
    );
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDBOND");
    });
    seed_redemption_history(
        &services,
        owner,
        account,
        instrument,
        &[
            (date!(2026 - 03 - 01), 3),
            (date!(2026 - 03 - 10), -1),
            (date!(2026 - 03 - 20), 5),
        ],
    )
    .await;
    let channel = zero_quantity_repayment_channel(&services);
    let first = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("zero quantity repayment sync");
    assert_eq!(first.set_aside, 0, "{:?}", first.recorded);
    let events = load_all(&services, owner).await;
    let redemptions: Vec<_> = events
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::CorporateAction {
                    action: CorporateAction::Redemption { .. }
                }
            )
        })
        .collect();
    assert_eq!(redemptions.len(), 1, "{events:?}");
    let redemption = redemptions[0];
    match &redemption.kind {
        EventKind::CorporateAction {
            action:
                CorporateAction::Redemption {
                    quantity,
                    compensation,
                    principal_returned_per_unit,
                    effective_date,
                    ..
                },
        } => {
            assert_eq!(quantity.0, Dec::new(rust_decimal::Decimal::from(2)));
            assert_eq!(compensation.amount().raw(), 200_000);
            assert_eq!(compensation.currency(), CurrencyCode::Rub);
            assert_eq!(
                principal_returned_per_unit
                    .per_unit_exact(*quantity)
                    .unwrap(),
                iaam_core::numeric::exact::Exact::from_int(1000)
            );
            assert_eq!(*effective_date, date!(2026 - 03 - 15));
        }
        other => panic!("expected redemption, got {other:?}"),
    }
    let security = redemption
        .legs
        .iter()
        .find(|leg| leg.kind == LegKind::SecurityQuantity)
        .expect("retired position leg");
    assert_eq!(security.account, account);
    assert_eq!(security.instrument, Some(instrument));
    assert_eq!(
        security.quantity.map(|quantity| quantity.0),
        Some(Dec::new(rust_decimal::Decimal::from(-2)))
    );
    let cash = redemption
        .legs
        .iter()
        .find(|leg| leg.kind == LegKind::Principal)
        .expect("principal payment leg");
    assert_eq!(
        cash.cash_effect().expect("principal inflow").amount().raw(),
        200_000
    );
    assert!(!events.iter().any(|event| matches!(
        event.kind,
        EventKind::Income { .. } | EventKind::CashIn { .. }
    )));

    let second = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("repeat zero quantity repayment sync");
    assert_eq!(second.set_aside, 0, "{:?}", second.recorded);
    assert_eq!(second.duplicates, 1, "{:?}", second.recorded);
    assert!(second.recorded.iter().any(|verdict| matches!(verdict,
        Verdict::Duplicate { existing } if *existing == redemption.id
    )));
    let after = load_all(&services, owner).await;
    let redemptions_after: Vec<_> = after
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::CorporateAction {
                    action: CorporateAction::Redemption { .. }
                }
            )
        })
        .collect();
    assert_eq!(redemptions_after, vec![redemption]);
}

#[tokio::test]
async fn a_refused_full_redemption_logs_identity_and_matching_journal_history() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument =
        InstrumentId(uuid::Uuid::parse_str("bbbbbbbb-0000-0000-0000-000000000005").unwrap());
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDBOND");
    });
    seed_redemption_history(
        &services,
        owner,
        account,
        instrument,
        &[
            (date!(2026 - 03 - 01), 2),
            (date!(2026 - 03 - 10), -2),
            (date!(2026 - 03 - 20), 5),
        ],
    )
    .await;
    let _log = iaam_app::test_log::Log::capture(tracing::Level::DEBUG);
    let channel = zero_quantity_repayment_channel(&services);
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("unproven repayment sync");
    assert_eq!(outcome.set_aside, 1);
    let logs = _log.text();
    let diagnostic = logs
        .lines()
        .find(|line| line.contains("full redemption has no positive journal position"))
        .expect("refusal diagnostic");
    for expected in [
        "DEBUG",
        "operation_id=invented-zero-full-repayment",
        "instrument=bbbbbbbb-0000-0000-0000-000000000005",
        "instrument_uid=Some(\"bbbbbbbb-0000-0000-0000-000000000005\")",
        "position_uid=Some(\"aaaaaaaa-0000-0000-0000-000000000005\")",
        "catalogue_ticker=Some(\"INVENTEDBOND\")",
        "history_through=2026-03-15",
        "facts_by_kind={\"trade\": 2}",
        "first_fact_date=Some(2026-03-01)",
        "last_fact_date=Some(2026-03-10)",
        "buys=1",
        "sells=1",
        "transfers_in=0",
        "transfers_out=0",
    ] {
        assert!(diagnostic.contains(expected), "{expected}: {diagnostic}");
    }
    assert!(diagnostic.contains(&format!("account={}", account.inner())));
    assert!(diagnostic.contains(&format!("isin=Some(\"{}\")", invented_isin(instrument))));
    for forbidden in ["payment=", "compensation="] {
        assert!(!diagnostic.contains(forbidden), "{diagnostic}");
    }
}

#[tokio::test]
async fn a_zero_quantity_full_repayment_without_journal_history_is_set_aside() {
    zero_quantity_repayment_without_position(false).await;
}

#[tokio::test]
async fn a_future_position_does_not_supply_a_zero_quantity_full_repayment() {
    zero_quantity_repayment_without_position(true).await;
}

async fn zero_quantity_repayment_without_position(future_position: bool) {
    use iaam_core::event::corporate_action::CorporateAction;

    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId(
        uuid::Uuid::parse_str("bbbbbbbb-0000-0000-0000-000000000005").expect("invented bond UID"),
    );
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDBOND");
    });
    if future_position {
        seed_redemption_history(
            &services,
            owner,
            account,
            instrument,
            &[(date!(2026 - 03 - 20), 5)],
        )
        .await;
    }
    let channel = zero_quantity_repayment_channel(&services);
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("unproven repayment sync");
    assert_eq!(outcome.set_aside, 1, "{:?}", outcome.recorded);
    assert!(outcome.recorded.iter().any(|verdict| matches!(verdict,
        Verdict::Quarantined { reason }
            if reason.to_lowercase().contains("journal") && reason.to_lowercase().contains("position")
    )), "{:?}", outcome.recorded);
    let events = load_all(&services, owner).await;
    assert!(
        !events.iter().any(|event| matches!(
            event.kind,
            EventKind::CorporateAction {
                action: CorporateAction::Redemption { .. }
            } | EventKind::Income { .. }
                | EventKind::CashIn { .. }
        )),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_fractional_unit_price_is_multiplied_before_the_journal_gross_is_posted() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId(
        uuid::Uuid::parse_str("bbbbbbbb-0000-0000-0000-000000000002")
            .expect("invented instrument UID"),
    );
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDSHARE");
    });
    let channel = channel_over(
        ScriptedTinvest {
            accounts: r#"{"accounts":[{"id":"solo"}]}"#,
            operations: r#"{"hasNext":false,"items":[{
                "cursor":"trade-cursor", "brokerAccountId":"solo",
                "id":"invented-priced-buy", "date":"2026-03-15T10:00:00Z",
                "type":"OPERATION_TYPE_BUY", "state":"OPERATION_STATE_EXECUTED",
                "instrumentUid":"bbbbbbbb-0000-0000-0000-000000000002",
                "positionUid":"aaaaaaaa-0000-0000-0000-000000000002",
                "quantity":"2", "quantityDone":"2", "quantityRest":"0",
                "price":{"units":"98","nano":765000000,"currency":"rub"},
                "payment":{"units":"-197","nano":-530000000,"currency":"rub"},
                "tradesInfo":{"trades":[{
                    "num":"invented-execution", "date":"2026-03-15T10:00:00Z",
                    "quantity":"2",
                    "price":{"units":"98","nano":765000000,"currency":"rub"}
                }]}
            }]}"#,
            portfolio: r#"{"positions":[]}"#.to_owned(),
        },
        &services,
    );
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("priced trade sync");
    assert_eq!(outcome.set_aside, 0, "{:?}", outcome.recorded);
    let events = load_all(&services, owner).await;
    let trades: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Trade {
                instrument,
                quantity,
                gross,
                ..
            } => Some((instrument, quantity, gross)),
            _ => None,
        })
        .collect();
    assert_eq!(trades.len(), 1, "{events:?}");
    assert_eq!(*trades[0].0, instrument);
    assert_eq!(
        *trades[0].1,
        iaam_core::money::Quantity(Dec::new(rust_decimal::Decimal::from(2)))
    );
    assert_eq!(trades[0].2.amount().raw(), 19_753);
    let trade = events
        .iter()
        .find(|event| matches!(event.kind, EventKind::Trade { .. }))
        .expect("trade");
    let cash = trade
        .legs
        .iter()
        .find(|leg| leg.kind == iaam_core::event::leg::LegKind::Cash)
        .expect("cash leg");
    assert_eq!(cash.money.expect("posted cash").amount().raw(), -19_753);
}

#[tokio::test]
async fn existing_quarantine_reasons_reach_the_owner_as_row_verdicts() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let mut broker = api(
        account,
        SourceId::new_random(),
        trade_without_custody(account, instrument),
    );
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
            fill_commission_orders: Vec::new(),
        journal: Vec::new(),
            pending_redemptions: Vec::new(),
            accepted: broker
            .operations
            .as_ref()
            .expect("operations")
            .accepted
            .clone(),
        quarantined: [
            "order state OPERATION_STATE_CANCELED: non-trade operation is refused for lack of evidence that money moved",
            "inbound securities transfer: securities moved without a cash movement",
            "trading operation does not contain positionUid",
        ]
        .into_iter()
        .map(|reason| iaam_app::ports::Quarantined {
            raw: serde_json::Value::Null,
            reason: reason.to_owned(),
            dimensions: if reason.starts_with("order state")
                || reason.starts_with("trading operation")
            {
                dimensions(&[Dimension::Cash, Dimension::Positions])
            } else {
                dimensions(&[Dimension::Positions, Dimension::TaxBasis])
            },
        })
        .collect(),
    });

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("existing quarantine sync: {error}"));

    let reasons: Vec<&str> = outcome
        .recorded
        .iter()
        .filter_map(|verdict| match verdict {
            Verdict::Quarantined { reason } => Some(reason.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        reasons,
        vec![
            "order state OPERATION_STATE_CANCELED: non-trade operation is refused for lack of evidence that money moved",
            "inbound securities transfer: securities moved without a cash movement",
            "trading operation does not contain positionUid",
        ]
    );
}

#[tokio::test]
async fn one_broker_failure_does_not_poison_another_sync() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let failed = FakeBroker {
        same_day_rows_keep_their_order: false,
        accounts: vec!["invented-one".to_owned()],
        requested_numbers: Mutex::new(Vec::new()),
        accounts_requests: AtomicUsize::new(0),
        moex_splits: false,
        source: SourceChannel {
            source: SourceId::new_random(),
            parser_version: ParserVersion("finam-api/1".to_owned()),
            document: None,
        },
        identity_scope: IdentityScope::Source,
        operations: Err(BrokerError::Unreachable {
            broker: "finam".to_owned(),
            detail: "offline".to_owned(),
            retry_after: None,
        }),
        portfolio: Err(BrokerError::Unreachable {
            broker: "finam".to_owned(),
            detail: "offline".to_owned(),
            retry_after: None,
        }),
    };
    let error = sync_broker(
        &services,
        &principal(owner),
        &failed,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await;
    assert!(error.is_err());

    let good = api(
        account,
        SourceId::new_random(),
        trade_without_custody(account, instrument),
    );
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &good,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("good sync: {error}"));
    assert_eq!(outcome.assertions, 1);
    assert_eq!(load(&services, owner).await.len(), 2);
}

#[tokio::test]
async fn out_of_interval_trade_fact_is_recorded_without_a_control_assertion() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let mut operation = trade_without_custody(account, instrument);
    operation.dates.trade = Some(date!(2026 - 04 - 02));
    let broker = api(account, SourceId::new_random(), operation);

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("the fact remains recordable");

    assert_eq!(outcome.assertions, 0);
    let events = load_all(&services, owner).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event.kind, EventKind::Trade { .. }))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::ControlAssertion { .. }))
    );
}

#[tokio::test]
async fn a_current_portfolio_is_withheld_when_interval_ends_before_clock_date() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 04 - 01), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let broker = api(
        account,
        SourceId::new_random(),
        trade_without_custody(account, instrument),
    );

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("past sync: {error}"));

    assert_eq!(outcome.assertions, 0);
    assert_eq!(
        outcome.assertions_withheld,
        Some(AssertionsWithheld::PortfolioDescribesAnotherDay {
            as_of: date!(2026 - 04 - 01)
        })
    );
    assert_eq!(
        outcome.assertions_withheld.map(|withheld| withheld.code()),
        Some("portfolio_describes_another_day"),
    );
    let events = load_all(&services, owner).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event.kind, EventKind::Trade { .. })),
        "operation facts remain recordable"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::ControlAssertion { .. })),
        "a portfolio from another day must not become an assertion"
    );
}
#[tokio::test]
async fn a_current_portfolio_is_withheld_when_interval_contains_today_but_ends_later() {
    let today = date!(2026 - 04 - 01);
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(today, |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let mut operation = trade_without_custody(account, instrument);
    operation.dates.trade = Some(today);
    let broker = api(account, SourceId::new_random(), operation);

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 22),
        date!(2026 - 04 - 11),
    )
    .await
    .unwrap_or_else(|error| panic!("future-ending sync: {error}"));

    assert_eq!(outcome.assertions, 0);
    assert_eq!(
        outcome.assertions_withheld,
        Some(AssertionsWithheld::PortfolioDescribesAnotherDay { as_of: today })
    );
    let events = load_all(&services, owner).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::ControlAssertion { .. })),
        "a current portfolio cannot be recorded as a future closing assertion"
    );
}

#[tokio::test]
async fn a_requested_portfolio_is_recorded_for_its_requested_interval() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 04 - 01), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let mut broker = api(
        account,
        SourceId::new_random(),
        trade_without_custody(account, instrument),
    );
    broker.portfolio.as_mut().expect("portfolio").as_of = PortfolioAsOf::Requested;

    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("historical sync: {error}"));

    assert_eq!(outcome.assertions, 1);
    assert_eq!(outcome.assertions_withheld, None);
    let events = load_all(&services, owner).await;
    let assertion_period = events.iter().find_map(|event| match event.kind {
        EventKind::ControlAssertion { period, .. } => Some(period),
        _ => None,
    });
    assert_eq!(
        assertion_period,
        Some(
            AssertionPeriod::between(date!(2026 - 03 - 01), date!(2026 - 03 - 31))
                .expect("requested interval"),
        )
    );
}

// --- one sync per account, and a deadline on the whole sync -----------------

/// An empty sync source: no operations, and a portfolio with nothing in it.
fn empty_operations() -> ParsedOperations {
    ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        accepted: Vec::new(),
        quarantined: Vec::new(),
    }
}

fn empty_portfolio() -> PortfolioSnapshot {
    PortfolioSnapshot {
        as_of: PortfolioAsOf::Requested,
        claims: Vec::new(),
        refused: Vec::new(),
        observed_on: None,
        positions: Vec::new(),
        observed_at: None,
        position_time: None,
    }
}

fn held_channel() -> SourceChannel {
    SourceChannel {
        source: SourceId::new_random(),
        parser_version: ParserVersion("held-api/1".to_owned()),
        document: None,
    }
}

/// A broker that holds its operations request open until it is released,
/// and counts the requests it was sent.
struct HeldBroker {
    source: SourceChannel,
    calls: AtomicUsize,
    entered: Notify,
    release: Notify,
}

impl HeldBroker {
    fn new() -> Self {
        Self {
            source: held_channel(),
            calls: AtomicUsize::new(0),
            entered: Notify::new(),
            release: Notify::new(),
        }
    }

    /// A broker that answers at once: its release is granted in advance.
    fn released() -> Self {
        let broker = Self::new();
        broker.release.notify_one();
        broker
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BrokerChannel for HeldBroker {
    async fn fetch_accounts(
        &self,
        _context: BrokerRequestContext<'_>,
    ) -> Result<Vec<iaam_app::ports::BrokerAccountDescription>, BrokerError> {
        Ok(Vec::new())
    }

    async fn fetch_operations(
        &self,
        _account: AccountId,
        _broker_account: &str,
        _from: Date,
        _to: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<ParsedOperations, BrokerError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(empty_operations())
    }

    async fn fetch_portfolio(
        &self,
        _account: AccountId,
        _broker_account: &str,
        _at: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<PortfolioSnapshot, BrokerError> {
        Ok(empty_portfolio())
    }

    fn channel(&self) -> SourceChannel {
        self.source.clone()
    }

    fn identity_scope(&self) -> IdentityScope {
        IdentityScope::Account
    }
}

/// Captures the sync-owned allowance while holding both account syncs at the
/// same operation boundary, proving they are live together.
struct AllowanceBroker {
    source: SourceChannel,
    allowances: Mutex<Vec<RequestAllowance>>,
    entered: AtomicUsize,
    both_entered: Notify,
}

#[async_trait]
impl BrokerChannel for AllowanceBroker {
    async fn fetch_accounts(
        &self,
        _context: BrokerRequestContext<'_>,
    ) -> Result<Vec<iaam_app::ports::BrokerAccountDescription>, BrokerError> {
        Ok(Vec::new())
    }

    async fn fetch_operations(
        &self,
        _account: AccountId,
        _broker_account: &str,
        _from: Date,
        _to: Date,
        context: BrokerRequestContext<'_>,
    ) -> Result<ParsedOperations, BrokerError> {
        let allowance = context.allowance;
        self.allowances
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(allowance.clone());
        self.entered.fetch_add(1, Ordering::SeqCst);
        self.both_entered.notify_waiters();
        loop {
            let notified = self.both_entered.notified();
            if self.entered.load(Ordering::SeqCst) == 2 {
                break;
            }
            notified.await;
        }
        Ok(empty_operations())
    }

    async fn fetch_portfolio(
        &self,
        _account: AccountId,
        _broker_account: &str,
        _at: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<PortfolioSnapshot, BrokerError> {
        Ok(empty_portfolio())
    }

    fn channel(&self) -> SourceChannel {
        self.source.clone()
    }

    fn identity_scope(&self) -> IdentityScope {
        IdentityScope::Account
    }
}

struct CountingTransport(Arc<AtomicUsize>);

impl Transport for CountingTransport {
    async fn send(&self, _request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(HttpResponse {
            status: 200,
            body: Vec::new(),
            retry_after: None,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn a_second_sync_of_one_account_is_refused_at_once_and_sends_nothing() {
    let services = services();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let held = HeldBroker::new();
    let second_broker = HeldBroker::released();

    let principal = principal(owner);
    let first = sync_broker(
        &services,
        &principal,
        &held,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    );
    let second = async {
        held.entered.notified().await;
        let second = sync_broker(
            &services,
            &principal,
            &second_broker,
            account,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await;
        held.release.notify_one();
        second
    };
    let (first, second) = tokio::join!(first, second);

    first.unwrap_or_else(|error| panic!("the first sync proceeds: {error}"));
    match second {
        // The refusal is typed, so a reworded sentence cannot turn a wait into
        // a different answer; the account it names is our identifier, never
        // the broker's number.
        Err(AppError::AccountSyncInProgress { account: named }) => {
            assert_eq!(named, account.inner().to_string());
        }
        other => panic!("the second sync must be refused as an account wait: {other:?}"),
    }
    assert_eq!(second_broker.calls(), 0, "the refused sync sent a request");
}

#[tokio::test]
async fn syncs_of_two_accounts_do_not_block_each_other() {
    let services = services();
    let owner = OwnerId::new_random();
    let held = HeldBroker::new();
    let other = HeldBroker::released();

    let principal = principal(owner);
    let first = sync_broker(
        &services,
        &principal,
        &held,
        AccountId::new_random(),
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    );
    let second = async {
        held.entered.notified().await;
        let second = sync_broker(
            &services,
            &principal,
            &other,
            AccountId::new_random(),
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await;
        held.release.notify_one();
        second
    };
    let (first, second) = tokio::join!(first, second);

    first.unwrap_or_else(|error| panic!("the first account syncs: {error}"));
    second.unwrap_or_else(|error| panic!("the second account syncs: {error}"));
    assert_eq!(other.calls(), 1);
}

#[tokio::test]
async fn concurrent_account_syncs_own_separate_three_hundred_attempt_allowances() {
    let services = services();
    let owner = OwnerId::new_random();
    let first_account = AccountId::new_random();
    let second_account = AccountId::new_random();
    seed_bound_account(&services, owner, first_account, "first").await;
    seed_bound_account(&services, owner, second_account, "second").await;
    let before = load_all(&services, owner).await;
    let broker = AllowanceBroker {
        source: held_channel(),
        allowances: Mutex::new(Vec::new()),
        entered: AtomicUsize::new(0),
        both_entered: Notify::new(),
    };
    let principal = principal(owner);

    let (first, second) = tokio::join!(
        sync_broker(
            &services,
            &principal,
            &broker,
            first_account,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        ),
        sync_broker(
            &services,
            &principal,
            &broker,
            second_account,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
    );
    if let Err(error) = first {
        panic!("the first account did not sync: {error}");
    }
    if let Err(error) = second {
        panic!("the second account did not sync: {error}");
    }
    let allowances = broker
        .allowances
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    assert_eq!(allowances.len(), 2);
    assert!(
        allowances
            .iter()
            .all(|allowance| allowance.ceiling() == 300)
    );

    let sent = Arc::new(AtomicUsize::new(0));
    let time = Arc::new(FakeTime {
        now: Mutex::new(Instant::now()),
        wall: Mutex::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)),
    });
    let database = broker_egress_database();
    let gateway = Gateway::with_parts_for_database(
        CountingTransport(Arc::clone(&sent)),
        BUDGETS,
        Arc::clone(&time) as Arc<dyn GatewayClock>,
        time as Arc<dyn Sleeper>,
        iaam_http::BrokerEgress::On,
        &database,
    );
    let Ok(gateway) = gateway else {
        panic!("the documented budget table was invalid");
    };
    for allowance in allowances {
        let request = HttpRequest::post(
            iaam_http::Destination::TinkoffProd,
            "/tinkoff.public.invest.api.contract.v1.OperationsService/GetOperationsByCursor",
            iaam_http::RequestBody::Json("{}".to_owned()),
        )
        .idempotent()
        .with_request_allowance(allowance);
        for attempt in 1..=300 {
            if let Err(error) = gateway.send(&request, None).await {
                panic!("sync allowance ended at attempt {attempt}: {error}");
            }
        }
        let result = gateway.send(&request, None).await;
        assert!(matches!(
            result,
            Err(iaam_http::GatewayError::RequestCeiling { ceiling: 300, .. })
        ));
    }
    assert_eq!(sent.load(Ordering::SeqCst), 600);
    assert_eq!(load_all(&services, owner).await, before);
}

#[tokio::test]
async fn a_failed_sync_releases_its_account() {
    let services = services();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let failing = FakeBroker {
        same_day_rows_keep_their_order: false,
        accounts: vec!["invented-one".to_owned()],
        requested_numbers: Mutex::new(Vec::new()),
        accounts_requests: AtomicUsize::new(0),
        moex_splits: false,
        source: held_channel(),
        identity_scope: IdentityScope::Account,
        operations: Err(BrokerError::Unreachable {
            broker: "test".to_owned(),
            detail: "offline".to_owned(),
            retry_after: None,
        }),
        portfolio: Ok(empty_portfolio()),
    };
    sync_broker(
        &services,
        &principal(owner),
        &failing,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect_err("the broker is offline");

    let after = HeldBroker::released();
    sync_broker(
        &services,
        &principal(owner),
        &after,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("the sync after a failure proceeds: {error}"));
    assert_eq!(after.calls(), 1);
}

/// A broker whose operations request panics.
struct PanickingBroker(SourceChannel);

#[async_trait]
impl BrokerChannel for PanickingBroker {
    async fn fetch_accounts(
        &self,
        _context: BrokerRequestContext<'_>,
    ) -> Result<Vec<iaam_app::ports::BrokerAccountDescription>, BrokerError> {
        Ok(Vec::new())
    }

    async fn fetch_operations(
        &self,
        _account: AccountId,
        _broker_account: &str,
        _from: Date,
        _to: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<ParsedOperations, BrokerError> {
        panic!("the broker adapter panicked");
    }

    async fn fetch_portfolio(
        &self,
        _account: AccountId,
        _broker_account: &str,
        _at: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<PortfolioSnapshot, BrokerError> {
        Ok(empty_portfolio())
    }

    fn channel(&self) -> SourceChannel {
        self.0.clone()
    }

    fn identity_scope(&self) -> IdentityScope {
        IdentityScope::Account
    }
}

#[tokio::test]
async fn a_panicked_sync_releases_its_account() {
    let services = Arc::new(services());
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();

    let panicking = Arc::clone(&services);
    let joined = tokio::spawn(async move {
        sync_broker(
            &panicking,
            &principal(owner),
            &PanickingBroker(held_channel()),
            account,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
    })
    .await;
    assert!(joined.is_err_and(|error| error.is_panic()));

    let after = HeldBroker::released();
    sync_broker(
        &services,
        &principal(owner),
        &after,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("the sync after a panic proceeds: {error}"));
}

/// A clock that moves only when something sleeps on it, or when the slow
/// T-Invest below takes its time to answer.
struct FakeTime {
    now: Mutex<Instant>,
    wall: Mutex<SystemTime>,
}

impl FakeTime {
    fn advance(&self, by: Duration) {
        *self.now.lock().expect("clock") += by;
        *self.wall.lock().expect("wall clock") += by;
    }
}

impl GatewayClock for FakeTime {
    fn now(&self) -> Instant {
        *self.now.lock().expect("clock")
    }

    fn now_boot(&self) -> Result<iaam_http::gateway::BootTime, String> {
        let elapsed = self
            .wall
            .lock()
            .expect("wall clock")
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|error| error.to_string())?;
        Ok(iaam_http::gateway::BootTime::new("test-boot", elapsed))
    }

    fn now_unix(&self) -> SystemTime {
        // The gateway dates a live answer and stamps the response cache
        // with `now_unix`, and the channel turns that moment into the
        // portfolio's observation date (`iaam-vg8te.1.1`). Letting the real
        // wall clock answer here would date a faked answer with the real
        // day, so the one-clock rule every other method keeps holds for
        // the stamp too: `wall` is the fictional day the test's data lives
        // on.
        *self.wall.lock().expect("wall clock")
    }
}

impl Sleeper for FakeTime {
    fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.advance(delay);
        Box::pin(async {})
    }
}

/// Time on tokio's paused timer: the gateway's clock and sleeps and the slow
/// T-Invest below all run on it, so a request still in flight at the deadline
/// loses a real race against it rather than a clock moved by hand.
struct PausedTime {
    start: Instant,
}

impl GatewayClock for PausedTime {
    fn now(&self) -> Instant {
        tokio::time::Instant::now().into_std()
    }

    fn now_boot(&self) -> Result<iaam_http::gateway::BootTime, String> {
        Ok(iaam_http::gateway::BootTime::new(
            "test-boot",
            Duration::from_secs(1_800_000_000) + self.now().duration_since(self.start),
        ))
    }
}

impl Sleeper for PausedTime {
    fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(delay))
    }
}

/// An invented instance database; the gateway's egress place is derived from
/// it, created beside it, and initialized with the fixture tally.
fn broker_egress_database() -> std::path::PathBuf {
    static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "iaam-app-sync-test-{}-{sequence}",
        std::process::id()
    ));
    std::fs::create_dir(&directory).expect("instance directory created");
    let database = directory.join("iaam.sqlite");
    std::fs::write(&database, "").expect("database file written");
    // The fixture tally is initialized in the place derived from the
    // database, and records a boot of its own, so no test starts inside the
    // conservative empty-pair state.
    let place = iaam_http::egress_directory_for(&database).expect("place derived");
    std::fs::create_dir(&place).expect("egress place created");
    std::fs::write(
        place.join("outbound-tally"),
        "iaam-outbound-tally-v4\ngeneration\t0\nboot\tfixture-boot\nhigh-water\t0\n",
    )
    .expect("initialized tally created");
    std::fs::write(place.join("outbound-tally-generation"), "0\n")
        .expect("initialized generation created");
    database
}

/// A T-Invest that answers every operations page, always with one more to
/// come, `step` after it was asked.
struct SlowTinvest {
    step: Duration,
    asked: Arc<AtomicUsize>,
}

impl Transport for SlowTinvest {
    async fn send(&self, _request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let page = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        tokio::time::sleep(self.step).await;
        let body = format!(
            r#"{{"hasNext":true,"nextCursor":"page-{page}","items":[{{"cursor":"row-{page}","brokerAccountId":"account","id":"op-{page}","date":"2026-03-10T10:11:12Z","type":"OPERATION_TYPE_INPUT","state":"OPERATION_STATE_EXECUTED"}}]}}"#
        );
        Ok(HttpResponse {
            status: 200,
            body: body.into_bytes(),
            retry_after: None,
            ..Default::default()
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_sync_that_outlasts_its_deadline_is_refused_by_it_naming_the_pages_and_writes_nothing() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });
    let asked = Arc::new(AtomicUsize::new(0));
    // Keep the runtime clock distinct from real setup time. The sync and
    // gateway must still use one clock for the same fifteen-minute deadline.
    tokio::time::advance(Duration::from_secs(60)).await;
    // Four minutes a page: pages are asked for at 0, 4, 8 and 12 minutes;
    // the fourth would answer at 16, past the sync's fifteen.
    let time = Arc::new(PausedTime {
        start: tokio::time::Instant::now().into_std(),
    });
    let database = broker_egress_database();
    let gateway = Gateway::with_parts_for_database(
        SlowTinvest {
            step: Duration::from_secs(4 * 60),
            asked: Arc::clone(&asked),
        },
        BUDGETS,
        Arc::clone(&time) as Arc<dyn GatewayClock>,
        time as Arc<dyn Sleeper>,
        iaam_http::BrokerEgress::On,
        &database,
    )
    .expect("the documented table is valid");
    let key = Key::from_bytes([5; 32]);
    let token = open(&key, &seal(&key, "invented-token")).expect("token opens");
    let client = TinkoffClient::new(Environment::Prod, token, Arc::new(gateway));
    let (seed_name, seed) = seed_for("tinkoff").expect("a T-Invest seed");
    let (dictionary, unreadable) = OperationKindDictionary::build(seed.iter().copied());
    assert!(unreadable.is_empty(), "{seed_name}: {unreadable:?}");
    let channel = TinkoffChannel::new(
        client,
        SourceId::new_random(),
        dictionary,
        Arc::clone(&services.directory),
    );
    let before = load_all(&services, owner).await;
    let started = tokio::time::Instant::now();

    let refused = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect_err("the deadline cuts the sync");

    // Tokio's timer rounds to milliseconds; the deadline itself must not
    // move with the real time spent preparing this paused-clock fixture.
    let took = started.elapsed();
    assert!(
        took <= SYNC_DEADLINE + Duration::from_secs(1),
        "the sync returned {took:?} after it started, past its deadline"
    );
    assert!(took >= SYNC_DEADLINE, "deadline expired early: {took:?}");
    assert_eq!(asked.load(Ordering::SeqCst), 4, "the fourth page was asked");
    assert!(
        matches!(
            refused,
            AppError::SourceUnreachable {
                retry_after: Some(_),
                ..
            }
        ),
        "{refused:?}"
    );
    let message = refused.to_string();
    assert!(message.contains("unreachable"), "{message}");
    assert!(message.contains("retry after"), "{message}");
    assert!(
        message.contains("operation pages fetched before it: 3"),
        "{message}"
    );
    assert_eq!(load_all(&services, owner).await, before);
}

/// A T-Invest that answers every call with 429 and a reset delay of `wait`.
struct ThrottlingTinvest {
    wait: Duration,
}

impl Transport for ThrottlingTinvest {
    async fn send(&self, _request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        Ok(HttpResponse {
            status: 429,
            body: b"{}".to_vec(),
            retry_after: Some(self.wait),
            ..Default::default()
        })
    }
}

fn channel_over<T: Transport + 'static>(transport: T, services: &AppServices) -> TinkoffChannel {
    channel_over_with(transport, SourceId::new_random(), services)
}

/// The same channel over a source the caller chooses: two syncs that must
/// speak for one channel identity — so the second can settle the first's
/// refusals — build both channels with one `SourceId`.
fn channel_over_with<T: Transport + 'static>(
    transport: T,
    source: SourceId,
    services: &AppServices,
) -> TinkoffChannel {
    channel_over_gateway(test_tinkoff_gateway(transport, false), source, services)
}

fn test_tinkoff_gateway<T: Transport + 'static>(transport: T, cached: bool) -> Arc<dyn Outbound> {
    // The gateway's wall clock dates live answers and cache stamps, and the
    // channel turns the moment into the portfolio's observation date. The
    // tests this helper serves request 2026-03-31 intervals with same-day
    // portfolios, so the wall sits on that day (noon UTC): the answer's own
    // date equals the requested `to`, and the sync records the claims
    // (`iaam-vg8te.1.1`).
    let time = Arc::new(FakeTime {
        now: Mutex::new(Instant::now()),
        wall: Mutex::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_774_958_400)),
    });
    let database = broker_egress_database();
    let build = if cached {
        Gateway::with_parts_for_database_with_response_cache
    } else {
        Gateway::with_parts_for_database
    };
    let gateway = build(
        transport,
        BUDGETS,
        Arc::clone(&time) as Arc<dyn GatewayClock>,
        time as Arc<dyn Sleeper>,
        iaam_http::BrokerEgress::On,
        &database,
    )
    .expect("the documented table is valid");
    Arc::new(gateway)
}

fn test_tinkoff_client(gateway: Arc<dyn Outbound>) -> TinkoffClient {
    let key = Key::from_bytes([5; 32]);
    let token = open(&key, &seal(&key, "invented-token")).expect("token opens");
    TinkoffClient::new(Environment::Prod, token, gateway)
}

fn channel_over_gateway(
    gateway: Arc<dyn Outbound>,
    source: SourceId,
    services: &AppServices,
) -> TinkoffChannel {
    let client = test_tinkoff_client(gateway);
    let (seed_name, seed) = seed_for("tinkoff").expect("a T-Invest seed");
    let (dictionary, unreadable) = OperationKindDictionary::build(seed.iter().copied());
    assert!(unreadable.is_empty(), "{seed_name}: {unreadable:?}");
    TinkoffChannel::new(client, source, dictionary, Arc::clone(&services.directory))
}

#[tokio::test]
async fn a_broker_that_stays_throttled_is_unreachable_for_the_minimum_pause() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });
    let channel = channel_over(
        ThrottlingTinvest {
            wait: Duration::from_secs(7),
        },
        &services,
    );

    let refused = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect_err("T-Invest never lets the call through");

    match refused {
        AppError::SourceUnreachable {
            origin,
            retry_after,
            ..
        } => {
            assert_eq!(origin, "tinkoff");
            assert_eq!(retry_after, Some(Duration::from_secs(60)));
        }
        other => panic!("expected an unreachable broker, got {other:?}"),
    }
}

/// A broker whose operations request always fails with `error`.
fn failing_broker(error: BrokerError) -> FakeBroker {
    FakeBroker {
        same_day_rows_keep_their_order: false,
        accounts: vec!["invented-one".to_owned()],
        requested_numbers: Mutex::new(Vec::new()),
        accounts_requests: AtomicUsize::new(0),
        moex_splits: false,
        source: held_channel(),
        identity_scope: IdentityScope::Account,
        operations: Err(error),
        portfolio: Ok(empty_portfolio()),
    }
}

async fn sync_error(broker: &FakeBroker) -> AppError {
    let services = services();
    sync_broker(
        &services,
        &principal(OwnerId::new_random()),
        broker,
        AccountId::new_random(),
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect_err("the broker fails")
}

#[tokio::test]
async fn an_unreachable_broker_keeps_its_wait_through_the_scenario() {
    let error = sync_error(&failing_broker(BrokerError::Unreachable {
        broker: "test".to_owned(),
        detail: "offline".to_owned(),
        retry_after: Some(Duration::from_millis(1_500)),
    }))
    .await;
    match error {
        AppError::SourceUnreachable {
            origin,
            detail,
            retry_after,
        } => {
            assert_eq!(origin, "test");
            assert_eq!(detail, "offline");
            assert_eq!(retry_after, Some(Duration::from_millis(1_500)));
        }
        other => panic!("expected an unreachable broker, got {other:?}"),
    }
}

#[tokio::test]
async fn a_broker_refusal_is_not_a_store_failure() {
    let error = sync_error(&failing_broker(BrokerError::Refused {
        broker: "test".to_owned(),
        detail: "token is invalid".to_owned(),
    }))
    .await;
    match error {
        AppError::SourceRefused { origin, detail } => {
            assert_eq!(origin, "test");
            assert!(detail.starts_with("token is invalid"), "{detail}");
            // A source's refusal is general; which access to fix is the
            // broker's own advice, carried in the detail.
            assert!(detail.contains("check the broker access"), "{detail}");
        }
        other => panic!("expected a broker refusal, got {other:?}"),
    }
}

/// An answer that cannot be read is the source's answer failing, not our
/// store: the classification says whose side failed, and a repeat of the
/// same call meets the same unreadable answer (iaam-vg8te.1.2).
#[tokio::test]
async fn an_unparsable_broker_answer_is_the_source_unreadable() {
    let error = sync_error(&failing_broker(BrokerError::Unparsable {
        broker: "test".to_owned(),
        detail: "not json".to_owned(),
    }))
    .await;
    match &error {
        AppError::SourceUnreadable { origin, detail } => {
            assert_eq!(origin, "test");
            assert_eq!(detail, "not json");
            assert_eq!(error.code(), "source_unreadable");
        }
        other => panic!("expected a source-unreadable classification, got {other:?}"),
    }
}

/// **Nothing is written until both of the broker's answers are in.** A sync
/// that recorded the operations and then lost the portfolio would leave a
/// journal the caller was told had not changed; fetching both first keeps the
/// refusal honest.
#[tokio::test]
async fn a_broker_whose_portfolio_fails_leaves_the_journal_unchanged() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    let mut broker = api(
        account,
        SourceId::new_random(),
        trade_without_custody(account, instrument),
    );
    broker.portfolio = Err(BrokerError::Unreachable {
        broker: "test".to_owned(),
        detail: "offline".to_owned(),
        retry_after: None,
    });

    let error = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect_err("the portfolio request fails");

    assert!(
        matches!(error, AppError::SourceUnreachable { .. }),
        "{error:?}"
    );
    assert!(load_all(&services, owner).await.is_empty());
}

/// iaam-ge08: a sync whose portfolio fetch fails after rows were refused
/// leaves no coverage gap behind, and no question either. The gap is not a fact
/// about the attempt that may outlive it: it and the assertions land together
/// or not at all (ADR 0042 point 1).
#[tokio::test]
async fn a_portfolio_that_fails_after_rows_were_refused_leaves_no_gap() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let source = SourceId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    let mut broker = api(account, source, trade_without_custody(account, instrument));
    broker.operations = Ok(ParsedOperations {
        has_out_of_interval_trade: false,
        report_backed_fills: Default::default(),
        fill_commission_orders: Vec::new(),
        accepted: vec![trade_without_custody(account, instrument)],
        journal: Vec::new(),
        pending_redemptions: Vec::new(),
        quarantined: vec![iaam_app::ports::Quarantined {
            raw: serde_json::json!({ "symbol": "FIXT@MISX" }),
            reason: "symbol FIXT@MISX is not resolved to an instrument".to_owned(),
            dimensions: dimensions(&[Dimension::Positions]),
        }],
    });
    broker.portfolio = Err(BrokerError::Unreachable {
        broker: "test".to_owned(),
        detail: "offline".to_owned(),
        retry_after: None,
    });

    let error = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect_err("the portfolio request fails");
    assert!(
        matches!(error, AppError::SourceUnreachable { .. }),
        "{error:?}"
    );

    let events = load_all(&services, owner).await;
    assert!(
        events.is_empty(),
        "a refused row without the assertions of its attempt leaves no fact and no gap: {:?}",
        events
            .iter()
            .map(|event| event.kind.discriminant())
            .collect::<Vec<_>>()
    );
    let open = services
        .store
        .list_open_sync_refusals(
            owner,
            account,
            &source.inner().to_string(),
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap_or_else(|error| panic!("list refusals: {error}"));
    assert!(
        open.is_empty(),
        "and no question the attempt did not live to keep: {open:?}"
    );
}

// --- iaam-xzz5.3.2: a sync reaches the broker's own account --------------

/// A channel with nothing to say but an access that sees `accounts`.
fn quiet_broker(accounts: Vec<String>) -> FakeBroker {
    FakeBroker {
        same_day_rows_keep_their_order: false,
        source: held_channel(),
        identity_scope: IdentityScope::Account,
        operations: Ok(empty_operations()),
        portfolio: Ok(empty_portfolio()),
        accounts,
        requested_numbers: Mutex::new(Vec::new()),
        accounts_requests: AtomicUsize::new(0),
        moex_splits: false,
    }
}

async fn seed_bound_account(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
    number: &str,
) {
    services
        .store
        .upsert_account(
            owner,
            iaam_app::ports::AccountView {
                id: account,
                title: "Main".to_owned(),
                institution: Some("Test Bank".to_owned()),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("seed account: {error}"));
    services
        .store
        .record_broker_account_binding(owner, account, &broker_code(), number.to_owned())
        .await
        .unwrap_or_else(|error| panic!("seed binding: {error}"));
}

#[tokio::test]
async fn a_bound_account_syncs_with_the_brokers_own_number() {
    let services = services();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    seed_bound_account(&services, owner, account, "bound-7").await;
    let broker = quiet_broker(vec!["seen-1".to_owned(), "seen-2".to_owned()]);

    let outcome = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &broker,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: broker_code(),
            account,
            from: date!(2026 - 03 - 01),
            to: date!(2026 - 03 - 31),
        },
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));

    assert_eq!(
        broker
            .requested_numbers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_slice(),
        ["bound-7", "bound-7"],
        "both requests carry the bound number, and only it"
    );
    assert_eq!(
        broker.accounts_requests.load(Ordering::SeqCst),
        0,
        "a stored binding means the access is never asked what it sees"
    );
    assert!(!outcome.binding_recorded, "the binding already stood");
}

#[tokio::test]
async fn an_unbound_account_is_bound_to_the_one_account_the_access_sees() {
    let services = services();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    services
        .store
        .upsert_account(
            owner,
            iaam_app::ports::AccountView {
                id: account,
                title: "Main".to_owned(),
                institution: Some("Test Bank".to_owned()),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("seed account: {error}"));
    let broker = quiet_broker(vec!["solo".to_owned()]);

    let outcome = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &broker,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: broker_code(),
            account,
            from: date!(2026 - 03 - 01),
            to: date!(2026 - 03 - 31),
        },
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));

    assert!(
        outcome.binding_recorded,
        "the answer says the sync bound it"
    );
    assert_eq!(
        services
            .store
            .broker_account_binding(owner, account, &broker_code())
            .await
            .unwrap_or_else(|error| panic!("binding read: {error}")),
        Some("solo".to_owned()),
    );
    assert_eq!(
        broker
            .requested_numbers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_slice(),
        ["solo", "solo"],
    );
}
/// **A sync that fails after discovering the account leaves no binding.**
/// The binding is written only once both of the broker's answers are in:
/// a number whose operations or portfolio never arrived has proven
/// nothing, and a binding recorded anyway would make the next sync skip
/// the discovery and trust a number nothing confirmed.
#[tokio::test]
async fn a_sync_that_fails_after_discovery_leaves_no_binding() {
    let services = services();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    services
        .store
        .upsert_account(
            owner,
            iaam_app::ports::AccountView {
                id: account,
                title: "Main".to_owned(),
                institution: Some("Test Bank".to_owned()),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("seed account: {error}"));
    let mut broker = quiet_broker(vec!["solo".to_owned()]);
    broker.operations = Err(BrokerError::Unreachable {
        broker: "test".to_owned(),
        detail: "offline".to_owned(),
        retry_after: None,
    });

    let error = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &broker,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: broker_code(),
            account,
            from: date!(2026 - 03 - 01),
            to: date!(2026 - 03 - 31),
        },
    )
    .await
    .expect_err("the operations request fails");

    assert!(
        matches!(error, AppError::SourceUnreachable { .. }),
        "{error:?}"
    );
    assert!(
        load_all(&services, owner).await.is_empty(),
        "the journal is unchanged"
    );
    assert_eq!(
        services
            .store
            .broker_account_binding(owner, account, &broker_code())
            .await
            .unwrap_or_else(|error| panic!("binding read: {error}")),
        None,
        "no binding stands behind a failed sync"
    );

    // The next sync asks the access again and binds on its own success.
    broker.operations = Ok(empty_operations());
    let outcome = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &broker,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: broker_code(),
            account,
            from: date!(2026 - 03 - 01),
            to: date!(2026 - 03 - 31),
        },
    )
    .await
    .unwrap_or_else(|error| panic!("the retry: {error}"));

    assert!(outcome.binding_recorded, "the retry binds it");
    assert_eq!(
        services
            .store
            .broker_account_binding(owner, account, &broker_code())
            .await
            .unwrap_or_else(|error| panic!("binding read: {error}")),
        Some("solo".to_owned()),
    );
    assert_eq!(
        broker.accounts_requests.load(Ordering::SeqCst),
        2,
        "the retry discovered the account again"
    );
}

#[tokio::test]
async fn several_candidates_refuse_the_sync_before_anything_is_fetched() {
    let services = services();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    services
        .store
        .upsert_account(
            owner,
            iaam_app::ports::AccountView {
                id: account,
                title: "Main".to_owned(),
                institution: Some("Test Bank".to_owned()),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("seed account: {error}"));
    let broker = quiet_broker(vec!["one".to_owned(), "two".to_owned(), "three".to_owned()]);

    let error = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &broker,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: broker_code(),
            account,
            from: date!(2026 - 03 - 01),
            to: date!(2026 - 03 - 31),
        },
    )
    .await
    .expect_err("the sync must refuse, not guess");

    let AppError::BrokerAccountAmbiguous {
        broker: code,
        candidates,
    } = error
    else {
        panic!("expected the ambiguity refusal, got {error:?}");
    };
    assert_eq!(code, "tinkoff");
    assert_eq!(
        candidates,
        ["one", "two", "three"],
        "the refusal names them"
    );
    assert_eq!(
        broker.accounts_requests.load(Ordering::SeqCst),
        1,
        "the access was asked once, to learn the candidates"
    );
    assert!(
        broker
            .requested_numbers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty(),
        "nothing was fetched for the interval"
    );
    assert!(
        load_all(&services, owner).await.is_empty(),
        "and nothing was written"
    );
}

#[tokio::test]
async fn an_access_that_sees_no_account_refuses_the_sync() {
    let services = services();
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    services
        .store
        .upsert_account(
            owner,
            iaam_app::ports::AccountView {
                id: account,
                title: "Main".to_owned(),
                institution: Some("Test Bank".to_owned()),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("seed account: {error}"));
    let broker = quiet_broker(Vec::new());

    let error = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &broker,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: broker_code(),
            account,
            from: date!(2026 - 03 - 01),
            to: date!(2026 - 03 - 31),
        },
    )
    .await
    .expect_err("the sync must refuse");

    assert!(
        matches!(error, AppError::BrokerAccountUnseen { ref broker } if broker == "tinkoff"),
        "expected the unseen refusal, got {error:?}"
    );
    assert!(load_all(&services, owner).await.is_empty());
}

// --- iaam-vg8te.1.1: a served portfolio keeps the day it was answered ------

/// A gateway clock whose `now_unix` — the reading the gateway dates live
/// answers and response-cache stamps with — is a wall time the test moves
/// by hand. A portfolio read can then be fetched on one UTC day and served
/// from the cache on another, within the hour, and the answer keeps the day
/// it was first seen (`iaam-vg8te.1.1`).
struct WallTime {
    now: Mutex<Instant>,
    wall: Mutex<SystemTime>,
}

impl WallTime {
    fn at(wall: SystemTime) -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(Instant::now()),
            wall: Mutex::new(wall),
        })
    }

    fn set_wall(&self, wall: SystemTime) {
        *self.wall.lock().expect("wall clock") = wall;
    }
}

impl GatewayClock for WallTime {
    fn now(&self) -> Instant {
        *self.now.lock().expect("clock")
    }

    fn now_boot(&self) -> Result<iaam_http::gateway::BootTime, String> {
        let elapsed = self
            .wall
            .lock()
            .expect("wall clock")
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(|error| error.to_string())?;
        Ok(iaam_http::gateway::BootTime::new("test-boot", elapsed))
    }

    fn now_unix(&self) -> SystemTime {
        *self.wall.lock().expect("wall clock")
    }
}

impl Sleeper for WallTime {
    fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        *self.now.lock().expect("clock") += delay;
        *self.wall.lock().expect("wall clock") += delay;
        Box::pin(async {})
    }
}

/// A T-Invest that answers the reads of a portfolio sync: one empty
/// operations page per operations cursor, and the portfolio body only to
/// the first portfolio request. A second portfolio read inside the hour is
/// served by the response cache, so the transport never sees it and counts
/// only the one it answered.
struct CachedPortfolioTinvest {
    operations: String,
    portfolio: String,
    portfolio_asked: Arc<AtomicUsize>,
}

impl Transport for CachedPortfolioTinvest {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        if request
            .path()
            .ends_with("InstrumentsService/GetInstrumentBy")
        {
            return Ok(HttpResponse {
                status: 200,
                body: invented_description(request).into_bytes(),
                ..Default::default()
            });
        }
        if request.path().ends_with("/GetOperationsByCursor") {
            return Ok(HttpResponse {
                status: 200,
                body: self.operations.as_bytes().to_vec(),
                retry_after: None,
                ..Default::default()
            });
        }
        assert!(
            request.path().ends_with("/GetPortfolio"),
            "unexpected request: {}",
            request.path()
        );
        self.portfolio_asked.fetch_add(1, Ordering::SeqCst);
        Ok(HttpResponse {
            status: 200,
            body: self.portfolio.as_bytes().to_vec(),
            retry_after: None,
            ..Default::default()
        })
    }
}

/// The T-Invest channel over a gateway whose wall clock the test owns.
/// The response cache is on, as it is on a production gateway: the whole
/// point of these tests is a portfolio read answered the second time from
/// the cache, dated by the moment it was first fetched
/// (`iaam-vg8te.1.1`).
fn tinkoff_channel_with_time<T: Transport + 'static>(
    transport: T,
    source: SourceId,
    time: Arc<WallTime>,
    services: &AppServices,
) -> TinkoffChannel {
    let database = broker_egress_database();
    let gateway = Gateway::with_parts_for_database_with_response_cache(
        transport,
        BUDGETS,
        Arc::clone(&time) as Arc<dyn GatewayClock>,
        time as Arc<dyn Sleeper>,
        iaam_http::BrokerEgress::On,
        &database,
    )
    .expect("the documented table is valid");
    let key = Key::from_bytes([5; 32]);
    let token = open(&key, &seal(&key, "invented-token")).expect("token opens");
    let client = TinkoffClient::new(Environment::Prod, token, Arc::new(gateway));
    let (seed_name, seed) = seed_for("tinkoff").expect("a T-Invest seed");
    let (dictionary, unreadable) = OperationKindDictionary::build(seed.iter().copied());
    assert!(unreadable.is_empty(), "{seed_name}: {unreadable:?}");
    TinkoffChannel::new(client, source, dictionary, Arc::clone(&services.directory))
}

/// A portfolio fetched on day D and served from the response cache on day
/// D+1 — within the hour, so the cache serves it — is dated by its own
/// observation moment, not by the sync's clock: the sync asked day D+1, the
/// receipt still dates to day D, but is not proof of either day's closing
/// position. The cached answer is retained and never requested twice.
#[tokio::test]
async fn a_cached_portfolio_keeps_the_day_it_was_answered_and_withholds_on_the_next_day() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let day_d = services_with(date!(2026 - 04 - 01), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    let day_d_plus_one = services_with(date!(2026 - 04 - 02), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    let time = WallTime::at(SystemTime::from(datetime!(2026 - 04 - 01 23:20 UTC)));
    let portfolio_asked = Arc::new(AtomicUsize::new(0));
    let transport = CachedPortfolioTinvest {
        operations: r#"{"hasNext":false,"items":[]}"#.to_owned(),
        portfolio: format!(
            r#"{{"positions":[{{"instrumentType":"share","quantity":{{"units":"1","nano":0}},"positionUid":"aaaaaaaa-0000-0000-0000-000000000001","instrumentUid":"{instrument_uid}","blocked":false}}]}}"#,
            instrument_uid = instrument.inner(),
        ),
        portfolio_asked: Arc::clone(&portfolio_asked),
    };
    let channel =
        tinkoff_channel_with_time(transport, SourceId::new_random(), Arc::clone(&time), &day_d);

    // Day D, half past eleven at night: the live read is dated 23:20 UTC
    // and stored in the cache. Receipt does not prove day D's closing position.
    let first = sync_broker(
        &day_d,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 04 - 01),
        date!(2026 - 04 - 01),
    )
    .await
    .unwrap_or_else(|error| panic!("day D sync: {error}"));
    assert_eq!(first.assertions, 0, "{:?}", first.recorded);

    // Day D+1, five minutes past midnight: within the hour, so the same
    // read is served by the cache, still dated by the moment it was first
    // fetched. The next sync keeps the original receipt and withholds Closing.
    time.set_wall(SystemTime::from(datetime!(2026 - 04 - 02 00:05 UTC)));
    let second = sync_broker(
        &day_d_plus_one,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 04 - 02),
        date!(2026 - 04 - 02),
    )
    .await
    .unwrap_or_else(|error| panic!("day D+1 sync: {error}"));

    assert_eq!(second.assertions, 0, "{:?}", second.recorded);
    assert_eq!(
        second.assertions_withheld,
        Some(AssertionsWithheld::PortfolioObservationNotClosing {
            as_of: Some(date!(2026 - 04 - 01)),
        }),
        "the withheld portfolio is dated by the answer's own day, not the sync's clock"
    );
    assert_eq!(
        portfolio_asked.load(Ordering::SeqCst),
        1,
        "the day-D+1 read was served by the cache, never re-sent"
    );
    let events = load_all(&day_d_plus_one, owner).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::ControlAssertion { .. })),
        "a portfolio describing day D must not become a claim of day D+1"
    );
}

/// A portfolio fetched and served from the cache on one day — the serve
/// still inside the hour — retains its receipt but still cannot prove a close.
#[tokio::test]
async fn a_same_day_cached_portfolio_is_an_observation_not_a_closing_assertion() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let first = services_with(date!(2026 - 04 - 05), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    let second = services_with(date!(2026 - 04 - 05), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    let time = WallTime::at(SystemTime::from(datetime!(2026 - 04 - 05 10:00 UTC)));
    let portfolio_asked = Arc::new(AtomicUsize::new(0));
    let transport = CachedPortfolioTinvest {
        operations: r#"{"hasNext":false,"items":[]}"#.to_owned(),
        portfolio: format!(
            r#"{{"positions":[{{"instrumentType":"share","quantity":{{"units":"1","nano":0}},"positionUid":"aaaaaaaa-0000-0000-0000-000000000001","instrumentUid":"{instrument_uid}","blocked":false}}]}}"#,
            instrument_uid = instrument.inner(),
        ),
        portfolio_asked: Arc::clone(&portfolio_asked),
    };
    let channel =
        tinkoff_channel_with_time(transport, SourceId::new_random(), Arc::clone(&time), &first);

    // Day E at ten in the morning: the live read populates the cache.
    let first_sync = sync_broker(
        &first,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 04 - 05),
        date!(2026 - 04 - 05),
    )
    .await
    .unwrap_or_else(|error| panic!("first same-day sync: {error}"));
    assert_eq!(first_sync.assertions, 0, "{:?}", first_sync.recorded);
    let original = iaam_app::scenarios::broker_snapshot::broker_portfolio_snapshot(
        &first,
        &principal(owner),
        account,
        broker_code().as_str(),
    )
    .await
    .unwrap();
    assert!(original.observed_at.is_some());

    // Day E, half past ten: served from the cache, retaining the original receipt.
    time.set_wall(SystemTime::from(datetime!(2026 - 04 - 05 10:30 UTC)));
    let second_sync = sync_broker(
        &second,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 04 - 05),
        date!(2026 - 04 - 05),
    )
    .await
    .unwrap_or_else(|error| panic!("second same-day sync: {error}"));

    assert_eq!(second_sync.assertions, 0, "{:?}", second_sync.recorded);
    assert_eq!(
        second_sync.assertions_withheld,
        Some(AssertionsWithheld::PortfolioObservationNotClosing {
            as_of: Some(date!(2026 - 04 - 05)),
        })
    );
    assert_eq!(
        portfolio_asked.load(Ordering::SeqCst),
        1,
        "the second read was served by the cache"
    );
    let events = load_all(&second, owner).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::ControlAssertion { .. }))
    );
    let stored = iaam_app::scenarios::broker_snapshot::broker_portfolio_snapshot(
        &second,
        &principal(owner),
        account,
        broker_code().as_str(),
    )
    .await
    .unwrap();
    assert_eq!(stored.observed_at, original.observed_at);
    assert_eq!(
        stored.comparisons[&instrument].status.code(),
        "incomparable"
    );
}

struct AccountingPagesTinvest {
    pages: Vec<String>,
    asked: Arc<Mutex<Vec<Option<String>>>>,
}

impl Transport for AccountingPagesTinvest {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        if request
            .path()
            .ends_with("InstrumentsService/GetInstrumentBy")
        {
            return Ok(HttpResponse {
                status: 200,
                body: invented_description(request).into_bytes(),
                ..Default::default()
            });
        }
        assert!(request.path().ends_with("/GetOperationsByCursor"));
        let body: serde_json::Value =
            serde_json::from_str(request.body().expect("operations request body").payload())
                .expect("operations request JSON");
        let mut asked = self.asked.lock().expect("requested cursors");
        let page = self
            .pages
            .get(asked.len())
            .expect("only two pages requested");
        asked.push(body["cursor"].as_str().map(str::to_owned));
        Ok(HttpResponse {
            status: 200,
            body: page.as_bytes().to_vec(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn distinct_t_invest_fee_and_fill_keys_are_not_possible_duplicates_and_resync_is_duplicate() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "DISTINCTFILLS");
    });
    let fee = |id: &str| {
        serde_json::json!({
            "id": id, "cursor": id, "brokerAccountId": "invented-account",
            "date": "2026-03-15T10:00:00Z", "type": "OPERATION_TYPE_BROKER_FEE",
            "state": "OPERATION_STATE_EXECUTED", "quantityDone": "0",
            "payment": {"units":"-9876543", "nano":0, "currency":"rub"}
        })
    };
    let trade = serde_json::json!({
        "id":"two-identical-fills", "cursor":"two-identical-fills",
        "brokerAccountId":"invented-account", "date":"2026-03-15T10:00:00Z",
        "type":"OPERATION_TYPE_BUY", "state":"OPERATION_STATE_EXECUTED",
        "instrumentUid":instrument.inner().to_string(), "positionUid":"invented-position",
        "quantityDone":"2",
        "payment":{"units":"-2469134", "nano":0, "currency":"rub"},
        "tradesInfo":{"trades":[
            {"num":"distinct-fill-one", "date":"2026-03-15T10:00:00Z", "quantity":"1",
             "price":{"units":"1234567", "nano":0, "currency":"rub"}},
            {"num":"distinct-fill-two", "date":"2026-03-15T10:00:00Z", "quantity":"1",
             "price":{"units":"1234567", "nano":0, "currency":"rub"}}
        ]}
    });
    let channel = channel_over(
        CachedPortfolioTinvest {
            operations: serde_json::json!({"hasNext":false,
                "items":[fee("distinct-fee-one"), fee("distinct-fee-two"), trade]})
            .to_string(),
            portfolio: r#"{"positions":[]}"#.to_owned(),
            portfolio_asked: Arc::new(AtomicUsize::new(0)),
        },
        &services,
    );
    let _log = iaam_app::test_log::Log::capture(tracing::Level::DEBUG);
    let first = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("sync invented single page");
    // Equal economic details do not imply the same fact: within this channel,
    // distinct authoritative operation/fill keys identify distinct executions.
    assert_eq!(first.recorded.len(), 4, "{:?}", first.recorded);
    assert_eq!(first.possible_duplicates, 0, "{:?}", first.recorded);
    assert_eq!(first.duplicates, 0);
    assert!(
        first
            .recorded
            .iter()
            .all(|verdict| matches!(verdict, Verdict::Provisional { .. }))
    );
    let events = load(&services, owner).await;
    assert_eq!(events.len(), 4);
    let keys = events
        .iter()
        .map(|event| {
            event
                .provenance
                .source_operation_id()
                .expect("each fee and fill has a source key")
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        keys.len(),
        4,
        "operation and fill keys must remain distinct"
    );

    let second = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("resync same invented keys");
    assert_eq!(second.duplicates, 4, "{:?}", second.recorded);
    assert_eq!(second.possible_duplicates, 0);
    assert!(
        second
            .recorded
            .iter()
            .all(|verdict| matches!(verdict, Verdict::Duplicate { .. }))
    );
    assert_eq!(load(&services, owner).await.len(), 4);

    let logs = _log.text();
    assert!(!logs.contains("verdict=\"possible_duplicate\""), "{logs}");
    let distinct_keys = logs
        .lines()
        .filter(|line| {
            line.contains("DEBUG")
                && line.contains("verdict=\"fresh\"")
                && line.contains("rule=\"distinct_source_keys_within_channel\"")
        })
        .collect::<Vec<_>>();
    assert_eq!(distinct_keys.len(), 2, "second fee and second fill: {logs}");
    let key_matches = logs
        .lines()
        .filter(|line| {
            line.contains("DEBUG")
                && line.contains("verdict=\"duplicate\"")
                && line.contains("rule=\"key_match\"")
        })
        .collect::<Vec<_>>();
    assert_eq!(key_matches.len(), 4, "every resynced key: {logs}");
    for amount in ["987654300", "123456700", "246913400"] {
        assert!(!logs.contains(amount), "amount value leaked: {logs}");
    }
}

#[tokio::test]
async fn operation_pages_account_for_source_rows_without_counting_trade_fills_as_rows() {
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_instrument(store, instrument, "ACCOUNTING");
    });
    let row = |id: &str, kind: &str, state: &str| {
        serde_json::json!({
            "id": id, "cursor": id, "brokerAccountId": "invented-account",
            "date": "2026-03-15T10:00:00Z", "type": kind, "state": state,
            "quantityDone": "0"
        })
    };
    let no_buy = row(
        "no-buy-fills",
        "OPERATION_TYPE_BUY",
        "OPERATION_STATE_PROGRESS",
    );
    let no_sell = row(
        "no-sell-fills",
        "OPERATION_TYPE_SELL",
        "OPERATION_STATE_CANCELED",
    );
    let mut deposit = row(
        "deposit",
        "OPERATION_TYPE_INPUT",
        "OPERATION_STATE_EXECUTED",
    );
    deposit["payment"] = serde_json::json!({"units":"10", "nano":0, "currency":"rub"});
    let mut cancelled = deposit.clone();
    cancelled["id"] = "cancelled-deposit".into();
    cancelled["state"] = "OPERATION_STATE_CANCELED".into();
    let mut malformed = deposit.clone();
    malformed["id"] = "sub-minor-payment".into();
    malformed["payment"]["nano"] = 1.into();
    let mut trade = row(
        "two-fills",
        "OPERATION_TYPE_BUY",
        "OPERATION_STATE_EXECUTED",
    );
    trade["instrumentUid"] = instrument.inner().to_string().into();
    trade["positionUid"] = "invented-position".into();
    trade["quantityDone"] = "2".into();
    trade["payment"] = serde_json::json!({"units":"-20", "nano":0, "currency":"rub"});
    trade["tradesInfo"] = serde_json::json!({"trades":[
        {"num":"fill-one", "date":"2026-03-15T10:00:00Z", "quantity":"1",
         "price":{"units":"10", "nano":0, "currency":"rub"}},
        {"num":"fill-two", "date":"2026-03-15T10:01:00Z", "quantity":"1",
         "price":{"units":"10", "nano":0, "currency":"rub"}}
    ]});
    let asked = Arc::new(Mutex::new(Vec::new()));
    let channel = channel_over(
        AccountingPagesTinvest {
            pages: vec![
                serde_json::json!({"hasNext":true, "nextCursor":"page-two",
                "items":[no_buy, deposit, cancelled]})
                .to_string(),
                serde_json::json!({"hasNext":false, "items":[no_sell, malformed, trade]})
                    .to_string(),
            ],
            asked: Arc::clone(&asked),
        },
        &services,
    );
    let _log = iaam_app::test_log::Log::capture(tracing::Level::DEBUG);
    let result = channel
        .fetch_operations(
            account,
            "invented-account",
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
            BrokerRequestContext {
                deadline: None,
                allowance: &RequestAllowance::new(20),
                known: &[],
            },
        )
        .await
        .expect("read both invented operation pages");
    assert_eq!(
        *asked.lock().expect("requested cursors"),
        vec![None, Some("page-two".to_owned())]
    );
    assert_eq!(result.accepted.len(), 3, "deposit and two execution fills");
    assert!(result.journal.is_empty());
    assert!(result.pending_redemptions.is_empty());
    assert_eq!(result.quarantined.len(), 2);
    assert!(
        result
            .quarantined
            .iter()
            .any(|row| row.raw["id"] == "cancelled-deposit")
    );
    assert!(
        result
            .quarantined
            .iter()
            .any(|row| row.raw["id"] == "sub-minor-payment")
    );
    let logs = _log.text();
    // The source-row equation is 6 = 2 accepted + 2 quarantined + 2 reduced.
    // Three emitted operations must not be substituted for the two accepted rows.
    let summary = logs
        .lines()
        .find(|line| {
            line.contains("phase=\"fetch_operations\"") && line.contains("status=\"complete\"")
        })
        .unwrap_or_else(|| panic!("missing source-row summary: {logs}"));
    for field in [
        "received=6",
        "source_rows_accepted=2",
        "quarantined=2",
        "reduced_no_execution_trades=2",
        "emitted_operations=3",
        "quarantined_parse=1",
        "quarantined_order_state=1",
        "quarantined_instrument_resolution=0",
        "quarantined_securities_transfer=0",
        "quarantined_trade=0",
        "quarantined_conversion=0",
    ] {
        assert!(summary.contains(field), "missing {field}: {summary}");
    }
    let pages = logs
        .lines()
        .find(|line| {
            line.contains("phase=\"fetch_operation_pages\"") && line.contains("status=\"complete\"")
        })
        .unwrap_or_else(|| panic!("missing page summary: {logs}"));
    assert!(pages.contains("pages_fetched=2"), "{pages}");
    assert!(pages.contains("received=6"), "{pages}");
    let page_logs = logs
        .lines()
        .filter(|line| line.contains("DEBUG") && line.contains("phase=\"fetch_operation_pages\""))
        .collect::<Vec<_>>();
    assert_eq!(page_logs.len(), 2, "{logs}");
    for (index, line) in page_logs.iter().enumerate() {
        assert!(line.contains(&format!("page={}", index + 1)), "{line}");
        assert!(line.contains("received=3"), "{line}");
    }
    for (id, kind) in [
        ("no-buy-fills", "OPERATION_TYPE_BUY"),
        ("no-sell-fills", "OPERATION_TYPE_SELL"),
    ] {
        let line = logs
            .lines()
            .find(|line| {
                line.contains("DEBUG") && line.contains(id) && line.contains("no_execution_trades")
            })
            .unwrap_or_else(|| panic!("missing reduction diagnostic for {id}: {logs}"));
        assert!(line.contains(kind), "missing source operation type: {line}");
    }
    for (id, reason) in [
        ("sub-minor-payment", "parse"),
        ("cancelled-deposit", "order_state"),
    ] {
        let line = logs
            .lines()
            .find(|line| {
                line.contains("DEBUG")
                    && line.contains(&format!("operation_id=\"{id}\""))
                    && line.contains(&format!("reason=\"{reason}\""))
            })
            .unwrap_or_else(|| panic!("missing quarantine diagnostic for {id}: {logs}"));
        assert!(
            line.contains("source_kind=\"OPERATION_TYPE_INPUT\""),
            "{line}"
        );
        assert!(line.contains(&format!("reason=\"{reason}\"")), "{line}");
    }
}

#[tokio::test]
async fn outbound_transfers_require_holdings_and_retry_without_consuming_refused_rows() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDSHARE");
    });
    let mut purchase = trade_without_custody(account, instrument);
    purchase.dates = OperationDates {
        trade: Some(date!(2026 - 03 - 10)),
        settled: Some(date!(2026 - 03 - 10)),
        cash_posted: Some(date!(2026 - 03 - 10)),
        paid: None,
    };
    let transfer = |id: &str, day: Date| {
        let mut operation = trade_without_custody(account, instrument);
        operation.kind = OperationKind::SecuritiesTransferOut {
            instrument,
            quantity: Dec::one(),
        };
        operation.dates = OperationDates {
            trade: Some(day),
            settled: None,
            cash_posted: None,
            paid: None,
        };
        operation.source_operation_id = Some(id.to_owned());
        operation
    };
    let mut too_large = transfer("OUT-TOO-LARGE", date!(2026 - 03 - 10));
    too_large.kind = OperationKind::SecuritiesTransferOut {
        instrument,
        quantity: Dec::new(rust_decimal::Decimal::from(2)),
    };
    // Deliberately newest first: an accepted earlier buy must support the
    // first later transfer, but neither a future buy nor an exhausted holding can.
    let mut broker = api_with_claims(SourceId::new_random(), purchase.clone(), vec![]);
    broker.operations.as_mut().unwrap().accepted = vec![
        transfer("OUT-EXHAUSTED", date!(2026 - 03 - 12)),
        transfer("OUT-VALID", date!(2026 - 03 - 11)),
        purchase,
        too_large,
        transfer("OUT-BEFORE-BUY", date!(2026 - 03 - 09)),
    ];
    // The repeat deduplicates the buy, valid transfer, and refusal coverage gap.
    for expected_duplicates in [0, 3] {
        let outcome = sync_broker(
            &services,
            &principal(owner),
            &broker,
            account,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .expect("transfer sync");
        assert_eq!(outcome.set_aside, 3);
        assert_eq!(outcome.duplicates, expected_duplicates);
        assert_eq!(
            outcome
                .recorded
                .iter()
                .filter(|verdict| matches!(verdict, Verdict::Quarantined { .. }))
                .count(),
            3
        );
    }
    let events = load(&services, owner).await;
    let transfers: Vec<_> = events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::SecuritiesTransferOut { .. }))
        .collect();
    assert_eq!(transfers.len(), 1);
    assert_eq!(
        transfers[0].provenance.source_operation_id(),
        Some("OUT-VALID")
    );
    let gap = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::ImportCoverageGap { dimensions, .. } => Some(dimensions),
            _ => None,
        })
        .expect("refusals leave a coverage gap");
    assert_eq!(
        gap,
        &dimensions(&[Dimension::Positions, Dimension::TaxBasis])
    );
}

#[tokio::test]
async fn outbound_transfers_and_redemptions_share_one_transactional_journal_read() {
    use iaam_core::event::corporate_action::CorporateAction;
    use iaam_core::event::provenance::RawHash;
    use iaam_core::money::{Money, Quantity};
    use iaam_ingest::operation::{NormalizationContext, normalize};

    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let history_source = SourceId::new_random();
    let dated = |day| OperationDates {
        trade: Some(day),
        settled: Some(day),
        cash_posted: Some(day),
        paid: None,
    };
    let mut historical_purchase = trade_without_custody(account, instrument);
    historical_purchase.dates = dated(date!(2026 - 03 - 01));
    historical_purchase.source_operation_id = Some("INVENTED-OLD-BUY".to_owned());
    let historical_purchase = normalize(
        &historical_purchase,
        &NormalizationContext {
            owner,
            source: history_source,
            parser_version: ParserVersion("history/1".to_owned()),
        },
    )
    .unwrap()
    .event;
    let reversal_day = date!(2026 - 03 - 25);
    let reversal = Event {
        id: EventId::new_random(),
        dates: EventDates::for_cash(CashPostedDate(reversal_day)),
        order: EffectiveOrder::new(reversal_day, 1),
        provenance: Provenance::new(
            history_source,
            RawHash::parse(&"f".repeat(64)).unwrap(),
            ParserVersion("history/1".to_owned()),
        ),
        relation: Relation::Reversal {
            target: historical_purchase.id,
        },
        idempotency_key: Some("invented-reversal".to_owned()),
        ..historical_purchase.clone()
    };
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDSHARE");
    });
    append_checked(
        &services,
        vec![historical_purchase, reversal],
        IdentityScope::Source,
    )
    .await
    .expect("seed a holding and its later reversal");

    // The sync's purchase supplies five units. The older purchase supplies the
    // unit left for the first redemption, because its reversal is dated later.
    let mut purchase = trade_without_custody(account, instrument);
    purchase.kind = OperationKind::Buy {
        instrument,
        custody: None,
        quantity: Dec::new(5.into()),
        gross_minor: 50_000,
        fee_minor: None,
        basis_fee: None,
        accrued_interest_minor: None,
        currency: CurrencyCode::Rub,
    };
    purchase.dates = dated(date!(2026 - 03 - 02));
    purchase.source_operation_id = Some("INVENTED-NEW-BUY".to_owned());
    let mut channel = api_with_claims(SourceId::new_random(), purchase, Vec::new());
    let operations = channel.operations.as_mut().unwrap();
    for day in [
        date!(2026 - 03 - 10),
        date!(2026 - 03 - 11),
        date!(2026 - 03 - 12),
        date!(2026 - 03 - 13),
        date!(2026 - 03 - 14),
    ] {
        let mut transfer = trade_without_custody(account, instrument);
        transfer.kind = OperationKind::SecuritiesTransferOut {
            instrument,
            quantity: Dec::one(),
        };
        transfer.dates = dated(day);
        transfer.source_operation_id = Some(format!("INVENTED-OUT-{}", day.day()));
        operations.accepted.push(transfer);
    }
    for name in ["first", "second"] {
        operations
            .pending_redemptions
            .push(iaam_app::ports::PendingFullRedemption {
                blocked_tca_flag: false,
                withdrawn_quantity: None,
                withdrawal_operation_id: None,
                withdrawal_date: None,
                account,
                instrument,
                compensation: Money::new(PostedMinor::new(1_000), CurrencyCode::Rub),
                effective_date: date!(2026 - 03 - 20),
                cash_posted: None,
                idempotency_key: format!("invented-redemption-{name}"),
                source_operation_id: format!("INVENTED-REDEMPTION-{name}"),
                raw: format!(r#"{{"id":"{name}"}}"#),
            });
    }

    let _log = iaam_app::test_log::Log::capture(tracing::Level::DEBUG);
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("sync with transfers and redemptions");
    let logs = _log.text();
    assert_eq!(
        logs.matches("the owner's journal read inside the transaction")
            .count(),
        1,
        "{logs}"
    );
    assert_eq!(outcome.set_aside, 1, "{:?}", outcome.recorded);
    let events = load(&services, owner).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::SecuritiesTransferOut { .. }))
            .count(),
        5
    );
    let redeemed: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::CorporateAction {
                action: CorporateAction::Redemption { quantity, .. },
            } => Some((event.provenance.source_operation_id(), *quantity)),
            _ => None,
        })
        .collect();
    assert_eq!(
        redeemed,
        vec![(Some("INVENTED-REDEMPTION-first"), Quantity(Dec::one()))]
    );
}

#[tokio::test]
async fn repeated_sync_warns_about_existing_invalid_outbound_transfer_without_deleting_it() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDSHARE");
    });
    let source = SourceId::new_random();
    let mut operation = trade_without_custody(account, instrument);
    operation.kind = OperationKind::SecuritiesTransferOut {
        instrument,
        quantity: Dec::one(),
    };
    operation.source_operation_id = Some("OLD-INVALID-OUT".to_owned());
    let mut event = report_trade_event(owner, &operation, source);
    event.provenance = event.provenance.with_source_operation_id("OLD-INVALID-OUT");
    let event_id = event.id;
    append_checked(&services, vec![event], IdentityScope::Source)
        .await
        .expect("seed old-build fact");
    let broker = api_with_claims(source, operation, vec![]);
    let _log = iaam_app::test_log::Log::capture(tracing::Level::DEBUG);
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("repeat old-build sync");
    assert_eq!(outcome.duplicates, 1);
    let logs = _log.text();
    let warning = logs
        .lines()
        .find(|line| line.contains("retract this event explicitly"))
        .expect("historical warning");
    for expected in [
        "WARN",
        "OLD-INVALID-OUT",
        &event_id.inner().to_string(),
        &instrument.inner().to_string(),
    ] {
        assert!(warning.contains(expected), "{expected}: {warning}");
    }
    assert!(
        load(&services, owner)
            .await
            .iter()
            .any(|event| event.id == event_id)
    );
}

#[tokio::test]
async fn missing_fund_units_diagnostics_only_cover_missing_paired_redemptions() {
    struct DiagnosticBroker {
        inner: FakeBroker,
        calls: Mutex<Vec<Vec<InstrumentId>>>,
    }

    #[async_trait]
    impl BrokerChannel for DiagnosticBroker {
        async fn fetch_accounts(
            &self,
            context: BrokerRequestContext<'_>,
        ) -> Result<Vec<iaam_app::ports::BrokerAccountDescription>, BrokerError> {
            self.inner.fetch_accounts(context).await
        }

        async fn fetch_operations(
            &self,
            account: AccountId,
            broker_account: &str,
            from: Date,
            to: Date,
            context: BrokerRequestContext<'_>,
        ) -> Result<ParsedOperations, BrokerError> {
            self.inner
                .fetch_operations(account, broker_account, from, to, context)
                .await
        }

        async fn fetch_portfolio(
            &self,
            account: AccountId,
            broker_account: &str,
            at: Date,
            context: BrokerRequestContext<'_>,
        ) -> Result<PortfolioSnapshot, BrokerError> {
            self.inner
                .fetch_portfolio(account, broker_account, at, context)
                .await
        }

        async fn diagnose_missing_fund_units(
            &self,
            instruments: &[InstrumentId],
            broker_account: &str,
            period: (Date, Date),
            _context: BrokerRequestContext<'_>,
        ) {
            assert!(
                self.inner
                    .requested_numbers
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|number| number == broker_account)
            );
            assert_eq!(period, (date!(2026 - 03 - 01), date!(2026 - 03 - 31)));
            self.calls.lock().unwrap().push(instruments.to_vec());
        }

        fn channel(&self) -> SourceChannel {
            self.inner.channel()
        }

        fn identity_scope(&self) -> IdentityScope {
            self.inner.identity_scope()
        }
    }

    // No units, too few units, excess units, and an unpaired bond refusal.
    for (held, paired, expected_calls) in [(0, true, 1), (1, true, 0), (3, true, 0), (0, false, 0)]
    {
        let owner = OwnerId::new_random();
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let services = services_with(date!(2026 - 03 - 31), |store| {
            seed_account(store, owner, account, "Main");
            seed_instrument(store, instrument, "INVENTEDDIAGNOSTIC");
        });
        if held > 0 {
            seed_redemption_history(
                &services,
                owner,
                account,
                instrument,
                &[(date!(2026 - 03 - 01), held)],
            )
            .await;
        }
        let mut inner = api_with_claims(
            SourceId::new_random(),
            trade_without_custody(account, instrument),
            vec![],
        );
        let operations = inner.operations.as_mut().unwrap();
        operations.accepted.clear();
        for id in ["invented-first-redemption", "invented-second-redemption"] {
            operations
                .pending_redemptions
                .push(iaam_app::ports::PendingFullRedemption {
                    blocked_tca_flag: false,
                    withdrawn_quantity: paired.then_some(iaam_core::money::Quantity(Dec::new(
                        rust_decimal::Decimal::from(2),
                    ))),
                    withdrawal_operation_id: paired.then(|| format!("withdrawal-{id}")),
                    withdrawal_date: paired.then_some(date!(2026 - 03 - 10)),
                    account,
                    instrument,
                    compensation: iaam_core::money::Money::new(
                        PostedMinor::new(20_000),
                        CurrencyCode::Rub,
                    ),
                    effective_date: date!(2026 - 03 - 15),
                    cash_posted: None,
                    idempotency_key: id.to_owned(),
                    source_operation_id: id.to_owned(),
                    raw: "{}".to_owned(),
                });
        }
        let broker = DiagnosticBroker {
            inner,
            calls: Mutex::new(Vec::new()),
        };
        let outcome = sync_broker(
            &services,
            &principal(owner),
            &broker,
            account,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .expect("invented diagnostic sync");
        assert_eq!(outcome.set_aside, if held == 3 && paired { 1 } else { 2 });
        let calls = broker.calls.lock().unwrap();
        assert_eq!(calls.len(), expected_calls, "held={held}, paired={paired}");
        if expected_calls > 0 {
            assert_eq!(*calls, vec![vec![instrument]]);
        }
    }
}

#[tokio::test]
async fn blocked_fund_redemption_derives_unknown_cost_arrival_once_at_withdrawal_bound() {
    use iaam_app::ports::{BlockedArrivalOutcome, PendingFullRedemption};
    use iaam_app::scenarios::broker_snapshot::{blocked_instrument, broker_portfolio_snapshot};
    use iaam_core::event::corporate_action::CorporateAction;
    use iaam_core::projection::lots::{BasisGap, LotBook, LotKey};
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDBLOCKED");
        store
            .update_blocked_tca_flag(instrument, "tinkoff:invented-blocked-handle", true)
            .unwrap();
    });
    let quantity = iaam_core::money::Quantity(Dec::new("1.2345".parse().unwrap()));
    let mut broker = api_with_claims(
        SourceId::new_random(),
        trade_without_custody(account, instrument),
        vec![],
    );
    let observed_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_787_000_000);
    let mut snapshot = observed_portfolio(instrument, observed_at);
    snapshot.claims.clear();
    broker.portfolio = Ok(snapshot);
    let broker_name = broker_code();
    let principal = principal(owner);
    let operations = broker.operations.as_mut().unwrap();
    operations.accepted.clear();
    operations.pending_redemptions.push(PendingFullRedemption {
        // For an unpaired operation the adapter has no withdrawal handle.
        blocked_tca_flag: false,
        withdrawn_quantity: None,
        withdrawal_operation_id: None,
        withdrawal_date: None,
        account,
        instrument,
        compensation: iaam_core::money::Money::new(PostedMinor::new(20_000), CurrencyCode::Rub),
        effective_date: date!(2026 - 03 - 15),
        cash_posted: None,
        idempotency_key: "invented-blocked-redemption".to_owned(),
        source_operation_id: "invented-blocked-redemption".to_owned(),
        raw: "{}".to_owned(),
    });
    let diagnostic = || {
        blocked_instrument(
            &services,
            &principal,
            account,
            broker_name.as_str(),
            instrument,
        )
    };
    let unpaired = sync_broker(
        &services,
        &principal,
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap();
    assert_eq!(unpaired.set_aside, 1);
    let unpaired = diagnostic().await.unwrap();
    assert_eq!(unpaired.arrivals.len(), 1);
    assert_eq!(unpaired.arrivals[0].withdrawal_operation_id, None);
    assert_eq!(
        unpaired.arrivals[0].outcome,
        BlockedArrivalOutcome::SetAside
    );
    assert_eq!(
        unpaired.arrivals[0].code.as_deref(),
        Some("no_paired_withdrawal")
    );
    assert_eq!(
        unpaired.arrivals[0].redemption_operation_id.as_deref(),
        Some("invented-blocked-redemption")
    );

    let pending = &mut broker.operations.as_mut().unwrap().pending_redemptions[0];
    pending.blocked_tca_flag = true;
    pending.withdrawn_quantity = Some(quantity);
    pending.withdrawal_operation_id = Some("invented-blocked-withdrawal".to_owned());
    pending.withdrawal_date = Some(date!(2026 - 03 - 10));
    let first = sync_broker(
        &services,
        &principal,
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap();
    assert_eq!(first.set_aside, 0, "{:?}", first.recorded);
    let paired = diagnostic().await.unwrap();
    assert_eq!(paired.arrivals.len(), 1);
    assert_eq!(paired.arrivals[0].outcome, BlockedArrivalOutcome::Recorded);
    assert_eq!(
        paired.arrivals[0].withdrawal_operation_id.as_deref(),
        Some("invented-blocked-withdrawal")
    );
    assert_eq!(paired.arrivals[0].code, None);
    let events = load_all(&services, owner).await;
    let arrivals: Vec<_> = events.iter().filter(|event| matches!(event.kind, EventKind::OpeningPosition { instrument: id, .. } if id == instrument)).collect();
    assert_eq!(arrivals.len(), 1);
    assert!(
        matches!(arrivals[0].kind, EventKind::OpeningPosition { quantity: q, cost_basis: None, .. } if q == quantity)
    );
    assert_eq!(
        arrivals[0].dates.effective_date(),
        Some(date!(2026 - 03 - 10))
    );
    assert!(events.iter().any(|event| matches!(event.kind, EventKind::CorporateAction { action: CorporateAction::Redemption { instrument: id, quantity: q, .. } } if id == instrument && q == quantity)));
    let mut lots = LotBook::new(iaam_core::rules::LotRuleVersion(1));
    let rules = iaam_core::rules::RuleRegistry::with_defaults();
    let mut ordered: Vec<_> = events.iter().collect();
    ordered.sort_by_key(|event| event.dates.effective_date());
    for event in ordered {
        lots.apply(event, &rules).unwrap();
    }
    let entry = lots
        .entry(&LotKey {
            account,
            instrument,
        })
        .unwrap();
    assert_eq!(entry.gap(), Some(BasisGap::RestoredWithoutBasis));
    assert_eq!(entry.realized(), None);
    let count = events.len();
    let again = sync_broker(
        &services,
        &principal,
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap();
    assert_eq!(again.set_aside, 0);
    assert_eq!(diagnostic().await.unwrap().arrivals, paired.arrivals);
    let after = load_all(&services, owner).await;
    assert_eq!(after.len(), count);
    assert_eq!(after.iter().filter(|event| matches!(event.kind, EventKind::OpeningPosition { instrument: id, .. } if id == instrument)).count(), 1);

    broker
        .operations
        .as_mut()
        .unwrap()
        .pending_redemptions
        .clear();
    let portfolio = broker.portfolio.as_mut().unwrap();
    portfolio.observed_at = Some(observed_at + Duration::from_secs(1));
    portfolio.positions[0].blocked = Some(false);
    sync_broker(
        &services,
        &principal,
        &broker,
        account,
        date!(2026 - 03 - 20),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap();
    let latest = diagnostic().await.unwrap();
    assert_eq!(latest.blocked_stated, Some(false));
    assert_eq!(latest.arrivals, paired.arrivals);

    let snapshot = broker_portfolio_snapshot(&services, &principal, account, broker_name.as_str())
        .await
        .unwrap();
    let line = &snapshot.report.positions[0];
    // The ledger's zero is established above; the broker gave no comparable cut.
    assert_eq!(line.journal_quantity, None);
    assert_eq!(line.difference, None);
    assert_eq!(
        snapshot.comparisons[&instrument].status.code(),
        "incomparable"
    );
}

#[tokio::test]
async fn blocked_fund_zero_after_documented_arrival_and_disposal_does_not_derive_more_units() {
    use iaam_app::ports::PendingFullRedemption;
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDBLOCKED");
        store
            .update_blocked_tca_flag(instrument, "tinkoff:invented-blocked-handle", true)
            .unwrap();
    });
    let quantity = iaam_core::money::Quantity(Dec::new("1.2345".parse().unwrap()));
    let mut broker = api_with_claims(
        SourceId::new_random(),
        trade_without_custody(account, instrument),
        vec![],
    );
    broker.operations.as_mut().unwrap().accepted.clear();
    broker
        .operations
        .as_mut()
        .unwrap()
        .pending_redemptions
        .push(PendingFullRedemption {
            blocked_tca_flag: true,
            withdrawn_quantity: Some(quantity),
            withdrawal_operation_id: Some("invented-blocked-withdrawal".to_owned()),
            withdrawal_date: Some(date!(2026 - 03 - 10)),
            account,
            instrument,
            compensation: iaam_core::money::Money::new(PostedMinor::new(20_000), CurrencyCode::Rub),
            effective_date: date!(2026 - 03 - 15),
            cash_posted: None,
            idempotency_key: "invented-blocked-redemption".to_owned(),
            source_operation_id: "invented-blocked-redemption".to_owned(),
            raw: "{}".to_owned(),
        });
    let mut bought = trade_without_custody(account, instrument);
    bought.dates = OperationDates {
        trade: Some(date!(2026 - 03 - 05)),
        settled: Some(date!(2026 - 03 - 05)),
        cash_posted: Some(date!(2026 - 03 - 05)),
        paid: None,
    };
    if let OperationKind::Buy {
        quantity: bought_quantity,
        ..
    } = &mut bought.kind
    {
        *bought_quantity = quantity.0;
    }
    let mut sold = bought.clone();
    sold.source_operation_id = Some("invented-disposal-before-redemption".to_owned());
    sold.dates = OperationDates {
        trade: Some(date!(2026 - 03 - 12)),
        settled: Some(date!(2026 - 03 - 12)),
        cash_posted: Some(date!(2026 - 03 - 12)),
        paid: None,
    };
    sold.kind = OperationKind::Sell {
        instrument,
        custody: None,
        quantity: quantity.0,
        gross_minor: 15_000,
        fee_minor: None,
        basis_fee: None,
        accrued_interest_minor: None,
        currency: CurrencyCode::Rub,
    };
    broker.operations.as_mut().unwrap().accepted = vec![bought, sold];
    let result = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap();
    assert_eq!(result.set_aside, 1, "{:?}", result.recorded);
    let events = load_all(&services, owner).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
            .count(),
        2
    );
    assert!(!events.iter().any(|event| matches!(
        event.kind,
        EventKind::OpeningPosition { .. } | EventKind::CorporateAction { .. }
    )));
}

#[tokio::test]
async fn blocked_fund_two_pairs_restore_each_withdrawal_at_its_own_bound() {
    use iaam_app::ports::PendingFullRedemption;
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDBLOCKED");
        store
            .update_blocked_tca_flag(instrument, "tinkoff:invented-blocked-handle", true)
            .unwrap();
    });
    let quantity = iaam_core::money::Quantity(Dec::new("1.2345".parse().unwrap()));
    let mut broker = api_with_claims(
        SourceId::new_random(),
        trade_without_custody(account, instrument),
        vec![],
    );
    broker.operations.as_mut().unwrap().accepted.clear();
    broker
        .operations
        .as_mut()
        .unwrap()
        .pending_redemptions
        .push(PendingFullRedemption {
            blocked_tca_flag: true,
            withdrawn_quantity: Some(quantity),
            withdrawal_operation_id: Some("invented-blocked-withdrawal".to_owned()),
            withdrawal_date: Some(date!(2026 - 03 - 10)),
            account,
            instrument,
            compensation: iaam_core::money::Money::new(PostedMinor::new(20_000), CurrencyCode::Rub),
            effective_date: date!(2026 - 03 - 15),
            cash_posted: None,
            idempotency_key: "invented-blocked-redemption".to_owned(),
            source_operation_id: "invented-blocked-redemption".to_owned(),
            raw: "{}".to_owned(),
        });
    let mut second = broker.operations.as_ref().unwrap().pending_redemptions[0].clone();
    second.withdrawal_operation_id = Some("invented-second-withdrawal".to_owned());
    second.withdrawal_date = Some(date!(2026 - 03 - 20));
    second.effective_date = date!(2026 - 03 - 25);
    second.idempotency_key = "invented-second-redemption".to_owned();
    second.source_operation_id = "invented-second-redemption".to_owned();
    broker
        .operations
        .as_mut()
        .unwrap()
        .pending_redemptions
        .push(second);
    let result = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap();
    assert_eq!(result.set_aside, 0, "{:?}", result.recorded);
    let events = load_all(&services, owner).await;
    let arrivals: Vec<_> = events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::OpeningPosition { .. }))
        .collect();
    assert_eq!(arrivals.len(), 2);
    for (event, bound) in arrivals
        .iter()
        .zip([date!(2026 - 03 - 10), date!(2026 - 03 - 20)])
    {
        assert_eq!(event.dates.effective_date(), Some(bound));
        assert!(
            matches!(event.kind, EventKind::OpeningPosition { quantity: q, cost_basis: None, .. } if q == quantity)
        );
        assert!(
            event
                .provenance
                .description()
                .unwrap()
                .contains("not the true arrival date")
        );
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::CorporateAction { .. }))
            .count(),
        2
    );
    let mut lots = iaam_core::projection::lots::LotBook::new(iaam_core::rules::LotRuleVersion(1));
    let rules = iaam_core::rules::RuleRegistry::with_defaults();
    let mut ordered: Vec<_> = events.iter().collect();
    ordered.sort_by_key(|event| event.dates.effective_date());
    for event in ordered {
        lots.apply(event, &rules).unwrap();
    }
    let entry = lots
        .entry(&iaam_core::projection::lots::LotKey {
            account,
            instrument,
        })
        .unwrap();
    assert_eq!(
        entry.quantity().unwrap(),
        iaam_core::money::Quantity::zero()
    );
    assert_eq!(entry.realized(), None);
    assert_eq!(
        entry.gap(),
        Some(iaam_core::projection::lots::BasisGap::RestoredWithoutBasis)
    );
    let again = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap();
    assert_eq!(again.set_aside, 0);
    assert_eq!(load_all(&services, owner).await.len(), events.len());
}

#[tokio::test]
async fn both_paired_withdrawals_derive_when_one_handle_makes_the_catalogue_instrument_blocked() {
    use iaam_app::ports::PendingFullRedemption;
    for reverse in [false, true] {
        let owner = OwnerId::new_random();
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let services = services_with(date!(2026 - 03 - 31), |store| {
            seed_account(store, owner, account, "Main");
            seed_instrument(store, instrument, "INVENTEDBLOCKED");
            let handles = if reverse {
                [
                    ("tinkoff:invented-open-handle", false),
                    ("tinkoff:invented-blocked-handle", true),
                ]
            } else {
                [
                    ("tinkoff:invented-blocked-handle", true),
                    ("tinkoff:invented-open-handle", false),
                ]
            };
            for (handle, blocked) in handles {
                store
                    .update_blocked_tca_flag(instrument, handle, blocked)
                    .unwrap();
            }
        });
        let quantity = iaam_core::money::Quantity(Dec::new("1.2345".parse().unwrap()));
        let mut broker = api_with_claims(
            SourceId::new_random(),
            trade_without_custody(account, instrument),
            vec![],
        );
        broker.operations.as_mut().unwrap().accepted.clear();
        broker
            .operations
            .as_mut()
            .unwrap()
            .pending_redemptions
            .push(PendingFullRedemption {
                blocked_tca_flag: true,
                withdrawn_quantity: Some(quantity),
                withdrawal_operation_id: Some("invented-blocked-withdrawal".to_owned()),
                withdrawal_date: Some(date!(2026 - 03 - 10)),
                account,
                instrument,
                compensation: iaam_core::money::Money::new(
                    PostedMinor::new(20_000),
                    CurrencyCode::Rub,
                ),
                effective_date: date!(2026 - 03 - 15),
                cash_posted: None,
                idempotency_key: "invented-blocked-redemption".to_owned(),
                source_operation_id: "invented-blocked-redemption".to_owned(),
                raw: "{}".to_owned(),
            });
        let mut second = broker.operations.as_ref().unwrap().pending_redemptions[0].clone();
        second.blocked_tca_flag = false;
        second.withdrawal_operation_id = Some("invented-second-withdrawal".to_owned());
        second.withdrawal_date = Some(date!(2026 - 03 - 20));
        second.effective_date = date!(2026 - 03 - 25);
        second.idempotency_key = "invented-second-redemption".to_owned();
        second.source_operation_id = "invented-second-redemption".to_owned();
        broker
            .operations
            .as_mut()
            .unwrap()
            .pending_redemptions
            .push(second);
        if reverse {
            broker
                .operations
                .as_mut()
                .unwrap()
                .pending_redemptions
                .reverse();
        }
        let _log = iaam_app::test_log::Log::capture(tracing::Level::DEBUG);
        let result = sync_broker(
            &services,
            &principal(owner),
            &broker,
            account,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert_eq!(result.set_aside, 0, "{:?}", result.recorded);
        let events = load_all(&services, owner).await;
        let arrivals: Vec<_> = events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::OpeningPosition { .. }))
            .collect();
        assert_eq!(arrivals.len(), 2);
        assert_eq!(
            arrivals[0].dates.effective_date(),
            Some(date!(2026 - 03 - 10))
        );
        let redeemed: Vec<_> = events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::CorporateAction { .. }))
            .collect();
        assert_eq!(redeemed.len(), 2);
        assert_eq!(
            arrivals[1].dates.effective_date(),
            Some(date!(2026 - 03 - 20))
        );
        let log = _log.text();
        assert!(
            log.contains("catalogue instrument blocked by another broker handle"),
            "{log}"
        );
        assert!(log.contains("tinkoff:invented-blocked-handle"), "{log}");
        let again = sync_broker(
            &services,
            &principal(owner),
            &broker,
            account,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert_eq!(again.set_aside, 0);
        assert_eq!(load_all(&services, owner).await.len(), events.len());
    }
}

#[tokio::test]
async fn paired_fund_redemption_retires_exact_units_and_never_invents_a_twin_arrival() {
    use iaam_app::ports::PendingFullRedemption;
    use iaam_core::event::corporate_action::CorporateAction;
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let twin = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDFUND");
        seed_instrument(store, twin, "INVENTEDTWIN");
    });
    let quantity = iaam_core::money::Quantity(Dec::new(
        "1.2345"
            .parse::<rust_decimal::Decimal>()
            .expect("invented fractional units"),
    ));
    let mut purchase = trade_without_custody(account, instrument);
    if let OperationKind::Buy {
        quantity: bought, ..
    } = &mut purchase.kind
    {
        *bought = quantity.0;
    }
    purchase.dates = OperationDates {
        trade: Some(date!(2026 - 03 - 01)),
        settled: None,
        cash_posted: None,
        paid: None,
    };
    let mut broker = api_with_claims(SourceId::new_random(), purchase, vec![]);
    let pending = |instrument, id: &str| PendingFullRedemption {
        blocked_tca_flag: false,
        withdrawn_quantity: Some(quantity),
        withdrawal_operation_id: Some(format!("withdrawal-{id}")),
        withdrawal_date: Some(date!(2026 - 03 - 10)),
        account,
        instrument,
        compensation: iaam_core::money::Money::new(
            iaam_core::money::PostedMinor::new(20_000),
            CurrencyCode::Rub,
        ),
        effective_date: date!(2026 - 03 - 15),
        cash_posted: None,
        idempotency_key: id.to_owned(),
        source_operation_id: id.to_owned(),
        raw: "{}".to_owned(),
    };
    broker.operations.as_mut().unwrap().pending_redemptions = vec![
        pending(instrument, "invented-fund-redemption"),
        pending(twin, "invented-twin-redemption"),
    ];
    let first = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("paired redemption sync");
    assert_eq!(first.set_aside, 1, "{:?}", first.recorded);
    assert!(first.recorded.iter().any(|verdict| matches!(verdict,
        Verdict::Quarantined { reason } if reason.contains("units never arrived in the operations stream")
            && reason.contains(&twin.inner().to_string()) && reason.contains("1.2345")
    )));
    let events = load_all(&services, owner).await;
    let redeemed: Vec<_> = events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::CorporateAction {
                action:
                    CorporateAction::Redemption {
                        instrument,
                        quantity,
                        ..
                    },
            } => Some((instrument, quantity)),
            _ => None,
        })
        .collect();
    assert_eq!(redeemed, vec![(instrument, quantity)]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::SecuritiesTransferOut { .. }))
    );
    // Two and a half units were bought and one and a quarter retired: the
    // position keeps the rest, and the money arrives once.
    let after = load_all(&services, owner).await;
    let position = after
        .iter()
        .fold(rust_decimal::Decimal::ZERO, |sum, event| {
            let delta = match &event.kind {
                EventKind::Trade {
                    side: iaam_core::event::kind::TradeSide::Buy,
                    quantity,
                    ..
                } => quantity.0.inner(),
                EventKind::CorporateAction {
                    action: CorporateAction::UnitRedemption { quantity, .. },
                } => -quantity.0.inner(),
                _ => rust_decimal::Decimal::ZERO,
            };
            sum + delta
        });
    assert_eq!(
        position,
        rust_decimal::Decimal::new(12_345, 4),
        "one and a quarter units retired out of two and a half"
    );
    let principal_legs = after
        .iter()
        .flat_map(|event| event.legs.iter())
        .filter(|leg| leg.kind == iaam_core::event::leg::LegKind::Principal)
        .count();
    assert_eq!(principal_legs, 1, "the compensation lands exactly once");

    let again = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("repeat paired redemption sync");
    assert_eq!(again.set_aside, 1);
    assert!(again.duplicates >= 2);
    assert_eq!(
        load_all(&services, owner).await.len(),
        after.len(),
        "a replay writes no second event"
    );
}

#[tokio::test]
async fn paired_partial_fund_redemption_disposes_only_withdrawn_units_and_replays() {
    use iaam_app::ports::PendingFullRedemption;
    use iaam_core::event::corporate_action::CorporateAction;
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let twin = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDFUND");
        seed_instrument(store, twin, "INVENTEDTWIN");
    });
    let quantity = iaam_core::money::Quantity(Dec::new(
        "1.2345"
            .parse::<rust_decimal::Decimal>()
            .expect("invented fractional units"),
    ));
    let mut purchase = trade_without_custody(account, instrument);
    if let OperationKind::Buy {
        quantity: bought, ..
    } = &mut purchase.kind
    {
        *bought = Dec::new("2.4690".parse().unwrap());
    }
    purchase.dates = OperationDates {
        trade: Some(date!(2026 - 03 - 01)),
        settled: None,
        cash_posted: None,
        paid: None,
    };
    let mut broker = api_with_claims(SourceId::new_random(), purchase, vec![]);
    let pending = |instrument, id: &str| PendingFullRedemption {
        blocked_tca_flag: false,
        withdrawn_quantity: Some(quantity),
        withdrawal_operation_id: Some(format!("withdrawal-{id}")),
        withdrawal_date: Some(date!(2026 - 03 - 10)),
        account,
        instrument,
        compensation: iaam_core::money::Money::new(
            iaam_core::money::PostedMinor::new(20_000),
            CurrencyCode::Rub,
        ),
        effective_date: date!(2026 - 03 - 15),
        cash_posted: None,
        idempotency_key: id.to_owned(),
        source_operation_id: id.to_owned(),
        raw: "{}".to_owned(),
    };
    broker.operations.as_mut().unwrap().pending_redemptions = vec![
        pending(instrument, "invented-fund-redemption"),
        pending(twin, "invented-twin-redemption"),
    ];
    let first = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("paired redemption sync");
    assert_eq!(first.set_aside, 1, "{:?}", first.recorded);
    assert!(first.recorded.iter().any(|verdict| matches!(verdict,
        Verdict::Quarantined { reason } if reason.contains("units never arrived in the operations stream")
            && reason.contains(&twin.inner().to_string()) && reason.contains("1.2345")
    )));
    let events = load_all(&services, owner).await;
    let redeemed: Vec<_> = events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::CorporateAction {
                action:
                    CorporateAction::UnitRedemption {
                        instrument,
                        quantity,
                        ..
                    },
            } => Some((instrument, quantity)),
            _ => None,
        })
        .collect();
    assert_eq!(redeemed, vec![(instrument, quantity)]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.kind, EventKind::SecuritiesTransferOut { .. }))
    );
    let again = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("repeat paired redemption sync");
    assert_eq!(again.set_aside, 1);
    assert!(again.duplicates >= 2);
}

#[tokio::test]
async fn a_fund_bought_in_dollars_and_redeemed_in_roubles_does_not_break_the_instance() {
    // The live acceptance case: the journal holds the purchase at a dollar
    // cost, the broker pays the partial redemption in roubles. Projecting the
    // pair used to fail with "currencies cannot be mixed", which the read path
    // turns into a 500 for every report, so a second sync is the regression the
    // owner saw.
    use iaam_app::ports::PendingFullRedemption;
    use iaam_core::event::corporate_action::CorporateAction;
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "INVENTEDFUND");
    });
    let withdrawn = iaam_core::money::Quantity(Dec::new(
        "1.2345"
            .parse::<rust_decimal::Decimal>()
            .expect("invented fractional units"),
    ));
    let mut purchase = trade_without_custody(account, instrument);
    if let OperationKind::Buy {
        quantity: bought,
        currency,
        ..
    } = &mut purchase.kind
    {
        *bought = Dec::new("2.4690".parse().unwrap());
        *currency = CurrencyCode::Usd;
    }
    purchase.dates = OperationDates {
        trade: Some(date!(2026 - 03 - 01)),
        settled: None,
        cash_posted: None,
        paid: None,
    };
    let mut broker = api_with_claims(SourceId::new_random(), purchase, vec![]);
    // The T-Invest channel processes exchange-day quantities; the repeat sync
    // then projects through the lot book, which is the path that failed.
    broker.moex_splits = true;
    broker.operations.as_mut().unwrap().pending_redemptions = vec![PendingFullRedemption {
        blocked_tca_flag: false,
        withdrawn_quantity: Some(withdrawn),
        withdrawal_operation_id: Some("invented-cross-currency-withdrawal".to_owned()),
        withdrawal_date: Some(date!(2026 - 03 - 10)),
        account,
        instrument,
        compensation: iaam_core::money::Money::new(
            iaam_core::money::PostedMinor::new(20_000),
            CurrencyCode::Rub,
        ),
        effective_date: date!(2026 - 03 - 15),
        cash_posted: None,
        idempotency_key: "invented-cross-currency-redemption".to_owned(),
        source_operation_id: "invented-cross-currency-redemption".to_owned(),
        raw: "{}".to_owned(),
    }];

    let first = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("a cross-currency redemption is a fact, not a failure");
    assert_eq!(first.set_aside, 0, "{:?}", first.recorded);
    let events = load_all(&services, owner).await;
    assert!(events.iter().any(|event| matches!(
        event.kind,
        EventKind::CorporateAction {
            action: CorporateAction::UnitRedemption { .. },
        }
    )));

    // The second sync is what answered with `projection_failed` on the live
    // instance, so it is the assertion that matters.
    let again = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("projection still answers after the cross-currency redemption");
    assert!(again.duplicates >= 2);
    assert_eq!(load_all(&services, owner).await.len(), events.len());
}

#[derive(Clone, Copy, Debug, Default)]
enum FillReportReply {
    #[default]
    Original,
    GrossChanged,
    CommissionsChanged,
    Incomplete,
    MissingTrade,
    MissingCommissions,
    DuplicateRow,
    Unsettled,
    WrongCurrency,
    Unavailable,
}

#[derive(Clone)]
struct FreshFillReportTinvest {
    instrument: InstrumentId,
    day: Date,
    native_payment: bool,
    reply: Arc<Mutex<FillReportReply>>,
    report_generations: Arc<AtomicUsize>,
    report_reads: Arc<AtomicUsize>,
}

impl FreshFillReportTinvest {
    fn new(instrument: InstrumentId) -> Self {
        Self {
            instrument,
            day: date!(2026 - 03 - 15),
            native_payment: false,
            reply: Arc::default(),
            report_generations: Arc::default(),
            report_reads: Arc::default(),
        }
    }

    fn report_counts(&self) -> (usize, usize) {
        (
            self.report_generations.load(Ordering::SeqCst),
            self.report_reads.load(Ordering::SeqCst),
        )
    }
}

impl Transport for FreshFillReportTinvest {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let money = |units: &str| serde_json::json!({"units":units,"nano":0,"currency":"rub"});
        let body = if request.path().ends_with("/GetOperationsByCursor") {
            serde_json::json!({"hasNext":false,"items":[{
                "id":"report/order#1", "cursor":"report-cursor", "brokerAccountId":"invented-account",
                "date":format!("{}T10:00:00Z", self.day), "type":"OPERATION_TYPE_BUY",
                "state":"OPERATION_STATE_EXECUTED", "instrumentUid":self.instrument.inner().to_string(),
                "figi":"INVENTEDREPORTFIGI", "positionUid":"invented-report-position",
                "quantity":"2", "quantityDone":"2", "quantityRest":"0",
                "payment":{"units":"-30","nano":if self.native_payment { 0 } else { -1_000_000 },"currency":"rub"},
                "commission":money("6"),
                "tradesInfo":{"trades":[
                    {"num":"fill/one", "date":format!("{}T10:00:00Z", self.day), "quantity":"1", "price":money("10")},
                    {"num":"fill#two", "date":format!("{}T10:01:00Z", self.day), "quantity":"1", "price":money("20")}
                ]}
            }]}).to_string()
        } else if request.path().ends_with("/GetBrokerReport") {
            let payload: serde_json::Value =
                serde_json::from_str(request.body().expect("report request body").payload())
                    .expect("report request JSON");
            if payload.get("generateBrokerReportRequest").is_some() {
                self.report_generations.fetch_add(1, Ordering::SeqCst);
                serde_json::json!({"generateBrokerReportResponse":{"taskId":"invented-fresh-fill-task"}}).to_string()
            } else {
                assert!(
                    payload.get("getBrokerReportRequest").is_some(),
                    "unexpected report request: {payload}"
                );
                self.report_reads.fetch_add(1, Ordering::SeqCst);
                let mut rows: Vec<_> = [("fill/one", "10", "1"), ("fill#two", "20", "5")]
                    .into_iter()
                    .map(|(id, gross, commission)| {
                        serde_json::json!({
                            "tradeId":id, "figi":"INVENTEDREPORTFIGI", "quantity":"1",
                            "tradeDatetime":format!("{}T10:00:00Z", self.day),
                            "clearValueDate":"2026-03-16T10:00:00Z",
                            "totalOrderAmount":money(gross), "brokerCommission":money(commission)
                        })
                    })
                    .collect();
                let reply = *self.reply.lock().expect("report reply");
                match reply {
                    FillReportReply::Original => {}
                    FillReportReply::GrossChanged => {
                        rows[0]["totalOrderAmount"]["nano"] = 10_000_000.into();
                    }
                    FillReportReply::CommissionsChanged => {
                        rows[0]["brokerCommission"] = money("2");
                        rows[1]["brokerCommission"] = money("4");
                    }
                    FillReportReply::Incomplete => rows.clear(),
                    FillReportReply::MissingTrade => rows.truncate(1),
                    FillReportReply::Unavailable => {
                        return Ok(HttpResponse {
                            status: 400,
                            body: br#"{"code":30064}"#.to_vec(),
                            ..Default::default()
                        });
                    }
                    FillReportReply::MissingCommissions => {
                        for row in &mut rows {
                            row.as_object_mut().unwrap().remove("brokerCommission");
                        }
                    }
                    FillReportReply::DuplicateRow => rows[1] = rows[0].clone(),
                    FillReportReply::Unsettled => {
                        rows[0].as_object_mut().unwrap().remove("clearValueDate");
                    }
                    FillReportReply::WrongCurrency => {
                        rows[0]["totalOrderAmount"]["currency"] = "usd".into();
                    }
                }
                let count = if matches!(reply, FillReportReply::Incomplete) {
                    2
                } else {
                    rows.len()
                };
                serde_json::json!({"getBrokerReportResponse":{
                    "brokerReport":rows,"itemsCount":count,"pagesCount":1,"page":0
                }})
                .to_string()
            }
        } else if request.path().ends_with("/GetInstrumentBy") {
            invented_description(request)
        } else if request.path().ends_with("/GetPortfolio") {
            r#"{"positions":[]}"#.to_owned()
        } else {
            panic!("unexpected fresh-fill request: {}", request.path());
        };
        Ok(HttpResponse {
            status: 200,
            body: body.into_bytes(),
            ..Default::default()
        })
    }
}

async fn resync_reported_fills(to: Date, reply: FillReportReply, cache: bool) {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "FRESHREPORT");
    });
    services
        .store
        .record_broker_account_binding(
            owner,
            account,
            &broker_code(),
            "invented-account".to_owned(),
        )
        .await
        .unwrap();
    let fixture = FreshFillReportTinvest::new(instrument);
    let source = SourceId::new_random();
    let gateway = test_tinkoff_gateway(fixture.clone(), cache);
    let channel = channel_over_gateway(Arc::clone(&gateway), source, &services);
    if cache {
        assert_eq!(to, date!(2026 - 03 - 31));
        // The old report and its task ID are already in the real Gateway cache.
        // Keeping the task ID unchanged makes both cached responses observable.
        let client = test_tinkoff_client(gateway);
        let allowance = RequestAllowance::new(4);
        for _ in 0..2 {
            client
                .generate_broker_report(
                    "invented-account",
                    ("2026-03-01T00:00:00Z", "2026-03-30T23:59:59.999999999Z"),
                    None,
                    &allowance,
                    ReportRead::Cached,
                )
                .await
                .unwrap();
            client
                .get_broker_report(
                    "invented-fresh-fill-task",
                    0,
                    None,
                    &allowance,
                    ReportRead::Cached,
                )
                .await
                .unwrap();
        }
        assert_eq!(fixture.report_counts(), (1, 1));
        assert_eq!(allowance.remaining(), 2);
    }
    let before_first = fixture.report_counts().0;
    let first = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("first sync repairs subminor cash from report");
    assert_eq!(first.set_aside, 0, "{first:?}");
    assert_eq!(first.duplicates, 0);
    assert_eq!(
        fixture.report_counts(),
        (before_first + 1, before_first + 1)
    );
    let before = load_all(&services, owner).await;
    let fills: Vec<_> = before
        .iter()
        .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
        .collect();
    assert_eq!(fills.len(), 2, "{before:?}");
    for (key, expected_fee) in [
        ("report%2Forder%231#fill%2Fone", 100),
        ("report%2Forder%231#fill%23two", 500),
    ] {
        let fill = fills
            .iter()
            .find(|event| event.provenance.source_operation_id() == Some(key))
            .expect("escaped authoritative fill identity");
        let EventKind::Trade {
            basis_fee: Some(fee),
            ..
        } = &fill.kind
        else {
            panic!("reported fill commission was lost: {fill:?}");
        };
        assert_eq!(fee.amount().raw(), expected_fee);
    }
    *fixture.reply.lock().unwrap() = reply;
    let second = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        to,
    )
    .await
    .expect("resync obtains current report evidence");
    assert_eq!(
        fixture.report_counts(),
        (before_first + 2, before_first + 2)
    );
    match reply {
        FillReportReply::Original => {
            assert_eq!(second.duplicates, 2, "{second:?}");
            assert_eq!(second.set_aside, 0, "{second:?}");
            if to < fixture.day {
                assert_eq!(second.assertions, 0, "{second:?}");
            }
        }
        FillReportReply::GrossChanged | FillReportReply::CommissionsChanged => {
            assert!(second.set_aside >= 1, "{second:?}");
            assert!(
                second.recorded.iter().any(|verdict| matches!(
                    verdict, Verdict::Quarantined { reason } if reason.contains("different content")
                )),
                "{second:?}"
            );
        }
        rejected => {
            assert_eq!(second.duplicates, 0, "{second:?}");
            assert_eq!(second.set_aside, 1, "{second:?}");
            let source_text = source.inner().to_string();
            let open_refusals = || {
                services.store.list_open_sync_refusals(
                    owner,
                    account,
                    &source_text,
                    date!(2026 - 03 - 01),
                    to,
                )
            };
            let open = open_refusals().await.unwrap();
            assert_eq!(open.len(), 1, "{rejected:?}");
            assert!(
                open[0]
                    .reason
                    .contains("broker report trade could not be confirmed")
            );
            let gap_dimensions = dimensions(&[Dimension::Cash, Dimension::Positions]);
            assert!(
                load_all(&services, owner)
                    .await
                    .iter()
                    .any(|event| matches!(
                        &event.kind, EventKind::ImportCoverageGap { dimensions, .. }
                            if dimensions == &gap_dimensions
                    ))
            );
            let again = sync_broker(
                &services,
                &principal(owner),
                &channel,
                account,
                date!(2026 - 03 - 01),
                to,
            )
            .await
            .unwrap();
            assert_eq!(again.set_aside, 1);
            assert_eq!(
                fixture.report_counts(),
                (before_first + 3, before_first + 3)
            );
            let repeated = open_refusals().await.unwrap();
            assert_eq!(repeated.len(), 1);
            assert_eq!(repeated[0].row_key, open[0].row_key);
        }
    }
    let after = load_all(&services, owner).await;
    let after_trades: Vec<_> = after
        .iter()
        .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
        .collect();
    assert_eq!(
        after_trades, fills,
        "resync must not add or alter economic facts"
    );
}

#[tokio::test]
async fn recorded_subminor_fills_use_current_report_with_a_warm_gateway_cache() {
    resync_reported_fills(date!(2026 - 03 - 31), FillReportReply::Original, true).await;
}

#[tokio::test]
async fn recorded_fills_after_requested_interval_use_current_report_on_resync() {
    resync_reported_fills(date!(2026 - 03 - 14), FillReportReply::Original, false).await;
}

#[tokio::test]
async fn changes_only_in_the_report_are_refused_even_with_a_warm_cache() {
    for reply in [
        FillReportReply::GrossChanged,
        FillReportReply::CommissionsChanged,
    ] {
        resync_reported_fills(date!(2026 - 03 - 31), reply, true).await;
    }
}

#[tokio::test]
async fn unconfirmed_reported_fills_leave_a_stable_cash_and_positions_gap() {
    for reply in [
        FillReportReply::Incomplete,
        FillReportReply::MissingTrade,
        FillReportReply::MissingCommissions,
        FillReportReply::DuplicateRow,
        FillReportReply::Unsettled,
        FillReportReply::WrongCurrency,
        FillReportReply::Unavailable,
    ] {
        resync_reported_fills(date!(2026 - 03 - 31), reply, false).await;
    }
}

/// One T-Invest order whose fills are already in the journal, as the cursor, the
/// report and the instrument description answer a repeat of it.
///
/// The figures are invented for the shape PRA-001 found: the order's commission
/// splits into per-fill shares whose exact values carry a fraction, so one
/// writer rounds the remainder onto one fill and the broker's report states the
/// other fill a minor unit away — the same order total either way.
#[derive(Clone)]
struct RepeatedOrderTinvest {
    instrument: InstrumentId,
    broker_account: &'static str,
    order_state: &'static str,
    quantity_rest: i64,
    omit_report_fee_for: Option<&'static str>,
    include_fresh_order: bool,
    /// The fills the cursor returns: trade id, gross in minor units, quantity.
    fills: Vec<(&'static str, i64, i64)>,
    /// The order's own commission, in minor units.
    order_commission: i64,
    /// The per-fill commission the report states, in minor units, aligned with
    /// `fills`; `None` states none and leaves the split to the allocation.
    report_fees: Option<Vec<i64>>,
    day: Date,
    report_generations: Arc<AtomicUsize>,
    report_reads: Arc<AtomicUsize>,
}

impl RepeatedOrderTinvest {
    fn new(
        instrument: InstrumentId,
        fills: Vec<(&'static str, i64, i64)>,
        order_commission: i64,
        report_fees: Option<Vec<i64>>,
    ) -> Self {
        Self {
            instrument,
            broker_account: "invented-account",
            order_state: "OPERATION_STATE_EXECUTED",
            quantity_rest: 0,
            omit_report_fee_for: None,
            include_fresh_order: false,
            fills,
            order_commission,
            report_fees,
            day: date!(2026 - 03 - 15),
            report_generations: Arc::default(),
            report_reads: Arc::default(),
        }
    }

    fn report_counts(&self) -> (usize, usize) {
        (
            self.report_generations.load(Ordering::SeqCst),
            self.report_reads.load(Ordering::SeqCst),
        )
    }
}

/// A posted rouble figure in the broker's own `units`/`nano` shape.
fn invented_roubles(minor: i64) -> serde_json::Value {
    serde_json::json!({
        "units": (minor / 100).to_string(),
        "nano": (minor % 100) * 10_000_000,
        "currency": "rub",
    })
}

impl Transport for RepeatedOrderTinvest {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let body = if request.path().ends_with("/GetOperationsByCursor") {
            let quantity: i64 = self.fills.iter().map(|(_, _, quantity)| *quantity).sum();
            let payment: i64 = self.fills.iter().map(|(_, gross, _)| *gross).sum();
            let trades: Vec<_> = self
                .fills
                .iter()
                .map(|(id, gross, quantity)| {
                    serde_json::json!({
                        "num": id,
                        "date": format!("{}T10:00:00Z", self.day),
                        "quantity": quantity.to_string(),
                        "price": invented_roubles(gross / quantity),
                    })
                })
                .collect();
            let order = serde_json::json!({
                "id":"repeat/order#1", "cursor":"repeat-cursor",
                "brokerAccountId":self.broker_account,
                "date":format!("{}T10:00:00Z", self.day), "type":"OPERATION_TYPE_SELL",
                "state":self.order_state,
                "instrumentUid":self.instrument.inner().to_string(),
                "figi":"INVENTEDREPEATFIGI", "positionUid":"invented-repeat-position",
                "quantity":(quantity + self.quantity_rest).to_string(), "quantityDone":quantity.to_string(),
                "quantityRest":self.quantity_rest.to_string(),
                "payment":invented_roubles(payment),
                "commission":invented_roubles(self.order_commission),
                "tradesInfo":{"trades":trades}
            });
            let mut orders = vec![order.clone()];
            if self.include_fresh_order {
                let mut fresh = order;
                fresh["id"] = serde_json::json!("different-order");
                fresh["cursor"] = serde_json::json!("different-cursor");
                for trade in fresh["tradesInfo"]["trades"].as_array_mut().unwrap() {
                    trade["num"] =
                        serde_json::json!(format!("other:{}", trade["num"].as_str().unwrap()));
                }
                orders.push(fresh);
            }
            serde_json::json!({"hasNext": false, "items": orders}).to_string()
        } else if request.path().ends_with("/GetBrokerReport") {
            let payload: serde_json::Value =
                serde_json::from_str(request.body().expect("report request body").payload())
                    .expect("report request JSON");
            if payload.get("generateBrokerReportRequest").is_some() {
                self.report_generations.fetch_add(1, Ordering::SeqCst);
                serde_json::json!({
                    "generateBrokerReportResponse":{"taskId":"invented-repeat-task"}
                })
                .to_string()
            } else {
                self.report_reads.fetch_add(1, Ordering::SeqCst);
                let rows: Vec<_> = self
                    .fills
                    .iter()
                    .enumerate()
                    .map(|(index, (id, gross, quantity))| {
                        let mut row = serde_json::json!({
                            "tradeId": id, "figi": "INVENTEDREPEATFIGI",
                            "quantity": quantity.to_string(),
                            "tradeDatetime": format!("{}T10:00:00Z", self.day),
                            "clearValueDate": "2026-03-16T10:00:00Z",
                            "totalOrderAmount": invented_roubles(*gross),
                        });
                        if let Some(fees) = &self.report_fees
                            && self.omit_report_fee_for != Some(*id)
                        {
                            row["brokerCommission"] = invented_roubles(fees[index]);
                        }
                        row
                    })
                    .collect();
                serde_json::json!({"getBrokerReportResponse":{
                    "brokerReport": rows, "itemsCount": rows.len(), "pagesCount": 1, "page": 0
                }})
                .to_string()
            }
        } else if request.path().ends_with("/GetInstrumentBy") {
            invented_description(request)
        } else if request.path().ends_with("/GetPortfolio") {
            r#"{"positions":[]}"#.to_owned()
        } else {
            panic!("unexpected repeated-order request: {}", request.path());
        };
        Ok(HttpResponse {
            status: 200,
            body: body.into_bytes(),
            ..Default::default()
        })
    }
}

/// The recorded order of `repeated_order_tests`: two fills of one sale whose
/// commission, 6.00, splits into exact shares of 2.857… and 3.142… The value
/// allocation rounds those to 2.86 and 3.14; the report for the same order
/// states 2.85 and 3.15.
const REPEATED_ORDER_FILLS: [(&str, i64, i64); 2] =
    [("repeat/fill-one", 1_000, 1), ("repeat/fill#two", 1_100, 1)];

/// The book one invented recorded order is synced into.
fn repeated_order_book() -> (AppServices, OwnerId, AccountId, InstrumentId) {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "REPEATORDER");
    });
    (services, owner, account, instrument)
}

async fn bind_repeated_order_account(services: &AppServices, owner: OwnerId, account: AccountId) {
    bind_order_account(services, owner, account, "invented-account").await;
}

async fn bind_order_account(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
    broker_account: &str,
) {
    services
        .store
        .record_broker_account_binding(owner, account, &broker_code(), broker_account.to_owned())
        .await
        .unwrap();
}

/// The recorded fills' own commissions, smallest first.
///
/// The journal orders two fills of one second by the hash of their contents, and
/// the invented account and source are random in every run, so the fills arrive
/// in either order: a test that fixed the order would pass or fail by luck.
fn recorded_fees(events: &[Event]) -> Vec<i64> {
    let mut fees: Vec<i64> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Trade {
                basis_fee: Some(fee),
                ..
            } => Some(fee.amount().raw()),
            _ => None,
        })
        .collect();
    fees.sort_unstable();
    fees
}

fn coverage_gaps(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. }))
        .count()
}

async fn sync_repeated_fixture(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
    source: SourceId,
    fixture: RepeatedOrderTinvest,
) -> iaam_app::sync::SyncOutcome {
    let channel = channel_over_with(fixture, source, services);
    sync_broker(
        services,
        &principal(owner),
        &channel,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap()
}

fn assert_commission_conflicts(outcome: &iaam_app::sync::SyncOutcome, count: usize) {
    assert_eq!(outcome.set_aside, count, "{outcome:?}");
    assert_eq!(
        outcome
            .recorded
            .iter()
            .filter(|verdict| matches!(
                verdict,
                Verdict::Quarantined { reason } if reason.contains("different content")
            ))
            .count(),
        count,
        "{outcome:?}"
    );
}

fn assert_trade_coverage_gap(events: &[Event]) {
    assert!(events.iter().any(|event| match &event.kind {
        EventKind::ImportCoverageGap { rows, .. } => {
            rows.iter().any(|row| {
                row.dimensions.contains(&Dimension::Cash)
                    && row.dimensions.contains(&Dimension::Positions)
            })
        }
        _ => false,
    }));
}

/// Sync the invented order once with the report's own split, then again with the
/// second answer: both syncs run the ordinary broker-sync path over the same
/// channel identity.
async fn sync_invented_order_twice(
    first_report_fees: Option<Vec<i64>>,
    repeat_fills: Vec<(&'static str, i64, i64)>,
    repeat_commission: i64,
    repeat_report_fees: Option<Vec<i64>>,
) -> (
    AppServices,
    OwnerId,
    iaam_app::sync::SyncOutcome,
    iaam_app::sync::SyncOutcome,
    Vec<Event>,
    Vec<Event>,
    (usize, usize),
) {
    let (services, owner, account, instrument) = repeated_order_book();
    bind_repeated_order_account(&services, owner, account).await;
    let source = SourceId::new_random();
    let recorded = RepeatedOrderTinvest::new(
        instrument,
        REPEATED_ORDER_FILLS.to_vec(),
        600,
        first_report_fees,
    );
    let first = sync_repeated_fixture(&services, owner, account, source, recorded).await;
    let before = load_all(&services, owner).await;
    let repeat = RepeatedOrderTinvest::new(
        instrument,
        repeat_fills,
        repeat_commission,
        repeat_report_fees,
    );
    let second = sync_repeated_fixture(&services, owner, account, source, repeat.clone()).await;
    let after = load_all(&services, owner).await;
    (
        services,
        owner,
        first,
        second,
        before,
        after,
        repeat.report_counts(),
    )
}

#[tokio::test]
async fn a_recorded_order_repeated_with_the_other_rounding_stays_duplicates() {
    let (services, owner, first, second, before, after, report_counts) = sync_invented_order_twice(
        Some(vec![285, 315]),
        REPEATED_ORDER_FILLS.to_vec(),
        600,
        None,
    )
    .await;
    // The first answer records the report's own split.
    assert_eq!(first.set_aside, 0, "{first:?}");
    assert_eq!(first.duplicates, 0, "{first:?}");
    assert_eq!(recorded_fees(&before), vec![285, 315]);
    // The repeat rounds the same 6.00 to 2.86 and 3.14: the difference is the
    // split, not the order, so the recorded facts stand and nothing is refused.
    assert_eq!(report_counts, (1, 1));
    assert_eq!(second.duplicates, 2, "{second:?}");
    assert_eq!(second.set_aside, 0, "{second:?}");
    assert_eq!(second.assertions, 0, "{second:?}");
    assert!(
        !second
            .recorded
            .iter()
            .any(|verdict| matches!(verdict, Verdict::Quarantined { .. })),
        "{second:?}"
    );
    assert_eq!(
        recorded_fees(&after),
        vec![285, 315],
        "a repeat keeps the journal's own split"
    );
    // Event equality covers the source operation and idempotency keys as
    // well as the original journal facts and any coverage events.
    assert_eq!(after, before);
    assert_eq!(coverage_gaps(&after), coverage_gaps(&before));
    assert_eq!(coverage_gaps(&after), 0);
    let _ = (services, owner);
}

#[tokio::test]
async fn a_recorded_order_with_residual_on_the_largest_fill_stays_duplicates() {
    let mut saved_fees = vec![23; 26];
    saved_fees[8] = 90;
    let (second, before, after) =
        sync_order_with_saved_fees(residual_order_fills(), 665, saved_fees, |_| {}).await;
    assert_eq!(second.duplicates, 26, "{second:?}");
    assert_eq!(second.set_aside, 0, "{second:?}");
    // Equality includes the two original keys, the trade facts and coverage.
    assert_eq!(after, before);
    assert_eq!(coverage_gaps(&after), 0);
}

#[tokio::test]
async fn a_recorded_order_with_residual_on_the_last_fill_stays_duplicates() {
    let mut saved_fees = vec![23; 26];
    saved_fees[8] = 92;
    saved_fees[25] = 21;
    let (second, before, after) =
        sync_order_with_saved_fees(residual_order_fills(), 665, saved_fees, |repeat| {
            repeat.fills.reverse();
        })
        .await;
    assert_eq!(second.duplicates, 26, "{second:?}");
    assert_eq!(second.set_aside, 0, "{second:?}");
    assert_eq!(after, before);
    assert_eq!(coverage_gaps(&after), 0);
}

#[tokio::test]
async fn a_reported_correction_of_a_saved_residual_keeps_the_conflict() {
    let mut saved_fees = vec![23; 26];
    saved_fees[8] = 90;
    let (second, before, after) =
        sync_order_with_saved_fees(residual_order_fills(), 665, saved_fees, |repeat| {
            let mut reported = vec![23; 26];
            reported[8] = 91;
            reported[25] = 22;
            repeat.report_fees = Some(reported);
        })
        .await;
    assert_eq!(second.duplicates, 24, "{second:?}");
    assert_commission_conflicts(&second, 2);
    assert_eq!(recorded_fees(&after), recorded_fees(&before));
    assert_trade_coverage_gap(&after);
}

#[tokio::test]
async fn a_saved_residual_with_a_changed_order_total_keeps_the_conflict() {
    let mut saved_fees = vec![23; 26];
    saved_fees[8] = 90;
    let (second, before, after) =
        sync_order_with_saved_fees(residual_order_fills(), 665, saved_fees, |repeat| {
            repeat.order_commission = 666;
        })
        .await;
    assert_eq!(second.duplicates, 25, "{second:?}");
    assert_commission_conflicts(&second, 1);
    assert_eq!(recorded_fees(&after), recorded_fees(&before));
    assert_trade_coverage_gap(&after);
}

#[tokio::test]
async fn a_saved_residual_on_another_fill_keeps_the_conflict() {
    let mut saved_fees = vec![23; 26];
    saved_fees[8] = 92;
    saved_fees[12] = 21;
    let (second, before, after) =
        sync_order_with_saved_fees(residual_order_fills(), 665, saved_fees, |_| {}).await;
    assert_eq!(second.duplicates, 23, "{second:?}");
    assert_commission_conflicts(&second, 3);
    assert_eq!(recorded_fees(&after), recorded_fees(&before));
    assert_trade_coverage_gap(&after);
}

#[tokio::test]
async fn an_explicit_zero_in_a_mixed_report_keeps_saved_residual_conflicts() {
    let fills = vec![("a", 100, 1), ("b", 100, 1), ("c", 100, 1), ("d", 200, 2)];
    // Without report evidence, these same amounts would prove the repeat.
    let (second, before, after) =
        sync_order_with_saved_fees(fills, 3, vec![1, 1, 1, 0], |repeat| {
            repeat.report_fees = Some(vec![1, 1, 0, 1]);
            repeat.omit_report_fee_for = Some("a");
        })
        .await;
    assert_eq!(second.duplicates, 2, "{second:?}");
    assert_commission_conflicts(&second, 2);
    assert_eq!(recorded_fees(&after), recorded_fees(&before));
    assert_trade_coverage_gap(&after);
}

fn residual_order_fills() -> Vec<(&'static str, i64, i64)> {
    let ids = [
        "fill-01", "fill-02", "fill-03", "fill-04", "fill-05", "fill-06", "fill-07", "fill-08",
        "fill-09", "fill-10", "fill-11", "fill-12", "fill-13", "fill-14", "fill-15", "fill-16",
        "fill-17", "fill-18", "fill-19", "fill-20", "fill-21", "fill-22", "fill-23", "fill-24",
        "fill-25", "fill-26",
    ];
    ids.into_iter()
        .enumerate()
        .map(|(index, id)| {
            let quantity = if index == 8 { 4 } else { 1 };
            (id, 1_700 * quantity, quantity)
        })
        .collect()
}

async fn sync_order_with_saved_fees(
    fills: Vec<(&'static str, i64, i64)>,
    total: i64,
    mut saved_fees: Vec<i64>,
    configure_repeat: impl FnOnce(&mut RepeatedOrderTinvest),
) -> (iaam_app::sync::SyncOutcome, Vec<Event>, Vec<Event>) {
    let (services, owner, account, instrument) = repeated_order_book();
    bind_repeated_order_account(&services, owner, account).await;
    let source = SourceId::new_random();
    let recorded =
        RepeatedOrderTinvest::new(instrument, fills.clone(), total, Some(saved_fees.clone()));
    let first = sync_repeated_fixture(&services, owner, account, source, recorded).await;
    assert_eq!(first.set_aside, 0, "{first:?}");
    assert_eq!(first.duplicates, 0, "{first:?}");
    let before = load_all(&services, owner).await;
    saved_fees.retain(|fee| *fee != 0);
    saved_fees.sort_unstable();
    assert_eq!(recorded_fees(&before), saved_fees);
    assert_eq!(coverage_gaps(&before), 0);

    let mut repeat = RepeatedOrderTinvest::new(instrument, fills, total, None);
    configure_repeat(&mut repeat);
    let second = sync_repeated_fixture(&services, owner, account, source, repeat.clone()).await;
    assert_eq!(repeat.report_counts(), (1, 1));
    let after = load_all(&services, owner).await;
    (second, before, after)
}

#[tokio::test]
async fn a_repeat_that_changes_the_order_commission_keeps_the_conflict() {
    let (_services, _owner, first, second, before, after, _counts) = sync_invented_order_twice(
        Some(vec![285, 315]),
        REPEATED_ORDER_FILLS.to_vec(),
        601,
        None,
    )
    .await;
    assert_eq!(first.set_aside, 0, "{first:?}");
    // The order's total moved, so the fill whose share moved is set aside. The
    // other fill states exactly what the journal holds and stays a duplicate.
    assert_eq!(second.duplicates, 1, "{second:?}");
    assert_eq!(second.set_aside, 1, "{second:?}");
    assert!(
        second.recorded.iter().any(|verdict| matches!(
            verdict,
            Verdict::Quarantined { reason } if reason.contains("different content")
        )),
        "{second:?}"
    );
    assert_eq!(recorded_fees(&after), recorded_fees(&before));
    assert!(coverage_gaps(&after) > coverage_gaps(&before));
}

#[tokio::test]
async fn a_report_that_explicitly_changes_fees_within_rounding_keeps_the_conflict() {
    let (_services, _owner, first, second, before, after, _counts) = sync_invented_order_twice(
        Some(vec![285, 315]),
        REPEATED_ORDER_FILLS.to_vec(),
        600,
        Some(vec![286, 314]),
    )
    .await;
    assert_eq!(first.set_aside, 0, "{first:?}");
    assert_eq!(second.duplicates, 0, "{second:?}");
    assert_eq!(second.set_aside, 2, "{second:?}");
    assert_eq!(recorded_fees(&after), recorded_fees(&before));
}

#[tokio::test]
async fn a_report_that_restates_a_fill_beyond_rounding_keeps_the_conflict() {
    let (_services, _owner, first, second, before, after, _counts) = sync_invented_order_twice(
        Some(vec![285, 315]),
        REPEATED_ORDER_FILLS.to_vec(),
        600,
        Some(vec![299, 301]),
    )
    .await;
    assert_eq!(first.set_aside, 0, "{first:?}");
    // The same order total, but a fill's stated commission moved outside the
    // window rounding of the same shares can produce: the owner settles it.
    assert_eq!(second.duplicates, 0, "{second:?}");
    assert_eq!(second.set_aside, 2, "{second:?}");
    assert_eq!(recorded_fees(&after), recorded_fees(&before));
}

#[tokio::test]
async fn a_repeat_that_changes_a_fill_keeps_the_conflict() {
    let (_services, _owner, first, second, before, after, _counts) = sync_invented_order_twice(
        Some(vec![285, 315]),
        vec![("repeat/fill-one", 1_000, 1), ("repeat/fill#two", 1_200, 1)],
        600,
        None,
    )
    .await;
    assert_eq!(first.set_aside, 0, "{first:?}");
    assert_eq!(second.duplicates, 0, "{second:?}");
    assert_eq!(second.set_aside, 2, "{second:?}");
    assert_eq!(recorded_fees(&after), recorded_fees(&before));
}

#[tokio::test]
async fn a_repeat_missing_a_recorded_fill_keeps_the_conflict() {
    let (_services, _owner, first, second, before, after, _counts) = sync_invented_order_twice(
        Some(vec![285, 315]),
        vec![("repeat/fill-one", 1_000, 1)],
        600,
        None,
    )
    .await;
    assert_eq!(first.set_aside, 0, "{first:?}");
    // The order no longer states every fill the journal holds: its composition
    // is unproven, so the repeat is a conflict even though the total stands.
    assert_eq!(second.duplicates, 0, "{second:?}");
    assert_eq!(second.set_aside, 1, "{second:?}");
    assert_eq!(recorded_fees(&after), recorded_fees(&before));
}

struct ReportWithConcurrentFill {
    channel: TinkoffChannel,
    store: Arc<dyn Store>,
    fill: Option<Event>,
}

#[async_trait]
impl BrokerChannel for ReportWithConcurrentFill {
    async fn fetch_accounts(
        &self,
        context: BrokerRequestContext<'_>,
    ) -> Result<Vec<iaam_app::ports::BrokerAccountDescription>, BrokerError> {
        self.channel.fetch_accounts(context).await
    }

    async fn fetch_operations(
        &self,
        account: AccountId,
        broker_account: &str,
        from: Date,
        to: Date,
        context: BrokerRequestContext<'_>,
    ) -> Result<ParsedOperations, BrokerError> {
        let operations = self
            .channel
            .fetch_operations(account, broker_account, from, to, context)
            .await?;
        // The adapter has finished reading the report. Insert the competing
        // fact before the sync can start its write transaction.
        if let Some(event) = &self.fill {
            self.store
                .append_events(vec![event.clone()], IdentityScope::Account)
                .await
                .expect("concurrent fill recorded before the sync write");
        }
        Ok(operations)
    }

    async fn fetch_portfolio(
        &self,
        account: AccountId,
        broker_account: &str,
        at: Date,
        context: BrokerRequestContext<'_>,
    ) -> Result<PortfolioSnapshot, BrokerError> {
        self.channel
            .fetch_portfolio(account, broker_account, at, context)
            .await
    }

    fn identity_scope(&self) -> IdentityScope {
        self.channel.identity_scope()
    }

    fn channel(&self) -> SourceChannel {
        self.channel.channel()
    }
}

#[tokio::test]
async fn rounding_repeat_uses_canonical_keys_with_legacy_source_ids() {
    let (original, owner, account, instrument) = repeated_order_book();
    bind_repeated_order_account(&original, owner, account).await;
    let source = SourceId::new_random();
    let old = RepeatedOrderTinvest::new(
        instrument,
        REPEATED_ORDER_FILLS.to_vec(),
        600,
        Some(vec![285, 315]),
    );
    assert_eq!(
        sync_repeated_fixture(&original, owner, account, source, old)
            .await
            .set_aside,
        0
    );
    let legacy = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "REPEATORDER");
    });
    bind_repeated_order_account(&legacy, owner, account).await;
    let mut fills = load_all(&original, owner).await;
    for fill in &mut fills {
        let id = format!("legacy:{}", fill.provenance.source_operation_id().unwrap());
        fill.provenance = fill.provenance.clone().with_source_operation_id(id);
    }
    legacy
        .store
        .append_events(fills, IdentityScope::Account)
        .await
        .unwrap();
    let before = load_all(&legacy, owner).await;
    let repeat = RepeatedOrderTinvest::new(instrument, REPEATED_ORDER_FILLS.to_vec(), 600, None);
    let outcome = sync_repeated_fixture(&legacy, owner, account, source, repeat.clone()).await;
    assert_eq!(outcome.duplicates, 2, "{outcome:?}");
    assert_eq!(outcome.set_aside, 0, "{outcome:?}");
    assert_eq!(repeat.report_counts(), (1, 1));
    assert_eq!(load_all(&legacy, owner).await, before);
}

#[tokio::test]
async fn rounding_repeat_is_scoped_to_the_order_owner_source_and_account() {
    let owner = OwnerId::new_random();
    let other_owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let other_account = AccountId::new_random();
    let other_owners_account = AccountId::new_random();
    let source = SourceId::new_random();
    let other_source = SourceId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_account(store, owner, other_account, "Other account");
        seed_account(
            store,
            other_owner,
            other_owners_account,
            "Other owner's account",
        );
        seed_instrument(store, instrument, "REPEATORDER");
    });
    let old = RepeatedOrderTinvest::new(
        instrument,
        REPEATED_ORDER_FILLS.to_vec(),
        600,
        Some(vec![285, 315]),
    );
    bind_repeated_order_account(&services, owner, account).await;
    assert_eq!(
        sync_repeated_fixture(&services, owner, account, source, old)
            .await
            .set_aside,
        0
    );

    for (o, a, s, remote, fill) in [
        (
            owner,
            other_account,
            source,
            "different-account",
            REPEATED_ORDER_FILLS[0].0,
        ),
        (
            owner,
            account,
            other_source,
            "invented-account",
            "another-source-fill",
        ),
        (
            other_owner,
            other_owners_account,
            source,
            "invented-account",
            REPEATED_ORDER_FILLS[0].0,
        ),
    ] {
        if a != account {
            bind_order_account(&services, o, a, remote).await;
        }
        let unrelated = RepeatedOrderTinvest {
            broker_account: remote,
            ..RepeatedOrderTinvest::new(instrument, vec![(fill, 1_000, 1)], 300, None)
        };
        let outcome = sync_repeated_fixture(&services, o, a, s, unrelated).await;
        assert_eq!(outcome.duplicates, 0, "{outcome:?}");
        assert_eq!(outcome.set_aside, 0, "{outcome:?}");
    }

    let before = load_all(&services, owner).await;
    let other_before = load_all(&services, other_owner).await;
    let repeat = RepeatedOrderTinvest::new(instrument, REPEATED_ORDER_FILLS.to_vec(), 600, None);
    let outcome = sync_repeated_fixture(&services, owner, account, source, repeat).await;
    assert_eq!(outcome.duplicates, 2, "{outcome:?}");
    assert_eq!(outcome.set_aside, 0, "{outcome:?}");
    assert_eq!(load_all(&services, owner).await, before);
    assert_eq!(load_all(&services, other_owner).await, other_before);
}

#[tokio::test]
async fn a_canonical_key_reserved_by_another_source_keeps_the_rounding_conflict() {
    let (original, owner, account, instrument) = repeated_order_book();
    bind_repeated_order_account(&original, owner, account).await;
    let source = SourceId::new_random();
    let old = RepeatedOrderTinvest::new(
        instrument,
        REPEATED_ORDER_FILLS.to_vec(),
        600,
        Some(vec![285, 315]),
    );
    assert_eq!(
        sync_repeated_fixture(&original, owner, account, source, old)
            .await
            .set_aside,
        0
    );

    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "REPEATORDER");
    });
    bind_repeated_order_account(&services, owner, account).await;
    let mut fills = load_all(&original, owner).await;
    let mut competing = fills[0].clone();
    fills[0].idempotency_key = None;
    competing.id = EventId::new_random();
    competing.provenance = Provenance::new(
        SourceId::new_random(),
        competing.provenance.raw_hash().clone(),
        competing.provenance.parser_version().clone(),
    )
    .with_source_operation_id("competing-source");
    fills.push(competing);
    services
        .store
        .append_events(fills, IdentityScope::Account)
        .await
        .unwrap();
    assert_eq!(load_all(&services, owner).await.len(), 3);

    let repeat = RepeatedOrderTinvest::new(instrument, REPEATED_ORDER_FILLS.to_vec(), 600, None);
    let outcome = sync_repeated_fixture(&services, owner, account, source, repeat).await;
    assert_eq!(outcome.duplicates, 0, "{outcome:?}");
    assert_commission_conflicts(&outcome, 2);
}

#[tokio::test]
async fn a_concurrent_third_fill_invalidates_the_rounding_proof_on_both_sides_of_the_bound() {
    for (day, canonical_only) in [
        (date!(2026 - 03 - 20), false),
        (date!(2026 - 04 - 01), false),
        (date!(2026 - 04 - 01), true),
    ] {
        let (services, owner, account, instrument) = repeated_order_book();
        bind_repeated_order_account(&services, owner, account).await;
        let source = SourceId::new_random();
        let first = RepeatedOrderTinvest::new(
            instrument,
            REPEATED_ORDER_FILLS.to_vec(),
            600,
            Some(vec![285, 315]),
        );
        assert_eq!(
            sync_repeated_fixture(&services, owner, account, source, first)
                .await
                .set_aside,
            0
        );
        let before = load_all(&services, owner).await;

        let mut third = before[0].clone();
        third.id = EventId::new_random();
        third.dates = EventDates::for_trade(iaam_core::dates::TradeDate(day), None);
        third.order = EffectiveOrder::with_source_time(day, time::macros::time!(10:00), 0);
        third.provenance = third
            .provenance
            .with_source_operation_id(if canonical_only {
                "legacy:repeat%2Forder%231#third"
            } else {
                "repeat%2Forder%231#third"
            });
        third.idempotency_key =
            canonical_only.then(|| "invented-account/repeat%2Forder%231#third".to_owned());
        let repeat =
            RepeatedOrderTinvest::new(instrument, REPEATED_ORDER_FILLS.to_vec(), 600, None);
        let channel = ReportWithConcurrentFill {
            channel: channel_over_with(repeat.clone(), source, &services),
            store: Arc::clone(&services.store),
            fill: Some(third.clone()),
        };
        let outcome = sync_broker(
            &services,
            &principal(owner),
            &channel,
            account,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert_eq!(outcome.duplicates, 0, "{day} {canonical_only}: {outcome:?}");
        assert_commission_conflicts(&outcome, 2);
        assert_eq!(repeat.report_counts(), (1, 1));
        let after = load_all(&services, owner).await;
        assert!(before.iter().all(|event| after.contains(event)));
        assert!(after.iter().any(|event| event.id == third.id));
        assert_trade_coverage_gap(&after);
    }
}

#[tokio::test]
async fn an_exact_whole_share_cannot_absorb_an_extra_minor_unit() {
    let (services, owner, account, instrument) = repeated_order_book();
    bind_repeated_order_account(&services, owner, account).await;
    let source = SourceId::new_random();
    let fills = vec![("a", 100, 1), ("b", 100, 1), ("c", 200, 1)];
    let old = RepeatedOrderTinvest::new(instrument, fills.clone(), 6, Some(vec![1, 1, 4]));
    assert_eq!(
        sync_repeated_fixture(&services, owner, account, source, old)
            .await
            .set_aside,
        0
    );
    let repeat = RepeatedOrderTinvest::new(instrument, fills, 6, None);
    let outcome = sync_repeated_fixture(&services, owner, account, source, repeat).await;
    assert_eq!(outcome.duplicates, 1, "{outcome:?}");
    assert_commission_conflicts(&outcome, 2);
    let after = load_all(&services, owner).await;
    assert_eq!(recorded_fees(&after), [1, 1, 4]);
    assert_trade_coverage_gap(&after);
}

#[tokio::test]
async fn an_explicit_zero_in_a_mixed_report_keeps_the_rounding_conflicts() {
    let (services, owner, account, instrument) = repeated_order_book();
    bind_repeated_order_account(&services, owner, account).await;
    let source = SourceId::new_random();
    let fills = vec![("a", 100, 1), ("b", 100, 1)];
    let old = RepeatedOrderTinvest::new(instrument, fills.clone(), 1, Some(vec![0, 1]));
    assert_eq!(
        sync_repeated_fixture(&services, owner, account, source, old)
            .await
            .set_aside,
        0
    );
    let repeat = RepeatedOrderTinvest {
        omit_report_fee_for: Some("a"),
        ..RepeatedOrderTinvest::new(instrument, fills, 1, Some(vec![1, 0]))
    };
    let outcome = sync_repeated_fixture(&services, owner, account, source, repeat.clone()).await;
    assert_eq!(repeat.report_counts(), (1, 1));
    assert_eq!(outcome.duplicates, 0, "{outcome:?}");
    assert_commission_conflicts(&outcome, 2);
}

#[tokio::test]
async fn a_recorded_order_uses_explicit_fees_from_an_already_fetched_report() {
    let (services, owner, account, instrument) = repeated_order_book();
    bind_repeated_order_account(&services, owner, account).await;
    let source = SourceId::new_random();
    let old = RepeatedOrderTinvest::new(instrument, REPEATED_ORDER_FILLS.to_vec(), 600, None);
    let recorded = sync_repeated_fixture(&services, owner, account, source, old).await;
    assert_eq!(recorded.set_aside, 0);
    assert_eq!(recorded_fees(&load_all(&services, owner).await), [286, 314]);

    // The cursor still matches both recorded facts. Only the fresh order
    // requires a report request, which also reveals the changed commissions.
    let repeat = RepeatedOrderTinvest {
        include_fresh_order: true,
        ..RepeatedOrderTinvest::new(
            instrument,
            REPEATED_ORDER_FILLS.to_vec(),
            600,
            Some(vec![285, 315]),
        )
    };
    let outcome = sync_repeated_fixture(&services, owner, account, source, repeat.clone()).await;
    assert_eq!(repeat.report_counts(), (1, 1));
    assert_eq!(outcome.duplicates, 0, "{outcome:?}");
    assert_commission_conflicts(&outcome, 2);
}

#[tokio::test]
async fn open_and_incomplete_orders_do_not_get_the_rounding_exception() {
    for state in ["OPERATION_STATE_PROGRESS", "OPERATION_STATE_EXECUTED"] {
        let (services, owner, account, instrument) = repeated_order_book();
        bind_repeated_order_account(&services, owner, account).await;
        let source = SourceId::new_random();
        let old = RepeatedOrderTinvest::new(
            instrument,
            REPEATED_ORDER_FILLS.to_vec(),
            600,
            Some(vec![285, 315]),
        );
        assert_eq!(
            sync_repeated_fixture(&services, owner, account, source, old)
                .await
                .set_aside,
            0
        );
        let repeat = RepeatedOrderTinvest {
            order_state: state,
            quantity_rest: 1,
            ..RepeatedOrderTinvest::new(instrument, REPEATED_ORDER_FILLS.to_vec(), 600, None)
        };
        let outcome = sync_repeated_fixture(&services, owner, account, source, repeat).await;
        assert_eq!(outcome.duplicates, 0, "{outcome:?}");
        assert_commission_conflicts(&outcome, 2);
        assert_trade_coverage_gap(&load_all(&services, owner).await);
    }
}

#[tokio::test]
async fn partially_known_order_is_compared_against_the_journal_after_report_fetch() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let source = SourceId::new_random();
    let from = date!(2026 - 03 - 01);
    let to = date!(2026 - 03 - 31);
    let services = || {
        services_with(to, |store| {
            seed_account(store, owner, account, "Main");
            seed_instrument(store, instrument, "FRESHREPORT");
        })
    };
    let before = services();
    let original = FreshFillReportTinvest::new(instrument);
    let channel = channel_over_with(original, source, &before);
    sync_broker(&before, &principal(owner), &channel, account, from, to)
        .await
        .unwrap();
    let mut fills = load_all(&before, owner)
        .await
        .into_iter()
        .filter(|event| matches!(event.kind, EventKind::Trade { .. }));
    let known = fills.next().unwrap();
    let concurrent = fills.next().unwrap();

    for concurrent in [None, Some(concurrent)] {
        let after = services();
        after
            .store
            .append_events(vec![known.clone()], IdentityScope::Account)
            .await
            .unwrap();
        let report = FreshFillReportTinvest::new(instrument);
        let channel = ReportWithConcurrentFill {
            channel: channel_over_with(report.clone(), source, &after),
            store: Arc::clone(&after.store),
            fill: concurrent.clone(),
        };
        let outcome = sync_broker(&after, &principal(owner), &channel, account, from, to)
            .await
            .unwrap();
        assert_eq!(outcome.set_aside, 0, "{outcome:?}");
        assert_eq!(outcome.duplicates, if concurrent.is_some() { 2 } else { 1 });
        assert_eq!(report.report_counts(), (1, 1));
        let events = load_all(&after, owner).await;
        let fills: Vec<_> = events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
            .collect();
        assert_eq!(fills.len(), 2);
        assert!(fills.iter().any(|event| event.id == known.id));
        if let Some(concurrent) = concurrent {
            assert!(fills.iter().any(|event| event.id == concurrent.id));
        }
    }
}

#[tokio::test]
async fn older_report_compares_matching_keys_even_after_the_loaded_journal_prefix() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let source = SourceId::new_random();
    let from = date!(2026 - 03 - 01);
    let to = date!(2026 - 03 - 31);
    let services = services_with(to, |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "FRESHREPORT");
    });
    let later = FreshFillReportTinvest {
        day: date!(2026 - 03 - 17),
        ..FreshFillReportTinvest::new(instrument)
    };
    let channel = channel_over_with(later, source, &services);
    sync_broker(&services, &principal(owner), &channel, account, from, to)
        .await
        .unwrap();
    let before = load_all(&services, owner).await;
    let earlier = FreshFillReportTinvest::new(instrument);
    let channel = channel_over_with(earlier.clone(), source, &services);
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &channel,
        account,
        from,
        date!(2026 - 03 - 14),
    )
    .await
    .unwrap();
    assert_eq!(outcome.duplicates, 0, "{outcome:?}");
    assert_eq!(outcome.set_aside, 2, "{outcome:?}");
    assert_eq!(outcome.assertions, 0, "{outcome:?}");
    assert!(
        outcome
            .recorded
            .iter()
            .filter_map(|verdict| match verdict {
                Verdict::Quarantined { reason } => Some(reason),
                _ => None,
            })
            .all(|reason| reason.contains("different content"))
    );
    assert_eq!(earlier.report_counts(), (1, 1));
    let after = load_all(&services, owner).await;
    assert!(
        before
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
            .eq(after
                .iter()
                .filter(|event| matches!(event.kind, EventKind::Trade { .. })))
    );
}

#[tokio::test]
async fn already_recorded_fills_with_provable_native_payment_skip_report() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let from = date!(2026 - 03 - 01);
    let to = date!(2026 - 03 - 31);
    let services = services_with(to, |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "FRESHREPORT");
    });
    let fixture = FreshFillReportTinvest {
        native_payment: true,
        ..FreshFillReportTinvest::new(instrument)
    };
    // The cursor's commission allocation equals the report's distribution.
    *fixture.reply.lock().unwrap() = FillReportReply::CommissionsChanged;
    let channel = channel_over(fixture.clone(), &services);
    let first = sync_broker(&services, &principal(owner), &channel, account, from, to)
        .await
        .unwrap();
    assert_eq!(first.set_aside, 0);
    assert_eq!(fixture.report_counts(), (1, 1));
    let repeat = sync_broker(&services, &principal(owner), &channel, account, from, to)
        .await
        .unwrap();
    assert_eq!(repeat.duplicates, 2, "{repeat:?}");
    assert_eq!(repeat.set_aside, 0, "{repeat:?}");
    assert_eq!(fixture.report_counts(), (1, 1));
}

struct MixedHistoryReportTinvest {
    fills: FreshFillReportTinvest,
    operation_reads: Arc<AtomicUsize>,
}

impl Transport for MixedHistoryReportTinvest {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let mut response = self.fills.send(request).await?;
        if !request.path().ends_with("/GetOperationsByCursor") {
            return Ok(response);
        }
        self.operation_reads.fetch_add(1, Ordering::SeqCst);
        let mut page: serde_json::Value =
            serde_json::from_slice(&response.body).expect("invented operation page");
        let row = |id: &str, kind: &str, state: &str, payment: &str| {
            serde_json::json!({
                "id":id, "cursor":id, "brokerAccountId":"invented-account",
                "date":"2020-08-12T10:00:00Z", "type":kind, "state":state,
                "quantityDone":"0",
                "payment":{"units":payment,"nano":0,"currency":"rub"}
            })
        };
        let mut trade = row(
            "historical-order",
            "OPERATION_TYPE_BUY",
            "OPERATION_STATE_EXECUTED",
            "-40",
        );
        trade["instrumentUid"] = self.fills.instrument.inner().to_string().into();
        trade["figi"] = "INVENTEDREPORTFIGI".into();
        trade["positionUid"] = "invented-report-position".into();
        trade["quantity"] = "2".into();
        trade["quantityDone"] = "2".into();
        trade["quantityRest"] = "0".into();
        trade["tradesInfo"] = serde_json::json!({"trades":[
            {"num":"old-one", "date":"2020-08-12T10:00:00Z", "quantity":"1",
             "price":{"units":"20","nano":0,"currency":"rub"}},
            {"num":"old-two", "date":"2020-08-12T10:01:00Z", "quantity":"1",
             "price":{"units":"20","nano":0,"currency":"rub"}}
        ]});
        // Cancellation does not erase the one execution that preceded it.
        let mut partial = trade.clone();
        partial["id"] = "cancelled-partial".into();
        partial["cursor"] = "cancelled-partial".into();
        partial["state"] = "OPERATION_STATE_CANCELED".into();
        partial["quantityDone"] = "1".into();
        partial["quantityRest"] = "1".into();
        partial["payment"]["units"] = "-20".into();
        partial["tradesInfo"]["trades"] = serde_json::json!([
            {"num":"executed-before-cancel", "date":"2020-08-12T10:00:00Z", "quantity":"1",
             "price":{"units":"20","nano":0,"currency":"rub"}}
        ]);
        page["items"]
            .as_array_mut()
            .expect("operation rows")
            .extend([
                trade,
                partial,
                row(
                    "historical-fee",
                    "OPERATION_TYPE_BROKER_FEE",
                    "OPERATION_STATE_EXECUTED",
                    "-2",
                ),
                row(
                    "historical-tax",
                    "OPERATION_TYPE_TAX",
                    "OPERATION_STATE_EXECUTED",
                    "-3",
                ),
                row(
                    "historical-deposit",
                    "OPERATION_TYPE_INPUT",
                    "OPERATION_STATE_EXECUTED",
                    "100",
                ),
                row(
                    "historical-withdrawal",
                    "OPERATION_TYPE_OUTPUT",
                    "OPERATION_STATE_EXECUTED",
                    "-5",
                ),
                row(
                    "pending-without-fills",
                    "OPERATION_TYPE_BUY",
                    "OPERATION_STATE_PROGRESS",
                    "0",
                ),
                row(
                    "cancelled-without-fills",
                    "OPERATION_TYPE_SELL",
                    "OPERATION_STATE_CANCELED",
                    "0",
                ),
                row(
                    "cancelled-deposit",
                    "OPERATION_TYPE_INPUT",
                    "OPERATION_STATE_CANCELED",
                    "10",
                ),
            ]);
        response.body = serde_json::to_vec(&page).expect("mixed history JSON");
        Ok(response)
    }
}

async fn resync_mixed_full_history(legacy_fill_source_keys: bool) {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument_from(store, instrument, "MIXEDHISTORY", date!(2020 - 01 - 01));
    });
    let fills = FreshFillReportTinvest::new(instrument);
    let operation_reads = Arc::new(AtomicUsize::new(0));
    let source = SourceId::new_random();
    let make_channel = || {
        channel_over_with(
            MixedHistoryReportTinvest {
                fills: fills.clone(),
                operation_reads: Arc::clone(&operation_reads),
            },
            source,
            &services,
        )
    };
    let first = sync_broker(
        &services,
        &principal(owner),
        &make_channel(),
        account,
        date!(2020 - 01 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("first mixed full-history sync");
    assert_eq!(first.duplicates, 0, "{first:?}");
    assert_eq!(first.possible_duplicates, 0, "{first:?}");
    assert_eq!(
        first.set_aside, 1,
        "only cancelled cash is refused: {first:?}"
    );
    assert_eq!(fills.report_counts(), (1, 1));
    let before = load_all(&services, owner).await;
    let expected_keys = BTreeSet::from([
        "report%2Forder%231#fill%2Fone",
        "report%2Forder%231#fill%23two",
        "historical-order#old-one",
        "historical-order#old-two",
        "cancelled-partial#executed-before-cancel",
        "historical-fee",
        "historical-tax",
        "historical-deposit",
        "historical-withdrawal",
    ]);
    let keys = before
        .iter()
        .filter_map(|event| event.provenance.source_operation_id())
        .collect::<BTreeSet<_>>();
    assert_eq!(keys, expected_keys, "no facts for reduced or refused rows");
    let coverage_gaps: Vec<_> = before
        .iter()
        .filter(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. }))
        .collect();
    assert_eq!(coverage_gaps.len(), 1, "one gap for refused cancelled cash");
    let coverage_gap_id = coverage_gaps[0].id;
    assert_eq!(
        before.len(),
        expected_keys.len() + 1,
        "nine economic facts and one coverage gap: {before:?}"
    );
    assert_eq!(
        before
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Trade { .. }))
            .count(),
        5
    );
    assert_eq!(
        before
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Fee { .. }))
            .count(),
        1
    );
    assert_eq!(
        before
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Tax { .. }))
            .count(),
        1
    );
    assert_eq!(
        before
            .iter()
            .filter(|event| matches!(event.kind, EventKind::CashIn { .. }))
            .count(),
        1
    );
    assert_eq!(
        before
            .iter()
            .filter(|event| matches!(event.kind, EventKind::CashOut { .. }))
            .count(),
        1
    );

    // Older rows can retain a pre-migration provenance key while the canonical
    // idempotency key still identifies the same execution. Seed a separate store
    // rather than rewriting a recorded journal fact in place.
    let legacy_services = if legacy_fill_source_keys {
        let target = services_with(date!(2026 - 03 - 31), |store| {
            seed_account(store, owner, account, "Main");
            seed_instrument_from(store, instrument, "MIXEDHISTORY", date!(2020 - 01 - 01));
        });
        let events = before
            .iter()
            .cloned()
            .map(|mut event| {
                if matches!(event.kind, EventKind::Trade { .. }) {
                    assert!(event.idempotency_key.is_some());
                    let legacy_key = format!(
                        "legacy:{}",
                        event
                            .provenance
                            .source_operation_id()
                            .expect("fill source key")
                    );
                    event.provenance = event.provenance.with_source_operation_id(legacy_key);
                }
                event
            })
            .collect();
        target
            .store
            .append_events(events, IdentityScope::Account)
            .await
            .expect("seed legacy fill provenance with canonical idempotency keys");
        Some(target)
    } else {
        None
    };
    let resync_services = legacy_services.as_ref().unwrap_or(&services);
    let before = load_all(resync_services, owner).await;
    // Keep the source identity, but rebuild the gateway so cached reports cannot hide requests.
    let channel = channel_over_with(
        MixedHistoryReportTinvest {
            fills: fills.clone(),
            operation_reads: Arc::clone(&operation_reads),
        },
        source,
        resync_services,
    );
    let second = sync_broker(
        resync_services,
        &principal(owner),
        &channel,
        account,
        date!(2020 - 01 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .expect("resync mixed full history through a fresh gateway");
    assert_eq!(operation_reads.load(Ordering::SeqCst), 2);
    assert_eq!(fills.report_counts(), (2, 2));
    assert_eq!(
        second.duplicates,
        expected_keys.len() + 1,
        "nine economic facts and the existing coverage gap: {second:?}"
    );
    assert_eq!(second.recorded.iter().filter(|verdict| matches!(verdict, Verdict::Duplicate { existing } if *existing == coverage_gap_id)).count(), 1, "coverage gap duplicate is counted separately from economic facts");
    assert_eq!(second.possible_duplicates, 0, "{second:?}");
    assert_eq!(
        second.set_aside, 1,
        "cancelled cash remains refused: {second:?}"
    );
    assert_eq!(
        second.recorded.len(),
        expected_keys.len() + 2,
        "nine economic duplicates, one gap duplicate and one quarantine: {second:?}"
    );
    assert_eq!(
        load_all(resync_services, owner).await,
        before,
        "resync must preserve every fact"
    );
}

#[tokio::test]
async fn mixed_full_history_resync_only_rereads_the_settlement_report_window() {
    resync_mixed_full_history(false).await;
}

#[tokio::test]
async fn mixed_full_history_with_legacy_fill_provenance_uses_canonical_idempotency_keys() {
    resync_mixed_full_history(true).await;
}

// No fetch_account_descriptions override: exercise the port's discovery default.
struct AccountListingBroker;

#[async_trait]
impl BrokerChannel for AccountListingBroker {
    async fn fetch_accounts(
        &self,
        _context: BrokerRequestContext<'_>,
    ) -> Result<Vec<iaam_app::ports::BrokerAccountDescription>, BrokerError> {
        Ok(vec![
            iaam_app::ports::BrokerAccountDescription {
                broker_account: "2000000001".to_owned(),
                name: Some("Main".to_owned()),
                account_type: Some("individual".to_owned()),
                status: Some("active".to_owned()),
                opened: Some("2020-01-01T00:00:00Z".to_owned()),
                closed: None,
            },
            iaam_app::ports::BrokerAccountDescription {
                broker_account: "2000000002".to_owned(),
                name: Some("Savings".to_owned()),
                ..Default::default()
            },
        ])
    }

    async fn fetch_operations(
        &self,
        _account: AccountId,
        _broker_account: &str,
        _from: Date,
        _to: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<ParsedOperations, BrokerError> {
        panic!("account listing must not fetch operations")
    }

    async fn fetch_portfolio(
        &self,
        _account: AccountId,
        _broker_account: &str,
        _at: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<PortfolioSnapshot, BrokerError> {
        panic!("account listing must not fetch portfolio")
    }

    fn identity_scope(&self) -> IdentityScope {
        IdentityScope::Source
    }

    fn channel(&self) -> SourceChannel {
        panic!("account listing needs no history source")
    }
}

struct AccountListingFactory;

#[async_trait]
impl iaam_app::ports::BrokerChannelFactory for AccountListingFactory {
    async fn open(
        self: Arc<Self>,
        _owner: OwnerId,
        broker: &str,
    ) -> Result<Arc<dyn BrokerChannel>, AppError> {
        assert_eq!(broker, "tinkoff");
        Ok(Arc::new(AccountListingBroker))
    }
}

#[tokio::test]
async fn broker_account_listing_returns_all_descriptions_and_existing_bindings() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let mut services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
    });
    services.channels = Arc::new(AccountListingFactory);
    services
        .store
        .record_broker_account_binding(owner, account, &broker_code(), "2000000001".to_owned())
        .await
        .expect("binding");
    let mut caller = principal(owner);
    caller.scope = Scope::Agent;
    let listed = iaam_app::sync::list_broker_accounts(&services, &caller, &broker_code())
        .await
        .expect("listing");
    assert_eq!(listed.len(), 2);
    assert_eq!(
        listed[0].description,
        iaam_app::ports::BrokerAccountDescription {
            broker_account: "2000000001".to_owned(),
            name: Some("Main".to_owned()),
            account_type: Some("individual".to_owned()),
            status: Some("active".to_owned()),
            opened: Some("2020-01-01T00:00:00Z".to_owned()),
            closed: None,
        }
    );
    assert_eq!(listed[0].bound_account, Some(account));
    assert_eq!(
        listed[1].description,
        iaam_app::ports::BrokerAccountDescription {
            broker_account: "2000000002".to_owned(),
            name: Some("Savings".to_owned()),
            account_type: None,
            status: None,
            opened: None,
            closed: None,
        }
    );
    assert_eq!(listed[1].bound_account, None);
}

#[tokio::test]
async fn broker_account_listing_refuses_read_only_scope_before_opening_a_channel() {
    // The default unavailable factory would fail differently if scope were ignored.
    let services = services();
    let mut caller = principal(OwnerId::new_random());
    caller.scope = Scope::ReadOnly;
    let result = iaam_app::sync::list_broker_accounts(&services, &caller, &broker_code()).await;
    match result {
        Err(AppError::Invalid {
            field,
            expected,
            actual,
        }) => {
            assert_eq!(field, "scope");
            assert_eq!(expected, "permission to list broker accounts");
            assert_eq!(actual, "read_only");
        }
        _ => panic!("expected read-only scope refusal"),
    }
}

#[tokio::test]
async fn broker_sync_refuses_read_only_scope_before_reading_the_broker() {
    // The scope is a safety barrier, not a hint: a token that may not submit
    // must not reach the broker at all, so the refusal comes before the first
    // read rather than after a traversal.
    let services = services();
    let owner = OwnerId::new_random();
    let mut caller = principal(owner);
    caller.scope = Scope::ReadOnly;
    let broker = failing_broker(BrokerError::Refused {
        broker: "tinkoff".to_owned(),
        detail: "invented refusal".to_owned(),
    });
    let result = iaam_app::sync::sync_broker(
        &services,
        &caller,
        &broker,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: broker_code(),
            account: AccountId::new_random(),
            from: date!(2026 - 03 - 01),
            to: date!(2026 - 03 - 31),
        },
    )
    .await;
    match result {
        Err(AppError::Invalid {
            field,
            expected,
            actual,
        }) => {
            assert_eq!(field, "scope");
            assert_eq!(expected, "permission to synchronise the broker");
            assert_eq!(actual, "read_only");
        }
        other => panic!("expected a read-only scope refusal, got {other:?}"),
    }
    assert_eq!(
        broker.accounts_requests.load(Ordering::SeqCst),
        0,
        "the broker was asked what the access sees"
    );
    assert!(
        broker
            .requested_numbers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty(),
        "the refused sync traversed the account"
    );
}

#[tokio::test]
async fn default_account_descriptions_preserve_every_discovered_account_and_metadata() {
    let allowance = RequestAllowance::new(10);
    let descriptions = AccountListingBroker
        .fetch_account_descriptions(BrokerRequestContext {
            deadline: None,
            allowance: &allowance,
            known: &[],
        })
        .await
        .expect("descriptions");
    assert_eq!(
        descriptions,
        vec![
            iaam_app::ports::BrokerAccountDescription {
                broker_account: "2000000001".to_owned(),
                name: Some("Main".to_owned()),
                account_type: Some("individual".to_owned()),
                status: Some("active".to_owned()),
                opened: Some("2020-01-01T00:00:00Z".to_owned()),
                closed: None,
            },
            iaam_app::ports::BrokerAccountDescription {
                broker_account: "2000000002".to_owned(),
                name: Some("Savings".to_owned()),
                account_type: None,
                status: None,
                opened: None,
                closed: None,
            },
        ]
    );
}

/// The broker's own answer, with everything a claim cannot carry
/// (`iaam-xzz5.8`): a quantity, the broker's price, its blocked flag and its
/// blocked lots, and the moment the answer was observed.
fn observed_portfolio(instrument: InstrumentId, observed_at: SystemTime) -> PortfolioSnapshot {
    let claim = ControlClaim::PositionQuantity {
        instrument,
        quantity: iaam_core::money::Quantity(Dec::new(rust_decimal::Decimal::from(10))),
        at: BalancePoint::Closing,
    };
    PortfolioSnapshot {
        as_of: PortfolioAsOf::Current,
        claims: vec![claim],
        refused: Vec::new(),
        positions: vec![iaam_app::ports::PortfolioPositionObservation {
            instrument,
            instrument_type: Some("share".to_owned()),
            quantity: iaam_core::money::Quantity(Dec::new(rust_decimal::Decimal::from(10))),
            quantity_lots: None,
            blocked: Some(true),
            blocked_lots: Some(iaam_core::money::Quantity(Dec::new(
                rust_decimal::Decimal::from(4),
            ))),
            current_price: Some(iaam_core::money::PerUnitAmount::new(
                Dec::new(rust_decimal::Decimal::new(125, 1)),
                CurrencyCode::Rub,
            )),
            accrued_coupon: None,
        }],
        observed_on: Some(date!(2026 - 03 - 31)),
        observed_at: Some(observed_at),
        position_time: None,
    }
}

/// A sync retains the observation without claiming that receipt was the
/// broker-effective cut or the day's closing balance.
#[tokio::test]
async fn a_sync_keeps_the_broker_answer_and_a_reader_finds_it_beside_the_journal() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let source = SourceId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    let observed_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_787_000_000);
    let mut broker = api(account, source, trade_without_custody(account, instrument));
    let mut observation = observed_portfolio(instrument, observed_at);
    observation.as_of = PortfolioAsOf::Observation;
    observation.claims.push(ControlClaim::CashBalance {
        currency: CurrencyCode::Rub,
        amount: PostedMinor::new(1_000),
        at: BalancePoint::Closing,
    });
    broker.portfolio = Ok(observation);
    let historical = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 30),
    )
    .await
    .expect("historical sync");
    assert_eq!(historical.assertions, 0, "{:?}", historical.recorded);
    assert_eq!(
        historical.assertions_withheld,
        Some(AssertionsWithheld::PortfolioObservationNotClosing {
            as_of: Some(date!(2026 - 03 - 31)),
        })
    );
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));
    assert_eq!(outcome.assertions, 1, "{:?}", outcome.recorded);
    assert_eq!(
        outcome.assertions_withheld.map(AssertionsWithheld::code),
        Some("portfolio_observation_not_closing")
    );

    // The read opens no channel: `broker` is a double this call never sees,
    // and the workspace's own channel factory is unconfigured here.
    let read = iaam_app::scenarios::broker_snapshot::broker_portfolio_snapshot(
        &services,
        &principal(owner),
        account,
        broker_code().as_str(),
    )
    .await
    .unwrap_or_else(|error| panic!("read: {error}"));
    assert_eq!(read.report.positions.len(), 1);
    let line = &read.report.positions[0];
    assert_eq!(
        line.quantity,
        iaam_core::money::Quantity(Dec::new(rust_decimal::Decimal::from(10)))
    );
    assert_eq!(line.journal_quantity, None);
    assert_eq!(line.difference, None);
    assert_eq!(read.comparisons[&instrument].status.code(), "incomparable");
    assert_eq!(
        read.comparisons[&instrument].status.reason(),
        Some("missing_broker_time_proof")
    );
    assert_eq!(line.blocked, Some(true));
    // The broker's price is published, and the value is withheld with its
    // reason: the seeded catalogue row names no kind, and guessing one is
    // forbidden (§4.9).
    assert_eq!(
        line.current_price.as_ref().map(|price| price.currency()),
        Some(CurrencyCode::Rub)
    );
    assert_eq!(line.value, None);
    assert_eq!(
        line.value_withheld,
        Some(iaam_core::report::broker_snapshot::ValueWithheld::InstrumentKindUnknown)
    );
    assert_eq!(read.report.not_valued.len(), 1);
    // The broker's flag marks the whole position; the lots are separate.
    assert_eq!(
        read.report.blocked.quantity,
        iaam_core::money::Quantity(Dec::new(rust_decimal::Decimal::from(10)))
    );
    assert_eq!(
        read.report.available.quantity,
        iaam_core::money::Quantity::zero()
    );
    assert_eq!(
        read.report.blocked_lots,
        Some(iaam_core::money::Quantity(Dec::new(
            rust_decimal::Decimal::from(4)
        )))
    );
    // The moment travels with the answer, so its age is readable.
    assert_eq!(
        read.observed_at.map(|at| at.unix_timestamp()),
        Some(1_787_000_000)
    );
    assert_eq!(read.observed_on, Some(date!(2026 - 03 - 31)));

    // A second read sees the same answer: nothing was written by reading.
    let again = iaam_app::scenarios::broker_snapshot::broker_portfolio_snapshot(
        &services,
        &principal(owner),
        account,
        broker_code().as_str(),
    )
    .await
    .unwrap_or_else(|error| panic!("second read: {error}"));
    assert_eq!(again, read);
}

/// A reader of an account a sync never stored anything for is told so, and the
/// diagnostic read answers from the same stored answer rather than the broker.
#[tokio::test]
async fn a_blocked_diagnostic_reads_the_last_sync_without_a_broker_call() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let source = SourceId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    let missing = iaam_app::scenarios::broker_snapshot::blocked_instrument(
        &services,
        &principal(owner),
        account,
        broker_code().as_str(),
        instrument,
    )
    .await;
    assert!(
        matches!(missing, Err(AppError::NotFound { .. })),
        "{missing:?}"
    );

    let mut broker = api(account, source, trade_without_custody(account, instrument));
    broker.portfolio = Ok(observed_portfolio(
        instrument,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_787_000_000),
    ));
    sync_broker(
        &services,
        &principal(owner),
        &broker,
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("sync: {error}"));

    let diagnostic = iaam_app::scenarios::broker_snapshot::blocked_instrument(
        &services,
        &principal(owner),
        account,
        broker_code().as_str(),
        instrument,
    )
    .await
    .unwrap_or_else(|error| panic!("diagnostic: {error}"));
    assert!(diagnostic.in_last_snapshot);
    assert_eq!(diagnostic.blocked_stated, Some(true));
    assert_eq!(
        diagnostic.quantity,
        Some(iaam_core::money::Quantity(Dec::new(
            rust_decimal::Decimal::from(10)
        )))
    );
    assert_eq!(diagnostic.catalogue_blocked, Some(false));
    assert!(diagnostic.blocking_handles.is_empty());
    // No paired withdrawal in this answer, so no arrival was looked at.
    assert!(diagnostic.arrivals.is_empty());
}

/// A broker correcting an amount under an identifier it already used states a
/// fact this journal has not got, and the sync says so instead of calling it a
/// duplicate (`iaam-mkbfh.9`, ALX-2713 finding 2).
///
/// The identifier is the broker's promise about *which* fact this is; the
/// content is what the fact was. Answered as a duplicate, the row is skipped
/// without a refusal, the journal keeps the number the broker has since
/// corrected, and the sync's own answer reports a successful repeat.
#[tokio::test]
async fn a_broker_correction_under_a_recorded_identifier_is_set_aside_and_changes_nothing() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let source = SourceId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    seed_custody(&services, owner, custody, "Test Custody").await;

    let original = trade(account, instrument, custody);
    let outcome = sync_broker(
        &services,
        &principal(owner),
        &api(account, source, original.clone()),
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first sync: {error}"));
    assert_eq!(outcome.set_aside, 0, "{:?}", outcome.recorded);
    let recorded_trade = match outcome.recorded.first() {
        Some(Verdict::Provisional { event }) => *event,
        other => panic!("the first sync records the trade first, got {other:?}"),
    };

    // The same source identifier, and 25% more paid for the same quantity: the
    // broker has corrected the trade, not repeated it.
    let mut corrected = original.clone();
    corrected.kind = OperationKind::Buy {
        instrument,
        custody: Some(custody),
        quantity: Dec::one(),
        gross_minor: 12_500,
        fee_minor: None,
        basis_fee: None,
        accrued_interest_minor: None,
        currency: CurrencyCode::Rub,
    };
    let second = sync_broker(
        &services,
        &principal(owner),
        &api(account, source, corrected),
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("second sync: {error}"));

    assert!(
        !second.recorded.iter().any(
            |verdict| matches!(verdict, Verdict::Duplicate { existing } if *existing == recorded_trade)
        ),
        "a changed fact under a recorded identifier is not the recorded trade's duplicate: {:?}",
        second.recorded
    );
    assert_eq!(
        second.set_aside, 1,
        "and it is not recorded either: {:?}",
        second.recorded
    );
    match second.recorded.first() {
        Some(Verdict::Quarantined { reason }) => assert!(
            reason.contains("different content"),
            "the refusal says what is wrong: {reason}"
        ),
        other => panic!("the corrected row must be set aside, got {other:?}"),
    }

    // The journal is the owner's record of the fact the broker has since
    // changed: it still holds the first number, and correcting it is the
    // corrections route's job rather than a re-send's.
    let journal = load(&services, owner).await;
    let trades: Vec<&EventKind> = journal
        .iter()
        .map(|event| &event.kind)
        .filter(|kind| matches!(kind, EventKind::Trade { .. }))
        .collect();
    assert_eq!(
        trades.len(),
        1,
        "the set-aside row wrote no event and the recorded trade is still one"
    );
    match trades[0] {
        EventKind::Trade { gross, .. } => assert_eq!(
            gross.amount().raw(),
            10_000,
            "the recorded amount is the one the broker stated first"
        ),
        other => panic!("the recorded fact is the trade, got {other:?}"),
    }
}

/// A broker's corporate action that states neither a source identifier nor a
/// key is a row without an identity of its own, and a repeat of that answer must
/// not file it twice (`iaam-mkbfh.9`, ALX-2713 finding 4).
///
/// The accepted rows already state this rule; the journal rows wrote first and
/// asked afterwards, so a channel that names no order for identical rows — the
/// case this double stands for — put the same partial repayment in the journal
/// once per sync. Its content is a hint, not an identity, exactly as it is for an
/// accepted row.
#[tokio::test]
async fn a_keyless_journal_row_matching_a_recorded_fact_is_set_aside_not_written_again() {
    use iaam_core::event::allocation::BasisAllocation;
    use iaam_core::event::corporate_action::CorporateAction;
    use iaam_core::money::{Money, PerUnitAmount, Quantity};
    use iaam_ingest::{JournalFact, SubmittedJournalEvent};

    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let source = SourceId::new_random();
    let services = services_with(date!(2026 - 03 - 31), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    seed_custody(&services, owner, custody, "Test Custody").await;

    // The same fact twice, with no identifier and no key either time: only its
    // content and the day it took effect name it.
    let keyless = || SubmittedJournalEvent {
        account,
        fact: JournalFact::CorporateAction(CorporateAction::PartialRedemption {
            instrument,
            custody: Some(custody),
            quantity: Quantity(Dec::one()),
            principal_returned_per_unit: PerUnitAmount::new(Dec::one(), CurrencyCode::Rub),
            compensation: Money::new(PostedMinor::new(1_000), CurrencyCode::Rub),
            effective_date: date!(2026 - 03 - 20),
            record_date: None,
            grounds: None,
            basis_allocation: BasisAllocation::default(),
        }),
        cash_posted: None,
        idempotency_key: None,
        source_operation_id: None,
    };
    let broker = |journal| FakeBroker {
        same_day_rows_keep_their_order: false,
        accounts: vec!["invented-one".to_owned()],
        requested_numbers: Mutex::new(Vec::new()),
        accounts_requests: AtomicUsize::new(0),
        moex_splits: false,
        source: SourceChannel {
            source,
            parser_version: ParserVersion("keyless-journal/1".to_owned()),
            document: None,
        },
        identity_scope: IdentityScope::Source,
        operations: Ok(ParsedOperations {
            has_out_of_interval_trade: false,
            report_backed_fills: Default::default(),
            fill_commission_orders: Vec::new(),
            journal: vec![journal],
            pending_redemptions: Vec::new(),
            accepted: Vec::new(),
            quarantined: Vec::new(),
        }),
        portfolio: Ok(PortfolioSnapshot {
            as_of: PortfolioAsOf::Current,
            claims: Vec::new(),
            refused: Vec::new(),
            observed_on: None,
            positions: Vec::new(),
            observed_at: None,
            position_time: None,
        }),
    };

    let first = sync_broker(
        &services,
        &principal(owner),
        &broker(keyless()),
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("first sync: {error}"));
    assert_eq!(first.duplicates, 0, "{:?}", first.recorded);
    assert_eq!(
        first
            .recorded
            .iter()
            .filter(|verdict| matches!(verdict, Verdict::Provisional { .. }))
            .count(),
        1,
        "the first answer's fact is recorded: {:?}",
        first.recorded
    );

    let second = sync_broker(
        &services,
        &principal(owner),
        &broker(keyless()),
        account,
        date!(2026 - 03 - 01),
        date!(2026 - 03 - 31),
    )
    .await
    .unwrap_or_else(|error| panic!("second sync: {error}"));

    assert_eq!(
        second.set_aside, 1,
        "the repeat is set aside with its reason: {:?}",
        second.recorded
    );
    assert_eq!(
        second.duplicates, 0,
        "a content match is not an identity, so it is not reported as a duplicate: {:?}",
        second.recorded
    );
    match second.recorded.first() {
        Some(Verdict::Quarantined { reason }) => assert!(
            reason.contains("names no identity of its own"),
            "the refusal says why it cannot be filed: {reason}"
        ),
        other => panic!("the keyless repeat must be set aside, got {other:?}"),
    }
    let journal = load(&services, owner).await;
    assert_eq!(
        journal
            .iter()
            .filter(|event| matches!(event.kind, EventKind::CorporateAction { .. }))
            .count(),
        1,
        "one partial repayment is in the journal, not one per sync: {:?}",
        journal.iter().map(|event| &event.kind).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn a_legacy_tax_with_the_same_cash_and_a_new_instrument_is_a_repeat() {
    use iaam_core::event::kind::TaxOrigin;
    use iaam_core::event::provenance::RawHash;
    use iaam_ingest::operation::{NormalizationContext, normalize};
    use sha2::{Digest, Sha256};

    let owner = OwnerId::new_random();
    let account = AccountId(uuid::uuid!("58ae0294-b7fe-4924-81e6-70aa93e082e2"));
    let instrument = InstrumentId::new_random();
    let source = SourceId::new_random();
    let from = date!(2026 - 03 - 01);
    let to = date!(2026 - 03 - 31);
    let services = services_with(to, |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });

    let mut tax = trade_without_custody(account, instrument);
    tax.kind = OperationKind::Tax {
        amount_minor: 1300,
        currency: CurrencyCode::Rub,
        origin: TaxOrigin::WithheldAtSource,
        instrument: None,
    };
    tax.dates = OperationDates {
        cash_posted: Some(date!(2026 - 03 - 20)),
        ..OperationDates::default()
    };
    tax.source_operation_id = Some("TAX-1".to_owned());
    tax.idempotency_key = None;
    // Before ef2a797a, an import could record this tax with a fingerprint
    // taken before Tax had an instrument field at all.
    let historical = concat!(
        r#"{"v":1,"account":"58ae0294-b7fe-4924-81e6-70aa93e082e2","#,
        r#""kind":{"Tax":{"amount_minor":1300,"currency":"Rub","origin":"WithheldAtSource"}},"#,
        r#""dates":{"trade":null,"settled":null,"cash_posted":"2026-03-20","paid":null}}"#,
    );
    assert_eq!(
        iaam_ingest::dedup::canonical_form(&tax),
        historical.replace(
            r#""WithheldAtSource""#,
            r#""WithheldAtSource","instrument":null"#
        )
    );
    let legacy_digest: String = Sha256::digest(historical.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut event = normalize(
        &tax,
        &NormalizationContext {
            owner,
            source: SourceId::new_random(),
            parser_version: ParserVersion(PARSER_VERSION.to_owned()),
        },
    )
    .unwrap()
    .event;
    let recorded = event.id;
    event.provenance = event
        .provenance
        .with_raw_hash(RawHash::parse(&legacy_digest).unwrap());
    append_checked(&services, vec![event], IdentityScope::Account)
        .await
        .unwrap();

    let broker = |amount_minor| {
        let mut tax = tax.clone();
        tax.kind = OperationKind::Tax {
            amount_minor,
            currency: CurrencyCode::Rub,
            origin: TaxOrigin::WithheldAtSource,
            instrument: Some(instrument),
        };
        let mut channel = api_with_claims(source, tax, vec![cash_opening_claim()]);
        channel.identity_scope = IdentityScope::Account;
        channel
    };
    for _ in 0..2 {
        let result = sync_broker(
            &services,
            &principal(owner),
            &broker(1300),
            account,
            from,
            to,
        )
        .await
        .unwrap();
        assert!(
            matches!(result.recorded.first(), Some(Verdict::Duplicate { existing }) if *existing == recorded)
        );
        assert_eq!(result.set_aside, 0, "{result:?}");
        assert_eq!(result.assertions_withheld, None);
    }
    let before = load(&services, owner).await;
    assert!(
        before
            .iter()
            .any(|event| matches!(event.kind, EventKind::ControlAssertion { .. }))
    );
    assert!(
        !before
            .iter()
            .any(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. }))
    );
    assert!(
        services
            .store
            .list_open_sync_refusals(owner, account, &source.inner().to_string(), from, to)
            .await
            .unwrap()
            .is_empty()
    );

    let result = sync_broker(
        &services,
        &principal(owner),
        &broker(1400),
        account,
        from,
        to,
    )
    .await
    .unwrap();
    assert!(
        matches!(result.recorded.first(), Some(Verdict::Quarantined { reason }) if reason.contains("different content"))
    );
    assert_eq!(result.set_aside, 1);
    let after = load(&services, owner).await;
    assert!(
        after
            .iter()
            .any(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. }))
    );
    let taxes = after
        .iter()
        .filter(|event| matches!(event.kind, EventKind::Tax { .. }))
        .collect::<Vec<_>>();
    assert_eq!(taxes.len(), 1);
    assert!(
        matches!(taxes[0].kind, EventKind::Tax { amount, instrument: None, .. } if amount.amount().raw() == -1300)
    );
    assert_eq!(
        services
            .store
            .list_open_sync_refusals(owner, account, &source.inner().to_string(), from, to)
            .await
            .unwrap()
            .len(),
        1
    );
}

struct RepeatCashTinvest {
    deposit_units: &'static str,
    withdrawal_date: &'static str,
}

impl Transport for RepeatCashTinvest {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let body = if request.path().ends_with("/GetOperationsByCursor") {
            serde_json::json!({
                "hasNext": false,
                "items": [
                    {
                        "id": "legacy-in",
                        "cursor": "legacy-in",
                        "brokerAccountId": "invented-account",
                        "date": "2026-03-15T10:00:00Z",
                        "type": "OPERATION_TYPE_INPUT",
                        "state": "OPERATION_STATE_EXECUTED",
                        "quantityDone": "0",
                        "payment": { "units": self.deposit_units, "nano": 0, "currency": "rub" }
                    },
                    {
                        "id": "legacy-out",
                        "cursor": "legacy-out",
                        "brokerAccountId": "invented-account",
                        "date": self.withdrawal_date,
                        "type": "OPERATION_TYPE_OUTPUT",
                        "state": "OPERATION_STATE_EXECUTED",
                        "quantityDone": "0",
                        "payment": { "units": "-400", "nano": 0, "currency": "rub" }
                    }
                ]
            })
            .to_string()
        } else if request.path().ends_with("/GetPortfolio") {
            r#"{"positions":[]}"#.to_owned()
        } else {
            panic!("unexpected Tinkoff cash repeat request: {}", request.path());
        };
        Ok(HttpResponse {
            status: 200,
            body: body.into_bytes(),
            ..Default::default()
        })
    }
}

struct RepeatCashFinam {
    deposit_units: &'static str,
    withdrawal_date: &'static str,
}

impl Transport for RepeatCashFinam {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let body = if request.path().ends_with("/v1/sessions") {
            r#"{"token":"invented-finam-session"}"#.to_owned()
        } else if request.path().contains("/trades") {
            r#"{"trades":[]}"#.to_owned()
        } else if request.path().contains("/transactions") {
            serde_json::json!({
                "transactions": [
                    {
                        "id": "legacy-finam-in",
                        "timestamp": "2026-03-15T10:00:00Z",
                        "category": "DEPOSIT",
                        "change": { "units": self.deposit_units, "nanos": 0, "currencyCode": "rub" }
                    },
                    {
                        "id": "legacy-finam-out",
                        "timestamp": self.withdrawal_date,
                        "category": "WITHDRAWAL",
                        "change": { "units": "-400", "nanos": 0, "currencyCode": "rub" }
                    }
                ]
            })
            .to_string()
        } else if request.path().ends_with("/v1/accounts/invented-account") {
            r#"{"cash":[{"units":"600","nanos":0,"currency_code":"RUB"}],"positions":[]}"#
                .to_owned()
        } else {
            panic!("unexpected Finam cash repeat request: {}", request.path());
        };
        Ok(HttpResponse {
            status: 200,
            body: body.into_bytes(),
            ..Default::default()
        })
    }
}

struct LegacyCashSeed<'a> {
    owner: OwnerId,
    account: AccountId,
    source: SourceId,
    parser_version: &'a str,
    in_id: &'a str,
    in_key: &'a str,
    out_id: &'a str,
    out_key: &'a str,
}

async fn seed_legacy_trade_only_cash_legs(
    services: &AppServices,
    seed: LegacyCashSeed<'_>,
) -> (EventId, EventId) {
    let LegacyCashSeed {
        owner,
        account,
        source,
        parser_version,
        in_id,
        in_key,
        out_id,
        out_key,
    } = seed;
    use iaam_ingest::operation::{NormalizationContext, normalize};

    let day = date!(2026 - 03 - 15);
    let make = |kind, source_id: &str, key: &str| {
        let operation = SubmittedOperation {
            account,
            kind,
            dates: OperationDates {
                trade: Some(day),
                ..OperationDates::default()
            },
            source_time: None,
            idempotency_key: Some(key.to_owned()),
            source_operation_id: Some(source_id.to_owned()),
            source_position_id: None,
            source_category: None,
            owner_category: None,
            source_code: None,
            source_kind: None,
            description: None,
            counterparty: None,
        };
        normalize(
            &operation,
            &NormalizationContext {
                owner,
                source,
                parser_version: ParserVersion(parser_version.to_owned()),
            },
        )
        .unwrap()
        .event
    };
    let deposit = make(
        OperationKind::Deposit {
            amount_minor: 100_000,
            currency: CurrencyCode::Rub,
        },
        in_id,
        in_key,
    );
    let withdrawal = make(
        OperationKind::Withdrawal {
            amount_minor: 40_000,
            currency: CurrencyCode::Rub,
        },
        out_id,
        out_key,
    );
    let deposit_id = deposit.id;
    let withdrawal_id = withdrawal.id;
    append_checked(services, vec![deposit, withdrawal], IdentityScope::Account)
        .await
        .unwrap();
    (deposit_id, withdrawal_id)
}

#[tokio::test]
async fn tinkoff_repeat_sync_preserves_legacy_trade_only_cash_legs_and_quarantines_changes() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let from = date!(2026 - 03 - 01);
    let to = date!(2026 - 03 - 31);
    let services = services_with(to, |store| {
        seed_account(store, owner, account, "Main");
    });
    services
        .store
        .record_broker_account_binding(
            owner,
            account,
            &broker_code(),
            "invented-account".to_owned(),
        )
        .await
        .unwrap();
    let (deposit_id, withdrawal_id) = seed_legacy_trade_only_cash_legs(
        &services,
        LegacyCashSeed {
            owner,
            account,
            source,
            parser_version: iaam_broker::tinkoff::TINKOFF_PARSER_VERSION,
            in_id: "legacy-in",
            in_key: "invented-account/legacy-in",
            out_id: "legacy-out",
            out_key: "invented-account/legacy-out",
        },
    )
    .await;

    let same_channel = channel_over_with(
        RepeatCashTinvest {
            deposit_units: "1000",
            withdrawal_date: "2026-03-15T10:00:00Z",
        },
        source,
        &services,
    );
    let repeat = sync_broker(
        &services,
        &principal(owner),
        &same_channel,
        account,
        from,
        to,
    )
    .await
    .unwrap();
    assert_eq!(repeat.duplicates, 2, "{repeat:?}");
    assert_eq!(repeat.set_aside, 0, "{repeat:?}");
    let existing: BTreeSet<EventId> = repeat
        .recorded
        .iter()
        .filter_map(|verdict| match verdict {
            Verdict::Duplicate { existing } => Some(*existing),
            _ => None,
        })
        .collect();
    assert_eq!(existing, [deposit_id, withdrawal_id].into_iter().collect());
    assert!(
        services
            .store
            .list_open_sync_refusals(owner, account, &source.inner().to_string(), from, to)
            .await
            .unwrap()
            .is_empty()
    );
    let after_repeat = load(&services, owner).await;
    assert!(
        !after_repeat
            .iter()
            .any(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. }))
    );
    for id in [deposit_id, withdrawal_id] {
        let recorded = after_repeat.iter().find(|event| event.id == id).unwrap();
        assert_eq!(
            recorded.dates.trade.map(|d| d.0),
            Some(date!(2026 - 03 - 15))
        );
        assert_eq!(recorded.dates.cash_posted, None);
    }

    let changed_channel = channel_over_with(
        RepeatCashTinvest {
            deposit_units: "1001",
            withdrawal_date: "2026-03-16T10:00:00Z",
        },
        source,
        &services,
    );
    let changed = sync_broker(
        &services,
        &principal(owner),
        &changed_channel,
        account,
        from,
        to,
    )
    .await
    .unwrap();
    assert_eq!(changed.duplicates, 0, "{changed:?}");
    assert_eq!(changed.set_aside, 2, "{changed:?}");
    assert_eq!(
        changed
            .recorded
            .iter()
            .filter(|verdict| matches!(
                verdict,
                Verdict::Quarantined { reason } if reason.contains("different content")
            ))
            .count(),
        2,
        "{changed:?}"
    );
    assert_eq!(
        services
            .store
            .list_open_sync_refusals(owner, account, &source.inner().to_string(), from, to)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn finam_repeat_sync_preserves_legacy_trade_only_cash_legs_and_quarantines_changes() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let from = date!(2026 - 03 - 01);
    let to = date!(2026 - 03 - 31);
    let services = services_with(to, |store| {
        seed_account(store, owner, account, "Main");
    });
    let code = iaam_store::documents::BrokerCode::parse("finam").expect("Finam code");
    services
        .store
        .record_broker_account_binding(owner, account, &code, "invented-account".to_owned())
        .await
        .unwrap();
    let (deposit_id, withdrawal_id) = seed_legacy_trade_only_cash_legs(
        &services,
        LegacyCashSeed {
            owner,
            account,
            source,
            parser_version: iaam_broker::finam::FINAM_PARSER_VERSION,
            in_id: "legacy-finam-in",
            in_key: "legacy-finam-in",
            out_id: "legacy-finam-out",
            out_key: "legacy-finam-out",
        },
    )
    .await;

    let build_channel = |deposit_units: &'static str, withdrawal_date: &'static str| {
        let time = Arc::new(FakeTime {
            now: Mutex::new(Instant::now()),
            wall: Mutex::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_774_958_400)),
        });
        let gateway = Gateway::with_parts_for_database(
            RepeatCashFinam {
                deposit_units,
                withdrawal_date,
            },
            BUDGETS,
            Arc::clone(&time) as Arc<dyn GatewayClock>,
            time as Arc<dyn Sleeper>,
            iaam_http::BrokerEgress::On,
            &broker_egress_database(),
        )
        .expect("gateway");
        let key = Key::from_bytes([5; 32]);
        let token = open(&key, &seal(&key, "invented-finam-token")).expect("token");
        let (_, seed) = seed_for("finam").expect("Finam dictionary");
        let (dictionary, unreadable) = OperationKindDictionary::build(seed.iter().copied());
        assert!(unreadable.is_empty());
        iaam_app::adapters::finam::FinamChannel::new(
            iaam_broker::finam::FinamClient::new(token, Arc::new(gateway)),
            source,
            dictionary,
            Arc::clone(&services.directory),
        )
    };

    let repeat = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &build_channel("1000", "2026-03-15T10:00:00Z"),
        iaam_app::sync::BrokerSyncRequest {
            broker_code: code.clone(),
            account,
            from,
            to,
        },
    )
    .await
    .unwrap();
    assert_eq!(repeat.duplicates, 2, "{repeat:?}");
    assert_eq!(repeat.set_aside, 0, "{repeat:?}");
    let existing: BTreeSet<EventId> = repeat
        .recorded
        .iter()
        .filter_map(|verdict| match verdict {
            Verdict::Duplicate { existing } => Some(*existing),
            _ => None,
        })
        .collect();
    assert_eq!(existing, [deposit_id, withdrawal_id].into_iter().collect());
    assert!(
        services
            .store
            .list_open_sync_refusals(owner, account, &source.inner().to_string(), from, to)
            .await
            .unwrap()
            .is_empty()
    );
    let after_repeat = load(&services, owner).await;
    assert!(
        !after_repeat
            .iter()
            .any(|event| matches!(event.kind, EventKind::ImportCoverageGap { .. }))
    );
    for id in [deposit_id, withdrawal_id] {
        let recorded = after_repeat.iter().find(|event| event.id == id).unwrap();
        assert_eq!(
            recorded.dates.trade.map(|d| d.0),
            Some(date!(2026 - 03 - 15))
        );
        assert_eq!(recorded.dates.cash_posted, None);
    }

    let changed = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &build_channel("1001", "2026-03-16T10:00:00Z"),
        iaam_app::sync::BrokerSyncRequest {
            broker_code: code,
            account,
            from,
            to,
        },
    )
    .await
    .unwrap();
    assert!(
        !changed.recorded.iter().any(|verdict| matches!(
            verdict,
            Verdict::Duplicate { existing }
                if *existing == deposit_id || *existing == withdrawal_id
        )),
        "{changed:?}"
    );
    assert_eq!(changed.set_aside, 2, "{changed:?}");
    assert_eq!(
        changed
            .recorded
            .iter()
            .filter(|verdict| matches!(
                verdict,
                Verdict::Quarantined { reason } if reason.contains("different content")
            ))
            .count(),
        2,
        "{changed:?}"
    );
    assert_eq!(
        services
            .store
            .list_open_sync_refusals(owner, account, &source.inner().to_string(), from, to)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn a_journal_row_moved_into_the_window_conflicts_with_its_later_recorded_date() {
    use iaam_core::event::allocation::BasisAllocation;
    use iaam_core::event::corporate_action::CorporateAction;
    use iaam_core::money::{Money, PerUnitAmount, Quantity};
    use iaam_ingest::{JournalFact, SubmittedJournalEvent};

    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let source = SourceId::new_random();
    let later = date!(2026 - 04 - 01);
    let services = services_with(later, |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    seed_custody(&services, owner, custody, "Test Custody").await;
    let broker = |day| {
        let mut broker = api(account, source, trade_without_custody(account, instrument));
        let parsed = broker.operations.as_mut().unwrap();
        parsed.accepted.clear();
        parsed.journal.push(SubmittedJournalEvent {
            account,
            fact: JournalFact::CorporateAction(CorporateAction::PartialRedemption {
                instrument,
                custody: Some(custody),
                quantity: Quantity(Dec::one()),
                principal_returned_per_unit: PerUnitAmount::new(Dec::one(), CurrencyCode::Rub),
                compensation: Money::new(PostedMinor::new(1_000), CurrencyCode::Rub),
                effective_date: day,
                record_date: None,
                grounds: None,
                basis_allocation: BasisAllocation::default(),
            }),
            cash_posted: None,
            idempotency_key: None,
            source_operation_id: Some("J-1".to_owned()),
        });
        broker
    };
    let from = date!(2026 - 03 - 01);
    let to = date!(2026 - 03 - 31);
    let principal = principal(owner);
    let first = sync_broker(&services, &principal, &broker(later), account, from, later)
        .await
        .unwrap();
    assert!(
        matches!(first.recorded.first(), Some(Verdict::Provisional { .. })),
        "{first:?}"
    );
    let result = sync_broker(&services, &principal, &broker(to), account, from, to)
        .await
        .unwrap();
    assert!(
        matches!(result.recorded.first(), Some(Verdict::Quarantined { reason }) if reason.contains("different content")),
        "{result:?}"
    );
    assert_eq!(result.set_aside, 1);
    let events = load(&services, owner).await;
    let actions = events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::CorporateAction { .. }))
        .collect::<Vec<_>>();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].dates.effective_date(), Some(later));
    assert_eq!(
        services
            .store
            .list_open_sync_refusals(owner, account, &source.inner().to_string(), from, to)
            .await
            .unwrap()
            .len(),
        1
    );
}

// --- iaam-fq7qb: both channels' day at 00:30 Moscow ------------------------

#[tokio::test]
async fn a_tinvest_portfolio_at_half_past_midnight_keeps_the_utc_day() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    // The instance's own clock is already the 4th in Moscow; the channel's
    // answer is dated the 3rd in UTC, which the queue must have asked for.
    let services = services_with(date!(2026 - 12 - 04), |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTSHARE");
    });
    services
        .store
        .record_broker_account_binding(
            owner,
            account,
            &broker_code(),
            "invented-account".to_owned(),
        )
        .await
        .expect("T-Invest binding");

    let time = WallTime::at(SystemTime::from(datetime!(2026-12-03 21:30 UTC)));
    let transport = CachedPortfolioTinvest {
        operations: r#"{"hasNext":false,"items":[]}"#.to_owned(),
        portfolio: format!(
            r#"{{"positions":[{{"instrumentType":"share","quantity":{{"units":"1","nano":0}},"positionUid":"aaaaaaaa-0000-0000-0000-000000000001","instrumentUid":"{instrument_uid}","blocked":false}}]}}"#,
            instrument_uid = instrument.inner(),
        ),
        portfolio_asked: Arc::new(AtomicUsize::new(0)),
    };
    let channel = tinkoff_channel_with_time(
        transport,
        SourceId::new_random(),
        Arc::clone(&time),
        &services,
    );

    let outcome = iaam_app::sync::sync_broker_scheduled(
        &services,
        owner,
        &channel,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: broker_code(),
            account,
            from: date!(2026 - 08 - 01),
            // The channel's day at 00:30 MSK on the 4th.
            to: date!(2026 - 12 - 03),
        },
    )
    .await
    .expect("the scheduled sync answers");

    // GetPortfolio attests no position-effective time, so its answer is an
    // observation and never a daily close (iaam-1rr51.3). What this test
    // protects stays: the answer is dated by the channel's own UTC day, not by
    // the instance clock that is already the 4th in Moscow.
    assert_eq!(
        outcome.assertions_withheld,
        Some(AssertionsWithheld::PortfolioObservationNotClosing {
            as_of: Some(date!(2026 - 12 - 03)),
        }),
        "the observation is dated by the channel's own day"
    );
    assert_eq!(outcome.assertions, 0, "{:?}", outcome.recorded);
}

struct MidnightFinam;

impl Transport for MidnightFinam {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let body = if request.path().ends_with("/v1/sessions") {
            r#"{"token":"invented-finam-session"}"#
        } else if request.path().contains("/trades") {
            r#"{"trades":[]}"#
        } else if request.path().contains("/transactions") {
            r#"{"transactions":[]}"#
        } else if request.path().contains("/v1/accounts/") {
            r#"{"cash":[{"units":"100","nanos":0,"currencyCode":"rub"}],"positions":[]}"#
        } else {
            panic!("unexpected Finam midnight request: {}", request.path());
        };
        Ok(HttpResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn a_finam_portfolio_at_half_past_midnight_keeps_the_utc_day() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let services = services_with(date!(2026 - 12 - 04), |store| {
        seed_account(store, owner, account, "Main");
    });
    let code = iaam_store::documents::BrokerCode::parse("finam").expect("Finam code");
    services
        .store
        .record_broker_account_binding(owner, account, &code, "invented-account".to_owned())
        .await
        .expect("Finam binding");

    let time = WallTime::at(SystemTime::from(datetime!(2026-12-03 21:30 UTC)));
    let gateway = Gateway::with_parts_for_database(
        MidnightFinam,
        BUDGETS,
        Arc::clone(&time) as Arc<dyn GatewayClock>,
        time as Arc<dyn Sleeper>,
        iaam_http::BrokerEgress::On,
        &broker_egress_database(),
    )
    .expect("gateway");
    let key = Key::from_bytes([5; 32]);
    let token = open(&key, &seal(&key, "invented-finam-token")).expect("token");
    let (_, seed) = seed_for("finam").expect("Finam dictionary");
    let (dictionary, unreadable) = OperationKindDictionary::build(seed.iter().copied());
    assert!(unreadable.is_empty());
    let channel = iaam_app::adapters::finam::FinamChannel::new(
        iaam_broker::finam::FinamClient::new(token, Arc::new(gateway)),
        SourceId::new_random(),
        dictionary,
        Arc::clone(&services.directory),
    );

    let outcome = iaam_app::sync::sync_broker_scheduled(
        &services,
        owner,
        &channel,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: code,
            account,
            from: date!(2026 - 08 - 01),
            to: date!(2026 - 12 - 03),
        },
    )
    .await
    .expect("the scheduled Finam sync answers");

    assert_eq!(
        outcome.assertions_withheld, None,
        "a fresh Finam snapshot of the channel's own day is the requested day"
    );
    assert_eq!(outcome.assertions, 1, "{:?}", outcome.recorded);
}

#[tokio::test]
async fn bond_none_to_explicit_zero_conflicts_while_share_matches_as_duplicate() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let bond = InstrumentId::new_random();
    let share = InstrumentId::new_random();
    let day = date!(2026 - 03 - 15);
    let from = date!(2026 - 03 - 01);
    let to = date!(2026 - 03 - 31);
    let services = services_with(to, |store| {
        seed_account(store, owner, account, "Main");
        for (instrument, kind, symbol) in [
            (bond, iaam_core::instrument::InstrumentKind::Bond, "BOND-Z"),
            (share, iaam_core::instrument::InstrumentKind::Share, "SHR-Z"),
        ] {
            store
                .upsert_instrument(&iaam_store::reference::InstrumentRecord {
                    id: instrument,
                    kind: Some(kind),
                    symbol: symbol.to_owned(),
                    title: symbol.to_owned(),
                    blocked_tca_flag: false,
                    currencies: iaam_core::instrument::CurrencyRoles::uniform(CurrencyCode::Rub),
                    lineage: None,
                    metadata: None,
                })
                .expect("seed instrument");
        }
    });
    let code = iaam_store::documents::BrokerCode::parse("finam").expect("Finam code");
    services
        .store
        .record_broker_account_binding(owner, account, &code, "invented-bond-account".to_owned())
        .await
        .unwrap();

    let trade_op = |instrument: InstrumentId, id: &str, accrued_interest_minor: Option<i64>| {
        SubmittedOperation {
            account,
            kind: OperationKind::Buy {
                instrument,
                custody: None,
                quantity: iaam_core::numeric::decimal::Dec::new(rust_decimal::Decimal::from(1)),
                gross_minor: 100_000,
                fee_minor: None,
                basis_fee: None,
                accrued_interest_minor,
                currency: CurrencyCode::Rub,
            },
            dates: iaam_ingest::operation::OperationDates {
                trade: Some(day),
                ..Default::default()
            },
            source_time: None,
            idempotency_key: Some(id.to_owned()),
            source_operation_id: Some(id.to_owned()),
            source_position_id: None,
            source_category: None,
            owner_category: None,
            source_code: None,
            source_kind: Some("BUY".to_owned()),
            description: None,
            counterparty: None,
        }
    };

    let normalization = iaam_ingest::operation::NormalizationContext {
        owner,
        source,
        parser_version: ParserVersion("finam-api/1".to_owned()),
    };
    let bond_legacy =
        iaam_ingest::operation::normalize(&trade_op(bond, "legacy-bond-1", None), &normalization)
            .expect("normalize legacy bond")
            .event;
    let share_legacy =
        iaam_ingest::operation::normalize(&trade_op(share, "legacy-share-1", None), &normalization)
            .expect("normalize legacy share")
            .event;
    let bond_event_id = bond_legacy.id;
    let share_event_id = share_legacy.id;
    services
        .store
        .append_events(vec![bond_legacy, share_legacy], IdentityScope::Source)
        .await
        .expect("seed legacy events");

    let broker = FakeBroker {
        same_day_rows_keep_their_order: false,
        accounts: vec!["invented-bond-account".to_owned()],
        requested_numbers: Mutex::new(Vec::new()),
        accounts_requests: AtomicUsize::new(0),
        moex_splits: false,
        source: SourceChannel {
            source,
            parser_version: ParserVersion("finam-api/1".to_owned()),
            document: None,
        },
        identity_scope: IdentityScope::Source,
        operations: Ok(ParsedOperations {
            has_out_of_interval_trade: false,
            report_backed_fills: Default::default(),
            fill_commission_orders: Vec::new(),
            journal: Vec::new(),
            pending_redemptions: Vec::new(),
            accepted: vec![
                trade_op(bond, "legacy-bond-1", Some(0)),
                trade_op(share, "legacy-share-1", Some(0)),
            ],
            quarantined: Vec::new(),
        }),
        portfolio: Ok(PortfolioSnapshot {
            as_of: PortfolioAsOf::Current,
            claims: Vec::new(),
            refused: Vec::new(),
            observed_on: None,
            positions: Vec::new(),
            observed_at: None,
            position_time: None,
        }),
    };

    let outcome = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &broker,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: code,
            account,
            from,
            to,
        },
    )
    .await
    .expect("sync succeeds");

    assert_eq!(outcome.duplicates, 1, "{outcome:?}");
    assert_eq!(outcome.set_aside, 1, "{outcome:?}");
    assert!(
        outcome
            .recorded
            .iter()
            .any(|verdict| matches!(verdict, Verdict::Duplicate { existing } if *existing == share_event_id)),
        "share None -> Some(0) should remain a duplicate: {outcome:?}"
    );
    assert!(
        outcome.recorded.iter().any(|verdict| matches!(
            verdict,
            Verdict::Quarantined { reason } if reason.contains("different content")
        )),
        "bond None -> Some(0) must surface as a conflict: {outcome:?}"
    );
    assert!(
        !outcome.recorded.iter().any(|verdict| matches!(
            verdict,
            Verdict::Duplicate { existing } if *existing == bond_event_id
        )),
        "bond None -> Some(0) must not be treated as a duplicate: {outcome:?}"
    );

    let open_refusals = services
        .store
        .list_open_sync_refusals(owner, account, &source.inner().to_string(), from, to)
        .await
        .expect("list open refusals");
    assert_eq!(open_refusals.len(), 1, "{open_refusals:?}");

    let events = load(&services, owner).await;
    let recorded_bond = events
        .iter()
        .find(|event| event.id == bond_event_id)
        .expect("original bond event remains in journal");
    match &recorded_bond.kind {
        EventKind::Trade {
            accrued_interest, ..
        } => assert_eq!(
            *accrued_interest, None,
            "journal must keep original None until operator records correction"
        ),
        other => panic!("expected trade, got {other:?}"),
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| event.provenance.source_operation_id() == Some("legacy-bond-1"))
            .count(),
        1,
        "conflict must not append a second bond event"
    );
    let recorded_share = events
        .iter()
        .find(|event| event.id == share_event_id)
        .expect("original share event remains in journal");
    match &recorded_share.kind {
        EventKind::Trade {
            accrued_interest, ..
        } => assert_eq!(*accrued_interest, None),
        other => panic!("expected trade, got {other:?}"),
    }
}

#[tokio::test]
async fn bond_explicit_zero_repeat_with_legacy_hash_remains_duplicate() {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let source = SourceId::new_random();
    let bond = InstrumentId::new_random();
    let day = date!(2026 - 03 - 15);
    let from = date!(2026 - 03 - 01);
    let to = date!(2026 - 03 - 31);
    let services = services_with(to, |store| {
        seed_account(store, owner, account, "Main");
        store
            .upsert_instrument(&iaam_store::reference::InstrumentRecord {
                id: bond,
                kind: Some(iaam_core::instrument::InstrumentKind::Bond),
                symbol: "BOND-Z0".to_owned(),
                title: "BOND-Z0".to_owned(),
                blocked_tca_flag: false,
                currencies: iaam_core::instrument::CurrencyRoles::uniform(CurrencyCode::Rub),
                lineage: None,
                metadata: None,
            })
            .expect("seed instrument");
    });
    let code = iaam_store::documents::BrokerCode::parse("finam").expect("Finam code");
    services
        .store
        .record_broker_account_binding(owner, account, &code, "invented-bond-zero".to_owned())
        .await
        .unwrap();

    let op = SubmittedOperation {
        account,
        kind: OperationKind::Buy {
            instrument: bond,
            custody: None,
            quantity: iaam_core::numeric::decimal::Dec::new(rust_decimal::Decimal::from(1)),
            gross_minor: 100_000,
            fee_minor: None,
            basis_fee: None,
            accrued_interest_minor: Some(0),
            currency: CurrencyCode::Rub,
        },
        dates: iaam_ingest::operation::OperationDates {
            trade: Some(day),
            ..Default::default()
        },
        source_time: None,
        idempotency_key: Some("bond-zero-legacy-hash".to_owned()),
        source_operation_id: Some("bond-zero-legacy-hash".to_owned()),
        source_position_id: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        source_kind: Some("BUY".to_owned()),
        description: None,
        counterparty: None,
    };
    let normalization = iaam_ingest::operation::NormalizationContext {
        owner,
        source,
        parser_version: ParserVersion("finam-api/1".to_owned()),
    };
    let mut legacy = iaam_ingest::operation::normalize(&op, &normalization)
        .expect("normalize bond")
        .event;
    let legacy_hash =
        iaam_core::event::provenance::RawHash::parse(&"1".repeat(64)).expect("legacy hash");
    legacy.provenance = legacy.provenance.with_raw_hash(legacy_hash);
    let legacy_id = legacy.id;
    services
        .store
        .append_events(vec![legacy], IdentityScope::Source)
        .await
        .expect("seed legacy bond event");

    let broker = FakeBroker {
        same_day_rows_keep_their_order: false,
        accounts: vec!["invented-bond-zero".to_owned()],
        requested_numbers: Mutex::new(Vec::new()),
        accounts_requests: AtomicUsize::new(0),
        moex_splits: false,
        source: SourceChannel {
            source,
            parser_version: ParserVersion("finam-api/1".to_owned()),
            document: None,
        },
        identity_scope: IdentityScope::Source,
        operations: Ok(ParsedOperations {
            has_out_of_interval_trade: false,
            report_backed_fills: Default::default(),
            fill_commission_orders: Vec::new(),
            journal: Vec::new(),
            pending_redemptions: Vec::new(),
            accepted: vec![op],
            quarantined: Vec::new(),
        }),
        portfolio: Ok(PortfolioSnapshot {
            as_of: PortfolioAsOf::Current,
            claims: Vec::new(),
            refused: Vec::new(),
            observed_on: None,
            positions: Vec::new(),
            observed_at: None,
            position_time: None,
        }),
    };

    let outcome = iaam_app::sync::sync_broker(
        &services,
        &principal(owner),
        &broker,
        iaam_app::sync::BrokerSyncRequest {
            broker_code: code,
            account,
            from,
            to,
        },
    )
    .await
    .expect("sync succeeds");

    assert_eq!(outcome.duplicates, 1, "{outcome:?}");
    assert_eq!(outcome.set_aside, 0, "{outcome:?}");
    assert!(matches!(
        outcome.recorded.as_slice(),
        [Verdict::Duplicate { existing }] if *existing == legacy_id
    ));
}

#[tokio::test]
async fn resync_repairs_missing_cash_posted_on_direct_partial_redemption_once() {
    use iaam_core::dates::CashPostedDate;
    use iaam_core::event::allocation::BasisAllocation;
    use iaam_core::event::corporate_action::CorporateAction;
    use iaam_core::event::correction::resolve_supersession;
    use iaam_core::money::{Money, PerUnitAmount, Quantity};
    use iaam_core::projection::income::{IncomeGap, IncomeLedger};
    use iaam_core::projection::lots::LotKey;
    use iaam_ingest::{JournalFact, SubmittedJournalEvent};

    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let source = SourceId::new_random();
    let day = date!(2026 - 03 - 15);
    let posted = date!(2026 - 03 - 16);
    let services = services_with(posted, |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTBOND");
    });
    seed_custody(&services, owner, custody, "Test Custody").await;
    let broker = |cash_posted| {
        let mut broker = api(account, source, trade_without_custody(account, instrument));
        let parsed = broker.operations.as_mut().unwrap();
        parsed.accepted.clear();
        parsed.journal.push(SubmittedJournalEvent {
            account,
            fact: JournalFact::CorporateAction(CorporateAction::PartialRedemption {
                instrument,
                custody: Some(custody),
                quantity: Quantity(Dec::one()),
                principal_returned_per_unit: PerUnitAmount::new(Dec::one(), CurrencyCode::Rub),
                compensation: Money::new(PostedMinor::new(1_000), CurrencyCode::Rub),
                effective_date: day,
                record_date: None,
                grounds: None,
                basis_allocation: BasisAllocation::default(),
            }),
            cash_posted,
            idempotency_key: None,
            source_operation_id: Some("amort-repair-1".to_owned()),
        });
        broker
    };
    let fold_income = |events: &[iaam_core::event::Event]| {
        let relations = events
            .iter()
            .map(|event| (event.id, event.relation))
            .collect::<Vec<_>>();
        let supersession = resolve_supersession(&relations).expect("supersession resolves");
        let mut ledger = IncomeLedger::default();
        for event in events {
            if !matches!(event.relation, iaam_core::event::Relation::Reversal { .. })
                && supersession.superseded_by(event.id).is_none()
            {
                ledger.apply(event).expect("income applies");
            }
        }
        ledger
    };
    let key = LotKey {
        account,
        instrument,
    };
    let principal = principal(owner);

    sync_broker(&services, &principal, &broker(None), account, day, posted)
        .await
        .expect("initial sync succeeds");
    let before = load(&services, owner).await;
    let before_actions = before
        .iter()
        .filter(|event| matches!(event.kind, EventKind::CorporateAction { .. }))
        .count();
    assert_eq!(before_actions, 1);
    let ledger_before = fold_income(&before);
    assert_eq!(ledger_before.gap(&key), Some(IncomeGap::PaymentDateUnknown));
    assert!(ledger_before.postings(&key).is_empty());

    sync_broker(
        &services,
        &principal,
        &broker(Some(posted)),
        account,
        day,
        posted,
    )
    .await
    .expect("repair re-sync succeeds");
    let after = load(&services, owner).await;
    assert_eq!(
        after.len(),
        before.len() + 1,
        "expected original + single replacement"
    );
    let standing = after
        .iter()
        .find(|event| {
            matches!(
                event.relation,
                iaam_core::event::Relation::Replacement { .. }
            )
        })
        .expect("replacement event exists");
    assert_eq!(standing.dates.cash_posted, Some(CashPostedDate(posted)));
    let ledger_after = fold_income(&after);
    assert_eq!(ledger_after.gap(&key), None);
    let postings = ledger_after.postings(&key);
    assert_eq!(postings.len(), 1, "amount must be counted exactly once");
    assert_eq!(postings[0].date, posted);
    assert_eq!(postings[0].amount.amount().raw(), 1_000);

    sync_broker(
        &services,
        &principal,
        &broker(Some(posted)),
        account,
        day,
        posted,
    )
    .await
    .expect("third sync succeeds");
    let third = load(&services, owner).await;
    assert_eq!(
        third.len(),
        after.len(),
        "repair must be idempotent on third sync"
    );
}

#[tokio::test]
async fn resync_repairs_missing_cash_posted_on_pending_redemption_once() {
    use iaam_app::ports::PendingFullRedemption;
    use iaam_core::dates::CashPostedDate;
    use iaam_core::event::correction::resolve_supersession;
    use iaam_core::money::Money;
    use iaam_core::projection::income::{IncomeGap, IncomeLedger};
    use iaam_core::projection::lots::LotKey;

    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let source = SourceId::new_random();
    let buy_day = date!(2026 - 03 - 01);
    let day = date!(2026 - 03 - 15);
    let posted = date!(2026 - 03 - 16);
    let services = services_with(posted, |store| {
        seed_account(store, owner, account, "Main");
        seed_instrument(store, instrument, "TESTBOND2");
    });
    let mut buy = trade_without_custody(account, instrument);
    buy.dates = OperationDates {
        trade: Some(buy_day),
        settled: Some(buy_day),
        cash_posted: Some(buy_day),
        paid: None,
    };
    let broker = |cash_posted| {
        let mut broker = api(account, source, buy.clone());
        let parsed = broker.operations.as_mut().unwrap();
        parsed.pending_redemptions.push(PendingFullRedemption {
            blocked_tca_flag: false,
            withdrawn_quantity: None,
            withdrawal_operation_id: None,
            withdrawal_date: None,
            account,
            instrument,
            compensation: Money::new(PostedMinor::new(20_000), CurrencyCode::Rub),
            effective_date: day,
            cash_posted,
            idempotency_key: "pending-repair-1".to_owned(),
            source_operation_id: "pending-repair-1".to_owned(),
            raw: r#"{"id":"pending-repair-1"}"#.to_owned(),
        });
        broker
    };
    let fold_income = |events: &[iaam_core::event::Event]| {
        let relations = events
            .iter()
            .map(|event| (event.id, event.relation))
            .collect::<Vec<_>>();
        let supersession = resolve_supersession(&relations).expect("supersession resolves");
        let mut ledger = IncomeLedger::default();
        for event in events {
            if !matches!(event.relation, iaam_core::event::Relation::Reversal { .. })
                && supersession.superseded_by(event.id).is_none()
            {
                ledger.apply(event).expect("income applies");
            }
        }
        ledger
    };
    let key = LotKey {
        account,
        instrument,
    };
    let principal = principal(owner);

    sync_broker(
        &services,
        &principal,
        &broker(None),
        account,
        buy_day,
        posted,
    )
    .await
    .expect("initial sync succeeds");
    let before = load(&services, owner).await;
    let ledger_before = fold_income(&before);
    assert_eq!(ledger_before.gap(&key), Some(IncomeGap::PaymentDateUnknown));
    assert!(ledger_before.postings(&key).is_empty());

    sync_broker(
        &services,
        &principal,
        &broker(Some(posted)),
        account,
        buy_day,
        posted,
    )
    .await
    .expect("repair re-sync succeeds");
    let after = load(&services, owner).await;
    let replacements = after
        .iter()
        .filter(|event| {
            matches!(
                event.relation,
                iaam_core::event::Relation::Replacement { .. }
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(replacements.len(), 1);
    assert_eq!(
        replacements[0].dates.cash_posted,
        Some(CashPostedDate(posted))
    );
    let ledger_after = fold_income(&after);
    assert_eq!(ledger_after.gap(&key), None);
    let postings = ledger_after.postings(&key);
    assert_eq!(postings.len(), 1, "amount must be counted exactly once");
    assert_eq!(postings[0].date, posted);
    assert_eq!(postings[0].amount.amount().raw(), 20_000);

    sync_broker(
        &services,
        &principal,
        &broker(Some(posted)),
        account,
        buy_day,
        posted,
    )
    .await
    .expect("third sync succeeds");
    let third = load(&services, owner).await;
    assert_eq!(
        third.len(),
        after.len(),
        "repair must be idempotent on third sync"
    );
}
