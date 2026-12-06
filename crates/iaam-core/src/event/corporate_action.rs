//! Corporate actions — a typed family (§4.7).
//!
//! A single universal `corporate_action` with a bag of optional fields
//! would become impossible-to-validate JSON: such a bag has no invariant that
//! distinguishes amortization from replacement. Here every variant has
//! its own fields, and the family `match` is exhaustive — a new variant must
//! break the build everywhere it is not handled (§15.1).

use serde::{Deserialize, Serialize};
use time::Date;

use crate::ids::{CustodyId, InstrumentId, SourceId};
use crate::money::{Money, PerUnitAmount, Quantity, ReturnedPrincipal};
use crate::numeric::decimal::Dec;

/// The public MOEX ISS split register, independent of any broker access.
pub const MOEX_ISS_SPLIT_SOURCE: SourceId =
    SourceId(uuid::uuid!("90c78a2f-a361-5a38-8f5d-fb630a6627e3"));

/// Official notices joining SECID and ISIN on the effective split day.
/// A current description or continuous listing cannot prove that join.
pub const MOEX_SPLIT_NOTICES: &[(&str, Date, &str, &str)] = &[
    (
        "PLZL",
        time::macros::date!(2025 - 03 - 27),
        "RU000A0JNAA8",
        "https://www.moex.com/n88888",
    ),
    (
        "T",
        time::macros::date!(2026 - 04 - 17),
        "RU000A107UL4",
        "https://www.moex.com/n99355",
    ),
];

/// Dated evidence tying the exchange code to a particular issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitIdentity {
    pub secid: String,
    pub isin: String,
    pub reference: String,
}

impl SplitIdentity {
    #[must_use]
    pub fn catalogue_reference(secid: &str, day: Date) -> String {
        format!("dated MOEX catalogue alias: {secid} on {day}")
    }

    #[must_use]
    pub fn row_key(&self, day: Date) -> String {
        format!("{}:{day}", self.secid)
    }

    #[must_use]
    pub fn idempotency_key(&self, account: crate::ids::AccountId, day: Date) -> String {
        format!("moex-iss-split:{}:{}", account.inner(), self.row_key(day))
    }
}

/// A positive non-identity ratio, stored in lowest terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitRatio {
    before: u32,
    after: u32,
}

impl SplitRatio {
    #[must_use]
    pub fn new(before: u32, after: u32) -> Option<Self> {
        if before == 0 || after == 0 || before == after {
            return None;
        }
        let factor = u32::try_from(gcd(u128::from(before), u128::from(after))).ok()?;
        Some(Self {
            before: before / factor,
            after: after / factor,
        })
    }

    #[must_use]
    pub const fn before(self) -> u32 {
        self.before
    }

    #[must_use]
    pub const fn after(self) -> u32 {
        self.after
    }

    /// Rescale without rounding. After cancellation, the denominator must
    /// contain only factors of two and five for a finite decimal expansion.
    #[must_use]
    pub fn apply(self, quantity: Quantity) -> Option<Quantity> {
        if Self::new(self.before, self.after) != Some(self) {
            return None;
        }
        let value = quantity.0.inner().normalize();
        let mut coefficient = value.mantissa().unsigned_abs() * u128::from(self.after);
        let mut denominator = u128::from(self.before);
        let common = gcd(coefficient, denominator);
        coefficient /= common;
        denominator /= common;
        let mut scale = value.scale();
        while denominator != 1 {
            let factor = gcd(10, denominator);
            if factor == 1 {
                return None;
            }
            coefficient = coefficient.checked_mul(10 / factor)?;
            denominator /= factor;
            scale += 1;
        }
        while scale > 0 && coefficient % 10 == 0 {
            coefficient /= 10;
            scale -= 1;
        }
        let coefficient = i128::try_from(coefficient).ok()?;
        let signed = if value.is_sign_negative() {
            -coefficient
        } else {
            coefficient
        };
        let exact = rust_decimal::Decimal::try_from_i128_with_scale(signed, scale).ok()?;
        Some(Quantity(Dec::new(exact)))
    }
}

fn gcd(mut left: u128, mut right: u128) -> u128 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

/// Corporate action for a security.
///
/// An exhaustive `enum` without `#[non_exhaustive]` — for the same reason as
/// [`crate::event::kind::EventKind`]: adding a variant must
/// break the build wherever matching is incomplete (§15.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CorporateAction {
    /// Change the units of the same security without a cash or custody leg.
    Split {
        instrument: InstrumentId,
        effective_date: Date,
        ratio: SplitRatio,
        identity: Option<SplitIdentity>,
    },
    /// Amortization: outstanding face value decreases, cash is received,
    /// **the number of securities does not change** (§6.5).
    PartialRedemption {
        instrument: InstrumentId,
        /// Custody location is a fact about the payment, **not** a lot lookup key:
        /// `LotKey` intentionally does not distinguish between depositories
        /// (`projection/lots.rs`), and moving a security between them
        /// does not create a lot. `None` means the source did not assert it.
        custody: Option<CustodyId>,
        /// The quantity covered by the payment. The projection checks it,
        /// rather than scaling face value by it: a position mismatch —
        /// bad source data, not a reason to recalculate.
        quantity: Quantity,
        principal_returned_per_unit: PerUnitAmount,
        /// Cash compensation actually received by the holder.
        /// It may differ from the face value repaid — because of withheld
        /// tax, for example — and is therefore recorded separately.
        compensation: Money,
        effective_date: Date,
        record_date: Option<Date>,
        grounds: Option<String>,
        /// The portion of outstanding face value repaid by this event.
        ///
        /// Defaulting to `Unknown` is honest: an event recorded before this
        /// field existed really asserted nothing.
        #[serde(default)]
        basis_allocation: crate::event::allocation::BasisAllocation,
    },
    /// Final redemption: face value is repaid in full and the security
    /// is removed from the position.
    ///
    /// A separate variant rather than amortization to zero: zeroing the balance and
    /// leaving the quantity would mean retaining a position in redeemed
    /// securities, which does not exist.
    Redemption {
        instrument: InstrumentId,
        custody: Option<CustodyId>,
        quantity: Quantity,
        principal_returned_per_unit: ReturnedPrincipal,
        compensation: Money,
        effective_date: Date,
        record_date: Option<Date>,
        grounds: Option<String>,
    },
    /// Redemption of some units while the remaining position is retained.
    UnitRedemption {
        instrument: InstrumentId,
        custody: Option<CustodyId>,
        quantity: Quantity,
        principal_returned_per_unit: ReturnedPrincipal,
        compensation: Money,
        effective_date: Date,
        record_date: Option<Date>,
        grounds: Option<String>,
    },
    /// Replacement: a predecessor security is exchanged for a successor security.
    ///
    /// The fields are chosen so E5 can calculate the carryover of tax basis
    /// and holding period without guessing (§16.1). The carryover rule
    /// is stored in the fact itself: it cannot be inferred later — the terms
    /// of the replacement are set by the issuer's decision, not reference data.
    Conversion {
        predecessor: InstrumentId,
        successor: InstrumentId,
        custody: CustodyId,
        /// How many successor securities are received for one
        /// predecessor security.
        ratio: Dec,
        quantity_in: Quantity,
        quantity_out: Quantity,
        fractional: FractionalTreatment,
        /// Cash in lieu of fractions. Its tax-basis treatment —
        /// an E5 rule; part 1 only stores the compensation.
        compensation: Option<Money>,
        effective_date: Date,
        record_date: Option<Date>,
        grounds: Option<String>,
        basis_transfer: BasisTransferRule,
    },
}

impl CorporateAction {
    /// Variant name for diagnostics and guards. The same approach as
    /// in [`crate::event::kind::EventKind::discriminant`].
    #[must_use]
    pub const fn discriminant(&self) -> &'static str {
        match self {
            Self::PartialRedemption { .. } => "partial_redemption",
            Self::Redemption { .. } => "redemption",
            Self::UnitRedemption { .. } => "unit_redemption",
            Self::Conversion { .. } => "conversion",
            Self::Split { .. } => "split",
        }
    }

    /// The effective date is part of the fact's identity — consequently, it is required
    /// for every variant and available without inspecting the family.
    #[must_use]
    pub const fn effective_date(&self) -> Date {
        match self {
            Self::PartialRedemption { effective_date, .. }
            | Self::Redemption { effective_date, .. }
            | Self::UnitRedemption { effective_date, .. }
            | Self::Split { effective_date, .. }
            | Self::Conversion { effective_date, .. } => *effective_date,
        }
    }

    /// The record date. Optional for every variant: the source
    /// does not always provide it, and it cannot be invented — `None` means
    /// «not asserted», not «the same as the effective date».
    #[must_use]
    pub const fn record_date(&self) -> Option<Date> {
        match self {
            Self::PartialRedemption { record_date, .. }
            | Self::Redemption { record_date, .. }
            | Self::UnitRedemption { record_date, .. }
            | Self::Conversion { record_date, .. } => *record_date,
            Self::Split { .. } => None,
        }
    }
}

/// How the fractional part was handled during replacement.
///
/// A separate variant for «no fraction resulted»: `None` would mean «unknown»,
/// and those are different things (§4.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FractionalTreatment {
    /// The fraction was paid out in cash.
    CashCompensated,
    /// The fraction was rounded down without compensation.
    RoundedDown,
    /// No fraction resulted.
    NotApplicable,
}

/// The rule for carrying over tax basis and holding period during replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BasisTransferRule {
    /// Tax basis and holding period carry over to the successor in full.
    CarryOver,
    /// The replacement is treated as a sale and purchase: the holding period restarts.
    Restart,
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

    fn dec(text: &str) -> Dec {
        Dec::new(Decimal::from_str_exact(text).unwrap())
    }

    fn per_unit(text: &str) -> PerUnitAmount {
        PerUnitAmount::new(dec(text), CurrencyCode::Rub)
    }

    fn sample_partial_redemption() -> CorporateAction {
        CorporateAction::PartialRedemption {
            instrument: InstrumentId::new_random(),
            custody: Some(CustodyId::new_random()),
            quantity: Quantity(dec("100")),
            principal_returned_per_unit: per_unit("200.0000"),
            compensation: rub(2_000_000),
            effective_date: date!(2026 - 06 - 15),
            record_date: Some(date!(2026 - 06 - 13)),
            grounds: Some("решение эмитента №4".to_owned()),
            basis_allocation: crate::event::allocation::BasisAllocation::default(),
        }
    }

    fn sample_redemption() -> CorporateAction {
        CorporateAction::Redemption {
            instrument: InstrumentId::new_random(),
            custody: Some(CustodyId::new_random()),
            quantity: Quantity(dec("100")),
            principal_returned_per_unit: crate::money::ReturnedPrincipal::PerUnit(per_unit(
                "800.0000",
            )),
            compensation: rub(8_000_000),
            effective_date: date!(2026 - 12 - 15),
            record_date: None,
            grounds: None,
        }
    }

    fn sample_unit_redemption() -> CorporateAction {
        CorporateAction::UnitRedemption {
            instrument: InstrumentId::new_random(),
            custody: Some(CustodyId::new_random()),
            quantity: Quantity(dec("40")),
            principal_returned_per_unit: crate::money::ReturnedPrincipal::PerUnit(per_unit(
                "250.0000",
            )),
            compensation: rub(1_000_000),
            effective_date: date!(2026 - 10 - 01),
            record_date: None,
            grounds: None,
        }
    }

    fn sample_conversion() -> CorporateAction {
        CorporateAction::Conversion {
            predecessor: InstrumentId::new_random(),
            successor: InstrumentId::new_random(),
            custody: CustodyId::new_random(),
            ratio: dec("1.5"),
            quantity_in: Quantity(dec("100")),
            quantity_out: Quantity(dec("150")),
            fractional: FractionalTreatment::NotApplicable,
            compensation: None,
            effective_date: date!(2026 - 09 - 01),
            record_date: Some(date!(2026 - 08 - 30)),
            grounds: None,
            basis_transfer: BasisTransferRule::CarryOver,
        }
    }

    #[test]
    fn split_ratios_are_reduced_and_apply_exactly() {
        assert_eq!(SplitRatio::new(1, 10), SplitRatio::new(2, 20));
        assert_ne!(SplitRatio::new(1, 10), SplitRatio::new(1, 11));
        for (before, after) in [(0, 10), (10, 0), (20, 20)] {
            assert_eq!(SplitRatio::new(before, after), None);
        }
        let consolidate = SplitRatio::new(5000, 1).unwrap();
        assert_eq!(
            consolidate.apply(Quantity(dec("5001"))),
            Some(Quantity(dec("1.0002")))
        );
        assert_eq!(
            consolidate.apply(Quantity(dec("2500"))),
            Some(Quantity(dec("0.5")))
        );
        let thirds = SplitRatio::new(3, 1).unwrap();
        assert_eq!(thirds.apply(Quantity(dec("4"))), None);
        assert_eq!(thirds.apply(Quantity(dec("-3"))), Some(Quantity(dec("-1"))));
        let forward = SplitRatio::new(1, 10).unwrap();
        assert_eq!(
            forward.apply(Quantity(Dec::new(rust_decimal::Decimal::MAX))),
            None
        );
    }

    #[test]
    fn every_corporate_action_survives_a_json_round_trip() {
        for action in [
            sample_partial_redemption(),
            sample_redemption(),
            sample_unit_redemption(),
            sample_conversion(),
        ] {
            let text = serde_json::to_string(&action).unwrap();
            assert_eq!(
                serde_json::from_str::<CorporateAction>(&text).unwrap(),
                action
            );
        }
    }

    #[test]
    fn every_corporate_action_names_itself() {
        assert_eq!(
            sample_partial_redemption().discriminant(),
            "partial_redemption"
        );
        assert_eq!(sample_redemption().discriminant(), "redemption");
        assert_eq!(sample_unit_redemption().discriminant(), "unit_redemption");
        assert_eq!(sample_conversion().discriminant(), "conversion");
    }

    #[test]
    fn the_effective_date_of_every_action_is_reachable_without_a_match() {
        // The effective date is part of the fact's identity — consequently, every
        // variant has one: the projection must obtain it without inspecting
        // the family anew on every call.
        assert_eq!(
            sample_partial_redemption().effective_date(),
            date!(2026 - 06 - 15)
        );
        assert_eq!(sample_redemption().effective_date(), date!(2026 - 12 - 15));
        assert_eq!(
            sample_unit_redemption().effective_date(),
            date!(2026 - 10 - 01)
        );
        assert_eq!(sample_conversion().effective_date(), date!(2026 - 09 - 01));
    }

    #[test]
    fn record_date_remains_available_for_entitlement_check() {
        let action = sample_conversion();
        let record_date = action
            .record_date()
            .expect("a known record date must be available");

        assert!(
            record_date < action.effective_date(),
            "record date must precede the effective date"
        );
    }

    #[test]
    fn a_fractional_treatment_survives_a_json_round_trip() {
        for treatment in [
            FractionalTreatment::CashCompensated,
            FractionalTreatment::RoundedDown,
            FractionalTreatment::NotApplicable,
        ] {
            let text = serde_json::to_string(&treatment).unwrap();
            assert_eq!(
                serde_json::from_str::<FractionalTreatment>(&text).unwrap(),
                treatment
            );
        }
    }

    #[test]
    fn a_basis_transfer_rule_survives_a_json_round_trip() {
        for rule in [BasisTransferRule::CarryOver, BasisTransferRule::Restart] {
            let text = serde_json::to_string(&rule).unwrap();
            assert_eq!(
                serde_json::from_str::<BasisTransferRule>(&text).unwrap(),
                rule
            );
        }
    }
}
