//! The same quantities, calculated from the journal (§10.3).
//!
//! This is the **second side** of the reconciliation. The first is what the source reported
//! ([`super::claim`]). The sides must be calculated independently: a shared
//! helper between them would turn the check into a tautology, and
//! a compensating parsing error would no longer be caught — exactly
//! why §10.3 introduces three levels of confidence, not two.
//!
//! Balances are taken from [`Balances`] — an already verified projection. This does not
//! compromise independence: `Balances` calculates from the journal, not from the
//! document's control section, and it shares no code with report parsing.
//!

use std::collections::BTreeMap;

use thiserror::Error;
use time::Date;

use super::anchor::{OpeningAnchor, OpeningAnchors};
use super::claim::{AssertionPeriod, BalancePoint, ControlClaim};
use crate::event::Event;
use crate::event::correction::CorrectionError;
use crate::event::kind::EventKind;
use crate::event::leg::LegKind;
use crate::event::quantity::{self, QuantityCut};
use crate::ids::{AccountId, EventId, InstrumentId};
use crate::instrument::InstrumentKind;
use crate::money::{CurrencyCode, PostedMinor, Quantity};
use crate::numeric::NumericError;
use crate::projection::balances::{
    BalanceError, Balances, CashFailure, PositionKey, unprojected_bond_accrued_interest,
};
use crate::projection::lots::PositionFailure;
use crate::projection::{ProjectionError, QuantityFold};
use crate::rules::{LotRuleVersion, RuleRegistry};

/// Account turnover over an interval.
///
/// Both sides are **absolute values**. `debit` is inflow, `credit` is outflow;
/// the parser establishes how they map to the columns of a specific report,
/// not this structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Turnover {
    pub debit: PostedMinor,
    pub credit: PostedMinor,
}

impl Default for Turnover {
    /// Zero turnover is written explicitly here rather than derived from
    /// `Default` for [`PostedMinor`]: the monetary type deliberately has no
    /// default, because using a zero placeholder instead of an unknown amount
    /// is exactly what §4.9 prohibits. For turnover, zero is meaningful:
    /// it means «there were no movements», and the accumulator starts from it
    /// only where the account is already known to exist.
    fn default() -> Self {
        Self {
            debit: PostedMinor::new(0),
            credit: PostedMinor::new(0),
        }
    }
}

/// The events that went into one fold, and the dates they span.
///
/// This exists because a discrepancy that states only asserted, observed and
/// their difference does not say what it compared, and an owner facing one had
/// to reconstruct the answer by summing the account's legs by hand
/// (`iaam-lg2t`). The system holds the fold; it can say how wide it was.
///
/// It carries a **count and a span, not the events themselves**. The identities
/// would be an unbounded list on every outcome — a balance folded over years of
/// history names every event of those years — and they are already answerable
/// for exactly this window from the operations listing. What cannot be
/// recovered without this is the window: which dates the figure covered, and
/// that it covered any events at all.
///
/// `first` and `last` are the dates actually folded, not the interval's
/// boundaries. A March closing balance folded from a journal that begins in
/// February spans February to March, and saying «March» would name a window the
/// figure does not come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FoldSpan {
    /// How many of the account's events were folded in.
    pub events: u64,
    /// The effective date of the earliest one; `None` when none was folded.
    pub first: Option<Date>,
    /// The effective date of the latest one; `None` when none was folded.
    pub last: Option<Date>,
}

impl FoldSpan {
    fn include(&mut self, date: Date) {
        self.events += 1;
        self.first = Some(self.first.map_or(date, |known| known.min(date)));
        self.last = Some(self.last.map_or(date, |known| known.max(date)));
    }

    /// The span of two folds taken together, as a closing balance is: everything
    /// before the interval, then everything within it.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            events: self.events.saturating_add(other.events),
            first: match (self.first, other.first) {
                (Some(left), Some(right)) => Some(left.min(right)),
                (value, None) | (None, value) => value,
            },
            last: match (self.last, other.last) {
                (Some(left), Some(right)) => Some(left.max(right)),
                (value, None) | (None, value) => value,
            },
        }
    }
}

/// A moment a balance can be stated at: a date, and whether the balance is the
/// state before that day's movements or after them.
///
/// Ordered by date first and by inclusion second, which is what makes «the
/// latest stated balance earlier than this claim» well defined when one
/// statement closes on the day the next one opens. Without the second field
/// those two statements would be the same moment, and picking between them
/// would be arbitrary — while they are in fact one day apart in what they
/// include.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BalanceMoment {
    pub date: Date,
    /// Whether that day's own movements are inside the balance.
    pub inclusive: bool,
}

impl BalanceMoment {
    /// The moment a claim over `period` speaks about.
    ///
    /// An opening balance is the state **before** the first event of the
    /// interval, and a closing balance includes the last one (§10.3), so the
    /// two points of one interval are its two ends and never the same moment.
    #[must_use]
    pub const fn of(period: AssertionPeriod, at: BalancePoint) -> Self {
        match at {
            BalancePoint::Opening => Self {
                date: period.from,
                inclusive: false,
            },
            BalancePoint::Closing => Self {
                date: period.to,
                inclusive: true,
            },
        }
    }

    /// Whether an event dated `date` is inside the balance at this moment.
    #[must_use]
    pub fn covers(self, date: Date) -> bool {
        if self.inclusive {
            date <= self.date
        } else {
            date < self.date
        }
    }
}

/// An earlier balance a source stated, and what the journal's own fold said at
/// the same moment.
///
/// This is what lets a balance be checked over a history nothing anchors
/// (`iaam-c6f0`). The level cannot be compared — the fold began from an
/// invented zero — but the **change** can: the unknown start is present in both
/// folds and cancels out of their difference. So `claimed − claimed_before` is
/// compared against `observed − observed_before`, and what that answers is
/// exactly what reconciliation is for (§10.3): whether the movements recorded
/// between two stated balances account for the distance between them.
///
/// `observed` is a fold from zero like every other figure here, and it is not a
/// balance either. It is not published as one and never leaves this comparison.
///
/// **The stated balance is not folded into the observed side.** Seeding the
/// projection with a source's own figure would put the claim side into the
/// observed side, and this module exists to keep them apart: a shared value
/// between them turns the check into a tautology. Differencing two independent
/// folds keeps both sides the journal's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Baseline {
    /// The moment the earlier balance speaks about.
    pub at: BalanceMoment,
    /// What the source said was there.
    pub claimed: PostedMinor,
    /// What the journal's fold said at the same moment.
    pub observed: PostedMinor,
}

/// The moment picked as a claim's baseline, and the figure stated there when
/// the sources agree about it.
#[derive(Debug, Clone, Copy)]
struct Chosen {
    at: BalanceMoment,
    claimed: Option<PostedMinor>,
}

/// One cash balance a source stated somewhere in the journal.
#[derive(Debug, Clone, Copy)]
struct StatedBalance {
    at: BalanceMoment,
    currency: CurrencyCode,
    claimed: PostedMinor,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ObserveError {
    #[error("event {event:?} has no date and falls within no period")]
    EventWithoutDate { event: EventId },
    #[error("overflow while calculating quantity {field}")]
    Overflow { field: &'static str },
    #[error(transparent)]
    Balance(#[from] BalanceError),
    #[error(transparent)]
    Correction(#[from] CorrectionError),
    #[error(transparent)]
    Projection(Box<ProjectionError>),
    #[error(transparent)]
    Numeric(#[from] NumericError),
}

/// Observed quantities over an interval.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObservedTotals {
    cash_opening: BTreeMap<CurrencyCode, PostedMinor>,
    cash_closing: BTreeMap<CurrencyCode, PostedMinor>,
    positions_opening: BTreeMap<InstrumentId, Quantity>,
    positions_closing: BTreeMap<InstrumentId, Quantity>,
    position_refusals: BTreeMap<(BalancePoint, InstrumentId), PositionFailure>,
    cash_refusals: BTreeMap<(BalancePoint, CurrencyCode), CashFailure>,
    turnover_refusals: BTreeMap<CurrencyCode, CashFailure>,
    split_remainders: BTreeMap<(BalancePoint, InstrumentId), Quantity>,
    turnover: BTreeMap<CurrencyCode, Turnover>,
    fees: BTreeMap<CurrencyCode, PostedMinor>,
    income: BTreeMap<CurrencyCode, PostedMinor>,
    tax_withheld: BTreeMap<CurrencyCode, PostedMinor>,
    tax_facts_recorded: bool,
    /// Whether anything asserts the state each fold began from, for exactly the
    /// keys a fold produced a figure for. A key absent here has no figure, and
    /// the question does not arise: there is no sum whose start could have been
    /// invented.
    cash_anchor: BTreeMap<CurrencyCode, OpeningAnchor>,
    position_anchor: BTreeMap<InstrumentId, OpeningAnchor>,
    before: FoldSpan,
    within: FoldSpan,
    /// The earlier stated balance each of this interval's two balance points can
    /// be measured from, where there is one.
    cash_baseline: BTreeMap<(BalancePoint, CurrencyCode), Baseline>,
    /// The net effect of this account's events dated exactly on the interval's
    /// own start date — the day [`BalanceMoment::of`]'s opening cut moved them
    /// past instead of before (`iaam-k3gh.2`, `iaam-k3gh.13`).
    ///
    /// Retained so that a discrepancy the day boundary causes can be *proved*
    /// rather than only ever read off the arithmetic: a reconstructed opening
    /// recorded on the interval's own start day is excluded from the opening
    /// fold, and the resulting discrepancy's delta is exactly this amount.
    /// Present only for a currency this account's events on that day actually
    /// moved — absence means nothing was excluded, not that it was excluded as
    /// zero, the same distinction [`Self::cash_at`] draws for the fold itself.
    cash_excluded_from_opening: BTreeMap<CurrencyCode, PostedMinor>,
    /// The same, per holding.
    position_excluded_from_opening: BTreeMap<InstrumentId, Quantity>,
}

impl ObservedTotals {
    #[must_use]
    pub fn cash_at(&self, at: BalancePoint, currency: CurrencyCode) -> Option<PostedMinor> {
        match at {
            BalancePoint::Opening => self.cash_opening.get(&currency).copied(),
            BalancePoint::Closing => self.cash_closing.get(&currency).copied(),
        }
    }

    #[must_use]
    pub fn position_at(&self, at: BalancePoint, instrument: InstrumentId) -> Option<Quantity> {
        match at {
            BalancePoint::Opening => self.positions_opening.get(&instrument).copied(),
            BalancePoint::Closing => self.positions_closing.get(&instrument).copied(),
        }
    }

    #[must_use]
    pub fn position_refusal(
        &self,
        at: BalancePoint,
        instrument: InstrumentId,
    ) -> Option<PositionFailure> {
        self.position_refusals.get(&(at, instrument)).copied()
    }

    #[must_use]
    pub fn cash_refusal(&self, at: BalancePoint, currency: CurrencyCode) -> Option<CashFailure> {
        self.cash_refusals.get(&(at, currency)).copied()
    }

    #[must_use]
    pub fn turnover_refusal(&self, currency: CurrencyCode) -> Option<CashFailure> {
        self.turnover_refusals.get(&currency).copied()
    }

    #[must_use]
    pub fn split_remainder(&self, at: BalancePoint, instrument: InstrumentId) -> Option<Quantity> {
        self.split_remainders.get(&(at, instrument)).copied()
    }

    #[must_use]
    pub fn turnover(&self, currency: CurrencyCode) -> Option<Turnover> {
        self.turnover.get(&currency).copied()
    }

    #[must_use]
    pub fn fees(&self, currency: CurrencyCode) -> Option<PostedMinor> {
        self.fees.get(&currency).copied()
    }

    #[must_use]
    pub fn income(&self, currency: CurrencyCode) -> Option<PostedMinor> {
        self.income.get(&currency).copied()
    }

    #[must_use]
    pub fn tax_withheld(&self, currency: CurrencyCode) -> Option<PostedMinor> {
        self.tax_withheld.get(&currency).copied()
    }

    /// Whether at least one withheld-tax fact has been recorded in the journal.
    ///
    /// False means «there is nothing to compare against», not «the tax is zero».
    /// Tax facts appear in E5; until then, the report's claim
    /// about withheld tax is not a discrepancy.
    #[must_use]
    pub const fn tax_facts_recorded(&self) -> bool {
        self.tax_facts_recorded
    }

    /// Whether the opening the cash fold began from is asserted.
    ///
    /// `None` means the fold produced no figure in this currency at all — the
    /// account has never moved it — so there is no invented start to report.
    #[must_use]
    pub fn cash_anchor(&self, currency: CurrencyCode) -> Option<OpeningAnchor> {
        self.cash_anchor.get(&currency).copied()
    }

    /// The same for one holding. `None` under the same condition: no leg of
    /// this instrument has ever touched the account.
    #[must_use]
    pub fn position_anchor(&self, instrument: InstrumentId) -> Option<OpeningAnchor> {
        self.position_anchor.get(&instrument).copied()
    }

    /// The account's events dated before the interval — the fold an opening
    /// figure came out of.
    #[must_use]
    pub const fn folded_before(&self) -> FoldSpan {
        self.before
    }

    /// The account's events dated within the interval — the fold every interval
    /// total came out of, and the second half of a closing figure's fold.
    #[must_use]
    pub const fn folded_within(&self) -> FoldSpan {
        self.within
    }

    /// The earlier stated cash balance a claim at this point can be measured
    /// from. `None` where no source has stated one earlier than that point, or
    /// where two disagree about the same moment and neither can serve.
    #[must_use]
    pub fn cash_baseline(&self, at: BalancePoint, currency: CurrencyCode) -> Option<Baseline> {
        self.cash_baseline.get(&(at, currency)).copied()
    }

    /// The net cash effect of this account's events dated exactly on the
    /// interval's own start date — what the opening fold excluded by the day
    /// cut rather than by any judgment about the events themselves.
    ///
    /// `None` means this account moved nothing in this currency on that day,
    /// not that it moved zero: see the field's own doc comment for why the
    /// distinction matters to a caller proving a discrepancy's cause.
    #[must_use]
    pub fn cash_excluded_from_opening(&self, currency: CurrencyCode) -> Option<PostedMinor> {
        self.cash_excluded_from_opening.get(&currency).copied()
    }

    /// The same for one holding.
    #[must_use]
    pub fn position_excluded_from_opening(&self, instrument: InstrumentId) -> Option<Quantity> {
        self.position_excluded_from_opening
            .get(&instrument)
            .copied()
    }

    /// How many account events the journal saw during and before the interval.
    /// Zero means there is nothing to verify: no history exists.
    #[must_use]
    pub const fn events_seen(&self) -> u64 {
        self.before.events + self.within.events
    }
}

/// Calculation of observed quantities over an interval.
///
/// The logic was deliberately moved out of a constructor named `new`:
/// `cargo-mutants` silently skips functions with that name (§15.7).
///
/// `events` is the **already-resolved** effective set, and the `&[&Event]`
/// shape is the reminder: a raw slice would apply a reversal alongside the
/// event it reverses and double it. `ReconciliationLedger::build_with`
/// resolves once per build rather than once per group.
pub fn observe(
    events: &[&Event],
    account: AccountId,
    period: AssertionPeriod,
) -> Result<ObservedTotals, ObserveError> {
    observe_with_kinds(events, account, period, &BTreeMap::new())
}

/// Calculation of observed quantities with known instrument kinds so confirmed
/// bond trades without accrued interest refuse cash comparisons for that pair.
pub fn observe_with_kinds(
    events: &[&Event],
    account: AccountId,
    period: AssertionPeriod,
    instrument_kinds: &BTreeMap<InstrumentId, InstrumentKind>,
) -> Result<ObservedTotals, ObserveError> {
    observe_with_quantity_candidates_and_kinds(events, events, account, period, instrument_kinds)
}

#[cfg(test)]
pub(super) fn observe_with_quantity_candidates(
    accounting: &[&Event],
    quantity_candidates: &[&Event],
    account: AccountId,
    period: AssertionPeriod,
) -> Result<ObservedTotals, ObserveError> {
    observe_with_quantity_candidates_and_kinds(
        accounting,
        quantity_candidates,
        account,
        period,
        &BTreeMap::new(),
    )
}

pub(super) fn observe_with_quantity_candidates_and_kinds(
    accounting: &[&Event],
    quantity_candidates: &[&Event],
    account: AccountId,
    period: AssertionPeriod,
    instrument_kinds: &BTreeMap<InstrumentId, InstrumentKind>,
) -> Result<ObservedTotals, ObserveError> {
    let exchange = quantity_candidates.iter().any(|event| {
        event.account == account
            && (quantity::uses_exchange_clock(event) || crate::projection::is_legacy_split(event))
    });
    let mut opening = Balances::new();
    let mut closing = Balances::new();
    // A fresh fold that sees only events dated exactly `period.from`: its
    // snapshot at the end is precisely what the opening cut excluded by the
    // day boundary, kept apart from `opening`/`closing` because neither of
    // those isolates that one day on its own (`iaam-k3gh.13`).
    let mut boundary = Balances::new();
    let mut totals = ObservedTotals::default();
    // Chosen before the fold, because a baseline is a moment to cut the fold at
    // and the cut has to be known while the events are going past.
    let chosen = choose_baselines(&stated_cash_balances(accounting, account), period);
    let mut baseline_folds: Vec<(BalanceMoment, Balances)> = distinct_moments(&chosen)
        .into_iter()
        .map(|moment| (moment, Balances::new()))
        .collect();

    for event in accounting {
        let date = event
            .dates
            .effective_date()
            .ok_or(ObserveError::EventWithoutDate { event: event.id })?;

        for (moment, fold) in &mut baseline_folds {
            if moment.covers(date) {
                fold.apply_cash_with_kinds(event, instrument_kinds)?;
            }
        }

        let apply = |fold: &mut Balances| {
            if exchange || event.account != account {
                fold.apply_cash_with_kinds(event, instrument_kinds)
            } else {
                fold.apply_with_kinds(event, instrument_kinds)
            }
        };
        let touches_us = event.legs.iter().any(|leg| leg.account == account);
        if date < period.from {
            apply(&mut opening)?;
            apply(&mut closing)?;
            if touches_us {
                totals.before.include(date);
            }
        } else if period.contains(date) {
            apply(&mut closing)?;
            if date == period.from {
                apply(&mut boundary)?;
            }
            if touches_us {
                totals.within.include(date);
                let missing_bond_accrued =
                    unprojected_bond_accrued_interest(event, instrument_kinds).is_some();
                accumulate(&mut totals, event, account, missing_bond_accrued)?;
            }
        }
        // Events after the end of the interval do not apply to anything:
        // the end-of-March balance knows nothing about April.
    }

    snapshot_cash(&opening, account, &mut totals.cash_opening);
    snapshot_cash(&closing, account, &mut totals.cash_closing);
    snapshot_cash(&boundary, account, &mut totals.cash_excluded_from_opening);
    for failure in opening.unprojected_cash() {
        if failure.account == account {
            totals
                .cash_refusals
                .insert((BalancePoint::Opening, failure.currency), failure.reason);
        }
    }
    for failure in closing.unprojected_cash() {
        if failure.account == account {
            totals
                .cash_refusals
                .insert((BalancePoint::Closing, failure.currency), failure.reason);
        }
    }
    if exchange {
        observe_exchange_positions(quantity_candidates, account, period, &mut totals)?;
    } else {
        snapshot_positions(&opening, account, &mut totals.positions_opening);
        snapshot_positions(&closing, account, &mut totals.positions_closing);
        snapshot_positions(
            &boundary,
            account,
            &mut totals.position_excluded_from_opening,
        );
    }
    // The anchor is asked of the whole journal, not of the interval: what
    // asserts the state before an account's first movement is a fact about the
    // account, and asking it per interval would make a March figure anchored
    // and the same account's April figure not.
    let cash_anchors = OpeningAnchors::of(accounting);
    let position_anchors = exchange.then(|| {
        let events: Vec<_> = accounting
            .iter()
            .copied()
            .filter(|event| !quantity::has_effect(event))
            .chain(quantity::select_effective(
                quantity_candidates,
                QuantityCut::Through(period.to),
            ))
            .collect();
        OpeningAnchors::of(&events)
    });
    record_anchors(
        &cash_anchors,
        position_anchors.as_ref().unwrap_or(&cash_anchors),
        account,
        &mut totals,
    );
    record_baselines(&chosen, &baseline_folds, account, &mut totals);
    Ok(totals)
}

fn observe_exchange_positions(
    events: &[&Event],
    account: AccountId,
    period: AssertionPeriod,
    totals: &mut ObservedTotals,
) -> Result<(), ObserveError> {
    let selected = quantity::select_effective(events, QuantityCut::Through(period.to));
    let mut effects = selected
        .into_iter()
        .filter(|event| event.account == account)
        .peekable();
    let rules = RuleRegistry::with_defaults();
    let mut fold = QuantityFold::with_rule(LotRuleVersion(1));
    for at in [BalancePoint::Opening, BalancePoint::Closing] {
        while let Some(event) = effects
            .next_if(|event| at == BalancePoint::Closing || quantity::day(event) < period.from)
        {
            fold.apply_with_rules(event, &rules)
                .map_err(|error| ObserveError::Projection(Box::new(error)))?;
        }
        let positions = match at {
            BalancePoint::Opening => &mut totals.positions_opening,
            BalancePoint::Closing => &mut totals.positions_closing,
        };
        snapshot_positions(fold.balances(), account, positions);
        for failure in fold.book().unprojected() {
            positions.remove(&failure.key.instrument);
            totals
                .position_refusals
                .insert((at, failure.key.instrument), failure.reason);
        }
        for (&instrument, &quantity) in positions.iter() {
            if fold
                .balances()
                .split_boundary(&PositionKey {
                    account,
                    instrument,
                })
                .is_some()
            {
                let remainder = quantity.0.inner().fract();
                if !remainder.is_zero() {
                    totals.split_remainders.insert(
                        (at, instrument),
                        Quantity(crate::numeric::decimal::Dec::new(remainder)),
                    );
                }
            }
        }
    }
    Ok(())
}

/// Every cash balance any source stated about this account, anywhere in the
/// journal.
///
/// Read from the event's own account and not from legs, because an assertion has
/// none: it moves no money (§10.3).
fn stated_cash_balances(events: &[&Event], account: AccountId) -> Vec<StatedBalance> {
    let mut stated = Vec::new();
    for event in events {
        if event.account != account {
            continue;
        }
        let EventKind::ControlAssertion { period, claim } = event.kind else {
            continue;
        };
        let ControlClaim::CashBalance {
            currency,
            amount,
            at,
        } = claim
        else {
            continue;
        };
        stated.push(StatedBalance {
            at: BalanceMoment::of(period, at),
            currency,
            claimed: amount,
        });
    }
    stated
}

/// For each of this interval's two balance points and each currency, the latest
/// stated balance strictly earlier than that point.
///
/// **Strictly earlier**, so a claim is never its own baseline: comparing a
/// figure against itself confirms nothing and would report `matched` for every
/// assertion ever recorded.
///
/// Where two statements name the same moment and disagree about the amount,
/// neither is chosen. Picking one would be arbitrary, and the contradiction is
/// already reported: each of the two is compared in its own right.
fn choose_baselines(
    stated: &[StatedBalance],
    period: AssertionPeriod,
) -> BTreeMap<(BalancePoint, CurrencyCode), Chosen> {
    let mut latest: BTreeMap<(BalancePoint, CurrencyCode), BalanceMoment> = BTreeMap::new();
    for at in [BalancePoint::Opening, BalancePoint::Closing] {
        let point = BalanceMoment::of(period, at);
        for candidate in stated.iter().filter(|candidate| candidate.at < point) {
            latest
                .entry((at, candidate.currency))
                .and_modify(|known| {
                    if candidate.at > *known {
                        *known = candidate.at;
                    }
                })
                .or_insert(candidate.at);
        }
    }
    latest
        .into_iter()
        .map(|((at, currency), moment)| {
            let mut agreed: Option<PostedMinor> = None;
            let mut contradicted = false;
            for candidate in stated
                .iter()
                .filter(|candidate| candidate.currency == currency && candidate.at == moment)
            {
                match agreed {
                    Some(claimed) if claimed != candidate.claimed => contradicted = true,
                    Some(_) => {}
                    None => agreed = Some(candidate.claimed),
                }
            }
            (
                (at, currency),
                Chosen {
                    at: moment,
                    // A contradiction is carried as the absence of a figure, not
                    // as one of the two. `None` here means «no baseline», which
                    // is what two sources disagreeing about one moment leaves
                    // behind; the disagreement itself is reported where each of
                    // them is checked.
                    claimed: if contradicted { None } else { agreed },
                },
            )
        })
        .collect()
}

fn distinct_moments(chosen: &BTreeMap<(BalancePoint, CurrencyCode), Chosen>) -> Vec<BalanceMoment> {
    let mut moments: Vec<BalanceMoment> = chosen
        .values()
        .filter(|chosen| chosen.claimed.is_some())
        .map(|chosen| chosen.at)
        .collect();
    moments.sort_unstable();
    moments.dedup();
    moments
}

/// Pair each chosen baseline with what the journal's fold said at its moment.
///
/// A currency absent from the fold contributes zero, and that zero is exact:
/// the fold is defined from zero, so «no legs yet» is precisely zero *of the
/// fold*, whatever the account really held. Only the difference of two such
/// folds is ever used, and the unknown start cancels out of it.
fn record_baselines(
    chosen: &BTreeMap<(BalancePoint, CurrencyCode), Chosen>,
    folds: &[(BalanceMoment, Balances)],
    account: AccountId,
    totals: &mut ObservedTotals,
) {
    for ((at, currency), chosen) in chosen {
        let Some(claimed) = chosen.claimed else {
            continue;
        };
        let Some((_, fold)) = folds.iter().find(|(moment, _)| *moment == chosen.at) else {
            continue;
        };
        let mut snapshot = BTreeMap::new();
        snapshot_cash(fold, account, &mut snapshot);
        totals.cash_baseline.insert(
            (*at, *currency),
            Baseline {
                at: chosen.at,
                claimed,
                observed: snapshot
                    .get(currency)
                    .copied()
                    .unwrap_or(PostedMinor::new(0)),
            },
        );
    }
}

/// Record, for every key a fold produced a figure for, whether its start is
/// asserted.
///
/// Only for those keys. A currency the account has never moved has no fold, and
/// stamping it «unasserted» would say a sum rests on an invented start when
/// there is no sum — the caller compares such a claim against the absence of a
/// record, which is a different question and is answered elsewhere.
fn record_anchors(
    cash_anchors: &OpeningAnchors,
    position_anchors: &OpeningAnchors,
    account: AccountId,
    totals: &mut ObservedTotals,
) {
    for currency in totals
        .cash_opening
        .keys()
        .chain(totals.cash_closing.keys())
        .copied()
        .collect::<Vec<_>>()
    {
        totals
            .cash_anchor
            .insert(currency, cash_anchors.cash(account, currency));
    }
    for instrument in totals
        .positions_opening
        .keys()
        .chain(totals.positions_closing.keys())
        .copied()
        .collect::<Vec<_>>()
    {
        totals
            .position_anchor
            .insert(instrument, position_anchors.position(account, instrument));
    }
}

fn snapshot_cash(
    balances: &Balances,
    account: AccountId,
    into: &mut BTreeMap<CurrencyCode, PostedMinor>,
) {
    for (owner, money) in balances.iter_cash() {
        if owner == account {
            into.insert(money.currency(), money.amount());
        }
    }
}

fn snapshot_positions(
    balances: &Balances,
    account: AccountId,
    into: &mut BTreeMap<InstrumentId, Quantity>,
) {
    for (key, quantity) in balances.iter_positions() {
        let PositionKey {
            account: owner,
            instrument,
        } = key;
        if *owner != account {
            continue;
        }
        // Custody is not part of a position's identity, so nothing here
        // depends on whether one is known: a position an API sync produced,
        // with no depository named at all, is as eligible for reconciliation
        // as one a report stated.
        into.insert(*instrument, quantity);
    }
}

/// Accumulation of interval quantities from the legs of **our** account.
fn accumulate(
    totals: &mut ObservedTotals,
    event: &Event,
    account: AccountId,
    missing_bond_accrued: bool,
) -> Result<(), ObserveError> {
    let is_income = matches!(event.kind, EventKind::Income { .. });
    for leg in &event.legs {
        if leg.account != account {
            continue;
        }
        let Some(money) = leg.cash_effect() else {
            continue;
        };
        let currency = money.currency();
        let raw = money.amount().raw();

        if leg.kind == LegKind::Cash && missing_bond_accrued {
            totals.turnover.remove(&currency);
            totals
                .turnover_refusals
                .entry(currency)
                .or_insert(CashFailure::AccruedInterestUnknown);
            continue;
        }
        if !totals.turnover_refusals.contains_key(&currency) {
            let turnover = totals.turnover.entry(currency).or_default();
            if raw >= 0 {
                turnover.debit = turnover
                    .debit
                    .checked_add(PostedMinor::new(raw))
                    .ok_or(ObserveError::Overflow { field: "debit" })?;
            } else {
                let magnitude = raw
                    .checked_neg()
                    .ok_or(ObserveError::Overflow { field: "credit" })?;
                turnover.credit = turnover
                    .credit
                    .checked_add(PostedMinor::new(magnitude))
                    .ok_or(ObserveError::Overflow { field: "credit" })?;
            }
        }

        match leg.kind {
            LegKind::Fee => add_magnitude(&mut totals.fees, currency, raw, "fees")?,
            LegKind::Tax => {
                totals.tax_facts_recorded = true;
                add_magnitude(&mut totals.tax_withheld, currency, raw, "tax_withheld")?;
            }
            LegKind::Cash => {
                if is_income {
                    add_magnitude(&mut totals.income, currency, raw, "income")?;
                }
            }
            LegKind::SecurityQuantity | LegKind::Principal => {}
        }
    }
    Ok(())
}

/// Adding the absolute value of a quantity: the report's control totals are absolute values,
/// and the sign is conveyed by the column name, not the number.
fn add_magnitude(
    into: &mut BTreeMap<CurrencyCode, PostedMinor>,
    currency: CurrencyCode,
    raw: i64,
    field: &'static str,
) -> Result<(), ObserveError> {
    let magnitude = raw.checked_abs().ok_or(ObserveError::Overflow { field })?;
    let slot = into.entry(currency).or_insert_with(|| PostedMinor::new(0));
    *slot = slot
        .checked_add(PostedMinor::new(magnitude))
        .ok_or(ObserveError::Overflow { field })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Relation;
    use crate::event::kind::{FeeOrigin, TradeSide};
    use crate::event::leg::Leg;
    use crate::event::test_support::event_with;
    use crate::ids::CustodyId;
    use crate::money::Money;
    use crate::numeric::decimal::Dec;
    use rust_decimal::Decimal;
    use time::macros::date;

    fn observe(
        events: &[Event],
        account: AccountId,
        period: AssertionPeriod,
    ) -> Result<ObservedTotals, ObserveError> {
        let effective: Vec<&Event> = events.iter().collect();
        super::observe(&effective, account, period)
    }

    fn rub(minor: i64) -> Money {
        Money::new(PostedMinor::new(minor), CurrencyCode::Rub)
    }

    fn march() -> AssertionPeriod {
        AssertionPeriod::between(date!(2026 - 03 - 01), date!(2026 - 03 - 31)).unwrap()
    }

    fn qty(units: i64) -> Quantity {
        Quantity(Dec::new(Decimal::from(units)))
    }

    #[test]
    fn an_exchange_quantity_candidate_outside_the_accounting_prefix_moves_no_cash() {
        use crate::dates::{EffectiveOrder, EventDates, SettledDate, TradeDate};
        use crate::event::provenance::{ParserVersion, Provenance};
        use time::macros::time;

        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let day = march().to;
        let settlement = day.next_day().unwrap();
        let money = rub(100);
        let mut trade = event_with(
            account,
            settlement,
            1,
            EventKind::Trade {
                side: TradeSide::Buy,
                instrument,
                quantity: qty(2),
                gross: money,
                fee: None,
                basis_fee: None,
                basis_fee_exact: None,
                accrued_interest: None,
            },
            vec![
                Leg::security_without_custody(account, instrument, qty(2)),
                Leg::cash(account, rub(-100)),
            ],
        );
        trade.dates = EventDates::for_trade(TradeDate(day), Some(SettledDate(settlement)));
        trade.order = EffectiveOrder::with_source_time(settlement, time!(10:00), 1);
        trade.provenance = Provenance::new(
            trade.provenance.source(),
            trade.provenance.raw_hash().clone(),
            ParserVersion("tinkoff-api/test".to_owned()),
        );
        let observed = observe_with_quantity_candidates(&[], &[&trade], account, march()).unwrap();
        assert_eq!(observed.positions_closing.get(&instrument), Some(&qty(2)));
        assert!(observed.cash_closing.is_empty());
    }

    fn per_unit(text: &str) -> crate::money::PerUnitAmount {
        crate::money::PerUnitAmount::new(
            Dec::new(Decimal::from_str_exact(text).unwrap()),
            CurrencyCode::Rub,
        )
    }

    /// Bond position at the beginning of March plus a corporate action.
    ///
    /// The opening position is needed so that the snapshot has something to show:
    /// amortisation does not change the quantity, and without it there is nothing to compare.
    fn bond_events(
        account: AccountId,
        instrument: InstrumentId,
        custody: CustodyId,
        action: crate::event::corporate_action::CorporateAction,
        action_legs: Vec<Leg>,
    ) -> Vec<Event> {
        vec![
            event_with(
                account,
                date!(2026 - 02 - 10),
                1,
                EventKind::OpeningPosition {
                    instrument,
                    quantity: qty(10),
                    cost_basis: Some(rub(1_000_000)),
                    assertions: crate::event::kind::OpeningAssertions::default(),
                },
                vec![Leg::security(account, custody, instrument, qty(10))],
            ),
            event_with(
                account,
                date!(2026 - 03 - 15),
                1,
                EventKind::CorporateAction { action },
                action_legs,
            ),
        ]
    }

    #[test]
    fn amortisation_moves_cash_but_not_the_position_count() {
        // §6.5: there is a payment, but no disposal. Changing the quantity here
        // would create a spurious discrepancy with the broker report.
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let custody = CustodyId::new_random();
        let events = bond_events(
            account,
            instrument,
            custody,
            crate::event::corporate_action::CorporateAction::PartialRedemption {
                instrument,
                custody: Some(custody),
                quantity: qty(10),
                principal_returned_per_unit: per_unit("200"),
                compensation: rub(200_000),
                effective_date: date!(2026 - 03 - 15),
                record_date: None,
                grounds: None,
                basis_allocation: crate::event::allocation::BasisAllocation::default(),
            },
            vec![Leg::principal(account, instrument, rub(200_000))],
        );

        let observed = observe(&events, account, march()).unwrap();
        assert_eq!(
            observed.turnover(CurrencyCode::Rub).map(|t| t.debit),
            Some(PostedMinor::new(200_000)),
            "the Principal leg must be included in turnover: it is already monetary"
        );
        assert_eq!(
            observed.position_at(BalancePoint::Closing, instrument),
            Some(qty(10)),
            "amortisation does not remove the security from the position"
        );
    }

    #[test]
    fn amortisation_is_not_counted_as_income() {
        // Return of capital is not income (§6.5).
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let custody = CustodyId::new_random();
        let events = bond_events(
            account,
            instrument,
            custody,
            crate::event::corporate_action::CorporateAction::PartialRedemption {
                instrument,
                custody: Some(custody),
                quantity: qty(10),
                principal_returned_per_unit: per_unit("200"),
                compensation: rub(200_000),
                effective_date: date!(2026 - 03 - 15),
                record_date: None,
                grounds: None,
                basis_allocation: crate::event::allocation::BasisAllocation::default(),
            },
            vec![Leg::principal(account, instrument, rub(200_000))],
        );

        let observed = observe(&events, account, march()).unwrap();
        assert_eq!(observed.income(CurrencyCode::Rub), None);
    }

    #[test]
    fn a_redemption_moves_both_the_cash_and_the_position() {
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let custody = CustodyId::new_random();
        let events = bond_events(
            account,
            instrument,
            custody,
            crate::event::corporate_action::CorporateAction::Redemption {
                instrument,
                custody: Some(custody),
                quantity: qty(10),
                principal_returned_per_unit: crate::money::ReturnedPrincipal::PerUnit(per_unit(
                    "1000",
                )),
                compensation: rub(1_000_000),
                effective_date: date!(2026 - 03 - 15),
                record_date: None,
                grounds: None,
            },
            vec![
                Leg::principal(account, instrument, rub(1_000_000)),
                Leg::security(account, custody, instrument, qty(-10)),
            ],
        );

        let observed = observe(&events, account, march()).unwrap();
        assert_eq!(
            observed.turnover(CurrencyCode::Rub).map(|t| t.debit),
            Some(PostedMinor::new(1_000_000))
        );
        assert_eq!(
            observed.position_at(BalancePoint::Closing, instrument),
            Some(qty(0)),
            "a redeemed security does not remain in the position"
        );
    }

    #[test]
    fn a_position_with_no_custody_is_reconciled_not_skipped() {
        // A position an API sync produced can carry no custody at all — the
        // channel's own handle is not a place — and custody is not part of a
        // position's identity, so nothing here is entitled to treat that
        // position as ineligible for reconciliation. This fails before the
        // `snapshot_positions` fix: the old branch dropped exactly this row.
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let events = vec![event_with(
            account,
            date!(2026 - 02 - 10),
            1,
            EventKind::OpeningPosition {
                instrument,
                quantity: qty(10),
                cost_basis: Some(rub(1_000_000)),
                assertions: crate::event::kind::OpeningAssertions::default(),
            },
            vec![Leg {
                kind: LegKind::SecurityQuantity,
                account,
                custody: None,
                instrument: Some(instrument),
                money: None,
                quantity: Some(qty(10)),
            }],
        )];

        let observed = observe(&events, account, march()).unwrap();
        assert_eq!(
            observed.position_at(BalancePoint::Closing, instrument),
            Some(qty(10)),
            "a custody-less position must still appear in the snapshot"
        );
    }

    #[test]
    fn opening_excludes_the_period_and_closing_includes_it() {
        // The opening balance for March is the state before the first March
        // event. Including March in «opening» means reconciling the report against
        // itself: both sides would shift identically, and the discrepancy would disappear.
        let account = AccountId::new_random();
        let events = vec![
            event_with(
                account,
                date!(2026 - 02 - 20),
                1,
                EventKind::CashIn {
                    amount: rub(100_000),
                },
                vec![Leg::cash(account, rub(100_000))],
            ),
            event_with(
                account,
                date!(2026 - 03 - 10),
                1,
                EventKind::CashIn {
                    amount: rub(50_000),
                },
                vec![Leg::cash(account, rub(50_000))],
            ),
            event_with(
                account,
                date!(2026 - 04 - 05),
                1,
                EventKind::CashIn { amount: rub(7) },
                vec![Leg::cash(account, rub(7))],
            ),
        ];

        let observed = observe(&events, account, march()).unwrap();
        assert_eq!(
            observed.cash_at(BalancePoint::Opening, CurrencyCode::Rub),
            Some(PostedMinor::new(100_000))
        );
        assert_eq!(
            observed.cash_at(BalancePoint::Closing, CurrencyCode::Rub),
            Some(PostedMinor::new(150_000)),
            "an April event must not be included in the end-of-March balance"
        );
    }

    #[test]
    fn an_event_dated_the_start_day_is_retained_as_excluded_from_opening() {
        // `iaam-k3gh.13`: the opening fold's exclusion of a same-day event is
        // not only a fact `check_claim` can act on — it is a fact `observe`
        // must retain, because nothing else in `ObservedTotals` names the
        // events of exactly this one day apart from the whole interval.
        let account = AccountId::new_random();
        let custody = CustodyId::new_random();
        let instrument = InstrumentId::new_random();
        let events = vec![
            event_with(
                account,
                date!(2026 - 03 - 01),
                1,
                EventKind::OpeningCash {
                    amount: rub(200_000),
                },
                vec![Leg::cash(account, rub(200_000))],
            ),
            event_with(
                account,
                date!(2026 - 03 - 01),
                2,
                EventKind::OpeningPosition {
                    instrument,
                    quantity: qty(10),
                    cost_basis: None,
                    assertions: crate::event::kind::OpeningAssertions::default(),
                },
                vec![Leg::security(account, custody, instrument, qty(10))],
            ),
            // A second day's event confirms the retention is exact to the
            // boundary date and not just «everything within the interval».
            event_with(
                account,
                date!(2026 - 03 - 10),
                1,
                EventKind::CashIn {
                    amount: rub(50_000),
                },
                vec![Leg::cash(account, rub(50_000))],
            ),
        ];
        let observed = observe(&events, account, march()).unwrap();
        assert_eq!(
            observed.cash_excluded_from_opening(CurrencyCode::Rub),
            Some(PostedMinor::new(200_000)),
            "only the March 1 amount, not the March 10 one"
        );
        assert_eq!(
            observed.position_excluded_from_opening(instrument),
            Some(qty(10))
        );
    }

    #[test]
    fn a_start_day_with_no_events_excludes_nothing_rather_than_zero() {
        // The same distinction the fold itself draws (`absence_of_movement_is_not_zero`
        // above): an account that moved nothing on the interval's own start day
        // had nothing excluded by the boundary, and that is a different claim
        // from «zero was excluded».
        let account = AccountId::new_random();
        let events = vec![event_with(
            account,
            date!(2026 - 03 - 10),
            1,
            EventKind::CashIn {
                amount: rub(100_000),
            },
            vec![Leg::cash(account, rub(100_000))],
        )];
        let observed = observe(&events, account, march()).unwrap();
        assert_eq!(observed.cash_excluded_from_opening(CurrencyCode::Rub), None);
    }

    #[test]
    fn turnover_counts_every_cash_leg_including_fees() {
        // Account turnover is every movement of money, not just legs
        // of type Cash. A fee charged to the same account is present in the
        // broker report's turnover, and failing to include it would
        // create a spurious discrepancy.
        let account = AccountId::new_random();
        let events = vec![
            event_with(
                account,
                date!(2026 - 03 - 02),
                1,
                EventKind::CashIn {
                    amount: rub(100_000),
                },
                vec![Leg::cash(account, rub(100_000))],
            ),
            event_with(
                account,
                date!(2026 - 03 - 03),
                1,
                EventKind::Fee {
                    amount: rub(-350),
                    origin: FeeOrigin::Brokerage,
                },
                vec![Leg::fee(account, rub(-350))],
            ),
        ];

        let observed = observe(&events, account, march()).unwrap();
        let turnover = observed.turnover(CurrencyCode::Rub).unwrap();
        assert_eq!(turnover.debit, PostedMinor::new(100_000), "inflow");
        assert_eq!(
            turnover.credit,
            PostedMinor::new(350),
            "outflow as an absolute value"
        );
    }

    #[test]
    fn fees_are_collected_from_trades_too() {
        // A fee within a trade is still a fee. The report's control section
        // totals all of them, and collecting only standalone Fee events
        // means undercounting by exactly the trade fees.
        let account = AccountId::new_random();
        let custody = CustodyId::new_random();
        let instrument = InstrumentId::new_random();
        let quantity = Quantity(Dec::new(Decimal::from(10)));
        let trade = event_with(
            account,
            date!(2026 - 03 - 04),
            1,
            EventKind::Trade {
                side: TradeSide::Buy,
                instrument,
                quantity,
                gross: rub(-50_000),
                fee: Some(rub(-120)),
                accrued_interest: None,
                basis_fee: None,
                basis_fee_exact: None,
            },
            vec![
                Leg::cash(account, rub(-50_000)),
                Leg::fee(account, rub(-120)),
                Leg::security(account, custody, instrument, quantity),
            ],
        );
        let standalone = event_with(
            account,
            date!(2026 - 03 - 05),
            1,
            EventKind::Fee {
                amount: rub(-80),
                origin: FeeOrigin::Depositary,
            },
            vec![Leg::fee(account, rub(-80))],
        );

        let observed = observe(&[trade, standalone], account, march()).unwrap();
        assert_eq!(
            observed.fees(CurrencyCode::Rub),
            Some(PostedMinor::new(200)),
            "120 within the trade plus 80 as a separate event, as an absolute value"
        );
    }

    #[test]
    fn an_event_on_the_first_day_belongs_to_the_period_not_before_it() {
        // The interval boundary is inclusive: an event on March 1 belongs to
        // March, not «before March». Shifting the boundary by one day would move
        // the transaction into the opening balance, and both sides of the reconciliation would shift
        // identically — making the error invisible.
        let account = AccountId::new_random();
        let events = vec![event_with(
            account,
            date!(2026 - 03 - 01),
            1,
            EventKind::CashIn {
                amount: rub(100_000),
            },
            vec![Leg::cash(account, rub(100_000))],
        )];
        let observed = observe(&events, account, march()).unwrap();
        assert_eq!(
            observed.cash_at(BalancePoint::Opening, CurrencyCode::Rub),
            None,
            "March 1 is not yet included in the opening balance for March"
        );
        assert_eq!(
            observed.cash_at(BalancePoint::Closing, CurrencyCode::Rub),
            Some(PostedMinor::new(100_000))
        );
        assert_eq!(
            observed.turnover(CurrencyCode::Rub).unwrap().debit,
            PostedMinor::new(100_000),
            "the March 1 transaction is included in March turnover"
        );
    }

    #[test]
    fn every_touching_event_is_counted_once() {
        // The counter determines whether the account has any history at all: it lets
        // the reconciliation distinguish «a mismatch» from «nothing to reconcile».
        let account = AccountId::new_random();
        let events = vec![
            event_with(
                account,
                date!(2026 - 02 - 20),
                1,
                EventKind::CashIn { amount: rub(1) },
                vec![Leg::cash(account, rub(1))],
            ),
            event_with(
                account,
                date!(2026 - 03 - 02),
                1,
                EventKind::CashIn { amount: rub(1) },
                vec![Leg::cash(account, rub(1))],
            ),
            event_with(
                account,
                date!(2026 - 03 - 03),
                1,
                EventKind::CashIn { amount: rub(1) },
                vec![Leg::cash(account, rub(1))],
            ),
        ];
        let observed = observe(&events, account, march()).unwrap();
        assert_eq!(
            observed.events_seen(),
            3,
            "events both before the interval and within it are counted"
        );
    }

    #[test]
    fn absence_of_movement_is_not_zero() {
        // `None` and `Some(0)` are different claims. The first means
        // «there is no data», the second «there is data, and the balance is zero».
        // Collapsing them would present the absence of history as
        // a confirmed zero (§4.9, §10.7).
        let account = AccountId::new_random();
        let observed = observe(&[], account, march()).unwrap();
        assert_eq!(
            observed.cash_at(BalancePoint::Closing, CurrencyCode::Rub),
            None
        );
        assert_eq!(observed.turnover(CurrencyCode::Rub), None);
        assert_eq!(observed.events_seen(), 0);
    }

    #[test]
    fn tax_is_not_comparable_until_a_tax_leg_exists() {
        // No write path produces tax legs: taxes are E5.
        // Until they exist, there is nothing to compare withheld tax against, and zero
        // on our side means «we do not count it», not «the broker withheld nothing».
        let account = AccountId::new_random();
        let events = vec![event_with(
            account,
            date!(2026 - 03 - 02),
            1,
            EventKind::CashIn { amount: rub(1) },
            vec![Leg::cash(account, rub(1))],
        )];
        let observed = observe(&events, account, march()).unwrap();
        assert!(!observed.tax_facts_recorded());
        assert_eq!(observed.tax_withheld(CurrencyCode::Rub), None);
    }

    #[test]
    fn a_tax_leg_makes_the_dimension_comparable() {
        // The converse of the previous test: as soon as a tax fact
        // appears, comparison becomes possible on its own — without
        // changing the reconciliation. This verifies that the flag is calculated
        // from the journal, rather than hard-coded as «there are no taxes in E2».
        let account = AccountId::new_random();
        let events = vec![event_with(
            account,
            date!(2026 - 03 - 07),
            1,
            EventKind::Income {
                instrument: None,
                gross: rub(10_000),
                kind: None,
            },
            vec![
                Leg::cash(account, rub(10_000)),
                Leg::tax(account, rub(-1_300)),
            ],
        )];
        let observed = observe(&events, account, march()).unwrap();
        assert!(observed.tax_facts_recorded());
        assert_eq!(
            observed.tax_withheld(CurrencyCode::Rub),
            Some(PostedMinor::new(1_300)),
            "withheld tax is accumulated as an absolute value"
        );
    }

    #[test]
    fn income_is_summed_from_income_events_only() {
        // Cash received and income are different things. An owner's account contribution
        // is cash, but not income, and must not be included in the control total
        // for coupons and dividends.
        let account = AccountId::new_random();
        let events = vec![
            event_with(
                account,
                date!(2026 - 03 - 06),
                1,
                EventKind::CashIn {
                    amount: rub(500_000),
                },
                vec![Leg::cash(account, rub(500_000))],
            ),
            event_with(
                account,
                date!(2026 - 03 - 07),
                1,
                EventKind::Income {
                    instrument: None,
                    gross: rub(4_000),
                    kind: None,
                },
                vec![Leg::cash(account, rub(4_000))],
            ),
        ];
        let observed = observe(&events, account, march()).unwrap();
        assert_eq!(
            observed.income(CurrencyCode::Rub),
            Some(PostedMinor::new(4_000))
        );
    }

    #[test]
    fn another_account_does_not_leak_into_the_totals() {
        // The claim is about the account. Legs from another account in the turnover are
        // confirmation obtained using someone else's money.
        let ours = AccountId::new_random();
        let theirs = AccountId::new_random();
        let events = vec![event_with(
            theirs,
            date!(2026 - 03 - 08),
            1,
            EventKind::CashIn { amount: rub(999) },
            vec![Leg::cash(theirs, rub(999))],
        )];
        let observed = observe(&events, ours, march()).unwrap();
        assert_eq!(observed.turnover(CurrencyCode::Rub), None);
        assert_eq!(observed.events_seen(), 0);
    }

    #[test]
    fn an_event_without_a_date_is_a_typed_error() {
        // An event without a date falls within no period. Silently skipping it
        // means calculating the reconciliation over an incomplete snapshot and reporting
        // a discrepancy where none exists.
        let account = AccountId::new_random();
        let mut event = event_with(
            account,
            date!(2026 - 03 - 09),
            1,
            EventKind::CashIn { amount: rub(1) },
            vec![Leg::cash(account, rub(1))],
        );
        event.dates = crate::dates::EventDates::empty();
        assert!(matches!(
            observe(&[event], account, march()),
            Err(ObserveError::EventWithoutDate { .. })
        ));
    }
    #[test]
    fn a_reversed_trade_contributes_nothing_to_observed_totals() {
        let account = AccountId::new_random();
        let custody = CustodyId::new_random();
        let instrument = InstrumentId::new_random();
        let quantity = qty(10);
        let trade = event_with(
            account,
            date!(2026 - 03 - 10),
            1,
            EventKind::Trade {
                side: TradeSide::Buy,
                instrument,
                quantity,
                gross: rub(-50_000),
                fee: Some(rub(-120)),
                accrued_interest: None,
                basis_fee: None,
                basis_fee_exact: None,
            },
            vec![
                Leg::cash(account, rub(-50_000)),
                Leg::fee(account, rub(-120)),
                Leg::security(account, custody, instrument, quantity),
            ],
        );
        let mut reversal = trade.clone();
        reversal.id = crate::ids::EventId::new_random();
        reversal.relation = Relation::Reversal { target: trade.id };

        let raw = [trade, reversal];
        let effective = crate::event::correction::resolve(&raw).unwrap();
        let observed = super::observe(&effective, account, march()).unwrap();

        assert_eq!(
            observed.cash_at(BalancePoint::Opening, CurrencyCode::Rub),
            None
        );
        assert_eq!(
            observed.cash_at(BalancePoint::Closing, CurrencyCode::Rub),
            None
        );
        assert_eq!(observed.turnover(CurrencyCode::Rub), None);
        assert_eq!(observed.fees(CurrencyCode::Rub), None);
    }
}
