//! The broker's own portfolio answer, read beside the journal
//! (`iaam-xzz5.8`), and the fate of a blocked asset's derived arrival
//! (`iaam-xzz5.11`).
//!
//! Two reads, both served from what the last sync already fetched:
//!
//! - [`broker_portfolio_snapshot`] returns the broker's latest answer for one
//!   account — each position's quantity, the broker's own price and accrued
//!   coupon with their currency, the blocked flag, the answer's moment — beside
//!   the quantity the journal reconstructs, with the difference stated.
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
use iaam_core::projection::balances::Balances;
use iaam_core::reconciliation::evidence::SourceChannel;
use iaam_core::report::broker_snapshot::{
    BrokerPositionInput, BrokerSnapshotReport, broker_snapshot, decimal_from_text,
};
use iaam_store::broker_snapshot::{
    BlockedArrivalOutcome, BrokerBlockedArrivalRecord, BrokerPortfolioPositionRecord,
    BrokerPortfolioSnapshotRecord, SnapshotAsOf,
};

use crate::AppServices;
use crate::error::AppError;
use crate::ports::{PortfolioSnapshot, Principal};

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
/// The moment the transport gave, or the moment of writing when it gave none:
/// a snapshot shown without its time is exactly what the acceptance criteria
/// refuse. The positions are the channel's own observations, never its
/// claims — see [`crate::ports::PortfolioPositionObservation`].
pub async fn keep_broker_snapshot(
    services: &AppServices,
    target: SnapshotTarget<'_>,
    snapshot: &PortfolioSnapshot,
    channel: &SourceChannel,
    arrivals: &[BrokerBlockedArrivalRecord],
) -> Result<(), AppError> {
    let observed_at = snapshot.observed_at.unwrap_or_else(SystemTime::now);
    let observed_at_ns = observed_at
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    let header = BrokerPortfolioSnapshotRecord {
        id: uuid::Uuid::new_v4(),
        owner: target.owner,
        account: target.account,
        broker: target.broker.to_owned(),
        source: channel.source.inner().to_string(),
        as_of: match snapshot.as_of {
            crate::ports::PortfolioAsOf::Requested => SnapshotAsOf::Requested,
            crate::ports::PortfolioAsOf::Current => SnapshotAsOf::Current,
        },
        observed_on: snapshot.observed_on,
        observed_at_ns,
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
    services
        .store
        .record_broker_portfolio_snapshot(header, positions, arrivals.to_vec())
        .await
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
    /// The instant the transport first saw the answer.
    pub observed_at: OffsetDateTime,
    /// The interval the sync that stored it covered.
    pub range_from: Date,
    pub range_to: Date,
    /// The journal's fold as of this date: what the quantities beside the
    /// broker's were taken from.
    pub journal_as_of: Date,
    pub report: BrokerSnapshotReport,
}

/// Read the broker's latest answer for one owner's account, with the
/// journal's quantity for each instrument beside it.
///
/// Four reads in all, none of them the broker's: the stored header, its
/// positions, the instrument catalogue for the kinds that decide whether a
/// price may be multiplied, and one fold of the journal through today.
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
    let journal_as_of = services.clock.today();
    let journal = journal_quantities(services, principal.owner, account, journal_as_of).await?;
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
        let Some(quantity) = decimal_from_text(&position.quantity) else {
            return Err(AppError::Store(format!(
                "stored broker quantity {:?} of instrument {} is not a decimal",
                position.quantity,
                position.instrument.inner()
            )));
        };
        inputs.push(BrokerPositionInput {
            instrument: position.instrument,
            instrument_type: position.instrument_type.clone(),
            instrument_kind: kinds.get(&position.instrument).copied().flatten(),
            quantity: Quantity(quantity),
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
            journal_quantity: journal.get(&position.instrument).copied(),
        });
    }
    let report = broker_snapshot(&inputs).map_err(AppError::BrokerSnapshot)?;
    Ok(BrokerSnapshotOutcome {
        account,
        broker: stored.snapshot.broker,
        source: stored.snapshot.source,
        as_of: stored.snapshot.as_of,
        observed_on: stored.snapshot.observed_on,
        observed_at: moment(stored.snapshot.observed_at_ns),
        range_from: stored.snapshot.range_from,
        range_to: stored.snapshot.range_to,
        journal_as_of,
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
    pub observed_at: OffsetDateTime,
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
    /// Each paired withdrawal the sync looked at, with its outcome and code.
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
        .broker_blocked_arrivals(stored.snapshot.id, instrument)
        .await?;
    Ok(BlockedInstrumentOutcome {
        account,
        broker: stored.snapshot.broker,
        source: stored.snapshot.source,
        as_of: stored.snapshot.as_of,
        observed_on: stored.snapshot.observed_on,
        observed_at: moment(stored.snapshot.observed_at_ns),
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

/// The journal's quantity per instrument for one account, folded from the
/// effective chronology through `as_of`.
///
/// This is the journal's own statement, not a broker figure: the fold is the
/// same one every position report makes, and the broker's answer beside it is
/// never folded into the journal.
async fn journal_quantities(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
    as_of: Date,
) -> Result<BTreeMap<InstrumentId, Quantity>, AppError> {
    let events = services.store.load_events_through(owner, as_of).await?;
    let effective = iaam_core::event::correction::resolve(&events).map_err(AppError::Correction)?;
    let mut balances = Balances::new();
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
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .filter(|(_, quantity)| !quantity.0.is_zero())
        .collect())
}

fn decimal(text: Option<&str>) -> Option<Dec> {
    text.and_then(decimal_from_text)
}

fn money(amount: Option<&str>, currency: Option<CurrencyCode>) -> Option<PerUnitAmount> {
    Some(PerUnitAmount::new(decimal(amount)?, currency?))
}

fn moment(nanoseconds: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanoseconds))
        .unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// The outcome a sync records for a blocked arrival it appended.
#[must_use]
pub fn recorded_arrival(
    instrument: InstrumentId,
    withdrawal_operation_id: String,
    redemption_operation_id: Option<String>,
) -> BrokerBlockedArrivalRecord {
    BrokerBlockedArrivalRecord {
        instrument,
        withdrawal_operation_id,
        redemption_operation_id,
        outcome: BlockedArrivalOutcome::Recorded,
        code: None,
        detail: None,
    }
}

/// The outcome a sync records for an arrival already in the journal.
#[must_use]
pub fn already_recorded_arrival(
    instrument: InstrumentId,
    withdrawal_operation_id: String,
    redemption_operation_id: Option<String>,
) -> BrokerBlockedArrivalRecord {
    BrokerBlockedArrivalRecord {
        outcome: BlockedArrivalOutcome::AlreadyRecorded,
        ..recorded_arrival(instrument, withdrawal_operation_id, redemption_operation_id)
    }
}

/// The outcome a sync records for an arrival it did not derive.
#[must_use]
pub fn set_aside_arrival(
    instrument: InstrumentId,
    withdrawal_operation_id: String,
    redemption_operation_id: Option<String>,
    code: &str,
    detail: String,
) -> BrokerBlockedArrivalRecord {
    BrokerBlockedArrivalRecord {
        outcome: BlockedArrivalOutcome::SetAside,
        code: Some(code.to_owned()),
        detail: Some(detail),
        ..recorded_arrival(instrument, withdrawal_operation_id, redemption_operation_id)
    }
}
