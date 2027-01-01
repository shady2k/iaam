//! Month-end period close scenarios with three hard blocking gates (ALX-5813).
//!
//! Reuses existing domain and scenario building blocks rather than duplicating
//! them:
//! - Gate 1 (`undecomposed_outflows`): [`iaam_core::projection::money_flow::MoneyFlow`]
//!   with [`crate::scenarios::categories::LoadedCategoryIndex`].
//! - Gate 2 (`stale_accounts`): effective (resolved) event dates including
//!   `EventKind::ControlAssertion` coverage dates, excluding retracted accounts
//!   and accounts retired on or before period end, honoring explicit per-account
//!   no-activity confirmations.
//! - Gate 3 (`unpaired_transfers`): [`crate::scenarios::transfer_pairing::propose`]
//!   over legs already restricted to the contour's accounts, reporting only
//!   candidate pairs where **both** accounts belong to the contour.

use std::collections::{BTreeMap, BTreeSet};

use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::event::Event;
use iaam_core::event::correction::resolve;
use iaam_core::event::kind::EventKind;
use iaam_core::ids::AccountId;
use iaam_core::money::{Money, PostedMinor};
use iaam_core::period_close::{
    ClosedPeriod, NoActivityConfirmation, Period, PeriodCloseInputs, PeriodCloseStatus,
    UnpairedTransferBlocker, evaluate_period_close,
};
use iaam_core::projection::money_flow::MoneyFlow;
use time::{Date, Duration, OffsetDateTime};

use crate::AppServices;
use crate::error::AppError;
use crate::ports::{AccountRetirementsView, Principal};
use crate::scenarios::categories::{LoadedCategoryIndex, load_index};
use crate::scenarios::reports::resolve_contour;
use crate::scenarios::transfer_pairing::{LegOrigin, MATCH_WINDOW_DAYS, leg_of_event, propose};

/// Result of attempting to close a contour's calendar month.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClosePeriodOutcome {
    /// All three gates passed and the period close was persisted.
    Closed(PeriodCloseStatus),
    /// At least one gate failed; nothing was written.
    Blocked(PeriodCloseStatus),
    /// The period was already closed earlier; nothing was changed.
    AlreadyClosed(PeriodCloseStatus),
}

/// Consistent read snapshot used to evaluate all three gates in one place.
pub(crate) struct PeriodCloseSnapshot {
    pub contour: ContourId,
    pub contour_version: ContourVersion,
    pub definition: ContourDefinition,
    pub period: Period,
    pub categories: LoadedCategoryIndex,
    pub events: Vec<Event>,
    pub retractions: Vec<AccountId>,
    pub retirements: AccountRetirementsView,
    pub no_activity_confirmations: Vec<NoActivityConfirmation>,
    pub closed: Option<ClosedPeriod>,
}

/// Pure evaluation shared by both `period_close_status` and the atomic
/// `close_period_atomically` transaction so the two can never drift.
pub(crate) fn compute_period_close_status(
    snapshot: PeriodCloseSnapshot,
) -> Result<PeriodCloseStatus, AppError> {
    let PeriodCloseSnapshot {
        contour,
        contour_version,
        definition,
        period,
        categories,
        events,
        retractions,
        retirements,
        no_activity_confirmations,
        closed,
    } = snapshot;

    let window = period.window();
    let margin = Duration::days(MATCH_WINDOW_DAYS);
    let read_from = window.from - margin;
    let read_to = window.to + margin;

    let effective = resolve(&events).map_err(AppError::Correction)?;

    // Gate 1: reuse MoneyFlow fold over the exact calendar month window.
    // Gate 2: derive last effective date strictly from resolved (non-retracted)
    //   events, including `ControlAssertion::period.to` so a statement closing
    //   balance assertion covers the account through its period end.
    // Gate 3: pre-filter pairing legs to the contour before calling quadratic
    //   `propose`, and skip pairing altogether for contours with < 2 accounts.
    let mut flow = MoneyFlow::new();
    let mut last_effective_dates: BTreeMap<AccountId, Option<Date>> = BTreeMap::new();
    let mut pairing_legs = Vec::new();
    let can_have_internal_pair = definition.accounts().len() >= 2;

    for event in effective {
        flow.apply(event, &definition, window, &categories)?;

        // Update effective coverage date for Gate 2.
        if definition.contains(event.account) {
            if let EventKind::ControlAssertion { period: covered, .. } = &event.kind {
                let entry = last_effective_dates.entry(event.account).or_insert(None);
                *entry = Some(entry.map_or(covered.to, |prev| prev.max(covered.to)));
            } else if let Some(date) = event.dates.effective_date() {
                let entry = last_effective_dates.entry(event.account).or_insert(None);
                *entry = Some(entry.map_or(date, |prev| prev.max(date)));
            }
        }
        if let Some(date) = event.dates.effective_date() {
            for leg in &event.legs {
                if definition.contains(leg.account) {
                    let entry = last_effective_dates.entry(leg.account).or_insert(None);
                    *entry = Some(entry.map_or(date, |prev| prev.max(date)));
                }
            }
        }

        // Collect candidate legs for Gate 3 strictly inside the contour.
        if can_have_internal_pair
            && definition.contains(event.account)
            && let Some(date) = event.dates.effective_date()
            && date >= read_from
            && date <= read_to
            && let Some(leg) = leg_of_event(event)
            && definition.contains(leg.account)
        {
            pairing_legs.push(leg);
        }
    }

    let mut unpaired_transfers = Vec::new();
    if can_have_internal_pair {
        let proposals = propose(&pairing_legs);
        for candidate in proposals.candidates {
            let LegOrigin::Recorded {
                event: outgoing_event,
            } = candidate.outgoing.origin
            else {
                continue;
            };
            let LegOrigin::Recorded {
                event: incoming_event,
            } = candidate.incoming.origin
            else {
                continue;
            };
            if !definition.contains(candidate.outgoing.account)
                || !definition.contains(candidate.incoming.account)
            {
                continue;
            }
            if !window.covers(candidate.outgoing.date) && !window.covers(candidate.incoming.date) {
                continue;
            }
            unpaired_transfers.push(UnpairedTransferBlocker::CandidatePair {
                outgoing_event,
                incoming_event,
                from_account: candidate.outgoing.account,
                to_account: candidate.incoming.account,
                outgoing_date: candidate.outgoing.date,
                incoming_date: candidate.incoming.date,
                amount: Money::new(
                    PostedMinor::new(candidate.outgoing.amount_minor),
                    candidate.outgoing.currency,
                ),
            });
        }
    }

    let mut inactive_accounts: BTreeSet<AccountId> = BTreeSet::new();
    for account in definition.accounts() {
        let is_retracted = retractions.contains(&account);
        let is_retired_by_end = retirements
            .effective_on(account)
            .is_some_and(|retired_on| retired_on <= window.to);
        if is_retracted || is_retired_by_end {
            inactive_accounts.insert(account);
        }
    }

    let confirmed_set: BTreeSet<AccountId> = no_activity_confirmations
        .iter()
        .map(|c| c.account)
        .collect();

    let blockers = evaluate_period_close(PeriodCloseInputs {
        contour: &definition,
        period,
        flow: &flow,
        last_effective_dates: &last_effective_dates,
        inactive_accounts: &inactive_accounts,
        confirmed_no_activity: &confirmed_set,
        unpaired_transfers,
    })?;

    let can_close = closed.is_none() && blockers.is_empty();

    Ok(PeriodCloseStatus {
        contour,
        contour_version,
        period,
        closed,
        can_close,
        blockers,
        no_activity_confirmations,
    })
}

/// Evaluates period-close readiness for `(contour, period)`.
pub async fn period_close_status(
    services: &AppServices,
    principal: &Principal,
    contour: ContourId,
    period: Period,
) -> Result<PeriodCloseStatus, AppError> {
    let (contour_version, definition) = resolve_contour(services, principal, contour, None).await?;
    let read_to = period.end_date() + Duration::days(MATCH_WINDOW_DAYS);
    let categories = load_index(services, principal).await?;
    let events = services
        .store
        .load_events_through(principal.owner, read_to)
        .await?;
    let retractions = services
        .store
        .list_account_retractions(principal.owner)
        .await?;
    let retirements = services
        .store
        .list_account_retirements(principal.owner)
        .await?;
    let no_activity_confirmations = services
        .store
        .list_no_activity_confirmations(principal.owner, contour, period)
        .await?;
    let closed = services
        .store
        .get_period_close(principal.owner, contour, period)
        .await?;

    compute_period_close_status(PeriodCloseSnapshot {
        contour,
        contour_version,
        definition,
        period,
        categories,
        events,
        retractions,
        retirements,
        no_activity_confirmations,
        closed,
    })
}

/// Atomically evaluates all three gates and persists the closure of
/// `(contour, period)` inside a single SQLite `BEGIN IMMEDIATE` transaction.
pub async fn close_period(
    services: &AppServices,
    principal: &Principal,
    contour: ContourId,
    period: Period,
    note: Option<String>,
) -> Result<ClosePeriodOutcome, AppError> {
    services
        .store
        .close_period_atomically(principal.owner, contour, period, note)
        .await
}

/// Lists closed periods for a contour, newest period first.
pub async fn list_closed_periods(
    services: &AppServices,
    principal: &Principal,
    contour: ContourId,
) -> Result<Vec<ClosedPeriod>, AppError> {
    resolve_contour(services, principal, contour, None).await?;
    services
        .store
        .list_period_closes(principal.owner, contour)
        .await
}

/// Lists no-activity confirmations for `(contour, period)`.
pub async fn list_no_activity_confirmations(
    services: &AppServices,
    principal: &Principal,
    contour: ContourId,
    period: Period,
) -> Result<Vec<NoActivityConfirmation>, AppError> {
    resolve_contour(services, principal, contour, None).await?;
    services
        .store
        .list_no_activity_confirmations(principal.owner, contour, period)
        .await
}

/// Records (or updates) an explicit confirmation that `account` had no
/// operations during the remainder of `period`.
pub async fn record_no_activity_confirmation(
    services: &AppServices,
    principal: &Principal,
    contour: ContourId,
    account: AccountId,
    period: Period,
    note: Option<String>,
) -> Result<NoActivityConfirmation, AppError> {
    let (_, definition) = resolve_contour(services, principal, contour, None).await?;
    if !definition.contains(account) {
        return Err(AppError::Invalid {
            field: "account".into(),
            expected: "an account belonging to this contour".into(),
            actual: account.inner().to_string(),
        });
    }
    if services
        .store
        .get_period_close(principal.owner, contour, period)
        .await?
        .is_some()
    {
        return Err(AppError::Conflict {
            what: format!(
                "period {period} for contour {} is already closed",
                contour.0
            ),
        });
    }
    let confirmation = NoActivityConfirmation {
        contour,
        account,
        period,
        recorded_at: OffsetDateTime::now_utc(),
        note,
    };
    services
        .store
        .record_no_activity_confirmation(principal.owner, confirmation.clone())
        .await?;
    Ok(confirmation)
}

/// Revokes a no-activity confirmation for `(contour, account, period)`.
pub async fn revoke_no_activity_confirmation(
    services: &AppServices,
    principal: &Principal,
    contour: ContourId,
    account: AccountId,
    period: Period,
) -> Result<bool, AppError> {
    resolve_contour(services, principal, contour, None).await?;
    if services
        .store
        .get_period_close(principal.owner, contour, period)
        .await?
        .is_some()
    {
        return Err(AppError::Conflict {
            what: format!(
                "period {period} for contour {} is already closed",
                contour.0
            ),
        });
    }
    services
        .store
        .delete_no_activity_confirmation(principal.owner, contour, account, period)
        .await
}
