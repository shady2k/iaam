//! Daily-queue scheduling subsystem: market series and broker accounts.
//!
//! There is no general-purpose job engine here: only the daily queue is
//! scheduled. The run policy itself is pure and therefore is tested without
//! sleeping, network access or background threads.
//!
//! The queue is off until the deployment names a market series or a broker
//! start date ([`MarketPlan`]): `serve` installs the plan the operator
//! configured, and the scheduler derives market targets from the journal and
//! the instrument catalogue and broker targets from the owner's bindings and
//! active access. Nothing is registered by hand, and an instance that names
//! neither reads no journal on the scheduler's behalf and opens no source.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use iaam_core::event::Event;
use iaam_core::event::corporate_action::CorporateAction;
use iaam_core::event::kind::EventKind;
use iaam_core::ids::{AccountId, InstrumentId, OwnerId};
use iaam_core::instrument::InstrumentKind;
use iaam_core::projection::active_instruments;
use time::{Date, Duration, OffsetDateTime, Time, UtcOffset};

use crate::AppServices;
use crate::error::AppError;
use crate::ports::{AliasView, InstrumentView, SoleOwner};
use crate::sync::{
    BrokerSyncRequest, MarketSource, MarketSyncRequest, MarketSyncResult, sync_broker_scheduled,
    sync_market,
};

/// Window during which the source may correct already published results.
pub const CORRECTION_WINDOW_DAYS: i64 = 21;
/// Buffer before the first event: it covers weekends and public holidays.
pub const INITIAL_PADDING_DAYS: i64 = 7;
/// Time after which the market's daily results are considered published.
#[must_use]
pub fn default_close_time() -> Time {
    Time::from_hms(19, 0, 0).expect("valid close time")
}
/// Time at which the queue starts by default: a few minutes after the close,
/// so a series synchronised the same evening is complete.
#[must_use]
pub fn default_queue_time() -> Time {
    Time::from_hms(19, 5, 0).expect("valid queue time")
}

/// Moscow time, the zone MOEX and the CBR publish in.
///
/// A schedule compared in UTC would run three hours late (iaam-5yf5): the
/// close time is a fact about the exchange, not about the process.
#[must_use]
pub fn market_offset() -> UtcOffset {
    UtcOffset::from_hms(3, 0, 0).expect("Moscow is three hours ahead of UTC")
}

/// Daily synchronisation settings for one series.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarketSchedule {
    close_time: Time,
    correction_window_days: i64,
    initial_padding_days: i64,
    offset: UtcOffset,
}

impl Default for MarketSchedule {
    fn default() -> Self {
        Self {
            close_time: default_close_time(),
            correction_window_days: CORRECTION_WINDOW_DAYS,
            initial_padding_days: INITIAL_PADDING_DAYS,
            offset: market_offset(),
        }
    }
}

impl MarketSchedule {
    /// The schedule of the market: the close time is read in [`market_offset`].
    #[must_use]
    pub fn new(close_time: Time, correction_window_days: i64, initial_padding_days: i64) -> Self {
        Self {
            close_time,
            correction_window_days,
            initial_padding_days,
            offset: market_offset(),
        }
    }

    /// Replace the time of day the queue runs at, keeping the market's zone.
    #[must_use]
    pub const fn at(mut self, close_time: Time) -> Self {
        self.close_time = close_time;
        self
    }

    #[must_use]
    pub const fn close_time(self) -> Time {
        self.close_time
    }

    #[must_use]
    pub const fn offset(self) -> UtcOffset {
        self.offset
    }

    /// The moment `now` in the market's own zone: the day and the time of day
    /// the schedule is written in.
    #[must_use]
    pub fn local(self, now: OffsetDateTime) -> OffsetDateTime {
        now.to_offset(self.offset)
    }

    /// Only the day's slot decides: the queue opens with the market's evening
    /// and not before, so the minutes before it read nothing.
    #[must_use]
    pub fn opened(self, now: OffsetDateTime) -> bool {
        self.local(now).time() >= self.close_time
    }

    /// Pure «is it time to run?» decision without sleeping or side effects.
    ///
    /// The day's attempt, not the day's publication, is what stops a second
    /// run: a source that refused this evening is not knocked on again every
    /// minute until midnight.
    #[must_use]
    pub fn should_run(self, now: OffsetDateTime, state: &ScheduleState) -> bool {
        let now = self.local(now);
        state.active && now.time() >= self.close_time && state.attempted != Some(now.date())
    }

    /// Range for an automatic run.
    ///
    /// The first run starts from the first event, and subsequent runs — from
    /// the rolling correction boundary. `None` means a closed position.
    #[must_use]
    pub fn window(
        self,
        today: Date,
        first_event: Date,
        state: &ScheduleState,
    ) -> Option<(Date, Date)> {
        if !state.active {
            return None;
        }
        let from = match state.last_run {
            Some(_) => today - Duration::days(self.correction_window_days.max(0)),
            None => first_event - Duration::days(self.initial_padding_days.max(0)),
        };
        Some((from.min(today), today))
    }

    /// Range for a manual run: a manual invocation does not wait for trading to close.
    #[must_use]
    pub fn manual_window(
        self,
        now: OffsetDateTime,
        first_event: Date,
        state: &ScheduleState,
    ) -> Option<(Date, Date)> {
        self.window(self.local(now).date(), first_event, state)
    }

    /// Range for a series that answers one sheet per day, not one range.
    ///
    /// The CBR's daily sheet is published for a single date, so the only
    /// honest range is the one the last published sheet did not reach: a
    /// skipped weekday is then fetched by the next run instead of being
    /// covered by a claim nobody made good on.
    #[must_use]
    pub fn sheet_window(self, today: Date, state: &ScheduleState) -> Option<(Date, Date)> {
        if !state.active {
            return None;
        }
        let from = match state.last_run {
            Some(published) => published + Duration::days(1),
            None => today - Duration::days(self.initial_padding_days.max(0)),
        };
        (from <= today).then_some((from, today))
    }
}

/// State of one registered series.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleState {
    active: bool,
    /// The day's run published: the next run starts from the correction
    /// boundary after it, and a sheet series continues from the day after it.
    last_run: Option<Date>,
    /// The day whose attempt was already made, published or not.
    attempted: Option<Date>,
}

impl ScheduleState {
    #[must_use]
    pub const fn never() -> Self {
        Self {
            active: true,
            last_run: None,
            attempted: None,
        }
    }

    #[must_use]
    pub const fn after(date: Date) -> Self {
        Self {
            active: true,
            last_run: Some(date),
            attempted: Some(date),
        }
    }

    /// The day's attempt was made and published nothing.
    #[must_use]
    pub const fn attempted_on(date: Date) -> Self {
        Self {
            active: true,
            last_run: None,
            attempted: Some(date),
        }
    }

    #[must_use]
    pub const fn inactive() -> Self {
        Self {
            active: false,
            last_run: None,
            attempted: None,
        }
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        self.active
    }

    pub fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    #[must_use]
    pub const fn last_run(self) -> Option<Date> {
        self.last_run
    }

    #[must_use]
    pub const fn attempted(self) -> Option<Date> {
        self.attempted
    }

    /// Record what one run did to the day.
    ///
    /// Publication advances both boundaries; a refusal or a parse failure
    /// spends the attempt alone, so tomorrow's window still reaches back to
    /// the history nobody has yet published.
    fn record(&mut self, today: Date, published: bool) {
        self.attempted = Some(today);
        if published {
            self.last_run = Some(today);
        }
    }
}

/// The instruments one journal fact is about.
///
/// A conversion names two: the security that left and the one that arrived.
/// Reading only trades and transfers would leave a security nobody bought in
/// this journal without a first date, and so without a price series.
fn event_instruments(kind: &EventKind) -> Vec<InstrumentId> {
    match kind {
        EventKind::Trade { instrument, .. }
        | EventKind::SecuritiesTransferOut { instrument, .. }
        | EventKind::OpeningPosition { instrument, .. }
        | EventKind::OfferExercise {
            action:
                iaam_core::event::offer::OfferExerciseAction::Settled { instrument, .. }
                | iaam_core::event::offer::OfferExerciseAction::Submitted { instrument, .. },
            ..
        } => vec![*instrument],
        EventKind::CorporateAction { action } => match action {
            CorporateAction::PartialRedemption { instrument, .. }
            | CorporateAction::Redemption { instrument, .. } => vec![*instrument],
            CorporateAction::Conversion {
                predecessor,
                successor,
                ..
            } => vec![*predecessor, *successor],
        },
        _ => Vec::new(),
    }
}

/// Instrument's first event date, or the first journal date for general series.
#[must_use]
pub fn first_event_date(events: &[Event], instrument: Option<InstrumentId>) -> Option<Date> {
    match instrument {
        Some(instrument) => first_event_by_instrument(events).get(&instrument).copied(),
        None => events
            .iter()
            .filter_map(|event| event.dates.effective_date())
            .min(),
    }
}

/// First dated fact per instrument, in one pass over the journal.
///
/// One pass because the caller needs this for every target: asking the
/// question per instrument walked the whole journal once per target, and the
/// queue answers it every minute of the day.
#[must_use]
pub fn first_event_by_instrument(events: &[Event]) -> BTreeMap<InstrumentId, Date> {
    let mut first = BTreeMap::new();
    for event in events {
        let Some(day) = event.dates.effective_date() else {
            continue;
        };
        for instrument in event_instruments(&event.kind) {
            first
                .entry(instrument)
                .and_modify(|known: &mut Date| {
                    if day < *known {
                        *known = day;
                    }
                })
                .or_insert(day);
        }
    }
    first
}

/// One typed market series a deployment asks the queue to keep fresh.
///
/// A series is named by its kind, never by a URL or an instrument: which
/// instruments a MOEX series covers is read from the journal and the
/// instrument catalogue on every pass, so a security bought today is
/// synchronised tonight without a restart and without a new setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarketSeries {
    /// Every active instrument that carries a `moex_secid` alias and a board
    /// in its metadata, read on this engine and market of MOEX ISS.
    Moex { engine: String, market: String },
    /// The CBR's daily rate sheet.
    CbrDaily,
    /// The CBR's key rate.
    CbrKeyRate,
}

impl MarketSeries {
    /// How the series is written in the operator's setting and the log.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Moex { engine, market } => format!("moex:{engine}:{market}"),
            Self::CbrDaily => "cbr_daily".to_owned(),
            Self::CbrKeyRate => "cbr_key_rate".to_owned(),
        }
    }
}

/// The broker half of the daily queue: every bound account whose access is
/// active is synchronised from this start date through today, once a day.
///
/// The start date is the whole window on every pass. It is deliberately not a
/// cursor: a pass that could not read the range says so, and the next pass
/// asks for the same range again rather than advancing past the gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrokerSyncPlan {
    from: Date,
}

impl BrokerSyncPlan {
    /// The queue's broker targets run from `from` through the day of the pass.
    #[must_use]
    pub const fn new(from: Date) -> Self {
        Self { from }
    }

    #[must_use]
    pub const fn from(self) -> Date {
        self.from
    }

    /// The range one pass reads, or `None` while the configured start is still
    /// in the future.
    #[must_use]
    pub fn window(self, today: Date) -> Option<(Date, Date)> {
        (self.from <= today).then_some((self.from, today))
    }
}

/// What the daily queue synchronises, and when.
///
/// An empty `series` and no broker plan is the default and means off: the
/// queue then reads nothing and opens no source. The operator sets it, and one
/// variable is the switch for each half, so an instance that was never told
/// about the queue cannot start calling sources by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketPlan {
    series: Vec<MarketSeries>,
    broker_sync: Option<BrokerSyncPlan>,
    schedule: MarketSchedule,
}

impl Default for MarketPlan {
    fn default() -> Self {
        Self {
            series: Vec::new(),
            broker_sync: None,
            schedule: MarketSchedule::default().at(default_queue_time()),
        }
    }
}

impl MarketPlan {
    #[must_use]
    pub fn new(series: Vec<MarketSeries>, schedule: MarketSchedule) -> Self {
        Self {
            series,
            broker_sync: None,
            schedule,
        }
    }

    /// Add the broker half: bound accounts are synchronised from `from`.
    #[must_use]
    pub const fn with_broker_sync(mut self, from: Date) -> Self {
        self.broker_sync = Some(BrokerSyncPlan::new(from));
        self
    }

    /// The queue off, whatever the schedule says.
    #[must_use]
    pub fn off() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_off(&self) -> bool {
        self.series.is_empty() && self.broker_sync.is_none()
    }

    #[must_use]
    pub const fn broker_sync(&self) -> Option<BrokerSyncPlan> {
        self.broker_sync
    }

    #[must_use]
    pub fn series(&self) -> &[MarketSeries] {
        &self.series
    }

    #[must_use]
    pub const fn schedule(&self) -> MarketSchedule {
        self.schedule
    }
}

/// One MOEX series of one instrument, derived from the catalogue.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MoexSeries {
    pub instrument: InstrumentId,
    pub engine: String,
    pub market: String,
    pub board: String,
    pub secid: String,
    /// First day this MOEX code names this instrument.
    ///
    /// A code can belong to one security and later to another. Asking for a
    /// year of history under today's code would file the earlier security's
    /// rows under this instrument, so the series starts no earlier than the
    /// day the code became this instrument's.
    pub secid_from: Date,
}

/// Why an instrument an operator asked to follow is not followed.
///
/// A reason rather than a guess: a board or a MOEX code that is invented from
/// a ticker would synchronise somebody else's security under this
/// instrument's identifier, and nothing downstream could tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MoexSkip {
    /// The catalogue holds no `moex_secid` alias valid today.
    NoSecid,
    /// Two MOEX codes are valid today, so the series cannot be named.
    AmbiguousSecid,
    /// The catalogue holds a MOEX code but no board, so no series can be
    /// named for it.
    NoBoard,
    /// The kind is unset, so no MOEX market can be shown to hold the board.
    NoKind,
    /// The instrument's kind is not traded in the configured MOEX market.
    WrongMarket,
}

impl MoexSkip {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoSecid => "no_moex_secid_alias",
            Self::AmbiguousSecid => "ambiguous_moex_secid_alias",
            Self::NoBoard => "no_board_metadata",
            Self::NoKind => "no_instrument_kind",
            Self::WrongMarket => "board_is_not_in_this_market",
        }
    }
}

/// Whether a MOEX market holds this kind of instrument.
///
/// The queue is told a market, not a board, and a board belongs to one market
/// of the exchange. Without this the same board would be asked of every
/// configured market: the answer for the wrong one is a well-formed empty
/// block, which is published as a success with no rows and no gap.
fn market_holds(market: &str, kind: InstrumentKind) -> bool {
    match market {
        "shares" => matches!(
            kind,
            InstrumentKind::Share | InstrumentKind::DepositaryReceipt | InstrumentKind::Etf
        ),
        "bonds" => kind == InstrumentKind::Bond,
        // A market the table does not describe keeps the deployment's word:
        // the operator named it, and refusing it here would silently drop a
        // series somebody asked for.
        _ => true,
    }
}

/// The MOEX series the queue would run, and the instruments it cannot follow.
///
/// Pure: the journal's active set, the catalogue and today's date go in, the
/// targets come out, so the derivation is tested without a store, a clock or
/// the network.
#[must_use]
pub fn moex_series(
    active: &BTreeSet<InstrumentId>,
    instruments: &[InstrumentView],
    aliases: &[AliasView],
    venues: &[MarketSeries],
    today: Date,
) -> (Vec<MoexSeries>, BTreeSet<(InstrumentId, MoexSkip)>) {
    let mut secids: BTreeMap<InstrumentId, BTreeSet<(String, Date)>> = BTreeMap::new();
    for alias in aliases {
        if alias.namespace != "moex_secid"
            || alias.valid_from > today
            || alias.valid_to.is_some_and(|end| today >= end)
        {
            continue;
        }
        secids
            .entry(alias.instrument)
            .or_default()
            .insert((alias.value.clone(), alias.valid_from));
    }
    let boards: BTreeMap<InstrumentId, String> = instruments
        .iter()
        .filter_map(|instrument| {
            instrument
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.board.clone())
                .map(|board| (instrument.id, board))
        })
        .collect();
    let kinds: BTreeMap<InstrumentId, InstrumentKind> = instruments
        .iter()
        .filter_map(|instrument| {
            instrument
                .kind
                .as_deref()
                .and_then(InstrumentKind::from_code)
                .map(|kind| (instrument.id, kind))
        })
        .collect();

    let mut series = Vec::new();
    let mut skipped = BTreeSet::new();
    for target in active {
        let Some(codes) = secids.get(target) else {
            skipped.insert((*target, MoexSkip::NoSecid));
            continue;
        };
        // Two codes valid today cannot be told apart: choosing one by
        // spelling would name somebody else's series half the time.
        if codes.len() != 1 {
            skipped.insert((*target, MoexSkip::AmbiguousSecid));
            continue;
        }
        let (secid, secid_from) = codes.iter().next().expect("exactly one active code");
        let Some(board) = boards.get(target) else {
            skipped.insert((*target, MoexSkip::NoBoard));
            continue;
        };
        let Some(kind) = kinds.get(target) else {
            skipped.insert((*target, MoexSkip::NoKind));
            continue;
        };
        let mut followed = false;
        for venue in venues {
            if let MarketSeries::Moex { engine, market } = venue {
                if !market_holds(market, *kind) {
                    continue;
                }
                followed = true;
                series.push(MoexSeries {
                    instrument: *target,
                    engine: engine.clone(),
                    market: market.clone(),
                    board: board.clone(),
                    secid: secid.clone(),
                    secid_from: *secid_from,
                });
            }
        }
        if !followed {
            skipped.insert((*target, MoexSkip::WrongMarket));
        }
    }
    (series, skipped)
}

/// The targets the queue keeps between passes, each beside the key that names
/// it in the journal-derived plan.
type Registered = Vec<(TargetKey, Arc<MarketSyncJob>)>;

/// One source of the queue: what the scheduler keeps and what it compares to
/// decide whether a target already exists.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TargetKey {
    Moex(MoexSeries),
    CbrDaily,
    CbrKeyRate,
}

impl TargetKey {
    fn source(&self) -> MarketSource {
        match self {
            Self::Moex(series) => MarketSource::Moex {
                engine: series.engine.clone(),
                market: series.market.clone(),
                board: series.board.clone(),
                secid: series.secid.clone(),
                instrument: series.instrument,
            },
            Self::CbrDaily => MarketSource::CbrDaily,
            Self::CbrKeyRate => MarketSource::CbrKeyRate,
        }
    }
}

/// One market series and its daily synchronisation.
pub struct MarketSyncJob {
    services: Arc<AppServices>,
    source: MarketSource,
    first_event: Mutex<Date>,
    schedule: MarketSchedule,
    state: Mutex<ScheduleState>,
}

impl MarketSyncJob {
    #[must_use]
    pub fn new(services: Arc<AppServices>, source: MarketSource, first_event: Date) -> Self {
        Self::with_schedule(services, source, first_event, MarketSchedule::default())
    }

    #[must_use]
    pub fn with_schedule(
        services: Arc<AppServices>,
        source: MarketSource,
        first_event: Date,
        schedule: MarketSchedule,
    ) -> Self {
        Self {
            services,
            source,
            first_event: Mutex::new(first_event),
            schedule,
            state: Mutex::new(ScheduleState::never()),
        }
    }

    /// The series as the log names it — never a body, a secret or a broker
    /// number.
    #[must_use]
    pub fn series_text(&self) -> String {
        match &self.source {
            MarketSource::Moex {
                engine,
                market,
                board,
                secid,
                ..
            } => format!("moex:{engine}:{market}:{board}:{secid}"),
            MarketSource::CbrDaily => "cbr_daily".to_owned(),
            MarketSource::CbrDynamic {
                cbr_currency_id, ..
            } => format!("cbr_dynamic:{cbr_currency_id}"),
            MarketSource::CbrKeyRate => "cbr_key_rate".to_owned(),
        }
    }

    fn set_first_event(&self, first_event: Date) {
        *self
            .first_event
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = first_event;
    }

    pub fn set_active(&self, active: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.set_active(active);
    }

    #[must_use]
    pub fn state(&self) -> ScheduleState {
        *self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Run the series if the daily window has already opened.
    pub async fn run_if_due(
        &self,
        now: OffsetDateTime,
    ) -> Result<Option<MarketSyncResult>, AppError> {
        let today = self.schedule.local(now).date();
        let window = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !self.schedule.should_run(now, &state) {
                return Ok(None);
            }
            if self.is_daily_sheet() {
                self.schedule.sheet_window(today, &state)
            } else {
                let first_event = *self
                    .first_event
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                self.schedule.window(today, first_event, &state)
            }
        };
        let Some((from, to)) = window else {
            return Ok(None);
        };
        let result = self.run(from, to).await;
        let published = matches!(&result, Ok(outcome) if outcome.published());
        // A series another run holds is not the day's answer: its lease is an
        // availability limit, and the next tick after it expires is when this
        // run is worth making (§ADR 0042).
        if !matches!(&result, Err(AppError::SyncInProgress { .. })) {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record(today, published);
        }
        result.map(Some)
    }

    /// Whether the source answers one sheet per day rather than one range.
    fn is_daily_sheet(&self) -> bool {
        matches!(self.source, MarketSource::CbrDaily)
    }

    /// Run the series manually regardless of the time of day.
    pub async fn run_now(&self, now: OffsetDateTime) -> Result<Option<MarketSyncResult>, AppError> {
        let today = self.schedule.local(now).date();
        let window = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let first_event = *self
                .first_event
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.schedule.manual_window(now, first_event, &state)
        };
        let Some((from, to)) = window else {
            return Ok(None);
        };
        let result = self.run(from, to).await;
        let published = matches!(&result, Ok(outcome) if outcome.published());
        if result.is_ok() {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record(today, published);
        }
        result.map(Some)
    }

    async fn run(&self, from: Date, to: Date) -> Result<MarketSyncResult, AppError> {
        let request = MarketSyncRequest {
            source: self.source.clone(),
            from,
            to,
        };
        // The main connection: publication is one transaction with the run's
        // completion (ADR 0042 point 1).
        let result = sync_market(
            self.services.store.as_ref(),
            self.services.http.as_ref(),
            request,
        )
        .await;
        match &result {
            Ok(outcome) => tracing::info!(
                series = %self.series_text(),
                from = %from,
                to = %to,
                outcome = outcome.status(),
                reason = outcome.reason_code.unwrap_or("none"),
                rows = outcome.rows,
                "market series synchronised"
            ),
            Err(error) => tracing::warn!(
                series = %self.series_text(),
                from = %from,
                to = %to,
                outcome = "failed",
                reason = error.code(),
                "market series could not be synchronised"
            ),
        }
        result
    }
}

/// What one broker target did in a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerTargetStatus {
    /// The broker answered and every row it stated was recorded.
    Success,
    /// The broker answered, but the requested interval is not wholly covered:
    /// the reason code says which part is missing.
    Partial,
    /// The target was attempted and failed; nothing of that attempt was
    /// written.
    Failure,
    /// No traversal was attempted here, because another run already held the
    /// account. This is not a failure: the other run is the one that counts.
    Skipped,
}

impl BrokerTargetStatus {
    /// The word the log and the queue's answer use.
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Partial => "partial",
            Self::Failure => "failure",
            Self::Skipped => "skipped",
        }
    }
}

/// One broker target's answer in a pass.
///
/// No broker number, response body or secret is part of it: a reader can name
/// the account by its iaam identifier, the broker by its code, the range and
/// the outcome, and nothing else is needed to act.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerQueueResult {
    pub account: AccountId,
    pub broker: String,
    pub from: Date,
    pub to: Date,
    pub status: BrokerTargetStatus,
    /// Stable code: a coverage reason for `partial`, the refusal's code for
    /// `failure`, and the wait's code for `skipped`. `None` on success.
    pub reason_code: Option<&'static str>,
    pub recorded: usize,
    pub duplicates: usize,
    pub set_aside: usize,
}

/// Everything one pass of the daily queue did.
#[derive(Debug, Default)]
pub struct QueueTick {
    pub market: Vec<Result<MarketSyncResult, AppError>>,
    pub broker: Vec<BrokerQueueResult>,
}

impl QueueTick {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.market.is_empty() && self.broker.is_empty()
    }

    #[must_use]
    pub fn failed(&self) -> usize {
        self.market.iter().filter(|result| result.is_err()).count()
            + self
                .broker
                .iter()
                .filter(|result| result.status == BrokerTargetStatus::Failure)
                .count()
    }
}

/// One broker target's line: the time, the range, the outcome and a reason
/// or limit code. Never a broker number, a response body or a secret.
fn log_broker_result(now: OffsetDateTime, result: &BrokerQueueResult) {
    tracing::info!(
        at = %now,
        from = %result.from,
        to = %result.to,
        broker = %result.broker,
        account = %result.account.inner(),
        initiator = "schedule",
        outcome = result.status.text(),
        reason = result.reason_code.unwrap_or("none"),
        recorded = result.recorded,
        duplicates = result.duplicates,
        set_aside = result.set_aside,
        "broker target finished"
    );
}

/// Scheduler for the daily queue: market series and bound broker accounts.
///
/// The plan is the deployment's word on what to follow; the targets it runs
/// are re-derived on every pass — market series from the journal, broker
/// targets from the owner's bindings and active access — so the queue follows
/// what the instance actually holds.
pub struct MarketScheduler {
    services: Arc<AppServices>,
    plan: Mutex<MarketPlan>,
    jobs: Arc<Mutex<Registered>>,
    /// Instruments already reported as skipped, so one missing board is a log
    /// line rather than a line every minute.
    skipped: Mutex<BTreeSet<(InstrumentId, MoexSkip)>>,
    /// The Moscow day whose pass settled every target it found.
    settled: Mutex<Option<Date>>,
    stopped: AtomicBool,
    /// Held for the length of one pass, so a shutdown can wait for the pass
    /// it interrupted to finish instead of tearing a write.
    pass: tokio::sync::Mutex<()>,
}

impl MarketScheduler {
    #[must_use]
    pub fn new(services: Arc<AppServices>) -> Self {
        Self {
            services,
            plan: Mutex::new(MarketPlan::off()),
            jobs: Arc::new(Mutex::new(Vec::new())),
            skipped: Mutex::new(BTreeSet::new()),
            settled: Mutex::new(None),
            stopped: AtomicBool::new(false),
            pass: tokio::sync::Mutex::new(()),
        }
    }

    /// Install the deployment's plan. Called once, before the server starts.
    pub fn set_plan(&self, plan: MarketPlan) {
        *self
            .plan
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = plan;
    }

    #[must_use]
    pub fn plan(&self) -> MarketPlan {
        self.plan
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Stop taking new passes. The pass already under way is not interrupted.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    /// Wait until a pass under way has finished.
    pub async fn wait_idle(&self) {
        std::mem::drop(self.pass.lock().await);
    }

    fn report_skips(&self, skipped: &BTreeSet<(InstrumentId, MoexSkip)>) {
        let mut reported = self
            .skipped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (instrument, reason) in skipped {
            if reported.insert((*instrument, *reason)) {
                tracing::warn!(
                    instrument = %instrument.inner(),
                    reason = reason.code(),
                    "instrument is not followed by the market queue"
                );
            }
        }
        reported.retain(|entry| skipped.contains(entry));
    }

    /// One pass: the targets the journal and the plan produce, run in turn.
    ///
    /// The targets are derived before anything is run, so every series in the
    /// pass sees the same journal; a failure is returned with its series and
    /// does not stop the rest. The returned flag says whether a target still
    /// wants this day's tick, which is what keeps the queue from reading the
    /// journal every minute of every day.
    async fn pass(
        &self,
        plan: &MarketPlan,
        now: OffsetDateTime,
    ) -> Result<
        (
            Vec<Result<MarketSyncResult, AppError>>,
            Vec<BrokerQueueResult>,
            bool,
        ),
        AppError,
    > {
        let owner = match self.services.tokens.sole_owner().await? {
            SoleOwner::Single(owner) => owner,
            // No owner, or several: there is nothing one queue could follow.
            SoleOwner::None | SoleOwner::Several => {
                self.jobs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clear();
                return Ok((Vec::new(), Vec::new(), false));
            }
        };
        let schedule = plan.schedule();
        let today = schedule.local(now).date();
        // Through today, not through `Date::MAX`: a sale agreed today for
        // settlement tomorrow has already left the position, and the queue
        // follows what is held today.
        let events = self
            .services
            .store
            .load_events_through(owner, today)
            .await?;
        let general = first_event_date(&events, None);

        // A map, not a vector: one target per key, and a lookup that does not
        // walk the list for every target.
        let mut desired: BTreeMap<TargetKey, Date> = BTreeMap::new();
        for series in plan.series() {
            match series {
                // The CBR's daily sheet needs a date, not a journal: an
                // instance that holds nothing yet still needs today's rates.
                MarketSeries::CbrDaily => {
                    desired.insert(TargetKey::CbrDaily, today);
                }
                MarketSeries::CbrKeyRate => {
                    desired.insert(TargetKey::CbrKeyRate, general.unwrap_or(today));
                }
                MarketSeries::Moex { .. } => {}
            }
        }

        let moex_venues: Vec<MarketSeries> = plan
            .series()
            .iter()
            .filter(|series| matches!(series, MarketSeries::Moex { .. }))
            .cloned()
            .collect();
        if !moex_venues.is_empty() {
            // A journal the queue cannot project, or a catalogue it cannot
            // read, costs the MOEX targets alone: the CBR's series are
            // independent goals, and a failure here must not silently take
            // them away.
            match self.moex_targets(&events, &moex_venues, today).await {
                Ok(targets) => desired.extend(targets),
                Err(error) => tracing::warn!(
                    reason = error.code(),
                    "market queue: MOEX targets not derived this pass"
                ),
            }
        }

        let running = self.registered(desired, schedule);
        let mut results = Vec::new();
        let mut retry = false;
        for job in running {
            // A shutdown that arrived mid-pass stops the queue from taking
            // the next target; the one under way still finishes and
            // publishes.
            if self.stopped.load(Ordering::SeqCst) {
                break;
            }
            match job.run_if_due(now).await {
                Ok(Some(result)) => results.push(Ok(result)),
                Ok(None) => {}
                Err(error) => {
                    retry = retry || matches!(error, AppError::SyncInProgress { .. });
                    results.push(Err(error));
                }
            }
        }
        // A shutdown that arrived during the market half also stops the queue
        // from taking the broker half.
        if self.stopped.load(Ordering::SeqCst) {
            return Ok((results, Vec::new(), retry));
        }
        let (broker, broker_retry) = self.broker_pass(plan, owner, today, now).await;
        Ok((results, broker, retry || broker_retry))
    }

    /// The broker half of one pass: every bound account whose access is active,
    /// one after another.
    ///
    /// The range is the configured start through today on every pass, never a
    /// cursor. A target's failure is its own answer and does not stop the
    /// next; a target another run holds is skipped, and the pass stays open so
    /// a later tick may still make its run once the manual one ends.
    async fn broker_pass(
        &self,
        plan: &MarketPlan,
        owner: OwnerId,
        today: Date,
        now: OffsetDateTime,
    ) -> (Vec<BrokerQueueResult>, bool) {
        let Some(broker_plan) = plan.broker_sync() else {
            return (Vec::new(), false);
        };
        let Some((from, to)) = broker_plan.window(today) else {
            tracing::info!(
                at = %now,
                from = %broker_plan.from(),
                to = %today,
                outcome = "skipped",
                reason = "range_not_open",
                "broker queue: configured start is after today"
            );
            return (Vec::new(), false);
        };
        let targets = match self.services.store.broker_sync_targets(owner).await {
            Ok(targets) => targets,
            Err(error) => {
                tracing::warn!(
                    at = %now,
                    from = %from,
                    to = %to,
                    outcome = "failure",
                    reason = error.code(),
                    "broker queue: targets could not be read"
                );
                return (Vec::new(), false);
            }
        };
        let mut results = Vec::with_capacity(targets.len());
        let mut retry = false;
        for target in targets {
            if self.stopped.load(Ordering::SeqCst) {
                break;
            }
            let account = target.account;
            let broker = target.broker;
            let channel = match self
                .services
                .channels
                .clone()
                .open(owner, broker.as_str())
                .await
            {
                Ok(channel) => channel,
                Err(error) => {
                    let result = BrokerQueueResult {
                        account,
                        broker: broker.as_str().to_owned(),
                        from,
                        to,
                        status: BrokerTargetStatus::Failure,
                        reason_code: Some(error.code()),
                        recorded: 0,
                        duplicates: 0,
                        set_aside: 0,
                    };
                    log_broker_result(now, &result);
                    results.push(result);
                    continue;
                }
            };
            let request = BrokerSyncRequest {
                broker_code: broker.clone(),
                account,
                from,
                to,
            };
            let outcome =
                sync_broker_scheduled(&self.services, owner, channel.as_ref(), request).await;
            let result = match outcome {
                Ok(outcome) => {
                    let partial = outcome.partial_reason();
                    BrokerQueueResult {
                        account,
                        broker: broker.as_str().to_owned(),
                        from,
                        to,
                        status: if partial.is_some() {
                            BrokerTargetStatus::Partial
                        } else {
                            BrokerTargetStatus::Success
                        },
                        reason_code: partial,
                        recorded: outcome.recorded.len(),
                        duplicates: outcome.duplicates,
                        set_aside: outcome.set_aside,
                    }
                }
                Err(AppError::Conflict { what })
                    if what.contains("sync of this account is already running") =>
                {
                    retry = true;
                    BrokerQueueResult {
                        account,
                        broker: broker.as_str().to_owned(),
                        from,
                        to,
                        status: BrokerTargetStatus::Skipped,
                        reason_code: Some("sync_in_progress"),
                        recorded: 0,
                        duplicates: 0,
                        set_aside: 0,
                    }
                }
                Err(error) => BrokerQueueResult {
                    account,
                    broker: broker.as_str().to_owned(),
                    from,
                    to,
                    status: BrokerTargetStatus::Failure,
                    reason_code: Some(error.code()),
                    recorded: 0,
                    duplicates: 0,
                    set_aside: 0,
                },
            };
            log_broker_result(now, &result);
            results.push(result);
        }
        (results, retry)
    }

    /// The MOEX targets the journal and the catalogue name, and their first
    /// dated fact.
    async fn moex_targets(
        &self,
        events: &[Event],
        venues: &[MarketSeries],
        today: Date,
    ) -> Result<Vec<(TargetKey, Date)>, AppError> {
        let active = active_instruments(events).map_err(AppError::Schedule)?;
        let instruments = self.services.directory.list_instruments().await?;
        let aliases = self.services.directory.list_aliases().await?;
        let (series, skipped) = moex_series(&active, &instruments, &aliases, venues, today);
        self.report_skips(&skipped);
        let first = first_event_by_instrument(events);
        let mut targets = Vec::new();
        for entry in series {
            // The code names this instrument only from `secid_from`: a request
            // reaching further back would file another security's rows here.
            if let Some(mut day) = first.get(&entry.instrument).copied() {
                day = day.max(entry.secid_from);
                targets.push((TargetKey::Moex(entry), day));
            }
        }
        Ok(targets)
    }

    /// Bring the registered targets in line with this pass and return those
    /// that are due, in a stable order.
    fn registered(
        &self,
        desired: BTreeMap<TargetKey, Date>,
        schedule: MarketSchedule,
    ) -> Vec<Arc<MarketSyncJob>> {
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A target the journal no longer produces stops being followed: the
        // instrument was redeemed, or its series is no longer configured.
        jobs.retain(|(key, _)| desired.contains_key(key));
        desired
            .into_iter()
            .map(
                |(key, first)| match jobs.iter_mut().find(|(known, _)| known == &key) {
                    Some((_, job)) => {
                        job.set_first_event(first);
                        job.clone()
                    }
                    None => {
                        let job = Arc::new(MarketSyncJob::with_schedule(
                            self.services.clone(),
                            key.source(),
                            first,
                            schedule,
                        ));
                        jobs.push((key, job.clone()));
                        job
                    }
                },
            )
            .collect()
    }

    /// The market half's answer, kept for the callers written against it.
    pub async fn tick(&self, now: OffsetDateTime) -> Vec<Result<MarketSyncResult, AppError>> {
        self.tick_report(now).await.market
    }

    /// One pass of the whole daily queue: the market targets, then the broker
    /// targets.
    pub async fn tick_report(&self, now: OffsetDateTime) -> QueueTick {
        if self.stopped.load(Ordering::SeqCst) {
            return QueueTick::default();
        }
        let plan = self.plan();
        if plan.is_off() {
            return QueueTick::default();
        }
        let schedule = plan.schedule();
        let today = schedule.local(now).date();
        // The two cheap gates come before any read: the market's evening has
        // not opened, or this day's pass has already settled every target.
        // Without them the queue re-derived its targets from the whole
        // journal every minute of the day for one run.
        if !schedule.opened(now) || self.day_is_settled(today) {
            return QueueTick::default();
        }
        let _pass = self.pass.lock().await;
        // Re-checked under the lock: a shutdown that arrived while this tick
        // waited for the pass must still stop it before it writes.
        if self.stopped.load(Ordering::SeqCst) || self.day_is_settled(today) {
            return QueueTick::default();
        }
        match self.pass(&plan, now).await {
            Ok((market, broker, retry)) => {
                if !retry {
                    *self
                        .settled
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(today);
                }
                QueueTick { market, broker }
            }
            Err(error) => {
                tracing::warn!(
                    reason = error.code(),
                    "daily queue: pass could not be prepared"
                );
                QueueTick {
                    market: vec![Err(error)],
                    broker: Vec::new(),
                }
            }
        }
    }

    fn day_is_settled(&self, today: Date) -> bool {
        *self
            .settled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            == Some(today)
    }

    /// Start minute-by-minute polling. The decision whether to actually run remains
    /// in the pure `MarketSchedule::should_run`, so tests do not need sleep.
    #[must_use]
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                interval.tick().await;
                if self.stopped.load(Ordering::SeqCst) {
                    break;
                }
                let results = self.tick_report(OffsetDateTime::now_utc()).await;
                // Each target logs its own outcome with its series or broker,
                // and a failure of the pass itself is logged where it is
                // caught; this line is what a run of the queue leaves behind
                // when it did something.
                if !results.is_empty() {
                    tracing::debug!(
                        targets = results.market.len() + results.broker.len(),
                        failed = results.failed(),
                        "daily queue: pass finished"
                    );
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::{date, datetime};
    use time::{OffsetDateTime, Time, UtcOffset};

    use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates};
    use iaam_core::event::corporate_action::CorporateAction;
    use iaam_core::event::kind::{EventKind, TradeSide};
    use iaam_core::event::leg::Leg;
    use iaam_core::event::offer::OfferExerciseAction;
    use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
    use iaam_core::event::{Confidence, Relation};
    use iaam_core::ids::{AccountId, CustodyId, EventId, OwnerId, SourceId};
    use iaam_core::money::{CurrencyCode, Money, PerUnitAmount, PostedMinor, Quantity};
    use iaam_core::numeric::decimal::Dec;
    use rust_decimal::Decimal;

    fn qty(n: i64) -> Quantity {
        Quantity(Dec::new(Decimal::from(n)))
    }

    fn rub(minor: i64) -> Money {
        Money::new(PostedMinor::new(minor), CurrencyCode::Rub)
    }

    fn event_of(kind: EventKind, legs: Vec<Leg>) -> Event {
        let account = AccountId::new_random();
        let day = date!(2026 - 06 - 15);
        Event {
            id: EventId::new_random(),
            owner: OwnerId::new_random(),
            account,
            kind,
            dates: EventDates::for_cash(CashPostedDate(day)),
            order: EffectiveOrder::new(day, 0),
            legs,
            provenance: Provenance::new(
                SourceId::new_random(),
                RawHash::parse(&"c".repeat(64)).unwrap(),
                ParserVersion("test/1".into()),
            ),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: None,
        }
    }

    fn bought(instrument: InstrumentId, quantity: i64) -> Event {
        event_of(
            EventKind::Trade {
                side: TradeSide::Buy,
                instrument,
                quantity: qty(quantity),
                gross: rub(-1_000_000),
                fee: None,
                accrued_interest: None,
                basis_fee: None,
                basis_fee_exact: None,
            },
            Vec::new(),
        )
    }

    fn dated_event_of(day: Date, kind: EventKind) -> Event {
        let mut event = event_of(kind, Vec::new());
        event.dates = EventDates::for_cash(CashPostedDate(day));
        event.order = EffectiveOrder::new(day, 0);
        event
    }

    fn converted(predecessor: InstrumentId, successor: InstrumentId) -> Event {
        dated_event_of(
            date!(2026 - 09 - 01),
            EventKind::CorporateAction {
                action: CorporateAction::Conversion {
                    predecessor,
                    successor,
                    custody: CustodyId::new_random(),
                    ratio: Dec::one(),
                    quantity_in: qty(10),
                    quantity_out: qty(10),
                    fractional:
                        iaam_core::event::corporate_action::FractionalTreatment::NotApplicable,
                    compensation: None,
                    effective_date: date!(2026 - 09 - 01),
                    record_date: None,
                    grounds: None,
                    basis_transfer:
                        iaam_core::event::corporate_action::BasisTransferRule::CarryOver,
                },
            },
        )
    }

    fn amortised(instrument: InstrumentId) -> Event {
        event_of(
            EventKind::CorporateAction {
                action: CorporateAction::PartialRedemption {
                    instrument,
                    custody: Some(CustodyId::new_random()),
                    quantity: qty(10),
                    principal_returned_per_unit: PerUnitAmount::new(
                        Dec::new(Decimal::from(200)),
                        CurrencyCode::Rub,
                    ),
                    compensation: rub(2_000),
                    effective_date: date!(2026 - 06 - 15),
                    record_date: None,
                    grounds: None,
                    basis_allocation: iaam_core::event::allocation::BasisAllocation::default(),
                },
            },
            Vec::new(),
        )
    }

    #[test]
    fn amortisation_does_not_change_the_position_count() {
        // §6.5: amortisation pays out cash, but the quantity of securities
        // does not decrease. A negative delta would stop synchronising
        // the price of an active security.
        let instrument = InstrumentId::new_random();
        let events = vec![bought(instrument, 10), amortised(instrument)];
        assert!(active_instruments(&events).unwrap().contains(&instrument));
    }

    #[test]
    fn a_redeemed_bond_stops_being_active() {
        let instrument = InstrumentId::new_random();
        let redeemed = event_of(
            EventKind::CorporateAction {
                action: CorporateAction::Redemption {
                    instrument,
                    custody: Some(CustodyId::new_random()),
                    quantity: qty(10),
                    principal_returned_per_unit: iaam_core::money::ReturnedPrincipal::PerUnit(
                        PerUnitAmount::new(Dec::new(Decimal::from(800)), CurrencyCode::Rub),
                    ),
                    compensation: rub(8_000),
                    effective_date: date!(2026 - 12 - 15),
                    record_date: None,
                    grounds: None,
                },
            },
            Vec::new(),
        );
        let events = vec![bought(instrument, 10), redeemed];
        assert!(!active_instruments(&events).unwrap().contains(&instrument));
    }

    #[test]
    fn a_conversion_moves_the_count_from_predecessor_to_successor() {
        // Substitution changes the quantities of two securities at once: reducing it
        // to one would leave the predecessor permanently active.
        let predecessor = InstrumentId::new_random();
        let successor = InstrumentId::new_random();
        let active =
            active_instruments(&[bought(predecessor, 10), converted(predecessor, successor)])
                .unwrap();
        assert!(!active.contains(&predecessor));
        assert!(active.contains(&successor));
    }

    #[test]
    fn a_settled_offer_removes_the_bought_back_quantity() {
        let instrument = InstrumentId::new_random();
        let settled = event_of(
            EventKind::OfferExercise {
                action: OfferExerciseAction::Settled {
                    submission: iaam_core::event::offer::OfferSubmissionId::new_random(),
                    instrument,
                    custody: CustodyId::new_random(),
                    quantity: qty(10),
                    gross: rub(1_000_000),
                    fee: None,
                    accrued_interest: None,
                },
            },
            Vec::new(),
        );
        let events = vec![bought(instrument, 10), settled];
        assert!(!active_instruments(&events).unwrap().contains(&instrument));
    }

    #[test]
    fn a_failed_attempt_leaves_the_history_window_open() {
        // A first attempt that published nothing must not shrink tomorrow's
        // window to the correction boundary: the history nobody has is still
        // owed.
        let schedule = MarketSchedule::default();
        let today = date!(2026 - 08 - 26);
        let first_event = date!(2024 - 01 - 15);
        let state = ScheduleState::attempted_on(today);
        assert_eq!(
            schedule.window(today, first_event, &state),
            Some((date!(2024 - 01 - 08), today)),
        );
        // The same, published: the correction window takes over.
        assert_eq!(
            schedule.window(today, first_event, &ScheduleState::after(today)),
            Some((date!(2026 - 08 - 05), today)),
        );
        // Either way the day is not attempted a second time.
        let slot =
            OffsetDateTime::new_in_offset(today, Time::from_hms(16, 5, 0).unwrap(), UtcOffset::UTC);
        assert!(!schedule.should_run(slot, &state));
        assert!(!schedule.should_run(slot, &ScheduleState::after(today)));
        assert!(schedule.should_run(slot, &ScheduleState::never()));
    }

    #[test]
    fn a_sheet_series_continues_after_the_last_published_day() {
        // The CBR answers one sheet per date, so the range of a sheet run is
        // the range the last published sheet did not reach: a skipped weekday
        // is fetched by the run that follows it.
        let schedule = MarketSchedule::default();
        assert_eq!(
            schedule.sheet_window(
                date!(2026 - 08 - 27),
                &ScheduleState::after(date!(2026 - 08 - 26))
            ),
            Some((date!(2026 - 08 - 27), date!(2026 - 08 - 27))),
        );
        assert_eq!(
            schedule.sheet_window(
                date!(2026 - 08 - 28),
                &ScheduleState::after(date!(2026 - 08 - 26))
            ),
            Some((date!(2026 - 08 - 27), date!(2026 - 08 - 28))),
        );
        // Nothing published yet: the padding, never the whole journal.
        assert_eq!(
            schedule.sheet_window(date!(2026 - 08 - 26), &ScheduleState::never()),
            Some((date!(2026 - 08 - 19), date!(2026 - 08 - 26))),
        );
    }

    #[test]
    fn a_security_obtained_by_conversion_has_a_first_date() {
        // Nobody bought the successor: without its conversion date it has no
        // series at all, and its prices are never synchronised.
        let predecessor = InstrumentId::new_random();
        let successor = InstrumentId::new_random();
        let events = vec![bought(predecessor, 10), converted(predecessor, successor)];
        let first = first_event_by_instrument(&events);
        assert_eq!(first.get(&predecessor), Some(&date!(2026 - 06 - 15)));
        assert_eq!(first.get(&successor), Some(&date!(2026 - 09 - 01)));
    }

    #[test]
    fn daily_run_is_due_only_after_close_and_once_per_date() {
        let schedule = MarketSchedule::default();
        // 15:59:59 UTC is 18:59:59 Moscow time: one second before the close.
        let before_close = OffsetDateTime::new_in_offset(
            date!(2026 - 08 - 26),
            Time::from_hms(15, 59, 59).unwrap(),
            UtcOffset::UTC,
        );
        assert!(!schedule.should_run(before_close, &ScheduleState::never()));

        // 16:00 UTC is 19:00 in Moscow: the close time names the market's day,
        // not the process's.
        let after_close = OffsetDateTime::new_in_offset(
            date!(2026 - 08 - 26),
            Time::from_hms(16, 0, 0).unwrap(),
            UtcOffset::UTC,
        );
        let state = ScheduleState::after(date!(2026 - 08 - 25));
        assert!(schedule.should_run(after_close, &state));
        assert!(!schedule.should_run(after_close, &ScheduleState::after(date!(2026 - 08 - 26)),));
    }

    #[test]
    fn initial_window_starts_before_first_event_and_repeat_uses_correction_window() {
        let schedule = MarketSchedule::default();
        let first_event = date!(2024 - 01 - 15);
        let today = date!(2026 - 08 - 26);
        assert_eq!(
            schedule.window(today, first_event, &ScheduleState::never()),
            Some((date!(2024 - 01 - 08), today)),
        );
        assert_eq!(
            schedule.window(
                today,
                first_event,
                &ScheduleState::after(date!(2026 - 08 - 25)),
            ),
            Some((date!(2026 - 08 - 05), today)),
        );
    }

    #[test]
    fn inactive_position_has_no_window_and_never_becomes_due() {
        let schedule = MarketSchedule::default();
        let state = ScheduleState::inactive();
        assert_eq!(
            schedule.window(date!(2026 - 08 - 26), date!(2024 - 01 - 15), &state,),
            None,
        );
        assert!(!schedule.should_run(
            OffsetDateTime::new_in_offset(
                date!(2026 - 08 - 26),
                Time::from_hms(16, 0, 0).unwrap(),
                UtcOffset::UTC,
            ),
            &state,
        ));
    }

    #[test]
    fn manual_run_ignores_close_time_but_keeps_the_same_window_policy() {
        let schedule = MarketSchedule::default();
        let now = OffsetDateTime::new_in_offset(
            date!(2026 - 08 - 26),
            Time::from_hms(9, 0, 0).unwrap(),
            UtcOffset::UTC,
        );
        assert_eq!(
            schedule.manual_window(now, date!(2024 - 01 - 15), &ScheduleState::never(),),
            Some((date!(2024 - 01 - 08), date!(2026 - 08 - 26))),
        );

        assert_eq!(
            schedule.manual_window(
                now,
                date!(2024 - 01 - 15),
                &ScheduleState::after(date!(2026 - 08 - 25)),
            ),
            Some((date!(2026 - 08 - 05), date!(2026 - 08 - 26))),
        );
    }

    fn catalogue_instrument(id: InstrumentId, board: Option<&str>) -> crate::ports::InstrumentView {
        catalogue_of_kind(id, board, "share")
    }

    fn catalogue_of_kind(
        id: InstrumentId,
        board: Option<&str>,
        kind: &str,
    ) -> crate::ports::InstrumentView {
        crate::ports::InstrumentView {
            id,
            kind: Some(kind.to_owned()),
            symbol: "SBER".to_owned(),
            title: "Sberbank".to_owned(),
            denomination_currency: "RUB".to_owned(),
            settlement_currency: "RUB".to_owned(),
            quote_currency: "RUB".to_owned(),
            metadata: board.map(|board| iaam_core::instrument::InstrumentMetadata {
                mic: None,
                board: Some(board.to_owned()),
                lot: None,
                price_decimals: None,
            }),
            blocked_tca_flag: false,
        }
    }

    fn moex_alias(
        instrument: InstrumentId,
        value: &str,
        valid_to: Option<Date>,
    ) -> crate::ports::AliasView {
        crate::ports::AliasView {
            namespace: "moex_secid".to_owned(),
            value: value.to_owned(),
            instrument,
            valid_from: date!(2020 - 01 - 01),
            valid_to,
        }
    }

    fn shares() -> Vec<MarketSeries> {
        vec![MarketSeries::Moex {
            engine: "stock".to_owned(),
            market: "shares".to_owned(),
        }]
    }

    #[test]
    fn the_queue_is_off_until_the_deployment_names_a_series() {
        assert!(MarketPlan::default().is_off());
        assert!(MarketPlan::off().is_off());
        let plan = MarketPlan::new(vec![MarketSeries::CbrKeyRate], MarketSchedule::default());
        assert!(!plan.is_off());
    }

    #[test]
    fn the_queue_time_defaults_to_after_the_close_and_is_read_in_moscow_time() {
        assert!(default_queue_time() > default_close_time());
        let schedule = MarketSchedule::default().at(Time::from_hms(19, 5, 0).unwrap());
        // 16:04 UTC is 19:04 Moscow: one minute before the queue's slot.
        assert!(!schedule.should_run(datetime!(2026-08-26 16:04 UTC), &ScheduleState::never()));
        // 16:05 UTC is 19:05 Moscow.
        assert!(schedule.should_run(datetime!(2026-08-26 16:05 UTC), &ScheduleState::never()));
    }

    #[test]
    fn the_moscow_day_decides_which_day_a_run_belongs_to() {
        let schedule = MarketSchedule::default();
        // 21:00 UTC on the 26th is 00:00 on the 27th in Moscow: the next
        // market day, before its close.
        assert_eq!(
            schedule.local(datetime!(2026-08-26 21:00 UTC)).date(),
            date!(2026 - 08 - 27)
        );
        assert!(!schedule.should_run(datetime!(2026-08-26 21:00 UTC), &ScheduleState::never()));
    }

    fn bonds() -> MarketSeries {
        MarketSeries::Moex {
            engine: "stock".to_owned(),
            market: "bonds".to_owned(),
        }
    }

    #[test]
    fn a_series_is_asked_only_of_the_market_that_holds_the_board() {
        // A share's board belongs to the shares market and a bond's to the
        // bonds market. Asking either of the other segment gets a well-formed
        // empty block, which is published as a success with no rows.
        let share = InstrumentId::new_random();
        let bond = InstrumentId::new_random();
        let mut active = BTreeSet::new();
        active.insert(share);
        active.insert(bond);
        let mut venues = shares();
        venues.push(bonds());
        let share_instrument = catalogue_instrument(share, Some("TQBR"));
        let bond_instrument = catalogue_of_kind(bond, Some("TQOB"), "bond");
        let (series, skipped) = moex_series(
            &active,
            &[share_instrument, bond_instrument],
            &[
                moex_alias(share, "SBER", None),
                moex_alias(bond, "SU26238RMFS4", None),
            ],
            &venues,
            date!(2026 - 12 - 03),
        );
        assert!(skipped.is_empty(), "{skipped:?}");
        assert_eq!(series.len(), 2, "{series:?}");
        let by_market = |market: &str| {
            series
                .iter()
                .find(|entry| entry.market == market)
                .unwrap_or_else(|| panic!("no {market} series in {series:?}"))
        };
        assert_eq!(by_market("shares").board, "TQBR");
        assert_eq!(by_market("shares").instrument, share);
        assert_eq!(by_market("bonds").board, "TQOB");
        assert_eq!(by_market("bonds").instrument, bond);
    }

    #[test]
    fn a_bond_is_not_followed_in_a_market_the_deployment_did_not_name_for_it() {
        let bond = InstrumentId::new_random();
        let mut active = BTreeSet::new();
        active.insert(bond);
        let (series, skipped) = moex_series(
            &active,
            &[catalogue_of_kind(bond, Some("TQOB"), "bond")],
            &[moex_alias(bond, "SU26238RMFS4", None)],
            &shares(),
            date!(2026 - 12 - 03),
        );
        assert!(series.is_empty(), "{series:?}");
        assert_eq!(skipped, BTreeSet::from([(bond, MoexSkip::WrongMarket)]));
    }

    #[test]
    fn a_series_starts_when_the_code_became_this_instrument_s() {
        // The code named another security before `valid_from`: a request
        // reaching further back would file that security's rows here.
        let instrument = InstrumentId::new_random();
        let mut active = BTreeSet::new();
        active.insert(instrument);
        let mut alias = moex_alias(instrument, "SBER", None);
        alias.valid_from = date!(2026 - 01 - 15);
        let (series, skipped) = moex_series(
            &active,
            &[catalogue_instrument(instrument, Some("TQBR"))],
            &[alias],
            &shares(),
            date!(2026 - 12 - 03),
        );
        assert!(skipped.is_empty(), "{skipped:?}");
        assert_eq!(series[0].secid_from, date!(2026 - 01 - 15));
    }

    #[test]
    fn two_codes_valid_today_are_not_guessed_between() {
        let instrument = InstrumentId::new_random();
        let mut active = BTreeSet::new();
        active.insert(instrument);
        let second = moex_alias(instrument, "SBERP", None);
        let (series, skipped) = moex_series(
            &active,
            &[catalogue_instrument(instrument, Some("TQBR"))],
            &[moex_alias(instrument, "SBER", None), second],
            &shares(),
            date!(2026 - 12 - 03),
        );
        assert!(series.is_empty(), "{series:?}");
        assert_eq!(
            skipped,
            BTreeSet::from([(instrument, MoexSkip::AmbiguousSecid)]),
        );
    }

    #[test]
    fn an_instrument_of_unknown_kind_is_skipped_rather_than_asked_of_every_market() {
        let instrument = InstrumentId::new_random();
        let mut active = BTreeSet::new();
        active.insert(instrument);
        let mut view = catalogue_instrument(instrument, Some("TQTF"));
        view.kind = None;
        let mut venues = shares();
        venues.push(bonds());
        let (series, skipped) = moex_series(
            &active,
            &[view],
            &[moex_alias(instrument, "TMOS", None)],
            &venues,
            date!(2026 - 12 - 03),
        );
        assert!(series.is_empty(), "{series:?}");
        assert_eq!(skipped, BTreeSet::from([(instrument, MoexSkip::NoKind)]));
    }

    #[test]
    fn an_instrument_without_a_moex_code_or_a_board_is_skipped_with_its_reason() {
        let coded = InstrumentId::new_random();
        let uncoded = InstrumentId::new_random();
        let mut active = BTreeSet::new();
        active.insert(coded);
        active.insert(uncoded);
        let (series, skipped) = moex_series(
            &active,
            &[
                catalogue_instrument(coded, None),
                catalogue_instrument(uncoded, Some("TQBR")),
            ],
            &[moex_alias(coded, "SBER", None)],
            &shares(),
            date!(2026 - 12 - 03),
        );
        assert!(series.is_empty(), "{series:?}");
        assert!(skipped.contains(&(coded, MoexSkip::NoBoard)), "{skipped:?}");
        assert!(
            skipped.contains(&(uncoded, MoexSkip::NoSecid)),
            "{skipped:?}"
        );
    }

    #[test]
    fn an_instrument_that_is_no_longer_held_or_whose_code_has_expired_is_not_followed() {
        let redeemed = InstrumentId::new_random();
        let expired = InstrumentId::new_random();
        let mut held = BTreeSet::new();
        held.insert(expired);
        let instruments = [
            catalogue_instrument(redeemed, Some("TQBR")),
            catalogue_instrument(expired, Some("TQBR")),
        ];
        let aliases = [
            moex_alias(redeemed, "SBER", None),
            moex_alias(expired, "OLD", Some(date!(2026 - 11 - 01))),
        ];
        let (series, skipped) = moex_series(
            &held,
            &instruments,
            &aliases,
            &shares(),
            date!(2026 - 12 - 03),
        );
        // The redeemed instrument is not in the active set; the expired alias
        // no longer names it.
        assert!(series.is_empty(), "{series:?}");
        assert_eq!(skipped, BTreeSet::from([(expired, MoexSkip::NoSecid)]));
    }

    #[test]
    fn a_series_names_itself_in_the_operators_words_and_in_the_log() {
        assert_eq!(
            MarketSeries::Moex {
                engine: "stock".to_owned(),
                market: "shares".to_owned()
            }
            .text(),
            "moex:stock:shares"
        );
        assert_eq!(MarketSeries::CbrDaily.text(), "cbr_daily");
        assert_eq!(MarketSeries::CbrKeyRate.text(), "cbr_key_rate");
    }
}
