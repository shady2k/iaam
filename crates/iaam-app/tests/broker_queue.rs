//! The daily queue's broker half: off by default, targets only bound accounts
//! whose access is active, one pass per Moscow day, and one traversal when a
//! manual sync holds the account.
//!
//! The broker is a fake port and the store is in memory, so nothing here
//! sleeps past a notified hand-off, reaches the network or needs a real
//! instance.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::jobs::{
    BrokerTargetStatus, MarketPlan, MarketSchedule, MarketScheduler, default_queue_time,
};
use iaam_app::ports::{
    AccountView, BrokerChannel, BrokerChannelFactory, BrokerEnvironment, BrokerError,
    BrokerRequestContext, Clock, ParsedOperations, PortfolioAsOf, PortfolioSnapshot, Principal,
    Scope,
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

struct FixedClock(Date);

impl Clock for FixedClock {
    fn today(&self) -> Date {
        self.0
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

/// A broker that counts its traversal and can hold it open, fail its first
/// call, or report an operation outside the requested interval.
struct TestBroker {
    source: SourceChannel,
    calls: AtomicUsize,
    hold: AtomicBool,
    fail_first: AtomicBool,
    late: AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    accounts: Mutex<Vec<String>>,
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
            late: AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            accounts: Mutex::new(Vec::new()),
            operations: Mutex::new(Vec::new()),
        }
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

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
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
        _from: Date,
        _to: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<ParsedOperations, BrokerError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.accounts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(broker_account.to_owned());
        if self.fail_first.load(Ordering::SeqCst) && call == 1 {
            return Err(BrokerError::Refused {
                broker: self.source.source.inner().to_string(),
                detail: "invented refusal".to_owned(),
            });
        }
        if self.hold.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(ParsedOperations {
            has_out_of_interval_trade: self.late.load(Ordering::SeqCst),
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

async fn instance(
    today: Date,
    broker: Arc<TestBroker>,
) -> (Arc<iaam_app::AppServices>, Arc<TestFactory>, OwnerId) {
    let adapter = Arc::new(SqliteAdapter::with_broker_key(
        SqliteStore::open_in_memory().expect("application database"),
        Some(Key::from_bytes([7; 32])),
        Arc::new(SilentGateway),
    ));
    let mut services = iaam_app::AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock(today)),
    );
    let factory = Arc::new(TestFactory::new(broker));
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
    (Arc::new(services), factory, owner)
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
    OffsetDateTime::new_in_offset(
        day,
        Time::from_hms(16, 5, 0).expect("valid time"),
        time::UtcOffset::UTC,
    )
}

#[tokio::test]
async fn an_instance_without_a_broker_start_opens_no_broker() {
    let broker = Arc::new(TestBroker::new());
    let (services, factory, owner) = instance(date!(2026 - 08 - 26), broker.clone()).await;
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

#[tokio::test]
async fn a_bound_account_with_disabled_access_is_not_a_target() {
    let broker = Arc::new(TestBroker::new());
    let (services, factory, owner) = instance(date!(2026 - 08 - 26), broker.clone()).await;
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
    let (services, _factory, owner) = instance(date!(2026 - 08 - 26), broker.clone()).await;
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

    let tomorrow = scheduler.tick_report(slot(date!(2026 - 08 - 27))).await;
    assert_eq!(tomorrow.broker.len(), 1, "{tomorrow:?}");
    assert_eq!(tomorrow.broker[0].to, date!(2026 - 08 - 27));
    assert_eq!(broker.calls(), 2);
}

#[tokio::test]
async fn a_manual_run_and_the_scheduled_pass_make_one_traversal() {
    let broker = Arc::new(TestBroker::holding());
    let (services, _factory, owner) = instance(date!(2026 - 08 - 26), broker.clone()).await;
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
}

#[tokio::test]
async fn an_operation_outside_the_range_is_reported_as_partial() {
    let broker = Arc::new(TestBroker::new());
    broker.late.store(true, Ordering::SeqCst);
    let (services, _factory, owner) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    let account = account(&services, owner, "Broker").await;
    bind(&services, owner, account, "tinkoff").await;
    allow(&services, owner, "tinkoff").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;

    assert_eq!(tick.broker.len(), 1, "{tick:?}");
    assert_eq!(tick.broker[0].status, BrokerTargetStatus::Partial);
    assert_eq!(tick.broker[0].reason_code, Some("out_of_interval_trade"));
}

#[tokio::test]
async fn one_target_failing_does_not_stop_the_next() {
    let broker = Arc::new(TestBroker::new());
    broker.fail_first.store(true, Ordering::SeqCst);
    let (services, _factory, owner) = instance(date!(2026 - 08 - 26), broker.clone()).await;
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

#[tokio::test]
async fn a_failed_pass_is_not_retried_the_same_day_but_runs_tomorrow() {
    let broker = Arc::new(TestBroker::new());
    broker.fail_first.store(true, Ordering::SeqCst);
    let (services, _factory, owner) = instance(date!(2026 - 08 - 26), broker.clone()).await;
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

    let tomorrow = scheduler.tick_report(slot(date!(2026 - 08 - 27))).await;
    assert_eq!(tomorrow.broker.len(), 1, "{tomorrow:?}");
    assert_eq!(tomorrow.broker[0].status, BrokerTargetStatus::Success);
    assert_eq!(broker.calls(), 2);
}

#[tokio::test]
async fn the_scheduled_pass_names_no_token_and_a_repeat_is_a_duplicate() {
    let broker = Arc::new(TestBroker::new());
    let (services, _factory, owner) = instance(date!(2026 - 08 - 26), broker.clone()).await;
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
    let (services, factory, owner) = instance(date!(2026 - 08 - 26), broker.clone()).await;
    account(&services, owner, "Unbound").await;
    allow(&services, owner, "tinkoff").await;

    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(date!(2026 - 08 - 01)));

    let tick = scheduler.tick_report(slot(date!(2026 - 08 - 26))).await;

    assert!(tick.is_empty(), "{tick:?}");
    assert_eq!(broker.calls(), 0);
    assert!(factory.opened().is_empty());
}
