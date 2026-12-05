//! The broker's own portfolio answer, read beside the journal
//! (`iaam-xzz5.8`), and the fate of a blocked asset's derived arrival
//! (`iaam-xzz5.11`).
//!
//! Two reads, both served from what the last sync already fetched:
//!
//! - [`broker_portfolio_snapshot`] returns the broker's latest answer for one
//!   account — each position's quantity, the broker's own price and accrued
//!   coupon with their currency, the blocked flag, and the gateway receipt —
//!   beside the journal at a broker-certified cut, when comparable.
//! - [`blocked_instrument`] answers, for one instrument, whether the blocked
//!   flag was seen in the last sync, what the instrument catalogue holds, and
//!   what became of each derived arrival with its code.
//!
//! Neither opens a broker channel and neither writes anything: a broker call
//! during a read is exactly what these answers exist to remove. The journal is
//! still the source of what the owner holds; the broker's price is published as
//! the broker's price and never used to value the journal.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use time::{Date, OffsetDateTime};

use iaam_core::ids::{AccountId, InstrumentId, OwnerId};
use iaam_core::instrument::InstrumentKind;
use iaam_core::money::{CurrencyCode, PerUnitAmount, Quantity};
use iaam_core::numeric::decimal::Dec;
use iaam_core::reconciliation::evidence::SourceChannel;
use iaam_core::reconciliation::position_observation::{
    ObservationCut, PositionObservationCheck, compare_positions,
};
use iaam_core::report::broker_snapshot::{
    BrokerPositionInput, BrokerSnapshotReport, broker_snapshot, decimal_from_text,
};
use iaam_store::broker_snapshot::{
    BrokerBlockedArrivalRecord, BrokerPortfolioPositionRecord, BrokerPortfolioSnapshotRecord,
    SnapshotAsOf,
};

use crate::AppServices;
use crate::error::AppError;
use crate::ports::{PortfolioPositionTime, PortfolioSnapshot, Principal, StoreTx};

/// Whose answer is being kept, for which account and broker, and the interval
/// the sync read.
///
/// A struct rather than five consecutive arguments: the owner and the account
/// are different things of the same kind, and the two interval dates can be
/// swapped unnoticed.
pub struct SnapshotTarget<'a> {
    pub owner: OwnerId,
    pub account: AccountId,
    pub broker: &'a str,
    pub from: Date,
    pub to: Date,
}

/// What a sync stores beside its journal writes.
///
/// Keep the broker's portfolio answer inside the caller's transaction.
///
/// A sync's portfolio answer belongs to the transaction that writes the facts
/// it describes (ADR 0042 point 1): a kill leaves the answer, its arrival
/// history and the journal together or leaves none of them.
///
/// Observations are stored separately from assertions. A local fallback
/// timestamp orders storage only and must not become evidence of broker time.
/// The positions are the channel's own observations, never its claims — see
/// [`crate::ports::PortfolioPositionObservation`].
pub fn keep_broker_snapshot_within(
    tx: &mut dyn StoreTx,
    target: SnapshotTarget<'_>,
    snapshot: &PortfolioSnapshot,
    channel: &SourceChannel,
    arrivals: &[BrokerBlockedArrivalRecord],
    operation_coverage: bool,
) -> Result<(), AppError> {
    let (header, positions) = snapshot_records(&target, snapshot, channel, operation_coverage);
    tx.record_broker_portfolio_snapshot(header, positions, arrivals.to_vec())
}

fn snapshot_records(
    target: &SnapshotTarget<'_>,
    snapshot: &PortfolioSnapshot,
    channel: &SourceChannel,
    operation_coverage: bool,
) -> (
    BrokerPortfolioSnapshotRecord,
    Vec<BrokerPortfolioPositionRecord>,
) {
    let receipt = snapshot.observed_at.and_then(receipt_nanoseconds);
    let observed_at_ns =
        receipt.unwrap_or_else(|| receipt_nanoseconds(SystemTime::now()).unwrap_or(0));
    let (position_effective_at, position_window_start, position_window_end) =
        match snapshot.position_time {
            Some(PortfolioPositionTime::At(at)) => (nanoseconds(at), None, None),
            Some(PortfolioPositionTime::Window { start, end }) => {
                (None, nanoseconds(start), nanoseconds(end))
            }
            None => (None, None, None),
        };
    let header = BrokerPortfolioSnapshotRecord {
        id: uuid::Uuid::new_v4(),
        owner: target.owner,
        account: target.account,
        broker: target.broker.to_owned(),
        source: channel.source.inner().to_string(),
        as_of: match snapshot.as_of {
            crate::ports::PortfolioAsOf::Requested => SnapshotAsOf::Requested,
            crate::ports::PortfolioAsOf::Current | crate::ports::PortfolioAsOf::Observation => {
                SnapshotAsOf::Current
            }
        },
        observed_on: snapshot.observed_on,
        observed_at_ns,
        receipt_proven: receipt.is_some(),
        position_effective_at,
        position_window_start,
        position_window_end,
        operation_coverage,
        range_from: target.from,
        range_to: target.to,
    };
    let positions: Vec<BrokerPortfolioPositionRecord> = snapshot
        .positions
        .iter()
        .map(|position| BrokerPortfolioPositionRecord {
            instrument: position.instrument,
            instrument_type: position.instrument_type.clone(),
            quantity: position.quantity.0.inner().to_string(),
            quantity_lots: position
                .quantity_lots
                .map(|quantity| quantity.0.inner().to_string()),
            blocked: position.blocked,
            blocked_lots: position
                .blocked_lots
                .map(|quantity| quantity.0.inner().to_string()),
            current_price: position
                .current_price
                .map(|price| price.value().inner().to_string()),
            current_price_currency: position.current_price.map(|price| price.currency()),
            accrued_coupon: position
                .accrued_coupon
                .map(|coupon| coupon.value().inner().to_string()),
            accrued_coupon_currency: position.accrued_coupon.map(|coupon| coupon.currency()),
        })
        .collect();
    (header, positions)
}

/// The broker's latest answer for one account, beside the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerSnapshotOutcome {
    pub account: AccountId,
    pub broker: String,
    pub source: String,
    pub as_of: SnapshotAsOf,
    /// The answer's own UTC day, when the transport gave one.
    pub observed_on: Option<Date>,
    /// Gateway receipt, distinct from the broker position-effective time.
    pub observed_at: Option<OffsetDateTime>,
    pub position_time: Option<PortfolioPositionTime>,
    /// The interval the sync that stored it covered.
    pub range_from: Date,
    pub range_to: Date,
    /// Moscow day of the certified cut (or start of a certified window).
    pub journal_as_of: Option<Date>,
    pub comparisons: BTreeMap<InstrumentId, PositionObservationCheck>,
    pub report: BrokerSnapshotReport,
}

/// Read the broker's latest answer for one owner's account, with the
/// journal's quantity for each instrument beside it.
///
/// Four reads in all, none of them the broker's: the stored header, its
/// positions, the instrument catalogue for the kinds that decide whether a
/// price may be multiplied, and a correction-complete journal read.
pub async fn broker_portfolio_snapshot(
    services: &AppServices,
    principal: &Principal,
    account: AccountId,
    broker: &str,
) -> Result<BrokerSnapshotOutcome, AppError> {
    let Some(stored) = services
        .store
        .latest_broker_portfolio_snapshot(principal.owner, account, broker)
        .await?
    else {
        return Err(AppError::NotFound {
            what: "broker_portfolio_snapshot",
            id: format!("{}/{broker}", account.inner()),
        });
    };
    let header = &stored.snapshot;
    let position_time = match (
        header.position_effective_at,
        header.position_window_start,
        header.position_window_end,
    ) {
        (Some(at), None, None) => Some(PortfolioPositionTime::At(moment(at))),
        (None, Some(start), Some(end)) => Some(PortfolioPositionTime::Window {
            start: moment(start),
            end: moment(end),
        }),
        _ => None,
    };
    let events = services
        .store
        .load_events_through(principal.owner, Date::MAX)
        .await?;
    let observed = stored
        .positions
        .iter()
        .map(|row| {
            decimal_from_text(&row.quantity)
                .map(|quantity| (row.instrument, Quantity(quantity)))
                .ok_or_else(|| {
                    AppError::Store(format!(
                        "invalid stored broker quantity for {}",
                        row.instrument.inner()
                    ))
                })
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let comparisons = compare_positions(
        &events,
        account,
        &observed,
        ObservationCut {
            at: position_time,
            covered_from: header.range_from,
            covered_through: header.range_to,
            complete: header.operation_coverage,
        },
    )
    .map_err(AppError::from_projection)?;
    let journal_as_of =
        position_time.map(|time| iaam_core::event::quantity::moscow_day(time.bounds().0));
    // Without a broker-certified cut there is nothing to compare, but the
    // journal's own statement is still readable and is what this report has
    // always shown beside the broker's quantity. A Finam answer carries no
    // position-effective proof, and dropping the journal column there would
    // change that contract without a decision to do so. The comparison status
    // stays `incomparable`: a journal fold is not an observation of the
    // broker's cut.
    let journal_fallback = match journal_as_of {
        // The journal column belongs to a broker answer that never carried a
        // position-effective time: Finam's contract. A broker whose adapter
        // reports certified time keeps the stricter rule, so a missing proof
        // stays visible as `missing_broker_time_proof` with no journal figure
        // beside it.
        None if stored.snapshot.broker == FINAM_BROKER => {
            Some(journal_quantities(services, principal.owner, account).await?)
        }
        _ => None,
    };
    let kinds: BTreeMap<InstrumentId, Option<InstrumentKind>> = services
        .directory
        .list_instruments()
        .await?
        .into_iter()
        .map(|instrument| {
            (
                instrument.id,
                instrument
                    .kind
                    .as_deref()
                    .and_then(InstrumentKind::from_code),
            )
        })
        .collect();
    let mut inputs = Vec::with_capacity(stored.positions.len());
    for position in &stored.positions {
        let quantity = observed[&position.instrument];
        inputs.push(BrokerPositionInput {
            instrument: position.instrument,
            instrument_type: position.instrument_type.clone(),
            instrument_kind: kinds.get(&position.instrument).copied().flatten(),
            quantity,
            quantity_lots: decimal(position.quantity_lots.as_deref()).map(Quantity),
            blocked: position.blocked,
            blocked_lots: decimal(position.blocked_lots.as_deref()).map(Quantity),
            current_price: money(
                position.current_price.as_deref(),
                position.current_price_currency,
            ),
            accrued_coupon: money(
                position.accrued_coupon.as_deref(),
                position.accrued_coupon_currency,
            ),
            journal_quantity: comparisons
                .get(&position.instrument)
                .and_then(|comparison| comparison.expected)
                .or_else(|| {
                    journal_fallback
                        .as_ref()
                        .and_then(|journal| journal.get(&position.instrument).copied())
                }),
        });
    }
    let report = broker_snapshot(&inputs).map_err(AppError::BrokerSnapshot)?;
    Ok(BrokerSnapshotOutcome {
        account,
        broker: stored.snapshot.broker,
        source: stored.snapshot.source,
        as_of: stored.snapshot.as_of,
        observed_on: stored.snapshot.observed_on,
        observed_at: stored
            .snapshot
            .receipt_proven
            .then(|| moment(stored.snapshot.observed_at_ns)),
        position_time,
        range_from: stored.snapshot.range_from,
        range_to: stored.snapshot.range_to,
        journal_as_of,
        comparisons,
        report,
    })
}

/// One instrument's blocked-asset diagnostic, from the last sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedInstrumentOutcome {
    pub account: AccountId,
    pub broker: String,
    pub source: String,
    pub as_of: SnapshotAsOf,
    pub observed_on: Option<Date>,
    pub observed_at: Option<OffsetDateTime>,
    pub instrument: InstrumentId,
    /// Whether the instrument was in the last stored answer at all. A flag
    /// absent from the answer and a position absent from it are different
    /// findings, and `blocked_stated` alone cannot tell them apart.
    pub in_last_snapshot: bool,
    /// The broker's blocked flag as the last snapshot stated it; `None` when
    /// the answer stated none.
    pub blocked_stated: Option<bool>,
    /// The broker's quantity in that answer, when the position was there.
    pub quantity: Option<Quantity>,
    /// Whether the instrument catalogue holds the blocked flag.
    pub catalogue_blocked: Option<bool>,
    /// The catalogue handles that report it blocked.
    pub blocking_handles: Vec<String>,
    /// The retained outcome and reason for each evaluated blocked arrival.
    pub arrivals: Vec<BrokerBlockedArrivalRecord>,
}

/// Read one instrument's blocked-asset diagnostic: no broker call, no journal
/// fold, and no write.
pub async fn blocked_instrument(
    services: &AppServices,
    principal: &Principal,
    account: AccountId,
    broker: &str,
    instrument: InstrumentId,
) -> Result<BlockedInstrumentOutcome, AppError> {
    let Some(stored) = services
        .store
        .latest_broker_portfolio_snapshot(principal.owner, account, broker)
        .await?
    else {
        return Err(AppError::NotFound {
            what: "broker_portfolio_snapshot",
            id: format!("{}/{broker}", account.inner()),
        });
    };
    let position = stored
        .positions
        .iter()
        .find(|position| position.instrument == instrument);
    let catalogue = services.directory.instrument(instrument).await?;
    let blocking_handles = match &catalogue {
        Some(instrument) if instrument.blocked_tca_flag => {
            services
                .directory
                .blocked_instrument_handles(instrument.id)
                .await?
        }
        _ => Vec::new(),
    };
    let arrivals = services
        .store
        .broker_blocked_arrivals(principal.owner, account, broker, instrument)
        .await?;
    Ok(BlockedInstrumentOutcome {
        account,
        broker: stored.snapshot.broker,
        source: stored.snapshot.source,
        as_of: stored.snapshot.as_of,
        observed_on: stored.snapshot.observed_on,
        observed_at: stored
            .snapshot
            .receipt_proven
            .then(|| moment(stored.snapshot.observed_at_ns)),
        instrument,
        in_last_snapshot: position.is_some(),
        blocked_stated: position.and_then(|position| position.blocked),
        quantity: position
            .and_then(|position| decimal_from_text(&position.quantity))
            .map(Quantity),
        catalogue_blocked: catalogue
            .as_ref()
            .map(|instrument| instrument.blocked_tca_flag),
        blocking_handles,
        arrivals,
    })
}

fn decimal(text: Option<&str>) -> Option<Dec> {
    text.and_then(decimal_from_text)
}

fn money(amount: Option<&str>, currency: Option<CurrencyCode>) -> Option<PerUnitAmount> {
    Some(PerUnitAmount::new(decimal(amount)?, currency?))
}

/// The journal's quantity per instrument for one account, folded from the
/// effective chronology through today.
///
/// This is the journal's own statement, not a broker figure: it answers what
/// the journal holds now, and is shown beside a broker answer that carries no
/// certified cut of its own.
/// The broker whose stored answers carry no position-effective time, and so
/// keep the journal column this report has always shown beside the quantity.
const FINAM_BROKER: &str = "finam";

async fn journal_quantities(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
) -> Result<BTreeMap<InstrumentId, Quantity>, AppError> {
    let as_of = services.clock.today();
    let events = services.store.load_events_through(owner, as_of).await?;
    let effective = iaam_core::event::correction::resolve(&events).map_err(AppError::Correction)?;
    let mut balances = iaam_core::projection::balances::Balances::new();
    for event in effective {
        balances
            .apply(event)
            .map_err(iaam_core::projection::ProjectionError::from)
            .map_err(AppError::from_projection)?;
    }
    Ok(balances
        .iter_positions()
        .filter(|(key, _)| key.account == account)
        .map(|(key, quantity)| (key.instrument, quantity))
        .collect())
}

fn moment(nanoseconds: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanoseconds))
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn nanoseconds(at: OffsetDateTime) -> Option<i64> {
    i64::try_from(at.unix_timestamp_nanos()).ok()
}

fn receipt_nanoseconds(at: SystemTime) -> Option<i64> {
    i64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
}
