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
use crate::ports::{AliasView, BrokerSyncTarget, InstrumentView, SoleOwner};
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

    /// Whether the day's own slot has come. The pass gate is
    /// [`Self::last_slot`], not this: a process that starts before the
    /// evening still owes the slot that came before it.
    #[must_use]
    pub fn opened(self, now: OffsetDateTime) -> bool {
        self.local(now).time() >= self.close_time
    }

    /// The last slot that has come, in the market's own zone: today's when
    /// the day's time has reached the close time, otherwise the previous
    /// day's.
    ///
    /// A slot, not the clock's date, is what one pass serves: an instance
    /// that starts at 08:00 has missed yesterday's 19:05 and runs it once
    /// instead of waiting for tonight (ALX-2590).
    #[must_use]
    pub fn last_slot(self, now: OffsetDateTime) -> Date {
        let local = self.local(now);
        if local.time() >= self.close_time {
            local.date()
        } else {
            local.date().previous_day().unwrap_or_else(|| local.date())
        }
    }

    /// Whether `slot` is due: the series is active and that slot's attempt
    /// has not been made.
    ///
    /// The attempt, not the publication, is what stops a second run: a source
    /// that refused that slot is not knocked on again every minute until the
    /// next one.
    #[must_use]
    pub fn due_on(self, slot: Date, state: &ScheduleState) -> bool {
        state.active && state.attempted != Some(slot)
    }

    /// Pure «is it time to run?» decision without sleeping or side effects.
    #[must_use]
    pub fn should_run(self, now: OffsetDateTime, state: &ScheduleState) -> bool {
        self.due_on(self.last_slot(now), state)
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
            CorporateAction::Split { instrument, .. }
            | CorporateAction::PartialRedemption { instrument, .. }
            | CorporateAction::Redemption { instrument, .. }
            | CorporateAction::UnitRedemption { instrument, .. } => vec![*instrument],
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
    /// The board the catalogue records, empty when it records none.
    ///
    /// A broker prints its own board name (`SPBRU`) and a catalogue entry may
    /// carry none at all, so this is never the answer of its own: the exchange's
    /// board list decides, and this is the stand-in for a list that cannot be
    /// read.
    pub board: String,
    pub secid: String,
    /// First day this MOEX code names this instrument, when a recorded alias
    /// states one.
    ///
    /// A code can belong to one security and later to another. Asking for a
    /// year of history under today's code would file the earlier security's
    /// rows under this instrument, so the series starts no earlier than the
    /// day the code became this instrument's. `None` is the code the catalogue
    /// states through the broker's ticker alone: nothing recorded its start, so
    /// the instrument's first dated fact is the interval's own beginning.
    pub secid_from: Option<Date>,
    /// The instrument's ISIN, when the code is the broker's ticker and must be
    /// confirmed against the exchange's own ISIN before anything is published.
    ///
    /// `T` names one company on the NYSE and another on MOEX; a ticker is a
    /// candidate, and the ISIN is the fact that settles it.
    pub expected_isin: Option<String>,
}

impl MoexSeries {
    /// The board the catalogue records, when it records one.
    fn recorded_board(&self) -> Option<&str> {
        (!self.board.is_empty()).then_some(self.board.as_str())
    }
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
    /// The board list could not be read and the catalogue records no board
    /// either, so no series can be named.
    NoBoard,
    /// The exchange answered, and no board of this market carried the days.
    NoBoardInMarket,
    /// The code is the broker's ticker and the catalogue records no ISIN for the
    /// instrument, so the exchange's answer cannot confirm it.
    NoIsinAlias,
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
            Self::NoBoardInMarket => "no_board_in_market",
            Self::NoIsinAlias => "no_isin_alias",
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
    // Which instruments have ever had a recorded MOEX code. An instrument whose
    // code simply expired today is not one the ticker can stand in for: the
    // record says the code changed, and the broker's display symbol is not an
    // exchange code of its own.
    let mut recorded: BTreeSet<InstrumentId> = BTreeSet::new();
    for alias in aliases
        .iter()
        .filter(|alias| alias.namespace == "moex_secid")
    {
        recorded.insert(alias.instrument);
        if alias.valid_from > today || alias.valid_to.is_some_and(|end| today >= end) {
            continue;
        }
        secids
            .entry(alias.instrument)
            .or_default()
            .insert((alias.value.clone(), alias.valid_from));
    }
    // The ISIN the catalogue records for each instrument on the day: the fact
    // that confirms a ticker the catalogue states as the code.
    let isins: BTreeMap<InstrumentId, String> = aliases
        .iter()
        .filter(|alias| alias.namespace == "isin")
        .filter(|alias| alias.valid_from <= today && alias.valid_to.is_none_or(|end| today < end))
        .map(|alias| (alias.instrument, alias.value.clone()))
        .collect();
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
        let code = match secids.get(target) {
            // Two codes valid today cannot be told apart: choosing one by
            // spelling would name somebody else's series half the time.
            Some(codes) if codes.len() != 1 => {
                skipped.insert((*target, MoexSkip::AmbiguousSecid));
                continue;
            }
            Some(codes) => {
                let (secid, secid_from) = codes.iter().next().expect("exactly one active code");
                (secid.clone(), Some(*secid_from), None)
            }
            // No alias at all: the catalogue may still state the code through
            // the broker's ticker (see `moex_code`), confirmed by the ISIN the
            // exchange publishes for it.
            None if !recorded.contains(target) => {
                let stated = instruments
                    .iter()
                    .find(|instrument| instrument.id == *target)
                    .and_then(crate::moex_code::ticker_candidate);
                let Some(stated) = stated else {
                    skipped.insert((*target, MoexSkip::NoSecid));
                    continue;
                };
                let Some(isin) = isins.get(target).cloned() else {
                    // Without the instrument's own ISIN the ticker cannot be
                    // confirmed, and an unconfirmed code names nobody.
                    skipped.insert((*target, MoexSkip::NoIsinAlias));
                    continue;
                };
                // Nothing recorded when the code began naming this instrument:
                // the first dated fact of the journal is the interval's start.
                (stated.to_owned(), None, Some(isin))
            }
            // A recorded code that does not name this instrument today: the
            // ticker is not a substitute for it.
            None => {
                skipped.insert((*target, MoexSkip::NoSecid));
                continue;
            }
        };
        let (secid, secid_from, expected_isin) = code;
        // No recorded board is not a reason to refuse the instrument: the
        // exchange's own board list is what names the series, and the catalogue's
        // board is only the fallback for a list that cannot be read.
        let board = boards.get(target).cloned().unwrap_or_default();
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
                    secid_from,
                    expected_isin: expected_isin.clone(),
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
    CbrGold,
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
            Self::CbrGold => MarketSource::CbrGold,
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
            MarketSource::CbrGold => "cbr_gold".to_owned(),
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

    /// Run the series if the last slot that has come is still due.
    pub async fn run_if_due(
        &self,
        now: OffsetDateTime,
    ) -> Result<Option<MarketSyncResult>, AppError> {
        self.run_slot(self.schedule.last_slot(now)).await
    }

    /// Run the series for one slot, if that slot has not had its attempt.
    ///
    /// The scheduler names the slot it is serving, so an instance that starts
    /// before the evening's close serves yesterday's slot rather than asking
    /// for a day the market has not finished.
    async fn run_slot(&self, slot: Date) -> Result<Option<MarketSyncResult>, AppError> {
        let window = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !self.schedule.due_on(slot, &state) {
                return Ok(None);
            }
            if self.is_daily_sheet() {
                self.schedule.sheet_window(slot, &state)
            } else {
                let first_event = *self
                    .first_event
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                self.schedule.window(slot, first_event, &state)
            }
        };
        let Some((from, to)) = window else {
            return Ok(None);
        };
        let result = self.run(from, to).await;
        let published = matches!(&result, Ok(outcome) if self.advanced(outcome, to));
        // A series another run holds is not the slot's answer: its lease is
        // an availability limit, and the next tick after it expires is when
        // this run is worth making (§ADR 0042).
        if !matches!(&result, Err(AppError::SyncInProgress { .. })) {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .record(slot, published);
        }
        result.map(Some)
    }

    /// Whether the source answers one sheet per day rather than one range.
    fn is_daily_sheet(&self) -> bool {
        matches!(self.source, MarketSource::CbrDaily)
    }

    /// Whether this run moved the series' boundary past `to`.
    ///
    /// A sheet series moves only on a sheet of its own: a window that ends on a
    /// day the source answered with an earlier sheet is settled for the report
    /// but has not published that day, and the next run must ask for it again.
    fn advanced(&self, result: &MarketSyncResult, to: Date) -> bool {
        result.published()
            && (!self.is_daily_sheet() || result.own_through.is_some_and(|own| own >= to))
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
        let published = matches!(&result, Ok(outcome) if self.advanced(outcome, to));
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

/// The account and broker one broker target names, without the broker's own
/// number: the key a pass keeps between ticks to know what is still waiting.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BrokerTargetKey {
    account: AccountId,
    broker: String,
}

impl BrokerTargetKey {
    fn of(target: &BrokerSyncTarget) -> Self {
        Self {
            account: target.account,
            broker: target.broker.as_str().to_owned(),
        }
    }
}

/// One slot's pass, derived once and kept for every tick that slot needs.
///
/// The market plan is read from the journal; a repeat of the same slot must
/// not read it again, and must not send a target that has already answered.
/// The pending sets are the only targets the following ticks run.
#[derive(Clone)]
struct SlotPass {
    slot: Date,
    market: BTreeMap<TargetKey, Date>,
    broker_from: Option<Date>,
    broker_targets: Vec<BrokerSyncTarget>,
    pending_market: BTreeSet<TargetKey>,
    pending_broker: BTreeSet<BrokerTargetKey>,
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
    /// The Moscow slot whose pass settled every target it found.
    settled: Mutex<Option<Date>>,
    /// The plan of the slot under way and what of it still waits.
    slot_pass: Mutex<Option<SlotPass>>,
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
            slot_pass: Mutex::new(None),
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
        // A plan names what to follow: a slot derived under the old one must
        // not outlive it.
        *self
            .settled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *self
            .slot_pass
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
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

    /// One pass of the queue for `slot`: the targets still waiting, market
    /// first and then broker.
    ///
    /// The slot's plan is derived once. A later tick of the same slot reads no
    /// journal and runs only the targets the previous tick left pending; a
    /// completed or ordinarily refused target is not sent to the network
    /// again. The returned flag says whether every target has now answered.
    async fn pass(
        &self,
        plan: &MarketPlan,
        now: OffsetDateTime,
        slot: Date,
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
            // Several owners: one queue has no owner to follow, and the pass
            // says so once rather than every minute.
            SoleOwner::Several => {
                self.jobs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clear();
                *self
                    .slot_pass
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                return Ok((Vec::new(), Vec::new(), true));
            }
            // No owner yet: nothing was read and nothing was asked, so the
            // slot has **not** been served. An instance whose owner claimed
            // his token at 08:05 still catches the 08:00 plan up; settling
            // here was what made him wait for the evening's slot.
            SoleOwner::None => return Ok((Vec::new(), Vec::new(), false)),
        };
        let slot_pass = self.slot_plan(plan, owner, slot, now).await?;
        let schedule = plan.schedule();
        let mut pending_market = slot_pass.pending_market.clone();
        let mut pending_broker = slot_pass.pending_broker.clone();

        let jobs = self.registered(slot_pass.market.clone(), schedule);
        let mut results = Vec::new();
        for (key, job) in jobs {
            if !pending_market.contains(&key) {
                continue;
            }
            // A shutdown that arrived mid-pass stops the queue from taking
            // the next target; the one under way still finishes and
            // publishes.
            if self.stopped.load(Ordering::SeqCst) {
                break;
            }
            match job.run_slot(slot).await {
                Ok(Some(result)) => {
                    pending_market.remove(&key);
                    results.push(Ok(result));
                }
                Ok(None) => {
                    pending_market.remove(&key);
                }
                Err(error) => {
                    // A series another run holds is not answered yet: keep it
                    // for the slot's next tick. Every other error spent this
                    // slot's attempt, as it always has.
                    if !matches!(error, AppError::SyncInProgress { .. }) {
                        pending_market.remove(&key);
                    }
                    results.push(Err(error));
                }
            }
        }
        self.update_pending(slot, &pending_market, &pending_broker);

        // A shutdown that arrived during the market half also stops the queue
        // from taking the broker half; what is left stays pending.
        if self.stopped.load(Ordering::SeqCst) {
            return Ok((results, Vec::new(), false));
        }
        let broker = self
            .broker_pass(owner, now, &slot_pass, &mut pending_broker)
            .await;
        self.update_pending(slot, &pending_market, &pending_broker);
        let settled = pending_market.is_empty() && pending_broker.is_empty();
        Ok((results, broker, settled))
    }

    /// The slot's plan, read from the journal once and kept for its repeats.
    async fn slot_plan(
        &self,
        plan: &MarketPlan,
        owner: OwnerId,
        slot: Date,
        now: OffsetDateTime,
    ) -> Result<SlotPass, AppError> {
        if let Some(cached) = self
            .slot_pass
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .filter(|pass| pass.slot == slot)
            .cloned()
        {
            return Ok(cached);
        }
        // Through the slot's day, not through `Date::MAX`: a sale agreed that
        // day for settlement the next has already left the position, and the
        // queue follows what was held then.
        //
        // Read only when a target names a fact in it: the CBR's daily sheet
        // needs a date and not a journal, and a broker-only plan reads the
        // journal itself beside its deduplication. Loading and decoding every
        // dated event for a plan that names no instrument was the queue's
        // largest per-pass read and answered nothing (iaam-fq7qb review).
        let needs_facts = plan
            .series()
            .iter()
            .any(|series| !matches!(series, MarketSeries::CbrDaily));
        let events = if needs_facts {
            self.services.store.load_events_through(owner, slot).await?
        } else {
            Vec::new()
        };
        let general = first_event_date(&events, None);

        // A map, not a vector: one target per key, and a lookup that does not
        // walk the list for every target.
        let mut desired: BTreeMap<TargetKey, Date> = BTreeMap::new();
        for series in plan.series() {
            match series {
                // The CBR's daily sheet needs a date, not a journal: an
                // instance that holds nothing yet still needs the day's rates.
                MarketSeries::CbrDaily => {
                    desired.insert(TargetKey::CbrDaily, slot);
                    desired.insert(TargetKey::CbrGold, slot);
                }
                MarketSeries::CbrKeyRate => {
                    desired.insert(TargetKey::CbrKeyRate, general.unwrap_or(slot));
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
            match self.moex_targets(&events, &moex_venues, slot).await {
                Ok(targets) => desired.extend(targets),
                Err(error) => tracing::warn!(
                    reason = error.code(),
                    "market queue: MOEX targets not derived this pass"
                ),
            }
        }

        let broker_from = plan.broker_sync().map(BrokerSyncPlan::from);
        // Only a plan with a broker half reads the bindings: a market-only
        // pass has no broker target to name, and reading them would turn a
        // store fault into a warning about a half the owner did not enable.
        let broker_targets = match broker_from {
            Some(_) => {
                // A store that cannot answer is a failure of this pass, not
                // «no targets»: an empty list settles the slot as served, so
                // the queue would have reported a whole day covered while
                // every bound account went unsynchronised.
                let read = self.services.store.broker_sync_targets(owner).await?;
                if read.unreadable > 0 {
                    // One unreadable binding does not answer for the healthy
                    // ones beside it; it is counted, and the rest are followed.
                    tracing::warn!(
                        at = %now,
                        outcome = "skipped",
                        rows = read.unreadable,
                        reason = "unreadable_binding",
                        "broker queue: stored bindings set aside"
                    );
                }
                read.targets
            }
            None => Vec::new(),
        };
        let pending_market = desired.keys().cloned().collect();
        let pending_broker = broker_targets.iter().map(BrokerTargetKey::of).collect();
        let slot_pass = SlotPass {
            slot,
            market: desired,
            broker_from,
            broker_targets,
            pending_market,
            pending_broker,
        };
        *self
            .slot_pass
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(slot_pass.clone());
        Ok(slot_pass)
    }

    /// Keep the slot's waiting sets in step with the pass just made.
    fn update_pending(
        &self,
        slot: Date,
        market: &BTreeSet<TargetKey>,
        broker: &BTreeSet<BrokerTargetKey>,
    ) {
        let mut pass = self
            .slot_pass
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(current) = pass.as_mut() {
            if current.slot == slot {
                current.pending_market = market.clone();
                current.pending_broker = broker.clone();
            }
        }
    }

    /// The broker half of one pass: the targets still waiting, one after
    /// another.
    ///
    /// The range is the configured start through the channel's own day at
    /// this launch, never a cursor. A target's failure is its own answer and
    /// does not stop the next; a target another run holds stays pending for
    /// the slot's next tick, and nothing else is sent again.
    async fn broker_pass(
        &self,
        owner: OwnerId,
        now: OffsetDateTime,
        slot_pass: &SlotPass,
        pending: &mut BTreeSet<BrokerTargetKey>,
    ) -> Vec<BrokerQueueResult> {
        let Some(from) = slot_pass.broker_from else {
            pending.clear();
            return Vec::new();
        };
        // Read on the channel's calendar: at 00:30 MSK the channels still
        // date their answers by yesterday. Each target reads it again at its
        // own launch below — a pass that began at 02:59 MSK reaches a broker
        // target after 03:00 MSK, and that target's answer is dated today.
        let to = self.channel_day();
        if from > to {
            tracing::info!(
                at = %now,
                from = %from,
                to = %to,
                outcome = "skipped",
                reason = "range_not_open",
                "broker queue: configured start is after the channel's day"
            );
            pending.clear();
            return Vec::new();
        }
        let mut results = Vec::with_capacity(pending.len());
        for target in &slot_pass.broker_targets {
            let key = BrokerTargetKey::of(target);
            if !pending.contains(&key) {
                continue;
            }
            if self.stopped.load(Ordering::SeqCst) {
                break;
            }
            let account = target.account;
            let broker = target.broker.clone();
            // Asked before the channel: opening it reads the stored access and
            // writes the operation-kind dictionary, which is a write
            // transaction. An account a manual sync holds needs none of that,
            // and the answer is the same as the one the sync would give after
            // opening — this just does not pay for it.
            if self.services.running_syncs.is_held(owner, account) {
                let result = BrokerQueueResult {
                    account,
                    broker: broker.as_str().to_owned(),
                    from,
                    to,
                    status: BrokerTargetStatus::Skipped,
                    reason_code: Some("sync_in_progress"),
                    recorded: 0,
                    duplicates: 0,
                    set_aside: 0,
                };
                log_broker_result(now, &result);
                results.push(result);
                continue;
            }
            let channel = match self
                .services
                .channels
                .clone()
                .open(owner, broker.as_str())
                .await
            {
                Ok(channel) => channel,
                Err(error) => {
                    pending.remove(&key);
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
            // The channel's day at this target's launch, not the pass's.
            let to = self.channel_day();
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
                    pending.remove(&key);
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
                        recorded: outcome
                            .recorded
                            .iter()
                            .filter(|verdict| verdict.records_new_fact())
                            .count(),
                        duplicates: outcome.duplicates,
                        set_aside: outcome.set_aside,
                    }
                }
                // Another run holds the account: the target is still waiting,
                // and the slot's next tick is when it is worth sending again.
                Err(AppError::AccountSyncInProgress { .. }) => BrokerQueueResult {
                    account,
                    broker: broker.as_str().to_owned(),
                    from,
                    to,
                    status: BrokerTargetStatus::Skipped,
                    reason_code: Some("sync_in_progress"),
                    recorded: 0,
                    duplicates: 0,
                    set_aside: 0,
                },
                Err(error) => {
                    pending.remove(&key);
                    BrokerQueueResult {
                        account,
                        broker: broker.as_str().to_owned(),
                        from,
                        to,
                        status: BrokerTargetStatus::Failure,
                        reason_code: Some(error.code()),
                        recorded: 0,
                        duplicates: 0,
                        set_aside: 0,
                    }
                }
            };
            log_broker_result(now, &result);
            results.push(result);
        }
        results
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
        let (series, mut skipped) = moex_series(&active, &instruments, &aliases, venues, today);
        let first = first_event_by_instrument(events);
        let mut targets = Vec::new();
        for entry in series {
            // The code names this instrument only from `secid_from`: a request
            // reaching further back would file another security's rows here.
            let Some(day) = first.get(&entry.instrument).copied() else {
                continue;
            };
            let day = entry.secid_from.map_or(day, |start| day.max(start));
            // The catalogue's board is a hint, not the answer: a broker prints
            // its own board name (`SPBRU`) and a fund moves between boards
            // (`iaam-84p7w`). The exchange's own board list decides, and the
            // recorded board is used only when that list cannot be read — the
            // behaviour this queue had before the two were told apart.
            match self.resolved_boards(&entry, day, today).await {
                Ok(boards) => {
                    for board in boards {
                        targets.push((
                            TargetKey::Moex(MoexSeries {
                                instrument: entry.instrument,
                                engine: board.engine,
                                market: board.market,
                                board: board.board,
                                secid: entry.secid.clone(),
                                secid_from: entry.secid_from,
                                expected_isin: entry.expected_isin.clone(),
                            }),
                            day,
                        ));
                    }
                }
                // The exchange answered, and it lists no board of this market
                // carrying these days. The recorded board is not a substitute:
                // it is one a broker printed, and asking it answers a
                // well-formed empty block that is published as a success with
                // no rows. The instrument is skipped, and the reason is logged.
                Err("no_board_in_market") => {
                    tracing::warn!(
                        instrument = %entry.instrument.inner(),
                        secid = %entry.secid,
                        market = %entry.market,
                        reason = "no_board_in_market",
                        "market queue: the exchange lists no board of this market carrying these days"
                    );
                    skipped.insert((entry.instrument, MoexSkip::NoBoardInMarket));
                }
                // The board list could not be read at all: the recorded board
                // is the stand-in, as the queue has always had one — but only
                // for a code the catalogue recorded. An unconfirmed ticker is
                // never published on a broker's own board name.
                Err(_) if entry.expected_isin.is_some() => {
                    tracing::warn!(
                        instrument = %entry.instrument.inner(),
                        secid = %entry.secid,
                        reason = "board_lookup_failed",
                        "market queue: the exchange's board list was not read, and an unconfirmed ticker names no series"
                    );
                    skipped.insert((entry.instrument, MoexSkip::NoBoard));
                }
                Err(reason) => match entry.recorded_board().map(str::to_owned) {
                    Some(board) => {
                        tracing::warn!(
                            instrument = %entry.instrument.inner(),
                            secid = %entry.secid,
                            board = %board,
                            reason,
                            "market queue: the exchange's board list was not read, using the recorded board"
                        );
                        targets.push((TargetKey::Moex(MoexSeries { board, ..entry }), day));
                    }
                    None => {
                        tracing::warn!(
                            instrument = %entry.instrument.inner(),
                            secid = %entry.secid,
                            reason,
                            "market queue: the exchange's board list was not read and the catalogue records no board"
                        );
                        skipped.insert((entry.instrument, MoexSkip::NoBoard));
                    }
                },
            }
        }
        self.report_skips(&skipped);
        Ok(targets)
    }

    /// The boards of the exchange that carry this series' security over the
    /// window the queue would ask for.
    ///
    /// The engine is part of the question: `shares` and `bonds` exist outside
    /// `stock` too, and a board from there carries no quotation basis and no
    /// bond schedule.
    ///
    /// Empty is a refusal: the exchange lists no board of this market carrying
    /// any of those days, so no series can be named for it. An unread answer is
    /// the other refusal, and the caller falls back to the recorded board.
    async fn resolved_boards(
        &self,
        entry: &MoexSeries,
        from: Date,
        to: Date,
    ) -> Result<Vec<iaam_market::moex::boards::MoexBoard>, &'static str> {
        let response = self
            .services
            .http
            .send(iaam_market::moex::boards::boards_request(&entry.secid))
            .await
            .map_err(|_| "board_lookup_failed")?;
        if !(200..300).contains(&response.status) {
            return Err("board_lookup_failed");
        }
        let listing = iaam_market::moex::boards::parse_boards(&response.body)
            .map_err(|_| "board_lookup_unreadable")?;
        if let Some(expected) = entry.expected_isin.as_deref() {
            // A ticker is confirmed by the ISIN in the same answer: the code
            // the exchange lists is this instrument's, or it is another
            // security's and nothing of it may be published here.
            let stated = iaam_market::moex::boards::parse_isin(&response.body)
                .map_err(|_| "board_lookup_unreadable")?;
            match stated {
                Some(stated) if stated.eq_ignore_ascii_case(expected) => {}
                Some(_) => return Err("isin_mismatch"),
                None => return Err("isin_unconfirmed"),
            }
        }
        let boards = iaam_market::moex::boards::resolve_boards(
            &listing,
            &entry.engine,
            &entry.market,
            from,
            to,
        );
        if boards.is_empty() {
            return Err("no_board_in_market");
        }
        Ok(boards)
    }

    /// Bring the registered targets in line with this slot and return them
    /// beside their keys, in a stable order.
    fn registered(
        &self,
        desired: BTreeMap<TargetKey, Date>,
        schedule: MarketSchedule,
    ) -> Vec<(TargetKey, Arc<MarketSyncJob>)> {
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
                        (key, job.clone())
                    }
                    None => {
                        let job = Arc::new(MarketSyncJob::with_schedule(
                            self.services.clone(),
                            key.source(),
                            first,
                            schedule,
                        ));
                        jobs.push((key.clone(), job.clone()));
                        (key, job)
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
    /// targets, for the last slot that has come.
    pub async fn tick_report(&self, now: OffsetDateTime) -> QueueTick {
        if self.stopped.load(Ordering::SeqCst) {
            return QueueTick::default();
        }
        let plan = self.plan();
        if plan.is_off() {
            return QueueTick::default();
        }
        let schedule = plan.schedule();
        // The slot, not the wall-clock date: before the evening's close the
        // last slot is yesterday's, so a process that was down at 19:05 still
        // makes one catching-up pass at startup (ALX-2590).
        let slot = schedule.last_slot(now);
        // The cheap gate comes before any read: this slot has already settled
        // every target. Without it the queue re-derived its targets from the
        // whole journal every minute of the day for one run.
        if self.slot_is_settled(slot) {
            return QueueTick::default();
        }
        let _pass = self.pass.lock().await;
        // Re-checked under the lock: a shutdown that arrived while this tick
        // waited for the pass must still stop it before it writes.
        if self.stopped.load(Ordering::SeqCst) || self.slot_is_settled(slot) {
            return QueueTick::default();
        }
        match self.pass(&plan, now, slot).await {
            Ok((market, broker, settled)) => {
                if settled {
                    *self
                        .settled
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(slot);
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

    /// The channel's day as the instance's clock reads it now.
    ///
    /// Read at each broker target's launch, not once per pass: a pass that
    /// begins at 02:59 MSK and reaches its second target after 03:00 MSK would
    /// otherwise ask for yesterday while that target's answer is dated today.
    /// The clock's date is UTC, the calendar both broker channels stamp their
    /// snapshots in.
    fn channel_day(&self) -> Date {
        self.services.clock.today()
    }

    fn slot_is_settled(&self, slot: Date) -> bool {
        *self
            .settled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            == Some(slot)
    }

    /// Start minute-by-minute polling. The decision whether a slot still
    /// waits is [`MarketSchedule::last_slot`] and the settled slot, so tests
    /// do not need sleep.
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

    /// The word the queue's answer and its log line use for each outcome.
    #[test]
    fn every_broker_target_status_names_its_word() {
        assert_eq!(BrokerTargetStatus::Success.text(), "success");
        assert_eq!(BrokerTargetStatus::Partial.text(), "partial");
        assert_eq!(BrokerTargetStatus::Failure.text(), "failure");
        assert_eq!(BrokerTargetStatus::Skipped.text(), "skipped");
    }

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
    fn the_last_elapsed_slot_is_due_once_until_the_next_one_comes() {
        let schedule = MarketSchedule::default();
        // 15:59:59 UTC is 18:59:59 Moscow time: one second before the close.
        let before_close = OffsetDateTime::new_in_offset(
            date!(2026 - 08 - 26),
            Time::from_hms(15, 59, 59).unwrap(),
            UtcOffset::UTC,
        );
        // The last slot that came is the 25th, so an instance that starts now
        // owes that slot once (ALX-2590); once its attempt is recorded, the
        // minutes before the evening's close read nothing.
        assert_eq!(schedule.last_slot(before_close), date!(2026 - 08 - 25));
        assert!(schedule.should_run(before_close, &ScheduleState::never()));
        assert!(!schedule.should_run(before_close, &ScheduleState::after(date!(2026 - 08 - 25))));

        // 16:00 UTC is 19:00 in Moscow: the close time names the market's day,
        // not the process's.
        let after_close = OffsetDateTime::new_in_offset(
            date!(2026 - 08 - 26),
            Time::from_hms(16, 0, 0).unwrap(),
            UtcOffset::UTC,
        );
        assert_eq!(schedule.last_slot(after_close), date!(2026 - 08 - 26));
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
        // 16:04 UTC is 19:04 Moscow: one minute before the queue's slot,
        // which is still yesterday's.
        assert_eq!(
            schedule.last_slot(datetime!(2026-08-26 16:04 UTC)),
            date!(2026 - 08 - 25)
        );
        assert!(!schedule.should_run(
            datetime!(2026-08-26 16:04 UTC),
            &ScheduleState::after(date!(2026 - 08 - 25))
        ));
        // 16:05 UTC is 19:05 Moscow: today's slot has come.
        assert_eq!(
            schedule.last_slot(datetime!(2026-08-26 16:05 UTC)),
            date!(2026 - 08 - 26)
        );
        assert!(schedule.should_run(
            datetime!(2026-08-26 16:05 UTC),
            &ScheduleState::after(date!(2026 - 08 - 25))
        ));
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
        // Before the 27th's slot the last one that came is still the 26th:
        // its attempt, not the clock's date, decides.
        assert_eq!(
            schedule.last_slot(datetime!(2026-08-26 21:00 UTC)),
            date!(2026 - 08 - 26)
        );
        assert!(!schedule.should_run(
            datetime!(2026-08-26 21:00 UTC),
            &ScheduleState::after(date!(2026 - 08 - 26))
        ));
        assert!(schedule.should_run(datetime!(2026-08-26 21:00 UTC), &ScheduleState::never()));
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
        assert_eq!(series[0].secid_from, Some(date!(2026 - 01 - 15)));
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
    fn an_instrument_without_a_recorded_board_is_still_followed_and_one_without_a_code_is_not() {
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
            &[
                moex_alias(coded, "SBER", None),
                isin_alias(uncoded, "RU0009029540"),
            ],
            &shares(),
            date!(2026 - 12 - 03),
        );
        // The board the broker printed is not required any more: the exchange's
        // own list names the series, and the recorded board is only the fallback
        // for a list that cannot be read. The second instrument has a venue and
        // a ticker, so the catalogue names its code without an alias.
        assert_eq!(series.len(), 2, "{series:?}");
        let by_instrument = |id| {
            series
                .iter()
                .find(|entry| entry.instrument == id)
                .unwrap_or_else(|| panic!("no series for {id:?} in {series:?}"))
        };
        assert_eq!(
            by_instrument(coded).board,
            "",
            "the catalogue records no board"
        );
        assert_eq!(by_instrument(coded).secid_from, Some(date!(2020 - 01 - 01)));
        let stated = by_instrument(uncoded);
        assert_eq!(stated.secid, "SBER", "the ticker the broker recorded");
        assert_eq!(stated.board, "TQBR");
        // Nothing recorded when the code began naming this instrument; the
        // exchange's ISIN for the code confirms it instead.
        assert_eq!(stated.secid_from, None);
        assert_eq!(stated.expected_isin.as_deref(), Some("RU0009029540"));
        assert!(skipped.is_empty(), "{skipped:?}");
    }

    fn isin_alias(instrument: InstrumentId, value: &str) -> crate::ports::AliasView {
        crate::ports::AliasView {
            namespace: "isin".to_owned(),
            value: value.to_owned(),
            instrument,
            valid_from: date!(2020 - 01 - 01),
            valid_to: None,
        }
    }

    /// The live defect behind the `v0.1.13` acceptance: a catalogue filled by
    /// broker imports carries a ticker and an ISIN and no `moex_secid` alias, so
    /// every position was skipped and the exchange was never asked. The ticker
    /// is a candidate, and the ISIN is what the exchange's answer confirms.
    #[test]
    fn a_broker_imported_instrument_is_followed_by_its_recorded_ticker() {
        let fund = InstrumentId::new_random();
        let mut active = BTreeSet::new();
        active.insert(fund);
        let mut view = catalogue_of_kind(fund, Some("SPBRU"), "etf");
        view.symbol = "LQDT".to_owned();
        let (series, skipped) = moex_series(
            &active,
            &[view],
            &[isin_alias(fund, "RU000A0JZ0Q9")],
            &shares(),
            date!(2026 - 12 - 03),
        );
        assert!(skipped.is_empty(), "{skipped:?}");
        assert_eq!(series.len(), 1, "{series:?}");
        assert_eq!(series[0].secid, "LQDT");
        assert_eq!(series[0].market, "shares");
        assert_eq!(series[0].secid_from, None);
        assert_eq!(series[0].expected_isin.as_deref(), Some("RU000A0JZ0Q9"));
    }

    /// A ticker with no ISIN recorded for the instrument cannot be confirmed by
    /// the exchange, so no series is named from it.
    #[test]
    fn a_ticker_with_no_isin_alias_is_skipped() {
        let unknown = InstrumentId::new_random();
        let mut active = BTreeSet::new();
        active.insert(unknown);
        let (series, skipped) = moex_series(
            &active,
            &[catalogue_instrument(unknown, None)],
            &[],
            &shares(),
            date!(2026 - 12 - 03),
        );
        assert!(series.is_empty(), "{series:?}");
        assert_eq!(skipped, BTreeSet::from([(unknown, MoexSkip::NoIsinAlias)]));
    }

    #[test]
    fn a_skip_code_names_the_fact_that_kept_the_instrument_out() {
        assert_eq!(MoexSkip::NoBoard.code(), "no_board_metadata");
        assert_eq!(MoexSkip::NoBoardInMarket.code(), "no_board_in_market");
        assert_eq!(MoexSkip::NoIsinAlias.code(), "no_isin_alias");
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
