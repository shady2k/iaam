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
use crate::ids::{AccountId, EventId, InstrumentId, SourceId};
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

/// Cash and securities balances.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Balances {
    cash: BTreeMap<(AccountId, CurrencyCode), PostedMinor>,
    positions: BTreeMap<PositionKey, Quantity>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    split_boundaries: BTreeMap<PositionKey, (Date, SourceId)>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    instrument_boundaries: BTreeMap<InstrumentId, BTreeMap<Date, Option<SplitRatio>>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    position_split_history: BTreeMap<PositionKey, BTreeMap<Date, Option<SplitRatio>>>,
}

impl Balances {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies a single event. The body is extracted from the projection loop
    /// so that the leg traversal order is visible and verifiable.
    pub fn apply(&mut self, event: &Event) -> Result<(), BalanceError> {
        self.apply_cash(event)?;
        self.apply_positions(event, |_| false)
    }

    pub(crate) fn apply_cash(&mut self, event: &Event) -> Result<(), BalanceError> {
        for leg in &event.legs {
            if let Some(money) = leg.cash_effect() {
                let slot = self
                    .cash
                    .entry((leg.account, money.currency()))
                    .or_insert_with(|| PostedMinor::new(0));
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

    /// Whether the account proves the same split boundaries and exact terms as
    /// the instrument. Missing and contradictory evidence are not equivalence.
    #[must_use]
    pub fn position_has_current_units(&self, key: &PositionKey) -> bool {
        self.instrument_boundaries
            .get(&key.instrument)
            .is_none_or(|history| {
                history.values().all(Option::is_some)
                    && self.position_split_history.get(key) == Some(history)
            })
    }

    /// Account balance in the currency. `None` means “there were no movements”,
    /// not “zero”: the distinction is visible in the data completeness report (§10.7).
    #[must_use]
    pub fn cash(&self, account: AccountId, currency: CurrencyCode) -> Option<Money> {
        self.cash
            .get(&(account, currency))
            .map(|amount| Money::new(*amount, currency))
    }

    pub fn iter_cash(&self) -> impl Iterator<Item = (AccountId, Money)> {
        self.cash
            .iter()
            .map(|((account, currency), amount)| (*account, Money::new(*amount, *currency)))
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
}
