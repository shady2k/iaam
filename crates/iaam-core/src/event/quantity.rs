//! Selection of effective security effects, separate from accounting dates.

use std::cmp::Ordering;

use time::{Date, OffsetDateTime, Time, UtcOffset, macros::offset};

use super::corporate_action::CorporateAction;
use super::correction::{CorrectionError, resolve};
use super::kind::EventKind;
use super::{Event, compare_for_replay};

/// Moscow's civil offset throughout the T-Invest API journal era (2014 onward).
const MOSCOW: UtcOffset = offset!(+03:00);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantityCut {
    /// End of the given exchange calendar day.
    Through(Date),
    /// A proven observation instant. Untimed effects on this day are not
    /// selected; a comparison caller must rule out those effects separately.
    At(OffsetDateTime),
}

#[must_use]
pub fn moscow_day(at: OffsetDateTime) -> Date {
    at.checked_to_offset(MOSCOW).unwrap_or(at).date()
}

#[must_use]
pub fn has_effect(event: &Event) -> bool {
    event.legs.iter().any(|leg| leg.quantity.is_some()) || split_day(event).is_some()
}

fn split_day(event: &Event) -> Option<Date> {
    match event.kind {
        EventKind::CorporateAction {
            action: CorporateAction::Split { effective_date, .. },
        } => Some(effective_date),
        _ => None,
    }
}

fn api_execution(event: &Event) -> bool {
    // The API adapter records fill dates and times in UTC. Other T-Invest
    // sources (such as parsed brokerage statements) need not use UTC dates.
    event
        .provenance
        .parser_version()
        .0
        .starts_with("tinkoff-api/")
        && matches!(
            event.kind,
            EventKind::Trade { .. } | EventKind::SecuritiesTransferOut { .. }
        )
}

/// An observation instant is not inferred from an untimed journal date.
#[must_use]
pub fn moment(event: &Event) -> Option<OffsetDateTime> {
    if let Some(day) = split_day(event) {
        return Some(day.midnight().assume_offset(MOSCOW));
    }
    if api_execution(event) {
        return Some(
            event
                .dates
                .trade?
                .0
                .with_time(event.order.source_time()?)
                .assume_utc(),
        );
    }
    None
}

#[must_use]
pub fn uses_exchange_clock(event: &Event) -> bool {
    split_day(event).is_some() || api_execution(event)
}

#[must_use]
pub fn day(event: &Event) -> Date {
    split_day(event)
        .or_else(|| moment(event).map(moscow_day))
        .or_else(|| {
            api_execution(event)
                .then_some(event.dates.trade)
                .flatten()
                .map(|day| day.0)
        })
        .unwrap_or_else(|| event.order.date())
}

fn clock_time(event: &Event) -> Option<Time> {
    if api_execution(event) {
        moment(event)?
            .checked_to_offset(MOSCOW)
            .map(OffsetDateTime::time)
    } else {
        event.order.source_time()
    }
}

fn compare(left: &Event, right: &Event) -> Ordering {
    day(left)
        .cmp(&day(right))
        .then_with(|| split_day(right).is_some().cmp(&split_day(left).is_some()))
        .then_with(|| match (clock_time(left), clock_time(right)) {
            (Some(left), Some(right)) => left.cmp(&right),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
        .then_with(|| {
            if clock_time(left).is_some() && clock_time(right).is_some() {
                left.provenance
                    .raw_hash()
                    .as_str()
                    .cmp(right.provenance.raw_hash().as_str())
            } else {
                Ordering::Equal
            }
        })
        .then_with(|| left.order.sequence().cmp(&right.order.sequence()))
        .then_with(|| left.id.cmp(&right.id))
}

/// Use the same order for an effective journal and prospective split/transfer work.
pub fn sort(events: &mut [&Event]) {
    if events.iter().any(|event| uses_exchange_clock(event)) {
        events.sort_by(|left, right| compare(left, right));
    } else {
        events.sort_by(|left, right| compare_for_replay(left, right));
    }
}

#[must_use]
pub fn includes(event: &Event, cut: QuantityCut) -> bool {
    match cut {
        QuantityCut::Through(through) => day(event) <= through,
        QuantityCut::At(at) => {
            day(event) < moscow_day(at) || moment(event).is_some_and(|t| t <= at)
        }
    }
}

/// Resolve corrections before applying either date axis. `events` must include
/// correction targets and chains, including those outside the requested cut.
pub fn select(events: &[Event], cut: QuantityCut) -> Result<Vec<&Event>, CorrectionError> {
    Ok(select_effective(&resolve(events)?, cut))
}

/// Take an already-resolved slice, for a caller that needs accounting effects too.
#[must_use]
pub fn select_effective<'a>(events: &[&'a Event], cut: QuantityCut) -> Vec<&'a Event> {
    let mut selected: Vec<_> = events
        .iter()
        .copied()
        .filter(|event| has_effect(event) && includes(event, cut))
        .collect();
    sort(&mut selected);
    selected
}
