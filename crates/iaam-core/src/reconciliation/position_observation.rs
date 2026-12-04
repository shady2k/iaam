//! Compare a broker position observation, not a closing assertion.

use std::collections::{BTreeMap, BTreeSet};

use time::{Date, OffsetDateTime};

use super::{Dimension, OpeningAnchors, OpeningIncorporation};
use crate::event::Event;
use crate::event::corporate_action::CorporateAction;
use crate::event::correction::resolve;
use crate::event::kind::EventKind;
use crate::event::quantity::{self, QuantityCut};
use crate::ids::{AccountId, InstrumentId};
use crate::money::Quantity;
use crate::projection::balances::PositionKey;
use crate::projection::lots::{LotKey, UnprojectedPosition};
use crate::projection::{ProjectionError, QuantityFold};
use crate::rules::{LotRuleVersion, RuleRegistry};

/// A broker-certified coordinate, with settlement basis and unit semantics
/// comparable to journal quantity. A transport receipt cannot certify either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionTime {
    At(OffsetDateTime),
    Window {
        start: OffsetDateTime,
        end: OffsetDateTime,
    },
}

impl PositionTime {
    #[must_use]
    pub const fn bounds(self) -> (OffsetDateTime, OffsetDateTime) {
        match self {
            Self::At(at) => (at, at),
            Self::Window { start, end } => (start, end),
        }
    }
}

/// Complete operation coverage over the stated bounds is an explicit
/// prerequisite, not implied by the existence of a portfolio observation.
#[derive(Debug, Clone, Copy)]
pub struct ObservationCut {
    pub at: Option<PositionTime>,
    pub covered_from: Date,
    pub covered_through: Date,
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionComparison {
    Matched,
    Discrepancy,
    FractionalRemainder,
    Incomparable { reason: IncomparableReason },
}

impl PositionComparison {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Matched => "matched",
            Self::Discrepancy | Self::FractionalRemainder => "discrepancy",
            Self::Incomparable { .. } => "incomparable",
        }
    }

    #[must_use]
    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Self::Matched | Self::Discrepancy => None,
            Self::FractionalRemainder => Some("fractional_remainder"),
            Self::Incomparable { reason } => Some(reason.code()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncomparableReason {
    MissingBrokerTime,
    MissingBrokerPosition,
    IncompleteCoverage,
    OpeningUnanchored,
    AmbiguousQuantityOrSettlement,
    PositionNotProjected,
    UnprovenSplitUnits,
}

impl IncomparableReason {
    const fn code(self) -> &'static str {
        match self {
            Self::MissingBrokerTime => "missing_broker_time_proof",
            Self::MissingBrokerPosition => "missing_broker_position",
            Self::IncompleteCoverage => "incomplete_operation_coverage",
            Self::OpeningUnanchored => "opening_unanchored",
            Self::AmbiguousQuantityOrSettlement => "ambiguous_quantity_or_settlement",
            Self::PositionNotProjected => "position_not_projected",
            Self::UnprovenSplitUnits => "unproven_split_units",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionObservationCheck {
    pub expected: Option<Quantity>,
    pub observed: Option<Quantity>,
    pub status: PositionComparison,
    pub failure: Option<UnprojectedPosition>,
    /// Informational: a journal remainder at the sync interval's end, not at
    /// an unproven broker cut. No expected quantity is implied.
    pub journal_split_remainder: Option<Quantity>,
}

impl PositionObservationCheck {
    fn incomparable(observed: Option<Quantity>, reason: IncomparableReason) -> Self {
        Self {
            expected: None,
            observed,
            status: PositionComparison::Incomparable { reason },
            failure: None,
            journal_split_remainder: None,
        }
    }
}

/// Resolve corrections once and fold once at the certified cut. In a window,
/// do not infer order, even where known movements might happen to net to zero.
pub fn compare_positions(
    events: &[Event],
    account: AccountId,
    observed: &BTreeMap<InstrumentId, Quantity>,
    cut: ObservationCut,
) -> Result<BTreeMap<InstrumentId, PositionObservationCheck>, ProjectionError> {
    let effective = resolve(events)?;
    let mut instruments: BTreeSet<_> = observed.keys().copied().collect();
    for event in &effective {
        instruments.extend(affected(event, account));
    }
    let unavailable = |reason| -> Result<_, ProjectionError> {
        // This fold only provides split diagnostics. It is not a substitute
        // for a broker observation time.
        let fold = fold_at(
            &effective,
            account,
            QuantityCut::Through(cut.covered_through),
        )?;
        let failures: BTreeMap<_, _> = fold
            .book()
            .unprojected()
            .filter(|failure| failure.reason.split_boundary().is_some())
            .map(|failure| (failure.key, *failure))
            .collect();
        Ok(instruments
            .iter()
            .map(|instrument| {
                let observed = observed.get(instrument).copied();
                let reason = if observed.is_some() {
                    reason
                } else {
                    IncomparableReason::MissingBrokerPosition
                };
                (
                    *instrument,
                    PositionObservationCheck {
                        failure: failures
                            .get(&LotKey {
                                account,
                                instrument: *instrument,
                            })
                            .copied(),
                        journal_split_remainder: split_remainder(
                            &fold,
                            PositionKey {
                                account,
                                instrument: *instrument,
                            },
                        ),
                        ..PositionObservationCheck::incomparable(observed, reason)
                    },
                )
            })
            .collect())
    };
    let Some(at) = cut.at else {
        return unavailable(IncomparableReason::MissingBrokerTime);
    };
    let (start, end) = at.bounds();
    let (start_day, end_day) = (quantity::moscow_day(start), quantity::moscow_day(end));
    if !cut.complete || start > end || start_day < cut.covered_from || end_day > cut.covered_through
        || effective.iter().any(|event| {
            event.account == account && matches!(&event.kind,
                EventKind::ImportCoverageGap { period, dimensions, rows, .. }
                    if period.from <= end_day && period.to >= cut.covered_from
                        && dimensions.contains(&Dimension::Positions)
                        && rows.iter().any(|row| row.split.is_none() && row.dimensions.contains(&Dimension::Positions)))
        })
    {
        return unavailable(IncomparableReason::IncompleteCoverage);
    }

    let mut ambiguous = BTreeSet::new();
    let mut covered_openings = BTreeSet::new();
    for event in &effective {
        let day = quantity::day(event);
        if matches!(event.kind, EventKind::OpeningPosition { .. })
            && day >= cut.covered_from
            && day < start_day
        {
            covered_openings.extend(affected(event, account));
        }
        let uncertain_order = match quantity::moment(event) {
            Some(moment) => {
                matches!(at, PositionTime::Window { .. }) && start <= moment && moment <= end
            }
            None => start_day <= day && day <= end_day,
        };
        let crosses_or_touches_cut = event.dates.settled.is_some_and(|settlement| {
            settlement.0 != day && settlement.0 >= start_day && day <= end_day
        });
        if uncertain_order || crosses_or_touches_cut {
            ambiguous.extend(affected(event, account));
        }
    }
    let selected = quantity::select_effective(&effective, QuantityCut::At(start));
    let anchors = OpeningAnchors::of(&selected);
    let fold = fold_at(&effective, account, QuantityCut::At(start))?;
    let failures: BTreeMap<LotKey, UnprojectedPosition> = fold
        .book()
        .unprojected()
        .map(|failure| (failure.key, *failure))
        .collect();
    Ok(instruments
        .into_iter()
        .map(|instrument| {
            let value = observed.get(&instrument).copied();
            let key = LotKey {
                account,
                instrument,
            };
            let position_key = PositionKey {
                account,
                instrument,
            };
            let boundary = fold.balances().split_boundary(&position_key);
            let check = if let Some(failure) = failures.get(&key) {
                PositionObservationCheck {
                    failure: Some(*failure),
                    ..PositionObservationCheck::incomparable(
                        value,
                        IncomparableReason::PositionNotProjected,
                    )
                }
            } else if let Some(value) = value {
                if !covered_openings.contains(&instrument)
                    || anchors.position_incorporation(account, instrument)
                        != OpeningIncorporation::Incorporated
                {
                    PositionObservationCheck::incomparable(
                        Some(value),
                        IncomparableReason::OpeningUnanchored,
                    )
                } else if ambiguous.contains(&instrument) {
                    PositionObservationCheck::incomparable(
                        Some(value),
                        IncomparableReason::AmbiguousQuantityOrSettlement,
                    )
                } else if !fold.balances().position_has_current_units(&position_key) {
                    PositionObservationCheck::incomparable(
                        Some(value),
                        IncomparableReason::UnprovenSplitUnits,
                    )
                } else {
                    let expected = fold
                        .balances()
                        .position(&position_key)
                        .unwrap_or_else(Quantity::zero);
                    let fractional =
                        !expected.0.inner().fract().is_zero() || !value.0.inner().fract().is_zero();
                    let status = if boundary.is_some() && fractional {
                        PositionComparison::FractionalRemainder
                    } else if expected == value {
                        PositionComparison::Matched
                    } else {
                        PositionComparison::Discrepancy
                    };
                    PositionObservationCheck {
                        expected: Some(expected),
                        observed: Some(value),
                        status,
                        failure: None,
                        journal_split_remainder: None,
                    }
                }
            } else {
                PositionObservationCheck::incomparable(
                    None,
                    IncomparableReason::MissingBrokerPosition,
                )
            };
            (instrument, check)
        })
        .collect())
}

fn split_remainder(fold: &QuantityFold, key: PositionKey) -> Option<Quantity> {
    let balances = fold.balances();
    balances.split_boundary(&key)?;
    let remainder = balances.position(&key)?.0.inner().fract();
    (!remainder.is_zero()).then(|| Quantity(crate::numeric::decimal::Dec::new(remainder)))
}

fn fold_at(
    effective: &[&Event],
    account: AccountId,
    cut: QuantityCut,
) -> Result<QuantityFold, ProjectionError> {
    let selected = quantity::select_effective(effective, cut);
    let rules = RuleRegistry::with_defaults();
    let mut fold = QuantityFold::with_rule(LotRuleVersion(1));
    for event in selected {
        let split = matches!(
            event.kind,
            EventKind::CorporateAction {
                action: CorporateAction::Split { .. }
            }
        ) || crate::projection::is_legacy_split(event);
        if split || affected(event, account).next().is_some() {
            fold.apply_with_rules(event, &rules)?;
        }
    }
    Ok(fold)
}

fn affected(event: &Event, account: AccountId) -> impl Iterator<Item = InstrumentId> + '_ {
    let split = match event.kind {
        EventKind::CorporateAction {
            action: CorporateAction::Split { instrument, .. },
        } if event.account == account => Some(instrument),
        _ => None,
    };
    let refused = quantity::split_refusals(event)
        .iter()
        .filter_map(move |row| {
            row.split
                .filter(|_| event.account == account)
                .map(|split| split.instrument)
        });
    split
        .into_iter()
        .chain(refused)
        .chain(event.legs.iter().filter_map(move |leg| {
            if leg.account == account && leg.quantity.is_some() {
                leg.instrument
            } else {
                None
            }
        }))
}

#[cfg(test)]
mod tests {
    use time::macros::{date, datetime, time};

    use super::*;
    use crate::dates::{EffectiveOrder, EventDates, SettledDate, TradeDate};
    use crate::event::kind::{OpeningAssertions, TradeSide};
    use crate::event::leg::Leg;
    use crate::event::provenance::{ParserVersion, Provenance, RawHash};
    use crate::event::{Confidence, Relation};
    use crate::ids::{EventId, OwnerId, SourceId};
    use crate::money::{CurrencyCode, Money, PostedMinor};
    use crate::numeric::decimal::Dec;

    fn units(value: i64) -> Quantity {
        Quantity(Dec::new(value.into()))
    }

    fn fixture() -> (AccountId, InstrumentId, Vec<Event>) {
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let owner = OwnerId::new_random();
        let source = SourceId::new_random();
        let day = date!(2025 - 03 - 27);
        let opening = date!(2025 - 03 - 26);
        let money = Money::new(PostedMinor::new(100), CurrencyCode::Rub);
        let make = |kind, date, settlement, order, legs| Event {
            owner,
            account,
            kind,
            legs,
            order,
            id: EventId::new_random(),
            provenance: Provenance::new(
                source,
                RawHash::parse(&"a".repeat(64)).unwrap(),
                ParserVersion("tinkoff-api/test".to_owned()),
            ),
            dates: EventDates::for_trade(TradeDate(date), settlement),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: None,
        };
        let opening = make(
            EventKind::OpeningPosition {
                instrument,
                quantity: units(10),
                cost_basis: Some(money),
                assertions: OpeningAssertions::default(),
            },
            opening,
            None,
            EffectiveOrder::new(opening, 1),
            vec![Leg::security_without_custody(
                account,
                instrument,
                units(10),
            )],
        );
        let sale = make(
            EventKind::Trade {
                side: TradeSide::Sell,
                instrument,
                quantity: units(2),
                gross: money,
                fee: None,
                basis_fee: None,
                basis_fee_exact: None,
                accrued_interest: None,
            },
            day,
            Some(SettledDate(day)),
            EffectiveOrder::with_source_time(day, time!(12:00), 2),
            vec![
                Leg::security_without_custody(account, instrument, units(-2)),
                Leg::cash(account, money),
            ],
        );
        (account, instrument, vec![opening, sale])
    }

    #[test]
    fn proven_intraday_cut_uses_presale_quantity_even_when_replayed() {
        let (account, instrument, events) = fixture();
        let mut cut = ObservationCut {
            at: Some(PositionTime::At(datetime!(2025-03-27 12:00 +03:00))),
            covered_from: date!(2025 - 03 - 26),
            covered_through: date!(2025 - 03 - 27),
            complete: true,
        };
        let observed = BTreeMap::from([(instrument, units(10))]);
        let check = |events: &[Event], observed: &BTreeMap<_, _>, cut| {
            compare_positions(events, account, observed, cut).unwrap()[&instrument]
        };
        let original = check(&events, &observed, cut);
        assert_eq!(original.expected, Some(units(10)));
        assert_eq!(original.status, PositionComparison::Matched);
        assert_eq!(check(&events, &observed, cut), original);
        cut.at = None;
        assert_eq!(
            check(&events, &observed, cut).status.reason(),
            Some("missing_broker_time_proof")
        );
        cut.at = Some(PositionTime::Window {
            start: datetime!(2025-03-27 11:50 +03:00),
            end: datetime!(2025-03-27 12:05 +03:00),
        });
        assert_eq!(check(&events, &observed, cut), original);
        assert_eq!(
            check(&events, &BTreeMap::new(), cut).status.reason(),
            Some("missing_broker_position")
        );
        assert_eq!(
            check(&events[1..], &observed, cut).status.reason(),
            Some("opening_unanchored")
        );
        cut.at = Some(PositionTime::Window {
            start: datetime!(2025-03-27 12:00 +03:00),
            end: datetime!(2025-03-27 16:00 +03:00),
        });
        assert_eq!(
            check(&events, &observed, cut).status.reason(),
            Some("ambiguous_quantity_or_settlement")
        );
        cut.complete = false;
        assert_eq!(
            check(&events, &observed, cut).status.reason(),
            Some("incomplete_operation_coverage")
        );
    }

    #[test]
    fn missing_broker_time_does_not_hide_a_split_failure_or_a_fractional_remainder() {
        use crate::event::corporate_action::SplitRatio;

        let (account, instrument, mut events) = fixture();
        let first = events[0].clone();
        let boundary = date!(2025 - 03 - 27);
        let split = |before, after| Event {
            id: EventId::new_random(),
            kind: EventKind::CorporateAction {
                action: CorporateAction::Split {
                    instrument,
                    effective_date: boundary,
                    ratio: SplitRatio::new(before, after).unwrap(),
                    identity: None,
                },
            },
            legs: vec![],
            dates: EventDates::for_trade(TradeDate(boundary), None),
            order: EffectiveOrder::new(boundary, 1),
            ..first.clone()
        };
        let observed = BTreeMap::from([(instrument, units(1))]);
        let cut = ObservationCut {
            at: None,
            covered_from: date!(2025 - 03 - 26),
            covered_through: boundary,
            complete: true,
        };
        events[1] = split(3, 1);
        let check = compare_positions(&events, account, &observed, cut).unwrap()[&instrument];
        assert_eq!(check.expected, None);
        let refusal = check
            .failure
            .expect("journal split refusal remains visible");
        assert_eq!(
            refusal.reason.split_boundary().map(|(_, day)| day),
            Some(boundary)
        );

        events[1] = split(4, 1);
        let check = compare_positions(&events, account, &observed, cut).unwrap()[&instrument];
        assert_eq!(check.expected, None);
        assert_eq!(check.status.reason(), Some("missing_broker_time_proof"));
        assert_eq!(check.failure, None);
        assert_eq!(
            check.journal_split_remainder,
            Some(Quantity(Dec::new(rust_decimal::Decimal::new(5, 1))))
        );
    }
}
