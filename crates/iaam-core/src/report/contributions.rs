//! Contributions to and withdrawals from broker accounts, per month and per
//! broker, under one published definition.
//!
//! The answer is a fold over the effective journal and nothing else: no
//! category, no valuation, no invented exchange rate. A figure answers «how
//! much money did I put into my broker accounts, and take out of them, over
//! this period?» and every row it was summed from, or deliberately omitted
//! from, is listed beside it so the owner can drill down to the event.
//!
//! **One transfer is counted once.** A movement between a broker account and
//! an account attributed to no broker is counted from the broker's own record
//! where one exists, and from a transfer recorded once with both accounts
//! otherwise; a bank's one-sided cash row is never used beside a broker's
//! record, and the confirmed transfer replaces both sides of a proposed pair.
//! A transfer between two broker accounts is an internal movement and is
//! excluded whether both sit inside the contour or only one does.
//!
//! **What is not a contribution.** Capital income (coupons, dividends,
//! interest), investment activity (trades, fees, taxes, currency exchange,
//! securities movements, corporate actions, offers, refunds), and legacy
//! openings or valuation migrations are excluded, with the reason stated on
//! each excluded event. An `OwnAccountMovement` or an unresolved own-account
//! movement is not given a direction the journal does not state, and is
//! reported as unresolved rather than guessed into either column.
//!
//! **Unresolved coverage is named.** Two broker legs that look like one
//! transfer are not silently added together: they remain unresolved unless the
//! owner confirmed a transfer, because pairing proposes and never decides.
//! Every unresolved event carries its own reason and is written to the
//! confidence register, so `complete` cannot stand over a figure that omitted
//! one.
//!
//! **The current month is partial.** A month whose end is after the report's
//! knowledge date says so; no figure is annualised or extrapolated.

use std::collections::{BTreeMap, BTreeSet};

use time::{Date, Month};

use crate::event::Event;
use crate::event::kind::EventKind;
use crate::goal::ReportGoal;
use crate::ids::{AccountId, EventId, SourceId};
use crate::money::{CurrencyCode, Money, MoneyError, MoneyTotals, PostedMinor};
use crate::report::confidence::{Caveat, CaveatKind, CaveatSubject, ReportConfidence};
use crate::report::population::ReportPopulation;

/// The published definition this report's field `definition` carries.
pub const CONTRIBUTION_DEFINITION: &str = "A contribution is money a broker account receives from an account that is not itself attributed to a broker: the broker's own record of the movement is used when it has one, and a transfer recorded once with both accounts is used otherwise. A withdrawal is the same movement out. A transfer between two broker accounts, capital income (coupons, dividends, interest), internal investment activity and a legacy opening or valuation migration are excluded. Each transfer is counted once; a bank's one-sided cash row is never used beside a broker's record. Currencies are kept separate and never converted. The current month is marked partial because it has not ended.";

/// The period the report folds over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContributionPeriod {
    /// First date included.
    pub from: Date,
    /// Last date included.
    pub to: Date,
    /// Knowledge date: the current month is partial while it is before month
    /// end, and no date after it is known.
    pub as_of: Date,
}

/// One account's place in the contribution fold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributionAccount {
    pub account: AccountId,
    /// The broker code the account is attributed to, or `None` when it is not a
    /// broker account (a bank account) or no attribution exists.
    pub broker: Option<String>,
    /// Whether the account belongs to the contour this report answered about.
    pub covered: bool,
}

/// Which way a counted movement ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContributionFlow {
    /// Money entering a broker account from outside the broker accounts.
    Contributed,
    /// Money leaving a broker account to outside the broker accounts.
    Withdrawn,
}

impl ContributionFlow {
    /// Every flow, in declaration order.
    pub const ALL: [Self; 2] = [Self::Contributed, Self::Withdrawn];

    /// The machine-readable word carried to a caller.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Contributed => "contributed",
            Self::Withdrawn => "withdrawn",
        }
    }
}

/// Which side's evidence a counted transfer rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContributionEvidence {
    /// The broker account's own record (a broker cash movement, or the broker
    /// side of a transfer recorded once).
    Broker,
    /// A transfer recorded once with both accounts, whose bookkeeping account
    /// is the non-broker side.
    Bank,
}

impl ContributionEvidence {
    /// Every evidence kind, in declaration order.
    pub const ALL: [Self; 2] = [Self::Broker, Self::Bank];

    /// The machine-readable word carried to a caller.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Broker => "broker",
            Self::Bank => "bank",
        }
    }
}

/// Why an event inside the period was deliberately left out of the figures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContributionExclusionReason {
    /// A transfer whose both ends are attributed to brokers.
    TransferBetweenBrokerAccounts,
    /// Coupons, dividends, deposit interest or securities-lending income.
    CapitalIncome,
    /// A corporate action such as a principal repayment or amortisation.
    CapitalReturn,
    /// A trade, fee, tax, currency exchange, securities movement, offer
    /// exercise or refund: activity inside the account, not money crossing in or
    /// out of it.
    InternalInvestmentActivity,
    /// A legacy opening balance, opening position, stated securities value or
    /// valuation migration.
    LegacyValuationMigration,
    /// A control assertion, which posts no money and is not a movement.
    NotACashMovement,
    /// The broker's own record of this transfer is already counted, so this
    /// other side is not counted again.
    DuplicateOfBrokerRecord,
}

impl ContributionExclusionReason {
    /// Every exclusion reason, in declaration order.
    pub const ALL: [Self; 7] = [
        Self::TransferBetweenBrokerAccounts,
        Self::CapitalIncome,
        Self::CapitalReturn,
        Self::InternalInvestmentActivity,
        Self::LegacyValuationMigration,
        Self::NotACashMovement,
        Self::DuplicateOfBrokerRecord,
    ];

    /// The machine-readable word carried to a caller.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::TransferBetweenBrokerAccounts => "transfer_between_broker_accounts",
            Self::CapitalIncome => "capital_income",
            Self::CapitalReturn => "capital_return",
            Self::InternalInvestmentActivity => "internal_investment_activity",
            Self::LegacyValuationMigration => "legacy_valuation_migration",
            Self::NotACashMovement => "not_a_cash_movement",
            Self::DuplicateOfBrokerRecord => "duplicate_of_broker_record",
        }
    }

    /// What the reason means, in one sentence. A constant of the kind.
    #[must_use]
    pub const fn detail(self) -> &'static str {
        match self {
            Self::TransferBetweenBrokerAccounts => {
                "A transfer between two accounts attributed to brokers moves money inside the owner's broker accounts and is not a contribution or a withdrawal."
            }
            Self::CapitalIncome => {
                "Capital income (a coupon, dividend, interest or securities-lending income) is earned by the investment, not contributed to it."
            }
            Self::CapitalReturn => {
                "A corporate action such as a principal repayment or amortisation returns capital from the investment; it is not a contribution or a withdrawal."
            }
            Self::InternalInvestmentActivity => {
                "A trade, fee, tax, currency exchange, securities movement, offer exercise or refund is activity inside the broker account and does not cross its boundary."
            }
            Self::LegacyValuationMigration => {
                "An opening balance, opening position, stated securities value or valuation migration states what an account held rather than money contributed or withdrawn; it is excluded."
            }
            Self::NotACashMovement => {
                "A control assertion states a balance to compare the fold against; it posts no money movement and is not a contribution or a withdrawal."
            }
            Self::DuplicateOfBrokerRecord => {
                "The broker's own record of this transfer is already counted, so this other side is not counted again."
            }
        }
    }
}

/// Why an event could not be placed in either column and needs the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContributionUnresolvedReason {
    /// The source said the movement was between the owner's own accounts and
    /// stated a direction, but did not name the far account.
    OwnAccountMovementWithoutFarSide,
    /// The source said the movement was between the owner's own accounts and
    /// stated no direction.
    UnresolvedOwnAccountMovement,
    /// Two covered broker accounts carry a matching pair of cash legs that may
    /// be one transfer, but the owner has not confirmed it.
    PossibleTransferBetweenBrokerAccounts,
    /// A broker sync reported an import coverage gap on the account.
    ImportCoverageGap,
}

impl ContributionUnresolvedReason {
    /// Every unresolved reason, in declaration order.
    pub const ALL: [Self; 4] = [
        Self::OwnAccountMovementWithoutFarSide,
        Self::UnresolvedOwnAccountMovement,
        Self::PossibleTransferBetweenBrokerAccounts,
        Self::ImportCoverageGap,
    ];

    /// The machine-readable word carried to a caller.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::OwnAccountMovementWithoutFarSide => "own_account_movement_without_far_side",
            Self::UnresolvedOwnAccountMovement => "unresolved_own_account_movement",
            Self::PossibleTransferBetweenBrokerAccounts => {
                "possible_transfer_between_broker_accounts"
            }
            Self::ImportCoverageGap => "import_coverage_gap",
        }
    }

    /// What the reason means, in one sentence. A constant of the kind.
    #[must_use]
    pub const fn detail(self) -> &'static str {
        match self {
            Self::OwnAccountMovementWithoutFarSide => {
                "The source said this moved between the owner's own accounts and gave a direction, but did not name the far account; it is left out rather than guessed into a column."
            }
            Self::UnresolvedOwnAccountMovement => {
                "The source said this moved between the owner's own accounts without stating a direction, so it cannot be a contribution or a withdrawal until the direction and far account are known."
            }
            Self::PossibleTransferBetweenBrokerAccounts => {
                "Two broker accounts carry a matching pair of cash legs that may be one transfer between the owner's broker accounts; nothing is counted until the owner confirms it."
            }
            Self::ImportCoverageGap => {
                "A broker sync reported a coverage gap for this account, so the journal may be missing movements in this period."
            }
        }
    }
}

/// Gross contributions and withdrawals in as many currencies as they arrived in.
///
/// Currencies are never converted or summed together. Net is derived from these
/// two figures and never stored independently.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContributionFigures {
    pub gross: MoneyTotals,
    pub withdrawn: MoneyTotals,
}

impl ContributionFigures {
    /// Net per currency (`gross - withdrawn`), in currency declaration order.
    pub fn net(&self) -> Result<MoneyTotals, MoneyError> {
        let mut net = self.gross.clone();
        for amount in self.withdrawn.iter() {
            net.add(amount.checked_negate()?)?;
        }
        Ok(net)
    }

    /// The figures in each currency that appears in either column, in currency
    /// declaration order. Net is derived here from gross and withdrawn and is
    /// never stored separately.
    pub fn currency_figures(&self) -> Result<Vec<ContributionCurrencyFigures>, MoneyError> {
        let net = self.net()?;
        let mut rows = Vec::new();
        for currency in CurrencyCode::ALL {
            if self.gross.get(currency).is_none() && self.withdrawn.get(currency).is_none() {
                continue;
            }
            rows.push(ContributionCurrencyFigures {
                currency,
                gross: self
                    .gross
                    .get(currency)
                    .unwrap_or_else(|| Money::zero(currency)),
                withdrawn: self
                    .withdrawn
                    .get(currency)
                    .unwrap_or_else(|| Money::zero(currency)),
                net: net.get(currency).unwrap_or_else(|| Money::zero(currency)),
            });
        }
        Ok(rows)
    }

    fn add_contribution(&mut self, amount: Money) -> Result<(), MoneyError> {
        self.gross.add(amount)
    }

    fn add_withdrawal(&mut self, amount: Money) -> Result<(), MoneyError> {
        self.withdrawn.add(amount)
    }
}

/// Gross, withdrawn and derived net in one currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContributionCurrencyFigures {
    pub currency: CurrencyCode,
    pub gross: Money,
    pub withdrawn: Money,
    pub net: Money,
}

/// One month's figures, broken down by broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributionMonth {
    /// `YYYY-MM`.
    pub month: String,
    /// Whether the month was not complete when the report was folded.
    pub partial: bool,
    pub totals: ContributionFigures,
    /// One row per broker known to the report, in broker code order, with zeros
    /// for a broker that moved nothing in this month.
    pub brokers: Vec<ContributionBrokerFigure>,
}

/// One broker's figures for one month.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributionBrokerFigure {
    pub broker: String,
    pub figures: ContributionFigures,
}

/// One broker's figures for the whole period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributionBrokerTotal {
    pub broker: String,
    pub figures: ContributionFigures,
}

/// An event counted in the figures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributionIncluded {
    pub event: EventId,
    pub account: AccountId,
    pub source: SourceId,
    pub reader: String,
    pub broker: String,
    pub date: Date,
    pub kind: &'static str,
    pub flow: ContributionFlow,
    pub amount: Money,
    pub evidence: ContributionEvidence,
}

/// An event deliberately left out of the figures, with its reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributionExcluded {
    pub event: EventId,
    pub account: AccountId,
    pub source: SourceId,
    pub reader: String,
    pub broker: Option<String>,
    pub date: Date,
    pub kind: &'static str,
    pub amount: Option<Money>,
    pub reason: ContributionExclusionReason,
    /// The other side of a mixed-direction transfer, when one is known.
    pub paired_with: Option<EventId>,
}

/// An event on a covered broker account that could not be placed in either
/// column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributionUnresolved {
    pub event: EventId,
    pub account: AccountId,
    pub source: SourceId,
    pub reader: String,
    pub broker: String,
    pub date: Date,
    pub kind: &'static str,
    pub amount: Option<Money>,
    pub reason: ContributionUnresolvedReason,
    /// The suspected counterpart's event, when two broker legs look like one
    /// transfer.
    pub paired_with: Option<EventId>,
}

/// The contribution report: figures, their drill-down, and what is unresolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contributions {
    pub period: ContributionPeriod,
    pub months: Vec<ContributionMonth>,
    pub brokers: Vec<ContributionBrokerTotal>,
    pub totals: ContributionFigures,
    pub included: Vec<ContributionIncluded>,
    pub excluded: Vec<ContributionExcluded>,
    pub unresolved: Vec<ContributionUnresolved>,
}

impl Contributions {
    /// What would have to be true for these figures to be complete, ignoring
    /// the population manifest. Use [`contributions_confidence`] for the full
    /// register; this answers only the movement half.
    #[must_use]
    pub fn movement_confidence(&self) -> ReportConfidence {
        let mut subjects: BTreeSet<CaveatSubject> = BTreeSet::new();
        for line in &self.unresolved {
            let subject = match line.amount {
                Some(amount) => CaveatSubject::AccountCurrency {
                    account: line.account,
                    currency: amount.currency(),
                },
                None => CaveatSubject::Account(line.account),
            };
            subjects.insert(subject);
        }
        let caveats = subjects
            .into_iter()
            .map(|subject| Caveat::new(CaveatKind::UnresolvedContribution, subject))
            .collect();
        ReportConfidence::new(ReportGoal::MoneyFlow, caveats)
    }

    /// Fold the effective events over the period.
    ///
    /// `events` is the effective set (already resolved through
    /// `event::correction::resolve`), `accounts` describes every account the
    /// fold can attribute to a broker or mark covered, and `broker_candidates`
    /// are the event pairs `transfer_pairing::propose` found between two
    /// broker accounts (both orders allowed). No pair is merged here: they
    /// only become unresolved lines until the owner confirms a transfer, which
    /// appears as a `CashTransfer` event instead.
    pub fn fold(
        period: ContributionPeriod,
        accounts: &[ContributionAccount],
        events: &[&Event],
        transfer_candidates: &[(EventId, EventId)],
    ) -> Result<Self, MoneyError> {
        let events_by_id: BTreeMap<EventId, &Event> =
            events.iter().map(|event| (event.id, *event)).collect();

        let mut broker_accounts: BTreeMap<AccountId, String> = BTreeMap::new();
        let mut covered_accounts: BTreeSet<AccountId> = BTreeSet::new();
        let mut known_brokers: BTreeSet<String> = BTreeSet::new();
        for entry in accounts {
            if let Some(broker) = &entry.broker {
                broker_accounts.insert(entry.account, broker.clone());
                if entry.covered {
                    known_brokers.insert(broker.clone());
                }
            }
            if entry.covered {
                covered_accounts.insert(entry.account);
            }
        }

        let mut partner_map: BTreeMap<EventId, BTreeSet<EventId>> = BTreeMap::new();
        for (left, right) in transfer_candidates {
            if left == right {
                continue;
            }
            partner_map.entry(*left).or_default().insert(*right);
            partner_map.entry(*right).or_default().insert(*left);
        }

        // Which broker cash records are ambiguous because a proposed partner is
        // itself a broker account. Such a record is unresolved rather than
        // counted, and a bank-side transfer matching it is not treated as a
        // duplicate of a counted record.
        let mut unresolved_broker_ids: BTreeSet<EventId> = BTreeSet::new();
        let mut reserved_bank_links: BTreeMap<EventId, EventId> = BTreeMap::new();
        let mut broker_bank_partners: BTreeMap<EventId, BTreeSet<EventId>> = BTreeMap::new();
        let mut bank_broker_partners: BTreeMap<EventId, BTreeSet<EventId>> = BTreeMap::new();
        for event in events {
            let is_broker_cash = matches!(
                event.kind,
                EventKind::CashIn { .. } | EventKind::CashOut { .. }
            ) && broker_accounts.contains_key(&event.account)
                && covered_accounts.contains(&event.account);
            if !is_broker_cash {
                continue;
            }
            let partners: Vec<&Event> = partner_map
                .get(&event.id)
                .into_iter()
                .flatten()
                .filter_map(|id| events_by_id.get(id).copied())
                .collect();
            let has_broker_partner = partners
                .iter()
                .any(|partner| broker_accounts.contains_key(&partner.account));
            if has_broker_partner {
                unresolved_broker_ids.insert(event.id);
                for partner in partners {
                    if !broker_accounts.contains_key(&partner.account) {
                        bank_broker_partners
                            .entry(partner.id)
                            .or_default()
                            .insert(event.id);
                    }
                }
            } else {
                for partner in partners {
                    if !broker_accounts.contains_key(&partner.account) {
                        reserved_bank_links.entry(partner.id).or_insert(event.id);
                        broker_bank_partners
                            .entry(event.id)
                            .or_default()
                            .insert(partner.id);
                        bank_broker_partners
                            .entry(partner.id)
                            .or_default()
                            .insert(event.id);
                    }
                }
            }
        }
        let bank_duplicates = match_bank_duplicates(&broker_bank_partners, &bank_broker_partners);
        let mut unresolved_ids: BTreeSet<EventId> = unresolved_broker_ids.clone();

        let mut broker_cash_index: Vec<(EventId, AccountId, ContributionFlow, Money, Date)> =
            Vec::new();
        for event in events {
            if !covered_accounts.contains(&event.account) {
                continue;
            }
            let flow = match &event.kind {
                EventKind::CashIn { .. } => ContributionFlow::Contributed,
                EventKind::CashOut { .. } => ContributionFlow::Withdrawn,
                _ => continue,
            };
            let amount = match &event.kind {
                EventKind::CashIn { amount } | EventKind::CashOut { amount } => *amount,
                _ => continue,
            };
            broker_cash_index.push((
                event.id,
                event.account,
                flow,
                magnitude(amount)?,
                contribution_date(event),
            ));
        }

        let mut months: Vec<MonthBuilder> = month_range(period)
            .into_iter()
            .map(|(year, month, key)| MonthBuilder {
                key,
                partial: month_partial(year, month, period),
                total: ContributionFigures::default(),
                brokers: BTreeMap::new(),
            })
            .collect();
        let month_index: BTreeMap<String, usize> = months
            .iter()
            .enumerate()
            .map(|(index, month)| (month.key.clone(), index))
            .collect();
        let mut broker_totals: BTreeMap<String, ContributionFigures> = BTreeMap::new();
        let mut totals = ContributionFigures::default();
        let mut included = Vec::new();
        let mut excluded = Vec::new();
        let mut unresolved = Vec::new();
        // Keep `matched_broker_records` identical to `origin/main`: each unique
        // non-broker partner reserves at most one (the first) broker cash
        // record from `CashTransfer` deduplication. `bank_duplicates` governs
        // only which bank rows carry `DuplicateOfBrokerRecord` in `excluded[]`.
        let mut matched_broker_records: BTreeSet<EventId> =
            reserved_bank_links.values().copied().collect();

        for event in events {
            let date = contribution_date(event);
            if date < period.from || date > period.to {
                continue;
            }
            let kind = event.kind.discriminant();

            if let Some(broker_event_id) = bank_duplicates.get(&event.id) {
                let broker = broker_accounts.get(&event.account).cloned();
                if covered_accounts.contains(&event.account) || broker.is_none() {
                    let amount = event_magnitude(event)?;
                    excluded.push(ContributionExcluded {
                        event: event.id,
                        account: event.account,
                        source: event.provenance.source(),
                        reader: event.provenance.parser_version().0.clone(),
                        broker,
                        date,
                        kind,
                        amount,
                        reason: ContributionExclusionReason::DuplicateOfBrokerRecord,
                        paired_with: Some(*broker_event_id),
                    });
                }
                continue;
            }

            if let EventKind::CashTransfer {
                from, to, amount, ..
            } = &event.kind
            {
                let from_broker = broker_accounts.get(from);
                let to_broker = broker_accounts.get(to);
                if from_broker.is_some() && to_broker.is_some() {
                    let account = if covered_accounts.contains(from) {
                        *from
                    } else if covered_accounts.contains(to) {
                        *to
                    } else {
                        continue;
                    };
                    excluded.push(ContributionExcluded {
                        event: event.id,
                        account,
                        source: event.provenance.source(),
                        reader: event.provenance.parser_version().0.clone(),
                        broker: broker_accounts.get(&account).cloned(),
                        date,
                        kind,
                        amount: Some(magnitude(*amount)?),
                        reason: ContributionExclusionReason::TransferBetweenBrokerAccounts,
                        paired_with: None,
                    });
                    continue;
                }

                let (broker_account, broker, flow) = if let Some(broker) = to_broker
                    && covered_accounts.contains(to)
                {
                    (*to, broker.clone(), ContributionFlow::Contributed)
                } else if let Some(broker) = from_broker
                    && covered_accounts.contains(from)
                {
                    (*from, broker.clone(), ContributionFlow::Withdrawn)
                } else {
                    continue;
                };
                let amount = magnitude(*amount)?;
                let duplicate_broker_record = broker_cash_index
                    .iter()
                    .find(|(id, account, cash_flow, cash_amount, cash_date)| {
                        !unresolved_ids.contains(id)
                            && !matched_broker_records.contains(id)
                            && *account == broker_account
                            && *cash_flow == flow
                            && cash_amount.currency() == amount.currency()
                            && cash_amount.amount().raw() == amount.amount().raw()
                            && days_apart(*cash_date, date) <= 3
                    })
                    .map(|(id, ..)| *id);
                if let Some(broker_event_id) = duplicate_broker_record {
                    matched_broker_records.insert(broker_event_id);
                    excluded.push(ContributionExcluded {
                        event: event.id,
                        account: event.account,
                        source: event.provenance.source(),
                        reader: event.provenance.parser_version().0.clone(),
                        broker: Some(broker),
                        date,
                        kind,
                        amount: Some(amount),
                        reason: ContributionExclusionReason::DuplicateOfBrokerRecord,
                        paired_with: Some(broker_event_id),
                    });
                    continue;
                }
                let evidence = if event.account == broker_account {
                    ContributionEvidence::Broker
                } else {
                    ContributionEvidence::Bank
                };
                let mut context = IncludeContext {
                    months: &mut months,
                    month_index: &month_index,
                    broker_totals: &mut broker_totals,
                    totals: &mut totals,
                    included: &mut included,
                };
                include(
                    &mut context,
                    IncludedMovement {
                        event,
                        date,
                        account: broker_account,
                        broker: &broker,
                        flow,
                        amount,
                        evidence,
                    },
                )?;
                continue;
            }

            if !covered_accounts.contains(&event.account) {
                continue;
            }
            let Some(broker) = broker_accounts.get(&event.account).cloned() else {
                continue;
            };
            let partner_ids: Vec<EventId> = partner_map
                .get(&event.id)
                .into_iter()
                .flatten()
                .copied()
                .collect();
            let broker_partner = partner_ids
                .iter()
                .filter_map(|id| events_by_id.get(id).copied())
                .find(|partner| broker_accounts.contains_key(&partner.account))
                .map(|partner| partner.id);

            match &event.kind {
                EventKind::CashIn { amount } | EventKind::CashOut { amount } => {
                    if let Some(partner) = broker_partner {
                        unresolved_ids.insert(event.id);
                        unresolved.push(ContributionUnresolved {
                            event: event.id,
                            account: event.account,
                            source: event.provenance.source(),
                            reader: event.provenance.parser_version().0.clone(),
                            broker,
                            date,
                            kind,
                            amount: Some(magnitude(*amount)?),
                            reason:
                                ContributionUnresolvedReason::PossibleTransferBetweenBrokerAccounts,
                            paired_with: Some(partner),
                        });
                        continue;
                    }
                    let flow = if matches!(event.kind, EventKind::CashIn { .. }) {
                        ContributionFlow::Contributed
                    } else {
                        ContributionFlow::Withdrawn
                    };
                    let amount = magnitude(*amount)?;
                    let mut context = IncludeContext {
                        months: &mut months,
                        month_index: &month_index,
                        broker_totals: &mut broker_totals,
                        totals: &mut totals,
                        included: &mut included,
                    };
                    include(
                        &mut context,
                        IncludedMovement {
                            event,
                            date,
                            account: event.account,
                            broker: &broker,
                            flow,
                            amount,
                            evidence: ContributionEvidence::Broker,
                        },
                    )?;
                }
                EventKind::OwnAccountMovement { amount } => {
                    unresolved_ids.insert(event.id);
                    let (reason, paired_with) = if let Some(partner) = broker_partner {
                        (
                            ContributionUnresolvedReason::PossibleTransferBetweenBrokerAccounts,
                            Some(partner),
                        )
                    } else {
                        (
                            ContributionUnresolvedReason::OwnAccountMovementWithoutFarSide,
                            None,
                        )
                    };
                    unresolved.push(ContributionUnresolved {
                        event: event.id,
                        account: event.account,
                        source: event.provenance.source(),
                        reader: event.provenance.parser_version().0.clone(),
                        broker,
                        date,
                        kind,
                        amount: Some(magnitude(*amount)?),
                        reason,
                        paired_with,
                    });
                }
                EventKind::UnresolvedOwnAccountMovement { amount } => {
                    let reason = if broker_partner.is_some() {
                        ContributionUnresolvedReason::PossibleTransferBetweenBrokerAccounts
                    } else {
                        ContributionUnresolvedReason::UnresolvedOwnAccountMovement
                    };
                    unresolved_ids.insert(event.id);
                    unresolved.push(ContributionUnresolved {
                        event: event.id,
                        account: event.account,
                        source: event.provenance.source(),
                        reader: event.provenance.parser_version().0.clone(),
                        broker,
                        date,
                        kind,
                        amount: Some(magnitude(*amount)?),
                        reason,
                        paired_with: broker_partner,
                    });
                }
                EventKind::ImportCoverageGap { .. } => {
                    unresolved.push(ContributionUnresolved {
                        event: event.id,
                        account: event.account,
                        source: event.provenance.source(),
                        reader: event.provenance.parser_version().0.clone(),
                        broker,
                        date,
                        kind,
                        amount: None,
                        reason: ContributionUnresolvedReason::ImportCoverageGap,
                        paired_with: None,
                    });
                }
                EventKind::Income { gross, .. } => {
                    excluded.push(excluded_row(
                        event,
                        date,
                        kind,
                        Some(magnitude(*gross)?),
                        ContributionExclusionReason::CapitalIncome,
                        &broker,
                    ));
                }
                EventKind::CorporateAction { .. } => {
                    let amount = event_magnitude(event)?;
                    excluded.push(excluded_row(
                        event,
                        date,
                        kind,
                        amount,
                        ContributionExclusionReason::CapitalReturn,
                        &broker,
                    ));
                }
                EventKind::Trade { .. }
                | EventKind::SecuritiesTransferOut { .. }
                | EventKind::CurrencyExchange { .. }
                | EventKind::Refund { .. }
                | EventKind::Fee { .. }
                | EventKind::Tax { .. }
                | EventKind::OfferExercise { .. } => {
                    let amount = event_magnitude(event)?;
                    excluded.push(excluded_row(
                        event,
                        date,
                        kind,
                        amount,
                        ContributionExclusionReason::InternalInvestmentActivity,
                        &broker,
                    ));
                }
                EventKind::OpeningCash { amount } => {
                    excluded.push(excluded_row(
                        event,
                        date,
                        kind,
                        Some(magnitude(*amount)?),
                        ContributionExclusionReason::LegacyValuationMigration,
                        &broker,
                    ));
                }
                EventKind::StatedSecuritiesValue { amount } => {
                    excluded.push(excluded_row(
                        event,
                        date,
                        kind,
                        Some(magnitude(*amount)?),
                        ContributionExclusionReason::LegacyValuationMigration,
                        &broker,
                    ));
                }
                EventKind::OpeningPosition { .. } | EventKind::Valuation { .. } => {
                    excluded.push(excluded_row(
                        event,
                        date,
                        kind,
                        None,
                        ContributionExclusionReason::LegacyValuationMigration,
                        &broker,
                    ));
                }
                EventKind::ControlAssertion { .. } => {
                    excluded.push(excluded_row(
                        event,
                        date,
                        kind,
                        None,
                        ContributionExclusionReason::NotACashMovement,
                        &broker,
                    ));
                }
                EventKind::CashTransfer { .. } => {
                    // Handled above for every account, before coverage is read.
                }
            }
        }

        let broker_codes: Vec<String> = known_brokers.into_iter().collect();
        let months = months
            .into_iter()
            .map(|month| ContributionMonth {
                month: month.key,
                partial: month.partial,
                totals: month.total,
                brokers: broker_codes
                    .iter()
                    .map(|broker| ContributionBrokerFigure {
                        broker: broker.clone(),
                        figures: month.brokers.get(broker).cloned().unwrap_or_default(),
                    })
                    .collect(),
            })
            .collect();
        let brokers = broker_codes
            .into_iter()
            .map(|broker| ContributionBrokerTotal {
                figures: broker_totals.get(&broker).cloned().unwrap_or_default(),
                broker,
            })
            .collect();

        included.sort_by(|left, right| {
            (left.date, left.broker.as_str(), left.event).cmp(&(
                right.date,
                right.broker.as_str(),
                right.event,
            ))
        });
        excluded.sort_by_key(|left| (left.date, left.event));
        unresolved.sort_by_key(|left| (left.date, left.event));

        Ok(Self {
            period,
            months,
            brokers,
            totals,
            included,
            excluded,
            unresolved,
        })
    }
}

/// What would have to be true for these figures to be complete, and which of
/// those things are not: the population manifest's caveats and the unresolved
/// movement lines, in one register.
#[must_use]
pub fn contributions_confidence(
    population: &ReportPopulation,
    report: &Contributions,
) -> ReportConfidence {
    let mut caveats = population.caveats();
    let mut subjects: BTreeSet<CaveatSubject> = BTreeSet::new();
    for line in &report.unresolved {
        let subject = match line.amount {
            Some(amount) => CaveatSubject::AccountCurrency {
                account: line.account,
                currency: amount.currency(),
            },
            None => CaveatSubject::Account(line.account),
        };
        if subjects.insert(subject) {
            caveats.push(Caveat::new(CaveatKind::UnresolvedContribution, subject));
        }
    }
    ReportConfidence::new(ReportGoal::MoneyFlow, caveats)
}

struct MonthBuilder {
    key: String,
    partial: bool,
    total: ContributionFigures,
    brokers: BTreeMap<String, ContributionFigures>,
}

struct IncludeContext<'a> {
    months: &'a mut [MonthBuilder],
    month_index: &'a BTreeMap<String, usize>,
    broker_totals: &'a mut BTreeMap<String, ContributionFigures>,
    totals: &'a mut ContributionFigures,
    included: &'a mut Vec<ContributionIncluded>,
}

struct IncludedMovement<'a> {
    event: &'a Event,
    date: Date,
    account: AccountId,
    broker: &'a str,
    flow: ContributionFlow,
    amount: Money,
    evidence: ContributionEvidence,
}

fn include(
    context: &mut IncludeContext<'_>,
    movement: IncludedMovement<'_>,
) -> Result<(), MoneyError> {
    let IncludedMovement {
        event,
        date,
        account,
        broker,
        flow,
        amount,
        evidence,
    } = movement;
    apply_figures(context.totals, flow, amount)?;
    let figures = context.broker_totals.entry(broker.to_owned()).or_default();
    apply_figures(figures, flow, amount)?;
    let key = format!("{:04}-{:02}", date.year(), u8::from(date.month()));
    if let Some(index) = context.month_index.get(&key).copied() {
        if let Some(month) = context.months.get_mut(index) {
            apply_figures(&mut month.total, flow, amount)?;
            let figures = month.brokers.entry(broker.to_owned()).or_default();
            apply_figures(figures, flow, amount)?;
        }
    }
    context.included.push(ContributionIncluded {
        event: event.id,
        account,
        source: event.provenance.source(),
        reader: event.provenance.parser_version().0.clone(),
        broker: broker.to_owned(),
        date,
        kind: event.kind.discriminant(),
        flow,
        amount,
        evidence,
    });
    Ok(())
}

fn apply_figures(
    figures: &mut ContributionFigures,
    flow: ContributionFlow,
    amount: Money,
) -> Result<(), MoneyError> {
    match flow {
        ContributionFlow::Contributed => figures.add_contribution(amount),
        ContributionFlow::Withdrawn => figures.add_withdrawal(amount),
    }
}

fn excluded_row(
    event: &Event,
    date: Date,
    kind: &'static str,
    amount: Option<Money>,
    reason: ContributionExclusionReason,
    broker: &str,
) -> ContributionExcluded {
    ContributionExcluded {
        event: event.id,
        account: event.account,
        source: event.provenance.source(),
        reader: event.provenance.parser_version().0.clone(),
        broker: Some(broker.to_owned()),
        date,
        kind,
        amount,
        reason,
        paired_with: None,
    }
}

fn event_magnitude(event: &Event) -> Result<Option<Money>, MoneyError> {
    let amount = match &event.kind {
        EventKind::CashIn { amount }
        | EventKind::CashOut { amount }
        | EventKind::OwnAccountMovement { amount }
        | EventKind::UnresolvedOwnAccountMovement { amount }
        | EventKind::Refund { amount }
        | EventKind::OpeningCash { amount }
        | EventKind::StatedSecuritiesValue { amount }
        | EventKind::Income { gross: amount, .. }
        | EventKind::Fee { amount, .. }
        | EventKind::Tax { amount, .. } => Some(*amount),
        EventKind::CorporateAction { action } => corporate_action_amount(action),
        _ => None,
    };
    amount.map(magnitude).transpose()
}

fn corporate_action_amount(
    action: &crate::event::corporate_action::CorporateAction,
) -> Option<Money> {
    match action {
        crate::event::corporate_action::CorporateAction::PartialRedemption {
            compensation, ..
        }
        | crate::event::corporate_action::CorporateAction::Redemption { compensation, .. } => {
            Some(*compensation)
        }
        _ => None,
    }
}

fn match_bank_duplicates(
    broker_bank_partners: &BTreeMap<EventId, BTreeSet<EventId>>,
    bank_broker_partners: &BTreeMap<EventId, BTreeSet<EventId>>,
) -> BTreeMap<EventId, EventId> {
    let mut bank_duplicates: BTreeMap<EventId, EventId> = BTreeMap::new();
    let mut matched_brokers: BTreeSet<EventId> = BTreeSet::new();

    // Label a bank row as `DuplicateOfBrokerRecord` only when it is the sole
    // candidate on both sides across the matching window. A local
    // `source_operation_id` never disambiguates multiple candidates.
    for (broker_id, bank_ids) in broker_bank_partners {
        if bank_ids.len() != 1 || matched_brokers.contains(broker_id) {
            continue;
        }
        let Some(&bank_id) = bank_ids.iter().next() else {
            continue;
        };
        if bank_duplicates.contains_key(&bank_id) {
            continue;
        }
        let unique_bank = bank_broker_partners
            .get(&bank_id)
            .is_some_and(|brokers| brokers.len() == 1);
        if unique_bank {
            bank_duplicates.insert(bank_id, *broker_id);
            matched_brokers.insert(*broker_id);
        }
    }

    bank_duplicates
}

fn days_apart(first: Date, second: Date) -> i64 {
    let left = first.to_julian_day();
    let right = second.to_julian_day();
    i64::from(left.abs_diff(right))
}

fn magnitude(amount: Money) -> Result<Money, MoneyError> {
    let raw = amount
        .amount()
        .raw()
        .checked_abs()
        .ok_or(MoneyError::Overflow)?;
    Ok(Money::new(PostedMinor::new(raw), amount.currency()))
}

fn contribution_date(event: &Event) -> Date {
    event
        .dates
        .cash_posted
        .map(|posted| posted.0)
        .unwrap_or_else(|| event.order.date())
}

fn month_range(period: ContributionPeriod) -> Vec<(i32, u8, String)> {
    let mut result = Vec::new();
    if period.to < period.from {
        return result;
    }
    let mut year = period.from.year();
    let mut month = u8::from(period.from.month());
    let end_year = period.to.year();
    let end_month = u8::from(period.to.month());
    loop {
        result.push((year, month, format!("{year:04}-{month:02}")));
        if year == end_year && month == end_month {
            break;
        }
        if month == 12 {
            month = 1;
            year = year.saturating_add(1);
        } else {
            month = month.saturating_add(1);
        }
    }
    result
}

fn month_partial(year: i32, month: u8, period: ContributionPeriod) -> bool {
    let Ok(month) = Month::try_from(month) else {
        return false;
    };
    let Ok(first) = Date::from_calendar_date(year, month, 1) else {
        return false;
    };
    let mut last = first;
    while let Some(next) = last.next_day() {
        if next.month() != month || next.year() != year {
            break;
        }
        last = next;
    }
    let starts_late = period.from.year() == year
        && u8::from(period.from.month()) == u8::from(month)
        && period.from > first;
    let ends_early = period.to.year() == year
        && u8::from(period.to.month()) == u8::from(month)
        && period.to < last;
    let ends_after_knowledge = period.as_of < last;
    starts_late || ends_early || ends_after_knowledge
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::kind::{EventKind, FeeOrigin};
    use crate::event::test_support::event_with;
    use crate::ids::TransferId;
    use crate::money::PostedMinor;
    use crate::reconciliation::claim::AssertionPeriod;
    use time::macros::date;

    fn rub(minor: i64) -> Money {
        Money::new(PostedMinor::new(minor), CurrencyCode::Rub)
    }

    fn usd(minor: i64) -> Money {
        Money::new(PostedMinor::new(minor), CurrencyCode::Usd)
    }

    fn event(account: AccountId, day: time::Date, sequence: u32, kind: EventKind) -> Event {
        event_with(account, day, sequence, kind, Vec::new())
    }

    fn account(account: AccountId, broker: Option<&str>, covered: bool) -> ContributionAccount {
        ContributionAccount {
            account,
            broker: broker.map(str::to_owned),
            covered,
        }
    }

    fn period(from: time::Date, to: time::Date, as_of: time::Date) -> ContributionPeriod {
        ContributionPeriod { from, to, as_of }
    }

    #[test]
    fn monthly_and_broker_figures_include_both_evidence_kinds_and_mark_partial_months() {
        let tinkoff = AccountId::new_random();
        let finam = AccountId::new_random();
        let bank = AccountId::new_random();
        let accounts = vec![
            account(tinkoff, Some("tinkoff"), true),
            account(finam, Some("finam"), true),
            account(bank, None, false),
        ];
        let january = event(
            tinkoff,
            date!(2026 - 01 - 10),
            1,
            EventKind::CashIn {
                amount: rub(100_000),
            },
        );
        let february_out = event(
            tinkoff,
            date!(2026 - 02 - 05),
            1,
            EventKind::CashOut {
                amount: rub(-40_000),
            },
        );
        let february_other = event(
            finam,
            date!(2026 - 02 - 10),
            1,
            EventKind::CashIn {
                amount: rub(50_000),
            },
        );
        let march_bank = event(
            bank,
            date!(2026 - 03 - 02),
            1,
            EventKind::CashTransfer {
                transfer_id: TransferId::new_random(),
                from: bank,
                to: tinkoff,
                amount: rub(20_000),
            },
        );
        let april = event(
            tinkoff,
            date!(2026 - 04 - 01),
            1,
            EventKind::CashIn {
                amount: rub(999_999),
            },
        );
        let events = [
            january,
            february_out,
            february_other,
            march_bank.clone(),
            april,
        ];
        let refs: Vec<&Event> = events.iter().collect();
        let report = Contributions::fold(
            period(
                date!(2026 - 01 - 01),
                date!(2026 - 03 - 31),
                date!(2026 - 03 - 15),
            ),
            &accounts,
            &refs,
            &[],
        )
        .unwrap();

        assert_eq!(report.months.len(), 3);
        assert_eq!(report.months[0].month, "2026-01");
        assert!(!report.months[0].partial);
        assert_eq!(
            report.months[0].totals.gross.get(CurrencyCode::Rub),
            Some(rub(100_000))
        );
        assert_eq!(report.months[1].month, "2026-02");
        assert!(!report.months[1].partial);
        assert_eq!(
            report.months[1].totals.gross.get(CurrencyCode::Rub),
            Some(rub(50_000))
        );
        assert_eq!(
            report.months[1].totals.withdrawn.get(CurrencyCode::Rub),
            Some(rub(40_000))
        );
        assert_eq!(report.months[2].month, "2026-03");
        assert!(
            report.months[2].partial,
            "as_of is inside March before month end"
        );
        assert_eq!(
            report.months[2].totals.gross.get(CurrencyCode::Rub),
            Some(rub(20_000))
        );

        assert_eq!(
            report.totals.gross.get(CurrencyCode::Rub),
            Some(rub(170_000))
        );
        assert_eq!(
            report.totals.withdrawn.get(CurrencyCode::Rub),
            Some(rub(40_000))
        );
        assert_eq!(
            report.totals.net().unwrap().get(CurrencyCode::Rub),
            Some(rub(130_000))
        );
        assert_eq!(
            report
                .brokers
                .iter()
                .map(|row| row.broker.as_str())
                .collect::<Vec<_>>(),
            vec!["finam", "tinkoff"]
        );
        let finam_row = report
            .brokers
            .iter()
            .find(|row| row.broker == "finam")
            .unwrap();
        assert_eq!(
            finam_row.figures.gross.get(CurrencyCode::Rub),
            Some(rub(50_000))
        );
        let tinkoff_row = report
            .brokers
            .iter()
            .find(|row| row.broker == "tinkoff")
            .unwrap();
        assert_eq!(
            tinkoff_row.figures.gross.get(CurrencyCode::Rub),
            Some(rub(120_000))
        );
        assert_eq!(
            tinkoff_row.figures.withdrawn.get(CurrencyCode::Rub),
            Some(rub(40_000))
        );

        assert_eq!(report.included.len(), 4);
        let march = report
            .included
            .iter()
            .find(|row| row.event == march_bank.id)
            .unwrap();
        assert_eq!(march.flow, ContributionFlow::Contributed);
        assert_eq!(march.evidence, ContributionEvidence::Bank);
        assert_eq!(march.amount, rub(20_000));
        assert_eq!(march.broker, "tinkoff");
        assert_eq!(march.kind, "cash_transfer");
        assert_eq!(march.source, march_bank.provenance.source());
        assert_eq!(
            march.reader,
            march_bank.provenance.parser_version().0.as_str()
        );
        assert!(report.excluded.is_empty());
        assert!(report.unresolved.is_empty());
    }

    #[test]
    fn one_transfer_is_counted_once_and_excluded_reasons_and_unresolved_lines_are_preserved() {
        let tinkoff = AccountId::new_random();
        let finam = AccountId::new_random();
        let bank = AccountId::new_random();
        let accounts = vec![
            account(tinkoff, Some("tinkoff"), true),
            account(finam, Some("finam"), true),
            account(bank, None, false),
        ];
        let broker_record = event(
            tinkoff,
            date!(2026 - 01 - 10),
            1,
            EventKind::CashIn {
                amount: rub(70_000),
            },
        );
        let bank_side = event(
            bank,
            date!(2026 - 01 - 10),
            2,
            EventKind::CashOut {
                amount: rub(-70_000),
            },
        );
        let broker_record_2 = event(
            tinkoff,
            date!(2026 - 01 - 22),
            1,
            EventKind::CashIn {
                amount: rub(30_000),
            },
        );
        let bank_transfer = event(
            bank,
            date!(2026 - 01 - 20),
            1,
            EventKind::CashTransfer {
                transfer_id: TransferId::new_random(),
                from: bank,
                to: tinkoff,
                amount: rub(30_000),
            },
        );
        let between_brokers = event(
            tinkoff,
            date!(2026 - 01 - 25),
            1,
            EventKind::CashTransfer {
                transfer_id: TransferId::new_random(),
                from: tinkoff,
                to: finam,
                amount: rub(45_000),
            },
        );
        let paired_out = event(
            tinkoff,
            date!(2026 - 01 - 27),
            1,
            EventKind::CashOut {
                amount: rub(-60_000),
            },
        );
        let paired_in = event(
            finam,
            date!(2026 - 01 - 28),
            1,
            EventKind::CashIn {
                amount: rub(60_000),
            },
        );
        let income = event(
            tinkoff,
            date!(2026 - 01 - 29),
            1,
            EventKind::Income {
                instrument: None,
                gross: rub(5_000),
                kind: None,
            },
        );
        let fee = event(
            tinkoff,
            date!(2026 - 01 - 29),
            2,
            EventKind::Fee {
                amount: rub(-1_000),
                origin: FeeOrigin::Brokerage,
            },
        );
        let opening = event(
            tinkoff,
            date!(2026 - 01 - 01),
            1,
            EventKind::OpeningCash {
                amount: rub(1_000_000),
            },
        );
        let own = event(
            tinkoff,
            date!(2026 - 01 - 30),
            1,
            EventKind::OwnAccountMovement {
                amount: rub(10_000),
            },
        );
        let unresolved_own = event(
            tinkoff,
            date!(2026 - 01 - 30),
            2,
            EventKind::UnresolvedOwnAccountMovement { amount: rub(7_700) },
        );
        let gap = event(
            tinkoff,
            date!(2026 - 01 - 31),
            1,
            EventKind::ImportCoverageGap {
                period: AssertionPeriod::between(date!(2026 - 01 - 01), date!(2026 - 01 - 31))
                    .unwrap(),
                dimensions: BTreeSet::new(),
                refused: 0,
                rows: Vec::new(),
            },
        );
        let events = [
            broker_record.clone(),
            bank_side.clone(),
            broker_record_2.clone(),
            bank_transfer.clone(),
            between_brokers.clone(),
            paired_out.clone(),
            paired_in.clone(),
            income.clone(),
            fee.clone(),
            opening.clone(),
            own.clone(),
            unresolved_own.clone(),
            gap.clone(),
        ];
        let refs: Vec<&Event> = events.iter().collect();
        let report = Contributions::fold(
            period(
                date!(2026 - 01 - 01),
                date!(2026 - 01 - 31),
                date!(2026 - 02 - 01),
            ),
            &accounts,
            &refs,
            &[
                (broker_record.id, bank_side.id),
                (paired_out.id, paired_in.id),
            ],
        )
        .unwrap();

        assert_eq!(
            report.totals.gross.get(CurrencyCode::Rub),
            Some(rub(100_000)),
            "paired broker legs, transfers between brokers, internal activity and openings are not contributions"
        );
        assert_eq!(report.totals.withdrawn.get(CurrencyCode::Rub), None);
        assert_eq!(report.included.len(), 2);
        assert!(
            report
                .included
                .iter()
                .all(|row| row.evidence == ContributionEvidence::Broker)
        );

        let reason_of = |event_id: EventId| {
            report
                .excluded
                .iter()
                .find(|row| row.event == event_id)
                .unwrap_or_else(|| panic!("event {event_id:?} not in excluded"))
                .reason
        };
        assert_eq!(
            reason_of(bank_side.id),
            ContributionExclusionReason::DuplicateOfBrokerRecord
        );
        assert_eq!(
            reason_of(bank_transfer.id),
            ContributionExclusionReason::DuplicateOfBrokerRecord
        );
        assert_eq!(
            reason_of(between_brokers.id),
            ContributionExclusionReason::TransferBetweenBrokerAccounts
        );
        assert_eq!(
            reason_of(income.id),
            ContributionExclusionReason::CapitalIncome
        );
        assert_eq!(
            reason_of(fee.id),
            ContributionExclusionReason::InternalInvestmentActivity
        );
        let fee_excluded = report
            .excluded
            .iter()
            .find(|row| row.event == fee.id)
            .unwrap();
        assert_eq!(fee_excluded.amount, Some(rub(1_000)));
        assert_eq!(
            reason_of(opening.id),
            ContributionExclusionReason::LegacyValuationMigration
        );
        let bank_excluded = report
            .excluded
            .iter()
            .find(|row| row.event == bank_side.id)
            .unwrap();
        assert_eq!(bank_excluded.paired_with, Some(broker_record.id));
        let bank_excluded_row = report
            .excluded
            .iter()
            .find(|row| row.event == bank_side.id)
            .unwrap();
        assert_eq!(bank_excluded_row.source, bank_side.provenance.source());
        assert_eq!(
            bank_excluded_row.reader,
            bank_side.provenance.parser_version().0.as_str()
        );
        let transfer_excluded = report
            .excluded
            .iter()
            .find(|row| row.event == bank_transfer.id)
            .unwrap();
        assert_eq!(transfer_excluded.broker.as_deref(), Some("tinkoff"));
        assert_eq!(transfer_excluded.amount, Some(rub(30_000)));
        assert_eq!(transfer_excluded.paired_with, Some(broker_record_2.id));

        let unresolved_reason = |event_id: EventId| {
            report
                .unresolved
                .iter()
                .find(|row| row.event == event_id)
                .unwrap_or_else(|| panic!("event {event_id:?} not in unresolved"))
                .reason
        };
        assert_eq!(
            unresolved_reason(paired_out.id),
            ContributionUnresolvedReason::PossibleTransferBetweenBrokerAccounts
        );
        assert_eq!(
            unresolved_reason(paired_in.id),
            ContributionUnresolvedReason::PossibleTransferBetweenBrokerAccounts
        );
        let paired_row = report
            .unresolved
            .iter()
            .find(|row| row.event == paired_out.id)
            .unwrap();
        assert_eq!(paired_row.paired_with, Some(paired_in.id));
        assert_eq!(paired_row.source, paired_out.provenance.source());
        assert_eq!(
            paired_row.reader,
            paired_out.provenance.parser_version().0.as_str()
        );
        assert_eq!(
            unresolved_reason(own.id),
            ContributionUnresolvedReason::OwnAccountMovementWithoutFarSide
        );
        assert_eq!(
            unresolved_reason(unresolved_own.id),
            ContributionUnresolvedReason::UnresolvedOwnAccountMovement
        );
        assert_eq!(
            unresolved_reason(gap.id),
            ContributionUnresolvedReason::ImportCoverageGap
        );
        assert_eq!(
            report
                .unresolved
                .iter()
                .find(|row| row.event == gap.id)
                .unwrap()
                .amount,
            None
        );

        let confidence = report.movement_confidence();
        assert!(!confidence.complete());
        assert_eq!(confidence.caveats().len(), 3);
        assert!(
            confidence
                .caveats()
                .iter()
                .all(|caveat| caveat.kind() == CaveatKind::UnresolvedContribution)
        );
    }

    #[test]
    fn a_withdrawal_is_counted_once_when_the_broker_record_and_a_bank_transfer_both_exist() {
        let tinkoff = AccountId::new_random();
        let bank = AccountId::new_random();
        let accounts = vec![
            account(tinkoff, Some("tinkoff"), true),
            account(bank, None, false),
        ];
        let broker_out = event(
            tinkoff,
            date!(2026 - 01 - 10),
            1,
            EventKind::CashOut {
                amount: rub(-40_000),
            },
        );
        let bank_transfer = event(
            bank,
            date!(2026 - 01 - 10),
            1,
            EventKind::CashTransfer {
                transfer_id: TransferId::new_random(),
                from: tinkoff,
                to: bank,
                amount: rub(40_000),
            },
        );
        let events = [bank_transfer.clone(), broker_out.clone()];
        let refs: Vec<&Event> = events.iter().collect();
        let report = Contributions::fold(
            period(
                date!(2026 - 01 - 01),
                date!(2026 - 01 - 31),
                date!(2026 - 02 - 01),
            ),
            &accounts,
            &refs,
            &[],
        )
        .unwrap();

        assert_eq!(report.totals.gross.get(CurrencyCode::Rub), None);
        assert_eq!(
            report.totals.withdrawn.get(CurrencyCode::Rub),
            Some(rub(40_000)),
            "the broker withdrawal and its bank transfer are one movement"
        );
        assert_eq!(report.included.len(), 1);
        assert_eq!(report.included[0].event, broker_out.id);
        assert_eq!(report.included[0].flow, ContributionFlow::Withdrawn);
        assert_eq!(report.included[0].evidence, ContributionEvidence::Broker);
        assert_eq!(report.excluded.len(), 1);
        assert_eq!(report.excluded[0].event, bank_transfer.id);
        assert_eq!(
            report.excluded[0].reason,
            ContributionExclusionReason::DuplicateOfBrokerRecord
        );
        assert_eq!(report.excluded[0].paired_with, Some(broker_out.id));
        assert_eq!(report.excluded[0].amount, Some(rub(40_000)));
    }

    #[test]
    fn ambiguous_bank_debits_are_not_attributed_many_to_one_to_broker_deposits() {
        let tinkoff = AccountId::new_random();
        let bank = AccountId::new_random();
        let accounts = vec![
            account(tinkoff, Some("tinkoff"), true),
            account(bank, None, false),
        ];

        // Pattern 1: 4 bank debits of 341 RUB near 1 broker deposit of 341 RUB.
        let broker_a = event(
            tinkoff,
            date!(2024 - 03 - 14),
            1,
            EventKind::CashIn {
                amount: rub(34_100),
            },
        );
        let bank_a = [
            event(
                bank,
                date!(2024 - 03 - 11),
                1,
                EventKind::CashOut {
                    amount: rub(-34_100),
                },
            ),
            event(
                bank,
                date!(2024 - 03 - 12),
                1,
                EventKind::CashOut {
                    amount: rub(-34_100),
                },
            ),
            event(
                bank,
                date!(2024 - 03 - 12),
                2,
                EventKind::CashOut {
                    amount: rub(-34_100),
                },
            ),
            event(
                bank,
                date!(2024 - 03 - 13),
                1,
                EventKind::CashOut {
                    amount: rub(-34_100),
                },
            ),
        ];

        // Pattern 2: 7 bank debits of 79 RUB near 2 broker deposits of 79 RUB.
        let broker_b_one = event(
            tinkoff,
            date!(2024 - 07 - 10),
            2,
            EventKind::CashIn { amount: rub(7_900) },
        );
        let broker_b_two = event(
            tinkoff,
            date!(2024 - 07 - 11),
            2,
            EventKind::CashIn { amount: rub(7_900) },
        );
        let bank_b: Vec<Event> = (7..=13)
            .enumerate()
            .map(|(idx, day)| {
                event(
                    bank,
                    Date::from_calendar_date(2024, Month::July, day).unwrap(),
                    u32::try_from(idx + 10).unwrap(),
                    EventKind::CashOut {
                        amount: rub(-7_900),
                    },
                )
            })
            .collect();

        // Pattern 3: 1 bank debit of 512 RUB near 2 broker deposits of 512 RUB (1-to-M).
        let broker_c_one = event(
            tinkoff,
            date!(2024 - 09 - 17),
            1,
            EventKind::CashIn {
                amount: rub(51_200),
            },
        );
        let broker_c_two = event(
            tinkoff,
            date!(2024 - 09 - 18),
            1,
            EventKind::CashIn {
                amount: rub(51_200),
            },
        );
        let bank_c = event(
            bank,
            date!(2024 - 09 - 17),
            2,
            EventKind::CashOut {
                amount: rub(-51_200),
            },
        );

        let mut events = vec![
            broker_a.clone(),
            broker_b_one.clone(),
            broker_b_two.clone(),
            broker_c_one.clone(),
            broker_c_two.clone(),
            bank_c.clone(),
        ];
        events.extend(bank_a.iter().cloned());
        events.extend(bank_b.iter().cloned());

        let mut candidates = Vec::new();
        for b in &bank_a {
            candidates.push((b.id, broker_a.id));
        }
        for b in &bank_b {
            candidates.push((b.id, broker_b_one.id));
            candidates.push((b.id, broker_b_two.id));
        }
        candidates.push((bank_c.id, broker_c_one.id));
        candidates.push((bank_c.id, broker_c_two.id));

        let refs: Vec<&Event> = events.iter().collect();
        let report = Contributions::fold(
            period(
                date!(2024 - 01 - 01),
                date!(2024 - 12 - 31),
                date!(2025 - 01 - 05),
            ),
            &accounts,
            &refs,
            &candidates,
        )
        .unwrap();

        assert_eq!(
            report.totals.gross.get(CurrencyCode::Rub),
            Some(rub(152_300)),
            "broker deposits are counted unchanged"
        );
        assert_eq!(report.totals.withdrawn.get(CurrencyCode::Rub), None);
        assert!(
            report.excluded.is_empty(),
            "ambiguous bank debits must not be labeled duplicate_of_broker_record: {:?}",
            report.excluded
        );
    }

    fn with_source_op(event: &mut Event, source: SourceId, op_id: &str) {
        event.provenance = crate::event::provenance::Provenance::new(
            source,
            event.provenance.raw_hash().clone(),
            event.provenance.parser_version().clone(),
        )
        .with_source_operation_id(op_id);
    }

    #[test]
    fn same_source_equal_source_operation_id_among_multiple_candidates_stays_ambiguous() {
        let tinkoff = AccountId::new_random();
        let bank = AccountId::new_random();
        let accounts = vec![
            account(tinkoff, Some("tinkoff"), true),
            account(bank, None, false),
        ];
        let shared_source = SourceId::new_random();

        let mut broker_alpha = event(
            tinkoff,
            date!(2024 - 02 - 19),
            1,
            EventKind::CashIn {
                amount: rub(62_800),
            },
        );
        with_source_op(&mut broker_alpha, shared_source, "SYNTH-REF-ALPHA");

        let mut bank_expense_a = event(
            bank,
            date!(2024 - 02 - 17),
            1,
            EventKind::CashOut {
                amount: rub(-62_800),
            },
        );
        with_source_op(&mut bank_expense_a, shared_source, "SYNTH-REF-OTHER");
        let mut bank_same_local_id = event(
            bank,
            date!(2024 - 02 - 18),
            1,
            EventKind::CashOut {
                amount: rub(-62_800),
            },
        );
        with_source_op(&mut bank_same_local_id, shared_source, "SYNTH-REF-ALPHA");
        let mut bank_expense_b = event(
            bank,
            date!(2024 - 02 - 18),
            2,
            EventKind::CashOut {
                amount: rub(-62_800),
            },
        );
        with_source_op(&mut bank_expense_b, shared_source, "SYNTH-REF-ANOTHER");

        let events = [
            broker_alpha.clone(),
            bank_expense_a.clone(),
            bank_same_local_id.clone(),
            bank_expense_b.clone(),
        ];
        let candidates = [
            (bank_expense_a.id, broker_alpha.id),
            (bank_same_local_id.id, broker_alpha.id),
            (bank_expense_b.id, broker_alpha.id),
        ];
        let refs: Vec<&Event> = events.iter().collect();
        let report = Contributions::fold(
            period(
                date!(2024 - 01 - 01),
                date!(2024 - 12 - 31),
                date!(2025 - 01 - 05),
            ),
            &accounts,
            &refs,
            &candidates,
        )
        .unwrap();

        assert_eq!(
            report.totals.gross.get(CurrencyCode::Rub),
            Some(rub(62_800))
        );
        assert_eq!(report.totals.withdrawn.get(CurrencyCode::Rub), None);
        assert_eq!(
            report.totals.net().unwrap().get(CurrencyCode::Rub),
            Some(rub(62_800))
        );
        assert!(
            report.excluded.is_empty(),
            "equal local source_operation_id on the same SourceId must not disambiguate multiple candidates: {:?}",
            report.excluded
        );
    }

    #[test]
    fn equal_source_operation_id_from_different_sources_stays_ambiguous() {
        let tinkoff = AccountId::new_random();
        let bank = AccountId::new_random();
        let accounts = vec![
            account(tinkoff, Some("tinkoff"), true),
            account(bank, None, false),
        ];
        let broker_source = SourceId::new_random();
        let bank_source = SourceId::new_random();

        let mut broker_in = event(
            tinkoff,
            date!(2024 - 04 - 22),
            1,
            EventKind::CashIn {
                amount: rub(41_900),
            },
        );
        with_source_op(&mut broker_in, broker_source, "LOCAL-73");
        let mut bank_purchase = event(
            bank,
            date!(2024 - 04 - 22),
            1,
            EventKind::CashOut {
                amount: rub(-41_900),
            },
        );
        with_source_op(&mut bank_purchase, bank_source, "LOCAL-73");
        let mut bank_deposit_leg = event(
            bank,
            date!(2024 - 04 - 22),
            2,
            EventKind::CashOut {
                amount: rub(-41_900),
            },
        );
        with_source_op(&mut bank_deposit_leg, bank_source, "LOCAL-88");

        let events = [
            broker_in.clone(),
            bank_purchase.clone(),
            bank_deposit_leg.clone(),
        ];
        let candidates = [
            (bank_purchase.id, broker_in.id),
            (bank_deposit_leg.id, broker_in.id),
        ];
        let refs: Vec<&Event> = events.iter().collect();
        let report = Contributions::fold(
            period(
                date!(2024 - 04 - 01),
                date!(2024 - 04 - 30),
                date!(2024 - 05 - 01),
            ),
            &accounts,
            &refs,
            &candidates,
        )
        .unwrap();

        assert_eq!(
            report.totals.gross.get(CurrencyCode::Rub),
            Some(rub(41_900))
        );
        assert!(
            report.excluded.is_empty(),
            "local source_operation_id from a different source must not pick an expense as duplicate: {:?}",
            report.excluded
        );
    }

    #[test]
    fn ambiguous_bank_debit_does_not_let_broker_record_swallow_separate_cash_transfer() {
        let tinkoff = AccountId::new_random();
        let bank = AccountId::new_random();
        let accounts = vec![
            account(tinkoff, Some("tinkoff"), true),
            account(bank, None, false),
        ];

        // Contribution 1: confirmed CashTransfer of 273 RUB.
        let cash_transfer = event(
            bank,
            date!(2024 - 06 - 12),
            1,
            EventKind::CashTransfer {
                transfer_id: TransferId::new_random(),
                from: bank,
                to: tinkoff,
                amount: rub(27_300),
            },
        );
        // Contribution 2: broker CashIn + bank CashOut of 273 RUB, plus an
        // unrelated ordinary bank expense of 273 RUB on the same day.
        let broker_in = event(
            tinkoff,
            date!(2024 - 06 - 12),
            2,
            EventKind::CashIn {
                amount: rub(27_300),
            },
        );
        let bank_deposit_leg = event(
            bank,
            date!(2024 - 06 - 12),
            3,
            EventKind::CashOut {
                amount: rub(-27_300),
            },
        );
        let bank_expense = event(
            bank,
            date!(2024 - 06 - 12),
            4,
            EventKind::CashOut {
                amount: rub(-27_300),
            },
        );

        let events = [
            cash_transfer.clone(),
            broker_in.clone(),
            bank_deposit_leg.clone(),
            bank_expense.clone(),
        ];
        let candidates = [
            (bank_deposit_leg.id, broker_in.id),
            (bank_expense.id, broker_in.id),
        ];
        let refs: Vec<&Event> = events.iter().collect();
        let report = Contributions::fold(
            period(
                date!(2024 - 06 - 01),
                date!(2024 - 06 - 30),
                date!(2024 - 07 - 01),
            ),
            &accounts,
            &refs,
            &candidates,
        )
        .unwrap();

        assert_eq!(
            report.totals.gross.get(CurrencyCode::Rub),
            Some(rub(54_600)),
            "both real contributions must be counted even when the bank debit pairing is ambiguous"
        );
        assert_eq!(
            report.totals.net().unwrap().get(CurrencyCode::Rub),
            Some(rub(54_600))
        );
        assert!(
            report.excluded.is_empty(),
            "ambiguous bank debits must not be labeled duplicate_of_broker_record and CashTransfer must not be swallowed: {:?}",
            report.excluded
        );
    }

    #[test]
    fn unrelated_bank_debit_does_not_overcount_when_two_broker_deposits_share_a_day() {
        let tinkoff = AccountId::new_random();
        let bank = AccountId::new_random();
        let accounts = vec![
            account(tinkoff, Some("tinkoff"), true),
            account(bank, None, false),
        ];

        // Two broker deposits of 319 RUB on the same day on the same account;
        // one of them is also recorded as a CashTransfer.
        let broker_first = event(
            tinkoff,
            date!(2024 - 08 - 19),
            1,
            EventKind::CashIn {
                amount: rub(31_900),
            },
        );
        let broker_second = event(
            tinkoff,
            date!(2024 - 08 - 19),
            2,
            EventKind::CashIn {
                amount: rub(31_900),
            },
        );
        let cash_transfer = event(
            bank,
            date!(2024 - 08 - 19),
            3,
            EventKind::CashTransfer {
                transfer_id: TransferId::new_random(),
                from: bank,
                to: tinkoff,
                amount: rub(31_900),
            },
        );
        // One unrelated bank purchase of 319 RUB becomes a candidate for both CashIn rows.
        let bank_purchase = event(
            bank,
            date!(2024 - 08 - 19),
            4,
            EventKind::CashOut {
                amount: rub(-31_900),
            },
        );

        let events = [
            broker_first.clone(),
            broker_second.clone(),
            cash_transfer.clone(),
            bank_purchase.clone(),
        ];
        let candidates = [
            (bank_purchase.id, broker_first.id),
            (bank_purchase.id, broker_second.id),
        ];
        let refs: Vec<&Event> = events.iter().collect();
        let report = Contributions::fold(
            period(
                date!(2024 - 08 - 01),
                date!(2024 - 08 - 31),
                date!(2024 - 09 - 01),
            ),
            &accounts,
            &refs,
            &candidates,
        )
        .unwrap();

        assert_eq!(
            report.totals.gross.get(CurrencyCode::Rub),
            Some(rub(63_800)),
            "totals must match origin/main (two units, not three)"
        );
        assert_eq!(
            report.totals.net().unwrap().get(CurrencyCode::Rub),
            Some(rub(63_800))
        );
        assert_eq!(report.totals.withdrawn.get(CurrencyCode::Rub), None);
        assert_eq!(report.excluded.len(), 1);
        assert_eq!(report.excluded[0].event, cash_transfer.id);
        assert_eq!(
            report.excluded[0].reason,
            ContributionExclusionReason::DuplicateOfBrokerRecord
        );
        assert_eq!(report.excluded[0].paired_with, Some(broker_second.id));
    }

    #[test]
    fn a_single_broker_record_suppresses_only_one_bank_transfer() {
        let tinkoff = AccountId::new_random();
        let bank = AccountId::new_random();
        let accounts = vec![
            account(tinkoff, Some("tinkoff"), true),
            account(bank, None, false),
        ];
        let broker_record = event(
            tinkoff,
            date!(2026 - 01 - 10),
            1,
            EventKind::CashIn {
                amount: rub(70_000),
            },
        );
        let first_transfer = event(
            bank,
            date!(2026 - 01 - 10),
            1,
            EventKind::CashTransfer {
                transfer_id: TransferId::new_random(),
                from: bank,
                to: tinkoff,
                amount: rub(70_000),
            },
        );
        let second_transfer = event(
            bank,
            date!(2026 - 01 - 11),
            1,
            EventKind::CashTransfer {
                transfer_id: TransferId::new_random(),
                from: bank,
                to: tinkoff,
                amount: rub(70_000),
            },
        );
        let events = [
            first_transfer.clone(),
            second_transfer.clone(),
            broker_record.clone(),
        ];
        let refs: Vec<&Event> = events.iter().collect();
        let report = Contributions::fold(
            period(
                date!(2026 - 01 - 01),
                date!(2026 - 01 - 31),
                date!(2026 - 02 - 01),
            ),
            &accounts,
            &refs,
            &[],
        )
        .unwrap();

        assert_eq!(
            report.totals.gross.get(CurrencyCode::Rub),
            Some(rub(140_000)),
            "only one of two otherwise identical bank transfers duplicates the one broker record"
        );
        assert_eq!(report.included.len(), 2);
        assert_eq!(report.excluded.len(), 1);
        assert_eq!(report.excluded[0].event, first_transfer.id);
        assert_eq!(
            report.excluded[0].reason,
            ContributionExclusionReason::DuplicateOfBrokerRecord
        );
        assert_eq!(report.excluded[0].paired_with, Some(broker_record.id));
        let included_ids: BTreeSet<EventId> = report.included.iter().map(|row| row.event).collect();
        assert!(included_ids.contains(&broker_record.id));
        assert!(included_ids.contains(&second_transfer.id));
    }

    #[test]
    fn months_after_as_of_are_partial_until_their_end() {
        let tinkoff = AccountId::new_random();
        let accounts = vec![account(tinkoff, Some("tinkoff"), true)];
        let report = Contributions::fold(
            period(
                date!(2026 - 01 - 01),
                date!(2026 - 12 - 31),
                date!(2026 - 03 - 15),
            ),
            &accounts,
            &[],
            &[],
        )
        .unwrap();
        let partial: Vec<(&str, bool)> = report
            .months
            .iter()
            .map(|month| (month.month.as_str(), month.partial))
            .collect();
        assert_eq!(
            partial,
            vec![
                ("2026-01", false),
                ("2026-02", false),
                ("2026-03", true),
                ("2026-04", true),
                ("2026-05", true),
                ("2026-06", true),
                ("2026-07", true),
                ("2026-08", true),
                ("2026-09", true),
                ("2026-10", true),
                ("2026-11", true),
                ("2026-12", true),
            ]
        );
    }

    #[test]
    fn currencies_never_convert_or_sum_together_and_a_backwards_or_single_day_period_is_still_well_formed()
     {
        let tinkoff = AccountId::new_random();
        let accounts = vec![account(tinkoff, Some("tinkoff"), true)];
        let rub_in = event(
            tinkoff,
            date!(2026 - 02 - 15),
            1,
            EventKind::CashIn {
                amount: rub(10_000),
            },
        );
        let usd_in = event(
            tinkoff,
            date!(2026 - 02 - 15),
            2,
            EventKind::CashIn { amount: usd(2_000) },
        );
        let events = [rub_in, usd_in];
        let refs: Vec<&Event> = events.iter().collect();
        let report = Contributions::fold(
            period(
                date!(2026 - 02 - 15),
                date!(2026 - 02 - 15),
                date!(2026 - 02 - 20),
            ),
            &accounts,
            &refs,
            &[],
        )
        .unwrap();
        assert_eq!(report.months.len(), 1);
        assert!(report.months[0].partial);
        assert_eq!(
            report.totals.gross.get(CurrencyCode::Rub),
            Some(rub(10_000))
        );
        assert_eq!(report.totals.gross.get(CurrencyCode::Usd), Some(usd(2_000)));
        let rows = report.totals.currency_figures().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].currency, CurrencyCode::Rub);
        assert_eq!(rows[0].net, rub(10_000));
        assert_eq!(rows[1].currency, CurrencyCode::Usd);
        assert_eq!(rows[1].net, usd(2_000));

        let empty = Contributions::fold(
            period(
                date!(2026 - 03 - 01),
                date!(2026 - 02 - 01),
                date!(2026 - 03 - 01),
            ),
            &accounts,
            &[],
            &[],
        )
        .unwrap();
        assert!(empty.months.is_empty());
        assert!(empty.included.is_empty());
        assert!(empty.totals.gross.is_empty());
    }

    #[test]
    fn month_range_crosses_a_year_boundary_inclusively() {
        let months: Vec<String> = month_range(ContributionPeriod {
            from: date!(2025 - 11 - 15),
            to: date!(2026 - 02 - 03),
            as_of: date!(2026 - 02 - 03),
        })
        .into_iter()
        .map(|(_, _, key)| key)
        .collect();
        assert_eq!(months, vec!["2025-11", "2025-12", "2026-01", "2026-02"]);
    }
}
