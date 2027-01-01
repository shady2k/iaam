//! Month-end period close scenarios with three hard blocking gates (ALX-5813).
//!
//! Reuses existing domain and scenario building blocks rather than duplicating
//! them:
//! - Gate 1 (`undecomposed_outflows`): [`iaam_core::projection::money_flow::MoneyFlow`]
//!   with [`crate::scenarios::categories::load_index`].
//! - Gate 2 (`stale_accounts`): `account_activity`, `list_account_retractions`,
//!   `list_account_retirements`, and per-account no-activity confirmations.
//! - Gate 3 (`unpaired_transfers`): `EventKind::OwnAccountMovement`,
//!   `EventKind::UnresolvedOwnAccountMovement`, and
//!   [`crate::scenarios::transfer_pairing::propose`].

use std::collections::{BTreeMap, BTreeSet};

use iaam_core::contour::ContourId;
use iaam_core::event::correction::resolve;
use iaam_core::event::kind::EventKind;
use iaam_core::ids::AccountId;
use iaam_core::money::{Money, PostedMinor};
use iaam_core::period_close::{
    ClosedPeriod, NoActivityConfirmation, Period, PeriodCloseInputs, PeriodCloseStatus,
    UnpairedLegKind, UnpairedTransferBlocker, evaluate_period_close,
};
use iaam_core::projection::money_flow::MoneyFlow;
use time::{Date, Duration, OffsetDateTime};

use crate::AppServices;
use crate::error::AppError;
use crate::ports::Principal;
use crate::scenarios::categories::load_index;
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

/// Evaluates period-close readiness for `(contour, period)`.
pub async fn period_close_status(
    services: &AppServices,
    principal: &Principal,
    contour: ContourId,
    period: Period,
) -> Result<PeriodCloseStatus, AppError> {
    let (contour_version, definition) = resolve_contour(services, principal, contour, None).await?;
    let window = period.window();
    let margin = Duration::days(MATCH_WINDOW_DAYS);
    let read_from = window.from - margin;
    let read_to = window.to + margin;

    let categories = load_index(services, principal).await?;
    let events = services
        .store
        .load_events_through(principal.owner, read_to)
        .await?;
    let effective = resolve(&events).map_err(AppError::Correction)?;

    // Gate 1: reuse MoneyFlow fold over the exact calendar month window.
    let mut flow = MoneyFlow::new();
    let mut unpaired_transfers = Vec::new();
    let mut pairing_legs = Vec::new();

    for event in effective {
        flow.apply(event, &definition, window, &categories)?;

        let Some(date) = event.dates.effective_date() else {
            continue;
        };

        if date >= read_from
            && date <= read_to
            && let Some(leg) = leg_of_event(event)
        {
            pairing_legs.push(leg);
        }

        if window.covers(date) && definition.contains(event.account) {
            match &event.kind {
                EventKind::OwnAccountMovement { amount } => {
                    unpaired_transfers.push(UnpairedTransferBlocker::UnpairedLeg {
                        event: event.id,
                        account: event.account,
                        date,
                        kind: UnpairedLegKind::OwnAccountMovement,
                        amount: *amount,
                    });
                }
                EventKind::UnresolvedOwnAccountMovement { amount } => {
                    unpaired_transfers.push(UnpairedTransferBlocker::UnpairedLeg {
                        event: event.id,
                        account: event.account,
                        date,
                        kind: UnpairedLegKind::UnresolvedOwnAccountMovement,
                        amount: *amount,
                    });
                }
                _ => {}
            }
        }
    }

    // Gate 3 (second half): reuse transfer_pairing::propose for candidate pairs
    // where both accounts sit inside the contour and at least one leg falls in
    // the closing month.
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

    // Gate 2: active contour accounts whose last effective date is earlier than
    // the end of the period, unless explicitly confirmed as no-activity.
    let activity = services
        .store
        .list_account_activity(principal.owner)
        .await?;
    let mut last_effective_dates: BTreeMap<AccountId, Option<Date>> = BTreeMap::new();
    for entry in activity {
        last_effective_dates.insert(entry.account, entry.last_effective_date);
    }

    let retractions = services
        .store
        .list_account_retractions(principal.owner)
        .await?;
    let retirements = services
        .store
        .list_account_retirements(principal.owner)
        .await?;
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

    let no_activity_confirmations = services
        .store
        .list_no_activity_confirmations(principal.owner, contour, period)
        .await?;
    let confirmed_set: BTreeSet<AccountId> = no_activity_confirmations
        .iter()
        .map(|c| c.account)
        .collect();

    let closed = services
        .store
        .get_period_close(principal.owner, contour, period)
        .await?;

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

/// Attempts to close `(contour, period)`. Refuses with structured blockers if
/// any gate fails or if the period is already closed.
pub async fn close_period(
    services: &AppServices,
    principal: &Principal,
    contour: ContourId,
    period: Period,
    note: Option<String>,
) -> Result<ClosePeriodOutcome, AppError> {
    let mut status = period_close_status(services, principal, contour, period).await?;
    if status.closed.is_some() {
        return Ok(ClosePeriodOutcome::AlreadyClosed(status));
    }
    if !status.blockers.is_empty() {
        return Ok(ClosePeriodOutcome::Blocked(status));
    }
    let closed = ClosedPeriod {
        contour,
        contour_version: status.contour_version,
        period,
        closed_at: OffsetDateTime::now_utc(),
        note,
    };
    services
        .store
        .record_period_close(principal.owner, closed.clone())
        .await?;
    status.closed = Some(closed);
    status.can_close = false;
    Ok(ClosePeriodOutcome::Closed(status))
}

/// Lists closed periods for a contour, newest period first.
pub async fn list_closed_periods(
    services: &AppServices,
    principal: &Principal,
    contour: ContourId,
) -> Result<Vec<ClosedPeriod>, AppError> {
    // Verify the contour exists and belongs to the owner.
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
