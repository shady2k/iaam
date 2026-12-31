//! What would have to be true for a report's figures to be complete, and which
//! of those things are not.
//!
//! Every fact this module publishes is already published somewhere in the
//! report it summarises. `population.known_account_coverage`,
//! `accounts[].cash[].kind` and the rest are each correct and each in the right
//! place; the difficulty reported from a run through the whole flow was that a
//! reader had to reconstruct "how much of this answer do I believe" from four
//! fields in three shapes, and a reader who stopped at the numbers got a
//! confident wrong impression. So this is a **register**, published first, of the specific
//! things the report is silent or partial about.
//!
//! **There is no score.** No number, no percentage, no grade. A confidence
//! figure is an opinion the owner cannot check, which is exactly what
//! `PairingEvidenceDto` refused to publish and for the same reason: what is
//! published here is a list of caveats, each naming one thing and the field
//! that shows it.
//!
//! **This is never a second source of truth.** A [`Caveat`] carries a kind, the
//! subject it is about, and a pointer to the field of the same response that
//! states the fact in full. Its prose is a constant of its kind, not a sentence
//! assembled from figures: a summary that restated an amount could restate it
//! wrongly, and then the report would contradict itself.
//!
//! **A caveat names the call that would close it.** [`CaveatKind::closed_by`]
//! is the operation, or the two operations, this API publishes that act on that
//! kind of gap — empty where nothing does. Before it, the only join was by
//! [`ReportGoal`]: a caller read `complete: false` and had to fetch the
//! outstanding-work queue and filter it by goal, which answers "what stands
//! between me and this whole report" and not "what removes this line". An
//! external agent read the register and still went hunting through separate
//! sections. The names it points at are [`crate::operation::OperationKey`],
//! owned by the core and resolved by the transport against the completed
//! contract, so the register and the queue cannot name different calls for the
//! same remedy — see that module for why the vocabulary is not the queue's.
//!
//! **It is computed here, beside the numbers.** A register assembled by the
//! transport can disagree with the report it summarises — the same failure the
//! architecture guard caught when a cash fold was written outside the core. The
//! derivations live in [`super::balances`], [`super::population`], and in the
//! two free functions below, all folding the values the report itself
//! publishes.

use crate::goal::ReportGoal;
use crate::ids::{AccountId, InstrumentId};
use crate::money::{CurrencyCode, Money};
use crate::operation::OperationKey;
use crate::projection::money_flow::{MoneyFlow, MoneyFlowError};
use crate::returns::ReturnsReport;

use super::population::ReportPopulation;

/// One thing a report's figures do not account for.
///
/// A closed set, and deliberately so: every kind is derived from a computation
/// the report already performs. Nothing here runs a fold of its own — a caveat
/// that computed its own evidence would be the second source of truth this
/// register exists not to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CaveatKind {
    /// One of the owner's accounts is outside this report and in no scope at
    /// all. Nobody has ruled on whether it belongs.
    AccountInNoScope,
    /// One of the owner's accounts is outside this report because he placed it
    /// in a scope of his own. Something has ruled on where it belongs; nothing
    /// has ruled that it does not belong here.
    AccountInAnotherScope,
    /// One of the owner's accounts is outside this report because he ruled it
    /// outside every scope and said why. The omission is his decision, and it
    /// is still an omission.
    AccountRuledOutside,
    /// A cash figure accumulated from a start nothing asserts, so it is a
    /// running sum and not a balance.
    RunningCashSum,
    /// A cash balance could not be reconstructed because a bond trade lacked
    /// accrued coupon interest.
    CashNotProjected,
    /// §11 refuses one account's period reports.
    PeriodReportsRefused,
    /// Cash movements the six flow quantities do not decompose.
    UndecomposedMovements,
    /// An account whose own cash change the six flow quantities do not explain.
    UnexplainedCashChange,
    /// A position no price covers, so it is absent from the portfolio value.
    UnpricedPosition,
    /// A holding the asset snapshot could value from no quote, so it is absent
    /// from that report's position half.
    ///
    /// Distinct from [`Self::UnpricedPosition`] only in where the fact is
    /// stated: [`Self::see`] is a constant of the kind, so a kind belongs to
    /// the field it points at, and the two reports publish the same silence in
    /// two different places.
    HoldingNotValued,
    /// An account that may hold securities has no position fact in the
    /// journal, so the report cannot tell whether securities were not imported.
    PositionFactsMissing,
    /// Part of an account's securities figure is a value the owner stated
    /// directly, with no composition, rather than a valuation this system
    /// derived from a quote (`iaam-k3gh.11`).
    SecuritiesValueAsserted,
    /// An account the owner has retired still shows something in the snapshot,
    /// so its row and its class membership stand.
    ///
    /// **The rule that makes retirement safe, published.** A retired account's
    /// row is dropped only where every one of its figures is zero — so a
    /// retirement removes a line and never moves a number — and this is what
    /// the report says when it could not drop one. Without it, a reader who
    /// knows an account is retired and finds it in the rows has to work out
    /// whether the suppression is broken or the account still holds money.
    ///
    /// It is a caveat and not a refusal, because the two facts it sits between
    /// are both legitimate: the owner says the product ceased, and the journal
    /// says something is still on it. Which of the two is wrong is his to
    /// decide — and the usual answer is that neither is, because the journal is
    /// merely short of the opening the movements were measured from.
    /// [`Self::closed_by`] names a call for each of those three readings.
    RetiredAccountNotEmpty,
    /// The portfolio value at the report date could not be computed.
    TerminalValueNotComputed,
    /// The rate of return could not be computed.
    ReturnNotComputed,
    /// A movement on a covered broker account was left out of the
    /// contribution figures because the journal does not say enough to place
    /// it in either column.
    UnresolvedContribution,
}

impl CaveatKind {
    /// Every kind, in declaration order.
    ///
    /// Iterated by the guard that resolves [`Self::closed_by`] against the
    /// published contract: a table checked for the kinds someone remembered to
    /// list is a table with a hole in it exactly where the mistake is.
    pub const ALL: [Self; 16] = [
        Self::AccountInNoScope,
        Self::AccountInAnotherScope,
        Self::AccountRuledOutside,
        Self::RunningCashSum,
        Self::CashNotProjected,
        Self::PeriodReportsRefused,
        Self::UndecomposedMovements,
        Self::UnexplainedCashChange,
        Self::UnpricedPosition,
        Self::HoldingNotValued,
        Self::PositionFactsMissing,
        Self::SecuritiesValueAsserted,
        Self::RetiredAccountNotEmpty,
        Self::TerminalValueNotComputed,
        Self::ReturnNotComputed,
        Self::UnresolvedContribution,
    ];

    /// The machine-readable name carried to a caller.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::AccountInNoScope => "account_in_no_scope",
            Self::AccountInAnotherScope => "account_in_another_scope",
            Self::AccountRuledOutside => "account_ruled_outside",
            Self::RunningCashSum => "running_cash_sum",
            Self::CashNotProjected => "cash_not_projected",
            Self::PeriodReportsRefused => "period_reports_refused",
            Self::UndecomposedMovements => "undecomposed_movements",
            Self::UnexplainedCashChange => "unexplained_cash_change",
            Self::UnpricedPosition => "unpriced_position",
            Self::HoldingNotValued => "holding_not_valued",
            Self::PositionFactsMissing => "position_facts_missing",
            Self::SecuritiesValueAsserted => "securities_value_asserted",
            Self::RetiredAccountNotEmpty => "retired_account_not_empty",
            Self::TerminalValueNotComputed => "terminal_value_not_computed",
            Self::ReturnNotComputed => "return_not_computed",
            Self::UnresolvedContribution => "unresolved_contribution",
        }
    }

    /// The field of the same response that states this fact in full.
    ///
    /// A path through the published answer, in the notation the report's own
    /// documentation already uses for one: `[]` stands for every element of an
    /// array, and the caveat's subject says which element. It is a property of
    /// the kind rather than a string a caller passes, so a caveat cannot be
    /// built pointing somewhere the fact is not.
    #[must_use]
    pub const fn see(self) -> &'static str {
        match self {
            Self::AccountInNoScope | Self::AccountInAnotherScope | Self::AccountRuledOutside => {
                "population.outside[]"
            }
            Self::RunningCashSum => "accounts[].cash[].kind",
            Self::CashNotProjected => "unprojected_cash[]",
            Self::PeriodReportsRefused => "accounts[].period_reports",
            Self::UndecomposedMovements => "currencies[].not_decomposed.by_account[]",
            Self::UnexplainedCashChange => "unexplained[]",
            Self::UnpricedPosition => "data_quality.position_coverage.uncovered[]",
            Self::HoldingNotValued => "positions.holdings[].value",
            Self::PositionFactsMissing => "positions.accounts_without_position_facts",
            Self::SecuritiesValueAsserted => "positions.stated[]",
            Self::RetiredAccountNotEmpty => "accounts[]",
            Self::TerminalValueNotComputed => "terminal_value",
            Self::ReturnNotComputed => "xirr_pre_tax",
            Self::UnresolvedContribution => "unresolved[]",
        }
    }

    /// The operations this API publishes that act on this kind of gap.
    ///
    /// The other half of [`Self::see`]. `see` says where to check the fact;
    /// this says what to call about it, so a caller holding a report with
    /// caveats needs neither a second request nor a filter of its own. It is a
    /// property of the kind for the reason `see` is: a caveat built pointing at
    /// a remedy of the caller's choosing could point at one that does nothing.
    ///
    /// **Empty means nothing in this API acts on it**, and never "not yet
    /// decided". The match is exhaustive over a closed set, so a twelfth kind
    /// does not compile until someone has answered this question for it, and
    /// `&[]` is that answer written down rather than the question unasked. The
    /// same arrangement, and the same reason, as `ReportGoals::NONE` on the
    /// queue's `ActionKind::goals` — which is where the empty entries below are
    /// confirmed rather than guessed.
    ///
    /// It does not promise that one call removes the whole caveat. A caveat is
    /// one line per account, currency or instrument, and closing it may take
    /// more than one fact; what is promised is that the operation named is
    /// addressed to this state and that the transport can resolve it. `see`
    /// remains the check.
    ///
    /// Each entry is what the queue does about the same state, not what the
    /// caveat's prose suggests:
    ///
    /// - `AccountInNoScope` — the two resolutions `account_scope_undecided`
    ///   publishes, in its order: place the account in a contour, or rule it
    ///   deliberately outside and say why. Both close this line, and the second
    ///   closes it by producing a different one: the disposition it records
    ///   moves the account to `AccountRuledOutside`. For one wave it did not —
    ///   the population read contour membership and nothing else, so the owner
    ///   made the call this table named, was answered `200`, and the caveat
    ///   saying nobody had ruled stood over his ruling.
    /// - `AccountInAnotherScope` — one only. The account is already in a
    ///   contour of the owner's, so there is nothing to rule outside; what
    ///   closes the caveat is adding it to the contour **this** report was
    ///   folded over, which is a new version of that contour.
    /// - `AccountRuledOutside` — the same one, and the same reason read from
    ///   the other end: the owner has already ruled, so `record_account_scope`
    ///   has nothing left to record, and the only call that would put this
    ///   account's money into these figures is adding it to the contour they
    ///   were folded over. Naming it is not advice that he should. This column
    ///   answers "what call acts on this line", and for a decision he is
    ///   entitled to keep for good the answer is still not `&[]` — which would
    ///   say no call reaches it.
    /// - `RunningCashSum` — a §10.7 reconstructed opening, recorded through
    ///   `submit_operations`, is what makes the number right: its `opening_cash`
    ///   event has a leg, so the starting state is incorporated into the fold.
    ///   `record_owner_balance` is deliberately not named here. It writes a
    ///   legless `ControlAssertion`, which
    ///   [`crate::reconciliation::OpeningAnchors`] reads only as evidence that
    ///   reconciliation may compare a source claim against the fold. It does
    ///   not change the number or close the caveat. On a deposit whose principal
    ///   was never imported, offering that assertion would respell the movement
    ///   as a balance while leaving it at minus the principal.
    /// - `UndecomposedMovements` — a category rule. It is the only operation
    ///   addressed to this state and it does not reach all of it: category
    ///   assignment is never consulted for a transfer that left the contour, so
    ///   the transfer half of the same total has no remedy at all. The queue
    ///   splits the aggregate into two items for that reason; the caveat is per
    ///   account and currency and cannot, which is why the promise above is the
    ///   narrow one.
    /// - `PeriodReportsRefused` — nothing. §11 refuses the period on an open
    ///   negative-cash span the journal does not explain, and no call in this
    ///   API asserts a classification for one.
    /// - `UnexplainedCashChange` — nothing, and the queue says so in as many
    ///   words: the residual is an aggregate over one account and one currency
    ///   that names no event, every correction is addressed to an event the
    ///   caller names, so `unexplained_residual` is published `Blocked`.
    /// - `UnpricedPosition`, `HoldingNotValued` — nothing. No quote exists at
    ///   or before the report date, and this API records prices from sources
    ///   rather than accepting a value for a holding; a call that let one be
    ///   supplied to close a caveat would be the invented number the whole
    ///   register exists to refuse.
    /// - `RetiredAccountNotEmpty` — three, in the order the owner should read
    ///   them, and each one is a different thing being untrue.
    ///
    ///   `ingest_operations` is first because it is the ordinary answer: the
    ///   journal is **short**. A deposit whose principal predates the imported
    ///   months has movements that do not sum to zero, and what makes them sum
    ///   to zero is a §10.7 reconstructed opening — an `opening_cash` operation
    ///   recorded through this call. The retirement then removes the row on its
    ///   own, because the suppression is unconditional over an all-zero row.
    ///
    ///   `submit_corrections` is second: the journal is **wrong**, and a fact
    ///   recorded on the account should stop counting. It acts on an event the
    ///   owner names, which is why it cannot be first — in the ordinary case
    ///   the event that would settle this is the one that is missing.
    ///
    ///   `record_account_retirement` is last, and it is here as the
    ///   **withdrawal**: the product had not in fact ceased on the date he
    ///   named. Recording a second retirement over one that stands is refused,
    ///   so this key can only mean the other direction of its route — and
    ///   `iaam-bhu3` is what happens when that is not said. This entry stood
    ///   first for a wave, and an agent that had just retired an account read it
    ///   as «do that again».
    ///
    ///   None of the three is advice about which is right: this column answers
    ///   "what call reaches this line", and a state with three legitimate
    ///   resolutions names all three, as `account_in_no_scope` names both of
    ///   its two.
    /// - `TerminalValueNotComputed`, `ReturnNotComputed` — nothing, for the
    ///   reason above: both are absent *because* something they are derived
    ///   from is, and the caveat for that thing stands beside them.
    #[must_use]
    pub const fn closed_by(self) -> &'static [OperationKey] {
        match self {
            Self::AccountInNoScope => &[
                OperationKey::AddContourVersion,
                OperationKey::RecordAccountScope,
            ],
            Self::AccountInAnotherScope => &[OperationKey::AddContourVersion],
            // Membership was long the only call that reached this line's own
            // state — the owner has already ruled, so the scope call has
            // nothing left to record — but "he ruled it outside every scope"
            // and "he never in fact created it" are different sentences, and
            // this line could answer only the first. `RetractAccount` answers
            // the second: an empty account ruled outside every scope is
            // exactly the state a mistaken creation leaves behind, and it
            // closes this line by removing the account from the population
            // rather than moving it inside a contour. It is refused, as
            // membership never is, wherever the account carries a business
            // fact.
            Self::AccountRuledOutside => &[
                OperationKey::AddContourVersion,
                OperationKey::RetractAccount,
            ],
            Self::RunningCashSum => &[OperationKey::SubmitOperations],
            Self::RetiredAccountNotEmpty => &[
                OperationKey::SubmitOperations,
                OperationKey::SubmitCorrections,
                OperationKey::RecordAccountRetirement,
            ],
            Self::UndecomposedMovements => &[OperationKey::CreateCategoryRule],
            Self::PeriodReportsRefused
            | Self::CashNotProjected
            | Self::UnexplainedCashChange
            | Self::UnpricedPosition
            | Self::HoldingNotValued
            | Self::TerminalValueNotComputed
            | Self::ReturnNotComputed
            | Self::UnresolvedContribution => &[],
            // A full position synchronisation is `SubmitOperations` for both:
            // it is what makes `positions.accounts_without_position_facts`
            // stop naming the account, and the same act is what makes
            // `positions.stated[]` stop naming it too — the presence of a
            // real position is what retires the owner's stated figure, per
            // `EventKind::StatedSecuritiesValue`'s own doc comment.
            Self::PositionFactsMissing | Self::SecuritiesValueAsserted => {
                &[OperationKey::SubmitOperations]
            }
        }
    }

    /// What this kind means, in one sentence.
    ///
    /// A constant of the kind, with nothing interpolated into it. The register
    /// summarises; the amounts, dates and names live at [`Self::see`], and a
    /// sentence here that restated one could restate it wrongly.
    #[must_use]
    pub const fn detail(self) -> &'static str {
        match self {
            Self::AccountInNoScope => {
                "This account is outside the report and in no scope at all: nobody has ruled on whether its money belongs in these figures, so its absence is an open question and not a decision."
            }
            Self::AccountInAnotherScope => {
                "This account is outside the report because it sits in another scope the owner drew. He has said where it belongs; he has not said it does not belong here."
            }
            Self::AccountRuledOutside => {
                "This account is outside the report because the owner ruled it outside every scope and gave a reason. The figures are partial by his decision, and still partial."
            }
            Self::RunningCashSum => {
                "Nothing asserts what this account held in this currency before its first recorded movement, so the figure is the movement since an unknown start and is not a balance."
            }
            Self::CashNotProjected => {
                "Accrued coupon interest was not reported for a bond trade in this account and currency, so the cash figure is omitted rather than computed with zero substituted."
            }
            Self::PeriodReportsRefused => {
                "The perimeter refuses this account's period reports (§11). Its observed cash and positions are stated, and the economics of the period behind them are not reconstructed."
            }
            Self::UndecomposedMovements => {
                "Cash moved on this account in this currency that the six quantities do not decompose, so the split by category does not account for all of it."
            }
            Self::UnexplainedCashChange => {
                "This account's own cash change over the interval is not explained by the six quantities: the interval's figures and the account's movement disagree."
            }
            Self::UnpricedPosition => {
                "No price covers this position at the report date, so it is absent from the portfolio value rather than valued at zero."
            }
            Self::HoldingNotValued => {
                "The journal holds no quote for this instrument at or before the report date, so the holding is absent from the position half of the snapshot rather than valued at zero."
            }
            Self::PositionFactsMissing => {
                "This account may hold securities, but the journal has no position fact for it, so the report cannot distinguish an empty holding from securities that were never imported. The candidate is an account whose cash class the owner has never declared, because a declared class is a cash-only class: stating that this one is a card account or a deposit answers the question as surely as importing the holdings does."
            }
            Self::SecuritiesValueAsserted => {
                "Part of this account's securities figure is a value the owner stated directly, with no instrument and no composition — not a valuation this system derived from a quote. A later full position synchronisation replaces it: once the account carries a real position, this figure is no longer read."
            }
            Self::RetiredAccountNotEmpty => {
                "The owner has retired this account, and the snapshot still shows a figure for it, so its row and its class membership stand. A retirement never hides money: a retired account's row is dropped only where every one of its figures is zero."
            }
            Self::TerminalValueNotComputed => {
                "The portfolio value at the report date could not be computed, so every figure derived from it is absent rather than approximate."
            }
            Self::ReturnNotComputed => {
                "The rate of return could not be computed. No figure was substituted for it."
            }
            Self::UnresolvedContribution => {
                "A movement on this broker account was left out of the contribution figures: it is an internal transfer whose far account the journal does not name, two broker legs may be one unconfirmed transfer, or a broker sync reported a coverage gap. The line's reason says which."
            }
        }
    }
}

/// What one caveat is about.
///
/// Identifiers, not names: the field at [`CaveatKind::see`] carries the title,
/// the amount and the dates, and repeating them here would make the register a
/// second copy of what it points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CaveatSubject {
    /// The answer as a whole. Used where the fact is not about one account or
    /// one instrument — a figure the report declined to compute.
    Report,
    Account(AccountId),
    /// A cash figure is per account **and** currency, and so is an opening
    /// assertion; a caveat about one that named only the account would send the
    /// reader to the wrong row.
    AccountCurrency {
        account: AccountId,
        currency: CurrencyCode,
    },
    Instrument(InstrumentId),
}

/// One specific, checkable thing the report's figures do not account for.
///
/// Two fields, because that is all a caveat is: which kind of gap, and what it
/// is about. The sentence and the pointer are constants of the kind, so no
/// caller can publish a caveat whose prose says one thing and whose pointer
/// leads to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Caveat {
    kind: CaveatKind,
    subject: CaveatSubject,
}

impl Caveat {
    #[must_use]
    pub const fn new(kind: CaveatKind, subject: CaveatSubject) -> Self {
        Self { kind, subject }
    }

    #[must_use]
    pub const fn kind(&self) -> CaveatKind {
        self.kind
    }

    #[must_use]
    pub const fn subject(&self) -> CaveatSubject {
        self.subject
    }

    /// What this caveat means. See [`CaveatKind::detail`].
    #[must_use]
    pub const fn detail(&self) -> &'static str {
        self.kind.detail()
    }

    /// Where in the same response the fact is stated in full. See
    /// [`CaveatKind::see`].
    #[must_use]
    pub const fn see(&self) -> &'static str {
        self.kind.see()
    }

    /// What to call about it, and empty where nothing does. See
    /// [`CaveatKind::closed_by`].
    #[must_use]
    pub const fn closed_by(&self) -> &'static [OperationKey] {
        self.kind.closed_by()
    }
}

/// A report's own statement about how much of it is complete.
///
/// `complete` is **not a field**. It is `caveats.is_empty()`, and there is no
/// constructor that sets one without the other: a report that could be built
/// asserting completeness beside a register of its gaps is the failure this
/// whole block exists to prevent — a confident number over an incomplete
/// population.
/// The undecomposed outflow amount and its denominator from one money-flow fold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UndecomposedShare {
    pub currency: CurrencyCode,
    pub count: u64,
    pub amount: Money,
    pub total_outflow: Money,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportConfidence {
    goal: ReportGoal,
    caveats: Vec<Caveat>,
    undecomposed_outflows: Vec<UndecomposedShare>,
}

impl ReportConfidence {
    #[must_use]
    pub fn new(goal: ReportGoal, caveats: Vec<Caveat>) -> Self {
        Self {
            goal,
            caveats,
            undecomposed_outflows: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_undecomposed_outflows(mut self, shares: Vec<UndecomposedShare>) -> Self {
        self.undecomposed_outflows = shares;
        self
    }

    /// The undecomposed share, before the report figures it qualifies.
    #[must_use]
    pub fn undecomposed_outflows(&self) -> &[UndecomposedShare] {
        &self.undecomposed_outflows
    }

    /// Which of the four report goals this confidence register qualifies.
    #[must_use]
    pub const fn goal(&self) -> ReportGoal {
        self.goal
    }

    /// Whether everything that would have to be true for the figures to be
    /// complete is true.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.caveats.is_empty()
    }

    /// The specific things that are not.
    #[must_use]
    pub fn caveats(&self) -> &[Caveat] {
        &self.caveats
    }
}

/// The flow report's register.
///
/// The population's caveats first: an account left out is a larger silence than
/// a row left undecomposed, and it is the one the figures themselves cannot
/// show. Then the two facts the fold already computed.
///
/// `not_decomposed_by_account` is read rather than
/// `not_decomposed_by_account_and_cause`: the published answer carries the
/// per-account totals and not the cause, and a caveat drawing a distinction the
/// reader cannot check at the field it points to would be an opinion again.
pub fn money_flow_confidence(
    population: &ReportPopulation,
    flow: &MoneyFlow,
) -> Result<ReportConfidence, MoneyFlowError> {
    let mut caveats = population.caveats();
    let mut undecomposed_outflows = Vec::new();
    for currency in flow.currencies().collect::<Vec<_>>() {
        let (count, amount) = flow.not_decomposed(currency)?;
        if count > 0 {
            undecomposed_outflows.push(UndecomposedShare {
                currency,
                count,
                amount,
                total_outflow: flow.went_out(currency)?,
            });
        }
        for (account, account_count, _amount) in flow.not_decomposed_by_account(currency)? {
            if account_count == 0 {
                continue;
            }
            caveats.push(Caveat::new(
                CaveatKind::UndecomposedMovements,
                CaveatSubject::AccountCurrency { account, currency },
            ));
        }
    }
    // Already filtered to the accounts that do not close: an account whose
    // residual is zero is not listed, and re-deriving that test here would give
    // one question two answers.
    for (account, money) in flow.residuals_by_account()? {
        caveats.push(Caveat::new(
            CaveatKind::UnexplainedCashChange,
            CaveatSubject::AccountCurrency {
                account,
                currency: money.currency(),
            },
        ));
    }
    for failure in flow.unprojected_cash() {
        caveats.push(Caveat::new(
            CaveatKind::CashNotProjected,
            CaveatSubject::AccountCurrency {
                account: failure.account,
                currency: failure.currency,
            },
        ));
    }
    Ok(ReportConfidence::new(ReportGoal::MoneyFlow, caveats)
        .with_undecomposed_outflows(undecomposed_outflows))
}

/// The returns report's register.
///
/// The three report-specific kinds are read off `data_quality` and the two
/// `Computed` figures, which the report already carries. A position no price
/// covers is not valued at zero, and both figures are absent rather than
/// approximate when they refuse — which is correct, and invisible to a reader
/// who takes the presence of the block as the presence of an answer.
#[must_use]
pub fn returns_confidence(
    population: &ReportPopulation,
    report: &ReturnsReport,
) -> ReportConfidence {
    let mut caveats = population.caveats();
    for uncovered in &report.data_quality.position_coverage.uncovered {
        if matches!(
            uncovered.reason,
            crate::returns::UncoveredReason::NotComputable {
                reason: crate::returns::NotComputable::PositionNotProjected { .. }
            }
        ) {
            continue;
        }
        caveats.push(Caveat::new(
            CaveatKind::UnpricedPosition,
            CaveatSubject::Instrument(uncovered.instrument),
        ));
    }
    for failure in &report.unprojected_cash {
        caveats.push(Caveat::new(
            CaveatKind::CashNotProjected,
            CaveatSubject::AccountCurrency {
                account: failure.account,
                currency: failure.currency,
            },
        ));
    }
    if report.terminal_value.value().is_none() {
        caveats.push(Caveat::new(
            CaveatKind::TerminalValueNotComputed,
            CaveatSubject::Report,
        ));
    }
    if report.xirr.value().is_none() {
        caveats.push(Caveat::new(
            CaveatKind::ReturnNotComputed,
            CaveatSubject::Report,
        ));
    }
    ReportConfidence::new(ReportGoal::Returns, caveats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completeness_is_the_register_being_empty() {
        let complete = ReportConfidence::new(ReportGoal::AssetSnapshot, Vec::new());
        assert!(complete.complete());
        assert!(complete.caveats().is_empty());

        let partial = ReportConfidence::new(
            ReportGoal::AssetSnapshot,
            vec![Caveat::new(
                CaveatKind::RunningCashSum,
                CaveatSubject::Report,
            )],
        );
        assert!(!partial.complete());
    }

    /// The four names are shared with the outstanding-work queue. A rename here
    /// silently breaks the join.
    #[test]
    fn the_four_goals_keep_their_agreed_names() {
        assert_eq!(ReportGoal::AssetSnapshot.code(), "asset_snapshot");
        assert_eq!(ReportGoal::MoneyFlow.code(), "money_flow");
        assert_eq!(ReportGoal::Returns.code(), "returns");
        assert_eq!(ReportGoal::Reconciliation.code(), "reconciliation");
    }

    /// Every kind must name a field, and no two kinds may share a name.
    #[test]
    fn every_kind_carries_a_pointer_and_a_sentence() {
        let mut codes: Vec<&str> = CaveatKind::ALL.iter().map(|kind| kind.code()).collect();
        let unique = codes.len();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), unique, "two caveat kinds share a code");
        for kind in CaveatKind::ALL {
            assert!(!kind.see().is_empty(), "{} names no field", kind.code());
            assert!(!kind.detail().is_empty(), "{} says nothing", kind.code());
        }
    }

    /// A remedy offered twice is a caller told to make the same call twice, and
    /// it reads as two ways out where there is one.
    #[test]
    fn no_kind_names_the_same_operation_twice() {
        for kind in CaveatKind::ALL {
            let mut keys: Vec<&str> = kind.closed_by().iter().map(|key| key.as_str()).collect();
            let listed = keys.len();
            keys.sort_unstable();
            keys.dedup();
            assert_eq!(
                keys.len(),
                listed,
                "{} names an operation twice",
                kind.code()
            );
        }
    }

    /// Empty is the answer «nothing in this API closes this», and it is a
    /// decision. Pinned so that giving one of these kinds a remedy — or taking
    /// one away from a kind that has one — is an edit somebody made on purpose.
    #[test]
    fn the_kinds_nothing_closes_are_the_ones_the_queue_leaves_blocked() {
        let unclosable: Vec<&str> = CaveatKind::ALL
            .iter()
            .filter(|kind| kind.closed_by().is_empty())
            .map(|kind| kind.code())
            .collect();
        assert_eq!(
            unclosable,
            vec![
                "cash_not_projected",
                "period_reports_refused",
                "unexplained_cash_change",
                "unpriced_position",
                "holding_not_valued",
                "terminal_value_not_computed",
                "return_not_computed",
                "unresolved_contribution",
            ]
        );
    }

    /// The register's own join: an account nobody has ruled on offers both ways
    /// out, in the order the outstanding-work queue offers them.
    #[test]
    fn an_undecided_account_carries_both_of_its_remedies() {
        let caveat = Caveat::new(
            CaveatKind::AccountInNoScope,
            CaveatSubject::Account(AccountId(uuid::Uuid::from_u128(1))),
        );
        assert_eq!(
            caveat.closed_by(),
            &[
                OperationKey::AddContourVersion,
                OperationKey::RecordAccountScope
            ]
        );
    }

    /// `iaam-bhu3`, pinned where the mistake was made.
    ///
    /// The register named `record_account_retirement` and `submit_corrections`
    /// for a retired account that still shows a figure. Neither brings in the
    /// movements the journal is short of, which is the ordinary cause, and the
    /// first of them reads as «retire it again» to a client that has just
    /// retired it. The ordinary answer comes first now, and the order is part of
    /// the promise: a caller acting on `closed_by[0]` must be acting on the
    /// remedy for the usual case.
    #[test]
    fn a_retired_account_that_still_holds_something_offers_the_import_first() {
        let caveat = Caveat::new(
            CaveatKind::RetiredAccountNotEmpty,
            CaveatSubject::Account(AccountId(uuid::Uuid::from_u128(2))),
        );
        assert_eq!(
            caveat.closed_by(),
            &[
                OperationKey::SubmitOperations,
                OperationKey::SubmitCorrections,
                OperationKey::RecordAccountRetirement,
            ]
        );
    }

    /// A running sum is closed by adding the reconstructed opening that moves
    /// the number, not by recording the legless assertion that only compares it.
    #[test]
    fn a_running_sum_names_the_reconstructed_opening_not_the_assertion() {
        assert!(
            CaveatKind::RunningCashSum
                .closed_by()
                .contains(&OperationKey::SubmitOperations)
        );
        assert!(
            !CaveatKind::RunningCashSum
                .closed_by()
                .contains(&OperationKey::RecordOwnerBalance),
            "a legless assertion does not close the running sum"
        );
    }
    /// A possible securities account is closed by recording the missing
    /// position fact, not by asserting a cash balance.
    #[test]
    fn missing_position_facts_names_position_ingestion() {
        assert_eq!(
            CaveatKind::PositionFactsMissing.see(),
            "positions.accounts_without_position_facts"
        );
        assert_eq!(
            CaveatKind::PositionFactsMissing.closed_by(),
            &[OperationKey::SubmitOperations]
        );
    }
}
