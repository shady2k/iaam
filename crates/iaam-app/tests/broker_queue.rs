//! The daily queue's broker half: off by default, targets only bound accounts
//! whose access is active, one pass per Moscow day, and one traversal when a
//! manual sync holds the account.
//!
//! The broker is a fake port and the store is in memory, so nothing here
//! sleeps past a notified hand-off, reaches the network or needs a real
//! instance.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::jobs::{
    BrokerTargetStatus, MarketPlan, MarketSchedule, MarketScheduler, MarketSeries,
    default_queue_time,
};
use iaam_app::ports::{
    AccountView, BrokerChannel, BrokerChannelFactory, BrokerEnvironment, BrokerError,
    BrokerRequestContext, Clock, OutboundHttp, OutboundResponse, ParsedOperations, PortfolioAsOf,
    PortfolioSnapshot, Principal, Scope,
};
use iaam_broker::credentials::Key;
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{AccountId, InstrumentId, OwnerId, SourceId};
use iaam_core::instrument::{CurrencyRoles, InstrumentKind};
use iaam_core::money::CurrencyCode;
use iaam_core::numeric::decimal::Dec;
use iaam_core::reconciliation::evidence::SourceChannel;
use iaam_http::Destination;
use iaam_http::{GatewayError, HttpRequest, HttpResponse, Outbound};
use iaam_ingest::SubmittedOperation;
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::operation::{OperationDates, OperationKind};
use iaam_store::SqliteStore;
use iaam_store::documents::BrokerCode;
use time::macros::date;
use time::{Date, OffsetDateTime, Time};

/// The instance's clock, held by the test so it can be moved across the UTC
/// midnight a pass may cross: `Clock::today` is the channel's own calendar.
struct FixedClock(Mutex<Date>);

impl FixedClock {
    fn at(day: Date) -> Self {
        Self(Mutex::new(day))
    }

    /// The channel's day moves on: the queue reads it at each target's launch.
    fn set(&self, day: Date) {
        *self.0.lock().expect("clock") = day;
    }
}

impl Clock for FixedClock {
    fn today(&self) -> Date {
        *self.0.lock().expect("clock")
    }
}

/// The adapter needs a gateway; the queue tests never send through it.
struct SilentGateway;

impl Outbound for SilentGateway {
    fn send<'a>(
        &'a self,
        _request: &'a HttpRequest,
        _deadline: Option<std::time::Instant>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<HttpResponse, GatewayError>> + Send + 'a>>
    {
        Box::pin(async { Err(GatewayError::BrokerEgressOff) })
    }

    fn diagnostic_allowed<'a>(
        &'a self,
        _destination: Destination,
        _path: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async { false })
    }
}

/// What a test runs at each traversal's start, with that traversal's ordinal.
type CallHook = Arc<dyn Fn(usize) + Send + Sync>;

/// A broker that counts its traversal and can hold it open, fail its first
/// call, or report an operation outside the requested interval.
struct TestBroker {
    source: SourceChannel,
    calls: AtomicUsize,
    /// Holds the first traversal open, so a manual run can occupy the account
    /// while the queue ticks; later traversals answer immediately.
    hold: AtomicBool,
    fail_first: AtomicBool,
    /// The broker numbers whose traversal is refused on every call.
    fail_accounts: Mutex<BTreeSet<String>>,
    /// The broker numbers whose traversal meets a rate limit: the pause the
    /// gateway hands back as a wait, which a channel reports as
    /// [`BrokerError::Unreachable`] with the moment it may ask again.
    limited_accounts: Mutex<BTreeSet<String>>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    accounts: Mutex<Vec<String>>,
    /// The range each traversal was asked for, in launch order.
    ranges: Mutex<Vec<(Date, Date)>>,
    /// Runs at each traversal's start with its ordinal: a test that needs the
    /// channel's day to move between two targets moves the clock here.
    on_call: Mutex<Option<CallHook>>,
    calls_by_account: Mutex<BTreeMap<String, usize>>,
    operations: Mutex<Vec<SubmittedOperation>>,
}

impl TestBroker {
    fn new() -> Self {
        Self {
            source: SourceChannel {
                source: SourceId::new_random(),
                parser_version: ParserVersion("queue-api/1".to_owned()),
                document: None,
            },
            calls: AtomicUsize::new(0),
            hold: AtomicBool::new(false),
            fail_first: AtomicBool::new(false),
            fail_accounts: Mutex::new(BTreeSet::new()),
            limited_accounts: Mutex::new(BTreeSet::new()),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            accounts: Mutex::new(Vec::new()),
            ranges: Mutex::new(Vec::new()),
            on_call: Mutex::new(None),
            calls_by_account: Mutex::new(BTreeMap::new()),
            operations: Mutex::new(Vec::new()),
        }
    }

    fn at_each_call(&self, hook: CallHook) {
        *self
            .on_call
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(hook);
    }

    fn answer_with(&self, operation: SubmittedOperation) {
        self.operations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(operation);
    }

    fn holding() -> Self {
        let broker = Self::new();
        broker.hold.store(true, Ordering::SeqCst);
        broker
    }

    fn failing_for(&self, broker_account: &str) {
        self.fail_accounts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(broker_account.to_owned());
    }

    fn rate_limited_for(&self, broker_account: &str) {
        self.limited_accounts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(broker_account.to_owned());
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn calls_for(&self, broker_account: &str) -> usize {
        self.calls_by_account
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(broker_account)
            .copied()
            .unwrap_or(0)
    }

    fn ranges(&self) -> Vec<(Date, Date)> {
        self.ranges
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn release(&self) {
        self.release.notify_waiters();
    }

    async fn wait_entered(&self) {
        self.entered.notified().await;
    }

    fn empty() -> ParsedOperations {
        ParsedOperations {
            has_out_of_interval_trade: false,
            report_backed_fills: Default::default(),
            fill_commission_orders: Default::default(),
            accepted: Vec::new(),
            journal: Vec::new(),
            pending_redemptions: Vec::new(),
            quarantined: Vec::new(),
        }
    }

    fn empty_portfolio() -> PortfolioSnapshot {
        PortfolioSnapshot {
            as_of: PortfolioAsOf::Requested,
            claims: Vec::new(),
            refused: Vec::new(),
            positions: Vec::new(),
            observed_at: None,
            observed_on: None,
            position_time: None,
        }
    }
}

#[async_trait]
impl BrokerChannel for TestBroker {
    async fn fetch_accounts(
        &self,
        _context: BrokerRequestContext<'_>,
    ) -> Result<Vec<iaam_app::ports::BrokerAccountDescription>, BrokerError> {
        Ok(vec![iaam_app::ports::BrokerAccountDescription {
            broker_account: "invented-account".to_owned(),
            ..Default::default()
        }])
    }

    async fn fetch_operations(
        &self,
        _account: AccountId,
        broker_account: &str,
        from: Date,
        to: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<ParsedOperations, BrokerError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let hook = self
            .on_call
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(call);
        }
        self.accounts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(broker_account.to_owned());
        self.ranges
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((from, to));
        *self
            .calls_by_account
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(broker_account.to_owned())
            .or_insert(0) += 1;
        if self.fail_first.load(Ordering::SeqCst) && call == 1 {
            return Err(BrokerError::Refused {
                broker: self.source.source.inner().to_string(),
                detail: "invented refusal".to_owned(),
            });
        }
        if self
            .limited_accounts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(broker_account)
        {
            // What a channel answers when the gateway paused the broker after a
            // limit: a typed wait, never a half-read range.
            return Err(BrokerError::Unreachable {
                broker: self.source.source.inner().to_string(),
                detail: "invented rate limit".to_owned(),
                retry_after: Some(Duration::from_secs(600)),
            });
        }
        if self
            .fail_accounts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(broker_account)
        {
            return Err(BrokerError::Refused {
                broker: self.source.source.inner().to_string(),
                detail: "invented account refusal".to_owned(),
            });
        }
        if self.hold.load(Ordering::SeqCst) && call == 1 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(ParsedOperations {
            accepted: self
                .operations
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
            ..Self::empty()
        })
    }

    async fn fetch_portfolio(
        &self,
        _account: AccountId,
        _broker_account: &str,
        _at: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<PortfolioSnapshot, BrokerError> {
        Ok(Self::empty_portfolio())
    }

    fn channel(&self) -> SourceChannel {
        self.source.clone()
    }

    fn identity_scope(&self) -> IdentityScope {
        IdentityScope::Account
    }
}

struct TestFactory {
    broker: Arc<TestBroker>,
    opened: Mutex<Vec<String>>,
}

impl TestFactory {
    fn new(broker: Arc<TestBroker>) -> Self {
        Self {
            broker,
            opened: Mutex::new(Vec::new()),
        }
    }

    fn opened(&self) -> Vec<String> {
        self.opened
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

#[async_trait]
impl BrokerChannelFactory for TestFactory {
    async fn open(
        self: Arc<Self>,
        _owner: OwnerId,
        broker: &str,
    ) -> Result<Arc<dyn BrokerChannel>, AppError> {
        self.opened
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(broker.to_owned());
        Ok(self.broker.clone())
    }
}

fn broker_code(name: &str) -> BrokerCode {
    BrokerCode::parse(name).expect("invented broker code")
}

async fn nameless_instance(
    today: Date,
    broker: Arc<TestBroker>,
) -> (
    Arc<iaam_app::AppServices>,
    Arc<TestFactory>,
    Arc<FixedClock>,
) {
    let adapter = Arc::new(SqliteAdapter::with_broker_key(
        SqliteStore::open_in_memory().expect("application database"),
        Some(Key::from_bytes([7; 32])),
        Arc::new(SilentGateway),
    ));
    let clock = Arc::new(FixedClock::at(today));
    let mut services = iaam_app::AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        clock.clone(),
    );
    let factory = Arc::new(TestFactory::new(broker));
    services.channels = factory.clone();
    (Arc::new(services), factory, clock)
}

async fn instance(
    today: Date,
    broker: Arc<TestBroker>,
) -> (
    Arc<iaam_app::AppServices>,
    Arc<TestFactory>,
    OwnerId,
    Arc<FixedClock>,
) {
    let (services, factory, clock) = nameless_instance(today, broker).await;
    let owner = claim_owner(&services).await;
    (services, factory, owner, clock)
}

/// The one owner claims his token: before this, the queue has nobody to follow.
async fn claim_owner(services: &iaam_app::AppServices) -> OwnerId {
    services
        .tokens
        .claim_owner("owner".to_owned())
        .await
        .expect("one owner");
    match services.tokens.sole_owner().await.expect("owner") {
        iaam_app::ports::SoleOwner::Single(owner) => owner,
        other => panic!("one owner expected: {other:?}"),
    }
}

async fn account(services: &iaam_app::AppServices, owner: OwnerId, title: &str) -> AccountId {
    let id = AccountId::new_random();
    services
        .store
        .upsert_account(
            owner,
            AccountView {
                id,
                title: title.to_owned(),
                institution: None,
            },
        )
        .await
        .expect("account");
    id
}

async fn bind(services: &iaam_app::AppServices, owner: OwnerId, account: AccountId, broker: &str) {
    services
        .store
        .record_broker_account_binding(
            owner,
            account,
            &broker_code(broker),
            account.inner().to_string(),
        )
        .await
        .expect("binding");
}

async fn allow(services: &iaam_app::AppServices, owner: OwnerId, broker: &str) -> uuid::Uuid {
    services
        .broker
        .add_access(
            owner,
            broker.to_owned(),
            BrokerEnvironment::Prod,
            zeroize::Zeroizing::new("invented-token".to_owned()),
        )
        .await
        .expect("access")
        .id
}

fn plan(from: Date) -> MarketPlan {
    MarketPlan::new(
        Vec::new(),
        MarketSchedule::default().at(default_queue_time()),
    )
    .with_broker_sync(from)
}

/// 19:05 Moscow time, the queue's default slot.
fn slot(day: Date) -> OffsetDateTime {
    moscow(day, 19, 5)
}

/// A moment on the Moscow clock.
fn moscow(day: Date, hour: u8, minute: u8) -> OffsetDateTime {
    OffsetDateTime::new_in_offset(
        day,
        Time::from_hms(hour, minute, 0).expect("valid time"),
        time::UtcOffset::from_hms(3, 0, 0).expect("Moscow is three hours ahead of UTC"),
    )
}

/// One invented cash deposit, so a traversal has a real row to date.
fn deposit(account: AccountId, day: Date, id: &str) -> SubmittedOperation {
    SubmittedOperation {
        account,
        kind: OperationKind::Deposit {
            amount_minor: 1_000,
            currency: CurrencyCode::Rub,
        },
        dates: OperationDates {
            trade: Some(day),
            settled: None,
            cash_posted: Some(day),
            paid: None,
        },
        source_time: None,
        idempotency_key: None,
        source_operation_id: Some(id.to_owned()),
        source_position_id: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        source_kind: None,
        description: None,
        counterparty: None,
    }
}

#[tokio::test]
async fn an_instance_without_a_broker_start_opens_no_broker() {
    let broker = Arc::new(TestBroker::new());
    let (services, factory, owner, _clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(MarketPlan::off());

    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;

    assert!(tick.is_empty(), "{tick:?}");
    assert_eq!(broker.calls(), 0);
    assert!(factory.opened().is_empty(), "no channel was opened");
}

/// The CBR's daily sheet, as the source sends it, and the hash it arrived
/// with. A market-only pass needs a real answer so the failure it reports is
/// the broker one under test and not a source of the market half's own.
const DAILY_SHEET: &[u8] = include_bytes!("../../../tests/fixtures/market/cbr-xml-daily.xml");
const RAW_HASH: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

/// Counts the market reads it answers; the broker half of this test never
/// reaches it.
struct DailySheetSource {
    calls: AtomicUsize,
}

#[async_trait]
impl OutboundHttp for DailySheetSource {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        if request.url().contains("/scripts/xml_metall.asp") {
            return Ok(OutboundResponse { status: 200, body: b"<Metall><Record Date=\"26.08.2026\" Code=\"1\"><Buy>5000,00</Buy><Sell>5000,00</Sell></Record></Metall>".to_vec(), raw_hash: RAW_HASH.to_owned() });
        }
        assert!(
            request.url().contains("/scripts/XML_daily.asp"),
            "the market plan asked for {}",
            request.url()
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(OutboundResponse {
            status: 200,
            body: DAILY_SHEET.to_vec(),
            raw_hash: RAW_HASH.to_owned(),
        })
    }
}

#[derive(Clone, Default)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("log buffer").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A market-only plan reads no broker bindings, even where the owner has a
/// bound account with active access: the broker half is not enabled, so the
/// store must not be asked for targets it would only discard. A binding
/// corrupted so that any read must fail makes the difference observable as
/// the warning `slot_plan` writes on a read fault.
#[tokio::test]
async fn a_market_only_plan_reads_no_broker_bindings() {
    let broker = Arc::new(TestBroker::new());
    let directory = std::env::temp_dir().join(format!(
        "iaam-broker-queue-market-only-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir(&directory).expect("database directory");
    let path = directory.join("iaam.sqlite");
    let adapter = Arc::new(SqliteAdapter::with_broker_key(
        SqliteStore::open(&path).expect("application database"),
        Some(Key::from_bytes([7; 32])),
        Arc::new(SilentGateway),
    ));
    let mut services = iaam_app::AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock::at(date!(2026 - 08 - 26))),
    );
    let factory = Arc::new(TestFactory::new(broker.clone()));
    services.channels = factory.clone();
    let source = Arc::new(DailySheetSource {
        calls: AtomicUsize::new(0),
    });
    services.http = source.clone();
    services
        .tokens
        .claim_owner("owner".to_owned())
        .await
        .expect("one owner");
    let owner = match services.tokens.sole_owner().await.expect("owner") {
        iaam_app::ports::SoleOwner::Single(owner) => owner,
        other => panic!("one owner expected: {other:?}"),
    };
    let services = Arc::new(services);
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    // Corrupt both halves of the target query's join: a read now returns a
    // row whose broker code cannot be parsed. The row is set aside and counted
    // rather than answering for the other rows, and this market-only plan
    // reads no binding at all.
    let mut store = SqliteStore::open(&path).expect("second connection");
    for statement in [
        "UPDATE broker_access SET broker = ''",
        "UPDATE broker_account_bindings SET broker = ''",
    ] {
        store
            .connection_mut()
            .execute(statement, [])
            .expect("corrupt the broker rows");
    }
    drop(store);

    let read = services
        .store
        .broker_sync_targets(owner)
        .await
        .expect("a corrupted row must not fail the whole read");
    assert_eq!(read.unreadable, 1, "the corrupted binding is counted");
    assert!(read.targets.is_empty(), "{read:?}");

    let writer = LogWriter::default();
    let captured = writer.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(MarketPlan::new(
        vec![MarketSeries::CbrDaily],
        MarketSchedule::default().at(default_queue_time()),
    ));
    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    drop(_guard);

    assert!(
        source.calls.load(Ordering::SeqCst) > 0,
        "the market half did not run: {tick:?}"
    );
    assert!(tick.broker.is_empty(), "{tick:?}");
    assert_eq!(broker.calls(), 0);
    assert!(factory.opened().is_empty(), "no broker channel was opened");
    let log = String::from_utf8(captured.0.lock().expect("log buffer").clone())
        .expect("UTF-8 tracing output");
    assert!(
        !log.contains("broker queue: stored bindings set aside"),
        "a market-only pass read the broker bindings:\n{log}"
    );
}

#[tokio::test]
async fn a_bound_account_with_disabled_access_is_not_a_target() {
    let broker = Arc::new(TestBroker::new());
    let (services, factory, owner, _clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let live = account(&services, owner, "Live").await;
    bind(&services, owner, live, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let disabled = account(&services, owner, "Disabled").await;
    bind(&services, owner, disabled, "finam").await;
    let access = allow(&services, owner, "finam").await;
    services
        .broker
        .revoke_access(owner, access)
        .await
        .expect("revoke");

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;

    assert_eq!(tick.broker.len(), 1, "{tick:?}");
    assert_eq!(tick.broker[0].account, live);
    assert_eq!(factory.opened(), vec!["tinkoff".to_owned()]);
    assert_eq!(broker.calls(), 1);
}

#[tokio::test]
async fn one_pass_a_day_reads_the_configured_range_again() {
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, owner, clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let first = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(first.broker.len(), 1, "{first:?}");
    assert_eq!(first.broker[0].status, BrokerTargetStatus::Success);
    assert_eq!(first.broker[0].from, date!(2026 - 08 - 01));
    assert_eq!(first.broker[0].to, date!(2026 - 08 - 26));
    assert_eq!(broker.calls(), 1);

    let again = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert!(again.is_empty(), "{again:?}");
    assert_eq!(
        broker.calls(),
        1,
        "a second tick the same day sends nothing"
    );

    // The channel's day is what the queue reads at each target's launch, so
    // the test moves the clock with the slot; `to` follows the clock.
    clock.set(date!(2026 - 08 - 27));
    let tomorrow = scheduler.tick_report(slot(date!(2026 - 08 - 27))).await;
    assert_eq!(tomorrow.broker.len(), 1, "{tomorrow:?}");
    assert_eq!(tomorrow.broker[0].to, date!(2026 - 08 - 27));
    assert_eq!(broker.calls(), 2);
}

#[tokio::test]
async fn a_manual_run_and_the_scheduled_pass_make_one_traversal() {
    let broker = Arc::new(TestBroker::holding());
    let (services, _factory, owner, _clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let manual_services = services.clone();
    let principal = Principal {
        token_id: uuid::Uuid::new_v4(),
        owner,
        scope: Scope::Owner,
    };
    let manual_broker = broker.clone();
    let manual = tokio::spawn(async move {
        iaam_app::sync::sync_broker(
            &manual_services,
            &principal,
            manual_broker.as_ref(),
            iaam_app::sync::BrokerSyncRequest {
                broker_code: broker_code("tinkoff"),
                account,
                from: date!(2026 - 08 - 01),
                to: date!(2026 - 08 - 26),
            },
        )
        .await
    });
    broker.wait_entered().await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));
    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;

    assert_eq!(tick.broker.len(), 1, "{tick:?}");
    assert_eq!(tick.broker[0].status, BrokerTargetStatus::Skipped);
    assert_eq!(tick.broker[0].reason_code, Some("sync_in_progress"));
    assert_eq!(
        broker.calls(),
        1,
        "the scheduled pass sent a request while the manual run held the account"
    );

    broker.release();
    manual.await.expect("manual task").expect("manual sync");

    // The slot was left open for the account the manual run held. The next
    // tick sends that target and nothing else, and the slot then settles.
    let retry = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(retry.broker.len(), 1, "{retry:?}");
    assert_eq!(retry.broker[0].status, BrokerTargetStatus::Success);
    assert_eq!(broker.calls(), 2, "only the waiting account was sent");
    assert_eq!(
        broker.ranges(),
        vec![
            (date!(2026 - 08 - 01), date!(2026 - 08 - 26)),
            (date!(2026 - 08 - 01), date!(2026 - 08 - 26)),
        ]
    );

    let settled = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert!(settled.is_empty(), "{settled:?}");
    assert_eq!(broker.calls(), 2);
}

#[tokio::test]
async fn an_operation_outside_the_range_is_reported_as_partial() {
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, owner, _clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;
    // A real row dated before the configured start, not a ready-made flag:
    // the scenario has to read the row's own date and withhold coverage.
    broker.answer_with(SubmittedOperation {
        account,
        kind: OperationKind::Deposit {
            amount_minor: 1_000,
            currency: CurrencyCode::Rub,
        },
        dates: OperationDates {
            trade: Some(date!(2026 - 07 - 31)),
            settled: None,
            cash_posted: Some(date!(2026 - 07 - 31)),
            paid: None,
        },
        source_time: None,
        idempotency_key: None,
        source_operation_id: Some("invented-before-the-range".to_owned()),
        source_position_id: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        source_kind: None,
        description: None,
        counterparty: None,
    });

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;

    assert_eq!(tick.broker.len(), 1, "{tick:?}");
    assert_eq!(tick.broker[0].status, BrokerTargetStatus::Partial);
    assert_eq!(tick.broker[0].reason_code, Some("out_of_interval_trade"));
    assert_eq!(
        broker.ranges(),
        vec![(date!(2026 - 08 - 01), date!(2026 - 08 - 26))],
        "the transport was asked for exactly the configured range"
    );
}

#[tokio::test]
async fn one_target_failing_does_not_stop_the_next() {
    let broker = Arc::new(TestBroker::new());
    broker.fail_first.store(true, Ordering::SeqCst);
    let (services, _factory, owner, _clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let first = account(&services, owner, "First").await;
    let second = account(&services, owner, "Second").await;
    bind(&services, owner, first, "tinkoff").await;
    bind(&services, owner, second, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;

    assert_eq!(tick.broker.len(), 2, "{tick:?}");
    assert_eq!(
        tick.broker
            .iter()
            .filter(|result| result.status == BrokerTargetStatus::Failure)
            .count(),
        1,
        "{tick:?}"
    );
    assert_eq!(
        tick.broker
            .iter()
            .filter(|result| result.status == BrokerTargetStatus::Success)
            .count(),
        1,
        "{tick:?}"
    );
    assert_eq!(broker.calls(), 2);
}

/// A broker limit is reported, not swallowed: the target whose sync the pause
/// stopped is a `failure` with the channel's own code, the other targets of the
/// pass still run, and the paused one is not knocked on again in the same slot.
#[tokio::test]
async fn a_rate_limited_target_is_reported_as_a_failed_sync_and_the_next_one_still_runs() {
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, owner, _clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let limited = account(&services, owner, "Limited").await;
    let other = account(&services, owner, "Other").await;
    bind(&services, owner, limited, "tinkoff").await;
    bind(&services, owner, other, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;
    broker.rate_limited_for(&limited.inner().to_string());

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(tick.broker.len(), 2, "both targets are reported: {tick:?}");
    let refused = tick
        .broker
        .iter()
        .find(|result| result.account == limited)
        .unwrap_or_else(|| panic!("the limited target has no line: {tick:?}"));
    assert_eq!(
        refused.status,
        BrokerTargetStatus::Failure,
        "a limit stop is a failed sync, never a silent success: {tick:?}"
    );
    assert_eq!(
        refused.reason_code,
        Some("source_unavailable"),
        "the queue names why the sync is incomplete: {tick:?}"
    );
    assert_eq!(refused.recorded, 0, "nothing of a stopped sync is recorded");
    assert_eq!(
        refused.from,
        date!(2026 - 08 - 01),
        "the line names the range it did not cover"
    );
    assert_eq!(refused.to, date!(2026 - 08 - 26));
    let succeeded = tick
        .broker
        .iter()
        .find(|result| result.account == other)
        .unwrap_or_else(|| panic!("the other target has no line: {tick:?}"));
    assert_eq!(
        succeeded.status,
        BrokerTargetStatus::Success,
        "one target's limit does not stop the next: {tick:?}"
    );
    assert_eq!(tick.failed(), 1, "the pass counts the incomplete sync");

    let same_slot = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert!(
        same_slot.is_empty(),
        "the queue does not knock at a paused broker again in the same slot: {same_slot:?}"
    );
    assert_eq!(broker.calls_for(&limited.inner().to_string()), 1);
    assert_eq!(broker.calls_for(&other.inner().to_string()), 1);
}

#[tokio::test]
async fn a_failed_pass_is_not_retried_the_same_day_but_runs_tomorrow() {
    let broker = Arc::new(TestBroker::new());
    broker.fail_first.store(true, Ordering::SeqCst);
    let (services, _factory, owner, clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let failed = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(failed.broker.len(), 1, "{failed:?}");
    assert_eq!(failed.broker[0].status, BrokerTargetStatus::Failure);
    assert_eq!(failed.broker[0].reason_code, Some("source_refused"));
    assert_eq!(broker.calls(), 1);

    let same_day = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert!(same_day.is_empty(), "{same_day:?}");
    assert_eq!(
        broker.calls(),
        1,
        "a failed target is left until the next day, not knocked on again"
    );

    clock.set(date!(2026 - 08 - 27));
    let tomorrow = scheduler.tick_report(slot(date!(2026 - 08 - 27))).await;
    assert_eq!(tomorrow.broker.len(), 1, "{tomorrow:?}");
    assert_eq!(tomorrow.broker[0].status, BrokerTargetStatus::Success);
    assert_eq!(broker.calls(), 2);
}

#[tokio::test]
async fn the_scheduled_pass_names_no_token_and_a_repeat_is_a_duplicate() {
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, owner, clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;
    let instrument = InstrumentId::new_random();
    services
        .directory
        .record_instrument(iaam_app::ports::InstrumentUpsert {
            id: instrument,
            kind: Some(InstrumentKind::Share),
            symbol: "TEST".to_owned(),
            title: "Invented share".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
        })
        .await
        .expect("instrument");
    broker.answer_with(SubmittedOperation {
        account,
        kind: OperationKind::Buy {
            instrument,
            custody: None,
            quantity: Dec::one(),
            gross_minor: 1_000,
            fee_minor: None,
            basis_fee: None,
            accrued_interest_minor: None,
            currency: CurrencyCode::Rub,
        },
        dates: OperationDates {
            trade: Some(date!(2026 - 08 - 20)),
            settled: Some(date!(2026 - 08 - 20)),
            cash_posted: Some(date!(2026 - 08 - 20)),
            paid: None,
        },
        source_time: None,
        idempotency_key: None,
        source_operation_id: Some("scheduled-op-1".to_owned()),
        source_position_id: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        source_kind: None,
        description: None,
        counterparty: None,
    });

    let scheduler = MarketScheduler::new(services.clone());
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let first = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(first.broker.len(), 1, "{first:?}");
    assert_eq!(first.broker[0].status, BrokerTargetStatus::Success);
    assert_eq!(first.broker[0].recorded, 1);
    let journal = services
        .store
        .load_events_through(owner, time::Date::MAX)
        .await
        .expect("journal");
    assert_eq!(journal.len(), 1, "{journal:?}");
    assert_eq!(
        journal[0].provenance.declared_by(),
        None,
        "the daily queue presents no token and fabricates none"
    );

    clock.set(date!(2026 - 08 - 27));
    let second = scheduler.tick_report(slot(date!(2026 - 08 - 27))).await;
    assert_eq!(second.broker.len(), 1, "{second:?}");
    assert_eq!(second.broker[0].status, BrokerTargetStatus::Success);
    assert_eq!(second.broker[0].duplicates, 1);
    assert_eq!(
        services
            .store
            .load_events_through(owner, time::Date::MAX)
            .await
            .expect("journal")
            .len(),
        1,
        "re-reading the same configured range does not record the fact twice"
    );
}

#[tokio::test]
async fn an_unbound_broker_produces_no_target() {
    let broker = Arc::new(TestBroker::new());
    let (services, factory, owner, _clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    account(&services, owner, "Unbound").await;
    allow(&services, owner, "tinkoff").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;

    assert!(tick.is_empty(), "{tick:?}");
    assert_eq!(broker.calls(), 0);
    assert!(factory.opened().is_empty());
}

#[tokio::test]
async fn a_repeat_tick_sends_only_the_account_a_manual_run_held() {
    let broker = Arc::new(TestBroker::holding());
    let (services, factory, owner, _clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let held = account(&services, owner, "Held").await;
    let successful = account(&services, owner, "Successful").await;
    let refused = account(&services, owner, "Refused").await;
    for id in [held, successful, refused] {
        bind(&services, owner, id, "tinkoff").await;
    }
    allow(&services, owner, "tinkoff").await;
    broker.failing_for(&refused.inner().to_string());

    let manual_services = services.clone();
    let principal = Principal {
        token_id: uuid::Uuid::new_v4(),
        owner,
        scope: Scope::Owner,
    };
    let manual_broker = broker.clone();
    let manual = tokio::spawn(async move {
        iaam_app::sync::sync_broker(
            &manual_services,
            &principal,
            manual_broker.as_ref(),
            iaam_app::sync::BrokerSyncRequest {
                broker_code: broker_code("tinkoff"),
                account: held,
                from: date!(2026 - 08 - 01),
                to: date!(2026 - 08 - 26),
            },
        )
        .await
    });
    broker.wait_entered().await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));
    let first = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;

    assert_eq!(first.broker.len(), 3, "{first:?}");
    assert_eq!(
        first
            .broker
            .iter()
            .filter(|result| result.status == BrokerTargetStatus::Skipped)
            .count(),
        1
    );
    assert_eq!(
        first
            .broker
            .iter()
            .filter(|result| result.status == BrokerTargetStatus::Failure)
            .count(),
        1
    );
    assert_eq!(
        first
            .broker
            .iter()
            .filter(|result| result.status == BrokerTargetStatus::Success)
            .count(),
        1
    );
    assert_eq!(broker.ranges().len(), 3, "manual + the two free accounts");
    assert_eq!(
        factory.opened().len(),
        2,
        "the account a manual run holds is not opened at all: its answer is \
         the shared claim, not the channel's"
    );

    broker.release();
    manual.await.expect("manual task").expect("manual sync");

    // Only the account the manual run held is still waiting. The account
    // that succeeded and the account that was refused are not sent again.
    let retry = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(retry.broker.len(), 1, "{retry:?}");
    assert_eq!(retry.broker[0].account, held);
    assert_eq!(retry.broker[0].status, BrokerTargetStatus::Success);
    assert_eq!(broker.calls_for(&held.inner().to_string()), 2);
    assert_eq!(broker.calls_for(&successful.inner().to_string()), 1);
    assert_eq!(broker.calls_for(&refused.inner().to_string()), 1);
    assert_eq!(broker.ranges().len(), 4);

    let after = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert!(after.is_empty(), "{after:?}");
    assert_eq!(broker.ranges().len(), 4);
}

#[tokio::test]
async fn a_busy_market_series_does_not_restart_the_settled_broker_half() {
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, owner, _clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let series = iaam_store::market::SeriesKey {
        source_id: "cbr".to_owned(),
        dataset: "fx".to_owned(),
        series_key: iaam_market::cbr::fx::CBR_DAILY_SERIES.to_owned(),
    };
    let held = services
        .store
        .begin_market_run(
            series.clone(),
            date!(2026 - 08 - 01),
            date!(2026 - 08 - 26),
            time::OffsetDateTime::now_utc() + time::Duration::minutes(10),
        )
        .await
        .expect("the other run holds the series");

    let scheduler = MarketScheduler::new(services.clone());
    scheduler.set_plan(
        MarketPlan::new(
            vec![MarketSeries::CbrDaily],
            MarketSchedule::default().at(default_queue_time()),
        )
        .with_broker_sync(date!(2026 - 08 - 01)),
    );
    let first = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(first.market.len(), 2, "{first:?}");
    assert!(first.market.iter().any(Result::is_err), "{first:?}");
    assert_eq!(first.broker.len(), 1, "{first:?}");
    assert_eq!(broker.calls(), 1);

    // The slot is still open for the market series; the broker half already
    // answered and must not be sent again.
    let retry = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(retry.market.len(), 1, "{retry:?}");
    assert!(retry.market[0].is_err(), "{retry:?}");
    assert!(retry.broker.is_empty(), "{retry:?}");
    assert_eq!(broker.calls(), 1);

    services
        .store
        .transact(Box::new(move |tx: &mut dyn iaam_app::ports::StoreTx| {
            tx.finish_run(
                &held,
                iaam_store::market::RunOutcome::Failed {
                    reason: "the other run gave up".to_owned(),
                },
                None,
            )?;
            Ok(Box::new(()) as iaam_app::ports::TxResult)
        }))
        .await
        .expect("the other run closed");

    let market = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(market.market.len(), 1, "{market:?}");
    assert!(market.broker.is_empty(), "{market:?}");
    assert_eq!(broker.calls(), 1);

    let settled = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert!(settled.is_empty(), "{settled:?}");
    assert_eq!(broker.calls(), 1);
}

#[tokio::test]
async fn the_broker_range_ends_on_the_channel_day_at_half_past_midnight() {
    let broker = Arc::new(TestBroker::new());
    // The instance's clock reads the channel's day: 00:30 MSK on the 4th is
    // the 3rd in UTC, which is what `Clock::today` answers here.
    let (services, factory, owner, _clock) = instance(date!(2026 - 12 - 03), broker.clone()).await;
    let tinkoff = account(&services, owner, "T-Invest").await;
    let finam = account(&services, owner, "Finam").await;
    bind(&services, owner, tinkoff, "tinkoff").await;
    bind(&services, owner, finam, "finam").await;
    allow(&services, owner, "tinkoff").await;
    allow(&services, owner, "finam").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    // 00:30 MSK on the 4th is still the 3rd in UTC, the calendar both
    // channels date their snapshots by. The slot served is the 3rd's; the
    // broker range must end on the channel's day, not the Moscow one.
    let tick = scheduler
        .tick_report(moscow(date!(2026 - 12 - 04), 0, 30))
        .await;

    assert_eq!(tick.broker.len(), 2, "{tick:?}");
    assert!(
        tick.broker
            .iter()
            .all(|result| result.status == BrokerTargetStatus::Success),
        "{tick:?}"
    );
    assert_eq!(
        broker.ranges(),
        vec![
            (date!(2026 - 08 - 01), date!(2026 - 12 - 03)),
            (date!(2026 - 08 - 01), date!(2026 - 12 - 03)),
        ],
        "both channels were asked through their own day"
    );
    let mut opened = factory.opened();
    opened.sort();
    assert_eq!(opened, vec!["finam".to_owned(), "tinkoff".to_owned()]);
}

#[tokio::test]
async fn each_target_reads_the_channel_day_at_its_own_launch() {
    let broker = Arc::new(TestBroker::new());
    // The pass begins at 02:59 MSK on the 4th, so the channel's day is the
    // 3rd in UTC; its first target answers after UTC midnight.
    let (services, _factory, owner, clock) = instance(date!(2026 - 12 - 03), broker.clone()).await;
    for title in ["First", "Second"] {
        let id = account(&services, owner, title).await;
        bind(&services, owner, id, "tinkoff").await;
    }
    allow(&services, owner, "tinkoff").await;
    let advancing = clock.clone();
    broker.at_each_call(Arc::new(move |call| {
        if call == 1 {
            advancing.set(date!(2026 - 12 - 04));
        }
    }));

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));
    let tick = scheduler
        .tick_report(moscow(date!(2026 - 12 - 04), 2, 59))
        .await;

    assert_eq!(tick.broker.len(), 2, "{tick:?}");
    assert_eq!(
        broker.ranges(),
        vec![
            (date!(2026 - 08 - 01), date!(2026 - 12 - 03)),
            (date!(2026 - 08 - 01), date!(2026 - 12 - 04)),
        ],
        "the day is read at each target's launch, not once for the pass"
    );
}

#[tokio::test]
async fn a_slot_waits_for_an_owner_who_claims_after_the_plan_started() {
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, _clock) =
        nameless_instance(date!(2026 - 12 - 04), broker.clone()).await;

    let scheduler = MarketScheduler::new(services.clone());
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    // The plan started at 19:05 and nobody had claimed the owner's token.
    let early = scheduler.tick_report(slot(date!(2026 - 12 - 04))).await;
    assert!(early.is_empty(), "{early:?}");
    assert_eq!(broker.calls(), 0, "no owner, so no target was sent");

    // The owner appears five minutes later: the slot is still owed to him.
    let owner = claim_owner(&services).await;
    let id = account(&services, owner, "Broker").await;
    bind(&services, owner, id, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let catch_up = scheduler.tick_report(slot(date!(2026 - 12 - 04))).await;
    assert_eq!(catch_up.broker.len(), 1, "{catch_up:?}");
    assert_eq!(catch_up.broker[0].status, BrokerTargetStatus::Success);
    assert_eq!(broker.calls(), 1);
}

#[tokio::test]
async fn a_start_before_the_slot_catches_up_once_and_waits_for_tonight() {
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, owner, _clock) = instance(date!(2026 - 12 - 04), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    // The process was down at 19:05 on the 3rd and starts at 08:00 on the
    // 4th: it serves the slot that came last, once.
    let caught_up = scheduler
        .tick_report(moscow(date!(2026 - 12 - 04), 8, 0))
        .await;
    assert_eq!(caught_up.broker.len(), 1, "{caught_up:?}");
    assert_eq!(caught_up.broker[0].status, BrokerTargetStatus::Success);
    assert_eq!(
        broker.ranges(),
        vec![(date!(2026 - 08 - 01), date!(2026 - 12 - 04))],
        "the range ends on the channel's day at the catch-up launch"
    );

    let next_minute = scheduler
        .tick_report(moscow(date!(2026 - 12 - 04), 8, 1))
        .await;
    assert!(next_minute.is_empty(), "{next_minute:?}");
    assert_eq!(broker.ranges().len(), 1);

    // Tonight's own slot is still served.
    let tonight = scheduler
        .tick_report(moscow(date!(2026 - 12 - 04), 19, 5))
        .await;
    assert_eq!(tonight.broker.len(), 1, "{tonight:?}");
    assert_eq!(tonight.broker[0].status, BrokerTargetStatus::Success);
    assert_eq!(broker.ranges().len(), 2);

    let after = scheduler
        .tick_report(moscow(date!(2026 - 12 - 04), 19, 6))
        .await;
    assert!(after.is_empty(), "{after:?}");
    assert_eq!(broker.ranges().len(), 2);
}

#[tokio::test]
async fn a_late_operation_inside_a_read_range_is_recorded_by_the_next_slot() {
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, owner, clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;
    broker.answer_with(deposit(account, date!(2026 - 08 - 20), "invented-op-1"));

    let scheduler = MarketScheduler::new(services.clone());
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let first = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(first.broker[0].recorded, 1, "{first:?}");
    assert_eq!(
        broker.ranges(),
        vec![(date!(2026 - 08 - 01), date!(2026 - 08 - 26))]
    );

    // A row arrives late, inside the range the first pass had already read.
    broker.answer_with(deposit(account, date!(2026 - 08 - 21), "invented-op-2"));

    clock.set(date!(2026 - 08 - 27));
    let next = scheduler.tick_report(slot(date!(2026 - 08 - 27))).await;
    // The first row is recognised as a duplicate; only the late one is a new
    // fact, and the count says what the journal gained.
    assert_eq!(next.broker[0].recorded, 1, "{next:?}");
    assert_eq!(next.broker[0].duplicates, 1, "{next:?}");
    assert_eq!(
        broker.ranges(),
        vec![
            (date!(2026 - 08 - 01), date!(2026 - 08 - 26)),
            (date!(2026 - 08 - 01), date!(2026 - 08 - 27)),
        ],
        "each slot asks for the whole configured range on the transport"
    );
    let journal = services
        .store
        .load_events_through(owner, time::Date::MAX)
        .await
        .expect("journal");
    assert_eq!(journal.len(), 2, "{journal:?}");
}

/// Collects what the current thread logs, at the level the queue writes:
/// the answer, the skip, the set-aside binding and the pass's own warning.
///
/// A scoped subscriber, not a global one, and the guard is dropped before
/// the assertions read the buffer. `set_default` re-evaluates the interest
/// cache when it is installed, so a callsite another test already hit is
/// enabled again here.
fn capture_log() -> (Arc<Mutex<Vec<u8>>>, tracing::subscriber::DefaultGuard) {
    let writer = LogWriter::default();
    let captured = writer.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    (
        captured.0.clone(),
        tracing::subscriber::set_default(subscriber),
    )
}

fn logged(buffer: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8(
        buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone(),
    )
    .expect("UTF-8 tracing output")
}

#[tokio::test]
async fn several_owners_leave_the_queue_nothing_to_follow() {
    // A second owner token makes "whose portfolio this is" unanswerable. The
    // queue must not choose one of them: it follows nobody, sends nothing,
    // and settles the slot so it does not derive targets every minute.
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, owner, _clock) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;
    services
        .tokens
        .issue_token(
            OwnerId::new_random(),
            "second owner".to_owned(),
            Scope::Owner,
        )
        .await
        .expect("a second owner token");

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert!(tick.is_empty(), "{tick:?}");
    assert_eq!(broker.calls(), 0, "a target was sent with no owner to name");

    let repeat = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert!(repeat.is_empty(), "{repeat:?}");
}

#[tokio::test]
async fn a_target_whose_channel_cannot_open_is_a_failure_and_settles_the_slot() {
    // Opening the channel reads the stored access and writes the operation
    // dictionary; a failure there is that target's answer alone. It is a
    // failure, not a skip, and it must not be retried every minute of the day.
    let broker = Arc::new(TestBroker::new());
    let (mut services, _factory, _clock) =
        nameless_instance(date!(2026 - 08 - 26), broker.clone()).await;
    Arc::get_mut(&mut services)
        .expect("the only reference")
        .channels = Arc::new(iaam_app::ports::UnavailableBrokerChannelFactory);
    let owner = claim_owner(&services).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));
    let (buffer, guard) = capture_log();
    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    drop(guard);

    assert_eq!(tick.broker.len(), 1, "{tick:?}");
    assert_eq!(tick.broker[0].status, BrokerTargetStatus::Failure);
    assert_eq!(tick.broker[0].reason_code, Some("not_configured"));
    assert_eq!(broker.calls(), 0);
    let log = logged(&buffer);
    assert!(log.contains("broker target finished"), "{log}");

    let repeat = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    assert!(repeat.is_empty(), "a failed target was retried: {repeat:?}");
}

#[tokio::test]
async fn a_configured_start_after_the_channel_day_skips_the_broker_half() {
    // A start date the channel has not reached yet is not a range: nothing is
    // sent, and the slot settles so the queue does not ask again all day.
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, owner, _clock) = instance(date!(2026 - 08 - 20), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 09 - 01)));
    let (buffer, guard) = capture_log();
    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 20))).await;
    drop(guard);

    assert!(tick.broker.is_empty(), "{tick:?}");
    assert_eq!(broker.calls(), 0);
    let log = logged(&buffer);
    assert!(
        log.contains("configured start is after the channel's day"),
        "{log}"
    );

    let repeat = scheduler.tick_report(slot(date!(2026 - 08 - 20))).await;
    assert!(repeat.is_empty(), "{repeat:?}");
}

#[tokio::test]
async fn an_unreadable_binding_is_set_aside_and_the_broker_half_still_answers() {
    // One corrupted binding must not fail the whole read, and the pass must
    // say that it set a row aside rather than leave the operator with an
    // empty target list and no explanation.
    let broker = Arc::new(TestBroker::new());
    let directory = std::env::temp_dir().join(format!(
        "iaam-broker-queue-unreadable-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir(&directory).expect("database directory");
    let path = directory.join("iaam.sqlite");
    let adapter = Arc::new(SqliteAdapter::with_broker_key(
        SqliteStore::open(&path).expect("application database"),
        Some(Key::from_bytes([7; 32])),
        Arc::new(SilentGateway),
    ));
    let mut services = iaam_app::AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock::at(date!(2026 - 08 - 26))),
    );
    let factory = Arc::new(TestFactory::new(broker.clone()));
    services.channels = factory.clone();
    services
        .tokens
        .claim_owner("owner".to_owned())
        .await
        .expect("one owner");
    let owner = match services.tokens.sole_owner().await.expect("owner") {
        iaam_app::ports::SoleOwner::Single(owner) => owner,
        other => panic!("one owner expected: {other:?}"),
    };
    let services = Arc::new(services);
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    // Corrupt both halves of the target query's join: the row now names a
    // broker code that cannot be parsed, and the join still matches it.
    let mut store = SqliteStore::open(&path).expect("second connection");
    for statement in [
        "UPDATE broker_access SET broker = ''",
        "UPDATE broker_account_bindings SET broker = ''",
    ] {
        store
            .connection_mut()
            .execute(statement, [])
            .expect("corrupt the broker rows");
    }
    drop(store);

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));
    let (buffer, guard) = capture_log();
    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    drop(guard);

    assert!(tick.broker.is_empty(), "{tick:?}");
    assert_eq!(broker.calls(), 0, "a target the read set aside was sent");
    let log = logged(&buffer);
    assert!(
        log.contains("broker queue: stored bindings set aside")
            && log.contains("rows=1")
            && log.contains("reason=\"unreadable_binding\""),
        "{log}"
    );
}

#[tokio::test]
async fn a_pass_that_cannot_read_its_targets_is_reported_not_swallowed() {
    // A store that cannot answer the bindings is a failure of the pass: an
    // empty target list would settle the slot as served while every bound
    // account went unsynchronised.
    let broker = Arc::new(TestBroker::new());
    let directory = std::env::temp_dir().join(format!(
        "iaam-broker-queue-unreadable-targets-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir(&directory).expect("database directory");
    let path = directory.join("iaam.sqlite");
    let adapter = Arc::new(SqliteAdapter::with_broker_key(
        SqliteStore::open(&path).expect("application database"),
        Some(Key::from_bytes([7; 32])),
        Arc::new(SilentGateway),
    ));
    let mut services = iaam_app::AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock::at(date!(2026 - 08 - 26))),
    );
    let factory = Arc::new(TestFactory::new(broker.clone()));
    services.channels = factory.clone();
    services
        .tokens
        .claim_owner("owner".to_owned())
        .await
        .expect("one owner");
    let owner = match services.tokens.sole_owner().await.expect("owner") {
        iaam_app::ports::SoleOwner::Single(owner) => owner,
        other => panic!("one owner expected: {other:?}"),
    };
    let services = Arc::new(services);
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let mut store = SqliteStore::open(&path).expect("second connection");
    store
        .connection_mut()
        .execute("DROP TABLE broker_account_bindings", [])
        .expect("remove the binding table");
    drop(store);

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));
    let (buffer, guard) = capture_log();
    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;
    drop(guard);

    assert_eq!(tick.market.len(), 1, "{tick:?}");
    assert!(tick.market[0].is_err(), "the pass hid a store failure");
    assert!(tick.broker.is_empty(), "{tick:?}");
    assert_eq!(broker.calls(), 0);
    let log = logged(&buffer);
    assert!(
        log.contains("daily queue: pass could not be prepared"),
        "{log}"
    );
}
