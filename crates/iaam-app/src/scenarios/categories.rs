//! Scenarios for the owner's category reference and assignment rules.

use std::collections::{BTreeMap, BTreeSet};

use iaam_core::category::{
    CategoryAssignment, CategoryImpactRow, CategoryInterval, CategoryMatcher, CategoryRule,
    CategoryRuleProposal, CategorySplitInput, CategorySplitLine, CategorySubject,
    assign_with_proposed, event_split_target_amount, group_category_impacts,
    resolve_category_split, row_key as category_row_key,
};
use iaam_core::event::Event;
use iaam_core::event::kind::EventKind;
use iaam_core::ids::{CategoryGroupId, CategoryId, CategoryRuleId, EventId};
use iaam_core::money::Money;
use iaam_core::projection::money_flow::CategoryIndex;

use crate::AppServices;
use crate::error::AppError;
use crate::ports::{
    CategoryGroupView, CategoryRuleUpsert, CategoryRuleView, CategoryView, EventCategorySplitView,
    Principal, StoreTx, TxResult,
};

#[derive(Debug, Clone)]
pub struct CategoryRuleInput {
    pub matcher: CategoryMatcher,
    pub category: CategoryId,
    pub interval: CategoryInterval,
    pub replaces: Option<CategoryRuleId>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryRuleImpact {
    /// Every affected journal row, before the monthly aggregates below.
    pub preview_rows: Vec<CategoryPreviewRow>,
    /// By month, oldest first: what moved, and between which categories.
    pub months: Vec<MonthlyImpact>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryPreviewRow {
    /// The exact key consumed by `CategoryMatcher::Row`, when the event has one.
    pub row_key: Option<String>,
    /// `None` means the row was not previously decomposed.
    pub from: Option<CategoryId>,
    pub to: CategoryId,
    pub amount: Money,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonthlyImpact {
    /// First day of the month.
    pub month: time::Date,
    pub moved: Vec<CategoryMove>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryMove {
    /// `None` means the row was not previously decomposed.
    pub from: Option<CategoryId>,
    pub to: CategoryId,
    pub amount: Money,
    pub rows: u64,
}

pub async fn create_group(
    services: &AppServices,
    principal: &Principal,
    title: &str,
    is_income: bool,
) -> Result<CategoryGroupId, AppError> {
    services
        .categories
        .create_group(principal.owner, title.to_owned(), is_income)
        .await
        .map(|group| group.id)
}

pub async fn retire_group(
    services: &AppServices,
    principal: &Principal,
    group: CategoryGroupId,
) -> Result<(), AppError> {
    services
        .categories
        .retire_group(principal.owner, group)
        .await
}

pub async fn list_categories(
    services: &AppServices,
    principal: &Principal,
) -> Result<Vec<CategoryView>, AppError> {
    services.categories.list_categories(principal.owner).await
}

pub async fn list_groups(
    services: &AppServices,
    principal: &Principal,
) -> Result<Vec<CategoryGroupView>, AppError> {
    services.categories.list_groups(principal.owner).await
}

pub async fn create_category(
    services: &AppServices,
    principal: &Principal,
    group: CategoryGroupId,
    title: &str,
) -> Result<CategoryId, AppError> {
    match services
        .categories
        .create_category(principal.owner, group, title.to_owned())
        .await
    {
        Err(AppError::CategoryGroupRetired { id }) => Err(AppError::Invalid {
            field: "group".to_owned(),
            expected: "an active category group".to_owned(),
            actual: id,
        }),
        Ok(category) => Ok(category.id),
        Err(error) => Err(error),
    }
}

pub async fn retire_category(
    services: &AppServices,
    principal: &Principal,
    category: CategoryId,
) -> Result<(), AppError> {
    services
        .categories
        .retire_category(principal.owner, category)
        .await
}

pub async fn create_category_rule(
    services: &AppServices,
    principal: &Principal,
    input: CategoryRuleInput,
) -> Result<CategoryRuleView, AppError> {
    if input
        .interval
        .from
        .zip(input.interval.to)
        .is_some_and(|(from, to)| from > to)
    {
        return Err(AppError::Invalid {
            field: "interval".to_owned(),
            expected: "from no later than to".to_owned(),
            actual: format!("{:?}", input.interval),
        });
    }

    let rule = CategoryRuleUpsert {
        matcher: input.matcher,
        category: input.category,
        valid_from: input.interval.from,
        valid_to: input.interval.to,
    };
    let owner = principal.owner;
    let replaces = input.replaces;
    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            let created = tx.create_category_rule(owner, rule, replaces)?;
            // A create or an edit (a replacement carries `replaces`) can change
            // what any past event in the journal decomposes to, not only a
            // future one, so the projection is rebuilt in the same transaction
            // rather than left to go stale or split across two commits
            // (spec §4.7, ADR 0042 point 1).
            tx.rebuild_category_index(owner)?;
            Ok(Box::new(created) as TxResult)
        }))
        .await?;
    result
        .downcast::<CategoryRuleView>()
        .map(|created| *created)
        .map_err(|_| {
            AppError::Store("category rule creation returned an unexpected result".to_owned())
        })
}

pub async fn list_category_rules(
    services: &AppServices,
    principal: &Principal,
) -> Result<Vec<CategoryRuleView>, AppError> {
    services
        .categories
        .list_category_rules(principal.owner)
        .await
}

pub async fn preview_category_rule(
    services: &AppServices,
    principal: &Principal,
    proposed: &CategoryRuleProposal,
) -> Result<CategoryRuleImpact, AppError> {
    preview_category_rules(services, principal, std::slice::from_ref(proposed))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| AppError::Store("category rule preview returned no result".to_owned()))
}

pub async fn preview_category_rules(
    services: &AppServices,
    principal: &Principal,
    proposed: &[CategoryRuleProposal],
) -> Result<Vec<CategoryRuleImpact>, AppError> {
    let active_rules = services
        .categories
        .list_category_rules(principal.owner)
        .await?
        .into_iter()
        .filter(|rule| rule.retired_at.is_none())
        .map(domain_rule)
        .collect::<Result<Vec<_>, _>>()?;
    let events = services
        .store
        .load_events_through(principal.owner, time::Date::MAX)
        .await?;
    let splits = services
        .categories
        .list_event_category_splits(principal.owner)
        .await?;

    proposed
        .iter()
        .map(|proposal| preview_category_rule_from(&events, &active_rules, &splits, proposal))
        .collect()
}

fn preview_category_rule_from(
    events: &[Event],
    active_rules: &[CategoryRule],
    splits: &BTreeMap<EventId, Vec<CategorySplitLine>>,
    proposed: &CategoryRuleProposal,
) -> Result<CategoryRuleImpact, AppError> {
    let current = LoadedCategoryIndex {
        rules: active_rules.to_vec(),
        versions: Vec::new(),
        categories: Vec::new(),
        category_count: 0,
        proposed: None,
        splits: splits.clone(),
    };
    let proposed_index = LoadedCategoryIndex {
        rules: active_rules.to_vec(),
        versions: Vec::new(),
        categories: Vec::new(),
        category_count: 0,
        proposed: Some(proposed.clone()),
        splits: splits.clone(),
    };
    let mut moved = Vec::new();
    let mut preview_rows = Vec::new();
    for event in events {
        if !matches!(event.kind, EventKind::CashOut { .. }) {
            continue;
        }
        // An explicit valid 100% split overrides category rules in MoneyFlow,
        // so preview must not promise that a new rule will move it.
        if let Some(lines) = current.split(event)
            && let Ok(target) = event_split_target_amount(event)
            && resolve_category_split(
                target.amount().raw(),
                CategorySplitInput::Amounts(lines.to_vec()),
            )
            .is_ok()
        {
            continue;
        }

        let previous = match current.assignment(event) {
            CategoryAssignment::Assigned { category, .. } => Some(category),
            CategoryAssignment::NotDecomposed => None,
        };
        let CategoryAssignment::Assigned { category: next, .. } = proposed_index.assignment(event)
        else {
            continue;
        };
        if previous == Some(next) {
            continue;
        }

        let on = event
            .dates
            .effective_date()
            .ok_or_else(|| AppError::Invalid {
                field: "event.date".to_owned(),
                expected: "an effective date".to_owned(),
                actual: event.id.0.to_string(),
            })?;
        let month = time::Date::from_calendar_date(on.year(), on.month(), 1).map_err(|error| {
            AppError::Invalid {
                field: "event.date".to_owned(),
                expected: "a valid calendar date".to_owned(),
                actual: error.to_string(),
            }
        })?;
        let EventKind::CashOut { amount } = event.kind else {
            unreachable!("cash-out kind was checked above");
        };
        moved.push(CategoryImpactRow {
            month,
            from: previous,
            to: next,
            amount,
        });
        preview_rows.push(CategoryPreviewRow {
            row_key: category_row_key(event).map(str::to_owned),
            from: previous,
            to: next,
            amount,
        });
    }

    let grouped = group_category_impacts(moved)
        .map_err(|error| AppError::Store(format!("aggregate category preview: {error}")))?;
    Ok(CategoryRuleImpact {
        preview_rows,
        months: grouped
            .months
            .into_iter()
            .map(|month| MonthlyImpact {
                month: month.month,
                moved: month
                    .moved
                    .into_iter()
                    .map(|movement| CategoryMove {
                        from: movement.from,
                        to: movement.to,
                        amount: movement.amount,
                        rows: movement.rows,
                    })
                    .collect(),
            })
            .collect(),
    })
}

pub async fn retire_category_rule(
    services: &AppServices,
    principal: &Principal,
    rule: CategoryRuleId,
) -> Result<(), AppError> {
    let owner = principal.owner;
    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            tx.retire_category_rule(owner, rule)?;
            // A retired rule can leave events it used to decompose with no rule
            // left that matches them, which must surface as an absent row rather
            // than a stale one (spec §4.7, ADR 0042 point 1).
            tx.rebuild_category_index(owner)?;
            Ok(Box::new(()) as TxResult)
        }))
        .await?;
    result.downcast::<()>().map(|_| ()).map_err(|_| {
        AppError::Store("category rule retirement returned an unexpected result".to_owned())
    })
}

pub(crate) struct LoadedCategoryIndex {
    rules: Vec<CategoryRule>,
    versions: Vec<u32>,
    /// The owner's whole category reference exactly as it was read, retired
    /// included. Held so that an answer folded under the rules above can name
    /// the categories it decided with, out of the same read that produced
    /// `category_count` — a second read would be a second statement of what
    /// his reference holds.
    categories: Vec<CategoryView>,
    /// How many of the categories read above are not retired, and nothing else:
    /// it answers «can spending be filed anywhere», which a retired category
    /// cannot answer yes to. **It is not `categories.len()`** and must not
    /// become it — the directory keeps every category he has ever made, because
    /// a row referencing a retired one still has to be nameable.
    category_count: usize,
    proposed: Option<CategoryRuleProposal>,
    splits: BTreeMap<EventId, Vec<CategorySplitLine>>,
}

impl LoadedCategoryIndex {
    pub(crate) fn versions(&self) -> &[u32] {
        &self.versions
    }

    pub(crate) fn categories(&self) -> &[CategoryView] {
        &self.categories
    }

    pub(crate) fn has_categories(&self) -> bool {
        self.category_count > 0
    }
}

impl CategoryIndex for LoadedCategoryIndex {
    fn assignment(&self, event: &Event) -> CategoryAssignment {
        // The source's own identifier when it stated one; otherwise the key the
        // client supplied. Without the fallback a source that names no
        // identifier — a card statement, typically — cannot be corrected row by
        // row at all, and the strongest precedence level is dead for exactly
        // the imports that need it most. Provenance is untouched: it still
        // records that the source named nothing.
        // The same helper is published on journal and preview rows, so a Row
        // matcher always receives the identity the API tells the caller to use.
        let subject = CategorySubject::of(event);
        match self.proposed.as_ref() {
            Some(proposed) => assign_with_proposed(&subject, &self.rules, proposed),
            None => iaam_core::category::assign(&subject, &self.rules),
        }
    }

    fn split(&self, event: &Event) -> Option<&[CategorySplitLine]> {
        self.splits.get(&event.id).map(Vec::as_slice)
    }
}

pub(crate) async fn load_index(
    services: &AppServices,
    principal: &Principal,
) -> Result<LoadedCategoryIndex, AppError> {
    let categories = services.categories.list_categories(principal.owner).await?;
    let stored = services
        .categories
        .list_category_rules(principal.owner)
        .await?;
    let splits = services
        .categories
        .list_event_category_splits(principal.owner)
        .await?;
    index_from_stored(categories, stored, splits)
}

pub(crate) fn index_from_stored(
    categories: Vec<CategoryView>,
    stored: Vec<CategoryRuleView>,
    splits: BTreeMap<EventId, Vec<CategorySplitLine>>,
) -> Result<LoadedCategoryIndex, AppError> {
    let category_count = categories
        .iter()
        .filter(|category| category.retired_at.is_none())
        .count();
    let active = stored
        .into_iter()
        .filter(|rule| rule.retired_at.is_none())
        .map(domain_rule)
        .collect::<Result<Vec<_>, _>>()?;
    let versions = active.iter().map(|rule| rule.version).collect();
    Ok(LoadedCategoryIndex {
        rules: active,
        versions,
        categories,
        category_count,
        proposed: None,
        splits,
    })
}

/// Defines or replaces an analytical category split for one event without
/// modifying the underlying journal record.
pub async fn put_event_category_split(
    services: &AppServices,
    principal: &Principal,
    event_id: EventId,
    input: CategorySplitInput,
) -> Result<EventCategorySplitView, AppError> {
    let event = services
        .store
        .load_event(principal.owner, event_id)
        .await?
        .ok_or_else(|| AppError::NotFound {
            what: "event",
            id: event_id.inner().to_string(),
        })?;
    let target = event_split_target_amount(&event).map_err(|err| AppError::Invalid {
        field: "event".to_owned(),
        expected: "CashOut, Refund, or Income event with a single non-zero cash leg".to_owned(),
        actual: err.to_string(),
    })?;
    let lines =
        resolve_category_split(target.amount().raw(), input).map_err(|err| AppError::Invalid {
            field: "split".to_owned(),
            expected: format!(
                "positive unique categories covering 100% of {} {}",
                target.amount().raw(),
                target.currency().code()
            ),
            actual: err.to_string(),
        })?;
    let known: BTreeSet<CategoryId> = services
        .categories
        .list_categories(principal.owner)
        .await?
        .into_iter()
        .map(|category| category.id)
        .collect();
    for line in &lines {
        if !known.contains(&line.category) {
            return Err(AppError::NotFound {
                what: "category",
                id: line.category.inner().to_string(),
            });
        }
    }
    services
        .categories
        .put_event_category_split(principal.owner, event_id, target.currency(), lines.clone())
        .await?;
    Ok(EventCategorySplitView {
        event: event_id,
        currency: target.currency(),
        lines,
    })
}

/// Reads an event's analytical category split, if one is defined.
pub async fn get_event_category_split(
    services: &AppServices,
    principal: &Principal,
    event_id: EventId,
) -> Result<EventCategorySplitView, AppError> {
    services
        .categories
        .get_event_category_split(principal.owner, event_id)
        .await?
        .ok_or_else(|| AppError::NotFound {
            what: "event category split",
            id: event_id.inner().to_string(),
        })
}

/// Removes an event's analytical category split.
pub async fn delete_event_category_split(
    services: &AppServices,
    principal: &Principal,
    event_id: EventId,
) -> Result<(), AppError> {
    let deleted = services
        .categories
        .delete_event_category_split(principal.owner, event_id)
        .await?;
    if !deleted {
        return Err(AppError::NotFound {
            what: "event category split",
            id: event_id.inner().to_string(),
        });
    }
    Ok(())
}

fn domain_rule(rule: CategoryRuleView) -> Result<CategoryRule, AppError> {
    Ok(CategoryRule {
        id: rule.id,
        version: rule.version,
        interval: CategoryInterval {
            from: rule.valid_from,
            to: rule.valid_to,
        },
        matcher: rule.matcher,
        category: rule.category,
    })
}
