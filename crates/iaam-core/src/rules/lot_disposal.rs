//! Lot disposal (§4.12).
//!
//! FIFO is prescribed by Article 214.1 of the Russian Tax Code, but it is
//! **not a global portfolio queue**: the scope is defined by taxpayer, agent,
//! basis, instrument, account, regime, and year. At stage 1 the scope is the
//! “account × instrument” pair; extending it to the full scope is epic E5.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::dates::TradeDate;
use crate::ids::InstrumentId;
use crate::money::{Money, MoneyError, PostedMinor, Quantity};
use crate::numeric::decimal::Dec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LotId(pub Uuid);

impl LotId {
    #[must_use]
    pub fn new_random() -> Self {
        Self(Uuid::new_v4())
    }
}

/// Economic lot: a purchase batch.
///
/// A position is a projection of a set of lots, not an independent entity.
/// Without lots, the long-term ownership deduction is impossible: three years
/// of ownership belong to the purchase, while an averaged position has no age.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lot {
    pub id: LotId,
    pub instrument: InstrumentId,
    /// May be unknown for a restored position (§10.7).
    pub acquired: Option<TradeDate>,
    pub quantity: Quantity,
    pub cost_basis: Money,
    /// Historical acquisition cost; amortisation does not reduce it.
    #[serde(default)]
    pub acquisition_basis: Option<Money>,
    /// Accrued interest paid when acquiring the lot; unknown does not become
    /// zero (§4.9).
    #[serde(default)]
    pub accrued_interest_paid: Option<Money>,
    /// Cash payments already received for this lot.
    #[serde(default)]
    pub received_to_date: Option<Money>,
}

/// Identifier of the applied rule version. Included in the result and audit trail.
///
/// An owned `String`, not `&'static str`: deserialising a borrowed string with
/// a `'static` lifetime from ordinary JSON is not a valid contract — input data
/// does not live that long.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RuleId(pub String);

impl RuleId {
    /// Trivial field wrapping: there is no logic worth moving out for the
    /// mutation guard, so `cargo-mutants` being blind to `new` hides nothing.
    #[must_use]
    pub fn new(id: &str) -> Self {
        Self(id.to_owned())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DisposalInput {
    /// Lots in acquisition order. The caller provides the order.
    pub lots: Vec<Lot>,
    pub quantity: Quantity,
}

/// Part of a lot disposed of in a sale.
#[derive(Debug, Clone, PartialEq)]
pub struct DisposedPart {
    pub lot: LotId,
    pub quantity: Quantity,
    pub basis_released: Money,
    pub acquired: Option<TradeDate>,
    pub accrued_interest_released: Option<Money>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DisposalResult {
    pub rule: RuleId,
    pub disposed: Vec<DisposedPart>,
    pub remaining: Vec<Lot>,
    /// Total disposed basis in the first lot's currency. Component of
    /// identity §6.5. When the disposed lots span currencies this is only
    /// that currency's share; every disposed part carries its own amount and
    /// currency in `disposed`.
    pub basis_released: Money,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DisposalError {
    #[error("insufficient quantity: requested {requested}, available {available}")]
    InsufficientQuantity {
        requested: String,
        available: String,
    },
    #[error("lots in different currencies are not supported in one disposal")]
    MixedCurrencies,
    #[error("lot list is empty")]
    NoLots,
    #[error(transparent)]
    Money(#[from] MoneyError),
}

/// Disposal strategy. A domain strategy, **not an I/O port**:
/// it is passed into the core as an immutable input, preserving purity (§3.2).
pub trait LotDisposalRule: Send + Sync {
    fn id(&self) -> RuleId;
    fn apply(&self, input: &DisposalInput) -> Result<DisposalResult, DisposalError>;
}

/// FIFO under Article 214.1 of the Russian Tax Code.
///
/// Specific-lot identification is unavailable in Russia: when you sell, the
/// lots acquired earliest are disposed of regardless of intent.
#[derive(Debug, Clone, Copy, Default)]
pub struct FifoV1;

impl FifoV1 {
    pub const ID: &'static str = "fifo/214.1/v1";
}

impl LotDisposalRule for FifoV1 {
    fn id(&self) -> RuleId {
        RuleId::new(Self::ID)
    }

    fn apply(&self, input: &DisposalInput) -> Result<DisposalResult, DisposalError> {
        let Some(first) = input.lots.first() else {
            return Err(DisposalError::NoLots);
        };
        let currency = first.cost_basis.currency();

        let available: Decimal = input.lots.iter().map(|l| l.quantity.0.inner()).sum();
        let requested = input.quantity.0.inner();
        if requested > available {
            return Err(DisposalError::InsufficientQuantity {
                requested: requested.to_string(),
                available: available.to_string(),
            });
        }

        let mut left = requested;
        let mut disposed = Vec::new();
        let mut remaining = Vec::new();

        for lot in &input.lots {
            let lot_qty = lot.quantity.0.inner();
            if left.is_zero() {
                remaining.push(lot.clone());
                continue;
            }
            if lot_qty <= left {
                // The lot is disposed of in full.
                disposed.push(DisposedPart {
                    lot: lot.id,
                    quantity: lot.quantity,
                    basis_released: lot.cost_basis,
                    acquired: lot.acquired,
                    accrued_interest_released: lot.accrued_interest_paid,
                });
                left -= lot_qty;
            } else {
                // The lot is split. Monetary values are allocated
                // proportionally to quantity; rounding remainder stays with
                // the part that remains.
                let taken_basis = split_basis(lot.cost_basis, left, lot_qty)?;
                let kept_basis = lot.cost_basis.try_sub(taken_basis)?;
                let (taken_accrued_interest, kept_accrued_interest) =
                    split_optional_basis(lot.accrued_interest_paid, left, lot_qty)?;
                let (_, kept_acquisition_basis) =
                    split_optional_basis(lot.acquisition_basis, left, lot_qty)?;
                let (_, kept_received) = split_optional_basis(lot.received_to_date, left, lot_qty)?;
                disposed.push(DisposedPart {
                    lot: lot.id,
                    quantity: Quantity(Dec::new(left)),
                    basis_released: taken_basis,
                    acquired: lot.acquired,
                    accrued_interest_released: taken_accrued_interest,
                });
                remaining.push(Lot {
                    quantity: Quantity(Dec::new(lot_qty - left)),
                    cost_basis: kept_basis,
                    acquisition_basis: kept_acquisition_basis,
                    accrued_interest_paid: kept_accrued_interest,
                    received_to_date: kept_received,
                    ..lot.clone()
                });
                left = Decimal::ZERO;
            }
        }

        // `basis_released` is the single-currency total in the first lot's
        // currency. When lots span currencies, each disposed part keeps its
        // own currency and the caller sums per currency from `disposed`.
        let released: Vec<Money> = disposed
            .iter()
            .filter(|part| part.basis_released.currency() == currency)
            .map(|part| part.basis_released)
            .collect();
        let basis_released = Money::sum(&released, currency)?;

        Ok(DisposalResult {
            rule: self.id(),
            disposed,
            remaining,
            basis_released,
        })
    }
}

/// Allocate a lot's basis proportionally to the disposed quantity.
///
/// Rounding is half to even, once, at the representation boundary in minor
/// units (§6.6). The rounding remainder stays with the undisposed part:
/// the lot's total basis is preserved.
pub(crate) fn split_basis(
    total: Money,
    taken_qty: Decimal,
    lot_qty: Decimal,
) -> Result<Money, DisposalError> {
    debug_assert!(!lot_qty.is_zero(), "lot quantity cannot be zero");
    let minor = Decimal::from(total.amount().raw());
    let scaled = (minor * taken_qty) / lot_qty;
    let rounded =
        scaled.round_dp_with_strategy(0, rust_decimal::RoundingStrategy::MidpointNearestEven);
    let value = i64::try_from(rounded.trunc().mantissa())
        .map_err(|_| DisposalError::Money(MoneyError::Overflow))?;
    Ok(Money::new(PostedMinor::new(value), total.currency()))
}

fn split_optional_basis(
    total: Option<Money>,
    taken_qty: Decimal,
    lot_qty: Decimal,
) -> Result<(Option<Money>, Option<Money>), DisposalError> {
    let Some(total) = total else {
        return Ok((None, None));
    };
    let taken = split_basis(total, taken_qty, lot_qty)?;
    let kept = total.try_sub(taken)?;
    Ok((Some(taken), Some(kept)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::money::{CurrencyCode, PostedMinor};
    use crate::numeric::decimal::Dec;
    use rust_decimal::Decimal;
    use time::macros::date;

    fn rub(minor: i64) -> Money {
        Money::new(PostedMinor::new(minor), CurrencyCode::Rub)
    }

    #[test]
    fn a_lot_written_with_principal_still_reads_without_it() {
        // The old snapshot contains a removed field: the Lot deserialiser must
        // ignore unknown fields.
        let value = serde_json::json!({
            "id": LotId::new_random(),
            "instrument": InstrumentId::new_random(),
            "acquired": null,
            "quantity": qty(10),
            "cost_basis": rub(100_000),
            "principal": "Unknown",
        });
        let lot: Lot = serde_json::from_value(value).unwrap();
        assert_eq!(lot.acquisition_basis, None);
        assert_eq!(lot.accrued_interest_paid, None);
        assert_eq!(lot.received_to_date, None);
    }
    #[test]
    fn splitting_a_lot_splits_its_historical_acquisition_basis() {
        let lot = Lot {
            id: LotId::new_random(),
            instrument: InstrumentId::new_random(),
            acquired: Some(TradeDate(date!(2026 - 03 - 10))),
            quantity: qty(100),
            cost_basis: rub(10_000),
            acquisition_basis: Some(rub(10_000)),
            accrued_interest_paid: Some(rub(1_000)),
            received_to_date: Some(rub(800)),
        };

        let partial = FifoV1
            .apply(&DisposalInput {
                lots: vec![lot.clone()],
                quantity: qty(50),
            })
            .unwrap();

        assert_eq!(partial.remaining[0].acquisition_basis, Some(rub(5_000)));

        let full = FifoV1
            .apply(&DisposalInput {
                lots: vec![lot],
                quantity: qty(100),
            })
            .unwrap();
        assert!(full.remaining.is_empty());
    }

    #[test]
    fn a_lot_snapshot_without_historical_acquisition_basis_reads_as_unknown() {
        let value = serde_json::json!({
            "id": LotId::new_random(),
            "instrument": InstrumentId::new_random(),
            "acquired": null,
            "quantity": qty(10),
            "cost_basis": rub(100_000),
        });
        let lot: Lot = serde_json::from_value(value).unwrap();
        assert_eq!(lot.acquisition_basis, None);
    }

    fn qty(n: i64) -> Quantity {
        Quantity(Dec::new(Decimal::from(n)))
    }

    /// Two lots: first more expensive, then cheaper.
    /// The exact case from the task statement: “bought 10 apples at a higher
    /// price, then 10 cheaper; the broker shows an average”.
    fn two_lots() -> Vec<Lot> {
        vec![
            Lot {
                id: LotId::new_random(),
                instrument: InstrumentId::new_random(),
                acquired: Some(TradeDate(date!(2026 - 01 - 10))),
                accrued_interest_paid: None,
                received_to_date: None,
                quantity: qty(10),
                cost_basis: rub(100_000), // 10 units at 100 ₽ each
                acquisition_basis: None,
            },
            Lot {
                id: LotId::new_random(),
                instrument: InstrumentId::new_random(),
                acquired: Some(TradeDate(date!(2026 - 02 - 10))),
                accrued_interest_paid: None,
                received_to_date: None,
                quantity: qty(10),
                cost_basis: rub(90_000), // 10 units at 90 ₽ each
                acquisition_basis: None,
            },
        ]
    }

    /// One lot with specified quantity and cost, for testing
    /// cost allocation when splitting a lot.
    fn single_lot(quantity: i64, basis_minor: i64) -> Vec<Lot> {
        vec![Lot {
            id: LotId::new_random(),
            instrument: InstrumentId::new_random(),
            accrued_interest_paid: None,
            received_to_date: None,
            acquired: Some(TradeDate(date!(2026 - 03 - 10))),
            quantity: qty(quantity),
            cost_basis: rub(basis_minor),
            acquisition_basis: None,
        }]
    }

    #[test]
    fn selling_ten_takes_the_first_lot_whole_not_the_average() {
        let lots = two_lots();
        let rule = FifoV1;
        let out = rule
            .apply(&DisposalInput {
                lots: lots.clone(),
                quantity: qty(10),
            })
            .unwrap();

        assert_eq!(out.disposed.len(), 1, "exactly one lot disposed");
        assert_eq!(out.disposed[0].lot, lots[0].id, "earliest lot disposed");
        assert_eq!(
            out.basis_released,
            rub(100_000),
            "at the first lot's price, not the average"
        );
        assert_eq!(out.remaining.len(), 1);
        assert_eq!(out.remaining[0].quantity, qty(10));
    }

    #[test]
    fn selling_fifteen_splits_the_second_lot() {
        let lots = two_lots();
        let out = FifoV1
            .apply(&DisposalInput {
                lots: lots.clone(),
                quantity: qty(15),
            })
            .unwrap();

        assert_eq!(out.disposed.len(), 2);
        // 1000.00 for the first lot in full plus half of the second = 450.00
        assert_eq!(out.basis_released, rub(145_000));
        assert_eq!(out.disposed[1].lot, lots[1].id);
        assert_eq!(out.disposed[1].quantity, qty(5));
        assert_eq!(out.disposed[1].basis_released, rub(45_000));
        assert_eq!(out.disposed[1].acquired, lots[1].acquired);
        assert_eq!(out.remaining.len(), 1);
        assert_eq!(out.remaining[0].quantity, qty(5));
        assert_eq!(out.remaining[0].cost_basis, rub(45_000));
    }

    #[test]
    fn selling_more_than_held_is_an_error() {
        let out = FifoV1.apply(&DisposalInput {
            lots: two_lots(),
            quantity: qty(25),
        });
        assert!(matches!(
            out,
            Err(DisposalError::InsufficientQuantity { .. })
        ));
    }

    #[test]
    fn result_records_which_rule_was_applied() {
        let out = FifoV1
            .apply(&DisposalInput {
                lots: two_lots(),
                quantity: qty(1),
            })
            .unwrap();
        assert_eq!(out.rule, RuleId::new(FifoV1::ID));
    }

    #[test]
    fn selling_everything_leaves_nothing() {
        let out = FifoV1
            .apply(&DisposalInput {
                lots: two_lots(),
                quantity: qty(20),
            })
            .unwrap();
        assert!(out.remaining.is_empty());
        assert_eq!(out.basis_released, rub(190_000));
    }

    #[test]
    fn selling_nothing_disposes_nothing_and_keeps_every_lot() {
        let out = FifoV1
            .apply(&DisposalInput {
                lots: two_lots(),
                quantity: qty(0),
            })
            .unwrap();
        assert!(out.disposed.is_empty());
        assert_eq!(out.remaining.len(), 2);
        assert_eq!(out.basis_released, rub(0));
    }

    #[test]
    fn an_empty_lot_list_is_an_error_not_a_zero_basis() {
        // §4.9: unknown is not a zero placeholder. There is nothing to dispose
        // of: this is a refusal, not a disposal at zero cost.
        let out = FifoV1.apply(&DisposalInput {
            lots: Vec::new(),
            quantity: qty(1),
        });
        assert!(matches!(out, Err(DisposalError::NoLots)));
    }

    #[test]
    fn lots_in_different_currencies_dispose_each_in_its_own_currency() {
        // A position may hold one instrument bought in two currencies. FIFO
        // does not reject it: every disposed part keeps its own currency, and
        // the caller decides what a realised result can be computed from.
        let mut lots = two_lots();
        lots[1].cost_basis = Money::new(PostedMinor::new(90_000), CurrencyCode::Usd);
        let out = FifoV1
            .apply(&DisposalInput {
                lots,
                quantity: qty(15),
            })
            .expect("mixed-currency lots are facts, not an error");
        assert_eq!(out.disposed.len(), 2);
        assert_eq!(out.disposed[0].basis_released, rub(100_000));
        assert_eq!(
            out.disposed[1].basis_released,
            Money::new(PostedMinor::new(45_000), CurrencyCode::Usd)
        );
        assert_eq!(out.basis_released, rub(100_000));
        assert_eq!(out.remaining.len(), 1);
    }

    #[test]
    fn splitting_rounds_halves_to_the_even_minor_unit() {
        // 5 minor units for 2 units: half is 2.5, half to even → 2.
        let down = FifoV1
            .apply(&DisposalInput {
                lots: single_lot(2, 5),
                quantity: qty(1),
            })
            .unwrap();
        assert_eq!(down.basis_released, rub(2), "2.5 → 2, not 3");

        // 15 minor units for 2 units: half is 7.5, half to even → 8.
        let up = FifoV1
            .apply(&DisposalInput {
                lots: single_lot(2, 15),
                quantity: qty(1),
            })
            .unwrap();
        assert_eq!(up.basis_released, rub(8), "7.5 → 8, not 7");
    }

    #[test]
    fn the_rounding_remainder_stays_with_the_part_not_disposed() {
        // The lot's total basis is preserved: rounding creates and destroys
        // no kopecks.
        let out = FifoV1
            .apply(&DisposalInput {
                lots: single_lot(3, 100),
                quantity: qty(1),
            })
            .unwrap();
        assert_eq!(out.basis_released, rub(33), "100/3 = 33,33… → 33");
        assert_eq!(out.remaining[0].cost_basis, rub(67));
        assert_eq!(out.remaining[0].quantity, qty(2));
    }

    #[test]
    fn a_lot_id_is_not_the_nil_uuid() {
        assert_ne!(LotId::new_random(), LotId::new_random());
    }

    #[test]
    fn the_rule_reports_its_own_identifier() {
        assert_eq!(FifoV1.id(), RuleId::new("fifo/214.1/v1"));
    }
    #[test]
    fn splitting_a_lot_splits_accrued_and_received_values_and_full_disposal_keeps_them() {
        let lot = Lot {
            id: LotId::new_random(),
            instrument: InstrumentId::new_random(),
            acquired: Some(TradeDate(date!(2026 - 03 - 10))),
            quantity: qty(100),
            cost_basis: rub(10_000),
            acquisition_basis: None,
            accrued_interest_paid: Some(rub(1_000)),
            received_to_date: Some(rub(800)),
        };

        let partial = FifoV1
            .apply(&DisposalInput {
                lots: vec![lot.clone()],
                quantity: qty(50),
            })
            .unwrap();

        assert_eq!(partial.disposed[0].basis_released, rub(5_000));
        assert_eq!(
            partial.disposed[0].accrued_interest_released,
            Some(rub(500))
        );
        assert_eq!(partial.remaining[0].cost_basis, rub(5_000));
        assert_eq!(partial.remaining[0].accrued_interest_paid, Some(rub(500)));
        assert_eq!(partial.remaining[0].received_to_date, Some(rub(400)));

        let full = FifoV1
            .apply(&DisposalInput {
                lots: vec![lot.clone()],
                quantity: qty(100),
            })
            .unwrap();

        assert_eq!(full.disposed[0].basis_released, lot.cost_basis);
        assert_eq!(
            full.disposed[0].accrued_interest_released,
            lot.accrued_interest_paid
        );
        assert!(full.remaining.is_empty());
    }
}
