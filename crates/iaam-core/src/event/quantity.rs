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

/// Refusal markers are date-only exchange effects. A marker event must not
/// contain rows with different effective days.
#[must_use]
pub fn split_refusals(event: &Event) -> &[super::source_row::RefusedRow] {
    match &event.kind {
        EventKind::ImportCoverageGap { rows, .. } => rows,
        _ => &[],
    }
}

fn refusal_day(event: &Event) -> Option<Date> {
    split_refusals(event)
        .iter()
        .filter_map(|row| row.split.map(|split| split.effective_date))
        .min()
}

fn split_day(event: &Event) -> Option<Date> {
    match event.kind {
        EventKind::CorporateAction {
            action: CorporateAction::Split { effective_date, .. },
        } => Some(effective_date),
        _ => refusal_day(event),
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

fn compare(left: &Event, right: &Event, is_pending: &impl Fn(&Event) -> bool) -> Ordering {
    day(left)
        .cmp(&day(right))
        .then_with(|| split_day(right).is_some().cmp(&split_day(left).is_some()))
        .then_with(|| {
            refusal_day(right)
                .is_some()
                .cmp(&refusal_day(left).is_some())
        })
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
        // Sequence numbers are allocated within an accounting day. Compare
        // the accounting day before sequence to keep ties stable on stamping.
        .then_with(|| left.order.date().cmp(&right.order.date()))
        .then_with(|| is_pending(left).cmp(&is_pending(right)))
        .then_with(|| left.order.sequence().cmp(&right.order.sequence()))
        .then_with(|| left.id.cmp(&right.id))
}

/// Compare two already-stamped events using the quantity comparator directly,
/// without switching to [`super::compare_for_replay`].
#[must_use]
pub fn compare_for_quantity(left: &Event, right: &Event) -> Ordering {
    compare(left, right, &|_| false)
}

/// Use the same order for an effective journal and prospective split/transfer work.
pub fn sort(events: &mut [&Event]) {
    if events.iter().any(|event| uses_exchange_clock(event)) {
        events.sort_by(|left, right| compare(left, right, &|_| false));
    } else {
        events.sort_by(|left, right| compare_for_replay(left, right));
    }
}

/// Order a transaction's quantity scan before the journal assigns sequences.
/// A pending event follows already-stamped ties on the same accounting day.
/// Append accepted pending events in this scan order to preserve those ties.
pub fn sort_with_pending(events: &mut [&Event], is_pending: impl Fn(&Event) -> bool) {
    events.sort_by(|left, right| compare(left, right, &is_pending));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dates::{EffectiveOrder, EventDates, SettledDate, TradeDate};
    use crate::event::provenance::{ParserVersion, Provenance};
    use crate::event::test_support::event_with;
    use crate::ids::{AccountId, InstrumentId};
    use crate::money::Quantity;
    use time::macros::{date, time};

    #[test]
    fn pending_ties_replay_in_the_same_order_after_journal_stamping() {
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let trade_day = date!(2025 - 03 - 26);
        let accounting = date!(2025 - 03 - 27);
        let next = date!(2025 - 03 - 28);
        let instant = time!(21:00);
        let movement = |settled, seq| {
            let mut event = event_with(
                account,
                settled,
                seq,
                EventKind::SecuritiesTransferOut {
                    instrument,
                    quantity: Quantity::zero(),
                },
                vec![],
            );
            event.dates = EventDates::for_trade(TradeDate(trade_day), Some(SettledDate(settled)));
            event.order = EffectiveOrder::with_source_time(settled, instant, seq);
            event.provenance = Provenance::new(
                event.provenance.source(),
                event.provenance.raw_hash().clone(),
                ParserVersion("tinkoff-api/14".to_owned()),
            );
            event
        };
        let committed = movement(accounting, 9);
        let mut pending = movement(accounting, 1);
        let later_accounting_day = movement(next, 2);
        let mut planned = [&later_accounting_day, &pending, &committed];
        sort_with_pending(&mut planned, |event| event.id == pending.id);
        let planned = planned.map(|event| event.id);
        assert_eq!(planned, [committed.id, pending.id, later_accounting_day.id]);

        pending.order = EffectiveOrder::with_source_time(accounting, instant, 10);
        let mut replay = [&pending, &later_accounting_day, &committed];
        sort(&mut replay);
        assert_eq!(replay.map(|event| event.id), planned);
    }
}
