//! Cash balances and positions (§3.1).
//!
//! Calculated **by event legs**, uniformly for all types. Lots
//! (`super::lots`) are calculated by event type and disposal rule. Two
//! independent paths to the same quantity are what make the invariant
//! “the sum of lots equals the position” a check rather than a tautology (§15.4).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::Date;

use crate::event::Event;
use crate::event::corporate_action::{CorporateAction, SplitRatio};
use crate::event::kind::EventKind;
use crate::event::leg::LegKind;
use crate::ids::{AccountId, EventId, InstrumentId, SourceId};
use crate::instrument::InstrumentKind;
use crate::money::{CurrencyCode, Money, PostedMinor, Quantity};
use crate::numeric::NumericError;

/// A position is defined by a pair: account and instrument.
///
/// An account already says which broker and which account there. A place of
/// custody adds nothing to that identity — the owner keeps positions at the
/// level of the broker and of the account, not below it, and that is a
/// settled product question, not an engineering preference. Custody stays
/// elsewhere, as description (`Leg.custody` and the like); it is not part of
/// this key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PositionKey {
    pub account: AccountId,
    pub instrument: InstrumentId,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BalanceError {
    #[error("cash balance overflow for account {account:?} in {currency:?}")]
    CashOverflow {
        account: AccountId,
        currency: CurrencyCode,
    },
    #[error("event leg {event:?} carries a quantity without an instrument")]
    QuantityWithoutInstrument { event: EventId },
    #[error("split quantity is not exactly representable for {key:?} at {event:?}")]
    SplitNotRepresentable { key: PositionKey, event: EventId },
    #[error(transparent)]
    Numeric(#[from] NumericError),
}

/// Why an account's cash balance in a currency could not be projected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CashFailure {
    /// A bond trade did not report accrued coupon interest, so substituting zero
    /// would invent a cash movement.
    AccruedInterestUnknown,
}

impl CashFailure {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::AccruedInterestUnknown => "accrued_interest_unknown",
        }
    }
}

/// First event that prevented reconstructing an account's cash in a currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnprojectedCash {
    pub account: AccountId,
    pub currency: CurrencyCode,
    pub event: EventId,
    pub instrument: InstrumentId,
    pub reason: CashFailure,
}

/// Returns the bond instrument when a non-authoritative trade omits accrued
/// interest for a confirmed bond.
///
/// Authoritative broker-payment trades (for example `tinkoff-api/*`) already
/// include accrued coupon interest in the settled cash leg, so an absent
/// `accrued_interest` field stays `None` without poisoning cash projection.
/// Instruments whose kind is absent or not `InstrumentKind::Bond` also return
/// `None` so shares and untyped instruments are never refused.
#[must_use]
pub fn unprojected_bond_accrued_interest(
    event: &Event,
    instrument_kinds: &BTreeMap<InstrumentId, InstrumentKind>,
) -> Option<InstrumentId> {
    if event
        .provenance
        .parser_version()
        .has_authoritative_trade_payment()
    {
        return None;
    }
    let EventKind::Trade {
        instrument,
        accrued_interest: None,
        ..
    } = event.kind
    else {
        return None;
    };
    (instrument_kinds.get(&instrument) == Some(&InstrumentKind::Bond)).then_some(instrument)
}

/// Cash and securities balances.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Balances {
    cash: BTreeMap<(AccountId, CurrencyCode), PostedMinor>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unprojected_cash: BTreeMap<(AccountId, CurrencyCode), UnprojectedCash>,
    positions: BTreeMap<PositionKey, Quantity>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    split_boundaries: BTreeMap<PositionKey, (Date, SourceId)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    instrument_boundaries: BTreeMap<InstrumentId, BTreeMap<Date, Option<SplitRatio>>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    position_split_history: BTreeMap<PositionKey, BTreeMap<Date, Option<SplitRatio>>>,
    /// Earliest day this account's holding of the security was touched.
    ///
    /// Read by [`Self::position_has_current_units`]: an account whose first
    /// movement is on or after a boundary never held the pre-boundary units,
    /// so it needs no split of its own to be in the units the boundary
    /// produced.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    first_movement: BTreeMap<PositionKey, Date>,
}

impl Balances {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies a single event without instrument-kind context.
    pub fn apply(&mut self, event: &Event) -> Result<(), BalanceError> {
        self.apply_cash(event)?;
        self.apply_positions(event, |_| false)
    }

    /// Applies a single event with known instrument kinds so bond trades with
    /// absent accrued interest mark their `(account, currency)` cash unprojected.
    pub fn apply_with_kinds(
        &mut self,
        event: &Event,
        instrument_kinds: &BTreeMap<InstrumentId, InstrumentKind>,
    ) -> Result<(), BalanceError> {
        self.apply_cash_with_kinds(event, instrument_kinds)?;
        self.apply_positions(event, |_| false)
    }

    pub(crate) fn apply_cash(&mut self, event: &Event) -> Result<(), BalanceError> {
        self.apply_cash_with_kinds(event, &BTreeMap::new())
    }

    pub(crate) fn apply_cash_with_kinds(
        &mut self,
        event: &Event,
        instrument_kinds: &BTreeMap<InstrumentId, InstrumentKind>,
    ) -> Result<(), BalanceError> {
        let missing_bond_accrued = unprojected_bond_accrued_interest(event, instrument_kinds);
        for leg in &event.legs {
            if let Some(money) = leg.cash_effect() {
                let key = (leg.account, money.currency());
                if leg.kind == LegKind::Cash
                    && let Some(instrument) = missing_bond_accrued
                {
                    self.cash.remove(&key);
                    self.unprojected_cash.entry(key).or_insert(UnprojectedCash {
                        account: leg.account,
                        currency: money.currency(),
                        event: event.id,
                        instrument,
                        reason: CashFailure::AccruedInterestUnknown,
                    });
                    continue;
                }
                if self.unprojected_cash.contains_key(&key) {
                    continue;
                }
                let slot = self.cash.entry(key).or_insert_with(|| PostedMinor::new(0));
                *slot = slot
                    .checked_add(money.amount())
                    .ok_or(BalanceError::CashOverflow {
                        account: leg.account,
                        currency: money.currency(),
                    })?;
            }
        }
        Ok(())
    }

    pub(crate) fn apply_positions(
        &mut self,
        event: &Event,
        excluded: impl Fn(PositionKey) -> bool,
    ) -> Result<(), BalanceError> {
        if let EventKind::CorporateAction {
            action:
                CorporateAction::Split {
                    instrument,
                    effective_date,
                    ratio,
                    ..
                },
        } = event.kind
        {
            let key = PositionKey {
                account: event.account,
                instrument,
            };
            self.observe_split(key, effective_date, event.provenance.source(), Some(ratio));
            if !excluded(key)
                && let Some(quantity) = self.position(&key)
            {
                let scaled = ratio
                    .apply(quantity)
                    .ok_or(BalanceError::SplitNotRepresentable {
                        key,
                        event: event.id,
                    })?;
                self.positions.insert(key, scaled);
            }
        }
        for leg in &event.legs {
            if let Some(quantity) = leg.quantity {
                let instrument = leg
                    .instrument
                    .ok_or(BalanceError::QuantityWithoutInstrument { event: event.id })?;
                let key = PositionKey {
                    account: leg.account,
                    instrument,
                };
                if !excluded(key) {
                    let slot = self.positions.entry(key).or_insert_with(Quantity::zero);
                    *slot = Quantity(slot.0.checked_add(quantity.0)?);
                    // The day the holding's units changed. Settlement is a
                    // different axis and may cross the boundary on its own: a
                    // trade before the split settled after it is still a
                    // pre-boundary holding. The earlier of the quantity day and
                    // the trade date is the conservative reading of both.
                    let quantity_day = crate::event::quantity::day(event);
                    let trade_day = event.dates.trade.map_or(quantity_day, |trade| trade.0);
                    self.note_movement(key, quantity_day.min(trade_day));
                }
            }
        }
        Ok(())
    }

    pub(super) fn observe_split(
        &mut self,
        key: PositionKey,
        effective_date: Date,
        source: SourceId,
        ratio: Option<SplitRatio>,
    ) {
        self.split_boundaries.insert(key, (effective_date, source));
        self.position_split_history
            .entry(key)
            .or_default()
            .insert(effective_date, ratio);
        // A split is itself a movement of the holding: it says the account
        // held units before the boundary and that they were converted.
        self.note_movement(key, effective_date);
        self.instrument_boundaries
            .entry(key.instrument)
            .or_default()
            .entry(effective_date)
            .and_modify(|known| {
                if *known != ratio {
                    *known = None;
                }
            })
            .or_insert(ratio);
    }

    fn note_movement(&mut self, key: PositionKey, day: Date) {
        self.first_movement
            .entry(key)
            .and_modify(|first| *first = (*first).min(day))
            .or_insert(day);
    }

    pub(super) fn exclude_position(&mut self, key: PositionKey) {
        self.positions.remove(&key);
    }

    pub(super) fn split_quantity_is_exact(&self, key: &PositionKey, ratio: SplitRatio) -> bool {
        self.position(key)
            .is_none_or(|quantity| ratio.apply(quantity).is_some())
    }

    /// Latest recorded unit boundary for this account and security.
    #[must_use]
    pub fn split_boundary(&self, key: &PositionKey) -> Option<Date> {
        self.position_boundary(key).map(|(day, _)| day)
    }

    pub(super) fn position_boundary(&self, key: &PositionKey) -> Option<(Date, SourceId)> {
        self.split_boundaries.get(key).copied()
    }

    /// Latest recorded unit boundary for this security across accounts.
    #[must_use]
    pub fn latest_split_boundary(&self, instrument: InstrumentId) -> Option<Date> {
        self.instrument_boundaries
            .get(&instrument)
            .and_then(|history| history.last_key_value().map(|(day, _)| *day))
    }

    /// Whether the account holds the units the instrument's latest boundary
    /// produced.
    ///
    /// The question is about **units, not postings**. An account that recorded
    /// the same split boundaries and terms proves them directly. An account
    /// whose holding began after a boundary never held the units that
    /// boundary converted — a purchase the day after the split is already in
    /// the new units — so it needs no split of its own. What it must not do is
    /// aggregate those units with a holding that crossed the boundary
    /// unrecorded; that account's first movement predates the boundary, and
    /// the answer is `false`. A holding the journal never saw appear has no
    /// date to compare, so it is not proven either. Missing and contradictory
    /// terms remain `false`: an unknown ratio proves nothing.
    #[must_use]
    pub fn position_has_current_units(&self, key: &PositionKey) -> bool {
        let Some(history) = self.instrument_boundaries.get(&key.instrument) else {
            return true;
        };
        if !history.values().all(Option::is_some) {
            return false;
        }
        if self.position_split_history.get(key) == Some(history) {
            return true;
        }
        history.keys().all(|day| {
            self.first_movement
                .get(key)
                .is_some_and(|first| first > day)
        })
    }

    /// Account balance in the currency. `None` means “there were no movements”
    /// or the balance is unprojected (see [`Self::unprojected_cash_for`]),
    /// not “zero”: the distinction is visible in the data completeness report (§10.7).
    #[must_use]
    pub fn cash(&self, account: AccountId, currency: CurrencyCode) -> Option<Money> {
        if self.unprojected_cash.contains_key(&(account, currency)) {
            return None;
        }
        self.cash
            .get(&(account, currency))
            .map(|amount| Money::new(*amount, currency))
    }

    pub fn iter_cash(&self) -> impl Iterator<Item = (AccountId, Money)> {
        self.cash
            .iter()
            .filter(|(key, _)| !self.unprojected_cash.contains_key(*key))
            .map(|((account, currency), amount)| (*account, Money::new(*amount, *currency)))
    }

    /// Account-and-currency cash pairs whose balance could not be reconstructed.
    pub fn unprojected_cash(&self) -> impl Iterator<Item = &UnprojectedCash> {
        self.unprojected_cash.values()
    }

    /// First failure preventing cash reconstruction for an account and currency.
    #[must_use]
    pub fn unprojected_cash_for(
        &self,
        account: AccountId,
        currency: CurrencyCode,
    ) -> Option<&UnprojectedCash> {
        self.unprojected_cash.get(&(account, currency))
    }

    /// Whether cash for an account and currency is excluded from trusted balances.
    #[must_use]
    pub fn is_cash_unprojected(&self, account: AccountId, currency: CurrencyCode) -> bool {
        self.unprojected_cash.contains_key(&(account, currency))
    }

    /// The quantity held under one key, account and instrument.
    ///
    /// A single lookup and not a sum: since custody left the key, there is at
    /// most one entry per account and instrument, so summing across custody
    /// (what this method used to do, under the name `quantity_of`) and
    /// looking the position up directly are the same operation. Two names for
    /// one answer is worse than one, so only one remains.
    #[must_use]
    pub fn position(&self, key: &PositionKey) -> Option<Quantity> {
        self.positions.get(key).copied()
    }

    pub fn iter_positions(&self) -> impl Iterator<Item = (&PositionKey, Quantity)> {
        self.positions.iter().map(|(key, qty)| (key, *qty))
    }

    /// Accounts with a negative cash balance (§15.9).
    /// At stage 1 this is not an error: a negative margin balance is a liability
    /// that must be included in NAV rather than disappear.
    pub fn negative_cash(&self) -> impl Iterator<Item = (AccountId, Money)> {
        self.iter_cash()
            .filter(|(_, money)| money.amount().raw() < 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dates::{CashPostedDate, EffectiveOrder, EventDates};
    use crate::event::kind::EventKind;
    use crate::event::leg::Leg;
    use crate::event::provenance::{ParserVersion, Provenance, RawHash};
    use crate::event::{Confidence, Event, Relation};
    use crate::ids::{CustodyId, EventId, OwnerId, SourceId};
    use crate::money::PostedMinor;
    use time::macros::date;

    fn rub(minor: i64) -> Money {
        Money::new(PostedMinor::new(minor), CurrencyCode::Rub)
    }

    fn cash_event(account: AccountId, amount: Money) -> Event {
        Event {
            id: EventId::new_random(),
            owner: OwnerId::new_random(),
            account,
            kind: EventKind::CashIn { amount },
            dates: EventDates::for_cash(CashPostedDate(date!(2026 - 01 - 10))),
            order: EffectiveOrder::new(date!(2026 - 01 - 10), 1),
            legs: vec![Leg::cash(account, amount)],
            provenance: Provenance::new(
                SourceId::new_random(),
                RawHash::parse(&"c".repeat(64)).unwrap(),
                ParserVersion("test/1".into()),
            ),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: None,
        }
    }

    #[test]
    fn cash_legs_accumulate_per_account_and_currency() {
        let account = AccountId::new_random();
        let mut balances = Balances::new();
        balances.apply(&cash_event(account, rub(10_000))).unwrap();
        balances.apply(&cash_event(account, rub(2_500))).unwrap();
        assert_eq!(balances.cash(account, CurrencyCode::Rub), Some(rub(12_500)));
    }

    #[test]
    fn an_account_without_movements_is_not_a_zero_balance() {
        // The distinction between “there were no movements” and “the balance is zero” is visible
        // in the data completeness report (§10.7), so it is represented in the type.
        let balances = Balances::new();
        assert_eq!(
            balances.cash(AccountId::new_random(), CurrencyCode::Rub),
            None
        );
    }

    #[test]
    fn negative_cash_is_reported_not_hidden() {
        let account = AccountId::new_random();
        let mut balances = Balances::new();
        balances.apply(&cash_event(account, rub(-5_000))).unwrap();
        let negative: Vec<_> = balances.negative_cash().collect();
        assert_eq!(negative, vec![(account, rub(-5_000))]);
    }

    #[test]
    fn two_trades_with_different_custody_are_one_position() {
        // The owner keeps positions at the level of the broker and of the
        // account, not below it: custody is not part of the key, so two legs
        // for the same account and instrument land in one row regardless of
        // which depository each named.
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let mut balances = Balances::new();
        for _ in 0..2 {
            let custody = CustodyId::new_random();
            let mut event = cash_event(account, rub(1));
            event.legs = vec![Leg::security(
                account,
                custody,
                instrument,
                Quantity(crate::numeric::decimal::Dec::new(10.into())),
            )];
            balances.apply(&event).unwrap();
        }
        let key = PositionKey {
            account,
            instrument,
        };
        assert_eq!(
            balances.position(&key),
            Some(Quantity(crate::numeric::decimal::Dec::new(20.into())))
        );
        assert_eq!(balances.iter_positions().count(), 1);
    }

    #[test]
    fn a_position_is_addressed_by_neither_a_foreign_account_nor_a_foreign_instrument() {
        // Both halves of the key must apply: without either of them, a
        // lookup would silently return an unrelated position.
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let other_account = AccountId::new_random();
        let other_instrument = InstrumentId::new_random();

        let mut balances = Balances::new();
        let mut put = |acct: AccountId, inst: InstrumentId, qty: i64| {
            let mut event = cash_event(acct, rub(1));
            event.legs = vec![Leg::security(
                acct,
                CustodyId::new_random(),
                inst,
                Quantity(crate::numeric::decimal::Dec::new(qty.into())),
            )];
            balances.apply(&event).unwrap();
        };
        put(account, instrument, 3);
        put(account, other_instrument, 40);
        put(other_account, instrument, 500);

        assert_eq!(
            balances.position(&PositionKey {
                account,
                instrument
            }),
            Some(Quantity(crate::numeric::decimal::Dec::new(3.into())))
        );
    }

    #[test]
    fn a_quantity_leg_without_an_instrument_is_an_error() {
        let account = AccountId::new_random();
        let mut event = cash_event(account, rub(1));
        event.legs = vec![Leg {
            kind: crate::event::leg::LegKind::SecurityQuantity,
            account,
            custody: None,
            instrument: None,
            money: None,
            quantity: Some(Quantity::zero()),
        }];
        let mut balances = Balances::new();
        assert!(matches!(
            balances.apply(&event),
            Err(BalanceError::QuantityWithoutInstrument { .. })
        ));
    }

    #[test]
    fn a_position_recorded_with_no_custody_is_still_a_position() {
        // A position an API sync produced can carry no custody at all: the
        // key no longer needs one to exist.
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let mut balances = Balances::new();
        let mut event = cash_event(account, rub(1));
        event.legs = vec![Leg {
            kind: crate::event::leg::LegKind::SecurityQuantity,
            account,
            custody: None,
            instrument: Some(instrument),
            money: None,
            quantity: Some(Quantity(crate::numeric::decimal::Dec::new(7.into()))),
        }];
        balances.apply(&event).unwrap();

        let key = PositionKey {
            account,
            instrument,
        };
        assert_eq!(
            balances.position(&key),
            Some(Quantity(crate::numeric::decimal::Dec::new(7.into())))
        );
        assert_eq!(balances.iter_positions().count(), 1);
    }

    #[test]
    fn a_zero_balance_is_not_a_negative_one() {
        // Boundary: zero is not a liability and must not be included
        // in the data quality block.
        let account = AccountId::new_random();
        let mut balances = Balances::new();
        balances.apply(&cash_event(account, rub(5_000))).unwrap();
        balances.apply(&cash_event(account, rub(-5_000))).unwrap();
        assert_eq!(balances.cash(account, CurrencyCode::Rub), Some(rub(0)));
        assert_eq!(balances.negative_cash().count(), 0);
    }

    fn trade_event(
        account: AccountId,
        instrument: InstrumentId,
        accrued_interest: Option<Money>,
    ) -> Event {
        let gross = rub(10_000);
        let settlement = rub(10_000 + accrued_interest.map_or(0, |value| value.amount().raw()));
        crate::event::test_support::event_with(
            account,
            date!(2025 - 01 - 01),
            1,
            EventKind::Trade {
                side: crate::event::kind::TradeSide::Buy,
                instrument,
                quantity: Quantity(crate::numeric::decimal::Dec::new(1.into())),
                gross,
                fee: None,
                basis_fee: None,
                basis_fee_exact: None,
                accrued_interest,
            },
            vec![
                Leg::cash(account, rub(-settlement.amount().raw())),
                Leg {
                    kind: LegKind::SecurityQuantity,
                    account,
                    custody: None,
                    instrument: Some(instrument),
                    money: None,
                    quantity: Some(Quantity(crate::numeric::decimal::Dec::new(1.into()))),
                },
            ],
        )
    }

    #[test]
    fn bond_trade_without_accrued_interest_marks_only_its_account_currency_unprojected() {
        let affected = AccountId::new_random();
        let unaffected = AccountId::new_random();
        let bond = InstrumentId::new_random();
        let share = InstrumentId::new_random();
        let untyped = InstrumentId::new_random();
        let kinds = BTreeMap::from([(bond, InstrumentKind::Bond), (share, InstrumentKind::Share)]);
        let usd = Money::new(PostedMinor::new(500), CurrencyCode::Usd);
        let first_bad = trade_event(affected, bond, None);
        let second_bad = trade_event(affected, bond, None);

        let mut balances = Balances::new();
        balances
            .apply_with_kinds(&cash_event(affected, rub(50_000)), &kinds)
            .unwrap();
        balances
            .apply_with_kinds(&cash_event(affected, usd), &kinds)
            .unwrap();
        balances
            .apply_with_kinds(&cash_event(unaffected, rub(7_000)), &kinds)
            .unwrap();
        balances.apply_with_kinds(&first_bad, &kinds).unwrap();
        balances.apply_with_kinds(&second_bad, &kinds).unwrap();
        // Later cash movements on the poisoned pair stay excluded.
        balances
            .apply_with_kinds(&cash_event(affected, rub(1_000)), &kinds)
            .unwrap();
        // Shares and untyped instruments without accrued interest stay trusted.
        balances
            .apply_with_kinds(&trade_event(unaffected, share, None), &kinds)
            .unwrap();
        balances
            .apply_with_kinds(&trade_event(unaffected, untyped, None), &kinds)
            .unwrap();
        // Explicit zero accrued interest on a bond stays trusted.
        let bond_zero = AccountId::new_random();
        balances
            .apply_with_kinds(&cash_event(bond_zero, rub(20_000)), &kinds)
            .unwrap();
        balances
            .apply_with_kinds(&trade_event(bond_zero, bond, Some(rub(0))), &kinds)
            .unwrap();

        assert_eq!(balances.cash(affected, CurrencyCode::Rub), None);
        assert!(balances.is_cash_unprojected(affected, CurrencyCode::Rub));
        let failure = balances
            .unprojected_cash_for(affected, CurrencyCode::Rub)
            .expect("unprojected cash entry");
        assert_eq!(failure.event, first_bad.id);
        assert_eq!(failure.instrument, bond);
        assert_eq!(failure.reason, CashFailure::AccruedInterestUnknown);
        assert_eq!(balances.unprojected_cash().count(), 1);
        assert!(
            !balances.iter_cash().any(
                |(account, money)| account == affected && money.currency() == CurrencyCode::Rub
            )
        );
        assert!(
            !balances.negative_cash().any(
                |(account, money)| account == affected && money.currency() == CurrencyCode::Rub
            )
        );
        assert_eq!(balances.cash(affected, CurrencyCode::Usd), Some(usd));
        assert_eq!(
            balances.cash(unaffected, CurrencyCode::Rub),
            Some(rub(-13_000))
        );
        assert_eq!(
            balances.cash(bond_zero, CurrencyCode::Rub),
            Some(rub(10_000))
        );
    }

    #[test]
    fn authoritative_tinkoff_bond_trade_keeps_cash_projected_without_substituting_zero() {
        let bond = InstrumentId::new_random();
        let kinds = BTreeMap::from([(bond, InstrumentKind::Bond)]);

        // Versions >= /8 allocate broker `payment` directly into cash legs.
        for version in ["tinkoff-api/8", "tinkoff-api/14"] {
            let account = AccountId::new_random();
            let mut trade = trade_event(account, bond, None);
            trade.provenance = Provenance::new(
                SourceId::new_random(),
                RawHash::parse(&"d".repeat(64)).unwrap(),
                ParserVersion(version.into()),
            );
            assert!(matches!(
                trade.kind,
                EventKind::Trade {
                    accrued_interest: None,
                    ..
                }
            ));

            let mut balances = Balances::new();
            balances
                .apply_with_kinds(&cash_event(account, rub(50_000)), &kinds)
                .unwrap();
            balances.apply_with_kinds(&trade, &kinds).unwrap();

            assert!(
                !balances.is_cash_unprojected(account, CurrencyCode::Rub),
                "{version} must stay projected"
            );
            assert_eq!(balances.unprojected_cash().count(), 0, "{version}");
            assert_eq!(
                balances.cash(account, CurrencyCode::Rub),
                Some(rub(40_000)),
                "{version}"
            );
        }

        // Earlier versions (<= /7) and non-numeric/empty suffixes stay refused.
        for version in [
            "tinkoff-api/0",
            "tinkoff-api/7",
            "tinkoff-api/",
            "tinkoff-api/+8",
            "tinkoff-api/abc",
            "tinkoff-api/8-beta",
            "tinkoff-api/test",
            "finam-api/3",
        ] {
            let account = AccountId::new_random();
            let mut trade = trade_event(account, bond, None);
            trade.provenance = Provenance::new(
                SourceId::new_random(),
                RawHash::parse(&"e".repeat(64)).unwrap(),
                ParserVersion(version.into()),
            );

            let mut balances = Balances::new();
            balances
                .apply_with_kinds(&cash_event(account, rub(50_000)), &kinds)
                .unwrap();
            balances.apply_with_kinds(&trade, &kinds).unwrap();

            assert!(
                balances.is_cash_unprojected(account, CurrencyCode::Rub),
                "{version} must stay unprojected"
            );
            assert_eq!(
                balances
                    .unprojected_cash_for(account, CurrencyCode::Rub)
                    .map(|failure| failure.reason),
                Some(CashFailure::AccruedInterestUnknown),
                "{version}"
            );
            assert_eq!(balances.cash(account, CurrencyCode::Rub), None, "{version}");
        }
    }
}
