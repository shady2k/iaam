//! Money and quantities.
//!
//! Two categories of values are kept separate (§3.4):
//! - **posted amounts**—integers in minor units, at the precision published by
//!   the source; these are facts and must not be recalculated;
//! - **calculated values**—[`crate::numeric::decimal::Dec`].

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::numeric::NumericError;
use crate::numeric::decimal::Dec;
use crate::numeric::exact::Exact;

/// Currency. An exhaustive `enum`, not a string (§15.1): adding a currency
/// must break compilation everywhere it is not handled.
/// `#[non_exhaustive]` is deliberately **not** used: it would prevent an
/// exhaustive `match` in external crates and cancel that guarantee (§15.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CurrencyCode {
    Rub,
    Usd,
    Eur,
    Cny,
    /// Gold in grams—a metal account (§9.5).
    Xau,
}

impl CurrencyCode {
    /// Every currency this system accounts in, in declaration order.
    ///
    /// A constant rather than a list repeated at each use, because the two uses
    /// are parsing and refusing: a currency added here and forgotten in the
    /// refusal would be accepted by a route that tells its caller it is not.
    pub const ALL: [Self; 5] = [Self::Rub, Self::Usd, Self::Eur, Self::Cny, Self::Xau];

    /// Number of decimal places in the minor unit.
    #[must_use]
    pub const fn minor_units(self) -> u32 {
        match self {
            Self::Rub | Self::Usd | Self::Eur | Self::Cny => 2,
            Self::Xau => 4,
        }
    }

    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Rub => "RUB",
            Self::Usd => "USD",
            Self::Eur => "EUR",
            Self::Cny => "CNY",
            Self::Xau => "XAU",
        }
    }

    /// Parse an ISO code without choosing a default currency.
    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|currency| currency.code() == code)
    }
}

/// Posted amount in the currency's minor units.
///
/// A wrapper, not a bare `i64`: it cannot be mixed with a security quantity or
/// a calculated value.
/// The field is **private**: a public `pub i64` would make the currency-mixing
/// prohibition trivial to bypass by adding raw `i64` values.
/// Raw access is available only to exact arithmetic and serialisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PostedMinor(i64);

impl PostedMinor {
    /// Trivial field packing: there is no logic here worth extracting into a
    /// separate function for the mutation guard.
    /// `cargo-mutants`' blindness to the name `new` hides nothing here.
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    /// Raw value. Intended for serialisation, formatting, and conversion to
    /// exact mode—not for arithmetic on money.
    #[must_use]
    pub const fn raw(self) -> i64 {
        self.0
    }

    #[must_use]
    pub fn checked_add(self, other: Self) -> Option<Self> {
        self.0.checked_add(other.0).map(Self)
    }

    #[must_use]
    pub fn checked_sub(self, other: Self) -> Option<Self> {
        self.0.checked_sub(other.0).map(Self)
    }

    #[must_use]
    pub fn checked_neg(self) -> Option<Self> {
        self.0.checked_neg().map(Self)
    }
}

/// Security quantity. Fractional values support crypto and fractional
/// remainders after splits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Quantity(pub Dec);

impl Quantity {
    #[must_use]
    pub fn zero() -> Self {
        Self(Dec::zero())
    }
}
/// Sum security quantities without allowing decimal overflow to wrap.
pub fn sum_quantities(items: &[Quantity]) -> Result<Quantity, NumericError> {
    items.iter().try_fold(Quantity::zero(), |total, item| {
        Ok(Quantity(total.0.checked_add(item.0)?))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MoneyError {
    #[error("currencies cannot be mixed: {left:?} and {right:?}")]
    CurrencyMismatch {
        left: CurrencyCode,
        right: CurrencyCode,
    },
    #[error("amount addition overflow")]
    Overflow,
    #[error(transparent)]
    Numeric(#[from] NumericError),
}

/// Monetary totals that never mix currencies: every currency is summed on its own.
///
/// A position can collect facts denominated in more than one currency. Neither
/// fact is rejected and no conversion is invented: each currency keeps its own
/// total, and a caller that needs one amount asks for [`Self::single`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoneyTotals(BTreeMap<CurrencyCode, Money>);

impl MoneyTotals {
    /// Add an amount to its own currency's total.
    pub fn add(&mut self, amount: Money) -> Result<(), MoneyError> {
        let current = self
            .0
            .get(&amount.currency())
            .copied()
            .unwrap_or_else(|| Money::zero(amount.currency()));
        let sum = current.try_add(amount)?;
        self.0.insert(amount.currency(), sum);
        Ok(())
    }

    /// Add every currency total of another set.
    pub fn add_totals(&mut self, other: &Self) -> Result<(), MoneyError> {
        for amount in other.iter() {
            self.add(amount)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The total when it is expressed in one currency.
    ///
    /// `None` when there are no amounts or when amounts span currencies: one
    /// number would hide the missing exchange rate.
    #[must_use]
    pub fn single(&self) -> Option<Money> {
        if self.0.len() == 1 {
            self.0.values().next().copied()
        } else {
            None
        }
    }

    /// The total in one currency, if any amount was recorded in it.
    #[must_use]
    pub fn get(&self, currency: CurrencyCode) -> Option<Money> {
        self.0.get(&currency).copied()
    }

    /// Every currency total, in currency declaration order.
    pub fn iter(&self) -> impl Iterator<Item = Money> + '_ {
        self.0.values().copied()
    }
}

impl Serialize for MoneyTotals {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self.0.len() {
            // Snapshots written while a position had a single currency keep
            // their old shape: `null`, or one `Money` object.
            0 => serializer.serialize_none(),
            1 => {
                if let Some(amount) = self.0.values().next() {
                    amount.serialize(serializer)
                } else {
                    serializer.serialize_none()
                }
            }
            _ => {
                let amounts: Vec<Money> = self.0.values().copied().collect();
                amounts.serialize(serializer)
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MoneyTotalsRepr {
    Single(Money),
    Many(Vec<Money>),
}

impl<'de> Deserialize<'de> for MoneyTotals {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let repr = Option::<MoneyTotalsRepr>::deserialize(deserializer)?;
        let mut totals = Self::default();
        match repr {
            None => {}
            Some(MoneyTotalsRepr::Single(amount)) => {
                totals.add(amount).map_err(serde::de::Error::custom)?;
            }
            Some(MoneyTotalsRepr::Many(amounts)) => {
                for amount in amounts {
                    totals.add(amount).map_err(serde::de::Error::custom)?;
                }
            }
        }
        Ok(totals)
    }
}

/// Monetary amount with a currency.
///
/// **Deliberately does not implement `std::ops::Add`.** Addition is available
/// only through [`Money::try_add`], which requires handling a currency mismatch.
/// This compensates for a runtime currency tag instead of a phantom type—the
/// rationale is in task 8 of the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    amount: PostedMinor,
    currency: CurrencyCode,
}

impl Money {
    /// Trivial packing of two fields: the amount and currency are independent.
    /// There is no body to extract for the mutation guard.
    #[must_use]
    pub const fn new(amount: PostedMinor, currency: CurrencyCode) -> Self {
        Self { amount, currency }
    }

    #[must_use]
    pub const fn zero(currency: CurrencyCode) -> Self {
        Self {
            amount: PostedMinor(0),
            currency,
        }
    }

    #[must_use]
    pub const fn amount(&self) -> PostedMinor {
        self.amount
    }

    #[must_use]
    pub const fn currency(&self) -> CurrencyCode {
        self.currency
    }

    #[must_use]
    pub const fn is_zero(&self) -> bool {
        self.amount.raw() == 0
    }

    fn require_same_currency(self, other: Self) -> Result<(), MoneyError> {
        if self.currency == other.currency {
            Ok(())
        } else {
            Err(MoneyError::CurrencyMismatch {
                left: self.currency,
                right: other.currency,
            })
        }
    }

    pub fn try_add(self, other: Self) -> Result<Self, MoneyError> {
        self.require_same_currency(other)?;
        let amount = self
            .amount
            .checked_add(other.amount)
            .ok_or(MoneyError::Overflow)?;
        Ok(Self {
            amount,
            currency: self.currency,
        })
    }

    /// Subtract through `checked_sub`, **not** negation:
    /// `-i64::MIN` is unrepresentable, so implementing this through `negate`
    /// would make a method panic despite its `Result` contract.
    pub fn try_sub(self, other: Self) -> Result<Self, MoneyError> {
        self.require_same_currency(other)?;
        let amount = self
            .amount
            .checked_sub(other.amount)
            .ok_or(MoneyError::Overflow)?;
        Ok(Self {
            amount,
            currency: self.currency,
        })
    }

    pub fn checked_negate(self) -> Result<Self, MoneyError> {
        let amount = self.amount.checked_neg().ok_or(MoneyError::Overflow)?;
        Ok(Self {
            amount,
            currency: self.currency,
        })
    }

    /// Sum a list. The currency is explicit so an empty list has a meaningful
    /// zero rather than panicking or guessing.
    pub fn sum(items: &[Self], currency: CurrencyCode) -> Result<Self, MoneyError> {
        items
            .iter()
            .try_fold(Self::zero(currency), |acc, item| acc.try_add(*item))
    }

    /// Convert to calculated money: represent the amount as a decimal.
    ///
    /// This is the only permitted transition from a “posted amount” to a
    /// “calculated value” (§3.4). There is deliberately no reverse transition:
    /// a calculated value becomes a posted amount only through a source fact,
    /// not by rounding.
    #[must_use]
    pub fn to_calc_dec(&self) -> Dec {
        Dec::new(Decimal::new(self.amount.raw(), self.currency.minor_units()))
    }

    /// Exact representation: `amount / 10^minor_units`.
    ///
    /// Nothing can fail here: `minor_units()` is at most 4, so
    /// `10^minor_units` cannot overflow `i128` and is always positive, while
    /// the numerator is an `i64` value. `Result` remains in the signature to
    /// stay robust if a higher-precision currency is added.
    pub fn to_exact(&self) -> Result<Exact, MoneyError> {
        let den = 10_i128
            .checked_pow(self.currency.minor_units())
            .ok_or(NumericError::Overflow)?;
        Ok(Exact::new(i128::from(self.amount.raw()), den)?)
    }
}

/// Calculated monetary value with a currency.
///
/// Unlike [`Money`], which stores a posted amount in integer minor units,
/// `CalcMoney` stores the exact [`Dec`] value calculated from issue terms or a
/// schedule. Fractions of a minor unit are therefore not rounded during
/// calculation.
///
/// There is deliberately no transition back to [`Money`]: a calculated value
/// becomes a posted amount only through a confirmed source fact, not by
/// rounding the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalcMoney {
    value: Dec,
    currency: CurrencyCode,
}

impl CalcMoney {
    /// Trivial packing of two independent fields; there is nothing to validate
    /// during construction, just as with [`Money::new`].
    #[must_use]
    pub const fn new(value: Dec, currency: CurrencyCode) -> Self {
        Self { value, currency }
    }

    #[must_use]
    pub const fn value(&self) -> Dec {
        self.value
    }

    #[must_use]
    pub const fn currency(&self) -> CurrencyCode {
        self.currency
    }

    /// Round a source fact to posted minor units, retaining the exact value separately.
    ///
    /// This is the explicit source-fact path from calculated to posted mode:
    /// the caller stores both this rounded value and the original `CalcMoney`, so
    /// the rounding is auditable rather than an unrecorded recalculation.
    pub fn rounded_minor(self) -> Result<PostedMinor, MoneyError> {
        let rounded = self
            .value
            .checked_round_to_scale(self.currency.minor_units())?;
        let factor = Decimal::from(10_i64.pow(self.currency.minor_units()));
        let scaled = rounded
            .inner()
            .checked_mul(factor)
            .ok_or(NumericError::Overflow)?
            .normalize();
        i64::try_from(scaled.mantissa())
            .map(PostedMinor::new)
            .map_err(|_| MoneyError::Numeric(NumericError::Overflow))
    }

    fn require_same_currency(self, other: Self) -> Result<(), MoneyError> {
        if self.currency == other.currency {
            Ok(())
        } else {
            Err(MoneyError::CurrencyMismatch {
                left: self.currency,
                right: other.currency,
            })
        }
    }

    pub fn checked_add(self, other: Self) -> Result<Self, MoneyError> {
        self.require_same_currency(other)?;
        Ok(Self::new(
            self.value.checked_add(other.value)?,
            self.currency,
        ))
    }

    pub fn checked_sub(self, other: Self) -> Result<Self, MoneyError> {
        self.require_same_currency(other)?;
        Ok(Self::new(
            self.value.checked_sub(other.value)?,
            self.currency,
        ))
    }

    pub fn checked_mul(self, factor: Dec) -> Result<Self, MoneyError> {
        Ok(Self::new(self.value.checked_mul(factor)?, self.currency))
    }
}

/// Derive a posted currency amount from source nominal and quantity without rounding.
pub fn currency_amount_from_nominal(
    nominal: CalcMoney,
    quantity: Quantity,
) -> Result<Money, ReturnedPrincipalError> {
    if !nominal.value().is_positive() || !quantity.0.is_positive() {
        return Err(ReturnedPrincipalError::Nonpositive);
    }
    let product = nominal.checked_mul(quantity.0)?;
    let posted = Money::new(product.rounded_minor()?, product.currency());
    if posted.to_calc_dec() != product.value() {
        return Err(ReturnedPrincipalError::Inexact);
    }
    Ok(posted)
}

/// Calculate one fill's exact gross before the source-fact rounding boundary.
pub fn gross_for_fill(price: CalcMoney, quantity: Quantity) -> Result<CalcMoney, MoneyError> {
    let product = price.checked_mul(quantity.0)?;
    Ok(CalcMoney::new(product.value(), product.currency()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ReturnedPrincipalError {
    #[error("returned principal and quantity must be positive")]
    Nonpositive,
    #[error("returned principal per unit cannot be represented exactly")]
    Inexact,
    #[error(transparent)]
    Money(#[from] MoneyError),
    #[error(transparent)]
    Numeric(#[from] NumericError),
}

/// Derive returned principal per security from posted cash and source quantity.
///
/// The source's price is not evidence of returned principal. Division must be
/// exact: a rounded quotient would turn posted cash into a different fact.
pub fn returned_principal_per_unit(
    principal: Money,
    quantity: Quantity,
) -> Result<PerUnitAmount, ReturnedPrincipalError> {
    if principal.amount().raw() <= 0 || !quantity.0.is_positive() {
        return Err(ReturnedPrincipalError::Nonpositive);
    }
    let exact = principal.to_exact()?.div(&quantity.0.to_exact()?)?;
    let value = principal.to_calc_dec().checked_div(quantity.0)?;
    if value.to_exact().ok() != Some(exact) {
        return Err(ReturnedPrincipalError::Inexact);
    }
    Ok(PerUnitAmount::new(value, principal.currency()))
}

/// Principal asserted by a full-redemption source, before any deductions.
/// The posted total remains authoritative when its per-unit value is rational.
/// Untagged serialization preserves existing decimal per-unit records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ReturnedPrincipal {
    PerUnit(PerUnitAmount),
    Posted(Money),
}

impl ReturnedPrincipal {
    #[must_use]
    pub const fn currency(self) -> CurrencyCode {
        match self {
            Self::PerUnit(amount) => amount.currency(),
            Self::Posted(amount) => amount.currency(),
        }
    }

    /// Derive exact principal per security without rounding source cash.
    pub fn per_unit_exact(self, quantity: Quantity) -> Result<Exact, ReturnedPrincipalError> {
        if !quantity.0.is_positive() {
            return Err(ReturnedPrincipalError::Nonpositive);
        }
        match self {
            Self::PerUnit(amount) if amount.value().is_positive() => {
                Ok(amount.value().to_exact()?)
            }
            Self::Posted(amount) if amount.amount().raw() > 0 => {
                Ok(amount.to_exact()?.div(&quantity.0.to_exact()?)?)
            }
            _ => Err(ReturnedPrincipalError::Nonpositive),
        }
    }
}

/// Calculated **per-unit** monetary value, not a posted amount.
///
/// Issue face value and coupon per security are contractual, not debits from
/// the account: [`Money`] stores minor units, so face value 333.3333 would lose
/// two decimal places. A separate type prevents adding a calculated value to a
/// posted amount—under §3.4 they are different things.
///
/// It intentionally has no internal currency invariant: it represents one
/// value, so there is nothing to mix. Currency reconciliation belongs where two
/// values meet—in lot principal state and in the amortisation rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerUnitAmount {
    value: Dec,
    currency: CurrencyCode,
}

impl PerUnitAmount {
    /// Trivial packing of two independent fields; there is nothing to validate
    /// during construction, just as with [`Money::new`].
    #[must_use]
    pub const fn new(value: Dec, currency: CurrencyCode) -> Self {
        Self { value, currency }
    }

    #[must_use]
    pub const fn value(&self) -> Dec {
        self.value
    }

    #[must_use]
    pub const fn currency(&self) -> CurrencyCode {
        self.currency
    }

    /// Total for the position. Returns [`Dec`], not [`Money`]: the result
    /// remains calculated until posted to the account (§3.4).
    pub fn checked_mul_quantity(&self, quantity: Quantity) -> Result<Dec, NumericError> {
        self.value.checked_mul(quantity.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(text: &str) -> Dec {
        Dec::new(Decimal::from_str_exact(text).unwrap())
    }

    // --- Per-currency totals ---

    #[test]
    fn money_totals_sums_each_currency_separately() {
        let mut totals = MoneyTotals::default();
        assert!(totals.is_empty());
        totals
            .add(Money::new(PostedMinor::new(100), CurrencyCode::Rub))
            .unwrap();
        totals
            .add(Money::new(PostedMinor::new(50), CurrencyCode::Usd))
            .unwrap();
        totals
            .add(Money::new(PostedMinor::new(25), CurrencyCode::Rub))
            .unwrap();
        assert!(!totals.is_empty());
        assert_eq!(
            totals.get(CurrencyCode::Rub),
            Some(Money::new(PostedMinor::new(125), CurrencyCode::Rub))
        );
        assert_eq!(
            totals.get(CurrencyCode::Usd),
            Some(Money::new(PostedMinor::new(50), CurrencyCode::Usd))
        );
        assert_eq!(totals.get(CurrencyCode::Eur), None);
        assert_eq!(totals.single(), None);
        assert_eq!(
            totals.iter().collect::<Vec<_>>(),
            vec![
                Money::new(PostedMinor::new(125), CurrencyCode::Rub),
                Money::new(PostedMinor::new(50), CurrencyCode::Usd),
            ]
        );

        let mut other = MoneyTotals::default();
        other
            .add(Money::new(PostedMinor::new(5), CurrencyCode::Usd))
            .unwrap();
        totals.add_totals(&other).unwrap();
        assert_eq!(
            totals.get(CurrencyCode::Usd),
            Some(Money::new(PostedMinor::new(55), CurrencyCode::Usd))
        );
    }

    #[test]
    fn money_totals_single_returns_the_only_amount() {
        let mut totals = MoneyTotals::default();
        totals
            .add(Money::new(PostedMinor::new(7), CurrencyCode::Eur))
            .unwrap();
        assert_eq!(
            totals.single(),
            Some(Money::new(PostedMinor::new(7), CurrencyCode::Eur))
        );
        assert_eq!(MoneyTotals::default().single(), None);
    }

    #[test]
    fn money_totals_reports_overflow_instead_of_wrapping() {
        let mut totals = MoneyTotals::default();
        totals
            .add(Money::new(PostedMinor::new(i64::MAX), CurrencyCode::Rub))
            .unwrap();
        assert_eq!(
            totals.add(Money::new(PostedMinor::new(1), CurrencyCode::Rub)),
            Err(MoneyError::Overflow)
        );
        let mut overflowing = MoneyTotals::default();
        overflowing
            .add(Money::new(PostedMinor::new(i64::MAX), CurrencyCode::Rub))
            .unwrap();
        let mut one = MoneyTotals::default();
        one.add(Money::new(PostedMinor::new(1), CurrencyCode::Rub))
            .unwrap();
        assert_eq!(overflowing.add_totals(&one), Err(MoneyError::Overflow));
    }

    #[test]
    fn money_totals_json_round_trips_for_zero_one_and_many_currencies() {
        let empty = MoneyTotals::default();
        let json = serde_json::to_string(&empty).unwrap();
        assert_eq!(json, "null");
        assert_eq!(serde_json::from_str::<MoneyTotals>(&json).unwrap(), empty);

        let mut one = MoneyTotals::default();
        let rub = Money::new(PostedMinor::new(42), CurrencyCode::Rub);
        one.add(rub).unwrap();
        let json = serde_json::to_string(&one).unwrap();
        assert_eq!(json, serde_json::to_string(&rub).unwrap());
        assert_eq!(serde_json::from_str::<MoneyTotals>(&json).unwrap(), one);
        assert_eq!(
            serde_json::from_str::<MoneyTotals>("null").unwrap(),
            MoneyTotals::default()
        );

        let mut many = one.clone();
        let usd = Money::new(PostedMinor::new(9), CurrencyCode::Usd);
        many.add(usd).unwrap();
        let json = serde_json::to_string(&many).unwrap();
        assert_eq!(serde_json::from_str::<MoneyTotals>(&json).unwrap(), many);
        // A many-currency document is an array, not a single object.
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value.is_array());
        assert!(
            serde_json::from_str::<MoneyTotals>("[1, 2]").is_err(),
            "an invalid amount must be rejected"
        );
    }

    #[test]
    fn money_totals_cbor_round_trips_for_zero_one_and_many_currencies() {
        for totals in [
            MoneyTotals::default(),
            {
                let mut t = MoneyTotals::default();
                t.add(Money::new(PostedMinor::new(5), CurrencyCode::Rub))
                    .unwrap();
                t
            },
            {
                let mut t = MoneyTotals::default();
                t.add(Money::new(PostedMinor::new(5), CurrencyCode::Rub))
                    .unwrap();
                t.add(Money::new(PostedMinor::new(7), CurrencyCode::Usd))
                    .unwrap();
                t
            },
        ] {
            let mut bytes = Vec::new();
            ciborium::into_writer(&totals, &mut bytes).unwrap();
            let decoded: MoneyTotals = ciborium::from_reader(bytes.as_slice()).unwrap();
            assert_eq!(decoded, totals);
        }
    }

    // --- Calculated monetary value ---

    #[test]
    fn calc_money_keeps_value_and_currency() {
        let amount = CalcMoney::new(dec("333.333"), CurrencyCode::Rub);

        assert_eq!(amount.value(), dec("333.333"));
        assert_eq!(amount.currency(), CurrencyCode::Rub);
    }

    #[test]
    fn calc_money_arithmetic_is_checked() {
        let amount = CalcMoney::new(dec("10.25"), CurrencyCode::Rub);
        let other = CalcMoney::new(dec("2.75"), CurrencyCode::Rub);

        assert_eq!(
            amount.checked_add(other).unwrap(),
            CalcMoney::new(dec("13.00"), CurrencyCode::Rub)
        );
        assert_eq!(
            amount.checked_sub(other).unwrap(),
            CalcMoney::new(dec("7.50"), CurrencyCode::Rub)
        );
        assert_eq!(
            amount.checked_mul(dec("3")).unwrap(),
            CalcMoney::new(dec("30.75"), CurrencyCode::Rub)
        );
    }

    #[test]
    fn calc_money_rejects_different_currencies() {
        let rubles = CalcMoney::new(dec("10"), CurrencyCode::Rub);
        let dollars = CalcMoney::new(dec("10"), CurrencyCode::Usd);

        assert!(matches!(
            rubles.checked_add(dollars),
            Err(MoneyError::CurrencyMismatch {
                left: CurrencyCode::Rub,
                right: CurrencyCode::Usd
            })
        ));
        assert!(matches!(
            rubles.checked_sub(dollars),
            Err(MoneyError::CurrencyMismatch {
                left: CurrencyCode::Rub,
                right: CurrencyCode::Usd
            })
        ));
    }

    #[test]
    fn calc_money_multiplication_reports_numeric_overflow() {
        let amount = CalcMoney::new(dec("79228162514264337593543950335"), CurrencyCode::Rub);

        assert!(matches!(
            amount.checked_mul(dec("2")),
            Err(MoneyError::Numeric(NumericError::Overflow))
        ));
    }

    #[test]
    fn posted_redemption_principal_keeps_recurring_per_unit_exact() {
        let posted = Money::new(PostedMinor::new(100), CurrencyCode::Rub);
        let principal = ReturnedPrincipal::Posted(posted);
        let third = principal.per_unit_exact(Quantity(dec("3"))).unwrap();
        assert_eq!(third, Exact::new(1, 3).unwrap());
        assert_eq!(third.mul(&Exact::from_int(3)), posted.to_exact().unwrap());
        assert_eq!(principal, ReturnedPrincipal::Posted(posted));
        let serialized = serde_json::to_string(&principal).unwrap();
        assert_eq!(
            serde_json::from_str::<ReturnedPrincipal>(&serialized).unwrap(),
            principal
        );
    }

    #[test]
    fn redemption_principal_reads_legacy_per_unit_shape() {
        let amount = PerUnitAmount::new(dec("0.125"), CurrencyCode::Rub);
        let legacy = serde_json::to_string(&amount).unwrap();
        let principal: ReturnedPrincipal = serde_json::from_str(&legacy).unwrap();
        assert_eq!(principal, ReturnedPrincipal::PerUnit(amount));
        assert_eq!(
            principal.per_unit_exact(Quantity(dec("8"))).unwrap(),
            Exact::new(1, 8).unwrap()
        );
    }

    #[test]
    fn redemption_principal_refuses_nonpositive_values_and_quantities() {
        for principal in [
            ReturnedPrincipal::Posted(Money::zero(CurrencyCode::Rub)),
            ReturnedPrincipal::PerUnit(PerUnitAmount::new(dec("0"), CurrencyCode::Rub)),
        ] {
            assert_eq!(
                principal.per_unit_exact(Quantity(dec("3"))),
                Err(ReturnedPrincipalError::Nonpositive)
            );
        }
        let principal =
            ReturnedPrincipal::Posted(Money::new(PostedMinor::new(100), CurrencyCode::Rub));
        assert_eq!(
            principal.per_unit_exact(Quantity::zero()),
            Err(ReturnedPrincipalError::Nonpositive)
        );
    }

    #[test]
    fn returned_principal_uses_posted_cash_and_keeps_fine_precision() {
        let principal = Money::new(PostedMinor::new(100), CurrencyCode::Usd);
        assert_eq!(
            returned_principal_per_unit(principal, Quantity(dec("8"))).unwrap(),
            PerUnitAmount::new(dec("0.125"), CurrencyCode::Usd)
        );
        assert_eq!(
            returned_principal_per_unit(principal, Quantity(dec("0.5")))
                .unwrap()
                .value(),
            dec("2")
        );
    }

    #[test]
    fn returned_principal_refuses_rounding_and_nonpositive_inputs() {
        let principal = Money::new(PostedMinor::new(100), CurrencyCode::Rub);
        assert_eq!(
            returned_principal_per_unit(principal, Quantity(dec("3"))),
            Err(ReturnedPrincipalError::Inexact)
        );
        for quantity in ["0", "-1"] {
            assert_eq!(
                returned_principal_per_unit(principal, Quantity(dec(quantity))),
                Err(ReturnedPrincipalError::Nonpositive)
            );
        }
        for amount in [0, -100] {
            assert_eq!(
                returned_principal_per_unit(
                    Money::new(PostedMinor::new(amount), CurrencyCode::Rub),
                    Quantity(dec("1"))
                ),
                Err(ReturnedPrincipalError::Nonpositive)
            );
        }
    }

    // --- Per-unit value ---

    #[test]
    fn per_unit_amount_multiplied_by_quantity_stays_a_calculated_value() {
        let nominal = PerUnitAmount::new(dec("1000.0000"), CurrencyCode::Rub);
        assert_eq!(
            nominal.checked_mul_quantity(Quantity(dec("3"))).unwrap(),
            dec("3000.0000")
        );
    }

    #[test]
    fn per_unit_amount_keeps_precision_finer_than_a_minor_unit() {
        // The rouble minor unit is a kopeck; face value 333.3333 in `Money`
        // would lose two decimal places (§3.4).
        assert_eq!(
            PerUnitAmount::new(dec("333.3333"), CurrencyCode::Rub).value(),
            dec("333.3333")
        );
    }

    #[test]
    fn per_unit_amount_carries_its_own_currency() {
        assert_eq!(
            PerUnitAmount::new(dec("1000"), CurrencyCode::Usd).currency(),
            CurrencyCode::Usd
        );
    }

    #[test]
    fn per_unit_amount_survives_a_json_round_trip() {
        let nominal = PerUnitAmount::new(dec("1000.0000"), CurrencyCode::Rub);
        let text = serde_json::to_string(&nominal).unwrap();
        assert_eq!(
            serde_json::from_str::<PerUnitAmount>(&text).unwrap(),
            nominal
        );
    }

    // --- Currency ---

    #[test]
    fn minor_units_follow_the_currency() {
        assert_eq!(CurrencyCode::Rub.minor_units(), 2);
        assert_eq!(CurrencyCode::Usd.minor_units(), 2);
        assert_eq!(CurrencyCode::Eur.minor_units(), 2);
        assert_eq!(CurrencyCode::Cny.minor_units(), 2);
        // The metal account (§9.5) uses finer precision.
        assert_eq!(CurrencyCode::Xau.minor_units(), 4);
    }

    #[test]
    fn every_currency_survives_a_round_trip_through_its_iso_code() {
        for currency in [
            CurrencyCode::Rub,
            CurrencyCode::Usd,
            CurrencyCode::Eur,
            CurrencyCode::Cny,
            CurrencyCode::Xau,
        ] {
            assert_eq!(CurrencyCode::from_code(currency.code()), Some(currency));
        }
    }
    #[test]
    fn every_currency_reports_its_iso_code() {
        assert_eq!(CurrencyCode::Rub.code(), "RUB");
        assert_eq!(CurrencyCode::Usd.code(), "USD");
        assert_eq!(CurrencyCode::Eur.code(), "EUR");
        assert_eq!(CurrencyCode::Cny.code(), "CNY");
        assert_eq!(CurrencyCode::Xau.code(), "XAU");
    }

    // --- Posted amount ---

    #[test]
    fn posted_minor_keeps_the_value_it_was_given() {
        assert_eq!(PostedMinor::new(35_050).raw(), 35_050);
        assert_eq!(PostedMinor::new(-7).raw(), -7);
    }

    #[test]
    fn posted_minor_arithmetic_is_checked() {
        let a = PostedMinor::new(10);
        let b = PostedMinor::new(4);
        assert_eq!(a.checked_add(b), Some(PostedMinor::new(14)));
        assert_eq!(a.checked_sub(b), Some(PostedMinor::new(6)));
        assert_eq!(a.checked_neg(), Some(PostedMinor::new(-10)));
    }

    #[test]
    fn posted_minor_reports_overflow_instead_of_wrapping() {
        assert_eq!(
            PostedMinor::new(i64::MAX).checked_add(PostedMinor::new(1)),
            None
        );
        assert_eq!(
            PostedMinor::new(i64::MIN).checked_sub(PostedMinor::new(1)),
            None
        );
        assert_eq!(PostedMinor::new(i64::MIN).checked_neg(), None);
    }

    // --- Quantity ---

    #[test]
    fn quantity_zero_is_the_decimal_zero() {
        assert_eq!(Quantity::zero(), Quantity(Dec::zero()));
        assert!(Quantity::zero().0.to_exact().unwrap().is_zero());
    }

    // --- Money ---

    #[test]
    fn same_currency_adds() {
        let a = Money::new(PostedMinor::new(10_000), CurrencyCode::Rub);
        let b = Money::new(PostedMinor::new(25_050), CurrencyCode::Rub);
        assert_eq!(
            a.try_add(b).unwrap(),
            Money::new(PostedMinor::new(35_050), CurrencyCode::Rub)
        );
    }

    #[test]
    fn different_currencies_refuse_to_add() {
        let rub = Money::new(PostedMinor::new(10_000), CurrencyCode::Rub);
        let usd = Money::new(PostedMinor::new(10_000), CurrencyCode::Usd);
        assert!(matches!(
            rub.try_add(usd),
            Err(MoneyError::CurrencyMismatch {
                left: CurrencyCode::Rub,
                right: CurrencyCode::Usd
            })
        ));
    }

    #[test]
    fn addition_reports_overflow_instead_of_wrapping() {
        let max = Money::new(PostedMinor::new(i64::MAX), CurrencyCode::Rub);
        let one = Money::new(PostedMinor::new(1), CurrencyCode::Rub);
        assert!(matches!(max.try_add(one), Err(MoneyError::Overflow)));
    }

    #[test]
    fn subtraction_is_not_addition() {
        let a = Money::new(PostedMinor::new(1_000), CurrencyCode::Rub);
        let b = Money::new(PostedMinor::new(250), CurrencyCode::Rub);
        assert_eq!(
            a.try_sub(b).unwrap(),
            Money::new(PostedMinor::new(750), CurrencyCode::Rub)
        );
    }

    #[test]
    fn different_currencies_refuse_to_subtract() {
        let rub = Money::new(PostedMinor::new(10_000), CurrencyCode::Rub);
        let eur = Money::new(PostedMinor::new(1), CurrencyCode::Eur);
        assert!(matches!(
            rub.try_sub(eur),
            Err(MoneyError::CurrencyMismatch {
                left: CurrencyCode::Rub,
                right: CurrencyCode::Eur
            })
        ));
    }

    #[test]
    fn subtracting_from_the_minimum_does_not_panic() {
        // `-i64::MIN` is unrepresentable. Implementing subtraction through
        // negation would make try_sub panic despite its Result contract.
        let min = Money::new(PostedMinor::new(i64::MIN), CurrencyCode::Rub);
        let one = Money::new(PostedMinor::new(1), CurrencyCode::Rub);
        assert!(matches!(min.try_sub(one), Err(MoneyError::Overflow)));
    }

    #[test]
    fn negate_flips_sign_and_keeps_currency() {
        let m = Money::new(PostedMinor::new(500), CurrencyCode::Rub);
        let n = m.checked_negate().unwrap();
        assert_eq!(n.amount().raw(), -500);
        assert_eq!(n.currency(), CurrencyCode::Rub);
    }

    #[test]
    fn negating_the_minimum_reports_overflow() {
        let min = Money::new(PostedMinor::new(i64::MIN), CurrencyCode::Rub);
        assert!(matches!(min.checked_negate(), Err(MoneyError::Overflow)));
    }

    #[test]
    fn accessors_expose_amount_and_currency() {
        let m = Money::new(PostedMinor::new(-42), CurrencyCode::Usd);
        assert_eq!(m.amount(), PostedMinor::new(-42));
        assert_eq!(m.currency(), CurrencyCode::Usd);
    }

    #[test]
    fn zero_carries_the_requested_currency() {
        let z = Money::zero(CurrencyCode::Cny);
        assert_eq!(z.amount().raw(), 0);
        assert_eq!(z.currency(), CurrencyCode::Cny);
    }

    #[test]
    fn is_zero_holds_only_for_the_zero_amount() {
        assert!(Money::zero(CurrencyCode::Eur).is_zero());
        assert!(!Money::new(PostedMinor::new(1), CurrencyCode::Eur).is_zero());
        assert!(!Money::new(PostedMinor::new(-1), CurrencyCode::Eur).is_zero());
    }

    // --- List summation ---

    #[test]
    fn sum_of_empty_is_zero_in_requested_currency() {
        let z = Money::sum(&[], CurrencyCode::Rub).unwrap();
        assert_eq!(z, Money::zero(CurrencyCode::Rub));
    }

    #[test]
    fn sum_accumulates_every_item() {
        // Terms are distinct and alternate in sign: dropping any term or
        // stopping after the first changes the result.
        let items = [
            Money::new(PostedMinor::new(1_000), CurrencyCode::Rub),
            Money::new(PostedMinor::new(250), CurrencyCode::Rub),
            Money::new(PostedMinor::new(-325), CurrencyCode::Rub),
        ];
        assert_eq!(
            Money::sum(&items, CurrencyCode::Rub).unwrap(),
            Money::new(PostedMinor::new(925), CurrencyCode::Rub)
        );
    }

    #[test]
    fn sum_rejects_mixed_currencies() {
        let items = [
            Money::new(PostedMinor::new(1), CurrencyCode::Rub),
            Money::new(PostedMinor::new(1), CurrencyCode::Usd),
        ];
        assert!(Money::sum(&items, CurrencyCode::Rub).is_err());
    }

    #[test]
    fn sum_rejects_items_of_a_currency_other_than_requested() {
        // The currency is explicit: a uniform list in another currency is also
        // an error, rather than deriving the currency from the first item.
        let items = [Money::new(PostedMinor::new(1), CurrencyCode::Usd)];
        assert!(matches!(
            Money::sum(&items, CurrencyCode::Rub),
            Err(MoneyError::CurrencyMismatch {
                left: CurrencyCode::Rub,
                right: CurrencyCode::Usd
            })
        ));
    }

    #[test]
    fn sum_reports_overflow_instead_of_wrapping() {
        let items = [
            Money::new(PostedMinor::new(i64::MAX), CurrencyCode::Rub),
            Money::new(PostedMinor::new(1), CurrencyCode::Rub),
        ];
        assert!(matches!(
            Money::sum(&items, CurrencyCode::Rub),
            Err(MoneyError::Overflow)
        ));
    }

    // --- Conversion to exact mode ---

    #[test]
    fn to_exact_is_scaled_by_minor_units() {
        // 350.50 ₽ == 35050/100
        let m = Money::new(PostedMinor::new(35_050), CurrencyCode::Rub);
        let e = m.to_exact().unwrap();
        assert_eq!(e, crate::numeric::exact::Exact::new(35_050, 100).unwrap());
    }

    #[test]
    fn to_exact_uses_the_scale_of_its_own_currency() {
        // XAU has four decimal places: 12345 minor units equal 1.2345 g.
        let m = Money::new(PostedMinor::new(12_345), CurrencyCode::Xau);
        assert_eq!(m.to_exact().unwrap(), Exact::new(12_345, 10_000).unwrap());
    }

    #[test]
    fn to_exact_keeps_the_sign() {
        let m = Money::new(PostedMinor::new(-1), CurrencyCode::Usd);
        assert_eq!(m.to_exact().unwrap(), Exact::new(-1, 100).unwrap());
    }

    #[test]
    fn to_exact_survives_the_most_extreme_posted_amount() {
        // i64::MIN = -2^63; the XAU minor unit is 10^-4.
        // In reduced form, -2^63 / 10^4 = -576460752303423488/625 because
        // gcd(2^63, 10^4) = 2^4 = 16. The denominator fits in i128 and the
        // numerator is an i64 value, so Exact::new cannot fail here.
        let m = Money::new(PostedMinor::new(i64::MIN), CurrencyCode::Xau);
        let e = m.to_exact().unwrap();
        assert_eq!(e.numerator(), -576_460_752_303_423_488);
        assert_eq!(e.denominator(), 625);
    }
    #[test]
    fn sum_quantities_accumulates_every_quantity() {
        let quantities = [Quantity(dec("1.25")), Quantity(dec("2.75"))];
        assert_eq!(sum_quantities(&quantities).unwrap(), Quantity(dec("4")));
    }

    #[test]
    fn sum_quantities_refuses_decimal_overflow() {
        let quantities = [
            Quantity(Dec::new(Decimal::MAX)),
            Quantity(Dec::new(Decimal::MAX)),
        ];
        assert_eq!(sum_quantities(&quantities), Err(NumericError::Overflow));
    }

    #[test]
    fn currency_nominal_quantity_requires_exact_posted_amount() {
        let nominal = CalcMoney::new(dec("0.025"), CurrencyCode::Usd);
        assert_eq!(
            currency_amount_from_nominal(nominal, Quantity(dec("4"))).unwrap(),
            Money::new(PostedMinor::new(10), CurrencyCode::Usd)
        );
        assert_eq!(
            currency_amount_from_nominal(nominal, Quantity(dec("1"))),
            Err(ReturnedPrincipalError::Inexact)
        );
    }

    #[test]
    fn gross_for_fill_multiplies_before_rounding() {
        let price = CalcMoney::new(dec("12.3456"), CurrencyCode::Rub);
        let gross = gross_for_fill(price, Quantity(dec("10"))).unwrap();
        assert_eq!(gross, CalcMoney::new(dec("123.456"), CurrencyCode::Rub));
    }

    #[test]
    fn gross_for_fill_refuses_decimal_overflow() {
        let price = CalcMoney::new(dec("79228162514264337593543950335"), CurrencyCode::Rub);
        assert_eq!(
            gross_for_fill(price, Quantity(dec("2"))),
            Err(MoneyError::Numeric(NumericError::Overflow))
        );
    }
}
