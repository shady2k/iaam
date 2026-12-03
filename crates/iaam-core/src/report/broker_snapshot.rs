//! What the broker itself reported, beside what the journal records
//! (`iaam-xzz5.8`, `iaam-xzz5.11`).
//!
//! The two answers this module builds are deliberately narrow:
//!
//! - **The broker's figures are the broker's.** Quantity, current price,
//!   accrued coupon, the blocked flag and blocked lots are the channel's own
//!   statements, published as stated. The price board is never consulted
//!   here: substituting a MOEX price into the broker's column would produce a
//!   number that belongs to neither source.
//! - **A number is published only where it was derived.** A position's value
//!   is `quantity × current price` and only where the price is money per
//!   unit. A bond's price is a percentage of its nominal (`docs/api`, the
//!   same response the parser reads) and a fund's is its net asset value; the
//!   answer carries neither the nominal nor a way to tell which convention a
//!   particular row followed, so those rows publish their quantity and price
//!   and a named withholding instead of a value. Nothing is ever `0` in the
//!   place of an unknown.
//! - **Blocked and available are defined, not computed by subtraction.** The
//!   broker's flag marks a whole position as blocked; `blockedLots` counts
//!   the part encumbered by open orders and is stated in lots, a unit the
//!   answer does not convert. The two are different facts from the same
//!   response and are kept apart — `available` is the quantity of positions
//!   not under the flag, `blocked` is the quantity of positions under it, and
//!   the blocked lots are a third total in their own unit.
//!
//! The journal's quantity is folded elsewhere (the app reads the journal's
//! balances) and reaches this module as one more input; the difference between
//! it and the broker's quantity is stated per instrument, never reconciled
//! away.

use thiserror::Error;

use crate::ids::InstrumentId;
use crate::instrument::InstrumentKind;
use crate::money::{CalcMoney, MoneyError, PerUnitAmount, Quantity};
use crate::numeric::NumericError;
use crate::numeric::decimal::Dec;

/// What the published answer states about what counts as blocked.
pub const BLOCKED_DEFINITION: &str = "Positions the broker reported under its blocked flag \
    (the response's `blocked`, not `blockedLots`): their quantities are the broker's whole \
    position, summed, in instrument units.";
/// What the published answer states about what counts as available.
pub const AVAILABLE_DEFINITION: &str = "Positions the broker did not report under its blocked \
    flag: their quantities are the broker's position, summed, in instrument units. Blocked \
    lots are not subtracted: they are stated in lots, a unit this answer does not convert.";
/// What the published answer states about the blocked-lots total.
pub const BLOCKED_LOTS_DEFINITION: &str = "The broker's `blockedLots`, summed over positions \
    that named one, in lots — the broker's own unit for the field. Never added to, or \
    subtracted from, a quantity in instrument units.";

/// Why a position's value was not derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueWithheld {
    /// The answer carried no current price for this position.
    NoPrice,
    /// The catalogue does not know this instrument's kind, so the price's
    /// convention cannot be named.
    InstrumentKindUnknown,
    /// The kind prices in a convention this answer does not carry: a bond's
    /// price is a percentage of its nominal, and a fund's is its net asset
    /// value or a percentage — either way not money per unit this module can
    /// multiply.
    PriceBasisNotMoneyPerUnit,
}

impl ValueWithheld {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoPrice => "no_price",
            Self::InstrumentKindUnknown => "instrument_kind_unknown",
            Self::PriceBasisNotMoneyPerUnit => "price_basis_not_money_per_unit",
        }
    }
}

/// One position as it reaches the fold: the broker's statement and the
/// journal's quantity for the same account and instrument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerPositionInput {
    pub instrument: InstrumentId,
    /// `instrumentType` as the broker named it, uninterpreted and published
    /// beside the identifier: the broker's own word for what it holds.
    pub instrument_type: Option<String>,
    /// The instrument's kind in this system's catalogue, when it is known.
    pub instrument_kind: Option<InstrumentKind>,
    pub quantity: Quantity,
    pub quantity_lots: Option<Quantity>,
    pub blocked: Option<bool>,
    pub blocked_lots: Option<Quantity>,
    pub current_price: Option<PerUnitAmount>,
    pub accrued_coupon: Option<PerUnitAmount>,
    /// The quantity the journal reconstructs for this account and instrument.
    pub journal_quantity: Option<Quantity>,
}

/// One line of the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerPositionLine {
    pub instrument: InstrumentId,
    pub instrument_type: Option<String>,
    pub quantity: Quantity,
    pub quantity_lots: Option<Quantity>,
    pub blocked: Option<bool>,
    pub blocked_lots: Option<Quantity>,
    pub current_price: Option<PerUnitAmount>,
    pub accrued_coupon: Option<PerUnitAmount>,
    pub journal_quantity: Option<Quantity>,
    /// `journal − broker`; `None` when the journal holds no row for the
    /// instrument, which is not the same as zero.
    pub difference: Option<Quantity>,
    /// This position's quantity when the broker did not report it blocked.
    pub available_quantity: Option<Quantity>,
    /// This position's quantity when the broker reported it blocked.
    pub blocked_quantity: Option<Quantity>,
    /// `quantity × current price`, when it was derived.
    pub value: Option<CalcMoney>,
    /// Why the value is absent, when it is.
    pub value_withheld: Option<ValueWithheld>,
}

/// One side of the blocked/available split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerSideTotal {
    pub positions: usize,
    pub quantity: Quantity,
    /// Summed per currency; the answer never converts between currencies.
    pub value: Vec<CalcMoney>,
}

impl Default for BrokerSideTotal {
    fn default() -> Self {
        Self {
            positions: 0,
            quantity: Quantity::zero(),
            value: Vec::new(),
        }
    }
}

/// One position whose value the answer does not carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotValuedPosition {
    pub instrument: InstrumentId,
    pub reason: ValueWithheld,
}

/// The whole answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerSnapshotReport {
    pub positions: Vec<BrokerPositionLine>,
    pub blocked: BrokerSideTotal,
    pub available: BrokerSideTotal,
    /// The broker's blocked lots, summed; `None` when no position named one.
    pub blocked_lots: Option<Quantity>,
    pub not_valued: Vec<NotValuedPosition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BrokerSnapshotError {
    #[error(transparent)]
    Numeric(#[from] NumericError),
    #[error(transparent)]
    Money(#[from] MoneyError),
}

/// Fold the broker's positions beside the journal's quantities.
///
/// Infallible in the ordinary case; a decimal overflow is an error rather than
/// a wrapped total. Positions arrive in the caller's order and the lines keep
/// it, while the totals are order-independent sums.
pub fn broker_snapshot(
    positions: &[BrokerPositionInput],
) -> Result<BrokerSnapshotReport, BrokerSnapshotError> {
    let mut lines = Vec::with_capacity(positions.len());
    let mut blocked = BrokerSideTotal::default();
    let mut available = BrokerSideTotal::default();
    let mut blocked_lots: Option<Quantity> = None;
    let mut not_valued = Vec::new();
    for position in positions {
        let difference = position
            .journal_quantity
            .map(|journal| journal.0.checked_sub(position.quantity.0).map(Quantity))
            .transpose()?;
        let blocked_quantity = (position.blocked == Some(true)).then_some(position.quantity);
        let available_quantity = (position.blocked != Some(true)).then_some(position.quantity);
        let (value, value_withheld) = match derived_value(position)? {
            Ok(value) => (Some(value), None),
            Err(reason) => (None, Some(reason)),
        };
        match value {
            Some(value) => {
                let side = if position.blocked == Some(true) {
                    &mut blocked
                } else {
                    &mut available
                };
                add_value(side, value)?;
            }
            None => not_valued.push(NotValuedPosition {
                instrument: position.instrument,
                reason: value_withheld.unwrap_or(ValueWithheld::NoPrice),
            }),
        }
        if let Some(quantity) = position.blocked_lots {
            blocked_lots = Some(Quantity(match blocked_lots {
                Some(total) => total.0.checked_add(quantity.0)?,
                None => quantity.0,
            }));
        }
        let side = if position.blocked == Some(true) {
            &mut blocked
        } else {
            &mut available
        };
        side.positions += 1;
        side.quantity = Quantity(side.quantity.0.checked_add(position.quantity.0)?);
        lines.push(BrokerPositionLine {
            instrument: position.instrument,
            instrument_type: position.instrument_type.clone(),
            quantity: position.quantity,
            quantity_lots: position.quantity_lots,
            blocked: position.blocked,
            blocked_lots: position.blocked_lots,
            current_price: position.current_price,
            accrued_coupon: position.accrued_coupon,
            journal_quantity: position.journal_quantity,
            difference,
            available_quantity,
            blocked_quantity,
            value,
            value_withheld,
        });
    }
    for side in [&mut blocked, &mut available] {
        side.value.sort_by_key(CalcMoney::currency);
    }
    Ok(BrokerSnapshotReport {
        positions: lines,
        blocked,
        available,
        blocked_lots,
        not_valued,
    })
}

/// The position's value, or the reason there is none.
///
/// The `Result<_, ValueWithheld>` inside the outer `Result` separates "no value,
/// and here is why" from "the arithmetic overflowed", which is not an answer
/// about this position at all.
fn derived_value(
    position: &BrokerPositionInput,
) -> Result<Result<CalcMoney, ValueWithheld>, BrokerSnapshotError> {
    let Some(price) = position.current_price else {
        return Ok(Err(ValueWithheld::NoPrice));
    };
    let Some(kind) = position.instrument_kind else {
        return Ok(Err(ValueWithheld::InstrumentKindUnknown));
    };
    if !matches!(
        kind,
        InstrumentKind::Share
            | InstrumentKind::DepositaryReceipt
            | InstrumentKind::Etf
            | InstrumentKind::Currency
            | InstrumentKind::Crypto
    ) {
        return Ok(Err(ValueWithheld::PriceBasisNotMoneyPerUnit));
    }
    let value = position.quantity.0.checked_mul(price.value())?;
    Ok(Ok(CalcMoney::new(value, price.currency())))
}

fn add_value(side: &mut BrokerSideTotal, value: CalcMoney) -> Result<(), BrokerSnapshotError> {
    match side
        .value
        .iter_mut()
        .find(|total| total.currency() == value.currency())
    {
        Some(total) => *total = total.checked_add(value)?,
        None => side.value.push(value),
    }
    Ok(())
}

/// A decimal the transport stated, for callers that hold text rather than a
/// parsed number (the store keeps the broker's own text, `iaam-store`).
#[must_use]
pub fn decimal_from_text(text: &str) -> Option<Dec> {
    text.parse::<rust_decimal::Decimal>().ok().map(Dec::new)
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use super::*;
    use crate::money::CurrencyCode;

    fn instrument() -> InstrumentId {
        InstrumentId::new_random()
    }

    fn quantity(value: i64) -> Quantity {
        Quantity(Dec::new(Decimal::from(value)))
    }

    fn price(value: Decimal, currency: CurrencyCode) -> PerUnitAmount {
        PerUnitAmount::new(Dec::new(value), currency)
    }

    fn position(instrument: InstrumentId) -> BrokerPositionInput {
        BrokerPositionInput {
            instrument,
            instrument_type: Some("share".to_owned()),
            instrument_kind: Some(InstrumentKind::Share),
            quantity: quantity(10),
            quantity_lots: None,
            blocked: None,
            blocked_lots: None,
            current_price: Some(price(Decimal::new(125, 1), CurrencyCode::Rub)),
            accrued_coupon: None,
            journal_quantity: None,
        }
    }

    #[test]
    fn a_share_is_valued_and_the_journal_difference_is_stated() {
        let mut input = position(instrument());
        input.journal_quantity = Some(quantity(8));
        let report = broker_snapshot(&[input]).expect("folds");
        let line = &report.positions[0];
        assert_eq!(
            line.value.as_ref().map(CalcMoney::value),
            Some(Dec::new(Decimal::from(125)))
        );
        // journal − broker: eight held against ten reported.
        assert_eq!(line.difference, Some(quantity(-2)));
        assert_eq!(line.available_quantity, Some(quantity(10)));
        assert_eq!(line.blocked_quantity, None);
        assert_eq!(report.available.quantity, quantity(10));
        assert_eq!(report.blocked.quantity, Quantity::zero());
        assert_eq!(report.available.positions, 1);
    }

    #[test]
    fn a_blocked_position_publishes_quantity_and_lots_separately() {
        let mut input = position(instrument());
        input.blocked = Some(true);
        input.blocked_lots = Some(quantity(4));
        let report = broker_snapshot(&[input]).expect("folds");
        let line = &report.positions[0];
        // The flag marks the whole position; the lots are a separate fact.
        assert_eq!(line.blocked_quantity, Some(quantity(10)));
        assert_eq!(line.available_quantity, None);
        assert_eq!(report.blocked.quantity, quantity(10));
        assert_eq!(report.available.quantity, Quantity::zero());
        // Four lots, never subtracted from ten units.
        assert_eq!(report.blocked_lots, Some(quantity(4)));
        assert_eq!(line.quantity, quantity(10));
    }

    #[test]
    fn a_blocked_lots_that_names_no_position_leaves_the_total_absent() {
        let report = broker_snapshot(&[position(instrument())]).expect("folds");
        assert_eq!(report.blocked_lots, None);
    }

    #[test]
    fn a_bonds_price_is_published_and_its_value_withheld() {
        let mut input = position(instrument());
        input.instrument_kind = Some(InstrumentKind::Bond);
        let report = broker_snapshot(&[input]).expect("folds");
        let line = &report.positions[0];
        assert_eq!(line.value, None);
        assert_eq!(
            line.value_withheld,
            Some(ValueWithheld::PriceBasisNotMoneyPerUnit)
        );
        assert!(
            line.current_price.is_some(),
            "the broker's price is still published"
        );
        assert_eq!(report.not_valued.len(), 1);
        assert_eq!(
            report.not_valued[0].reason,
            ValueWithheld::PriceBasisNotMoneyPerUnit
        );
    }

    #[test]
    fn an_unknown_kind_withholds_the_value_naming_that_reason() {
        let mut input = position(instrument());
        input.instrument_kind = None;
        let report = broker_snapshot(&[input]).expect("folds");
        assert_eq!(
            report.positions[0].value_withheld,
            Some(ValueWithheld::InstrumentKindUnknown)
        );
    }

    #[test]
    fn a_position_with_no_price_is_not_valued_at_zero() {
        let mut input = position(instrument());
        input.current_price = None;
        let report = broker_snapshot(&[input]).expect("folds");
        assert_eq!(report.positions[0].value, None);
        assert_eq!(
            report.positions[0].value_withheld,
            Some(ValueWithheld::NoPrice)
        );
        assert_eq!(report.not_valued[0].reason, ValueWithheld::NoPrice);
    }

    #[test]
    fn totals_never_convert_between_currencies() {
        let mut rub = position(instrument());
        rub.quantity = quantity(2);
        let mut usd = position(instrument());
        usd.quantity = quantity(3);
        usd.current_price = Some(price(Decimal::from(5), CurrencyCode::Usd));
        let report = broker_snapshot(&[rub, usd]).expect("folds");
        let side = &report.available.value;
        assert_eq!(side.len(), 2, "{side:?}");
        assert_eq!(side[0].currency(), CurrencyCode::Rub);
        assert_eq!(side[0].value(), Dec::new(Decimal::from(25)));
        assert_eq!(side[1].currency(), CurrencyCode::Usd);
        assert_eq!(side[1].value(), Dec::new(Decimal::from(15)));
    }

    #[test]
    fn a_missing_journal_row_states_no_difference_rather_than_zero() {
        let report = broker_snapshot(&[position(instrument())]).expect("folds");
        assert_eq!(report.positions[0].journal_quantity, None);
        assert_eq!(report.positions[0].difference, None);
    }
}
