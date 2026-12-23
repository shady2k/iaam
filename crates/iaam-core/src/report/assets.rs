//! What the owner holds at a date, grouped by the class of cash he declared.
//!
//! The question no other report answers: how much is on deposit, how much on
//! savings accounts, how much on card accounts, how much in the wallet, how
//! much is invested, and what the whole is worth.
//!
//! **One fold.** The class totals and the per-account rows are the same
//! numbers: the rows are [`super::balances::BalancesReport`]'s own rows, and
//! the totals are folded from those rows here. Commit 54fc437 is the reason —
//! the architecture guard caught a cash fold done outside the core, and a total
//! reached by a second path can disagree with the rows it claims to summarise
//! without anything saying which of the two is wrong.
//!
//! **Two halves, and they are not the same kind of fact.** Cash is exact: it is
//! what the journal recorded, and nothing but the journal decides it. A
//! position is worth what a quote said on a date, and the date is part of the
//! figure. Adding the two into one number without saying which half moves makes
//! a market-dependent figure read like a bank figure, so both halves and the
//! oldest price behind them are stated **before** any total.
//!
//! **No conversion.** Every total is per currency. Converting would put a rate
//! inside the exact half and make the whole answer market-dependent, which is
//! precisely the confusion the split exists to prevent. A caller who wants one
//! number in one currency is asking for a valuation, which is what the returns
//! report computes.
//!
//! **One price, two reports.** The quote behind a holding is chosen by
//! [`crate::valuation::decide_price`] — the same call, over the same candidate
//! set, that the returns report makes for the same instrument on the same date.
//! This report once read the journal's board directly, which was honest but
//! narrow: an owner who had synced market data still saw his securities half
//! made of caveats. Reaching for the market store through a second selection of
//! its own would have been worse — two figures for one holding and nothing to
//! say which was wrong. The selection needs no report currency and no rate, so
//! taking it costs this report none of its exactness.

use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;
use time::Date;

use crate::bond::{BondSchedule, remaining_principal};
use crate::goal::ReportGoal;
use crate::ids::{AccountId, InstrumentId};
use crate::money::{CalcMoney, CurrencyCode, Money, MoneyError, PerUnitAmount, Quantity};
use crate::numeric::NumericError;
use crate::numeric::decimal::Dec;
use crate::projection::balances::{Balances, PositionKey, UnprojectedCash};
use crate::projection::lots::UnprojectedPosition;
use crate::projection::state::LedgerState;
use crate::projection::stated_securities::StatedSecuritiesValue;
use crate::reconciliation::OpeningIncorporation;
use crate::returns::KnowledgeCoordinate;
use crate::rules::quotation::{QuotationRule, QuotationV1};
use crate::rules::valuation::SourcePriorityVersion;
use crate::rules::{AccruedInterestError, AccruedInterestRule, AccruedInterestV1};
use crate::valuation::{
    FxTable, PriceBoard, PriceCandidate, PriceDecision, PriceInputs, PriceOrigin, PriceQuery,
    QuotationBasis, Venue, decide_price_in_units,
};

use super::balances::{AccountBalanceRow, AccountCash, BalancesReport, CashFigure};
use super::confidence::{Caveat, CaveatKind, CaveatSubject, ReportConfidence};
use super::population::ReportPopulation;

/// What went wrong while folding a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AssetSnapshotError {
    #[error(transparent)]
    Money(#[from] MoneyError),
    #[error(transparent)]
    Numeric(#[from] NumericError),
}

/// One account inside the snapshot: what it holds, and the class it was
/// grouped under.
///
/// `cash_class` is a **code**, not a value of an enum this crate knows. The
/// class vocabulary lives in the storage adapter, where decision 0004 §3 put a
/// label no rule may read, and `iaam-core` depends on no workspace crate. That
/// is not an obstacle worked around: it is the prohibition made structural. The
/// core cannot branch on a class it cannot name, and the only thing it does
/// with the code is group by equality — the one consumer the decision allows.
///
/// `None` is «the owner has not said». It is its own group, never folded into a
/// default and never guessed at from a title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetAccount {
    pub account: AccountId,
    pub cash_class: Option<String>,
    /// The account's cash, each figure carrying what is known about the state
    /// it accumulated from. A figure over an unasserted opening is movement
    /// from an unknown start and not a balance, and it is folded into the class
    /// total all the same — withholding it would make the total silently
    /// smaller, which is worse. It is folded into the movement part of that
    /// total, never into the balance part, so nothing is hidden and nothing is
    /// added to a figure it is not the same kind of thing as.
    pub cash: Vec<AccountCash>,
    pub positions: Vec<(PositionKey, Quantity)>,
    /// The owner's latest stated securities value at or before the report
    /// date, echoed from [`super::balances::AccountBalanceRow::stated_securities`]
    /// regardless of whether it still counts toward anything — see
    /// [`PositionsSide::stated`] for the accounts where it does.
    pub stated_securities: Option<StatedSecuritiesValue>,
}

/// One class of cash and what the accounts declared to be it hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashClassTotal {
    /// The class code, or `None` for the accounts whose class is not stated.
    pub cash_class: Option<String>,
    /// The accounts folded into this figure, so a total can be traced to the
    /// rows beneath it without re-deriving the grouping.
    pub accounts: Vec<AccountId>,
    /// One figure per currency, ascending by currency, each saying what kind of
    /// figure it is.
    ///
    /// **Per currency, and no flag beside the list.** A class held an
    /// `opening` of its own until this became [`CashFigure`], and that flag
    /// collapsed two things a reader needs apart: an opening assertion is per
    /// account *and currency*, so a class can be anchored in one currency and
    /// not in another, and one word for the class said `unasserted` for both.
    /// The distinction now rides on the figure it qualifies, which is the only
    /// place it cannot be dropped on the way to the number.
    ///
    /// Members of a class may disagree — some of its accounts anchored in this
    /// currency, some not — and then the figure is [`CashFigure::Mixed`] and
    /// carries the two parts rather than their sum. See that type for why the
    /// sum is not published.
    pub totals: Vec<CashFigure>,
}

/// The exact half: cash, as the journal recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashSide {
    /// One entry per class present in the population, ascending, with the
    /// unstated class first.
    pub classes: Vec<CashClassTotal>,
    /// Every class added up, per currency, on the same terms as a class total:
    /// a currency anchored on some accounts and not on others is `Mixed`, and
    /// its two parts are stated instead of their sum.
    pub totals: Vec<CashFigure>,
}

/// One instrument the owner holds, and what a quote said it was worth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldingValue {
    pub instrument: InstrumentId,
    /// The quantity across every account in the scope. A position is keyed by
    /// account and instrument, but «how much is invested» is a question about
    /// the instrument, and the per-account keys stay on the rows.
    pub quantity: Quantity,
    /// What the valuation policy decided for this instrument on this date, in
    /// full: the observation it chose and why, or the reason it chose none.
    ///
    /// The whole decision rather than a bare figure, and the same value the
    /// returns report publishes for the same instrument: a reader comparing the
    /// two reports is entitled to see that they rest on one observation, and a
    /// reader of one report is entitled to know that «not valued» meant «too
    /// old» rather than «never observed».
    pub price: PriceDecision,
    /// `None` whenever the decision yields no figure this report can turn into
    /// money: an unvalued holding is **absent from the total, not valued at
    /// zero**. Zero is a figure the owner would add up; absence is a question,
    /// and the register names it.
    pub value: Option<CalcMoney>,
}

/// One account's securities, stated by the owner as a single figure rather
/// than as holdings (`iaam-k3gh.11`). No instrument, no quantity, no lot: it
/// is not a position and does not pretend to be one.
///
/// **Present only where the assertion is still active.** An account also
/// carrying a real position fact is not listed here even when
/// `AssetAccount.stated_securities` is `Some` — see [`fold_positions`] for the
/// rule that reads `positions` before this one. That is the whole of how a
/// full synchronisation supersedes the assertion: no relation, no
/// retraction, just this rule choosing not to read it any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatedSecurities {
    pub account: AccountId,
    pub amount: Money,
    /// The date the owner's figure is stated as of — not the report date,
    /// which may be later: see
    /// [`crate::projection::stated_securities::StatedSecuritiesLedger::value_at_or_before`].
    pub as_of: Date,
}

/// The market-dependent half: positions, at the prices the policy selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionsSide {
    /// One entry per instrument held, ascending by instrument.
    pub holdings: Vec<HoldingValue>,
    /// Instruments whose account rows are in mixed or unproved units.
    pub incomparable_instruments: Vec<InstrumentId>,
    /// The account/instrument pairs excluded after an unsupported split effect.
    pub split_refusals: Vec<UnprojectedPosition>,
    /// Accounts with no declared cash class and no position fact in the
    /// journal. Such an account may be a securities account whose holdings
    /// were never imported; cash-only classes are not candidates.
    ///
    /// **Not narrowed by [`Self::stated`].** An account the owner has given a
    /// stated securities value is still an account whose composition the
    /// journal does not know, so it stays in this list: the assertion answers
    /// what the total should be, not what the account holds.
    pub accounts_without_position_facts: Vec<AccountId>,
    /// Accounts whose securities value here is the owner's own assertion
    /// rather than a sum of priced holdings — see [`StatedSecurities`] for
    /// what makes an entry active and [`Self::stated_totals`] for what it
    /// adds to.
    pub stated: Vec<StatedSecurities>,
    /// The earliest date any price behind [`Self::totals`] was for — the
    /// oldest link in that total, and the honest summary of «as of when».
    /// `None` when nothing was priced.
    ///
    /// The per-holding dates are on `holdings[].price`, because one summary
    /// date cannot say that one instrument is a day stale and another a year.
    pub oldest_price_date: Option<Date>,
    /// The priced holdings added up, per currency, in the currency each quote
    /// was made in. An unpriced holding is in no total.
    pub totals: Vec<CalcMoney>,
    /// [`Self::stated`] added up, per currency the owner stated a figure in.
    ///
    /// **A figure of its own, never folded into [`Self::totals`].** That list
    /// is a sum of quotes; this one is a sum of assertions, and adding an
    /// assertion into a total of quotes would make an owner-stated number
    /// read as a system valuation — the exact confusion [`super`]'s own module
    /// comment refuses between the cash half and the position half. Both
    /// still reach [`AssetSnapshot::total`], which is the whole point: the
    /// account's total comes out right, and the two figures that made it up
    /// stay legible apart.
    pub stated_totals: Vec<Money>,
}

/// What the owner holds at a date: two halves, and the whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetSnapshot {
    pub as_of: Date,
    /// The exact half.
    pub cash: CashSide,
    /// The market-dependent half.
    pub positions: PositionsSide,
    /// Both halves added, per currency. **After** the halves, never instead of
    /// them: a reader who takes this figure alone cannot tell which part of it
    /// a market can move overnight.
    ///
    /// **A currency whose cash is not entirely balances has no entry here at
    /// all.** This is the one figure in the answer that cannot say what it is —
    /// it is a single number by definition, and the reader who stops at exactly
    /// one number stops at this one. Where part of the cash in a currency is
    /// movement from an unasserted start, no whole exists to state: adding a
    /// flow to a stock produces a figure that denotes nothing, and publishing
    /// it tagged would only move the trap here from the fields that now refuse
    /// it. So the currency is absent, exactly as an unvalued holding is absent
    /// from the position total rather than valued at zero — absence is a
    /// question, and [`AssetSnapshot::confidence`] names it. Both halves above
    /// still state everything they know, so nothing is withheld except the
    /// addition, and a reader who decides the addition means something can
    /// perform it.
    pub total: Vec<CalcMoney>,
    /// Account-and-currency cash pairs omitted because a bond trade lacked accrued interest.
    pub unprojected_cash: Vec<UnprojectedCash>,
    /// The rows the totals were folded from, in the balances answer's order.
    pub accounts: Vec<AssetAccount>,
    /// The accounts this answer covered, and the known accounts it did not. A
    /// total that silently omits an account is worse than no total.
    pub population: ReportPopulation,
}

impl AssetSnapshot {
    /// What would have to be true for this to be a complete statement of what
    /// the owner holds, and which of those things are not.
    ///
    /// Derived on demand from the fields above, exactly as
    /// [`BalancesReport::confidence`] is, and for the same reason: a stored
    /// register is a second copy that can fall behind the figures it
    /// summarises.
    #[must_use]
    pub fn confidence(&self) -> ReportConfidence {
        // The population first: an account left out of a total is the silence
        // no row can break.
        let mut caveats = self.population.caveats();
        for account in &self.positions.accounts_without_position_facts {
            caveats.push(Caveat::new(
                CaveatKind::PositionFactsMissing,
                CaveatSubject::Account(*account),
            ));
        }
        // Every active assertion, never the raw `AssetAccount.stated_securities`:
        // `positions.stated` is already the list `fold_positions` decided is
        // still read, and re-deriving that test here from the raw field would
        // give one question two answers — the same reason
        // `not_decomposed_by_account` is read rather than recomputed in
        // `money_flow_confidence`.
        for entry in &self.positions.stated {
            caveats.push(Caveat::new(
                CaveatKind::SecuritiesValueAsserted,
                CaveatSubject::Account(entry.account),
            ));
        }
        for row in &self.accounts {
            for cash in &row.cash {
                if cash.opening == OpeningIncorporation::Unincorporated {
                    caveats.push(Caveat::new(
                        CaveatKind::RunningCashSum,
                        CaveatSubject::AccountCurrency {
                            account: row.account,
                            currency: cash.money.currency(),
                        },
                    ));
                }
            }
        }
        // The exact complement of `retired_and_empty`: a retired account either
        // has no row here, or it has one and this names it. The two are read
        // from one manifest and one date, so a retirement can neither hide a
        // figure nor leave a row unexplained.
        for row in &self.accounts {
            if self
                .population
                .accounts
                .iter()
                .any(|entry| entry.account == row.account && entry.retired_by(self.as_of))
            {
                caveats.push(Caveat::new(
                    CaveatKind::RetiredAccountNotEmpty,
                    CaveatSubject::Account(row.account),
                ));
            }
        }
        for holding in &self.positions.holdings {
            if holding.value.is_none() {
                caveats.push(Caveat::new(
                    CaveatKind::HoldingNotValued,
                    CaveatSubject::Instrument(holding.instrument),
                ));
            }
        }
        for instrument in self
            .positions
            .incomparable_instruments
            .iter()
            .copied()
            .chain(
                self.positions
                    .split_refusals
                    .iter()
                    .map(|refusal| refusal.key.instrument),
            )
            .collect::<BTreeSet<_>>()
        {
            caveats.push(Caveat::new(
                CaveatKind::HoldingNotValued,
                CaveatSubject::Instrument(instrument),
            ));
        }
        for failure in &self.unprojected_cash {
            caveats.push(Caveat::new(
                CaveatKind::CashNotProjected,
                CaveatSubject::AccountCurrency {
                    account: failure.account,
                    currency: failure.currency,
                },
            ));
        }
        ReportConfidence::new(ReportGoal::AssetSnapshot, caveats)
    }
}

/// Everything a holding needs a price from.
///
/// A struct rather than four arguments because the four travel together and
/// must describe **one** state of the world: a board folded from one journal, a
/// market slice read at one coordinate, and the coordinate itself. Passed
/// separately, a caller could hand this report a coordinate the returns report
/// did not use, and the two would disagree by construction.
#[derive(Debug, Clone, Copy)]
pub struct SnapshotPrices<'a> {
    /// The journal's own board — the same board [`crate::projection::advance`]
    /// fills from `Valuation` events, folded by `PriceBoard::observe`.
    pub board: &'a PriceBoard,
    /// Observations the shell read from the market store, for the instruments
    /// this report covers. Empty means the owner has synced nothing, which is a
    /// state this report describes rather than an error.
    pub market: &'a [PriceCandidate],
    /// Payment schedules at the knowledge coordinate, by instrument. Needed
    /// only by a quote made as a percentage of face value: without the
    /// schedule, such a quote is a number this report cannot turn into money,
    /// and the holding stays unvalued rather than being multiplied as if the
    /// percentage were roubles.
    pub schedules: &'a BTreeMap<InstrumentId, BondSchedule>,
    /// Published accrued-interest observations from the market store, keyed by
    /// `(instrument, venue, trade_date)`. Used as a fallback only when the
    /// schedule cannot determine the current period's coupon (e.g. a floater)
    /// and the selected quote is a clean MOEX bond quote at that exact venue
    /// and trade date.
    pub accrued_observations: &'a BTreeMap<(InstrumentId, Venue, Date), PerUnitAmount>,
    /// Official rates for the currencies a bond's face must be converted
    /// from when its settlement currency differs from its obligation
    /// currency. Only percentage-of-face quotes use it: the dimensionless
    /// percentage times a USD face gives USD money, while the holding settles
    /// and is reported in roubles. Cash is never converted here.
    pub fx: &'a FxTable,
    /// The coordinate the selection was made at. Shared with the returns
    /// report, which is what makes the two answers comparable.
    pub coordinate: KnowledgeCoordinate,
}

/// Fold the balances answer into what the owner holds by class.
///
/// `classes` maps an account to the code the owner declared for it. An account
/// missing from the map has no declared class, which is a value: it lands in
/// the unstated group rather than in a default one.
///
/// `prices` carries the two price channels and the coordinate they were read
/// at. The choice between them is not made here: it is
/// [`crate::valuation::decide_price`], the one the returns report makes.
pub fn asset_snapshot(
    as_of: Date,
    report: &BalancesReport,
    classes: &BTreeMap<AccountId, String>,
    prices: SnapshotPrices<'_>,
) -> Result<AssetSnapshot, AssetSnapshotError> {
    snapshot(as_of, report, classes, prices, None)
}

/// The same snapshot with quantity-unit evidence from the dual-axis replay.
pub fn asset_snapshot_with_positions(
    as_of: Date,
    report: &BalancesReport,
    classes: &BTreeMap<AccountId, String>,
    prices: SnapshotPrices<'_>,
    projected: &LedgerState,
) -> Result<AssetSnapshot, AssetSnapshotError> {
    snapshot(as_of, report, classes, prices, Some(projected))
}

fn snapshot(
    as_of: Date,
    report: &BalancesReport,
    classes: &BTreeMap<AccountId, String>,
    prices: SnapshotPrices<'_>,
    projected: Option<&LedgerState>,
) -> Result<AssetSnapshot, AssetSnapshotError> {
    let split_refusals: Vec<_> = projected
        .into_iter()
        .flat_map(|state| state.book().unprojected())
        .filter(|failure| {
            failure.reason.split_boundary().is_some()
                && report
                    .accounts
                    .iter()
                    .any(|row| row.account == failure.key.account)
        })
        .copied()
        .collect();
    let unprojected_cash: Vec<_> = report
        .unprojected_cash
        .iter()
        .filter(|failure| {
            report
                .accounts
                .iter()
                .any(|row| row.account == failure.account)
        })
        .copied()
        .collect();
    // One pass over the report's own rows produces the rows this answer
    // publishes; every total below is folded from that same vector, so no
    // figure here can disagree with a figure beside it.
    let accounts: Vec<AssetAccount> = report
        .accounts
        .iter()
        .filter(|row| !retired_and_empty(&report.population, as_of, row, &report.unprojected_cash))
        .map(|row| AssetAccount {
            account: row.account,
            cash_class: classes.get(&row.account).cloned(),
            cash: row.cash.clone(),
            positions: row.positions.clone(),
            stated_securities: row.stated_securities.filter(|_| {
                !split_refusals
                    .iter()
                    .any(|failure| failure.key.account == row.account)
            }),
        })
        .collect();

    let cash = fold_cash(&accounts)?;
    let positions = fold_positions(
        &accounts,
        &prices,
        as_of,
        projected.map(LedgerState::balances),
        split_refusals,
    )?;
    let total = fold_total(&cash, &positions, &unprojected_cash)?;

    Ok(AssetSnapshot {
        as_of,
        cash,
        positions,
        total,
        unprojected_cash,
        accounts,
        population: report.population.clone(),
    })
}

/// Whether a row may be left out: the owner says the product ceased, and the
/// journal shows nothing on it (`iaam-gua5`).
///
/// **Two facts, and neither alone does anything.** The retirement alone would
/// hide money; a zero row alone is an account the owner still has and still
/// wants listed. Together they are the closed product that would otherwise sit
/// in every asset report for ever as a zero-balance shell — which is the whole
/// of the case this exists for, because the alternative the owner reaches for
/// first, dropping the account from a later contour version, turns the movement
/// that returned its balance into money leaving the perimeter and stops the
/// interest it paid from being folded at all.
///
/// **The safety property is that suppression cannot move a number.** Only a row
/// every one of whose figures is zero may be dropped, and such a row adds zero
/// to its class total and zero to the whole. So a retirement removes a line and
/// never a figure, and a reader who suspects it of hiding money can check that
/// claim against this predicate rather than against the fold.
///
/// One thing it *can* change, stated here because a reader will find it: a
/// class whose figure was [`CashFigure::Mixed`] only because the dropped row
/// contributed a zero movement now reads as a plain balance, and a currency may
/// gain an entry in [`AssetSnapshot::total`] that it did not have. Both follow
/// from the same arithmetic — the qualification exists so that a flow is never
/// added to a stock, and the flow that has gone was zero.
///
/// **Zero is read from the figures, not from the anchor.** A cash figure over
/// an unasserted opening is movement from an unknown start, and a *zero* such
/// movement is still not proof that the account is empty. It is treated as
/// empty here all the same, and the reason is the first paragraph: the owner
/// has stated that the product ceased, which is evidence about the balance that
/// no fold holds, and the row he is asking to be rid of contributes nothing to
/// any figure either way. Requiring an asserted opening as well would mean the
/// feature almost never fired — a deposit opened and closed inside one imported
/// month is anchored by nothing — while removing no risk, because the row it
/// would have kept is a row of zeros.
fn retired_and_empty(
    population: &ReportPopulation,
    as_of: Date,
    row: &AccountBalanceRow,
    unprojected_cash: &[UnprojectedCash],
) -> bool {
    !unprojected_cash
        .iter()
        .any(|failure| failure.account == row.account)
        && population
            .accounts
            .iter()
            .any(|entry| entry.account == row.account && entry.retired_by(as_of))
        && row.cash.iter().all(|cash| cash.money.is_zero())
        && row
            .positions
            .iter()
            .all(|(_, quantity)| quantity.0.is_zero())
}

/// One currency's cash while the fold runs: the two kinds kept apart.
///
/// They are never added into one accumulator, because the number that would
/// come out is the one this report refuses to publish. Kept apart, each part
/// stays a sum of like figures and the shape at the end says which parts there
/// were.
#[derive(Debug, Clone, Copy)]
struct CashParts {
    balance: Option<Money>,
    movement: Option<Money>,
}

impl CashParts {
    const EMPTY: Self = Self {
        balance: None,
        movement: None,
    };

    fn add(&mut self, figure: CashFigure) -> Result<(), AssetSnapshotError> {
        if let Some(balance) = figure.balance() {
            Self::accumulate(&mut self.balance, balance)?;
        }
        if let Some(movement) = figure.movement() {
            Self::accumulate(&mut self.movement, movement)?;
        }
        Ok(())
    }

    fn accumulate(slot: &mut Option<Money>, money: Money) -> Result<(), AssetSnapshotError> {
        *slot = Some(match *slot {
            Some(sum) => sum.try_add(money)?,
            None => money,
        });
        Ok(())
    }

    /// The figure these parts make. `None` only where nothing was added, which
    /// the fold never produces: an accumulator is created by its first figure.
    fn finish(self) -> Option<CashFigure> {
        match (self.balance, self.movement) {
            (Some(balance), Some(movement)) => Some(CashFigure::Mixed { balance, movement }),
            (Some(balance), None) => Some(CashFigure::Balance(balance)),
            (None, Some(movement)) => Some(CashFigure::Movement(movement)),
            (None, None) => None,
        }
    }
}

/// One class's accumulator while the fold runs.
struct ClassAccumulator {
    accounts: Vec<AccountId>,
    totals: BTreeMap<CurrencyCode, CashParts>,
}

/// The exact half, grouped by the class the owner declared.
///
/// The whole is accumulated from the same per-account figures as the classes,
/// in the same pass, rather than from the class totals afterwards. Both are one
/// fold of one set of rows, which is the property commit 54fc437 bought; and
/// re-adding class totals would mean taking a `Mixed` class apart again to add
/// its halves to the right places, which is the same arithmetic written twice.
fn fold_cash(accounts: &[AssetAccount]) -> Result<CashSide, AssetSnapshotError> {
    // `None` sorts before `Some`, so the unstated group comes first: it is the
    // one the owner may still want to act on.
    let mut groups: BTreeMap<Option<String>, ClassAccumulator> = BTreeMap::new();
    let mut whole: BTreeMap<CurrencyCode, CashParts> = BTreeMap::new();
    for row in accounts {
        let entry = groups
            .entry(row.cash_class.clone())
            .or_insert_with(|| ClassAccumulator {
                accounts: Vec::new(),
                totals: BTreeMap::new(),
            });
        entry.accounts.push(row.account);
        for cash in &row.cash {
            let figure = CashFigure::for_account(*cash);
            entry
                .totals
                .entry(figure.currency())
                .or_insert(CashParts::EMPTY)
                .add(figure)?;
            whole
                .entry(figure.currency())
                .or_insert(CashParts::EMPTY)
                .add(figure)?;
        }
    }

    let classes = groups
        .into_iter()
        .map(|(cash_class, group)| CashClassTotal {
            cash_class,
            accounts: group.accounts,
            totals: group
                .totals
                .into_values()
                .filter_map(CashParts::finish)
                .collect(),
        })
        .collect();

    Ok(CashSide {
        classes,
        totals: whole.into_values().filter_map(CashParts::finish).collect(),
    })
}

/// The figure a decision offers, in the unit and currency the source quoted it
/// in, with the date it was for.
///
/// `None` is «this decision yields no figure», and it covers three cases that
/// are one case here: nothing was selected, the old rule's determination lost
/// the observation it was made from, and the selected candidate's own evidence
/// contradicts the basis recorded for it. The returns report refuses the third
/// for the same reason: a price whose unit is disputed is not a price.
fn quoted(decision: &PriceDecision) -> Option<(Dec, CurrencyCode, QuotationBasis, Date)> {
    match decision {
        PriceDecision::Selected(selected) => {
            if selected.candidate.basis_evidence_contradicts {
                return None;
            }
            Some((
                selected.candidate.price,
                selected.candidate.currency,
                selected.candidate.basis,
                selected.candidate.trade_date,
            ))
        }
        // §10.3 again: a price stated in the journal is money per unit by
        // definition, which is why this arm may name the basis and the arm
        // above may not.
        PriceDecision::LegacyDerived { price, .. } => price.as_ref().map(|price| {
            (
                price.price,
                price.currency,
                QuotationBasis::MoneyPerUnit,
                price.as_of,
            )
        }),
        PriceDecision::Uncovered(_) => None,
    }
}

/// Money per security, from a quote whose unit may not be money.
///
/// The clean conversion uses [`QuotationV1`], as returns does. Assets also
/// includes accrued coupon income for a proven clean MOEX bond quote; returns
/// retains its separate accrued-interest field. A failure leaves the holding
/// out of the total instead of inventing a figure.
struct PerUnitMarket<'a> {
    schedules: &'a BTreeMap<InstrumentId, BondSchedule>,
    accrued_observations: &'a BTreeMap<(InstrumentId, Venue, Date), PerUnitAmount>,
    fx: &'a FxTable,
}

fn money_per_unit(
    quote: (Dec, CurrencyCode, QuotationBasis, Date),
    decision: &PriceDecision,
    market: PerUnitMarket<'_>,
    instrument: InstrumentId,
    as_of: Date,
) -> Option<(Dec, CurrencyCode)> {
    let PerUnitMarket {
        schedules,
        accrued_observations,
        fx,
    } = market;
    let (price, currency, basis, _) = quote;
    let schedule = schedules.get(&instrument);
    let remaining_face: Option<PerUnitAmount> = match basis {
        QuotationBasis::PercentOfRemainingFace => Some(remaining_principal(schedule?, as_of).ok()?),
        QuotationBasis::MoneyPerUnit | QuotationBasis::Unknown => None,
    };
    let (clean, currency) = QuotationV1
        .money_per_unit(basis, price, currency, remaining_face)
        .ok()?;
    if basis != QuotationBasis::PercentOfRemainingFace {
        return Some((clean, currency));
    }
    let schedule = schedule?;
    let PriceDecision::Selected(selected) = decision else {
        return None;
    };
    if selected.candidate.basis_evidence != "iss:engines/stock/markets/bonds" {
        return None;
    }
    // A percentage is dimensionless, so the clean part is money in the face
    // currency. The holding settles in the instrument's settlement currency:
    // a substituted USD bond on TQCB quotes a percentage of its USD face but
    // settles in roubles, so the face component is converted at the official
    // rate. Uniform-currency bonds take the identity rate.
    let target = schedule
        .currency_roles
        .map_or(currency, |roles| roles.settlement);
    let convert = |amount: Dec, from: CurrencyCode| -> Option<Dec> {
        let rate = fx.rate(from, target, as_of)?;
        amount.checked_mul(rate).ok()
    };
    let clean = convert(clean, currency)?;
    let periods = &schedule.periods;
    let accrued = match AccruedInterestV1.accrued_per_unit(periods, as_of) {
        Ok(accrued) => accrued,
        Err(AccruedInterestError::CouponUndetermined) => {
            let PriceOrigin::Market { venue, .. } = &selected.candidate.origin else {
                return None;
            };
            let trade_date = selected.candidate.trade_date;
            if !same_accrual_period(periods, as_of, trade_date) {
                return None;
            }
            *accrued_observations.get(&(instrument, venue.clone(), trade_date))?
        }
        Err(_) => return None,
    };
    // Convert the accrued coupon from the currency its own source stated it
    // in, never from the face currency assumed for the clean part: TQCB
    // already states ACCINT in roubles while TQOD states it in dollars. Each
    // part is converted exactly once.
    let accrued = convert(accrued.value(), accrued.currency())?;
    Some((clean.checked_add(accrued).ok()?, target))
}

/// Whether `trade_date` belongs to the same half-open accrual period
/// `[period_start, accrual_end)` that covers `as_of`.
///
/// Prevents a Friday `ACCINT` observation from leaking into a weekend report
/// after a coupon period boundary when the new period's coupon is undetermined.
fn same_accrual_period(
    periods: &[crate::bond::AccrualPeriod],
    as_of: Date,
    trade_date: Date,
) -> bool {
    let mut covering = periods
        .iter()
        .filter(|period| period.period_start <= as_of && as_of < period.accrual_end);
    let Some(period) = covering.next() else {
        return false;
    };
    if covering.next().is_some() {
        return false;
    }
    period.period_start <= trade_date && trade_date < period.accrual_end
}

/// The market-dependent half, at the prices the policy selected.
fn fold_positions(
    accounts: &[AssetAccount],
    prices: &SnapshotPrices<'_>,
    as_of: Date,
    balances: Option<&Balances>,
    split_refusals: Vec<UnprojectedPosition>,
) -> Result<PositionsSide, AssetSnapshotError> {
    let mut incomparable: BTreeSet<_> = split_refusals
        .iter()
        .map(|failure| failure.key.instrument)
        .collect();
    if let Some(balances) = balances {
        for (key, quantity) in accounts.iter().flat_map(|row| &row.positions) {
            if !quantity.0.is_zero() && !balances.position_has_current_units(key) {
                incomparable.insert(key.instrument);
            }
        }
    }
    let mut quantities: BTreeMap<InstrumentId, Quantity> = BTreeMap::new();
    for row in accounts {
        for (key, quantity) in &row.positions {
            if incomparable.contains(&key.instrument) {
                continue;
            }
            let slot = quantities
                .entry(key.instrument)
                .or_insert_with(Quantity::zero);
            *slot = Quantity(slot.0.checked_add(quantity.0)?);
        }
    }

    let inputs = PriceInputs {
        board: prices.board,
        market: prices.market,
        source_priority: SourcePriorityVersion(prices.coordinate.source_priority_version),
    };
    let mut holdings = Vec::with_capacity(quantities.len());
    let mut totals: BTreeMap<CurrencyCode, CalcMoney> = BTreeMap::new();
    let mut oldest_price_date: Option<Date> = None;
    for (instrument, quantity) in quantities {
        let price = decide_price_in_units(
            inputs,
            &PriceQuery {
                instrument,
                as_of,
                knowledge_as_of: prices.coordinate.knowledge_as_of,
            },
            balances.and_then(|balances| balances.latest_split_boundary(instrument)),
        );
        let quote = quoted(&price);
        let value = match quote.and_then(|quote| {
            money_per_unit(
                quote,
                &price,
                PerUnitMarket {
                    schedules: prices.schedules,
                    accrued_observations: prices.accrued_observations,
                    fx: prices.fx,
                },
                instrument,
                as_of,
            )
        }) {
            Some((per_unit, currency)) => {
                let value = CalcMoney::new(per_unit, currency).checked_mul(quantity.0)?;
                add_calc(&mut totals, value)?;
                // Only a holding that reached the total moves this date: an
                // observation the report could not turn into money is behind no
                // figure, and dating the total by it would age the total for
                // nothing.
                let trade_date = quote.expect("a value came from a quote").3;
                oldest_price_date = Some(match oldest_price_date {
                    Some(known) if known <= trade_date => known,
                    _ => trade_date,
                });
                Some(value)
            }
            None => None,
        };
        holdings.push(HoldingValue {
            instrument,
            quantity,
            price,
            value,
        });
    }

    // An account with a real position fact has already been fully
    // synchronised — its composition is known, whatever it asserted before
    // — so the assertion is read for the accounts where `positions` is
    // still empty and nowhere else. This is the whole of how a full
    // synchronisation supersedes the assertion: no relation between the two
    // events, no retraction, just this condition.
    let mut stated_by_currency: BTreeMap<CurrencyCode, Vec<Money>> = BTreeMap::new();
    let mut stated = Vec::new();
    for row in accounts {
        if !row.positions.is_empty() {
            continue;
        }
        let Some(value) = row.stated_securities else {
            continue;
        };
        stated.push(StatedSecurities {
            account: row.account,
            amount: value.amount,
            as_of: value.as_of,
        });
        stated_by_currency
            .entry(value.amount.currency())
            .or_default()
            .push(value.amount);
    }
    let stated_totals = stated_by_currency
        .into_iter()
        .map(|(currency, amounts)| Money::sum(&amounts, currency))
        .collect::<Result<Vec<_>, _>>()?;

    Ok(PositionsSide {
        holdings,
        incomparable_instruments: incomparable.into_iter().collect(),
        split_refusals,
        accounts_without_position_facts: accounts
            .iter()
            .filter(|row| row.cash_class.is_none() && row.positions.is_empty())
            .map(|row| row.account)
            .collect(),
        stated,
        oldest_price_date,
        totals: totals.into_values().collect(),
        stated_totals,
    })
}

/// Both halves, per currency, for the currencies that have a whole.
///
/// Nothing is converted, so a currency present in only one half appears in the
/// whole as that half alone — which is the truth, and is why the halves stand
/// above this line rather than behind it.
///
/// A currency whose cash is not entirely balances is left out, and left out
/// **completely**: its positions do not appear here either. The reason is not
/// that the position half is in doubt — it is not — but that this list is a
/// list of wholes, and a currency's whole is exactly what is unknown while part
/// of its cash is movement from an unasserted start. A row carrying only the
/// position half would be a smaller wrong answer to the same question, and
/// [`PositionsSide::totals`] already states that half where it belongs.
fn fold_total(
    cash: &CashSide,
    positions: &PositionsSide,
    unprojected_cash: &[UnprojectedCash],
) -> Result<Vec<CalcMoney>, AssetSnapshotError> {
    let mut total: BTreeMap<CurrencyCode, CalcMoney> = BTreeMap::new();
    let mut without_a_whole: BTreeSet<CurrencyCode> = unprojected_cash
        .iter()
        .map(|failure| failure.currency)
        .collect();
    for figure in &cash.totals {
        match figure {
            CashFigure::Balance(money) => {
                if !without_a_whole.contains(&money.currency()) {
                    add_calc(
                        &mut total,
                        CalcMoney::new(money.to_calc_dec(), money.currency()),
                    )?;
                }
            }
            CashFigure::Movement(_) | CashFigure::Mixed { .. } => {
                without_a_whole.insert(figure.currency());
            }
        }
    }
    for money in &positions.totals {
        if !without_a_whole.contains(&money.currency()) {
            add_calc(&mut total, *money)?;
        }
    }
    // The owner's stated figures join the whole on the same terms as the
    // priced holdings beside them: this is what makes the account's total
    // come out right without inventing a composition, which is the reason
    // this whole feature exists. They are never summed into `positions.totals`
    // itself — see that field's own reasoning against `stated_totals`.
    for money in &positions.stated_totals {
        if !without_a_whole.contains(&money.currency()) {
            add_calc(
                &mut total,
                CalcMoney::new(money.to_calc_dec(), money.currency()),
            )?;
        }
    }
    Ok(total.into_values().collect())
}

fn add_calc(
    totals: &mut BTreeMap<CurrencyCode, CalcMoney>,
    money: CalcMoney,
) -> Result<(), AssetSnapshotError> {
    let slot = totals
        .entry(money.currency())
        .or_insert_with(|| CalcMoney::new(Dec::zero(), money.currency()));
    *slot = slot.checked_add(money)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contour::{ContourId, ContourVersion};
    use crate::money::PostedMinor;
    use crate::report::balances::{AccountBalanceRow, PeriodReports};
    use crate::report::population::{AccountStanding, PopulationAccount};
    use crate::retirement::RetirementRevision;
    use crate::valuation::{
        FxSource, InstrumentPrice, PriceKind, PriceOrigin, PriceQuality, SourceExecutability,
        UncoveredReason, Venue,
    };
    use std::sync::LazyLock;
    use time::macros::{date, datetime};
    use uuid::Uuid;

    const AS_OF: Date = date!(2026 - 01 - 31);

    /// No bond schedules. A `static` because [`SnapshotPrices`] borrows the map
    /// and a helper cannot lend out a local.
    static NO_SCHEDULES: BTreeMap<InstrumentId, BondSchedule> = BTreeMap::new();
    static NO_ACCRUED: BTreeMap<(InstrumentId, Venue, Date), PerUnitAmount> = BTreeMap::new();
    static NO_FX: LazyLock<FxTable> = LazyLock::new(|| FxTable::new(FxSource::OwnerSupplied));

    /// The inputs as they stand for an owner who has synced no market data:
    /// the journal's board and nothing else. What this report saw before the
    /// market channel reached it, and still sees when that channel is empty.
    fn journal_only(board: &PriceBoard) -> SnapshotPrices<'_> {
        SnapshotPrices {
            board,
            market: &[],
            schedules: &NO_SCHEDULES,
            accrued_observations: &NO_ACCRUED,
            fx: &NO_FX,
            coordinate: KnowledgeCoordinate::default(),
        }
    }

    fn account(index: u128) -> AccountId {
        AccountId(Uuid::from_u128(index))
    }

    fn instrument(index: u128) -> InstrumentId {
        InstrumentId(Uuid::from_u128(index + 500))
    }

    #[test]
    fn clean_bond_price_uses_as_of_principal_and_accrued_coupon() {
        use crate::bond::{AccrualPeriod, PrincipalReturn, offer::ScheduleCompleteness};
        use rust_decimal::Decimal;
        let number = |n: i64| Dec::new(Decimal::from(n));
        let id = instrument(1);
        let candidate = PriceCandidate {
            instrument: id,
            price: number(90),
            currency: CurrencyCode::Rub,
            basis: QuotationBasis::PercentOfRemainingFace,
            basis_evidence: "iss:engines/stock/markets/bonds".to_owned(),
            basis_evidence_contradicts: false,
            trade_date: date!(2026 - 01 - 10),
            observed_at: None,
            origin: PriceOrigin::Market {
                venue: Venue {
                    board: "TQOB".to_owned(),
                    session: 1,
                },
                kind: PriceKind::Close,
            },
            executability: SourceExecutability::Executable,
        };
        let board = PriceBoard::new();
        let market = [candidate];
        let decision = crate::valuation::decide_price(
            PriceInputs {
                board: &board,
                market: &market,
                source_priority: SourcePriorityVersion(1),
            },
            &PriceQuery {
                instrument: id,
                as_of: date!(2026 - 01 - 20),
                knowledge_as_of: datetime!(2026-02-01 0:00 UTC),
            },
        );
        let mut schedule = BondSchedule {
            initial_principal: Some(PerUnitAmount::new(number(1000), CurrencyCode::Rub)),
            principal_returns: vec![PrincipalReturn {
                repayment_date: date!(2026 - 01 - 15),
                share_percent: number(20),
            }],
            periods: vec![AccrualPeriod {
                period_start: date!(2026 - 01 - 10),
                accrual_end: date!(2026 - 01 - 30),
                payment_date: date!(2026 - 01 - 30),
                record_date: None,
                coupon_per_unit: Some(PerUnitAmount::new(number(40), CurrencyCode::Rub)),
            }],
            completeness: ScheduleCompleteness::Validated,
            ..Default::default()
        };
        let quote = quoted(&decision).expect("selected price");
        let mut schedules = BTreeMap::from([(id, schedule.clone())]);
        assert_eq!(
            money_per_unit(
                quote,
                &decision,
                PerUnitMarket {
                    schedules: &schedules,
                    accrued_observations: &BTreeMap::new(),
                    fx: &NO_FX,
                },
                id,
                date!(2026 - 01 - 20),
            ),
            Some((number(740), CurrencyCode::Rub))
        );
        schedule.periods[0].coupon_per_unit = None;
        schedules.insert(id, schedule);
        assert_eq!(
            money_per_unit(
                quote,
                &decision,
                PerUnitMarket {
                    schedules: &schedules,
                    accrued_observations: &BTreeMap::new(),
                    fx: &NO_FX,
                },
                id,
                date!(2026 - 01 - 20),
            ),
            None
        );
    }

    #[test]
    fn asset_totals_require_common_units_and_a_comparable_quote() {
        use crate::event::{
            Event,
            corporate_action::{CorporateAction, SplitRatio},
            kind::EventKind,
            test_support::event_with,
        };
        use crate::projection::{ProjectionContext, project_through};
        use crate::rules::{LotRuleVersion, RuleRegistry};
        let a = account(1);
        let b = account(2);
        let held = instrument(1);
        let before = AS_OF.previous_day().unwrap();
        let split = |account, after| {
            event_with(
                account,
                AS_OF,
                3,
                EventKind::CorporateAction {
                    action: CorporateAction::Split {
                        instrument: held,
                        effective_date: AS_OF,
                        ratio: SplitRatio::new(1, after).unwrap(),
                        identity: None,
                    },
                },
                vec![],
            )
        };
        let contour = crate::contour::ContourDefinition::new(
            ContourId(Uuid::from_u128(1)),
            ContourVersion(1),
            [a, b],
        );
        let rules = RuleRegistry::with_defaults();
        let context = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        let mut board = PriceBoard::new();
        board.record(InstrumentPrice {
            instrument: held,
            price: Dec::one(),
            currency: CurrencyCode::Rub,
            quality: PriceQuality::Executable,
            as_of: before,
        });
        let key_a = PositionKey {
            account: a,
            instrument: held,
        };
        let key_b = PositionKey {
            account: b,
            instrument: held,
        };
        let snapshot = |day, events: &[Event], units_a, units_b, prices| {
            let state = project_through(events, &context, day).unwrap();
            let mut first = row(a, vec![]);
            first.positions = vec![(key_a, quantity(units_a))];
            let mut second = row(b, vec![]);
            second.positions = vec![(key_b, quantity(units_b))];
            asset_snapshot_with_positions(
                day,
                &report(vec![first, second]),
                &BTreeMap::new(),
                prices,
                state.state(),
            )
            .unwrap()
        };
        let pre = snapshot(before, &[split(a, 10)], 2, 3, journal_only(&board));
        assert!(pre.positions.holdings[0].value.is_some());
        let mixed = snapshot(AS_OF, &[split(a, 10)], 20, 3, journal_only(&board));
        assert!(mixed.positions.holdings.is_empty());
        assert_eq!(mixed.positions.incomparable_instruments, [held]);
        assert_eq!(mixed.accounts[1].positions[0].1, quantity(3));
        let conflicting = snapshot(
            AS_OF,
            &[split(a, 10), split(b, 11)],
            20,
            33,
            journal_only(&board),
        );
        assert!(conflicting.positions.holdings.is_empty());
        assert_eq!(conflicting.positions.incomparable_instruments, [held]);
        let matched = snapshot(
            AS_OF,
            &[split(a, 10), split(b, 10)],
            20,
            30,
            journal_only(&board),
        );
        assert_eq!(matched.positions.holdings[0].quantity, quantity(50));
        assert_eq!(
            matched.positions.holdings[0].price,
            PriceDecision::Uncovered(UncoveredReason::IncompatibleUnits)
        );
        let quote = PriceCandidate {
            instrument: held,
            price: Dec::one(),
            currency: CurrencyCode::Rub,
            basis: QuotationBasis::MoneyPerUnit,
            basis_evidence: "iss:engines/stock/markets/shares".to_owned(),
            basis_evidence_contradicts: false,
            trade_date: AS_OF,
            observed_at: None,
            origin: PriceOrigin::Market {
                venue: Venue {
                    board: "TQBR".to_owned(),
                    session: 1,
                },
                kind: PriceKind::Close,
            },
            executability: SourceExecutability::Executable,
        };
        let current = snapshot(
            AS_OF,
            &[split(a, 10), split(b, 10)],
            20,
            30,
            SnapshotPrices {
                market: &[quote],
                ..journal_only(&board)
            },
        );
        assert!(current.positions.holdings[0].value.is_some());
    }

    fn rub(minor: i64) -> Money {
        Money::new(PostedMinor::new(minor), CurrencyCode::Rub)
    }

    fn usd(minor: i64) -> Money {
        Money::new(PostedMinor::new(minor), CurrencyCode::Usd)
    }

    fn asserted(money: Money) -> AccountCash {
        AccountCash {
            money,
            opening: OpeningIncorporation::Incorporated,
        }
    }

    fn unasserted(money: Money) -> AccountCash {
        AccountCash {
            money,
            opening: OpeningIncorporation::Unincorporated,
        }
    }

    /// The figure a total of asserted rows folds to.
    const fn balance(money: Money) -> CashFigure {
        CashFigure::Balance(money)
    }

    fn row(account: AccountId, cash: Vec<AccountCash>) -> AccountBalanceRow {
        AccountBalanceRow {
            account,
            cash,
            reconciliation: Vec::new(),
            positions: Vec::new(),
            period_reports: PeriodReports::Calculated,
            stated_securities: None,
        }
    }

    fn report(accounts: Vec<AccountBalanceRow>) -> BalancesReport {
        let population = ReportPopulation {
            contour: ContourId(Uuid::from_u128(1)),
            version: ContourVersion(1),
            retirement_revision: RetirementRevision::NONE,
            accounts: accounts
                .iter()
                .map(|row| PopulationAccount {
                    account: row.account,
                    title: format!("Account {}", row.account.inner()),
                    institution: None,
                    standing: AccountStanding::Covered,
                    retirement: None,
                })
                .collect(),
        };
        BalancesReport {
            accounts,
            negative_cash: Vec::new(),
            unprojected_cash: Vec::new(),
            population,
        }
    }

    fn classes(pairs: &[(AccountId, &str)]) -> BTreeMap<AccountId, String> {
        pairs
            .iter()
            .map(|(account, code)| (*account, (*code).to_owned()))
            .collect()
    }

    fn quantity(units: i64) -> Quantity {
        Quantity(Dec::new(units.into()))
    }

    fn position(account: AccountId, instrument: InstrumentId) -> PositionKey {
        PositionKey {
            account,
            instrument,
        }
    }

    fn priced(board: &mut PriceBoard, instrument: InstrumentId, minor: i64, as_of: Date) {
        board.record(InstrumentPrice {
            instrument,
            price: Dec::new(minor.into()),
            currency: CurrencyCode::Rub,
            quality: PriceQuality::PreviousClose,
            as_of,
        });
    }

    fn total_in(totals: &[CalcMoney], currency: CurrencyCode) -> Dec {
        totals
            .iter()
            .find(|money| money.currency() == currency)
            .map_or_else(Dec::zero, CalcMoney::value)
    }

    /// Mark one of the report's accounts as retired on a date.
    ///
    /// Written against the manifest rather than through a second map, because
    /// the manifest is where the fold reads it: one statement, so the rows a
    /// snapshot publishes and the accounts it names cannot disagree about which
    /// products still exist.
    fn retire(report: &mut BalancesReport, account: AccountId, effective_on: Date) {
        for entry in &mut report.population.accounts {
            if entry.account == account {
                entry.retirement = Some(effective_on);
            }
        }
        report.population.retirement_revision = report.population.retirement_revision.successor();
    }

    /// The case the declaration exists for: a closed product stops appearing as
    /// a zero-balance shell.
    ///
    /// The account keeps its standing — it is still inside the contour, which is
    /// what keeps the movement that emptied it internal and the interest it paid
    /// an earning — and it is still named by the population. What goes is the
    /// row, and with it the class the row was the only member of.
    #[test]
    fn a_retired_account_that_holds_nothing_leaves_the_snapshot_but_not_the_population() {
        let live = account(10);
        let closed = account(11);
        let mut report = report(vec![
            row(live, vec![asserted(rub(1_000))]),
            row(closed, vec![asserted(rub(0))]),
        ]);
        retire(&mut report, closed, date!(2026 - 01 - 10));

        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &classes(&[(live, "card_account"), (closed, "deposit")]),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        assert_eq!(
            snapshot
                .accounts
                .iter()
                .map(|row| row.account)
                .collect::<Vec<_>>(),
            vec![live],
            "the closed product still has a row"
        );
        assert_eq!(
            snapshot
                .cash
                .classes
                .iter()
                .map(|class| class.cash_class.clone())
                .collect::<Vec<_>>(),
            vec![Some("card_account".to_owned())],
            "the class whose only member closed is still reported"
        );
        assert!(
            snapshot
                .population
                .accounts
                .iter()
                .any(|entry| entry.account == closed
                    && entry.standing == AccountStanding::Covered
                    && entry.retirement == Some(date!(2026 - 01 - 10))),
            "the population stopped naming the account it still folded"
        );
    }

    /// Suppression removes a line and never a figure.
    ///
    /// The property that makes the whole feature safe to switch on: only a row
    /// every one of whose figures is zero may be dropped, and such a row adds
    /// zero to every total. So the same month, retired and not retired, states
    /// the same money.
    #[test]
    fn retiring_an_empty_account_moves_no_number() {
        let live = account(10);
        let closed = account(11);
        let rows = vec![
            row(live, vec![asserted(rub(1_000)), asserted(usd(250))]),
            row(closed, vec![asserted(rub(0)), asserted(usd(0))]),
        ];
        let before = asset_snapshot(
            AS_OF,
            &report(rows.clone()),
            &BTreeMap::new(),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        let mut report = report(rows);
        retire(&mut report, closed, date!(2026 - 01 - 10));
        let after = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        assert_eq!(after.cash.totals, before.cash.totals);
        assert_eq!(after.total, before.total);
        assert_eq!(after.positions.totals, before.positions.totals);
    }

    /// **Retirement must not hide money.** An account the owner retired that
    /// still holds something keeps its row, its class membership and its place
    /// in every total, and the register says why it is still there.
    ///
    /// The two halves are exact complements — a retired account either has no
    /// row or has one and a caveat — so neither a suppression that swallowed a
    /// balance nor a row nobody could explain is reachable.
    #[test]
    fn a_retired_account_that_still_holds_money_keeps_its_row_and_earns_a_caveat() {
        let closed = account(11);
        let mut report = report(vec![row(closed, vec![asserted(rub(20_000))])]);
        retire(&mut report, closed, date!(2026 - 01 - 10));

        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &classes(&[(closed, "deposit")]),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        assert_eq!(
            snapshot.cash.totals,
            vec![balance(rub(20_000))],
            "a retirement changed a published total"
        );
        assert_eq!(snapshot.accounts.len(), 1);
        let confidence = snapshot.confidence();
        assert!(
            confidence
                .caveats()
                .iter()
                .any(|caveat| caveat.kind() == CaveatKind::RetiredAccountNotEmpty
                    && caveat.subject() == CaveatSubject::Account(closed)),
            "the row stands and nothing says why: {:?}",
            confidence.caveats()
        );
    }

    /// A position is money too. Cash of zero is not enough to drop the row.
    #[test]
    fn a_retired_account_still_holding_a_position_keeps_its_row() {
        let closed = account(11);
        let held = instrument(1);
        let mut only = row(closed, vec![asserted(rub(0))]);
        only.positions = vec![(position(closed, held), quantity(3))];
        let mut report = report(vec![only]);
        retire(&mut report, closed, date!(2026 - 01 - 10));

        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        assert_eq!(snapshot.accounts.len(), 1, "a holding was suppressed");
        assert_eq!(snapshot.positions.holdings.len(), 1);
        assert!(
            snapshot
                .confidence()
                .caveats()
                .iter()
                .any(|caveat| caveat.kind() == CaveatKind::RetiredAccountNotEmpty)
        );
    }

    /// A snapshot taken before the date the product ceased is unchanged.
    ///
    /// The declaration is effective-dated, and the report it changes is taken
    /// `as_of` a date: a retirement declared today must not rewrite what the
    /// owner held in a month when the product was still open.
    #[test]
    fn a_snapshot_before_the_effective_date_is_unchanged() {
        let closed = account(11);
        let rows = vec![row(closed, vec![asserted(rub(0))])];
        let mut report = report(rows);
        retire(&mut report, closed, date!(2026 - 02 - 10));

        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        assert_eq!(snapshot.accounts.len(), 1, "the row went before its date");
        assert!(
            snapshot
                .confidence()
                .caveats()
                .iter()
                .all(|caveat| caveat.kind() != CaveatKind::RetiredAccountNotEmpty),
            "a caveat about a product that had not ceased yet"
        );
    }

    /// A zero movement from an unasserted start is dropped with the row.
    ///
    /// The deliberate looseness, tested so that the decision is visible rather
    /// than incidental: a deposit opened and closed inside one imported month
    /// is anchored by nothing, so demanding an asserted opening would mean the
    /// declaration almost never fired. What is dropped is still a row of zeros.
    #[test]
    fn a_retired_account_whose_movement_nets_to_zero_is_dropped() {
        let closed = account(11);
        let mut report = report(vec![row(closed, vec![unasserted(rub(0))])]);
        retire(&mut report, closed, date!(2026 - 01 - 10));

        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        assert!(snapshot.accounts.is_empty());
        assert!(snapshot.cash.classes.is_empty());
    }

    /// The complement, and the one that would let a retirement hide a hole: a
    /// deposit whose principal predates the imported interval sums to movement
    /// that is not zero, and the row stays.
    #[test]
    fn a_retired_account_whose_movement_is_not_zero_stays_visible() {
        let closed = account(11);
        let mut report = report(vec![row(closed, vec![unasserted(rub(-20_000))])]);
        retire(&mut report, closed, date!(2026 - 01 - 10));

        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        assert_eq!(snapshot.accounts.len(), 1);
        assert_eq!(
            snapshot.cash.totals,
            vec![CashFigure::Movement(rub(-20_000))]
        );
    }

    /// The invariant the whole module exists for: the class totals and the
    /// per-account rows are one fold, so the totals cannot disagree with the
    /// rows they claim to summarise. Summing the published rows by hand must
    /// reproduce the published totals exactly — for every class and for the
    /// whole.
    #[test]
    fn every_total_is_the_sum_of_the_rows_it_summarises() {
        let deposit = account(10);
        let savings = account(11);
        let unstated = account(12);
        let report = report(vec![
            row(deposit, vec![asserted(rub(150_000))]),
            row(savings, vec![asserted(rub(40_000)), asserted(usd(2_500))]),
            row(unstated, vec![asserted(rub(700))]),
        ]);
        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &classes(&[(deposit, "deposit"), (savings, "savings")]),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        for class in &snapshot.cash.classes {
            for total in &class.totals {
                let rows: Vec<Money> = snapshot
                    .accounts
                    .iter()
                    .filter(|row| class.accounts.contains(&row.account))
                    .flat_map(|row| row.cash.iter().map(|cash| cash.money))
                    .filter(|money| money.currency() == total.currency())
                    .collect();
                assert_eq!(
                    balance(Money::sum(&rows, total.currency()).expect("sum")),
                    *total,
                    "class {:?} in {:?}",
                    class.cash_class,
                    total.currency()
                );
            }
        }

        for total in &snapshot.cash.totals {
            let rows: Vec<Money> = snapshot
                .accounts
                .iter()
                .flat_map(|row| row.cash.iter().map(|cash| cash.money))
                .filter(|money| money.currency() == total.currency())
                .collect();
            assert_eq!(
                balance(Money::sum(&rows, total.currency()).expect("sum")),
                *total
            );
        }
    }

    /// An account whose class the owner has not stated is its own group. It is
    /// never folded into a default one, which would put his money under a
    /// heading he never chose.
    #[test]
    fn an_undeclared_class_is_its_own_group_and_never_a_default() {
        let stated = account(10);
        let unstated = account(11);
        let report = report(vec![
            row(stated, vec![asserted(rub(100_000))]),
            row(unstated, vec![asserted(rub(300))]),
        ]);
        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &classes(&[(stated, "deposit")]),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        let groups: Vec<Option<&str>> = snapshot
            .cash
            .classes
            .iter()
            .map(|class| class.cash_class.as_deref())
            .collect();
        assert_eq!(groups, vec![None, Some("deposit")]);
        let not_stated = &snapshot.cash.classes[0];
        assert_eq!(not_stated.accounts, vec![unstated]);
        assert_eq!(not_stated.totals, vec![balance(rub(300))]);
    }

    /// The two halves are stated apart and the whole is stated after them. The
    /// cash half must not move when a quote does, and the position half must
    /// carry the date its price was for.
    #[test]
    fn the_two_halves_are_separate_and_the_whole_is_their_sum() {
        let broker = account(10);
        let held = instrument(1);
        let mut rows = row(broker, vec![asserted(rub(5_000))]);
        rows.positions = vec![(position(broker, held), quantity(10))];
        let report = report(vec![rows]);

        let mut board = PriceBoard::new();
        priced(&mut board, held, 200, date!(2026 - 01 - 29));
        let snapshot = asset_snapshot(AS_OF, &report, &BTreeMap::new(), journal_only(&board))
            .expect("snapshot");

        assert_eq!(snapshot.cash.totals, vec![balance(rub(5_000))]);
        assert_eq!(
            total_in(&snapshot.positions.totals, CurrencyCode::Rub),
            Dec::new(2_000.into())
        );
        assert_eq!(
            snapshot.positions.oldest_price_date,
            Some(date!(2026 - 01 - 29)),
            "the price date is stated with the half it moves"
        );
        // 5000 minor units of RUB is 50.00, plus 2000 of quoted value.
        assert_eq!(
            total_in(&snapshot.total, CurrencyCode::Rub),
            Dec::new(2_050.into())
        );
    }

    /// A holding no quote covers is absent from the total rather than valued at
    /// zero, and the register names it. Zero would be a number the owner could
    /// add up.
    #[test]
    fn an_unpriced_holding_is_absent_from_the_total_and_is_a_caveat() {
        let broker = account(10);
        let priced_one = instrument(1);
        let unpriced = instrument(2);
        let mut rows = row(broker, Vec::new());
        rows.positions = vec![
            (position(broker, priced_one), quantity(3)),
            (position(broker, unpriced), quantity(7)),
        ];
        let report = report(vec![rows]);

        let mut board = PriceBoard::new();
        priced(&mut board, priced_one, 100, date!(2026 - 01 - 30));
        let snapshot = asset_snapshot(AS_OF, &report, &BTreeMap::new(), journal_only(&board))
            .expect("snapshot");

        let missing = snapshot
            .positions
            .holdings
            .iter()
            .find(|holding| holding.instrument == unpriced)
            .expect("the unpriced holding is still listed");
        assert_eq!(missing.quantity, quantity(7));
        assert_eq!(
            missing.price,
            PriceDecision::Uncovered(UncoveredReason::NoObservation),
            "the report says why, not merely that it could not"
        );
        assert!(missing.value.is_none(), "absent, never zero");
        assert_eq!(
            total_in(&snapshot.positions.totals, CurrencyCode::Rub),
            Dec::new(300.into()),
            "only the priced holding is in the total"
        );

        let confidence = snapshot.confidence();
        assert!(!confidence.complete());
        let caveat = confidence
            .caveats()
            .iter()
            .find(|caveat| caveat.kind() == CaveatKind::HoldingNotValued)
            .expect("a caveat names the unvalued holding");
        assert_eq!(caveat.subject(), CaveatSubject::Instrument(unpriced));
        assert_eq!(caveat.see(), "positions.holdings[].value");
    }

    /// A quantity that reaches the same instrument through two accounts is one
    /// holding: «how much is invested» is a question about the instrument, and
    /// two rows for it would let a reader add the same money twice.
    #[test]
    fn one_instrument_held_in_two_accounts_is_one_holding() {
        let first = account(10);
        let second = account(11);
        let held = instrument(1);
        let mut left = row(first, Vec::new());
        left.positions = vec![(position(first, held), quantity(4))];
        let mut right = row(second, Vec::new());
        right.positions = vec![(position(second, held), quantity(6))];
        let report = report(vec![left, right]);

        let mut board = PriceBoard::new();
        priced(&mut board, held, 10, date!(2026 - 01 - 20));
        let snapshot = asset_snapshot(AS_OF, &report, &BTreeMap::new(), journal_only(&board))
            .expect("snapshot");

        assert_eq!(snapshot.positions.holdings.len(), 1);
        assert_eq!(snapshot.positions.holdings[0].quantity, quantity(10));
    }

    /// The oldest price behind the total is the one reported: the total is only
    /// as fresh as its weakest link, and a summary naming the newest date would
    /// read as if the whole half were that fresh.
    #[test]
    fn the_price_date_reported_is_the_oldest_one_behind_the_total() {
        let broker = account(10);
        let fresh = instrument(1);
        let stale = instrument(2);
        let mut rows = row(broker, Vec::new());
        rows.positions = vec![
            (position(broker, fresh), quantity(1)),
            (position(broker, stale), quantity(1)),
        ];
        let report = report(vec![rows]);

        let mut board = PriceBoard::new();
        priced(&mut board, fresh, 100, date!(2026 - 01 - 30));
        priced(&mut board, stale, 100, date!(2026 - 01 - 05));
        let snapshot = asset_snapshot(AS_OF, &report, &BTreeMap::new(), journal_only(&board))
            .expect("snapshot");

        assert_eq!(
            snapshot.positions.oldest_price_date,
            Some(date!(2026 - 01 - 05))
        );
    }

    /// A class anchored in one currency and not in another says so per
    /// currency. The single `opening` word this replaced could not: it said
    /// `unasserted` for the whole class, which understated the currency that
    /// was anchored.
    ///
    /// The unanchored figure is still folded in. Leaving it out would make the
    /// total quietly smaller, which is the worse of the two failures.
    #[test]
    fn a_class_says_per_currency_which_of_its_figures_are_anchored() {
        let savings = account(10);
        let report = report(vec![row(
            savings,
            vec![asserted(rub(1_000)), unasserted(usd(400))],
        )]);
        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &classes(&[(savings, "savings")]),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        assert_eq!(
            snapshot.cash.classes[0].totals,
            vec![
                CashFigure::Balance(rub(1_000)),
                CashFigure::Movement(usd(400))
            ]
        );
        assert_eq!(snapshot.cash.totals, snapshot.cash.classes[0].totals);

        let confidence = snapshot.confidence();
        assert!(!confidence.complete());
        let caveat = confidence
            .caveats()
            .iter()
            .find(|caveat| caveat.kind() == CaveatKind::RunningCashSum)
            .expect("a running sum is a caveat");
        assert_eq!(
            caveat.subject(),
            CaveatSubject::AccountCurrency {
                account: savings,
                currency: CurrencyCode::Usd,
            }
        );
    }

    /// The case the class total exists to get right: two accounts in one class
    /// and one currency, one anchored and one not.
    ///
    /// Their sum is neither a balance nor a movement — a stock added to a flow
    /// — so no sum is published. Both parts are, each a sum of like figures,
    /// and the reader who wants one number performs the addition knowing what
    /// he is adding.
    #[test]
    fn a_class_whose_members_disagree_publishes_both_parts_and_no_sum() {
        let anchored = account(10);
        let adrift = account(11);
        let report = report(vec![
            row(anchored, vec![asserted(rub(1_000))]),
            row(adrift, vec![unasserted(rub(400))]),
        ]);
        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &classes(&[(anchored, "savings"), (adrift, "savings")]),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        let mixed = CashFigure::Mixed {
            balance: rub(1_000),
            movement: rub(400),
        };
        assert_eq!(snapshot.cash.classes[0].totals, vec![mixed]);
        assert_eq!(snapshot.cash.totals, vec![mixed]);
        // Nothing anywhere in the answer states 1400: that figure is what the
        // shape refuses.
        assert_eq!(mixed.balance(), Some(rub(1_000)));
        assert_eq!(mixed.movement(), Some(rub(400)));
    }

    /// A currency whose cash is not entirely balances has no whole, so it has
    /// no entry in `total` — not even for the position half, which is exact.
    /// The list is a list of wholes, and half of one is a smaller wrong answer
    /// to the same question.
    #[test]
    fn a_currency_without_an_anchor_has_no_entry_in_the_whole() {
        let adrift = account(10);
        let held = instrument(1);
        let mut rows = row(adrift, vec![unasserted(rub(5_000))]);
        rows.positions = vec![(position(adrift, held), quantity(10))];
        let report = report(vec![rows]);

        let mut board = PriceBoard::new();
        priced(&mut board, held, 200, date!(2026 - 01 - 29));
        let snapshot = asset_snapshot(AS_OF, &report, &BTreeMap::new(), journal_only(&board))
            .expect("snapshot");

        assert_eq!(snapshot.cash.totals, vec![CashFigure::Movement(rub(5_000))]);
        assert_eq!(
            total_in(&snapshot.positions.totals, CurrencyCode::Rub),
            Dec::new(2_000.into()),
            "the position half still states what it knows"
        );
        assert!(
            snapshot.total.is_empty(),
            "no whole exists while the cash is movement from an unknown start: {:?}",
            snapshot.total
        );
    }

    /// A total that silently omits an account is worse than no total, so the
    /// population's caveats travel with the snapshot and an incomplete
    /// population is never a complete answer.
    #[test]
    fn a_total_over_an_incomplete_population_never_reads_as_complete() {
        let covered = account(10);
        let mut report = report(vec![row(covered, vec![asserted(rub(1_000))])]);
        report.population.accounts.push(PopulationAccount {
            account: account(11),
            title: "Elsewhere".into(),
            institution: None,
            standing: AccountStanding::OutsideUndecided,
            retirement: None,
        });
        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        let confidence = snapshot.confidence();
        assert_eq!(confidence.goal(), ReportGoal::AssetSnapshot);
        assert!(!confidence.complete());
        assert!(
            confidence
                .caveats()
                .iter()
                .any(|caveat| caveat.kind() == CaveatKind::AccountInNoScope)
        );
    }

    /// The shape that may read as complete, so the assertions above are not
    /// passing because nothing ever does.
    #[test]
    fn a_whole_population_of_asserted_priced_holdings_is_complete() {
        let broker = account(10);
        let held = instrument(1);
        let mut rows = row(broker, vec![asserted(rub(1_000))]);
        rows.positions = vec![(position(broker, held), quantity(2))];
        let report = report(vec![rows]);

        let mut board = PriceBoard::new();
        priced(&mut board, held, 50, date!(2026 - 01 - 31));
        let snapshot = asset_snapshot(AS_OF, &report, &BTreeMap::new(), journal_only(&board))
            .expect("snapshot");

        let confidence = snapshot.confidence();
        assert!(confidence.complete(), "{:?}", confidence.caveats());
    }

    fn market_quote(instrument: InstrumentId, minor: i64, trade_date: Date) -> PriceCandidate {
        PriceCandidate {
            instrument,
            price: Dec::new(minor.into()),
            currency: CurrencyCode::Rub,
            basis: QuotationBasis::MoneyPerUnit,
            basis_evidence: "market:board".to_owned(),
            basis_evidence_contradicts: false,
            trade_date,
            observed_at: Some(datetime!(2026 - 01 - 31 18:00 UTC)),
            origin: PriceOrigin::Market {
                venue: Venue {
                    board: "MAIN".to_owned(),
                    session: 1,
                },
                kind: PriceKind::LegalClose,
            },
            executability: SourceExecutability::Executable,
        }
    }

    /// The reason this report was given a market channel: an owner who never
    /// entered a valuation event still owns something, and a synced quote says
    /// what it was worth. Before this, his securities half was caveats.
    #[test]
    fn a_market_quote_values_a_holding_the_journal_never_priced() {
        let broker = account(10);
        let held = instrument(1);
        let mut rows = row(broker, Vec::new());
        rows.positions = vec![(position(broker, held), quantity(4))];
        let report = report(vec![rows]);

        let board = PriceBoard::new();
        let market = [market_quote(held, 250, date!(2026 - 01 - 30))];
        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            SnapshotPrices {
                board: &board,
                market: &market,
                schedules: &NO_SCHEDULES,
                accrued_observations: &NO_ACCRUED,
                fx: &NO_FX,
                coordinate: KnowledgeCoordinate {
                    knowledge_as_of: datetime!(2026 - 02 - 01 12:00 UTC),
                    source_priority_version: 1,
                    valuation_policy_version: 1,
                },
            },
        )
        .expect("snapshot");

        let holding = &snapshot.positions.holdings[0];
        let selected = holding.price.selected().expect("a market quote was chosen");
        assert!(matches!(
            selected.candidate.origin,
            PriceOrigin::Market { .. }
        ));
        assert_eq!(
            total_in(&snapshot.positions.totals, CurrencyCode::Rub),
            Dec::new(1_000.into())
        );
        assert!(snapshot.confidence().complete());
    }

    /// Broadening the price source must not turn «I do not know» into a number.
    /// A quote the valuation policy refuses as too old leaves the holding out
    /// of the total — where the returns report has always left it — and the
    /// refusal keeps its reason.
    #[test]
    fn a_quote_past_the_maximum_age_values_nothing_and_says_why() {
        let broker = account(10);
        let held = instrument(1);
        let mut rows = row(broker, Vec::new());
        rows.positions = vec![(position(broker, held), quantity(4))];
        let report = report(vec![rows]);

        let mut board = PriceBoard::new();
        priced(&mut board, held, 250, date!(2025 - 06 - 02));
        let snapshot = asset_snapshot(AS_OF, &report, &BTreeMap::new(), journal_only(&board))
            .expect("snapshot");

        let holding = &snapshot.positions.holdings[0];
        assert_eq!(
            holding.price,
            PriceDecision::Uncovered(UncoveredReason::TooOld)
        );
        assert!(holding.value.is_none(), "absent, never zero");
        assert!(snapshot.positions.totals.is_empty());
        assert_eq!(snapshot.positions.oldest_price_date, None);
        assert!(
            snapshot
                .confidence()
                .caveats()
                .iter()
                .any(|caveat| caveat.kind() == CaveatKind::HoldingNotValued)
        );
    }

    /// A percentage of face value is not roubles. Without the schedule that
    /// says what the face value now is, the number cannot become money, and
    /// multiplying it by the quantity would publish a figure off by orders of
    /// magnitude with nothing marking it.
    #[test]
    fn a_percent_of_face_quote_without_a_schedule_values_nothing() {
        let broker = account(10);
        let held = instrument(1);
        let mut rows = row(broker, Vec::new());
        rows.positions = vec![(position(broker, held), quantity(4))];
        let report = report(vec![rows]);

        let board = PriceBoard::new();
        let mut quote = market_quote(held, 98, date!(2026 - 01 - 30));
        quote.basis = QuotationBasis::PercentOfRemainingFace;
        let market = [quote];
        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            SnapshotPrices {
                board: &board,
                market: &market,
                schedules: &NO_SCHEDULES,
                accrued_observations: &NO_ACCRUED,
                fx: &NO_FX,
                coordinate: KnowledgeCoordinate {
                    knowledge_as_of: datetime!(2026 - 02 - 01 12:00 UTC),
                    source_priority_version: 1,
                    valuation_policy_version: 1,
                },
            },
        )
        .expect("snapshot");

        let holding = &snapshot.positions.holdings[0];
        assert!(
            holding.price.selected().is_some(),
            "the quote was selected; it is the unit that is missing"
        );
        assert!(holding.value.is_none(), "absent, never 98 times four");
        assert!(snapshot.positions.totals.is_empty());
        assert!(
            snapshot
                .confidence()
                .caveats()
                .iter()
                .any(|caveat| caveat.kind() == CaveatKind::HoldingNotValued)
        );
    }

    fn stated(minor: i64, as_of: Date) -> StatedSecuritiesValue {
        StatedSecuritiesValue {
            amount: rub(minor),
            as_of,
        }
    }

    fn row_with_stated(
        account: AccountId,
        cash: Vec<AccountCash>,
        value: StatedSecuritiesValue,
    ) -> AccountBalanceRow {
        let mut built = row(account, cash);
        built.stated_securities = Some(value);
        built
    }

    /// `iaam-k3gh.11`'s whole reason for existing: the field agent's need was
    /// the account's total coming out right without inventing a composition,
    /// and this is that total, made of an owner-asserted figure that is never
    /// silently mistaken for cash.
    #[test]
    fn a_stated_securities_value_reaches_the_account_total_without_entering_cash() {
        let broker = account(10);
        let report = report(vec![row_with_stated(
            broker,
            Vec::new(),
            stated(50_000_000, date!(2026 - 01 - 15)),
        )]);
        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        assert!(
            snapshot.cash.totals.is_empty(),
            "a stated securities value must never enter the cash dimension: {:?}",
            snapshot.cash.totals
        );
        assert_eq!(
            snapshot.positions.stated,
            vec![StatedSecurities {
                account: broker,
                amount: rub(50_000_000),
                as_of: date!(2026 - 01 - 15),
            }]
        );
        assert_eq!(
            total_in(&snapshot.positions.totals, CurrencyCode::Rub),
            Dec::zero(),
            "the priced-holdings total is untouched by an assertion"
        );
        assert_eq!(
            snapshot.positions.stated_totals,
            vec![rub(50_000_000)],
            "the assertion is stated apart from the priced-holdings total"
        );
        assert_eq!(
            total_in(&snapshot.total, CurrencyCode::Rub),
            Dec::new(500_000.into()),
            "the account's total is right without a composition"
        );
    }

    /// The report says what the figure is, not merely what it is worth: a
    /// caveat names it as an assertion, and the coverage gap it stands in for
    /// keeps firing beside it.
    #[test]
    fn a_stated_value_is_named_as_an_assertion_and_does_not_silence_the_coverage_gap() {
        let broker = account(10);
        let report = report(vec![row_with_stated(
            broker,
            Vec::new(),
            stated(50_000_000, date!(2026 - 01 - 15)),
        )]);
        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            journal_only(&PriceBoard::new()),
        )
        .expect("snapshot");

        let confidence = snapshot.confidence();
        assert!(
            confidence.caveats().iter().any(|caveat| caveat.kind()
                == CaveatKind::SecuritiesValueAsserted
                && caveat.subject() == CaveatSubject::Account(broker)),
            "no caveat says the total rests on an assertion: {:?}",
            confidence.caveats()
        );
        assert!(
            confidence
                .caveats()
                .iter()
                .any(|caveat| caveat.kind() == CaveatKind::PositionFactsMissing
                    && caveat.subject() == CaveatSubject::Account(broker)),
            "the composition is still unknown, and the older caveat must keep saying so: {:?}",
            confidence.caveats()
        );
    }

    /// The mechanism a full synchronisation uses to supersede the assertion:
    /// presence of a real position, not a link between the two events. The
    /// assertion stops contributing the moment the account carries one,
    /// however recently it was dated.
    #[test]
    fn a_full_position_synchronisation_supersedes_the_stated_value() {
        let broker = account(10);
        let held = instrument(1);
        let mut synced = row_with_stated(
            broker,
            Vec::new(),
            stated(50_000_000, date!(2026 - 01 - 15)),
        );
        synced.positions = vec![(position(broker, held), quantity(4))];
        let report = report(vec![synced]);

        let mut board = PriceBoard::new();
        priced(&mut board, held, 250, date!(2026 - 01 - 30));
        let snapshot = asset_snapshot(AS_OF, &report, &BTreeMap::new(), journal_only(&board))
            .expect("snapshot");

        assert!(
            snapshot.positions.stated.is_empty(),
            "a real position must retire the assertion: {:?}",
            snapshot.positions.stated
        );
        assert!(snapshot.positions.stated_totals.is_empty());
        assert!(
            snapshot
                .confidence()
                .caveats()
                .iter()
                .all(|caveat| caveat.kind() != CaveatKind::SecuritiesValueAsserted),
            "a superseded assertion must not still be named as active"
        );
        // The echo on the row states the raw fact regardless — it is the
        // fold that stops reading it, not the row that stops carrying it.
        assert_eq!(
            snapshot.accounts[0].stated_securities,
            Some(stated(50_000_000, date!(2026 - 01 - 15)))
        );
        assert_eq!(
            total_in(&snapshot.positions.totals, CurrencyCode::Rub),
            Dec::new(1_000.into()),
            "the priced position, not the retired assertion, is the total now"
        );
    }

    #[test]
    fn floater_uses_published_accint_observation_when_coupon_is_undetermined() {
        let broker = account(10);
        let floater = instrument(70);
        let mut rows = row(broker, Vec::new());
        rows.positions = vec![(position(broker, floater), quantity(5))];
        let report = report(vec![rows]);

        let venue = Venue {
            board: "TQOB".to_owned(),
            session: 3,
        };
        let trade_date = date!(2026 - 01 - 30);
        let mut quote = market_quote(floater, 98, trade_date);
        quote.basis = QuotationBasis::PercentOfRemainingFace;
        quote.basis_evidence = "iss:engines/stock/markets/bonds".to_owned();
        quote.origin = PriceOrigin::Market {
            venue: venue.clone(),
            kind: crate::valuation::PriceKind::Close,
        };
        let market = [quote];

        let schedule = BondSchedule {
            periods: vec![crate::bond::AccrualPeriod {
                period_start: date!(2026 - 01 - 01),
                accrual_end: date!(2026 - 04 - 01),
                payment_date: date!(2026 - 04 - 01),
                record_date: None,
                coupon_per_unit: None,
            }],
            principal_returns: vec![crate::bond::PrincipalReturn {
                repayment_date: date!(2026 - 04 - 01),
                share_percent: Dec::new(100.into()),
            }],
            initial_principal: Some(PerUnitAmount::new(Dec::new(1000.into()), CurrencyCode::Rub)),
            completeness: crate::bond::offer::ScheduleCompleteness::Validated,
            ..BondSchedule::default()
        };
        let schedules = BTreeMap::from([(floater, schedule)]);
        let board = PriceBoard::new();
        let coordinate = KnowledgeCoordinate {
            knowledge_as_of: datetime!(2026 - 02 - 01 12:00 UTC),
            source_priority_version: 1,
            valuation_policy_version: 1,
        };

        // Without ACCINT observation: stays unvalued (None).
        let without_accint = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            SnapshotPrices {
                board: &board,
                market: &market,
                schedules: &schedules,
                accrued_observations: &NO_ACCRUED,
                fx: &NO_FX,
                coordinate,
            },
        )
        .expect("snapshot without accint");
        assert!(without_accint.positions.holdings[0].value.is_none());

        // With matching ACCINT observation: valued as (clean + accint) * qty.
        let accint = PerUnitAmount::new(
            Dec::new(rust_decimal::Decimal::from_str_exact("12.50").unwrap()),
            CurrencyCode::Rub,
        );
        let accrued_observations = BTreeMap::from([((floater, venue, trade_date), accint)]);
        let with_accint = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            SnapshotPrices {
                board: &board,
                market: &market,
                schedules: &schedules,
                accrued_observations: &accrued_observations,
                fx: &NO_FX,
                coordinate,
            },
        )
        .expect("snapshot with accint");
        // 5 * (98% * 1000 + 12.50) = 5 * 992.50 = 4962.50 RUB
        assert_eq!(
            with_accint.positions.holdings[0].value,
            Some(CalcMoney::new(
                Dec::new(rust_decimal::Decimal::from_str_exact("4962.50").unwrap()),
                CurrencyCode::Rub,
            ))
        );

        // Across a coupon period boundary: Friday's ACCINT from the elapsed
        // period must NOT leak into a Saturday report in the new period whose
        // coupon is undetermined.
        let boundary_schedule = BondSchedule {
            periods: vec![
                crate::bond::AccrualPeriod {
                    period_start: date!(2025 - 08 - 01),
                    accrual_end: AS_OF,
                    payment_date: AS_OF,
                    record_date: None,
                    coupon_per_unit: Some(PerUnitAmount::new(
                        Dec::new(rust_decimal::Decimal::from_str_exact("45.00").unwrap()),
                        CurrencyCode::Rub,
                    )),
                },
                crate::bond::AccrualPeriod {
                    period_start: AS_OF,
                    accrual_end: date!(2026 - 08 - 01),
                    payment_date: date!(2026 - 08 - 01),
                    record_date: None,
                    coupon_per_unit: None,
                },
            ],
            principal_returns: vec![crate::bond::PrincipalReturn {
                repayment_date: date!(2026 - 08 - 01),
                share_percent: Dec::new(100.into()),
            }],
            initial_principal: Some(PerUnitAmount::new(Dec::new(1000.into()), CurrencyCode::Rub)),
            completeness: crate::bond::offer::ScheduleCompleteness::Validated,
            ..BondSchedule::default()
        };
        let boundary_schedules = BTreeMap::from([(floater, boundary_schedule)]);
        let cross_boundary = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            SnapshotPrices {
                board: &board,
                market: &market,
                schedules: &boundary_schedules,
                accrued_observations: &accrued_observations,
                fx: &NO_FX,
                coordinate,
            },
        )
        .expect("cross-boundary snapshot");
        assert!(
            cross_boundary.positions.holdings[0].value.is_none(),
            "prior-period ACCINT must not leak across a coupon period boundary"
        );
    }

    #[test]
    fn indexed_bond_values_using_indexed_principal_plus_accrued() {
        let broker = account(10);
        let linker = instrument(71);
        let mut rows = row(broker, Vec::new());
        rows.positions = vec![(position(broker, linker), quantity(10))];
        let report = report(vec![rows]);

        let trade_date = date!(2026 - 01 - 30);
        let mut quote = market_quote(linker, 93, trade_date);
        quote.price = Dec::new(rust_decimal::Decimal::from_str_exact("93.057").unwrap());
        quote.basis = QuotationBasis::PercentOfRemainingFace;
        quote.basis_evidence = "iss:engines/stock/markets/bonds".to_owned();
        let market = [quote];

        let schedule = BondSchedule {
            periods: vec![crate::bond::AccrualPeriod {
                period_start: date!(2026 - 01 - 01),
                accrual_end: date!(2026 - 07 - 01),
                payment_date: date!(2026 - 07 - 01),
                record_date: None,
                coupon_per_unit: Some(PerUnitAmount::new(
                    Dec::new(rust_decimal::Decimal::from_str_exact("22.13").unwrap()),
                    CurrencyCode::Rub,
                )),
            }],
            principal_returns: vec![crate::bond::PrincipalReturn {
                repayment_date: date!(2026 - 07 - 01),
                share_percent: Dec::new(100.into()),
            }],
            initial_principal: Some(PerUnitAmount::new(Dec::new(1000.into()), CurrencyCode::Rub)),
            indexed_principal: Some(PerUnitAmount::new(
                Dec::new(rust_decimal::Decimal::from_str_exact("1784.9").unwrap()),
                CurrencyCode::Rub,
            )),
            completeness: crate::bond::offer::ScheduleCompleteness::Validated,
            ..BondSchedule::default()
        };
        let schedules = BTreeMap::from([(linker, schedule)]);
        let board = PriceBoard::new();
        let snapshot = asset_snapshot(
            AS_OF,
            &report,
            &BTreeMap::new(),
            SnapshotPrices {
                board: &board,
                market: &market,
                schedules: &schedules,
                accrued_observations: &NO_ACCRUED,
                fx: &NO_FX,
                coordinate: KnowledgeCoordinate {
                    knowledge_as_of: datetime!(2026 - 02 - 01 12:00 UTC),
                    source_priority_version: 1,
                    valuation_policy_version: 1,
                },
            },
        )
        .expect("indexed bond snapshot");

        let value = snapshot.positions.holdings[0]
            .value
            .expect("indexed bond must be valued");
        assert_eq!(value.currency(), CurrencyCode::Rub);
        // Clean per unit = 93.057% * 1784.9 = 1660.974393, > 16000 for 10 units
        // (well above unindexed 9305.7 for 10 units).
        assert!(value.value().inner() > rust_decimal::Decimal::from(16_600));
    }

    #[test]
    fn usd_face_bond_converts_clean_and_ruble_accrued_each_exactly_once() {
        use crate::bond::{AccrualPeriod, offer::ScheduleCompleteness};
        use crate::instrument::CurrencyRoles;
        use rust_decimal::Decimal;

        let dec = |text: &str| Dec::new(Decimal::from_str_exact(text).unwrap());
        let id = instrument(1);
        let venue = Venue {
            board: "TQCB".to_owned(),
            session: 3,
        };
        let candidate = PriceCandidate {
            instrument: id,
            price: dec("90"),
            // TQCB states its percentage quote in roubles (CURRENCYID=SUR);
            // the percentage is dimensionless and multiplies the USD face.
            currency: CurrencyCode::Rub,
            basis: QuotationBasis::PercentOfRemainingFace,
            basis_evidence: "iss:engines/stock/markets/bonds".to_owned(),
            basis_evidence_contradicts: false,
            trade_date: date!(2026 - 01 - 20),
            observed_at: None,
            origin: PriceOrigin::Market {
                venue: venue.clone(),
                kind: PriceKind::Close,
            },
            executability: SourceExecutability::Executable,
        };
        let board = PriceBoard::new();
        let market = [candidate];
        let decision = crate::valuation::decide_price(
            PriceInputs {
                board: &board,
                market: &market,
                source_priority: SourcePriorityVersion(1),
            },
            &PriceQuery {
                instrument: id,
                as_of: date!(2026 - 01 - 20),
                knowledge_as_of: datetime!(2026-02-01 0:00 UTC),
            },
        );
        let quote = quoted(&decision).expect("selected price");
        let fx = FxTable::new(FxSource::CbrOfficial).with_rate(
            CurrencyCode::Usd,
            CurrencyCode::Rub,
            date!(2026 - 01 - 20),
            dec("80"),
        );
        let schedule = BondSchedule {
            initial_principal: Some(PerUnitAmount::new(dec("1000"), CurrencyCode::Usd)),
            periods: vec![AccrualPeriod {
                period_start: date!(2026 - 01 - 10),
                accrual_end: date!(2026 - 01 - 30),
                payment_date: date!(2026 - 01 - 30),
                record_date: None,
                coupon_per_unit: None,
            }],
            currency_roles: Some(CurrencyRoles {
                denomination: CurrencyCode::Usd,
                settlement: CurrencyCode::Rub,
                quote: CurrencyCode::Rub,
            }),
            completeness: ScheduleCompleteness::Validated,
            ..BondSchedule::default()
        };
        let schedules = BTreeMap::from([(id, schedule)]);
        let observed = BTreeMap::from([(
            (id, venue, date!(2026 - 01 - 20)),
            PerUnitAmount::new(dec("5260.423232"), CurrencyCode::Rub),
        )]);
        // 90% of 1000 USD = 900 USD -> 72,000 RUB at 80, plus the 5,260.423232
        // RUB ACCINT exactly once. Treating ACCINT as USD would convert it
        // again and add 420,833.86 RUB instead.
        assert_eq!(
            money_per_unit(
                quote,
                &decision,
                PerUnitMarket {
                    schedules: &schedules,
                    accrued_observations: &observed,
                    fx: &fx,
                },
                id,
                date!(2026 - 01 - 20),
            ),
            Some((dec("77260.423232"), CurrencyCode::Rub))
        );
    }

    #[test]
    fn unprojected_cash_omits_its_currency_from_total_keeps_retired_account_and_warns() {
        use crate::ids::EventId;
        use crate::projection::balances::{CashFailure, UnprojectedCash};
        use crate::retirement::RetirementRevision;

        let retired = account(1);
        let healthy = account(2);
        let as_of = date!(2026 - 01 - 20);
        let bond = InstrumentId::new_random();
        let population = ReportPopulation {
            contour: ContourId(Uuid::from_u128(1)),
            version: ContourVersion(1),
            retirement_revision: RetirementRevision::NONE.successor(),
            accounts: vec![
                PopulationAccount {
                    account: retired,
                    title: "Retired Bond".to_owned(),
                    institution: None,
                    standing: AccountStanding::Covered,
                    retirement: Some(date!(2026 - 01 - 10)),
                },
                PopulationAccount {
                    account: healthy,
                    title: "Healthy".to_owned(),
                    institution: None,
                    standing: AccountStanding::Covered,
                    retirement: None,
                },
            ],
        };
        let balances = BalancesReport {
            accounts: vec![
                AccountBalanceRow {
                    account: retired,
                    cash: Vec::new(),
                    reconciliation: Vec::new(),
                    positions: Vec::new(),
                    period_reports: PeriodReports::Calculated,
                    stated_securities: None,
                },
                AccountBalanceRow {
                    account: healthy,
                    cash: vec![AccountCash {
                        money: Money::new(PostedMinor::new(50_000), CurrencyCode::Rub),
                        opening: OpeningIncorporation::Incorporated,
                    }],
                    reconciliation: Vec::new(),
                    positions: Vec::new(),
                    period_reports: PeriodReports::Calculated,
                    stated_securities: None,
                },
            ],
            negative_cash: Vec::new(),
            unprojected_cash: vec![UnprojectedCash {
                account: retired,
                currency: CurrencyCode::Rub,
                event: EventId::new_random(),
                instrument: bond,
                reason: CashFailure::AccruedInterestUnknown,
            }],
            population,
        };
        let board = PriceBoard::new();
        let schedules = BTreeMap::new();
        let accrued = BTreeMap::new();
        let fx = FxTable::new(crate::valuation::FxSource::OwnerSupplied);
        let snapshot = asset_snapshot(
            as_of,
            &balances,
            &BTreeMap::new(),
            SnapshotPrices {
                board: &board,
                market: &[],
                schedules: &schedules,
                accrued_observations: &accrued,
                fx: &fx,
                coordinate: KnowledgeCoordinate {
                    knowledge_as_of: time::macros::datetime!(2026-01-20 12:00 UTC),
                    source_priority_version: 1,
                    valuation_policy_version: 1,
                },
            },
        )
        .expect("snapshot");

        assert!(snapshot.total.is_empty(), "RUB total must be omitted");
        assert!(
            snapshot.accounts.iter().any(|row| row.account == retired),
            "retired account with unprojected cash must not be hidden as empty"
        );
        let confidence = snapshot.confidence();
        assert!(!confidence.complete());
        assert!(confidence.caveats().iter().any(|caveat| {
            caveat.kind() == CaveatKind::CashNotProjected
                && caveat.subject()
                    == CaveatSubject::AccountCurrency {
                        account: retired,
                        currency: CurrencyCode::Rub,
                    }
        }));
    }
}
