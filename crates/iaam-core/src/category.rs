//! Owner categories: what the money went to (spec §3).
//!
//! **A category is not a field on an event and never becomes one.** It is
//! derived here from versioned rules over the row's attributes and its date, so
//! renaming, splitting, merging and retiring categories touch reference data
//! only. Had the category been written onto the event, every reorganisation
//! would demand a journal migration and the owner would stop reorganising —
//! which is how a category list ossifies into one nobody opens.
//!
//! This is a different question from `iaam_ingest::classification`, which
//! answers "what kind of operation this is". A rule reading "Corner Shop →
//! Продукты" says nothing about whether a row is a fee or a withdrawal, and the
//! two must not share a type.
//!
//! **Every rule is valid over an interval.** A merchant that sold pies in 2024
//! and umbrellas in 2026 is one string with two meanings; a rule claiming to
//! hold forever misclassifies half of history. Instrument aliases already solve
//! exactly this, with the reasoning at `crates/iaam-ingest/src/csv_source.rs:47`.

use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;
use time::Date;

use crate::event::Event;
use crate::event::kind::EventKind;
use crate::event::leg::LegKind;
use crate::ids::{CategoryId, CategoryRuleId};
use crate::money::{CurrencyCode, Money, MoneyError, PostedMinor};

/// The stable row key used by category row matchers.
///
/// A source operation identifier outranks the caller's idempotency key because
/// that is the same precedence used when a row is assigned. Publishing this
/// helper's result keeps the journal and category-rule preview on the exact
/// identity `CategoryMatcher::Row` matches.
#[must_use]
pub fn row_key(event: &Event) -> Option<&str> {
    event
        .provenance
        .source_operation_id()
        .or(event.idempotency_key.as_deref())
}

/// The inclusive validity interval of a category rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CategoryInterval {
    pub from: Option<Date>,
    pub to: Option<Date>,
}

impl CategoryInterval {
    /// Whether this interval covers the row date.
    pub fn covers(&self, on: Date) -> bool {
        self.from.is_none_or(|from| from <= on) && self.to.is_none_or(|to| on <= to)
    }
}

/// Row attributes used to derive an owner's category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategorySubject<'a> {
    pub row_key: Option<&'a str>,
    pub source_category: Option<&'a str>,
    pub counterparty: Option<&'a str>,
    pub description: Option<&'a str>,
    pub on: Date,
}

impl<'a> CategorySubject<'a> {
    /// The attributes of one recorded fact, as the classifier asks about them.
    ///
    /// **One construction, called from everywhere.** The projection in the
    /// store and the preview in the application both need it, and a subject
    /// built twice is two answers to «what is this filed under» waiting to
    /// disagree — the defect this whole design exists to avoid, one level down
    /// from the priority ladder itself.
    ///
    /// `counterparty` and `description` are filled from the same field on
    /// purpose: the source states one string, and it fills both roles until a
    /// source that separates them arrives. Both were once hard-wired to
    /// `None`, which made every description rule dead on arrival — a rule the
    /// owner wrote, saw accepted, and never saw fire.
    #[must_use]
    pub fn of(event: &'a Event) -> Self {
        Self {
            row_key: row_key(event),
            source_category: event.provenance.source_category(),
            counterparty: event.provenance.description(),
            description: event.provenance.description(),
            on: event.order.date(),
        }
    }
}

/// Why a rule assigned the category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CategoryBasis {
    Row { rule: CategoryRuleId },
    SourceCategory { rule: CategoryRuleId },
    Description { rule: CategoryRuleId },
}

/// A category rule matcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DescriptionMatchMode {
    Equals,
    StartsWith,
    Contains,
}

impl DescriptionMatchMode {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Equals => "equals",
            Self::StartsWith => "starts_with",
            Self::Contains => "contains",
        }
    }
}

/// A category rule matcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CategoryMatcher {
    /// One specific row, by its stable key. The owner's hand-made decision.
    Row { key: String },
    /// The source's own category value, matched exactly.
    SourceCategory { value: String },
    /// A case-insensitive substring of the counterparty or description.
    ///
    /// This is the legacy stored form. It remains a `contains` matcher so
    /// existing rules retain their meaning.
    DescriptionContains { text: String },
    /// A description matcher with an explicit mode.
    Description {
        text: String,
        mode: DescriptionMatchMode,
    },
}

impl CategoryMatcher {
    fn matches(&self, subject: &CategorySubject<'_>) -> bool {
        match self {
            Self::Row { key } => !key.is_empty() && subject.row_key == Some(key.as_str()),
            Self::SourceCategory { value } => {
                !value.is_empty() && subject.source_category == Some(value.as_str())
            }
            Self::DescriptionContains { text } => {
                description_matches(text, DescriptionMatchMode::Contains, subject)
            }
            Self::Description { text, mode } => description_matches(text, *mode, subject),
        }
    }
}

fn description_matches(
    text: &str,
    mode: DescriptionMatchMode,
    subject: &CategorySubject<'_>,
) -> bool {
    if text.is_empty() {
        return false;
    }
    let wanted = text.to_lowercase();
    subject
        .counterparty
        .into_iter()
        .chain(subject.description)
        .any(|candidate| {
            let candidate = candidate.to_lowercase();
            match mode {
                DescriptionMatchMode::Equals => candidate == wanted,
                DescriptionMatchMode::StartsWith => candidate.starts_with(&wanted),
                DescriptionMatchMode::Contains => candidate.contains(&wanted),
            }
        })
}

/// A versioned rule assigning one owner category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryRule {
    pub id: CategoryRuleId,
    pub version: u32,
    pub interval: CategoryInterval,
    pub matcher: CategoryMatcher,
    pub category: CategoryId,
}

/// A category rule being evaluated before it is persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryRuleProposal {
    pub id: CategoryRuleId,
    pub interval: CategoryInterval,
    pub matcher: CategoryMatcher,
    pub category: CategoryId,
}

/// One outflow whose category assignment changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryImpactRow {
    pub month: Date,
    pub from: Option<CategoryId>,
    pub to: CategoryId,
    /// The cash-out amount, which is negative and will be negated for reporting.
    pub amount: Money,
}

/// A grouped category movement for one month and category pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryImpactMove {
    pub from: Option<CategoryId>,
    pub to: CategoryId,
    pub amount: Money,
    pub rows: u64,
}

/// Category movements grouped by month.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryImpactMonth {
    pub month: Date,
    pub moved: Vec<CategoryImpactMove>,
}

/// The complete grouped result of a category-rule preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryImpact {
    pub rows: u64,
    pub months: Vec<CategoryImpactMonth>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CategoryImpactError {
    #[error("money arithmetic failed: {0}")]
    Money(#[from] MoneyError),
    #[error("category preview row count overflow")]
    CountOverflow,
}

/// The result of deriving an owner's category for a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CategoryAssignment {
    Assigned {
        category: CategoryId,
        basis: CategoryBasis,
    },
    /// No rule covers this row on this date. Never a silent bucket.
    NotDecomposed,
}

/// Assign a category using explicit precedence and a deterministic match priority.
///
/// The matcher arms remain ordered by kind. Within an arm, the longest matcher
/// text wins, then the newest version, then the rule id. The final key is only
/// a deterministic tie-breaker; assignment never depends on slice or store
/// iteration order.
pub fn assign(subject: &CategorySubject<'_>, rules: &[CategoryRule]) -> CategoryAssignment {
    let row_rule = rules
        .iter()
        .filter(|rule| rule.interval.covers(subject.on))
        .filter(|rule| matches!(rule.matcher, CategoryMatcher::Row { .. }))
        .filter(|rule| rule.matcher.matches(subject))
        .max_by_key(|rule| rule_priority(rule));
    if let Some(rule) = row_rule {
        return assignment_for_rule(rule);
    }

    let source_rule = rules
        .iter()
        .filter(|rule| rule.interval.covers(subject.on))
        .filter(|rule| matches!(rule.matcher, CategoryMatcher::SourceCategory { .. }))
        .filter(|rule| rule.matcher.matches(subject))
        .max_by_key(|rule| rule_priority(rule));
    if let Some(rule) = source_rule {
        return assignment_for_rule(rule);
    }

    let description_rule = rules
        .iter()
        .filter(|rule| {
            matches!(
                rule.matcher,
                CategoryMatcher::DescriptionContains { .. } | CategoryMatcher::Description { .. }
            )
        })
        .filter(|rule| rule.interval.covers(subject.on))
        .filter(|rule| rule.matcher.matches(subject))
        .max_by_key(|rule| rule_priority(rule));
    if let Some(rule) = description_rule {
        return assignment_for_rule(rule);
    }

    CategoryAssignment::NotDecomposed
}

fn rule_priority(rule: &CategoryRule) -> (usize, u32, CategoryRuleId) {
    let text_len = match &rule.matcher {
        CategoryMatcher::Row { key } => key.chars().count(),
        CategoryMatcher::SourceCategory { value } => value.chars().count(),
        CategoryMatcher::DescriptionContains { text }
        | CategoryMatcher::Description { text, .. } => text.chars().count(),
    };
    (text_len, rule.version, rule.id)
}

/// Assign using a not-yet-persisted proposal as the newest rule of its kind.
pub fn assign_with_proposed(
    subject: &CategorySubject<'_>,
    rules: &[CategoryRule],
    proposed: &CategoryRuleProposal,
) -> CategoryAssignment {
    let current = assign(subject, rules);
    if !proposed.interval.covers(subject.on) || !proposed.matcher.matches(subject) {
        return current;
    }

    match (&proposed.matcher, current) {
        (CategoryMatcher::Row { .. }, _) => proposal_assignment(proposed),
        (
            CategoryMatcher::SourceCategory { .. },
            CategoryAssignment::Assigned {
                basis: CategoryBasis::Row { .. },
                ..
            },
        )
        | (
            CategoryMatcher::DescriptionContains { .. } | CategoryMatcher::Description { .. },
            CategoryAssignment::Assigned {
                basis: CategoryBasis::Row { .. } | CategoryBasis::SourceCategory { .. },
                ..
            },
        ) => current,
        _ => proposal_assignment(proposed),
    }
}

fn assignment_for_rule(rule: &CategoryRule) -> CategoryAssignment {
    CategoryAssignment::Assigned {
        category: rule.category,
        basis: match &rule.matcher {
            CategoryMatcher::Row { .. } => CategoryBasis::Row { rule: rule.id },
            CategoryMatcher::SourceCategory { .. } => {
                CategoryBasis::SourceCategory { rule: rule.id }
            }
            CategoryMatcher::DescriptionContains { .. } | CategoryMatcher::Description { .. } => {
                CategoryBasis::Description { rule: rule.id }
            }
        },
    }
}

fn proposal_assignment(proposed: &CategoryRuleProposal) -> CategoryAssignment {
    CategoryAssignment::Assigned {
        category: proposed.category,
        basis: match &proposed.matcher {
            CategoryMatcher::Row { .. } => CategoryBasis::Row { rule: proposed.id },
            CategoryMatcher::SourceCategory { .. } => {
                CategoryBasis::SourceCategory { rule: proposed.id }
            }
            CategoryMatcher::DescriptionContains { .. } | CategoryMatcher::Description { .. } => {
                CategoryBasis::Description { rule: proposed.id }
            }
        },
    }
}

/// Group changed category assignments by month and category pair.
pub fn group_category_impacts(
    rows: impl IntoIterator<Item = CategoryImpactRow>,
) -> Result<CategoryImpact, CategoryImpactError> {
    let mut grouped =
        BTreeMap::<(Date, Option<CategoryId>, CategoryId, CurrencyCode), (Money, u64)>::new();
    let mut total_rows = 0_u64;

    for row in rows {
        let amount = row.amount.checked_negate()?;
        let key = (row.month, row.from, row.to, amount.currency());
        let entry = grouped
            .entry(key)
            .or_insert((Money::zero(amount.currency()), 0));
        entry.0 = entry.0.try_add(amount)?;
        entry.1 = entry
            .1
            .checked_add(1)
            .ok_or(CategoryImpactError::CountOverflow)?;
        total_rows = total_rows
            .checked_add(1)
            .ok_or(CategoryImpactError::CountOverflow)?;
    }

    let mut months: Vec<CategoryImpactMonth> = Vec::new();
    for ((month, from, to, _currency), (amount, rows)) in grouped {
        match months.last_mut() {
            Some(existing) if existing.month == month => {
                existing.moved.push(CategoryImpactMove {
                    from,
                    to,
                    amount,
                    rows,
                });
            }
            _ => months.push(CategoryImpactMonth {
                month,
                moved: vec![CategoryImpactMove {
                    from,
                    to,
                    amount,
                    rows,
                }],
            }),
        }
    }

    Ok(CategoryImpact {
        rows: total_rows,
        months,
    })
}

/// Basis-point denominator for share-based category splits (100% = 10,000 bps).
pub const CATEGORY_SPLIT_BPS_TOTAL: u32 = 10_000;

/// One resolved line of an analytical category split for a single event.
///
/// The amount is always a strictly positive minor-unit magnitude in the
/// event's cash currency; the projection applies the event's own sign
/// (`CashOut` positive outflow, `Refund` negative outflow, `Income` positive
/// earning). The underlying journal `Event` is never mutated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CategorySplitLine {
    pub category: CategoryId,
    pub amount: PostedMinor,
}

/// One share-based line expressed in basis points (1% = 100 bps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CategorySplitShare {
    pub category: CategoryId,
    pub share_bps: u32,
}

/// Caller input for defining or replacing an event's analytical category split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CategorySplitInput {
    /// Exact minor-unit amounts summing to 100% of the operation's cash leg.
    Amounts(Vec<CategorySplitLine>),
    /// Basis-point shares summing to 10,000 bps; rounding remainder goes to the
    /// largest line (tie-broken by smallest `CategoryId`).
    Shares(Vec<CategorySplitShare>),
}

/// Validation errors when defining or applying an analytical category split.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CategorySplitError {
    #[error("category split must contain at least one line")]
    Empty,
    #[error("duplicate category {category:?} in split")]
    DuplicateCategory { category: CategoryId },
    #[error("split amount must be strictly positive, got {amount}")]
    NonPositiveAmount { amount: i64 },
    #[error("split share_bps must be strictly positive, got {share_bps}")]
    NonPositiveShare { share_bps: u32 },
    #[error("split shares must sum to {CATEGORY_SPLIT_BPS_TOTAL} bps, got {total_bps}")]
    InvalidShareTotal { total_bps: u64 },
    #[error("split amounts sum to {actual}, expected {expected}")]
    AmountMismatch { expected: i64, actual: i128 },
    #[error("analytical category split is only supported for CashOut, Refund, and Income events")]
    UnsupportedEventKind,
    #[error("event must have exactly one cash leg to define a category split, found {count}")]
    AmbiguousCashLeg { count: usize },
    #[error("target event cash leg amount must be non-zero")]
    ZeroTargetAmount,
    #[error("overflow while resolving category split")]
    Overflow,
}

/// Extracts the positive cash-leg magnitude and currency for an event that can
/// carry an analytical category split (`CashOut`, `Refund`, or `Income`).
pub fn event_split_target_amount(event: &Event) -> Result<Money, CategorySplitError> {
    if !matches!(
        &event.kind,
        EventKind::CashOut { .. } | EventKind::Refund { .. } | EventKind::Income { .. }
    ) {
        return Err(CategorySplitError::UnsupportedEventKind);
    }
    let mut cash_legs = event
        .legs
        .iter()
        .filter(|leg| matches!(leg.kind, LegKind::Cash))
        .filter_map(|leg| leg.cash_effect());
    let first = cash_legs
        .next()
        .ok_or(CategorySplitError::AmbiguousCashLeg { count: 0 })?;
    let extra = cash_legs.count();
    if extra > 0 {
        return Err(CategorySplitError::AmbiguousCashLeg { count: 1 + extra });
    }
    let magnitude = first
        .amount()
        .raw()
        .checked_abs()
        .ok_or(CategorySplitError::Overflow)?;
    if magnitude == 0 {
        return Err(CategorySplitError::ZeroTargetAmount);
    }
    Ok(Money::new(PostedMinor::new(magnitude), first.currency()))
}

/// Validates and resolves a category split input into exact positive minor-unit
/// lines summing to `target_amount`.
///
/// For `CategorySplitInput::Shares`, floor division computes each line's base
/// amount and the rounding remainder is assigned to the line with the largest
/// `share_bps` (ties broken deterministically by smallest `CategoryId`).
pub fn resolve_category_split(
    target_amount: i64,
    input: CategorySplitInput,
) -> Result<Vec<CategorySplitLine>, CategorySplitError> {
    if target_amount <= 0 {
        return Err(CategorySplitError::ZeroTargetAmount);
    }
    match input {
        CategorySplitInput::Amounts(lines) => {
            if lines.is_empty() {
                return Err(CategorySplitError::Empty);
            }
            let mut seen = BTreeSet::new();
            let mut total = 0_i128;
            for line in &lines {
                if !seen.insert(line.category) {
                    return Err(CategorySplitError::DuplicateCategory {
                        category: line.category,
                    });
                }
                let raw = line.amount.raw();
                if raw <= 0 {
                    return Err(CategorySplitError::NonPositiveAmount { amount: raw });
                }
                total = total
                    .checked_add(i128::from(raw))
                    .ok_or(CategorySplitError::Overflow)?;
            }
            if total != i128::from(target_amount) {
                return Err(CategorySplitError::AmountMismatch {
                    expected: target_amount,
                    actual: total,
                });
            }
            Ok(lines)
        }
        CategorySplitInput::Shares(shares) => {
            if shares.is_empty() {
                return Err(CategorySplitError::Empty);
            }
            let mut seen = BTreeSet::new();
            let mut total_bps = 0_u64;
            for share in &shares {
                if !seen.insert(share.category) {
                    return Err(CategorySplitError::DuplicateCategory {
                        category: share.category,
                    });
                }
                if share.share_bps == 0 {
                    return Err(CategorySplitError::NonPositiveShare {
                        share_bps: share.share_bps,
                    });
                }
                total_bps = total_bps
                    .checked_add(u64::from(share.share_bps))
                    .ok_or(CategorySplitError::Overflow)?;
            }
            if total_bps != u64::from(CATEGORY_SPLIT_BPS_TOTAL) {
                return Err(CategorySplitError::InvalidShareTotal { total_bps });
            }
            let target = i128::from(target_amount);
            let denom = i128::from(CATEGORY_SPLIT_BPS_TOTAL);
            let mut resolved = Vec::with_capacity(shares.len());
            let mut allocated = 0_i128;
            for share in &shares {
                let numerator = target
                    .checked_mul(i128::from(share.share_bps))
                    .ok_or(CategorySplitError::Overflow)?;
                let base = numerator / denom;
                let base_i64 = i64::try_from(base).map_err(|_| CategorySplitError::Overflow)?;
                resolved.push(CategorySplitLine {
                    category: share.category,
                    amount: PostedMinor::new(base_i64),
                });
                allocated = allocated
                    .checked_add(base)
                    .ok_or(CategorySplitError::Overflow)?;
            }
            let remainder = target
                .checked_sub(allocated)
                .ok_or(CategorySplitError::Overflow)?;
            if remainder != 0 {
                // Assign remainder to the largest share line; break ties by smallest CategoryId.
                let (winner_idx, _) = shares
                    .iter()
                    .enumerate()
                    .max_by(|(_, a), (_, b)| {
                        a.share_bps
                            .cmp(&b.share_bps)
                            .then_with(|| b.category.cmp(&a.category))
                    })
                    .ok_or(CategorySplitError::Empty)?;
                let updated = i128::from(resolved[winner_idx].amount.raw())
                    .checked_add(remainder)
                    .ok_or(CategorySplitError::Overflow)?;
                let updated_i64 =
                    i64::try_from(updated).map_err(|_| CategorySplitError::Overflow)?;
                resolved[winner_idx].amount = PostedMinor::new(updated_i64);
            }
            // Reject degenerate zero-amount lines that can happen if target_amount is tiny.
            for line in &resolved {
                if line.amount.raw() <= 0 {
                    return Err(CategorySplitError::NonPositiveAmount {
                        amount: line.amount.raw(),
                    });
                }
            }
            Ok(resolved)
        }
    }
}

#[cfg(test)]
mod tests {
    use time::{Date, macros::date};

    use crate::ids::{CategoryId, CategoryRuleId};
    use crate::money::{CurrencyCode, Money, PostedMinor};

    use super::{
        CategoryAssignment, CategoryBasis, CategoryImpactRow, CategoryInterval, CategoryMatcher,
        CategoryRule, CategoryRuleProposal, CategorySplitError, CategorySplitInput,
        CategorySplitLine, CategorySplitShare, CategorySubject, DescriptionMatchMode, assign,
        assign_with_proposed, group_category_impacts, resolve_category_split,
    };

    fn rule(
        id: u128,
        version: u32,
        matcher: CategoryMatcher,
        from: Option<Date>,
        to: Option<Date>,
        category: u128,
    ) -> CategoryRule {
        CategoryRule {
            id: CategoryRuleId(uuid::Uuid::from_u128(id)),
            version,
            interval: CategoryInterval { from, to },
            matcher,
            category: CategoryId(uuid::Uuid::from_u128(category)),
        }
    }

    #[test]
    fn a_merchant_that_changed_its_trade_is_not_miscategorised_backwards() {
        // The shop sold pies until 2025 and umbrellas after. One string, two
        // meanings — the same problem instrument aliases solve with an interval
        // (crates/iaam-ingest/src/csv_source.rs:47).
        let pies = 10;
        let umbrellas = 20;
        let rules = vec![
            rule(
                1,
                1,
                CategoryMatcher::DescriptionContains {
                    text: "ЛАВКА".into(),
                },
                None,
                Some(date!(2025 - 12 - 31)),
                pies,
            ),
            rule(
                2,
                2,
                CategoryMatcher::DescriptionContains {
                    text: "ЛАВКА".into(),
                },
                Some(date!(2026 - 01 - 01)),
                None,
                umbrellas,
            ),
        ];
        let subject = |on| CategorySubject {
            row_key: None,
            source_category: None,
            counterparty: None,
            description: Some("Лавка на углу"),
            on,
        };

        assert!(matches!(
            assign(&subject(date!(2024 - 06 - 01)), &rules),
            CategoryAssignment::Assigned { category, .. }
                if category == CategoryId(uuid::Uuid::from_u128(pies))
        ));
        assert!(matches!(
            assign(&subject(date!(2026 - 08 - 01)), &rules),
            CategoryAssignment::Assigned { category, .. }
                if category == CategoryId(uuid::Uuid::from_u128(umbrellas))
        ));
    }

    #[test]
    fn a_hand_made_row_decision_outranks_a_later_blanket_rule() {
        // R12: the owner said what this particular purchase was. A rule written
        // afterwards about the same merchant must not overwrite that.
        let by_hand = 10;
        let blanket = 20;
        let rules = vec![
            rule(
                1,
                1,
                CategoryMatcher::Row {
                    key: "row-7".into(),
                },
                None,
                None,
                by_hand,
            ),
            rule(
                2,
                9,
                CategoryMatcher::DescriptionContains {
                    text: "ЛАВКА".into(),
                },
                None,
                None,
                blanket,
            ),
        ];
        let subject = CategorySubject {
            row_key: Some("row-7"),
            source_category: None,
            counterparty: None,
            description: Some("Лавка на углу"),
            on: date!(2026 - 08 - 01),
        };
        assert!(matches!(
            assign(&subject, &rules),
            CategoryAssignment::Assigned {
                basis: CategoryBasis::Row { .. },
                category,
            } if category == CategoryId(uuid::Uuid::from_u128(by_hand))
        ));
    }

    #[test]
    fn the_sources_category_outranks_a_description_rule() {
        let from_source = 10;
        let from_text = 20;
        let rules = vec![
            rule(
                1,
                1,
                CategoryMatcher::SourceCategory {
                    value: "Супермаркеты".into(),
                },
                None,
                None,
                from_source,
            ),
            rule(
                2,
                5,
                CategoryMatcher::DescriptionContains {
                    text: "ЛАВКА".into(),
                },
                None,
                None,
                from_text,
            ),
        ];
        let subject = CategorySubject {
            row_key: None,
            source_category: Some("Супермаркеты"),
            counterparty: None,
            description: Some("Лавка на углу"),
            on: date!(2026 - 08 - 01),
        };
        assert!(matches!(
            assign(&subject, &rules),
            CategoryAssignment::Assigned {
                basis: CategoryBasis::SourceCategory { .. },
                category,
            } if category == CategoryId(uuid::Uuid::from_u128(from_source))
        ));
    }

    #[test]
    fn a_row_no_rule_covers_is_not_decomposed_rather_than_bucketed() {
        let rules = vec![];
        let subject = CategorySubject {
            row_key: None,
            source_category: Some("Супермаркеты"),
            counterparty: None,
            description: Some("Лавка на углу"),
            on: date!(2026 - 08 - 01),
        };
        // No "Other". A silent catch-all is how a decomposition stops meaning
        // anything, which is exactly the state Actual Budget's categories are in.
        assert!(matches!(
            assign(&subject, &rules),
            CategoryAssignment::NotDecomposed
        ));
    }

    #[test]
    fn an_empty_matcher_matches_nothing() {
        let rules = vec![rule(
            1,
            1,
            CategoryMatcher::DescriptionContains {
                text: String::new(),
            },
            None,
            None,
            10,
        )];
        let subject = CategorySubject {
            row_key: None,
            source_category: None,
            counterparty: None,
            description: Some("Лавка на углу"),
            on: date!(2026 - 08 - 01),
        };
        assert!(matches!(
            assign(&subject, &rules),
            CategoryAssignment::NotDecomposed
        ));
    }

    #[test]
    fn among_rules_of_one_kind_the_highest_version_wins() {
        let old = 10;
        let new = 20;
        let rules = vec![
            rule(
                1,
                1,
                CategoryMatcher::SourceCategory {
                    value: "Супермаркеты".into(),
                },
                None,
                None,
                old,
            ),
            rule(
                2,
                2,
                CategoryMatcher::SourceCategory {
                    value: "Супермаркеты".into(),
                },
                None,
                None,
                new,
            ),
        ];
        let subject = CategorySubject {
            row_key: None,
            source_category: Some("Супермаркеты"),
            counterparty: None,
            description: Some(""),
            on: date!(2026 - 08 - 01),
        };
        assert!(matches!(
            assign(&subject, &rules),
            CategoryAssignment::Assigned { category, .. }
                if category == CategoryId(uuid::Uuid::from_u128(new))
        ));
    }
    #[test]
    fn overlapping_description_rules_choose_the_longest_match_not_slice_order() {
        let short = rule(
            1,
            1,
            CategoryMatcher::DescriptionContains {
                text: "market".into(),
            },
            None,
            None,
            10,
        );
        let long = rule(
            2,
            1,
            CategoryMatcher::Description {
                text: "corner market".into(),
                mode: DescriptionMatchMode::Contains,
            },
            None,
            None,
            20,
        );
        let subject = CategorySubject {
            row_key: None,
            source_category: None,
            counterparty: None,
            description: Some("Corner Market on Main"),
            on: date!(2026 - 08 - 01),
        };

        for rules in [vec![short.clone(), long.clone()], vec![long, short]] {
            assert_eq!(
                assign(&subject, &rules),
                CategoryAssignment::Assigned {
                    category: CategoryId(uuid::Uuid::from_u128(20)),
                    basis: CategoryBasis::Description {
                        rule: CategoryRuleId(uuid::Uuid::from_u128(2)),
                    },
                }
            );
        }
    }

    #[test]
    fn description_match_modes_are_case_insensitive_and_bounded() {
        let subject = |description| CategorySubject {
            row_key: None,
            source_category: None,
            counterparty: None,
            description: Some(description),
            on: date!(2026 - 08 - 01),
        };
        for (mode, description, matches) in [
            (DescriptionMatchMode::Equals, "CORNER SHOP", true),
            (DescriptionMatchMode::Equals, "CORNER SHOP AT NOON", false),
            (
                DescriptionMatchMode::StartsWith,
                "CORNER SHOP AT NOON",
                true,
            ),
            (DescriptionMatchMode::StartsWith, "A CORNER SHOP", false),
            (DescriptionMatchMode::Contains, "A CORNER SHOP", true),
        ] {
            let rules = [rule(
                1,
                1,
                CategoryMatcher::Description {
                    text: "corner shop".into(),
                    mode,
                },
                None,
                None,
                10,
            )];
            assert_eq!(
                matches!(
                    assign(&subject(description), &rules),
                    CategoryAssignment::Assigned { .. }
                ),
                matches
            );
        }
    }

    #[test]
    fn a_proposal_is_newest_without_a_fabricated_version() {
        let proposal_id = CategoryRuleId(uuid::Uuid::from_u128(3));
        let rules = vec![rule(
            1,
            1,
            CategoryMatcher::SourceCategory {
                value: "Пекарни".into(),
            },
            None,
            None,
            10,
        )];
        let proposal = CategoryRuleProposal {
            id: proposal_id,
            interval: CategoryInterval {
                from: None,
                to: None,
            },
            matcher: CategoryMatcher::SourceCategory {
                value: "Пекарни".into(),
            },
            category: CategoryId(uuid::Uuid::from_u128(20)),
        };
        let subject = CategorySubject {
            row_key: None,
            source_category: Some("Пекарни"),
            counterparty: None,
            description: None,
            on: date!(2026 - 08 - 01),
        };

        let first = assign_with_proposed(&subject, &rules, &proposal);
        let second = assign_with_proposed(&subject, &rules, &proposal);
        assert_eq!(first, second);
        assert_eq!(
            first,
            CategoryAssignment::Assigned {
                category: CategoryId(uuid::Uuid::from_u128(20)),
                basis: CategoryBasis::SourceCategory { rule: proposal_id },
            }
        );
    }

    #[test]
    fn proposals_respect_interval_and_existing_higher_precedence() {
        let row_category = CategoryId(uuid::Uuid::from_u128(10));
        let source_category = CategoryId(uuid::Uuid::from_u128(20));
        let description_category = CategoryId(uuid::Uuid::from_u128(30));
        let subject = CategorySubject {
            row_key: Some("row-1"),
            source_category: Some("Supermarkets"),
            counterparty: None,
            description: Some("Corner shop"),
            on: date!(2026 - 08 - 01),
        };
        let row_rule = rule(
            1,
            1,
            CategoryMatcher::Row {
                key: "row-1".into(),
            },
            None,
            None,
            10,
        );
        let source_proposal = CategoryRuleProposal {
            id: CategoryRuleId(uuid::Uuid::from_u128(2)),
            interval: CategoryInterval {
                from: None,
                to: None,
            },
            matcher: CategoryMatcher::SourceCategory {
                value: "Supermarkets".into(),
            },
            category: source_category,
        };
        assert_eq!(
            assign_with_proposed(&subject, &[row_rule], &source_proposal),
            CategoryAssignment::Assigned {
                category: row_category,
                basis: CategoryBasis::Row {
                    rule: CategoryRuleId(uuid::Uuid::from_u128(1)),
                },
            }
        );

        let outside_interval = CategoryRuleProposal {
            id: CategoryRuleId(uuid::Uuid::from_u128(3)),
            interval: CategoryInterval {
                from: Some(date!(2027 - 01 - 01)),
                to: None,
            },
            matcher: CategoryMatcher::DescriptionContains {
                text: "shop".into(),
            },
            category: description_category,
        };
        assert_eq!(
            assign_with_proposed(&subject, &[], &outside_interval),
            CategoryAssignment::NotDecomposed
        );
    }

    #[test]
    fn proposals_assign_row_and_description_matchers() {
        let subject = CategorySubject {
            row_key: Some("row-1"),
            source_category: None,
            counterparty: Some("Cafe"),
            description: None,
            on: date!(2026 - 08 - 01),
        };
        for (id, matcher, category, basis) in [
            (
                1,
                CategoryMatcher::Row {
                    key: "row-1".into(),
                },
                10,
                CategoryBasis::Row {
                    rule: CategoryRuleId(uuid::Uuid::from_u128(1)),
                },
            ),
            (
                2,
                CategoryMatcher::DescriptionContains {
                    text: "cafe".into(),
                },
                20,
                CategoryBasis::Description {
                    rule: CategoryRuleId(uuid::Uuid::from_u128(2)),
                },
            ),
        ] {
            let proposal = CategoryRuleProposal {
                id: CategoryRuleId(uuid::Uuid::from_u128(id)),
                interval: CategoryInterval {
                    from: None,
                    to: None,
                },
                matcher,
                category: CategoryId(uuid::Uuid::from_u128(category)),
            };
            assert_eq!(
                assign_with_proposed(&subject, &[], &proposal),
                CategoryAssignment::Assigned {
                    category: CategoryId(uuid::Uuid::from_u128(category)),
                    basis,
                }
            );
        }
    }

    #[test]
    fn category_impacts_keep_distinct_moves_in_one_month() {
        let grouped = group_category_impacts([
            CategoryImpactRow {
                month: date!(2026 - 08 - 01),
                from: None,
                to: CategoryId(uuid::Uuid::from_u128(1)),
                amount: Money::new(PostedMinor::new(-1_000), CurrencyCode::Rub),
            },
            CategoryImpactRow {
                month: date!(2026 - 08 - 01),
                from: None,
                to: CategoryId(uuid::Uuid::from_u128(2)),
                amount: Money::new(PostedMinor::new(-2_000), CurrencyCode::Rub),
            },
        ])
        .expect("group impacts");

        assert_eq!(grouped.rows, 2);
        assert_eq!(grouped.months.len(), 1);
        assert_eq!(grouped.months[0].moved.len(), 2);
        assert_eq!(grouped.months[0].moved[1].rows, 1);
    }

    #[test]
    fn category_impacts_negate_and_group_amounts_and_counts() {
        let from = None;
        let to = CategoryId(uuid::Uuid::from_u128(20));
        let grouped = group_category_impacts([
            CategoryImpactRow {
                month: date!(2026 - 07 - 01),
                from,
                to,
                amount: Money::new(PostedMinor::new(-1_000), CurrencyCode::Rub),
            },
            CategoryImpactRow {
                month: date!(2026 - 07 - 01),
                from,
                to,
                amount: Money::new(PostedMinor::new(-2_000), CurrencyCode::Rub),
            },
            CategoryImpactRow {
                month: date!(2026 - 08 - 01),
                from,
                to,
                amount: Money::new(PostedMinor::new(-3_000), CurrencyCode::Rub),
            },
        ])
        .expect("group impacts");

        assert_eq!(grouped.rows, 3);
        assert_eq!(grouped.months.len(), 2);
        assert_eq!(grouped.months[0].month, date!(2026 - 07 - 01));
        assert_eq!(grouped.months[0].moved[0].rows, 2);
        assert_eq!(
            grouped.months[0].moved[0].amount,
            Money::new(PostedMinor::new(3_000), CurrencyCode::Rub)
        );
        assert_eq!(grouped.months[1].moved[0].rows, 1);
        assert_eq!(
            grouped.months[1].moved[0].amount,
            Money::new(PostedMinor::new(3_000), CurrencyCode::Rub)
        );
    }

    #[test]
    fn resolve_split_exact_amounts_accepts_matching_sum() {
        let groceries = CategoryId(uuid::Uuid::from_u128(1));
        let electronics = CategoryId(uuid::Uuid::from_u128(2));
        let lines = resolve_category_split(
            10_000,
            CategorySplitInput::Amounts(vec![
                CategorySplitLine {
                    category: groceries,
                    amount: PostedMinor::new(6_000),
                },
                CategorySplitLine {
                    category: electronics,
                    amount: PostedMinor::new(4_000),
                },
            ]),
        )
        .expect("matching exact split");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].amount, PostedMinor::new(6_000));
        assert_eq!(lines[1].amount, PostedMinor::new(4_000));
    }

    #[test]
    fn resolve_split_rejects_mismatch_duplicates_and_non_positive() {
        let a = CategoryId(uuid::Uuid::from_u128(1));
        let b = CategoryId(uuid::Uuid::from_u128(2));
        assert!(matches!(
            resolve_category_split(100, CategorySplitInput::Amounts(vec![])),
            Err(CategorySplitError::Empty)
        ));
        assert!(matches!(
            resolve_category_split(
                100,
                CategorySplitInput::Amounts(vec![
                    CategorySplitLine {
                        category: a,
                        amount: PostedMinor::new(60),
                    },
                    CategorySplitLine {
                        category: b,
                        amount: PostedMinor::new(39),
                    },
                ]),
            ),
            Err(CategorySplitError::AmountMismatch {
                expected: 100,
                actual: 99,
            })
        ));
        assert!(matches!(
            resolve_category_split(
                100,
                CategorySplitInput::Amounts(vec![
                    CategorySplitLine {
                        category: a,
                        amount: PostedMinor::new(50),
                    },
                    CategorySplitLine {
                        category: a,
                        amount: PostedMinor::new(50),
                    },
                ]),
            ),
            Err(CategorySplitError::DuplicateCategory { .. })
        ));
        assert!(matches!(
            resolve_category_split(
                100,
                CategorySplitInput::Amounts(vec![
                    CategorySplitLine {
                        category: a,
                        amount: PostedMinor::new(100),
                    },
                    CategorySplitLine {
                        category: b,
                        amount: PostedMinor::new(0),
                    },
                ]),
            ),
            Err(CategorySplitError::NonPositiveAmount { amount: 0 })
        ));
    }

    #[test]
    fn resolve_split_shares_puts_remainder_on_largest_line_with_deterministic_tie_break() {
        let small_id = CategoryId(uuid::Uuid::from_u128(1));
        let large_id = CategoryId(uuid::Uuid::from_u128(2));
        // 101 minor units split 60% / 40%: floor gives 60 and 40, remainder 1 -> 60% line gets 61.
        let lines = resolve_category_split(
            101,
            CategorySplitInput::Shares(vec![
                CategorySplitShare {
                    category: small_id,
                    share_bps: 4_000,
                },
                CategorySplitShare {
                    category: large_id,
                    share_bps: 6_000,
                },
            ]),
        )
        .expect("60/40 share split");
        assert_eq!(lines[0].amount, PostedMinor::new(40));
        assert_eq!(lines[1].amount, PostedMinor::new(61));

        // Tie-break: equal 50/50 split of 101 minor units -> smallest CategoryId gets remainder 1.
        let tied = resolve_category_split(
            101,
            CategorySplitInput::Shares(vec![
                CategorySplitShare {
                    category: large_id,
                    share_bps: 5_000,
                },
                CategorySplitShare {
                    category: small_id,
                    share_bps: 5_000,
                },
            ]),
        )
        .expect("50/50 tied split");
        assert_eq!(tied[0].category, large_id);
        assert_eq!(tied[0].amount, PostedMinor::new(50));
        assert_eq!(tied[1].category, small_id);
        assert_eq!(tied[1].amount, PostedMinor::new(51));

        assert!(matches!(
            resolve_category_split(
                100,
                CategorySplitInput::Shares(vec![CategorySplitShare {
                    category: small_id,
                    share_bps: 9_999,
                }]),
            ),
            Err(CategorySplitError::InvalidShareTotal { total_bps: 9_999 })
        ));
    }
}
