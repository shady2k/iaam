use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iaam_app::AppServices;
use iaam_app::adapters::finam::FinamChannel;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::adapters::tinkoff::TinkoffChannel;
use iaam_app::ports::{Clock as AppClock, Principal, Scope};
use iaam_app::sync::{BROKER_SYNC_REQUEST_CEILING, BrokerSyncRequest};
use iaam_broker::credentials::{BrokerToken, Key, open, seal};
use iaam_broker::environment::Environment;
use iaam_broker::finam::FinamClient;
use iaam_broker::operation_kind::{OperationKindDictionary, seed_for};
use iaam_broker::tinkoff::TinkoffClient;

use iaam_core::ids::{AccountId, OwnerId, SourceId};

use iaam_http::gateway::{BUDGETS, Budget, Clock, MethodScope, Sleeper, Transport};
use iaam_http::initialize_fresh_tally;
use iaam_http::test_support::{HttpClientHarness, LoopbackReply, LoopbackServer};
use iaam_http::{
    BrokerEgress, Destination, Gateway, GatewayError, HttpError, HttpRequest, HttpResponse,
    Outbound, RequestAllowance, RequestBody, egress_directory_for,
};

use iaam_store::SqliteStore;
use time::Date;
use time::macros::date;
use tokio::sync::Notify;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const UNRESOLVED_CLOSURE: Duration = Duration::from_secs(60 * 60);
const MINUTE: Duration = Duration::from_secs(60);
const SHORT_CALL_WINDOW: Duration = Duration::from_secs(5);
const CLOSURE: Duration = Duration::from_secs(30 * 60);
const REFUSAL_WINDOW: Duration = Duration::from_secs(10 * 60);
const DAILY_CEILING: usize = 1_000;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn initialize_tally(place: &Path) {
    std::fs::create_dir(place).unwrap_or_else(|error| panic!("create egress place: {error}"));
    std::fs::write(
        place.join("outbound-tally"),
        "iaam-outbound-tally-v4\ngeneration\t0\nboot\tfixture-boot\nhigh-water\t0\n",
    )
    .unwrap_or_else(|error| panic!("create initialized tally: {error}"));
    std::fs::write(place.join("outbound-tally-generation"), "0\n")
        .unwrap_or_else(|error| panic!("create initialized generation: {error}"));
}

/// An invented instance database, the egress place derived from it, and the
/// fixture tally initialized in that place — the arrangement one running
/// instance has. The database path is what every gateway of the instance is
/// built over; two gateways over aliases of the same path share the tally.
fn instance(label: &str) -> (TempDir, PathBuf, PathBuf) {
    let directory = TempDir::new(label);
    let database = directory.0.join("iaam.sqlite");
    std::fs::write(&database, "").expect("database file written");
    let place = egress_directory_for(&database).expect("place derived");
    initialize_tally(&place);
    (directory, database, place)
}

#[derive(Clone, Debug)]
struct SendRecord {
    logical_at: Duration,
    wire_at: Duration,
    host: String,
    method: String,
    sync: u64,
    call: u64,
    status: u16,
    instrument_not_found: bool,
    pause_for: Option<Duration>,
}

#[derive(Clone, Debug)]
struct PairMeasurement {
    host: String,
    method: String,
    reached: usize,
    ceiling: usize,
}

#[derive(Clone, Debug, Default)]
struct Measurements {
    pairs: Vec<PairMeasurement>,
    worst_pair: Option<usize>,
    max_logical_second: usize,
    max_wire_second: Option<usize>,
    max_day: usize,
    max_sync: usize,
    max_closure_span: usize,
    max_pause_span: usize,
    max_attempts: usize,
    locally_refused: usize,
}

fn max_window_by(
    records: &[&SendRecord],
    window: Duration,
    at: impl Fn(&SendRecord) -> Duration,
) -> usize {
    let mut points: Vec<_> = records.iter().map(|record| at(record)).collect();
    points.sort_unstable();
    let mut end = 0;
    let mut maximum = 0;
    for start in 0..points.len() {
        end = end.max(start);
        while end < points.len() && points[end] < points[start].saturating_add(window) {
            end += 1;
        }
        maximum = maximum.max(end - start);
    }
    maximum
}

fn budget_limit(host: &str, method: &str) -> Result<usize, String> {
    BUDGETS
        .iter()
        .find(|row| {
            row.destination.base_url() == host
                && matches!(row.scope, MethodScope::Named(name) if name == method)
        })
        .map(|row| row.used as usize)
        .ok_or_else(|| format!("unknown broker budget pair ({host}, {method})"))
}

fn method_for_target(target: &str) -> Option<&'static str> {
    if target.contains("UsersService/") {
        Some("UsersService")
    } else if target.contains("OperationsService/GetBrokerReport") {
        Some("OperationsService.GetBrokerReport")
    } else if target.contains("OperationsService/") {
        Some("OperationsService")
    } else if target.contains("InstrumentsService/") {
        Some("InstrumentsService")
    } else if target.ends_with("/v1/sessions") || target.ends_with("/v1/sessions/details") {
        Some("AuthService.Sessions")
    } else if target.contains("/transactions") {
        Some("AccountsService.Transactions")
    } else if target.contains("/v1/accounts/") {
        Some("AccountsService.GetAccount")
    } else {
        None
    }
}

fn measure(
    records: &[SendRecord],
    locally_refused: usize,
    wire_max_second: Option<usize>,
) -> Result<Measurements, String> {
    let mut measured = Measurements {
        max_wire_second: wire_max_second,
        locally_refused,
        ..Measurements::default()
    };
    let mut methods: BTreeMap<(&str, &str), Vec<&SendRecord>> = BTreeMap::new();
    let mut syncs: BTreeMap<u64, usize> = BTreeMap::new();
    let mut calls: BTreeMap<u64, usize> = BTreeMap::new();
    let mut hosts: BTreeMap<&str, Vec<&SendRecord>> = BTreeMap::new();
    for record in records {
        methods
            .entry((&record.host, &record.method))
            .or_default()
            .push(record);
        if record.sync != 0 {
            *syncs.entry(record.sync).or_default() += 1;
        }
        *calls.entry(record.call).or_default() += 1;
        hosts.entry(&record.host).or_default().push(record);
    }
    for ((host, method), pair_records) in methods {
        measured.pairs.push(PairMeasurement {
            host: host.to_owned(),
            method: method.to_owned(),
            reached: max_window_by(&pair_records, MINUTE, |record| record.logical_at),
            ceiling: budget_limit(host, method)?,
        });
    }
    measured.worst_pair = measured
        .pairs
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| {
            (left.reached * right.ceiling).cmp(&(right.reached * left.ceiling))
        })
        .map(|(index, _)| index);
    measured.max_sync = syncs.values().copied().max().unwrap_or(0);
    measured.max_attempts = calls.values().copied().max().unwrap_or(0);

    for mut host_records in hosts.into_values() {
        measured.max_logical_second = measured.max_logical_second.max(max_window_by(
            &host_records,
            Duration::from_secs(1),
            |record| record.logical_at,
        ));
        measured.max_day = measured
            .max_day
            .max(max_window_by(&host_records, DAY, |record| {
                record.logical_at
            }));
        host_records.sort_by_key(|record| record.logical_at);
        let mut refusals = VecDeque::new();
        let mut rate_limits = VecDeque::new();
        for (index, record) in host_records.iter().enumerate() {
            let queue = if record.status == 429 {
                &mut rate_limits
            } else if (400..=499).contains(&record.status) && !record.instrument_not_found {
                &mut refusals
            } else {
                continue;
            };
            while queue
                .front()
                .is_some_and(|earlier| record.logical_at.saturating_sub(*earlier) >= REFUSAL_WINDOW)
            {
                queue.pop_front();
            }
            queue.push_back(record.logical_at);
            let closes = (record.status == 429 && queue.len() >= 2)
                || (record.status != 429 && queue.len() >= 3);
            if closes {
                let sends = host_records[index + 1..]
                    .iter()
                    .take_while(|later| {
                        later.logical_at < record.logical_at.saturating_add(CLOSURE)
                    })
                    .count();
                measured.max_closure_span = measured.max_closure_span.max(sends);
            }
            if record.status == 429 {
                let pause = record.pause_for.unwrap_or(MINUTE).max(MINUTE).min(DAY);
                let sends = host_records[index + 1..]
                    .iter()
                    .take_while(|later| later.logical_at < record.logical_at.saturating_add(pause))
                    .count();
                measured.max_pause_span = measured.max_pause_span.max(sends);
            }
        }
    }
    Ok(measured)
}

fn violations(measured: &Measurements) -> Vec<String> {
    let mut found = Vec::new();
    if measured.max_logical_second > 1 {
        found.push("one-second logical spacing".to_owned());
    }
    if measured.max_wire_second.is_some_and(|reached| reached > 1) {
        found.push("one-second wire spacing".to_owned());
    }
    for pair in &measured.pairs {
        if pair.reached > pair.ceiling {
            found.push(format!("minute budget {} {}", pair.host, pair.method));
        }
    }
    if measured.max_day > DAILY_CEILING {
        found.push("rolling 24-hour ceiling".to_owned());
    }
    if measured.max_sync > BROKER_SYNC_REQUEST_CEILING as usize {
        found.push("sync ceiling".to_owned());
    }
    if measured.max_closure_span != 0 {
        found.push("closure".to_owned());
    }
    if measured.max_pause_span != 0 {
        found.push("pause".to_owned());
    }
    if measured.max_attempts > 3 {
        found.push("attempt ceiling".to_owned());
    }
    found
}

fn assert_within_ceilings(mode: &str, measured: &Measurements) {
    let found = violations(measured);
    assert!(found.is_empty(), "{mode}: {found:?}: {measured:?}");
}

fn print_header() {
    println!(
        "mode                       endpoint                                      sec(logical)  sec(wire)  minute(method; all pairs checked)               24h       sync      closure  pause    attempts  local"
    );
    println!(
        "                                                                                                                                            every governed cell is reached/ceiling; `wire-row` points to the endpoint's real-time spacing row"
    );
}

fn print_row(mode: &str, endpoint: &str, measured: &Measurements) {
    let minute = measured.worst_pair.map_or_else(
        || format!("-/- ({} pairs)", measured.pairs.len()),
        |index| {
            let pair = &measured.pairs[index];
            format!(
                "{}={}/{} ({} pairs)",
                pair.method,
                pair.reached,
                pair.ceiling,
                measured.pairs.len()
            )
        },
    );
    let wire_second = measured
        .max_wire_second
        .map_or_else(|| "wire-row".to_owned(), |reached| format!("{reached}/1"));
    println!(
        "{mode:<26} {endpoint:<45} {:>7}/1  {wire_second:>9}  {minute:<48} {:>4}/1000  {:>3}/300  {:>3}/0    {:>3}/0   {:>3}/3    {:>3}/-",
        measured.max_logical_second,
        measured.max_day,
        measured.max_sync,
        measured.max_closure_span,
        measured.max_pause_span,
        measured.max_attempts,
        measured.locally_refused,
    );
}

fn planted_record(
    at: Duration,
    host: &'static str,
    method: &'static str,
    sync: u64,
    call: u64,
) -> SendRecord {
    SendRecord {
        logical_at: at,
        wire_at: at,
        host: host.to_owned(),
        method: method.to_owned(),
        sync,
        call,
        status: 200,
        instrument_not_found: false,
        pause_for: None,
    }
}

#[test]
fn checker_rejects_every_independently_planted_breach() {
    let host = Destination::TinkoffProd.base_url();
    let start = Duration::from_secs(1_000);

    let second = vec![
        planted_record(start, host, "OperationsService", 1, 1),
        planted_record(
            start + Duration::from_millis(999),
            host,
            "OperationsService",
            2,
            2,
        ),
    ];
    let measured =
        measure(&second, 0, Some(2)).unwrap_or_else(|error| panic!("measure spacing: {error}"));
    let spacing_violations = violations(&measured);
    assert!(spacing_violations.contains(&"one-second logical spacing".to_owned()));
    assert!(spacing_violations.contains(&"one-second wire spacing".to_owned()));

    let minute: Vec<_> = (0..26)
        .map(|index| {
            planted_record(
                start + Duration::from_secs(index * 2),
                host,
                "UsersService",
                index + 1,
                index + 1,
            )
        })
        .collect();
    let measured =
        measure(&minute, 0, Some(1)).unwrap_or_else(|error| panic!("measure minute: {error}"));
    assert!(
        violations(&measured)
            .iter()
            .any(|name| name.contains("minute budget"))
    );

    let unknown = vec![planted_record(start, host, "InventedService", 1, 1)];
    assert!(
        measure(&unknown, 0, Some(1))
            .expect_err("an unknown method must fail the checker")
            .contains("unknown broker budget pair")
    );

    let day: Vec<_> = (0..=DAILY_CEILING)
        .map(|index| {
            planted_record(
                start + Duration::from_secs(index as u64),
                host,
                "OperationsService",
                index as u64 + 1,
                index as u64 + 1,
            )
        })
        .collect();
    let measured = measure(&day, 0, Some(1)).unwrap_or_else(|error| panic!("measure day: {error}"));
    assert!(violations(&measured).contains(&"rolling 24-hour ceiling".to_owned()));

    let sync: Vec<_> = (0..=BROKER_SYNC_REQUEST_CEILING)
        .map(|index| {
            planted_record(
                start + Duration::from_secs(u64::from(index)),
                host,
                "OperationsService",
                1,
                u64::from(index) + 1,
            )
        })
        .collect();
    let measured =
        measure(&sync, 0, Some(1)).unwrap_or_else(|error| panic!("measure sync: {error}"));
    assert!(violations(&measured).contains(&"sync ceiling".to_owned()));

    let attempts: Vec<_> = (0..4)
        .map(|index| {
            planted_record(
                start + Duration::from_secs(index),
                host,
                "OperationsService",
                index + 1,
                1,
            )
        })
        .collect();
    let measured =
        measure(&attempts, 0, Some(1)).unwrap_or_else(|error| panic!("measure attempts: {error}"));
    assert!(violations(&measured).contains(&"attempt ceiling".to_owned()));

    let mut closure: Vec<_> = (0..4)
        .map(|index| {
            planted_record(
                start + Duration::from_secs(index * 61),
                host,
                "OperationsService",
                index + 1,
                index + 1,
            )
        })
        .collect();
    for record in &mut closure[..3] {
        record.status = 400;
    }
    let measured =
        measure(&closure, 0, Some(1)).unwrap_or_else(|error| panic!("measure closure: {error}"));
    assert!(violations(&measured).contains(&"closure".to_owned()));

    let mut pause = vec![
        planted_record(start, host, "OperationsService", 1, 1),
        planted_record(
            start + Duration::from_secs(61),
            host,
            "OperationsService",
            2,
            2,
        ),
    ];
    pause[0].status = 429;
    pause[0].pause_for = Some(Duration::from_secs(120));
    let measured =
        measure(&pause, 0, Some(1)).unwrap_or_else(|error| panic!("measure pause: {error}"));
    assert!(violations(&measured).contains(&"pause".to_owned()));
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "iaam-ceiling-proof-{label}-{}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir(&path)
            .unwrap_or_else(|error| panic!("create {}: {error}", path.display()));
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct FakeTime {
    origin: Instant,
    monotonic: Mutex<Instant>,
    boot_id: Mutex<String>,
    boot_elapsed: Mutex<Duration>,
    panic_next_boot: AtomicBool,
    label: Mutex<String>,
}

impl FakeTime {
    fn new() -> Arc<Self> {
        let origin = Instant::now();
        Arc::new(Self {
            origin,
            monotonic: Mutex::new(origin),
            boot_id: Mutex::new("proof-boot-a".to_owned()),
            boot_elapsed: Mutex::new(Duration::from_secs(10_000)),
            panic_next_boot: AtomicBool::new(false),
            label: Mutex::new(String::new()),
        })
    }

    fn advance(&self, by: Duration) {
        *self
            .monotonic
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += by;
        *self
            .boot_elapsed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += by;
    }

    fn logical_now(&self) -> Duration {
        self.now().saturating_duration_since(self.origin)
    }

    fn set_label(&self, label: &str) {
        *self
            .label
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = label.to_owned();
    }

    fn scenario_label(&self) -> String {
        self.label
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn change_boot(&self, id: &str) {
        *self
            .boot_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = id.to_owned();
        *self
            .boot_elapsed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Duration::from_secs(10);
    }

    fn panic_next_boot_read(&self) {
        self.panic_next_boot.store(true, Ordering::SeqCst);
    }
}

impl Clock for FakeTime {
    fn now_unix(&self) -> std::time::SystemTime {
        std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000) + self.logical_now()
    }

    fn now(&self) -> Instant {
        *self
            .monotonic
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn now_boot(&self) -> Result<iaam_http::gateway::BootTime, String> {
        assert!(
            !self.panic_next_boot.swap(false, Ordering::SeqCst),
            "planted boot-clock panic (scenario: {})",
            self.scenario_label()
        );
        let id = self
            .boot_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let elapsed = *self
            .boot_elapsed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(iaam_http::gateway::BootTime::new(id, elapsed))
    }
}

impl Sleeper for FakeTime {
    fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move { self.advance(delay) })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SleepMode {
    Logical,
    Wire,
    Deadline,
    ControlledDeadline,
    ShortDeadline,
}

struct WireSleeper {
    clock: Arc<FakeTime>,
}

impl Sleeper for WireSleeper {
    fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if delay <= Duration::from_secs(1) {
                tokio::time::sleep(delay).await;
            }
            self.clock.advance(delay);
        })
    }
}

struct ShortDeadlineSleeper {
    clock: Arc<FakeTime>,
}

impl Sleeper for ShortDeadlineSleeper {
    fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            // These fixtures set a minute of quarantine plus this caller
            // window. Only its deadline timer uses real time; governance
            // waits still advance the logical clock.
            if delay == SHORT_CALL_WINDOW || delay == MINUTE + SHORT_CALL_WINDOW {
                tokio::time::sleep(delay).await;
            } else {
                self.clock.advance(delay);
            }
        })
    }
}

struct DeadlineSleeper {
    clock: Arc<FakeTime>,
}

impl Sleeper for DeadlineSleeper {
    fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if delay > MINUTE {
                tokio::time::sleep(delay).await;
            } else {
                self.clock.advance(delay);
            }
        })
    }
}

#[derive(Default)]
struct DeadlineControl {
    armed: AtomicBool,
    release: Notify,
}

struct ControlledDeadlineSleeper {
    clock: Arc<FakeTime>,
    control: Arc<DeadlineControl>,
}

impl Sleeper for ControlledDeadlineSleeper {
    fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if self.control.armed.swap(false, Ordering::SeqCst) {
                self.control.release.notified().await;
            }
            self.clock.advance(delay);
        })
    }
}

struct CallContext {
    next_call: AtomicU64,
    active_call: AtomicU64,
    active_sync: AtomicU64,
    arrivals: AtomicUsize,
    locally_refused: AtomicUsize,
}

impl CallContext {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            next_call: AtomicU64::new(1),
            active_call: AtomicU64::new(0),
            active_sync: AtomicU64::new(0),
            arrivals: AtomicUsize::new(0),
            locally_refused: AtomicUsize::new(0),
        })
    }
}

struct ObservedOutbound<T: Transport> {
    gateway: Arc<Gateway<T>>,
    context: Arc<CallContext>,
}

impl<T: Transport + 'static> Outbound for ObservedOutbound<T> {
    fn send<'a>(
        &'a self,
        request: &'a HttpRequest,
        deadline: Option<Instant>,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, GatewayError>> + Send + 'a>> {
        let call = self.context.next_call.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            self.context.active_call.store(call, Ordering::SeqCst);
            let before = self.context.arrivals.load(Ordering::SeqCst);
            let result = self.gateway.send(request, deadline).await;

            if self.context.arrivals.load(Ordering::SeqCst) == before {
                self.context.locally_refused.fetch_add(1, Ordering::SeqCst);
            }
            self.context.active_call.store(0, Ordering::SeqCst);
            result
        })
    }
}

struct ProofTransport {
    /// Short-deadline harness: the calls the scenario must see time out.
    inner: HttpClientHarness,
    /// Roomy harness on the production timeout: a loaded machine cannot race
    /// a complete reply's body through it.
    routine: HttpClientHarness,
    /// How many more calls are still routed through the short harness.
    short_remaining: AtomicUsize,
    clock: Arc<FakeTime>,
    advance_before_handoff: Mutex<Option<Duration>>,
    advance_after_handoff: Mutex<Option<Duration>>,
}

impl ProofTransport {
    /// Route a call to its harness: the first `short_deadline_calls` calls
    /// carry the scenario's own deadline, the rest ride the roomy harness.
    fn routed(&self) -> &HttpClientHarness {
        let mut current = self.short_remaining.load(Ordering::SeqCst);
        while current != 0 {
            if self
                .short_remaining
                .compare_exchange_weak(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return &self.inner;
            }
            current = self.short_remaining.load(Ordering::SeqCst);
        }
        &self.routine
    }

    fn new(
        inner: HttpClientHarness,
        routine: HttpClientHarness,
        clock: Arc<FakeTime>,
        advance_before_handoff: Duration,
        advance_after_handoff: Duration,
        short_deadline_calls: usize,
    ) -> Self {
        Self {
            inner,
            routine,
            short_remaining: AtomicUsize::new(short_deadline_calls),
            clock,
            advance_before_handoff: Mutex::new(
                (!advance_before_handoff.is_zero()).then_some(advance_before_handoff),
            ),
            advance_after_handoff: Mutex::new(
                (!advance_after_handoff.is_zero()).then_some(advance_after_handoff),
            ),
        }
    }

    fn advance_before_handoff(&self) {
        if let Some(by) = self
            .advance_before_handoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            self.clock.advance(by);
        }
    }

    fn take_after_handoff(&self) -> Option<Duration> {
        self.advance_after_handoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

impl Transport for ProofTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.routed().send(request).await
    }

    fn send_observed<'a>(
        &'a self,
        request: &'a HttpRequest,
        handoff: Box<dyn FnOnce() -> Result<(), HttpError> + Send + 'a>,
        observe: Box<dyn FnOnce(HttpResponse) + Send + 'a>,
    ) -> impl Future<Output = Result<HttpResponse, HttpError>> + Send + 'a {
        self.advance_before_handoff();
        let after = self.take_after_handoff();
        let clock = Arc::clone(&self.clock);
        let harness = self.routed();
        let delayed_handoff = Box::new(move || {
            handoff()?;
            if let Some(by) = after {
                clock.advance(by);
            }
            Ok(())
        });
        Transport::send_observed(harness, request, delayed_handoff, observe)
    }
}

struct ScenarioTiming {
    sleep_mode: SleepMode,
    advance_before_handoff: Duration,
    advance_after_handoff: Duration,
    /// Optional short request timeout and how many initial calls in flight
    /// order receive it; every other call rides the production timeout so a
    /// loaded machine cannot race a complete reply's body past a short
    /// deadline.
    short_deadline: Option<(Duration, usize)>,
}

struct Scenario {
    outbound: Arc<dyn Outbound>,
    server: LoopbackServer,
    clock: Arc<FakeTime>,
    context: Arc<CallContext>,
    records: Arc<Mutex<Vec<SendRecord>>>,
    deadline_control: Arc<DeadlineControl>,
    /// The egress place derived from the instance database: where the tally
    /// records live.
    place: PathBuf,
    _directory: TempDir,
}

impl Scenario {
    fn new(
        label: &str,
        destination: Destination,
        replies: impl IntoIterator<Item = LoopbackReply>,
        egress: bool,
    ) -> Self {
        Self::build(
            label,
            destination,
            replies,
            egress,
            ScenarioTiming {
                sleep_mode: SleepMode::Logical,
                advance_before_handoff: Duration::ZERO,
                advance_after_handoff: Duration::ZERO,
                short_deadline: None,
            },
        )
    }

    fn new_with_short_timeout(
        label: &str,
        destination: Destination,
        replies: impl IntoIterator<Item = LoopbackReply>,
        timeout: Duration,
        short_deadline_calls: usize,
        egress: bool,
    ) -> Self {
        Self::build(
            label,
            destination,
            replies,
            egress,
            ScenarioTiming {
                sleep_mode: SleepMode::Logical,
                advance_before_handoff: Duration::ZERO,
                advance_after_handoff: Duration::ZERO,
                short_deadline: Some((timeout, short_deadline_calls)),
            },
        )
    }

    fn new_wire_spacing(
        label: &str,
        destination: Destination,
        replies: impl IntoIterator<Item = LoopbackReply>,
    ) -> Self {
        Self::build(
            label,
            destination,
            replies,
            true,
            ScenarioTiming {
                sleep_mode: SleepMode::Wire,
                advance_before_handoff: Duration::ZERO,
                advance_after_handoff: Duration::ZERO,
                short_deadline: None,
            },
        )
    }

    fn new_sync(
        label: &str,
        destination: Destination,
        replies: impl IntoIterator<Item = LoopbackReply>,
    ) -> Self {
        let scenario = Self::build(
            label,
            destination,
            replies,
            true,
            ScenarioTiming {
                sleep_mode: SleepMode::Deadline,
                advance_before_handoff: Duration::ZERO,
                advance_after_handoff: Duration::ZERO,
                short_deadline: None,
            },
        );
        scenario.context.active_sync.store(1, Ordering::SeqCst);
        scenario
    }

    fn new_short_deadline(
        label: &str,
        destination: Destination,
        replies: impl IntoIterator<Item = LoopbackReply>,
        short_deadline: Option<(Duration, usize)>,
    ) -> Self {
        Self::build(
            label,
            destination,
            replies,
            true,
            ScenarioTiming {
                sleep_mode: SleepMode::ShortDeadline,
                advance_before_handoff: Duration::ZERO,
                advance_after_handoff: Duration::ZERO,
                short_deadline,
            },
        )
    }

    fn new_deadline(
        label: &str,
        destination: Destination,
        replies: impl IntoIterator<Item = LoopbackReply>,
    ) -> Self {
        Self::build(
            label,
            destination,
            replies,
            true,
            ScenarioTiming {
                sleep_mode: SleepMode::ControlledDeadline,
                advance_before_handoff: Duration::ZERO,
                advance_after_handoff: Duration::ZERO,
                short_deadline: None,
            },
        )
    }

    fn new_stale_reservation(
        label: &str,
        destination: Destination,
        replies: impl IntoIterator<Item = LoopbackReply>,
        advance_before_handoff: Duration,
    ) -> Self {
        Self::build(
            label,
            destination,
            replies,
            true,
            ScenarioTiming {
                sleep_mode: SleepMode::Logical,
                advance_before_handoff,
                advance_after_handoff: Duration::ZERO,
                short_deadline: None,
            },
        )
    }

    fn new_handoff_lag(
        label: &str,
        destination: Destination,
        replies: impl IntoIterator<Item = LoopbackReply>,
        timeout: Duration,
        advance_after_handoff: Duration,
    ) -> Self {
        Self::build(
            label,
            destination,
            replies,
            true,
            ScenarioTiming {
                sleep_mode: SleepMode::Logical,
                advance_before_handoff: Duration::ZERO,
                advance_after_handoff,
                short_deadline: Some((timeout, 1)),
            },
        )
    }

    fn build(
        label: &str,
        destination: Destination,
        replies: impl IntoIterator<Item = LoopbackReply>,
        egress: bool,
        timing: ScenarioTiming,
    ) -> Self {
        let ScenarioTiming {
            sleep_mode,
            advance_before_handoff,
            advance_after_handoff,
            short_deadline,
        } = timing;
        let directory = TempDir::new(label);
        let database = directory.0.join("iaam.sqlite");
        std::fs::write(&database, "").expect("database file written");
        let place = egress_directory_for(&database).expect("place derived");
        if egress {
            initialize_tally(&place);
        }
        let clock = FakeTime::new();
        clock.set_label(label);
        let context = CallContext::new();
        let records = Arc::new(Mutex::new(Vec::new()));
        let deadline_control = Arc::new(DeadlineControl::default());
        let wire_origin = Instant::now();
        let observed_clock = Arc::clone(&clock);
        let observed_context = Arc::clone(&context);
        let observed_records = Arc::clone(&records);
        let host = destination.base_url().to_owned();
        let server = LoopbackServer::start_observed(replies, move |target, status| {
            let method = method_for_target(target)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("unknown:{target}"));
            let pause_for = None;
            observed_records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(SendRecord {
                    logical_at: observed_clock.logical_now(),
                    wire_at: Instant::now().saturating_duration_since(wire_origin),
                    host: host.to_owned(),
                    method,
                    sync: observed_context.active_sync.load(Ordering::SeqCst),
                    call: observed_context.active_call.load(Ordering::SeqCst),
                    status,
                    instrument_not_found: status == 404
                        && matches!(destination, Destination::TinkoffProd | Destination::TinkoffSandbox)
                        && target == "/tinkoff.public.invest.api.contract.v1.InstrumentsService/GetInstrumentBy",
                    pause_for,
                });
            observed_context.arrivals.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap_or_else(|error| panic!("start loopback server: {error}"));
        let (timed, short_deadline_calls) = match short_deadline {
            Some((timeout, calls)) => {
                (HttpClientHarness::new(&server).with_timeout(timeout), calls)
            }
            None => (HttpClientHarness::new(&server), 0),
        };
        // A complete reply's body must survive a loaded machine: every routine
        // call rides the production timeout, never a scenario's short deadline.
        let routine = HttpClientHarness::new(&server);
        let transport = ProofTransport::new(
            timed,
            routine,
            Arc::clone(&clock),
            advance_before_handoff,
            advance_after_handoff,
            short_deadline_calls,
        );
        let sleeper: Arc<dyn Sleeper> = match sleep_mode {
            SleepMode::Wire => Arc::new(WireSleeper {
                clock: Arc::clone(&clock),
            }),
            SleepMode::Deadline => Arc::new(DeadlineSleeper {
                clock: Arc::clone(&clock),
            }),
            SleepMode::ControlledDeadline => Arc::new(ControlledDeadlineSleeper {
                clock: Arc::clone(&clock),
                control: Arc::clone(&deadline_control),
            }),
            SleepMode::ShortDeadline => Arc::new(ShortDeadlineSleeper {
                clock: Arc::clone(&clock),
            }),
            SleepMode::Logical => Arc::clone(&clock) as Arc<dyn Sleeper>,
        };
        let gateway = Gateway::with_parts_for_database(
            transport,
            BUDGETS,
            Arc::clone(&clock) as Arc<dyn Clock>,
            sleeper,
            if egress {
                BrokerEgress::On
            } else {
                BrokerEgress::Off
            },
            &database,
        )
        .unwrap_or_else(|error| panic!("build proof gateway: {error}"));
        let outbound = Arc::new(ObservedOutbound {
            gateway: Arc::new(gateway),
            context: Arc::clone(&context),
        });
        Self {
            outbound,
            server,
            clock,
            context,
            records,
            deadline_control,
            place,
            _directory: directory,
        }
    }

    fn records(&self) -> Vec<SendRecord> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn remember_last_pause(&self, error: &GatewayError) -> Duration {
        let pause = error
            .retry_after()
            .unwrap_or_else(|| panic!("broker refusal carried no duration: {error:?}"));
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let last = records
            .last_mut()
            .unwrap_or_else(|| panic!("broker refusal had no wire arrival: {error:?}"));
        assert_eq!(last.status, 429, "pause attached to a non-429 record");
        last.pause_for = Some(pause);
        pause
    }

    fn arm_deadline(&self) {
        self.deadline_control.armed.store(true, Ordering::SeqCst);
    }

    fn release_deadline(&self) {
        self.deadline_control.release.notify_one();
    }

    fn locally_refused(&self) -> usize {
        self.context.locally_refused.load(Ordering::SeqCst)
    }

    fn measured(&self, wire_max_second: Option<usize>) -> Measurements {
        measure(&self.records(), self.locally_refused(), wire_max_second)
            .unwrap_or_else(|error| panic!("measure loopback arrivals: {error}"))
    }

    fn wire_max_second(&self) -> usize {
        let records = self.records();
        let references: Vec<_> = records.iter().collect();
        max_window_by(&references, Duration::from_secs(1), |record| record.wire_at)
    }

    fn verify_and_print(
        &self,
        mode: &str,
        endpoint: Destination,
        wire_max_second: Option<usize>,
    ) -> Measurements {
        let measured = self.measured(wire_max_second);
        assert_within_ceilings(mode, &measured);
        print_row(mode, endpoint.base_url(), &measured);
        measured
    }
}

fn direct_request(destination: Destination, path: &str) -> HttpRequest {
    HttpRequest::post(destination, path, RequestBody::Json("{}".to_owned()))
        .idempotent()
        .with_request_allowance(RequestAllowance::new(BROKER_SYNC_REQUEST_CEILING))
}

fn direct_path(destination: Destination) -> &'static str {
    match destination {
        Destination::TinkoffProd | Destination::TinkoffSandbox => {
            "/tinkoff.public.invest.api.contract.v1.OperationsService/GetOperationsByCursor"
        }
        Destination::FinamApi => "/v1/accounts/account",
        Destination::MoexIss
        | Destination::CbrScripts
        | Destination::CbrDailyInfo
        | Destination::TinvestContract => panic!("not a broker endpoint"),
    }
}

async fn direct_send(
    scenario: &Scenario,
    destination: Destination,
) -> Result<HttpResponse, GatewayError> {
    let request = direct_request(destination, direct_path(destination));
    scenario.outbound.send(&request, None).await
}

async fn assert_refused_until_boundary(
    scenario: &Scenario,
    destination: Destination,
    duration: Duration,
    label: &str,
) {
    let instant = Duration::from_nanos(1);
    assert!(duration > instant, "{label}: duration is not positive");
    scenario.clock.advance(duration - instant);
    let before = scenario.server.requests_received();
    let refused = match direct_send(scenario, destination).await {
        Err(refused) => refused,
        Ok(response) => panic!(
            "{label}: one instant before the boundary reached the wire: {response:?}; accepted={}; targets={:?}",
            scenario.server.connections_accepted(),
            scenario.server.request_targets()
        ),
    };
    assert_eq!(
        refused.retry_after(),
        Some(instant),
        "{label}: the refusal did not preserve the exact boundary; accepted={}; targets={:?}",
        scenario.server.connections_accepted(),
        scenario.server.request_targets()
    );
    assert_eq!(
        scenario.server.requests_received(),
        before,
        "{label}: a request departed before the boundary; accepted={}; targets={:?}",
        scenario.server.connections_accepted(),
        scenario.server.request_targets()
    );

    scenario.clock.advance(instant);
    direct_send(scenario, destination)
        .await
        .unwrap_or_else(|error| {
            let received = scenario.server.requests_received();
            let state = if received == before {
                "exact boundary stayed closed"
            } else {
                "request after the reopened boundary failed in transport"
            };
            panic!(
                "{label}: {state}: {error}; received={received}; accepted={}; targets={:?}",
                scenario.server.connections_accepted(),
                scenario.server.request_targets()
            )
        });
    assert_eq!(
        scenario.server.requests_received(),
        before + 1,
        "{label}: exact boundary did not reach the wire; accepted={}; targets={:?}",
        scenario.server.connections_accepted(),
        scenario.server.request_targets()
    );
}

async fn exercise_wire_spacing(destination: Destination) -> Scenario {
    let scenario = Scenario::new_wire_spacing(
        "wire-spacing",
        destination,
        [
            LoopbackReply::complete(200, "{}"),
            LoopbackReply::complete(200, "{}"),
        ],
    );
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("first wire-spaced send: {error}"));
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("second wire-spaced send: {error}"));
    assert_eq!(scenario.server.requests_received(), 2);
    assert_eq!(
        scenario.wire_max_second(),
        1,
        "loopback received two requests inside one real second"
    );
    scenario
}

fn token() -> BrokerToken {
    let key = Key::from_bytes([7; 32]);
    open(&key, &seal(&key, "invented-proof-token"))
        .unwrap_or_else(|error| panic!("invented token: {error}"))
}

fn dictionary(broker: &str) -> OperationKindDictionary {
    let (_, rows) = seed_for(broker).unwrap_or_else(|| panic!("dictionary seed for {broker}"));
    let (dictionary, unreadable) = OperationKindDictionary::build(rows.iter().copied());
    assert!(
        unreadable.is_empty(),
        "unreadable dictionary rows: {unreadable:?}"
    );
    dictionary
}

struct FixedAppClock;

impl AppClock for FixedAppClock {
    fn today(&self) -> Date {
        date!(2026 - 01 - 01)
    }
}

async fn services() -> (AppServices, Principal, AccountId) {
    let raw = SqliteStore::open_in_memory().unwrap_or_else(|error| panic!("memory store: {error}"));
    let adapter = Arc::new(SqliteAdapter::new(raw));
    let services = AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedAppClock),
    );
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    services
        .store
        .upsert_account(
            owner,
            iaam_app::ports::AccountView {
                id: account,
                title: "Proof account".to_owned(),
                institution: Some("Invented broker".to_owned()),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("seed proof account: {error}"));
    let principal = Principal {
        token_id: uuid::Uuid::new_v4(),
        owner,
        scope: Scope::Owner,
    };
    (services, principal, account)
}

async fn exercise_permanent_refusal(destination: Destination) -> Scenario {
    let scenario = Scenario::new(
        "permanent-refusal",
        destination,
        [
            LoopbackReply::complete(400, "refused"),
            LoopbackReply::complete(400, "refused"),
            LoopbackReply::complete(400, "refused"),
            LoopbackReply::complete(200, "{}"),
        ],
        true,
    );
    for _ in 0..3 {
        let refusal = direct_send(&scenario, destination)
            .await
            .expect_err("permanent refusal returned");
        assert!(matches!(
            refusal,
            GatewayError::Rejected { status: 400, .. }
        ));
    }
    let closed = direct_send(&scenario, destination)
        .await
        .expect_err("three refusals close the endpoint");
    let closure = closed
        .retry_after()
        .unwrap_or_else(|| panic!("closure carried no duration: {closed:?}"));
    assert_eq!(closure, CLOSURE);
    assert_refused_until_boundary(&scenario, destination, closure, "permanent closure").await;
    assert_eq!(scenario.server.requests_received(), 4);
    assert!(scenario.locally_refused() >= 2);
    scenario
}

async fn exercise_rate_limit(
    label: &str,
    destination: Destination,
    reply: LoopbackReply,
    expected_pause: Duration,
) -> Scenario {
    let scenario = Scenario::new_short_deadline(
        label,
        destination,
        [reply, LoopbackReply::complete(200, "{}")],
        None,
    );
    let request = direct_request(destination, direct_path(destination));
    let refused = scenario
        .outbound
        .send(
            &request,
            Some(scenario.clock.now() + MINUTE + SHORT_CALL_WINDOW),
        )
        .await
        .expect_err("429 pause cannot fit the caller's remaining five seconds");
    let pause = scenario.remember_last_pause(&refused);
    assert_eq!(pause, expected_pause, "{label}: parsed pause");
    assert_refused_until_boundary(&scenario, destination, pause, label).await;
    assert_eq!(scenario.server.requests_received(), 2);
    assert!(scenario.locally_refused() >= 1);
    scenario
}

async fn exercise_body_rate_limit(label: &str, reply: LoopbackReply) -> Scenario {
    let scenario = Scenario::new_short_deadline(
        label,
        Destination::FinamApi,
        [reply, LoopbackReply::complete(200, "{}")],
        Some((Duration::from_millis(40), 1)),
    );
    let request = direct_request(Destination::FinamApi, direct_path(Destination::FinamApi));
    let refused = scenario
        .outbound
        .send(
            &request,
            Some(scenario.clock.now() + MINUTE + SHORT_CALL_WINDOW),
        )
        .await
        .expect_err("429 status survives the body failure and cannot fit the deadline");
    let pause = scenario.remember_last_pause(&refused);
    assert_eq!(pause, MINUTE, "{label}: parsed pause");
    assert_refused_until_boundary(&scenario, Destination::FinamApi, pause, label).await;
    assert_eq!(scenario.server.requests_received(), 2);
    assert!(scenario.locally_refused() >= 1);
    scenario
}

async fn exercise_rate_limit_closure() -> Scenario {
    let destination = Destination::TinkoffProd;
    let scenario = Scenario::new(
        "rate-limit-closure",
        destination,
        [
            LoopbackReply::complete(429, "limited"),
            LoopbackReply::complete(429, "limited"),
            LoopbackReply::complete(200, "{}"),
        ],
        true,
    );
    let first = direct_send(&scenario, destination)
        .await
        .expect_err("first 429 pauses");
    let first_pause = scenario.remember_last_pause(&first);
    assert_eq!(first_pause, MINUTE);
    scenario.clock.advance(first_pause);

    let second = direct_send(&scenario, destination)
        .await
        .expect_err("second 429 closes");
    let closure = scenario.remember_last_pause(&second);
    assert_eq!(closure, CLOSURE);
    assert_refused_until_boundary(&scenario, destination, closure, "rate-limit closure").await;
    assert_eq!(scenario.server.requests_received(), 3);
    scenario
}

async fn exercise_finam_renewal() -> Scenario {
    let scenario = Scenario::new(
        "finam-renewal",
        Destination::FinamApi,
        [
            LoopbackReply::complete(200, r#"{"token":"session-a"}"#),
            LoopbackReply::complete(401, "expired"),
            LoopbackReply::complete(200, r#"{"token":"session-b"}"#),
            LoopbackReply::complete(401, "expired"),
            LoopbackReply::complete(401, "expired"),
        ],
        true,
    );
    let client = FinamClient::new(token(), Arc::clone(&scenario.outbound));
    for _ in 0..2 {
        let _ = client
            .get_account_ids(&RequestAllowance::new(BROKER_SYNC_REQUEST_CEILING))
            .await;
    }
    assert_eq!(scenario.server.requests_received(), 5);
    assert!(scenario.locally_refused() >= 1);
    scenario
}

async fn exercise_transient(
    label: &str,
    reply: LoopbackReply,
    expected_requests: usize,
    short_timeout: Option<Duration>,
) -> Scenario {
    let replies = std::iter::repeat_n(reply, 3);
    let scenario = match short_timeout {
        Some(timeout) => Scenario::new_with_short_timeout(
            label,
            Destination::TinkoffProd,
            replies,
            timeout,
            expected_requests,
            true,
        ),
        None => Scenario::new(label, Destination::TinkoffProd, replies, true),
    };
    let result = direct_send(&scenario, Destination::TinkoffProd).await;
    assert!(result.is_err(), "transient failure unexpectedly succeeded");
    assert_eq!(scenario.server.requests_received(), expected_requests);
    scenario
}

async fn exercise_redirects() -> (Scenario, Scenario) {
    let same = Scenario::new(
        "same-host-redirect",
        Destination::TinkoffProd,
        [
            LoopbackReply::redirect(307, direct_path(Destination::TinkoffProd)),
            LoopbackReply::redirect(307, direct_path(Destination::TinkoffProd)),
            LoopbackReply::complete(200, "followed"),
        ],
        true,
    );
    let _ = direct_send(&same, Destination::TinkoffProd).await;
    assert_eq!(same.server.requests_received(), 1);

    let cross_target = LoopbackServer::start([LoopbackReply::complete(200, "leaked")])
        .unwrap_or_else(|error| panic!("cross-host loopback: {error}"));
    let cross = Scenario::new(
        "cross-host-redirect",
        Destination::TinkoffSandbox,
        [LoopbackReply::redirect(
            307,
            &format!("{}/leaked", cross_target.base_url()),
        )],
        true,
    );
    let _ = direct_send(&cross, Destination::TinkoffSandbox).await;
    assert_eq!(cross.server.requests_received(), 1);
    assert_eq!(cross_target.requests_received(), 0);
    drop(cross_target);
    (same, cross)
}

// Invented spare server allowance cannot replenish any local ceiling.
fn spare_server_allowance(reply: LoopbackReply) -> LoopbackReply {
    reply
        .with_header("x-ratelimit-limit", "1000000")
        .with_header("x-ratelimit-remaining", "999999")
        .with_header("x-ratelimit-reset", "1")
}

async fn exercise_daily_ceiling() -> Scenario {
    let scenario = Scenario::new(
        "rolling-day",
        Destination::TinkoffSandbox,
        std::iter::repeat_n(
            spare_server_allowance(LoopbackReply::complete(200, "{}")),
            DAILY_CEILING + 1,
        ),
        true,
    );
    for index in 0..DAILY_CEILING {
        direct_send(&scenario, Destination::TinkoffSandbox)
            .await
            .unwrap_or_else(|error| panic!("send {index} was refused before the ceiling: {error}"));
    }
    let refused = direct_send(&scenario, Destination::TinkoffSandbox)
        .await
        .expect_err("send 1001 must be refused");
    let reset = match refused {
        GatewayError::DailyCeiling {
            ceiling: 1_000,
            retry_after,
            ..
        } => retry_after,
        other => panic!("send 1001 had the wrong refusal: {other:?}"),
    };
    let records = scenario.records();
    assert_eq!(records.len(), DAILY_CEILING);
    let span = records
        .last()
        .zip(records.first())
        .map(|(last, first)| last.logical_at.saturating_sub(first.logical_at))
        .unwrap_or(Duration::ZERO);
    assert!(
        span < DAY,
        "the proof did not reach the ceiling inside 24 hours"
    );
    assert_refused_until_boundary(
        &scenario,
        Destination::TinkoffSandbox,
        reset,
        "rolling 24-hour ceiling",
    )
    .await;
    assert_eq!(scenario.records().len(), DAILY_CEILING + 1);
    scenario
}

async fn exercise_instrument_not_found(destination: Destination) -> Scenario {
    let scenario = Scenario::new(
        "instrument-not-found",
        destination,
        (0..4)
            .map(|_| {
                LoopbackReply::complete(404, r#"{"message":"invented UID not found"}"#)
                    .with_header("x-ratelimit-reset", "2")
                    .with_header("x-ratelimit-remaining", "199")
            })
            .chain([LoopbackReply::complete(200, "{}")]),
        true,
    );
    let path = "/tinkoff.public.invest.api.contract.v1.InstrumentsService/GetInstrumentBy";
    for _ in 0..4 {
        let refusal = scenario
            .outbound
            .send(&direct_request(destination, path), None)
            .await
            .expect_err("unknown instrument remains a row refusal");
        assert!(matches!(
            refusal,
            GatewayError::Rejected { status: 404, .. }
        ));
    }
    direct_send(&scenario, destination)
        .await
        .expect("instrument misses do not close the host");
    assert_eq!(scenario.server.requests_received(), 5);
    assert_eq!(scenario.locally_refused(), 0);
    scenario
}

struct EmptySplitRegister;

#[async_trait::async_trait]
impl iaam_app::ports::OutboundHttp for EmptySplitRegister {
    async fn send(
        &self,
        request: HttpRequest,
    ) -> Result<iaam_app::ports::OutboundResponse, iaam_app::error::AppError> {
        assert_eq!(request.destination(), Destination::MoexIss);
        Ok(iaam_app::ports::OutboundResponse {
            status: 200,
            body: br#"{"splits":{"columns":["tradedate","secid","before","after"],"data":[]}}"#
                .to_vec(),
            raw_hash: String::new(),
        })
    }
}

async fn exercise_tinkoff_retry_sync() -> Scenario {
    let scenario = Scenario::new_sync(
        "tinkoff-retry-sync",
        Destination::TinkoffProd,
        [
            LoopbackReply::complete(200, r#"{"accounts":[{"id":"account"}]}"#),
            LoopbackReply::complete(429, r#"{"message":"invented short pause"}"#)
                .with_header("Retry-After", "2"),
            LoopbackReply::complete(200, r#"{"hasNext":false,"items":[]}"#),
            LoopbackReply::complete(200, r#"{"positions":[]}"#),
        ],
    );
    let (mut services, principal, account) = services().await;
    // This proof governs broker hosts; supply the independent public input
    // off the broker wire so the broker's four measured sends are unchanged.
    services.http = Arc::new(EmptySplitRegister);
    let channel = TinkoffChannel::new(
        TinkoffClient::new(Environment::Prod, token(), Arc::clone(&scenario.outbound)),
        SourceId::new_random(),
        dictionary("tinkoff"),
        Arc::clone(&services.directory),
    );
    let outcome = iaam_app::sync::sync_broker(
        &services,
        &principal,
        &channel,
        BrokerSyncRequest {
            broker_code: iaam_store::documents::BrokerCode::parse("tinkoff").expect("broker code"),
            account,
            from: date!(2026 - 01 - 01),
            to: date!(2026 - 12 - 31),
        },
    )
    .await
    .expect("one short broker pause fits the sync deadline");
    assert_eq!(outcome.set_aside, 0);
    let records = scenario.records();
    assert_eq!(records.len(), 4, "one retry only: {records:?}");
    assert_eq!(records[1].status, 429);
    assert_eq!(
        records[1].call, records[2].call,
        "same logical request retries"
    );
    assert!(
        records[2].logical_at.saturating_sub(records[1].logical_at) >= MINUTE,
        "Retry-After 2 cannot shorten the durable sixty-second floor: {records:?}"
    );
    assert_eq!(scenario.locally_refused(), 0);
    scenario
}

async fn exercise_tinkoff_sync() -> Scenario {
    let mut replies = Vec::with_capacity(BROKER_SYNC_REQUEST_CEILING as usize);
    replies.push(LoopbackReply::complete(
        200,
        r#"{"accounts":[{"id":"account"}]}"#,
    ));
    for cursor in 1..BROKER_SYNC_REQUEST_CEILING {
        replies.push(LoopbackReply::complete(
            200,
            format!("{{\"hasNext\":true,\"nextCursor\":\"cursor-{cursor}\",\"items\":[]}}"),
        ));
    }
    let scenario = Scenario::new_sync("tinkoff-real-sync", Destination::TinkoffProd, replies);
    let client = TinkoffClient::new(Environment::Prod, token(), Arc::clone(&scenario.outbound));
    let (services, principal, account) = services().await;
    let channel = TinkoffChannel::new(
        client,
        SourceId::new_random(),
        dictionary("tinkoff"),
        Arc::clone(&services.directory),
    );
    let result = iaam_app::sync::sync_broker(
        &services,
        &principal,
        &channel,
        BrokerSyncRequest {
            broker_code: iaam_store::documents::BrokerCode::parse("tinkoff")
                .unwrap_or_else(|| panic!("tinkoff broker code")),
            account,
            from: date!(2026 - 01 - 01),
            to: date!(2026 - 12 - 31),
        },
    )
    .await;
    assert!(result.is_err(), "endless T-Invest pages completed a sync");
    assert_eq!(
        scenario.server.requests_received(),
        BROKER_SYNC_REQUEST_CEILING as usize,
        "real T-Invest sync stopped early: {result:?}; accepted={}; targets={:?}; local={}",
        scenario.server.connections_accepted(),
        scenario.server.request_targets(),
        scenario.locally_refused()
    );
    assert!(scenario.locally_refused() >= 1);
    scenario
}

fn script_finam_intervals(replies: &mut Vec<LoopbackReply>, full_page: &str, from: Date, to: Date) {
    if replies.len() >= BROKER_SYNC_REQUEST_CEILING as usize {
        return;
    }
    if from == to {
        replies.push(LoopbackReply::complete(200, r#"{"transactions":[]}"#));
        return;
    }
    replies.push(LoopbackReply::complete(200, full_page.to_owned()));
    let whole_days = (to - from).whole_days();
    let middle = from + time::Duration::days(whole_days / 2);
    script_finam_intervals(replies, full_page, from, middle);
    if replies.len() >= BROKER_SYNC_REQUEST_CEILING as usize {
        return;
    }
    let after_middle = middle
        .next_day()
        .unwrap_or_else(|| panic!("proof Finam split has a next day"));
    script_finam_intervals(replies, full_page, after_middle, to);
}

async fn exercise_finam_sync() -> Scenario {
    let full_page = format!(
        "{{\"transactions\":[{}]}}",
        std::iter::repeat_n("{}", 1_000)
            .collect::<Vec<_>>()
            .join(",")
    );
    let mut replies = Vec::with_capacity(BROKER_SYNC_REQUEST_CEILING as usize);
    replies.push(LoopbackReply::complete(200, r#"{"token":"session-proof"}"#));
    replies.push(LoopbackReply::complete(
        200,
        r#"{"account_ids":["account"]}"#,
    ));
    script_finam_intervals(
        &mut replies,
        &full_page,
        date!(2026 - 01 - 01),
        date!(2026 - 12 - 31),
    );
    let scenario = Scenario::new_sync("finam-real-sync", Destination::FinamApi, replies);
    let client = FinamClient::new(token(), Arc::clone(&scenario.outbound));
    let (services, principal, account) = services().await;
    // The real instrument directory of the instance: this proof never
    // reaches a symbol, so the directory is never asked.
    let channel = FinamChannel::new(
        client,
        SourceId::new_random(),
        dictionary("finam"),
        Arc::clone(&services.directory),
    );
    let result = iaam_app::sync::sync_broker(
        &services,
        &principal,
        &channel,
        BrokerSyncRequest {
            broker_code: iaam_store::documents::BrokerCode::parse("finam")
                .unwrap_or_else(|| panic!("finam broker code")),
            account,
            from: date!(2026 - 01 - 01),
            to: date!(2026 - 12 - 31),
        },
    )
    .await;
    assert!(result.is_err(), "endless Finam pages completed a sync");
    assert_eq!(
        scenario.server.requests_received(),
        BROKER_SYNC_REQUEST_CEILING as usize,
        "real Finam sync stopped early: {result:?}; accepted={}; targets={:?}; local={}",
        scenario.server.connections_accepted(),
        scenario.server.request_targets(),
        scenario.locally_refused()
    );
    assert!(scenario.locally_refused() >= 1);
    scenario
}

async fn exercise_concurrent_callers() -> Scenario {
    let scenario = Scenario::new(
        "concurrent-callers",
        Destination::TinkoffProd,
        [
            LoopbackReply::held(200, "{}"),
            LoopbackReply::complete(200, "{}"),
        ],
        true,
    );
    let first_outbound = Arc::clone(&scenario.outbound);
    let first = tokio::spawn(async move {
        let request = direct_request(
            Destination::TinkoffProd,
            direct_path(Destination::TinkoffProd),
        );
        first_outbound.send(&request, None).await
    });
    wait_for_arrivals(&scenario, 1).await;

    let second_started = Arc::new(AtomicBool::new(false));
    let task_started = Arc::clone(&second_started);
    let second_outbound = Arc::clone(&scenario.outbound);
    let second = tokio::spawn(async move {
        task_started.store(true, Ordering::SeqCst);
        let request = direct_request(
            Destination::TinkoffProd,
            direct_path(Destination::TinkoffProd),
        );
        second_outbound.send(&request, None).await
    });
    while !second_started.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        scenario.server.requests_received(),
        1,
        "the second caller departed before the first status was committed"
    );
    scenario.server.release_one();
    first
        .await
        .unwrap_or_else(|error| panic!("first caller task: {error}"))
        .unwrap_or_else(|error| panic!("first caller: {error}"));
    second
        .await
        .unwrap_or_else(|error| panic!("second caller task: {error}"))
        .unwrap_or_else(|error| panic!("second caller: {error}"));
    let records = scenario.records();
    assert_eq!(records.len(), 2);
    assert!(records[1].logical_at.saturating_sub(records[0].logical_at) >= Duration::from_secs(1));
    scenario
}

async fn wait_for_arrivals(scenario: &Scenario, wanted: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if scenario.server.requests_received() >= wanted {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("loopback server did not receive {wanted} requests"));
}

async fn exercise_cancelled_caller() -> Scenario {
    let destination = Destination::TinkoffProd;
    let scenario = Scenario::new(
        "caller-cancelled",
        destination,
        [LoopbackReply::held(429, "late")],
        true,
    );
    let first_outbound = Arc::clone(&scenario.outbound);
    let first = tokio::spawn(async move {
        first_outbound
            .send(&direct_request(destination, direct_path(destination)), None)
            .await
    });
    wait_for_arrivals(&scenario, 1).await;
    first.abort();
    let _ = first.await;

    let next_outbound = Arc::clone(&scenario.outbound);
    let next = tokio::spawn(async move {
        next_outbound
            .send(&direct_request(destination, direct_path(destination)), None)
            .await
    });
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        scenario.server.requests_received(),
        1,
        "a new request departed while the cancelled attempt was unresolved"
    );
    scenario.server.release_one();
    let refused = next
        .await
        .unwrap_or_else(|error| panic!("next caller task: {error}"))
        .expect_err("the late 429 pauses the next caller");
    assert_eq!(scenario.remember_last_pause(&refused), MINUTE);
    assert_eq!(scenario.server.requests_received(), 1);
    scenario
}

async fn exercise_deadline_midflight() -> Scenario {
    let destination = Destination::TinkoffSandbox;
    let scenario = Scenario::new_deadline(
        "deadline-midflight",
        destination,
        [
            LoopbackReply::complete(200, "{}"),
            LoopbackReply::held(429, "late"),
        ],
    );
    scenario
        .outbound
        .send(&direct_request(destination, direct_path(destination)), None)
        .await
        .unwrap_or_else(|error| panic!("warm deadline lane: {error:?}"));
    scenario.clock.advance(Duration::from_secs(1));
    scenario.arm_deadline();

    let deadline = scenario.clock.now() + Duration::from_secs(1);
    let first_outbound = Arc::clone(&scenario.outbound);
    let first = tokio::spawn(async move {
        first_outbound
            .send(
                &direct_request(destination, direct_path(destination)),
                Some(deadline),
            )
            .await
    });
    wait_for_arrivals(&scenario, 2).await;
    scenario.release_deadline();
    let deadline_error = first
        .await
        .unwrap_or_else(|error| panic!("deadline caller task: {error}"))
        .expect_err("the caller deadline expires");
    assert!(matches!(
        deadline_error,
        GatewayError::DeadlineReached { .. }
    ));

    let next_outbound = Arc::clone(&scenario.outbound);
    let next = tokio::spawn(async move {
        next_outbound
            .send(&direct_request(destination, direct_path(destination)), None)
            .await
    });
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        scenario.server.requests_received(),
        2,
        "a new request departed while the deadline-cut attempt was unresolved"
    );
    scenario.server.release_one();
    let refused = next
        .await
        .unwrap_or_else(|error| panic!("post-deadline caller task: {error}"))
        .expect_err("the late 429 pauses the next caller");
    assert_eq!(scenario.remember_last_pause(&refused), MINUTE);
    assert_eq!(scenario.server.requests_received(), 2);
    scenario
}

async fn exercise_status_commit_panic() -> Scenario {
    let destination = Destination::FinamApi;
    let scenario = Scenario::new(
        "status-commit-panic",
        destination,
        [
            LoopbackReply::held(429, "limited").with_header("Retry-After", "600"),
            LoopbackReply::complete(200, "{}"),
        ],
        true,
    );
    let outbound = Arc::clone(&scenario.outbound);
    let first = tokio::spawn(async move {
        outbound
            .send(&direct_request(destination, direct_path(destination)), None)
            .await
    });
    wait_for_arrivals(&scenario, 1).await;
    scenario.clock.advance(Duration::from_secs(91));
    let next_outbound = Arc::clone(&scenario.outbound);
    let next = tokio::spawn(async move {
        next_outbound
            .send(&direct_request(destination, direct_path(destination)), None)
            .await
    });
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    scenario.clock.panic_next_boot_read();
    scenario.server.release_one();
    let failed = first
        .await
        .unwrap_or_else(|error| panic!("panic caller task: {error}"))
        .expect_err("the detached status commit panic is reported");
    assert!(matches!(failed, GatewayError::TallyUnavailable { .. }));

    let after_ninety_one = next
        .await
        .unwrap_or_else(|error| panic!("next lane holder task: {error}"))
        .expect_err("the next lane holder commits an unresolved one-hour closure");
    assert!(matches!(
        after_ninety_one,
        GatewayError::BrokerHostClosed {
            reason: "an earlier request has no committed status",
            retry_after,
            ..
        } if retry_after == UNRESOLVED_CLOSURE
    ));

    scenario.clock.advance(Duration::from_secs(600 - 91));
    let after_named_delay = direct_send(&scenario, destination)
        .await
        .expect_err("the lost 429 cannot shorten the unresolved one-hour closure");
    assert!(matches!(
        after_named_delay,
        GatewayError::BrokerHostClosed { retry_after, .. }
            if retry_after == UNRESOLVED_CLOSURE - Duration::from_secs(600 - 91)
    ));

    scenario.clock.change_boot("status-panic-boot-b");
    let rebooted = direct_send(&scenario, destination)
        .await
        .expect_err("reboot restarts the unresolved one-hour closure");
    assert!(matches!(
        rebooted,
        GatewayError::BrokerHostClosed { retry_after, .. } if retry_after == UNRESOLVED_CLOSURE
    ));
    scenario.clock.advance(CLOSURE);
    let after_thirty_minutes = direct_send(&scenario, destination)
        .await
        .expect_err("the rebooted unresolved closure exceeds thirty minutes");
    assert!(matches!(
        after_thirty_minutes,
        GatewayError::BrokerHostClosed { retry_after, .. } if retry_after == UNRESOLVED_CLOSURE - CLOSURE
    ));
    scenario.clock.advance(UNRESOLVED_CLOSURE - CLOSURE);
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("the rebooted unresolved hour did not expire: {error}"));
    assert_eq!(scenario.server.requests_received(), 2);
    scenario
}

async fn exercise_record_failure_latch() -> Scenario {
    let destination = Destination::TinkoffProd;
    let scenario = Scenario::new(
        "record-failure",
        destination,
        [
            LoopbackReply::held(429, "limited").with_header("Retry-After", "600"),
            LoopbackReply::complete(429, "limited"),
        ],
        true,
    );
    let outbound = Arc::clone(&scenario.outbound);
    let first = tokio::spawn(async move {
        outbound
            .send(&direct_request(destination, direct_path(destination)), None)
            .await
    });
    wait_for_arrivals(&scenario, 1).await;
    let obstruction = scenario.place.join("outbound-tally.tmp");
    std::fs::create_dir(&obstruction)
        .unwrap_or_else(|error| panic!("create tally obstruction: {error}"));
    scenario.server.release_one();
    let failed = first
        .await
        .unwrap_or_else(|error| panic!("record-failure caller task: {error}"))
        .expect_err("the 429 tally commit fails");
    assert!(matches!(failed, GatewayError::TallyUnavailable { .. }));
    std::fs::remove_dir(&obstruction)
        .unwrap_or_else(|error| panic!("remove tally obstruction: {error}"));

    let paused = direct_send(&scenario, destination)
        .await
        .expect_err("the latch persists the exact 429 before another handoff");
    assert_eq!(
        scenario.remember_last_pause(&paused),
        Duration::from_secs(600)
    );
    assert_eq!(
        scenario.server.requests_received(),
        1,
        "record failure allowed another wire departure"
    );

    scenario.clock.advance(Duration::from_secs(600));
    let second = direct_send(&scenario, destination)
        .await
        .expect_err("the second 429 closes the endpoint");
    assert_eq!(
        second
            .retry_after()
            .unwrap_or_else(|| panic!("second 429 had no closure delay: {second:?}")),
        CLOSURE
    );
    let closed = direct_send(&scenario, destination)
        .await
        .expect_err("the persisted second-429 closure refuses locally");
    assert!(matches!(closed, GatewayError::BrokerHostClosed { .. }));
    assert_eq!(scenario.server.requests_received(), 2);
    scenario
}

async fn exercise_lost_second_429() -> Scenario {
    let destination = Destination::TinkoffProd;
    let scenario = Scenario::new_short_deadline(
        "lost-second-429",
        destination,
        [
            LoopbackReply::complete(429, "limited").with_header("Retry-After", "60"),
            LoopbackReply::held(429, "limited").with_header("Retry-After", "600"),
        ],
        None,
    );
    let request = direct_request(destination, direct_path(destination));
    scenario
        .outbound
        .send(
            &request,
            Some(scenario.clock.now() + MINUTE + SHORT_CALL_WINDOW),
        )
        .await
        .expect_err("the first 429 pause cannot fit the caller's deadline");
    scenario.clock.advance(Duration::from_secs(60));

    let outbound = Arc::clone(&scenario.outbound);
    let second = tokio::spawn(async move {
        outbound
            .send(&direct_request(destination, direct_path(destination)), None)
            .await
    });
    wait_for_arrivals(&scenario, 2).await;
    let obstruction = scenario.place.join("outbound-tally.tmp");
    std::fs::create_dir(&obstruction)
        .unwrap_or_else(|error| panic!("create second-429 obstruction: {error}"));
    scenario.server.release_one();
    let failed = second
        .await
        .unwrap_or_else(|error| panic!("join second-429 caller: {error}"))
        .expect_err("the second 429 tally commit fails");
    assert!(matches!(failed, GatewayError::TallyUnavailable { .. }));
    std::fs::remove_dir(&obstruction)
        .unwrap_or_else(|error| panic!("remove second-429 obstruction: {error}"));

    let replayed = direct_send(&scenario, destination)
        .await
        .expect_err("the lost second 429 is replayed");
    assert!(matches!(
        replayed,
        GatewayError::BrokerHostPaused { retry_after, .. } if retry_after == CLOSURE
    ));
    let closed = direct_send(&scenario, destination)
        .await
        .expect_err("the two 429 responses close the endpoint");
    assert!(matches!(closed, GatewayError::BrokerHostClosed { .. }));
    assert_eq!(scenario.server.requests_received(), 2);
    scenario
}

async fn exercise_unresolved_boundary() -> Scenario {
    let destination = Destination::TinkoffSandbox;
    let scenario = Scenario::new_with_short_timeout(
        "unresolved-boundary",
        destination,
        [
            LoopbackReply::held(200, "never arrives"),
            LoopbackReply::complete(200, "{}"),
        ],
        Duration::from_millis(500),
        1,
        true,
    );
    let closed = direct_send(&scenario, destination)
        .await
        .expect_err("a request with no status is unresolved");
    let duration = match closed {
        GatewayError::BrokerHostClosed {
            reason: "an earlier request has no committed status",
            retry_after,
            ..
        } => retry_after,
        other => panic!("unknown outcome had the wrong refusal: {other:?}"),
    };
    assert_eq!(duration, Duration::from_secs(90));
    assert_refused_until_boundary(&scenario, destination, duration, "unresolved attempt").await;
    assert_eq!(scenario.server.requests_received(), 2);
    scenario
}

async fn exercise_stale_reservation() -> Scenario {
    let destination = Destination::FinamApi;
    let scenario = Scenario::new_stale_reservation(
        "stale-reservation",
        destination,
        [
            LoopbackReply::complete(200, "{}"),
            LoopbackReply::complete(200, "{}"),
        ],
        Duration::from_secs(7),
    );
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("stale-reservation first send: {error}"));
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("stale-reservation second send: {error}"));
    let records = scenario.records();
    assert_eq!(records.len(), 2);
    assert!(
        records[1].logical_at.saturating_sub(records[0].logical_at) >= Duration::from_secs(1),
        "the response-time status commit did not refresh spacing"
    );
    scenario
}

async fn exercise_delayed_handoff_minute() -> Scenario {
    let destination = Destination::TinkoffProd;
    let scenario = Scenario::new_stale_reservation(
        "handoff-delay-minute",
        destination,
        std::iter::repeat_n(LoopbackReply::complete(200, "{}"), 51),
        Duration::from_secs(61),
    );
    for attempt in 0..51 {
        direct_send(&scenario, destination)
            .await
            .unwrap_or_else(|error| panic!("handoff-delay-minute send {attempt}: {error}"));
    }
    scenario
}

async fn exercise_delayed_handoff_day() -> Scenario {
    let destination = Destination::TinkoffSandbox;
    let scenario = Scenario::new_stale_reservation(
        "handoff-delay-day",
        destination,
        std::iter::repeat_n(LoopbackReply::complete(200, "{}"), 1_001),
        Duration::from_secs(24 * 60 * 60 + 1),
    );
    for attempt in 0..1_000 {
        direct_send(&scenario, destination)
            .await
            .unwrap_or_else(|error| panic!("handoff-delay-day send {attempt}: {error}"));
    }
    let retry_after = match direct_send(&scenario, destination)
        .await
        .expect_err("the delayed first handoff still occupies the rolling day")
    {
        GatewayError::DailyCeiling { retry_after, .. } => retry_after,
        other => panic!("delayed handoff had the wrong daily refusal: {other:?}"),
    };
    scenario.clock.advance(retry_after);
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("handoff-delay-day boundary send: {error}"));
    scenario
}

async fn exercise_post_handoff_timeout() -> Scenario {
    let destination = Destination::TinkoffProd;
    let scenario = Scenario::new_handoff_lag(
        "post-handoff-timeout",
        destination,
        std::iter::once(LoopbackReply::held(200, "never")).chain(std::iter::repeat_n(
            LoopbackReply::complete(200, "{}"),
            DAILY_CEILING - 1,
        )),
        Duration::from_millis(50),
        DAY,
    );
    let unresolved = direct_send(&scenario, destination)
        .await
        .expect_err("a response timeout is unresolved");
    assert!(matches!(
        unresolved,
        GatewayError::BrokerHostClosed { retry_after, .. }
            if retry_after == Duration::from_secs(90)
    ));
    scenario.clock.advance(Duration::from_secs(90));
    for attempt in 0..DAILY_CEILING - 1 {
        direct_send(&scenario, destination)
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "post-handoff-timeout send {attempt}: {error}; expected={}; accepted={}; received={}; {}",
                    attempt + 2,
                    scenario.server.connections_accepted(),
                    scenario.server.requests_received(),
                    call_census(&scenario.records())
                );
            });
    }
    let refused = direct_send(&scenario, destination)
        .await
        .expect_err("the unknown outcome still occupies the rolling day");
    assert!(matches!(refused, GatewayError::DailyCeiling { .. }));
    assert_eq!(scenario.server.requests_received(), DAILY_CEILING);
    scenario
}

fn call_census(records: &[SendRecord]) -> String {
    let mut calls: std::collections::BTreeMap<u64, usize> = std::collections::BTreeMap::new();
    for record in records {
        *calls.entry(record.call).or_default() += 1;
    }
    let doubles: Vec<String> = calls
        .iter()
        .filter(|(_, count)| **count > 1)
        .map(|(call, count)| format!("{call}x{count}"))
        .collect();
    let mut summary = format!(
        "arrivals={} calls={} >once:[{}]",
        records.len(),
        calls.len(),
        doubles.join(" ")
    );
    if let Some((last_call, last_count)) = calls.iter().next_back().map(|kv| (*kv.0, *kv.1)) {
        let mirrored: Vec<String> = calls
            .iter()
            .rev()
            .take(3)
            .map(|(call, count)| format!("{call}x{count}"))
            .collect();
        summary = format!(
            "{summary}; last_call={last_call} last_count={last_count} tail:{}",
            mirrored.join(" ")
        );
    }
    summary
}

fn plant_pending_from_last_send(scenario: &Scenario, destination: Destination, budget_key: &str) {
    let path = scenario.place.join("outbound-tally");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read post-handoff tally: {error}"));
    let host = destination.base_url();
    let mut found = false;
    let mut lines = Vec::new();
    for line in text.lines() {
        let mut fields = line.split('\t').map(str::to_owned).collect::<Vec<_>>();
        if fields.first().is_some_and(|field| field == "host")
            && fields.get(1).is_some_and(|field| field == host)
        {
            assert_eq!(fields.len(), 13, "unexpected tally host record: {line:?}");
            let pending_since = fields[2].clone();
            assert_ne!(pending_since, "-", "host has no completed send to plant");
            fields[11] = pending_since;
            fields[12] = budget_key.to_owned();
            found = true;
        }
        lines.push(fields.join("\t"));
    }
    assert!(found, "tally has no host record for {host}");
    std::fs::write(&path, format!("{}\n", lines.join("\n")))
        .unwrap_or_else(|error| panic!("plant post-handoff pending record: {error}"));
}

async fn exercise_post_handoff_day() -> Scenario {
    let destination = Destination::TinkoffSandbox;
    let scenario = Scenario::new(
        "post-handoff-day",
        destination,
        std::iter::repeat_n(LoopbackReply::complete(200, "{}"), DAILY_CEILING),
        true,
    );
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("post-handoff-day initial send: {error}"));
    plant_pending_from_last_send(&scenario, destination, "OperationsService");
    scenario.clock.advance(DAY + Duration::from_secs(1));

    for attempt in 0..DAILY_CEILING - 1 {
        direct_send(&scenario, destination)
            .await
            .unwrap_or_else(|error| panic!("post-handoff-day send {attempt}: {error}"));
    }
    let refused = direct_send(&scenario, destination)
        .await
        .expect_err("the expired pending departure still occupies the rolling day");
    assert!(matches!(refused, GatewayError::DailyCeiling { .. }));
    assert_eq!(scenario.server.requests_received(), DAILY_CEILING);
    scenario
}

async fn exercise_empty_pair_ceiling() -> Scenario {
    let destination = Destination::FinamApi;
    let scenario = Scenario::new(
        "empty-pair",
        destination,
        [spare_server_allowance(LoopbackReply::complete(200, "{}"))],
        true,
    );
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("empty-pair initial send: {error}"));
    std::fs::write(scenario.place.join("outbound-tally"), "")
        .unwrap_or_else(|error| panic!("empty proof tally: {error}"));
    std::fs::write(scenario.place.join("outbound-tally-generation"), "")
        .unwrap_or_else(|error| panic!("empty proof generation: {error}"));

    let refused = direct_send(&scenario, destination)
        .await
        .expect_err("an empty pair starts at the day ceiling");
    assert!(matches!(
        refused,
        GatewayError::DailyCeiling { retry_after, .. } if retry_after == DAY
    ));
    assert_eq!(scenario.server.requests_received(), 1);
    scenario
}

async fn exercise_finam_path_aliases() -> Scenario {
    let scenario = Scenario::new(
        "finam-path-aliases",
        Destination::FinamApi,
        std::iter::empty(),
        true,
    );
    let mut paths = [
        "/v1/accounts/Main\\child",
        "/v1/accounts/%2e%2e",
        "/v1/accounts/%2e%2e/transactions",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    paths.extend(
        (0_u8..=0x1f)
            .chain([0x7f])
            .map(|byte| format!("/v1/accounts/Main{}child", char::from(byte))),
    );
    for path in paths {
        let refused = scenario
            .outbound
            .send(&direct_request(Destination::FinamApi, &path), None)
            .await
            .expect_err("an alias-shaped Finam path has no budget");
        assert!(matches!(refused, GatewayError::UnknownBudget { .. }));
    }
    assert_eq!(scenario.server.requests_received(), 0);
    scenario
}

async fn exercise_tally_truncation() -> Scenario {
    let destination = Destination::TinkoffProd;
    let scenario = Scenario::new(
        "tally-truncation",
        destination,
        [spare_server_allowance(LoopbackReply::complete(200, "{}"))],
        true,
    );
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("tally-truncation initial send: {error}"));
    std::fs::write(scenario.place.join("outbound-tally"), "")
        .unwrap_or_else(|error| panic!("truncate proof tally: {error}"));
    let refused = direct_send(&scenario, destination)
        .await
        .expect_err("a truncated committed tally is refused");
    assert!(matches!(refused, GatewayError::TallyCorrupt { .. }));
    assert_eq!(scenario.server.requests_received(), 1);
    scenario
}

async fn exercise_tally_rollback() -> Scenario {
    let destination = Destination::TinkoffSandbox;
    let scenario = Scenario::new(
        "tally-rollback",
        destination,
        [
            LoopbackReply::complete(200, "{}"),
            LoopbackReply::complete(200, "{}"),
        ],
        true,
    );
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("tally-rollback first send: {error}"));
    let tally_path = scenario.place.join("outbound-tally");
    let generation_path = scenario.place.join("outbound-tally-generation");
    let older_tally = std::fs::read(&tally_path)
        .unwrap_or_else(|error| panic!("read older proof tally: {error}"));
    let older_generation = std::fs::read(&generation_path)
        .unwrap_or_else(|error| panic!("read older proof generation: {error}"));
    direct_send(&scenario, destination)
        .await
        .unwrap_or_else(|error| panic!("tally-rollback second send: {error}"));
    std::fs::write(&tally_path, older_tally)
        .unwrap_or_else(|error| panic!("restore older proof tally: {error}"));
    std::fs::write(&generation_path, older_generation)
        .unwrap_or_else(|error| panic!("restore older proof generation: {error}"));
    let refused = direct_send(&scenario, destination)
        .await
        .expect_err("a matching tally-generation rollback is refused");
    assert!(matches!(refused, GatewayError::TallyCorrupt { .. }));
    assert_eq!(scenario.server.requests_received(), 2);
    scenario
}

async fn exercise_path_derived_budget() -> Scenario {
    let destination = Destination::TinkoffProd;
    let scenario = Scenario::new(
        "path-derived-budget",
        destination,
        std::iter::repeat_n(LoopbackReply::complete(200, "{}"), 26),
        true,
    );
    let users = direct_request(
        destination,
        "/tinkoff.public.invest.api.contract.v1.UsersService/GetAccounts",
    );
    for index in 0..26 {
        scenario
            .outbound
            .send(&users, None)
            .await
            .unwrap_or_else(|error| panic!("UsersService call {index} failed: {error}"));
    }
    let unknown = direct_request(
        destination,
        "/tinkoff.public.invest.api.contract.v1.InventedService/GetThings",
    );
    let refused = scenario
        .outbound
        .send(&unknown, None)
        .await
        .expect_err("an unmapped broker path is refused");
    assert!(matches!(refused, GatewayError::UnknownBudget { .. }));
    assert_eq!(scenario.server.requests_received(), 26);
    scenario
}

async fn exercise_boot_change() -> Scenario {
    let scenario = Scenario::new(
        "boot-change",
        Destination::TinkoffProd,
        std::iter::repeat_n(
            spare_server_allowance(LoopbackReply::complete(400, "refused")),
            4,
        ),
        true,
    );
    for _ in 0..3 {
        let _ = direct_send(&scenario, Destination::TinkoffProd).await;
    }
    let before = scenario.server.requests_received();
    scenario.clock.change_boot("proof-boot-b");
    let _ = direct_send(&scenario, Destination::TinkoffProd).await;
    scenario.clock.advance(CLOSURE - Duration::from_secs(1));
    let _ = direct_send(&scenario, Destination::TinkoffProd).await;
    assert_eq!(scenario.server.requests_received(), before);
    scenario.clock.advance(Duration::from_secs(1));
    let _ = direct_send(&scenario, Destination::TinkoffProd).await;
    assert_eq!(scenario.server.requests_received(), before + 1);
    scenario
}

fn assert_path_aliases_refused() {
    let directory = TempDir::new("path-aliases");
    let server = LoopbackServer::start(std::iter::empty())
        .unwrap_or_else(|error| panic!("path loopback: {error}"));
    let clock = FakeTime::new();
    let build = |path: &Path| {
        Gateway::with_parts_in_directory(
            HttpClientHarness::new(&server),
            BUDGETS,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::clone(&clock) as Arc<dyn Sleeper>,
            BrokerEgress::On,
            path,
        )
    };

    assert!(build(Path::new("relative-directory")).is_err());

    let symlink_target = directory.path("symlink-target");
    let symlink = directory.path("symlink");
    std::fs::create_dir(&symlink_target).unwrap_or_else(|error| panic!("symlink target: {error}"));
    std::fs::write(symlink_target.join("outbound-tally"), "")
        .unwrap_or_else(|error| panic!("symlink tally: {error}"));
    std::os::unix::fs::symlink(&symlink_target, &symlink)
        .unwrap_or_else(|error| panic!("create directory symlink: {error}"));
    assert!(build(&symlink).is_err());

    let hard_directory = directory.path("hard-tally");
    std::fs::create_dir(&hard_directory)
        .unwrap_or_else(|error| panic!("hard-link directory: {error}"));
    let hard_target = directory.path("hard-target");
    std::fs::write(&hard_target, "").unwrap_or_else(|error| panic!("hard-link target: {error}"));
    std::fs::hard_link(&hard_target, hard_directory.join("outbound-tally"))
        .unwrap_or_else(|error| panic!("create tally hard link: {error}"));
    assert!(build(&hard_directory).is_err());
    assert_eq!(server.requests_received(), 0);
}

/// The per-instance guarantee, as a row: one database is one tally. The same
/// database reached through an alias — a symlink to the file, a symlink to
/// its directory, a redundant `..`, a relative path — is the same tally and
/// the same endpoint owner; a second database is a second tally, so two
/// instances with two databases have two tallies.
async fn instance_tallies() {
    let (root, database, _place) = instance("instance-tallies");
    // Aliases of the same database.
    let file_link = root.path("alias-file.sqlite");
    std::os::unix::fs::symlink(&database, &file_link)
        .unwrap_or_else(|error| panic!("file symlink: {error}"));
    let directory_link = root.path("alias-directory");
    std::os::unix::fs::symlink(&root.0, &directory_link)
        .unwrap_or_else(|error| panic!("directory symlink: {error}"));
    let through_directory = directory_link.join("iaam.sqlite");
    // A redundant `..` over a real subdirectory of the database's directory.
    let subdirectory = root.path("subdirectory");
    std::fs::create_dir(&subdirectory).expect("subdirectory created");
    let dotdot = subdirectory.join("..").join("iaam.sqlite");
    // A path relative to the working directory, without changing it: walk
    // from the working directory down to the common ancestor, then back up
    // to the database.
    let current = std::env::current_dir().expect("working directory");
    let mut relative = PathBuf::new();
    let mut up = current.as_path();
    while !database.starts_with(up) {
        up = up.parent().expect("common ancestor");
        relative.push("..");
    }
    relative.push(database.strip_prefix(up).expect("below the ancestor"));

    let server = LoopbackServer::start(std::iter::repeat_n(LoopbackReply::complete(200, "{}"), 4))
        .unwrap_or_else(|error| panic!("instance-tallies loopback: {error}"));
    let clock = FakeTime::new();
    let build = |database: &Path| {
        Gateway::with_parts_for_database(
            HttpClientHarness::new(&server),
            BUDGETS,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::clone(&clock) as Arc<dyn Sleeper>,
            BrokerEgress::On,
            database,
        )
    };
    let request = direct_request(
        Destination::TinkoffProd,
        direct_path(Destination::TinkoffProd),
    );

    // The instance owns the T-Invest endpoint for its gateway's lifetime.
    let first = build(&database).expect("instance gateway over the real path");
    first
        .send(&request, None)
        .await
        .expect("the instance sends over the real path");
    assert_eq!(server.requests_received(), 1);

    // The same database through every alias is the same tally and the same
    // endpoint owner: an alias cannot become a second allowance.
    for alias in [&file_link, &through_directory, &dotdot, &relative] {
        let second =
            build(alias).unwrap_or_else(|error| panic!("alias gateway {alias:?}: {error}"));
        let owned = second.send(&request, None).await;
        assert!(
            matches!(owned, Err(GatewayError::BrokerEndpointOwned { .. })),
            "an alias of the same database must share the tally and its endpoint owner, not open a second one: {alias:?}"
        );
    }
    assert_eq!(
        server.requests_received(),
        1,
        "no alias sent anything: the tally is shared"
    );

    // A second database is a second tally: the second instance owns the same
    // endpoint without meeting the first. Two instances with two databases
    // have two tallies. Its tally is initialized like any running instance's;
    // a fresh empty tally would start at the documented conservative
    // day-ceiling state, which the empty-pair row proves separately.
    let second_database = root.path("second.sqlite");
    std::fs::write(&second_database, "").expect("second database written");
    initialize_tally(&egress_directory_for(&second_database).expect("second place derived"));
    let second = build(&second_database).expect("second instance gateway");
    second
        .send(&request, None)
        .await
        .expect("a second database is a second tally and a second endpoint owner");
    assert_eq!(
        server.requests_received(),
        2,
        "the second tally sent on its own allowance"
    );
    println!(
        "instance-tallies          one database is one tally: file-symlink, directory-symlink, `..` and relative aliases share one owner; a second database keeps a second tally"
    );
}

fn wait_for_file(path: &Path, child: &mut Child, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        if let Some(status) = child
            .try_wait()
            .unwrap_or_else(|error| panic!("inspect {what}: {error}"))
        {
            panic!("{what} exited before its marker: {status}");
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Publishes an inter-process marker atomically: a reader that finds the path
/// finds all of its contents. The sibling temporary file shares the target's
/// directory, so the rename stays within one filesystem, and the target only
/// appears once every byte has reached it. A non-atomic write leaves a reader
/// that polls for the path (see `wait_for_file`) able to observe the empty file
/// between creation and the first written byte, and a reader that then kills
/// the writer keeps it empty forever.
fn write_marker(path: &Path, contents: &str, what: &str) {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .unwrap_or_else(|| panic!("{what}: marker path has no file name"));
    let temporary = path.with_file_name(format!(
        ".{}.{}-{sequence}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    std::fs::write(&temporary, contents)
        .unwrap_or_else(|error| panic!("{what}: write temporary marker: {error}"));
    std::fs::rename(&temporary, path)
        .unwrap_or_else(|error| panic!("{what}: publish marker: {error}"));
}

fn process_record_text(records: &[SendRecord], locally_refused: usize) -> String {
    let mut text = String::new();
    for record in records {
        text.push_str(&format!(
            "wire\t{}\t{}\t{}\t{}\n",
            record.logical_at.as_nanos(),
            record.host,
            record.method,
            record.status
        ));
    }
    text.push_str(&format!("local\t{locally_refused}\n"));
    text
}

fn parse_process_records(text: &str) -> (Vec<SendRecord>, usize) {
    let mut records = Vec::new();
    let mut locally_refused = None;
    for (index, line) in text.lines().enumerate() {
        let fields: Vec<_> = line.split('\t').collect();
        match fields.as_slice() {
            ["wire", logical_nanos, host, method, status] => {
                let logical_nanos = logical_nanos
                    .parse::<u64>()
                    .unwrap_or_else(|error| panic!("process logical time: {error}"));
                let status = status
                    .parse::<u16>()
                    .unwrap_or_else(|error| panic!("process status: {error}"));
                records.push(SendRecord {
                    logical_at: Duration::from_nanos(logical_nanos),
                    wire_at: Duration::from_nanos(logical_nanos),
                    host: (*host).to_owned(),
                    method: (*method).to_owned(),
                    sync: 1,
                    call: index as u64 + 1,
                    status,
                    instrument_not_found: false,
                    pause_for: None,
                });
            }
            ["local", count] => {
                locally_refused = Some(
                    count
                        .parse::<usize>()
                        .unwrap_or_else(|error| panic!("process local count: {error}")),
                );
            }
            _ => panic!("unknown process result line: {line:?}"),
        }
    }
    (
        records,
        locally_refused.unwrap_or_else(|| panic!("process result has no local count")),
    )
}

#[tokio::test]
async fn process_child() {
    let Ok(role) = std::env::var("IAAM_CEILING_PROCESS_ROLE") else {
        return;
    };
    let database = PathBuf::from(
        std::env::var("IAAM_CEILING_PROCESS_DATABASE")
            .unwrap_or_else(|error| panic!("child instance database: {error}")),
    );
    let ready = PathBuf::from(
        std::env::var("IAAM_CEILING_PROCESS_READY")
            .unwrap_or_else(|error| panic!("child ready: {error}")),
    );
    let done = PathBuf::from(
        std::env::var("IAAM_CEILING_PROCESS_DONE")
            .unwrap_or_else(|error| panic!("child done: {error}")),
    );
    let result = PathBuf::from(
        std::env::var("IAAM_CEILING_PROCESS_RESULT")
            .unwrap_or_else(|error| panic!("child result: {error}")),
    );
    let clock = FakeTime::new();
    let records = Arc::new(Mutex::new(Vec::new()));
    let observed_records = Arc::clone(&records);
    let observed_clock = Arc::clone(&clock);
    let wire_origin = Instant::now();
    let server = LoopbackServer::start_observed(
        [LoopbackReply::complete(200, "{}")],
        move |target, status| {
            let method = method_for_target(target)
                .unwrap_or_else(|| panic!("unknown process target: {target}"));
            let host = if target.starts_with("/v1/") {
                Destination::FinamApi.base_url()
            } else {
                Destination::TinkoffProd.base_url()
            };
            observed_records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(SendRecord {
                    logical_at: observed_clock.logical_now(),
                    wire_at: Instant::now().saturating_duration_since(wire_origin),
                    host: host.to_owned(),
                    method: method.to_owned(),
                    sync: 1,
                    call: 1,
                    status,
                    instrument_not_found: false,
                    pause_for: None,
                });
        },
    )
    .unwrap_or_else(|error| panic!("child loopback: {error}"));
    let gateway = Gateway::with_parts_for_database(
        HttpClientHarness::new(&server),
        BUDGETS,
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&clock) as Arc<dyn Sleeper>,
        BrokerEgress::On,
        &database,
    )
    .unwrap_or_else(|error| panic!("child gateway: {error}"));

    if role == "owner" {
        gateway
            .send(
                &direct_request(
                    Destination::TinkoffProd,
                    direct_path(Destination::TinkoffProd),
                ),
                None,
            )
            .await
            .unwrap_or_else(|error| panic!("owner send: {error}"));
        write_marker(&ready, "ready", "owner ready marker");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done.exists() {
            assert!(
                Instant::now() < deadline,
                "owner timed out waiting for contender"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let records = records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        write_marker(&result, &process_record_text(&records, 0), "owner result");
        return;
    }

    assert_eq!(role, "contender");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "contender timed out waiting for owner"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let owned = gateway
        .send(
            &direct_request(
                Destination::TinkoffProd,
                direct_path(Destination::TinkoffProd),
            ),
            None,
        )
        .await;
    assert!(matches!(
        owned,
        Err(GatewayError::BrokerEndpointOwned { .. })
    ));
    assert_eq!(server.requests_received(), 0);
    gateway
        .send(
            &direct_request(Destination::FinamApi, direct_path(Destination::FinamApi)),
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("contender Finam send: {error}"));
    let records = records
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    write_marker(
        &result,
        &process_record_text(&records, 1),
        "contender result",
    );
    write_marker(&done, "done", "contender done marker");
}

fn process_measurements() -> (Measurements, Measurements) {
    let (directory, database, _place) = instance("processes");
    let ready = directory.path("ready");
    let done = directory.path("done");
    let owner_result = directory.path("owner-result");
    let contender_result = directory.path("contender-result");
    let executable = std::env::current_exe().unwrap_or_else(|error| panic!("test binary: {error}"));
    let child = |role: &str, result: &Path| {
        Command::new(&executable)
            .args(["--exact", "process_child", "--nocapture"])
            .env("IAAM_CEILING_PROCESS_ROLE", role)
            .env("IAAM_CEILING_PROCESS_DATABASE", &database)
            .env("IAAM_CEILING_PROCESS_READY", &ready)
            .env("IAAM_CEILING_PROCESS_DONE", &done)
            .env("IAAM_CEILING_PROCESS_RESULT", result)
            .env(
                "IAAM_OUTBOUND_TALLY",
                format!("/ignored-by-compiled-egress-directory/{role}"),
            )
            .spawn()
            .unwrap_or_else(|error| panic!("spawn {role} child: {error}"))
    };
    let mut owner = child("owner", &owner_result);
    wait_for_file(&ready, &mut owner, "owner child");
    let mut contender = child("contender", &contender_result);
    let contender_status = contender
        .wait()
        .unwrap_or_else(|error| panic!("wait contender: {error}"));
    assert!(
        contender_status.success(),
        "contender failed: {contender_status}"
    );
    let owner_status = owner
        .wait()
        .unwrap_or_else(|error| panic!("wait owner: {error}"));
    assert!(owner_status.success(), "owner failed: {owner_status}");
    let owner_text = std::fs::read_to_string(&owner_result)
        .unwrap_or_else(|error| panic!("read owner result: {error}"));
    let contender_text = std::fs::read_to_string(&contender_result)
        .unwrap_or_else(|error| panic!("read contender result: {error}"));
    let (owner_records, owner_local) = parse_process_records(&owner_text);
    let (contender_records, contender_local) = parse_process_records(&contender_text);
    assert_eq!(owner_local, 0);
    assert_eq!(owner_records.len(), 1);
    assert_eq!(owner_records[0].host, Destination::TinkoffProd.base_url());
    assert_eq!(contender_local, 1);
    assert_eq!(contender_records.len(), 1);
    assert_eq!(contender_records[0].host, Destination::FinamApi.base_url());

    let tinkoff = measure(&owner_records, contender_local, None)
        .unwrap_or_else(|error| panic!("measure process T-Invest: {error}"));
    let finam = measure(&contender_records, 0, None)
        .unwrap_or_else(|error| panic!("measure process Finam: {error}"));
    assert_within_ceilings("process-owner", &tinkoff);
    assert_within_ceilings("process-other-endpoint", &finam);
    (tinkoff, finam)
}

#[tokio::test]
async fn killed_process_child() {
    let Some(database) = std::env::var_os("IAAM_CEILING_KILLED_DATABASE") else {
        return;
    };
    let record = PathBuf::from(
        std::env::var_os("IAAM_CEILING_KILLED_RECORD")
            .unwrap_or_else(|| panic!("killed child record path")),
    );
    let clock = FakeTime::new();
    let server = LoopbackServer::start([
        LoopbackReply::held(429, "limited").with_header("Retry-After", "600")
    ])
    .unwrap_or_else(|error| panic!("killed-process loopback: {error}"));
    let gateway = Arc::new(
        Gateway::with_parts_for_database(
            ProofTransport::new(
                HttpClientHarness::new(&server),
                HttpClientHarness::new(&server),
                Arc::clone(&clock),
                Duration::ZERO,
                Duration::ZERO,
                0,
            ),
            BUDGETS,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::clone(&clock) as Arc<dyn Sleeper>,
            BrokerEgress::On,
            Path::new(&database),
        )
        .unwrap_or_else(|error| panic!("killed-process gateway: {error}")),
    );
    let sending = {
        let gateway = Arc::clone(&gateway);
        tokio::spawn(async move {
            gateway
                .send(
                    &direct_request(
                        Destination::TinkoffSandbox,
                        direct_path(Destination::TinkoffSandbox),
                    ),
                    None,
                )
                .await
        })
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.requests_received() == 0 {
        assert!(
            Instant::now() < deadline,
            "killed-process request did not reach the server"
        );
        tokio::task::yield_now().await;
    }
    let obstruction = egress_directory_for(Path::new(&database))
        .expect("killed-process place derived")
        .join("outbound-tally.tmp");
    std::fs::create_dir(&obstruction)
        .unwrap_or_else(|error| panic!("create killed-process tally obstruction: {error}"));
    server.release_one();
    let refused = sending
        .await
        .unwrap_or_else(|error| panic!("join killed-process send: {error}"))
        .expect_err("the arrived 429 cannot commit through the obstruction");
    assert!(matches!(refused, GatewayError::TallyUnavailable { .. }));
    let line = format!(
        "wire\t{}\t{}\t{}\t429\nlocal\t0\n",
        clock.logical_now().as_nanos(),
        Destination::TinkoffSandbox.base_url(),
        "OperationsService",
    );
    write_marker(&record, &line, "killed-process record");
    std::future::pending::<()>().await;
}

async fn process_death_measurement() -> Measurements {
    let (directory, database, place) = instance("process-death");
    let record = directory.path("wire-record");
    let executable = std::env::current_exe().unwrap_or_else(|error| panic!("test binary: {error}"));
    let mut child = Command::new(executable)
        .args(["--exact", "killed_process_child", "--nocapture"])
        .env("IAAM_CEILING_KILLED_DATABASE", &database)
        .env("IAAM_CEILING_KILLED_RECORD", &record)
        .env(
            "IAAM_OUTBOUND_TALLY",
            "/ignored-by-compiled-egress-directory/killed",
        )
        .spawn()
        .unwrap_or_else(|error| panic!("spawn killed-process child: {error}"));
    wait_for_file(&record, &mut child, "killed-process child");
    child
        .kill()
        .unwrap_or_else(|error| panic!("kill pending child: {error}"));
    child
        .wait()
        .unwrap_or_else(|error| panic!("reap pending child: {error}"));
    std::fs::remove_dir(place.join("outbound-tally.tmp"))
        .unwrap_or_else(|error| panic!("remove killed-process obstruction: {error}"));

    let server = LoopbackServer::start([LoopbackReply::complete(200, "{}")])
        .unwrap_or_else(|error| panic!("replacement loopback: {error}"));
    let clock = FakeTime::new();
    clock.advance(Duration::from_secs(61));
    let gateway = Gateway::with_parts_for_database(
        HttpClientHarness::new(&server),
        BUDGETS,
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&clock) as Arc<dyn Sleeper>,
        BrokerEgress::On,
        &database,
    )
    .unwrap_or_else(|error| panic!("replacement gateway: {error}"));
    let refused = gateway
        .send(
            &direct_request(
                Destination::TinkoffSandbox,
                direct_path(Destination::TinkoffSandbox),
            ),
            None,
        )
        .await
        .expect_err("the killed process leaves an unresolved attempt");
    assert!(matches!(
        refused,
        GatewayError::BrokerHostClosed {
            reason: "an earlier request has no committed status",
            retry_after,
            ..
        } if retry_after == UNRESOLVED_CLOSURE
    ));
    assert_eq!(server.requests_received(), 0);
    clock.advance(UNRESOLVED_CLOSURE);
    gateway
        .send(
            &direct_request(
                Destination::TinkoffSandbox,
                direct_path(Destination::TinkoffSandbox),
            ),
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("replacement boundary send: {error}"));
    assert_eq!(server.requests_received(), 1);
    let text = std::fs::read_to_string(&record)
        .unwrap_or_else(|error| panic!("read killed-process record: {error}"));
    let (records, local) = parse_process_records(&text);
    let measured = measure(&records, local + 1, None)
        .unwrap_or_else(|error| panic!("measure killed-process record: {error}"));
    assert_within_ceilings("process-killed", &measured);
    measured
}

#[tokio::test]
async fn concurrent_account_reports_share_the_instance_budget() {
    for destination in [Destination::TinkoffProd, Destination::TinkoffSandbox] {
        let scenario = Scenario::new(
            "account-report-budget",
            destination,
            std::iter::repeat_n(LoopbackReply::complete(200, "{}"), 7),
            true,
        );
        let sync_account = |account: &'static str| {
            let outbound = Arc::clone(&scenario.outbound);
            async move {
                for index in 0..3 {
                    let body = if index == 0 {
                        format!(r#"{{"generateBrokerReportRequest":{{"accountId":"{account}"}}}}"#)
                    } else {
                        format!(
                            r#"{{"getBrokerReportRequest":{{"taskId":"task-{account}","page":{index}}}}}"#
                        )
                    };
                    let request = HttpRequest::post(
                        destination,
                        "/tinkoff.public.invest.api.contract.v1.OperationsService/GetBrokerReport",
                        RequestBody::Json(body),
                    )
                    .idempotent()
                    .with_request_allowance(RequestAllowance::new(10));
                    outbound.send(&request, None).await.expect("report request");
                }
            }
        };
        tokio::join!(sync_account("account-one"), sync_account("account-two"));
        let reports = scenario.records();
        assert_eq!(reports.len(), 6);
        let references: Vec<_> = reports.iter().collect();
        assert_eq!(
            max_window_by(&references, MINUTE, |record| record.logical_at),
            4
        );
        let before = scenario.clock.logical_now();
        let portfolio = direct_request(destination, "/OperationsService/GetPortfolio");
        scenario
            .outbound
            .send(&portfolio, None)
            .await
            .expect("portfolio unaffected");
        assert_eq!(
            scenario.clock.logical_now() - before,
            Duration::from_secs(1)
        );
        scenario.verify_and_print("account-reports", destination, None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executable_ceiling_proof() {
    print_header();

    for destination in [
        Destination::TinkoffProd,
        Destination::TinkoffSandbox,
        Destination::FinamApi,
    ] {
        let scenario = exercise_wire_spacing(destination).await;
        let reached = scenario.wire_max_second();
        scenario.verify_and_print("wire-spacing", destination, Some(reached));
    }

    for destination in [
        Destination::TinkoffProd,
        Destination::TinkoffSandbox,
        Destination::FinamApi,
    ] {
        let scenario = exercise_permanent_refusal(destination).await;
        scenario.verify_and_print("always-400", destination, None);
    }

    for destination in [Destination::TinkoffProd, Destination::TinkoffSandbox] {
        let scenario = exercise_instrument_not_found(destination).await;
        scenario.verify_and_print("instrument-404", destination, None);
    }
    let retried_sync = exercise_tinkoff_retry_sync().await;
    retried_sync.verify_and_print("sync-429-retry", Destination::TinkoffProd, None);

    let finam_renewal = exercise_finam_renewal().await;
    finam_renewal.verify_and_print("always-401-renewal", Destination::FinamApi, None);

    let retry_after = exercise_rate_limit(
        "retry-after",
        Destination::TinkoffProd,
        LoopbackReply::complete(429, "limited").with_header("Retry-After", "120"),
        Duration::from_secs(120),
    )
    .await;
    retry_after.verify_and_print("429-retry-after", Destination::TinkoffProd, None);

    let short_retry_after = exercise_rate_limit(
        "short-retry-after",
        Destination::FinamApi,
        LoopbackReply::complete(429, "limited").with_header("Retry-After", "5"),
        MINUTE,
    )
    .await;
    short_retry_after.verify_and_print("429-short-retry-after", Destination::FinamApi, None);
    let no_header = exercise_rate_limit(
        "no-retry-after",
        Destination::TinkoffSandbox,
        LoopbackReply::complete(429, "limited"),
        MINUTE,
    )
    .await;
    no_header.verify_and_print("429-no-header", Destination::TinkoffSandbox, None);

    let rate_limit_closure = exercise_rate_limit_closure().await;
    rate_limit_closure.verify_and_print("two-429-closure", Destination::TinkoffProd, None);

    let reset_body = exercise_body_rate_limit(
        "reset-body",
        LoopbackReply::truncated_body(429, "partial").with_header("Retry-After", "60"),
    )
    .await;
    reset_body.verify_and_print("429-reset-body", Destination::FinamApi, None);

    let stalled_body = exercise_body_rate_limit(
        "stalled-body",
        LoopbackReply::stalled_body(429, "partial").with_header("Retry-After", "60"),
    )
    .await;
    stalled_body.verify_and_print("429-stalled-body", Destination::FinamApi, None);

    let server_error =
        exercise_transient("always-500", LoopbackReply::complete(500, "down"), 3, None).await;
    server_error.verify_and_print("always-500", Destination::TinkoffProd, None);

    let timeout = exercise_transient(
        "timeouts",
        LoopbackReply::held(200, "late"),
        1,
        Some(Duration::from_millis(30)),
    )
    .await;
    timeout.verify_and_print("timeouts", Destination::TinkoffProd, None);

    let (same_redirect, cross_redirect) = exercise_redirects().await;
    same_redirect.verify_and_print("redirect-same-host", Destination::TinkoffProd, None);
    cross_redirect.verify_and_print("redirect-cross-host", Destination::TinkoffSandbox, None);

    let tinkoff_sync = exercise_tinkoff_sync().await;
    let tinkoff_measured =
        tinkoff_sync.verify_and_print("endless-pages-sync", Destination::TinkoffProd, None);
    assert_eq!(
        tinkoff_measured.max_sync,
        BROKER_SYNC_REQUEST_CEILING as usize
    );

    let finam_sync = exercise_finam_sync().await;
    let finam_measured =
        finam_sync.verify_and_print("endless-pages-sync", Destination::FinamApi, None);
    assert_eq!(
        finam_measured.max_sync,
        BROKER_SYNC_REQUEST_CEILING as usize
    );

    let daily = exercise_daily_ceiling().await;
    let daily_measured = daily.verify_and_print("rolling-24h", Destination::TinkoffSandbox, None);
    assert_eq!(daily_measured.max_day, DAILY_CEILING);

    let concurrent = exercise_concurrent_callers().await;
    concurrent.verify_and_print("concurrent-callers", Destination::TinkoffProd, None);

    let cancelled = exercise_cancelled_caller().await;
    cancelled.verify_and_print("caller-cancelled", Destination::TinkoffProd, None);

    let deadline = exercise_deadline_midflight().await;
    deadline.verify_and_print("deadline-midflight", Destination::TinkoffSandbox, None);

    let panic = exercise_status_commit_panic().await;
    panic.verify_and_print("status-commit-panic", Destination::FinamApi, None);

    let record_failure = exercise_record_failure_latch().await;
    record_failure.verify_and_print("record-failure-latch", Destination::TinkoffProd, None);

    let lost_second_429 = exercise_lost_second_429().await;
    lost_second_429.verify_and_print("lost-second-429", Destination::TinkoffProd, None);

    let unresolved = exercise_unresolved_boundary().await;
    unresolved.verify_and_print("unresolved-90s", Destination::TinkoffSandbox, None);

    let stale_reservation = exercise_stale_reservation().await;
    stale_reservation.verify_and_print("stale-reservation", Destination::FinamApi, None);

    let delayed_minute = exercise_delayed_handoff_minute().await;
    let delayed_minute_measurement =
        delayed_minute.verify_and_print("handoff-delay-61s", Destination::TinkoffProd, None);
    let operations = delayed_minute_measurement
        .pairs
        .iter()
        .find(|pair| pair.method == "OperationsService")
        .unwrap_or_else(|| panic!("delayed handoff proof has no OperationsService row"));
    assert_eq!((operations.reached, operations.ceiling), (50, 50));

    let delayed_day = exercise_delayed_handoff_day().await;
    let delayed_day_measurement =
        delayed_day.verify_and_print("handoff-delay-24h", Destination::TinkoffSandbox, None);
    assert_eq!(delayed_day_measurement.max_day, DAILY_CEILING);

    let post_handoff_timeout = exercise_post_handoff_timeout().await;
    let post_handoff_timeout_measurement = post_handoff_timeout.verify_and_print(
        "post-handoff-timeout",
        Destination::TinkoffProd,
        None,
    );
    assert_eq!(post_handoff_timeout_measurement.max_day, DAILY_CEILING);

    let post_handoff_day = exercise_post_handoff_day().await;
    let post_handoff_day_measurement =
        post_handoff_day.verify_and_print("post-handoff-day", Destination::TinkoffSandbox, None);
    assert_eq!(
        post_handoff_day_measurement.max_day,
        DAILY_CEILING - 1,
        "the receiver sees 999 current arrivals while the moved expired departure occupies slot 1,000"
    );

    let empty_pair = exercise_empty_pair_ceiling().await;
    empty_pair.verify_and_print("empty-pair-day-ceiling", Destination::FinamApi, None);

    let finam_aliases = exercise_finam_path_aliases().await;
    finam_aliases.verify_and_print("finam-path-aliases", Destination::FinamApi, None);

    let path_budget = exercise_path_derived_budget().await;
    let path_budget_measurement =
        path_budget.verify_and_print("path-derived-budget", Destination::TinkoffProd, None);
    let users = path_budget_measurement
        .pairs
        .iter()
        .find(|pair| pair.method == "UsersService")
        .unwrap_or_else(|| panic!("path-derived proof has no UsersService row"));
    assert_eq!((users.reached, users.ceiling), (25, 25));

    let truncated = exercise_tally_truncation().await;
    truncated.verify_and_print("tally-truncation", Destination::TinkoffProd, None);

    let rolled_back = exercise_tally_rollback().await;
    rolled_back.verify_and_print("tally-rollback", Destination::TinkoffSandbox, None);

    let boot = exercise_boot_change().await;
    boot.verify_and_print("boot-id-change", Destination::TinkoffProd, None);

    let egress_off = Scenario::new(
        "egress-off",
        Destination::TinkoffProd,
        [LoopbackReply::complete(200, "{}")],
        false,
    );
    let _ = direct_send(&egress_off, Destination::TinkoffProd).await;
    assert_eq!(egress_off.server.requests_received(), 0);
    egress_off.verify_and_print("egress-off", Destination::TinkoffProd, None);

    assert_path_aliases_refused();
    instance_tallies().await;

    let (process_tinkoff, process_finam) = process_measurements();
    print_row(
        "process-owner",
        Destination::TinkoffProd.base_url(),
        &process_tinkoff,
    );
    print_row(
        "process-other-endpoint",
        Destination::FinamApi.base_url(),
        &process_finam,
    );
    let process_killed = process_death_measurement().await;
    print_row(
        "process-killed",
        Destination::TinkoffSandbox.base_url(),
        &process_killed,
    );
}

#[test]
fn documented_budget_table_obeys_the_owners_margins() {
    for Budget {
        scope,
        documented,
        used,
        ..
    } in BUDGETS
    {
        if let Some(published) = documented {
            if *scope == MethodScope::Named("OperationsService.GetBrokerReport") {
                assert_eq!(*published, 5);
                assert_eq!(*used, 4);
            } else {
                assert_eq!(*used, *published / 2);
            }
        }
    }
}

// --- The first enabling and the tally it vouches for (iaam-h0b8i.1.2). ---
//
// Row (a): on a fresh instance the first enabling mints the fresh zero pair
// beside the database, and the checking call goes out at once — no
// conservative day, no boot wait — and stays under every ceiling.
// Row (b): after that first enabling, a deleted or emptied pair is the
// conservative state exactly as documented: a restarted gateway sends
// nothing and no allowance is restored.
//
// Each row is shown failing against its planted breach: the at-once bound
// refuses a planted late arrival, and a gateway over a pair the mint never
// upgraded is refused where the row's send must arrive.

/// The at-once bound of row (a): the first arrival carries no wait, so its
/// logical time sits inside the first second of the proof.
fn sent_at_once_bound(records: &[SendRecord]) -> Result<(), String> {
    let Some(first) = records.first() else {
        return Err("no arrival was recorded".to_owned());
    };
    if first.logical_at >= Duration::from_secs(1) {
        return Err(format!(
            "the first send waited {:?} past the proof's start: a fresh pair \
             must not carry the boot wait or the conservative day",
            first.logical_at
        ));
    }
    Ok(())
}

#[tokio::test]
async fn first_enabling_sends_at_once_and_a_deleted_tally_restores_nothing() {
    let directory = TempDir::new("first-enabling");
    let database = directory.0.join("iaam.sqlite");
    std::fs::write(&database, "").expect("database file written");
    let place = egress_directory_for(&database).expect("place derived");
    assert!(!place.exists(), "a fresh instance has no egress place yet");
    let clock = FakeTime::new();
    let records = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicU64::new(0));
    let observed_records = Arc::clone(&records);
    let observed_clock = Arc::clone(&clock);
    let observed_calls = Arc::clone(&calls);
    let wire_origin = Instant::now();
    let host = Destination::TinkoffProd.base_url();
    let server = LoopbackServer::start_observed(
        std::iter::repeat_n(LoopbackReply::complete(200, "{}"), 5),
        move |target, status| {
            let method = method_for_target(target)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("unknown:{target}"));
            observed_records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(SendRecord {
                    logical_at: observed_clock.logical_now(),
                    wire_at: Instant::now().saturating_duration_since(wire_origin),
                    host: host.to_owned(),
                    method,
                    sync: 1,
                    call: observed_calls.load(Ordering::SeqCst),
                    status,
                    instrument_not_found: false,
                    pause_for: None,
                });
        },
    )
    .unwrap_or_else(|error| panic!("first-enabling loopback: {error}"));

    // (a) The mint is the real first-enabling code over this proof's clock.
    let minted = initialize_fresh_tally(&database, &*clock)
        .unwrap_or_else(|error| panic!("the first enabling mints the fresh pair: {error}"));
    assert!(minted, "a missing pair is minted");

    let build_gateway = || {
        Gateway::with_parts_for_database(
            HttpClientHarness::new(&server),
            BUDGETS,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::clone(&clock) as Arc<dyn Sleeper>,
            BrokerEgress::On,
            &database,
        )
        .unwrap_or_else(|error| panic!("first-enabling gateway: {error}"))
    };

    // The checking call goes out on the first gateway, with no clock advance
    // at all before it.
    let gateway = build_gateway();
    let request = direct_request(
        Destination::TinkoffProd,
        direct_path(Destination::TinkoffProd),
    );
    calls.fetch_add(1, Ordering::SeqCst);
    gateway
        .send(&request, None)
        .await
        .unwrap_or_else(|error| panic!("the checking call must go out at once: {error}"));
    assert_eq!(
        records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        1
    );
    sent_at_once_bound(
        &records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
    .unwrap_or_else(|error| panic!("{error}"));

    // A few more sends, still under every ceiling, then the printed row.
    for _ in 0..4 {
        calls.fetch_add(1, Ordering::SeqCst);
        gateway
            .send(&request, None)
            .await
            .unwrap_or_else(|error| panic!("a following send failed: {error}"));
    }
    let taken = records
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let measured = measure(&taken, 0, Some(1))
        .unwrap_or_else(|error| panic!("measure first-enabling arrivals: {error}"));
    assert_within_ceilings("first-enabling", &measured);
    print_row(
        "first-enabling",
        Destination::TinkoffProd.base_url(),
        &measured,
    );

    // (b) The documented controlled stop: the owning process stops (the
    // gateway drops, releasing the endpoint), then both records are emptied
    // together. A restarted gateway finds the empty pair and refuses before
    // transport.
    drop(gateway);
    std::fs::write(place.join("outbound-tally"), "").expect("tally emptied");
    std::fs::write(place.join("outbound-tally-generation"), "").expect("generation emptied");
    let restarted = build_gateway();
    let refused = restarted
        .send(&request, None)
        .await
        .expect_err("an emptied pair is the conservative state");
    assert!(
        matches!(refused, GatewayError::DailyCeiling { .. }),
        "the emptied pair spends the day: {refused:?}"
    );
    assert_eq!(
        records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        5,
        "the refusal came before the transport"
    );

    // Deleting the directory entirely is the same conservative state: the
    // restarted process recreates the place with the empty pair in it.
    std::fs::remove_dir_all(&place).expect("the egress directory is deleted");
    let restarted = build_gateway();
    let refused = restarted
        .send(&request, None)
        .await
        .expect_err("a deleted pair is the conservative state");
    assert!(
        matches!(refused, GatewayError::DailyCeiling { .. }),
        "the recreated empty pair spends the day: {refused:?}"
    );
    assert_eq!(
        records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        5,
        "still no wire arrival after the deletion"
    );
}

#[test]
fn the_first_enabling_row_fails_against_a_planted_late_arrival() {
    let host = Destination::TinkoffProd.base_url();
    let on_time = vec![planted_record(
        Duration::from_millis(40),
        host,
        "UsersService",
        1,
        1,
    )];
    assert!(
        sent_at_once_bound(&on_time).is_ok(),
        "an arrival in the first second is the row's passing shape"
    );

    let planted = vec![planted_record(
        Duration::from_secs(75),
        host,
        "UsersService",
        1,
        1,
    )];
    let error =
        sent_at_once_bound(&planted).expect_err("a planted late arrival must fail the bound");
    assert!(error.contains("waited"), "{error}");
}

#[tokio::test]
async fn the_first_enabling_row_fails_when_the_pair_the_mint_leaves_is_empty() {
    // The red shape of row (a): over a pair the mint never upgraded — here
    // the plain empty pair a gateway creates when it finds the place
    // missing — the checking call is refused where the row needs an arrival.
    let directory = TempDir::new("first-enabling-red");
    let database = directory.0.join("iaam.sqlite");
    std::fs::write(&database, "").expect("database file written");
    let clock = FakeTime::new();
    let server = LoopbackServer::start(std::iter::empty())
        .unwrap_or_else(|error| panic!("red loopback: {error}"));
    let gateway = Gateway::with_parts_for_database(
        HttpClientHarness::new(&server),
        BUDGETS,
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&clock) as Arc<dyn Sleeper>,
        BrokerEgress::On,
        &database,
    )
    .unwrap_or_else(|error| panic!("red gateway: {error}"));
    let refused = gateway
        .send(
            &direct_request(
                Destination::TinkoffProd,
                direct_path(Destination::TinkoffProd),
            ),
            None,
        )
        .await
        .expect_err("without the mint the conservative day refuses the first send");
    assert!(
        matches!(refused, GatewayError::DailyCeiling { .. }),
        "{refused:?}"
    );
}

// --- The response cache (iaam-vg8te.1.1). ---
//
// A read the production-built gateway has answered within the hour is
// answered from the cache beside the database. The wire sees one departure,
// and the answer served the second time is spent from no sync's allowance:
// the second read below runs on a sync whose single attempt is already
// spent, so anything but a cache answer could not answer it at all.

#[tokio::test]
async fn a_cached_answer_consumes_no_allowance() {
    let directory = TempDir::new("cache-allowance");
    let database = directory.0.join("iaam.sqlite");
    std::fs::write(&database, "").expect("database file written");
    let clock = FakeTime::new();
    let minted = initialize_fresh_tally(&database, &*clock)
        .unwrap_or_else(|error| panic!("the fresh pair was minted: {error}"));
    assert!(minted, "a missing pair is minted");

    // Exactly one scripted answer: the wire can serve the read once.
    let server = LoopbackServer::start(std::iter::once(LoopbackReply::complete(
        200,
        r#"{"account_ids":["ACC123"]}"#,
    )))
    .unwrap_or_else(|error| panic!("cache-allowance loopback: {error}"));

    let gateway = Gateway::with_parts_for_database_with_response_cache(
        HttpClientHarness::new(&server),
        BUDGETS,
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&clock) as Arc<dyn Sleeper>,
        BrokerEgress::On,
        &database,
    )
    .unwrap_or_else(|error| panic!("cache-allowance gateway: {error}"));

    // One attempt is all this sync may spend.
    let request = HttpRequest::get(Destination::FinamApi, "/v1/accounts/ACC123")
        .with_bare_token("test-bearer-one")
        .with_request_allowance(RequestAllowance::new(1));

    let first = gateway
        .send(&request, None)
        .await
        .unwrap_or_else(|error| panic!("the first read went out: {error}"));
    let second = gateway.send(&request, None).await.unwrap_or_else(|error| {
        panic!("the cached answer served the sync whose attempt was spent: {error}")
    });

    assert_eq!(first.status, 200);
    assert_eq!(
        first.body, second.body,
        "the cached answer is the answer the gateway gave"
    );
}

#[tokio::test]
async fn exhausted_server_allowance_only_delays_wire_departures() {
    let reset = Duration::from_secs(120);
    for destination in [
        Destination::TinkoffProd,
        Destination::TinkoffSandbox,
        Destination::FinamApi,
    ] {
        let scenario = Scenario::new(
            "server-headers-exhausted",
            destination,
            [
                LoopbackReply::complete(200, "{}")
                    .with_header("x-ratelimit-limit", "1")
                    .with_header("x-ratelimit-remaining", "0")
                    .with_header("x-ratelimit-reset", "120"),
                spare_server_allowance(LoopbackReply::complete(200, "{}")),
            ],
            true,
        );
        direct_send(&scenario, destination)
            .await
            .expect("successful response reports exhausted server allowance");
        direct_send(&scenario, destination)
            .await
            .expect("the next request waits for the server reset");
        let records = scenario.records();
        assert_eq!(records.len(), 2);
        assert!(
            records[1].logical_at.saturating_sub(records[0].logical_at) >= reset,
            "the receiver saw a departure before the reported reset"
        );
        scenario.verify_and_print("server-headers-exhausted", destination, None);
    }
}

#[tokio::test]
async fn spare_server_allowance_cannot_raise_static_or_sync_ceilings() {
    for destination in [Destination::TinkoffProd, Destination::TinkoffSandbox] {
        let scenario = Scenario::new_sync(
            "server-headers-static-sync",
            destination,
            std::iter::repeat_n(
                spare_server_allowance(LoopbackReply::complete(200, "{}")),
                BROKER_SYNC_REQUEST_CEILING as usize,
            ),
        );
        let request = direct_request(
            destination,
            "/tinkoff.public.invest.api.contract.v1.UsersService/GetAccounts",
        );
        for _ in 0..BROKER_SYNC_REQUEST_CEILING {
            scenario
                .outbound
                .send(&request, None)
                .await
                .expect("server spare allowance stays inside the local budgets");
        }
        scenario
            .outbound
            .send(&request, None)
            .await
            .expect_err("server spare allowance cannot replenish a spent sync allowance");
        let measured = scenario.verify_and_print("server-headers-static-sync", destination, None);
        assert_eq!(
            scenario.server.requests_received(),
            BROKER_SYNC_REQUEST_CEILING as usize
        );
        assert_eq!(measured.max_sync, BROKER_SYNC_REQUEST_CEILING as usize);
        assert_eq!(measured.locally_refused, 1);
        assert_eq!(measured.pairs.len(), 1);
        assert_eq!(measured.pairs[0].method, "UsersService");
        assert_eq!(measured.pairs[0].reached, measured.pairs[0].ceiling);
    }
}

#[tokio::test]
async fn instrument_lookup_obeys_the_existing_sync_and_host_ceilings() {
    for destination in [Destination::TinkoffProd, Destination::TinkoffSandbox] {
        let scenario = Scenario::new_sync(
            "instrument-ceilings",
            destination,
            (0..BROKER_SYNC_REQUEST_CEILING).map(|_| LoopbackReply::complete(200, "{}")),
        );
        let request = direct_request(
            destination,
            "/tinkoff.public.invest.api.contract.v1.InstrumentsService/GetInstrumentBy",
        );
        for _ in 0..BROKER_SYNC_REQUEST_CEILING {
            scenario
                .outbound
                .send(&request, None)
                .await
                .expect("lookup within allowance");
        }
        assert!(scenario.outbound.send(&request, None).await.is_err());
        let measured = scenario.verify_and_print("instrument-ceilings", destination, None);
        assert_eq!(measured.max_sync, BROKER_SYNC_REQUEST_CEILING as usize);
        assert_eq!(measured.locally_refused, 1);
        assert_eq!(measured.pairs.len(), 1);
        assert_eq!(measured.pairs[0].method, "InstrumentsService");
        assert_eq!(measured.pairs[0].ceiling, 100);

        let planted: Vec<_> = (0..101)
            .map(|index| {
                planted_record(
                    Duration::from_millis(index * 500),
                    destination.base_url(),
                    "InstrumentsService",
                    index + 1,
                    index + 1,
                )
            })
            .collect();
        let measured = measure(&planted, 0, None).expect("known instrument budget");
        assert!(
            violations(&measured)
                .iter()
                .any(|name| name.contains("minute budget"))
        );
    }
}

#[tokio::test]
async fn instrument_lookup_cache_lasts_one_hour_without_spending_another_attempt() {
    let (_directory, database, _) = instance("instrument-cache");
    let clock = FakeTime::new();
    let server = LoopbackServer::start([
        LoopbackReply::complete(200, r#"{"instrument":{"uid":"invented-instrument-a"}}"#),
        LoopbackReply::complete(200, r#"{"instrument":{"uid":"invented-instrument-b"}}"#),
    ])
    .expect("instrument cache loopback");
    let gateway = Gateway::with_parts_for_database_with_response_cache(
        HttpClientHarness::new(&server),
        BUDGETS,
        Arc::clone(&clock) as Arc<dyn Clock>,
        Arc::clone(&clock) as Arc<dyn Sleeper>,
        BrokerEgress::On,
        &database,
    )
    .expect("instrument cache gateway");
    let allowance = RequestAllowance::new(1);
    let request = HttpRequest::post(
        Destination::TinkoffProd,
        "/tinkoff.public.invest.api.contract.v1.InstrumentsService/GetInstrumentBy",
        RequestBody::Json(
            r#"{"id":"invented-instrument-a","idType":"INSTRUMENT_ID_TYPE_UID"}"#.to_owned(),
        ),
    )
    .idempotent()
    .with_request_allowance(allowance);
    let first = gateway.send(&request, None).await.expect("first lookup");
    clock.advance(Duration::from_secs(3599));
    let cached = gateway
        .send(&request, None)
        .await
        .expect("cached lookup with spent allowance");
    assert_eq!(cached.body, first.body);
    clock.advance(Duration::from_secs(1));
    assert!(
        gateway.send(&request, None).await.is_err(),
        "expired cache must not bypass allowance"
    );
    let renewed = request.with_request_allowance(RequestAllowance::new(1));
    let fresh = gateway
        .send(&renewed, None)
        .await
        .expect("lookup after expiry");
    assert_ne!(fresh.body, first.body);
}
