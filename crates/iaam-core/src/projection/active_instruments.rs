//! Projection of nonzero positions from a journal slice.
//!
//! The shell needs the result only to select the instruments that should be
//! synchronized. This is a set of identifiers, not a reporting figure:
//! the function does not calculate or publish monetary or other totals.

use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;

use crate::event::Event;
use crate::event::corporate_action::CorporateAction;
use crate::event::correction::{CorrectionError, resolve};
use crate::event::kind::{EventKind, TradeSide};
use crate::event::offer::OfferExerciseAction;
use crate::event::quantity;
use crate::ids::InstrumentId;
use crate::money::Quantity;
use crate::numeric::NumericError;
use crate::numeric::decimal::Dec;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ActiveInstrumentsError {
    #[error(transparent)]
    Numeric(#[from] NumericError),
    #[error(transparent)]
    Correction(#[from] CorrectionError),
}

/// Negating the quantity. A negation failure is propagated to the caller because
/// “cannot compute” must not be replaced with the original quantity.
fn negated(quantity: Dec) -> Result<Dec, NumericError> {
    quantity.checked_neg()
}

/// Instruments whose resulting quantity is not zero.
///
/// This is a pure projection of core events: the shell uses it only to
/// select instruments for synchronization. Quantity accumulation overflow is
/// an explicit failure because continuing with the old value loses the delta and
/// produces an incorrect set of active instruments.
pub fn active_instruments(
    events: &[Event],
) -> Result<BTreeSet<InstrumentId>, ActiveInstrumentsError> {
    let mut effective = resolve(events)?;
    quantity::sort(&mut effective);
    let scoped = effective.iter().any(|event| {
        matches!(
            event.kind,
            EventKind::CorporateAction {
                action: CorporateAction::Split { .. }
            }
        )
    });
    let mut quantities = BTreeMap::<_, Option<Dec>>::new();
    for event in effective {
        // A list of pairs, not a single pair: replacement moves the quantity across
        // two securities at once, and reducing it to one would leave the
        // predecessor permanently active.
        let deltas: Vec<(InstrumentId, Dec)> = match &event.kind {
            EventKind::Trade {
                side,
                instrument,
                quantity,
                ..
            } => vec![(
                *instrument,
                match side {
                    TradeSide::Buy => quantity.0,
                    TradeSide::Sell => negated(quantity.0)?,
                },
            )],
            EventKind::SecuritiesTransferOut {
                instrument,
                quantity,
            } => vec![(*instrument, negated(quantity.0)?)],
            EventKind::OpeningPosition {
                instrument,
                quantity,
                ..
            } => vec![(*instrument, quantity.0)],
            EventKind::CorporateAction { action } => match action {
                // Amortisation pays out money but does not change the number
                // of securities (§6.5): a zero delta, not an omission.
                CorporateAction::PartialRedemption { instrument, .. } => {
                    vec![(*instrument, Dec::zero())]
                }
                CorporateAction::Split {
                    instrument, ratio, ..
                } => {
                    let position = quantities
                        .entry((Some(event.account), *instrument))
                        .or_insert(Some(Dec::zero()));
                    *position = position.and_then(|quantity| {
                        ratio.apply(Quantity(quantity)).map(|scaled| scaled.0)
                    });
                    Vec::new()
                }
                CorporateAction::Redemption {
                    instrument,
                    quantity,
                    ..
                }
                | CorporateAction::UnitRedemption {
                    instrument,
                    quantity,
                    ..
                } => vec![(*instrument, negated(quantity.0)?)],
                CorporateAction::Conversion {
                    predecessor,
                    successor,
                    quantity_in,
                    quantity_out,
                    ..
                } => vec![
                    (*predecessor, negated(quantity_in.0)?),
                    (*successor, quantity_out.0),
                ],
            },
            EventKind::OfferExercise { action } => match action {
                // Placing and canceling an order do not move securities.
                OfferExerciseAction::Submitted { .. } | OfferExerciseAction::Cancelled { .. } => {
                    Vec::new()
                }
                OfferExerciseAction::Settled {
                    instrument,
                    quantity,
                    ..
                } => vec![(*instrument, negated(quantity.0)?)],
            },
            EventKind::CashIn { .. }
            | EventKind::Refund { .. }
            | EventKind::CashOut { .. }
            | EventKind::CashTransfer { .. }
            | EventKind::OwnAccountMovement { .. }
            | EventKind::UnresolvedOwnAccountMovement { .. }
            | EventKind::Income { .. }
            | EventKind::Fee { .. }
            | EventKind::Tax { .. }
            | EventKind::CurrencyExchange { .. }
            | EventKind::OpeningCash { .. }
            | EventKind::StatedSecuritiesValue { .. }
            | EventKind::Valuation { .. }
            | EventKind::ControlAssertion { .. }
            | EventKind::ImportCoverageGap { .. } => Vec::new(),
        };
        for (instrument, delta) in deltas {
            let current = quantities
                .entry((scoped.then_some(event.account), instrument))
                .or_insert(Some(Dec::zero()));
            if let Some(amount) = current {
                *amount = amount.checked_add(delta)?;
            }
        }
    }
    Ok(quantities
        .into_iter()
        .filter_map(|((_, instrument), quantity)| {
            quantity
                .is_none_or(|quantity| !quantity.is_zero())
                .then_some(instrument)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dates::{CashPostedDate, EffectiveOrder, EventDates};
    use crate::event::kind::OpeningAssertions;
    use crate::event::provenance::{ParserVersion, Provenance, RawHash};
    use crate::event::{Confidence, Relation};
    use crate::ids::{AccountId, EventId, OwnerId, SourceId};
    use crate::money::Quantity;
    use crate::numeric::NumericError;
    use rust_decimal::Decimal;
    use time::macros::date;

    #[test]
    fn a_reversed_trade_does_not_leave_an_active_instrument() {
        let instrument = InstrumentId::new_random();
        let trade = opening(instrument, Dec::one());
        let mut reversal = trade.clone();
        reversal.id = EventId::new_random();
        reversal.relation = Relation::Reversal { target: trade.id };

        let active = active_instruments(&[trade, reversal]).unwrap();

        assert!(!active.contains(&instrument));
    }
    #[test]
    fn a_correction_failure_is_reported_by_active_instruments() {
        let mut orphan = opening(InstrumentId::new_random(), Dec::one());
        orphan.relation = Relation::Reversal {
            target: EventId::new_random(),
        };

        assert!(matches!(
            active_instruments(&[orphan]),
            Err(ActiveInstrumentsError::Correction(
                CorrectionError::DanglingTarget { .. }
            ))
        ));
    }

    fn unit_redemption_action(instrument: InstrumentId, units: u64) -> CorporateAction {
        use crate::money::{CurrencyCode, Money, PerUnitAmount, PostedMinor, ReturnedPrincipal};
        CorporateAction::UnitRedemption {
            instrument,
            custody: None,
            quantity: Quantity(Dec::new(Decimal::from(units))),
            principal_returned_per_unit: ReturnedPrincipal::PerUnit(PerUnitAmount::new(
                Dec::new(Decimal::from(1_000)),
                CurrencyCode::Rub,
            )),
            compensation: Money::new(PostedMinor::new(100_000 * units as i64), CurrencyCode::Rub),
            effective_date: date!(2026 - 02 - 01),
            record_date: None,
            grounds: None,
        }
    }

    fn redemption_action(instrument: InstrumentId, units: u64) -> CorporateAction {
        use crate::money::{CurrencyCode, Money, PerUnitAmount, PostedMinor, ReturnedPrincipal};
        CorporateAction::Redemption {
            instrument,
            custody: None,
            quantity: Quantity(Dec::new(Decimal::from(units))),
            principal_returned_per_unit: ReturnedPrincipal::PerUnit(PerUnitAmount::new(
                Dec::new(Decimal::from(1_000)),
                CurrencyCode::Rub,
            )),
            compensation: Money::new(PostedMinor::new(100_000 * units as i64), CurrencyCode::Rub),
            effective_date: date!(2026 - 03 - 01),
            record_date: None,
            grounds: None,
        }
    }

    #[test]
    fn a_partial_unit_redemption_leaves_the_instrument_active_until_nothing_remains() {
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();

        let mut opening_event = opening(instrument, Dec::new(Decimal::from(10)));
        opening_event.account = account;
        opening_event.order = EffectiveOrder::new(date!(2026 - 01 - 01), 0);

        let mut partial = opening_event.clone();
        partial.id = EventId::new_random();
        partial.order = EffectiveOrder::new(date!(2026 - 02 - 01), 1);
        partial.kind = EventKind::CorporateAction {
            action: unit_redemption_action(instrument, 4),
        };

        let active = active_instruments(&[opening_event.clone(), partial.clone()]).unwrap();
        assert!(
            active.contains(&instrument),
            "six of ten units remain: the fund is still held"
        );

        let mut rest = opening_event.clone();
        rest.id = EventId::new_random();
        rest.order = EffectiveOrder::new(date!(2026 - 03 - 01), 2);
        rest.kind = EventKind::CorporateAction {
            action: redemption_action(instrument, 6),
        };

        let active = active_instruments(&[opening_event, partial, rest]).unwrap();
        assert!(
            !active.contains(&instrument),
            "nothing remains, so the instrument is inactive"
        );
    }

    fn opening(instrument: InstrumentId, quantity: Dec) -> Event {
        Event {
            id: EventId::new_random(),
            owner: OwnerId::new_random(),
            account: AccountId::new_random(),
            kind: EventKind::OpeningPosition {
                instrument,
                quantity: Quantity(quantity),
                cost_basis: None,
                assertions: OpeningAssertions::default(),
            },
            dates: EventDates::for_cash(CashPostedDate(date!(2026 - 01 - 01))),
            order: EffectiveOrder::new(date!(2026 - 01 - 01), 0),
            legs: Vec::new(),
            provenance: Provenance::new(
                SourceId::new_random(),
                RawHash::parse(&"a".repeat(64)).expect("valid test hash"),
                ParserVersion("test/1".into()),
            ),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: None,
        }
    }

    #[test]
    fn reports_quantity_overflow_instead_of_returning_stale_set() {
        let instrument = InstrumentId::new_random();
        let events = [
            opening(instrument, Dec::new(Decimal::MAX)),
            opening(instrument, Dec::one()),
        ];

        assert_eq!(
            active_instruments(&events),
            Err(ActiveInstrumentsError::Numeric(NumericError::Overflow))
        );
    }
}
