//! One-shot repair of historical redemption events missing `cash_posted`.
//!
//! Runs strictly outside the broker sync path (`PRA-001`): callers fetch any
//! broker `OperationItem.date` values *before* calling into this module, so no
//! network I/O occurs inside `Store::transact`.
//!
//! Inside one transaction, the scenario reads the full owner journal without
//! `journal_bound`, resolves correction chains once with
//! [`resolve_with_supersession`], builds `Replacement` events with
//! `source_operation_id = None` and a dedicated repair `idempotency_key`,
//! verifies relative order preservation under both
//! [`compare_for_replay`] and [`compare_for_quantity`], and rolls back the
//! entire batch if post-write verification detects any order mismatch.

use std::collections::{BTreeMap, HashMap, HashSet};

use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates};
use iaam_core::event::corporate_action::CorporateAction;
use iaam_core::event::correction::{SupersededBy, resolve_with_supersession};
use iaam_core::event::kind::EventKind;
use iaam_core::event::quantity::compare_for_quantity;
use iaam_core::event::{Event, Relation, compare_for_replay};
use iaam_core::ids::{AccountId, EventId, OwnerId};
use iaam_core::reconciliation::evidence::IdentityScope;
use serde::Serialize;
use time::Date;

use crate::error::AppError;
use crate::ports::{Recorded, Store, StoreTx};

/// Prefix for the idempotency key stamped on each repair `Replacement`.
///
/// Mirrors the `correction/reclassification/<id>` convention so retries are
/// idempotent and the original row keeps its `source_operation_id` for broker
/// sync deduplication.
pub const REPAIR_IDEMPOTENCY_PREFIX: &str = "correction/redemption-cash-posted/";

/// Proven `OperationItem.date` (or equivalent documented primary source date)
/// for one broker operation on one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedRedemption {
    pub account: AccountId,
    pub source_operation_id: String,
    pub cash_posted: Date,
}

/// Anonymized skip counters grouped by reason.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RepairSkipCounts {
    pub reversed: usize,
    pub replaced: usize,
    pub already_dated: usize,
    pub missing_source_operation_id: usize,
    pub unmatched: usize,
    pub ambiguous: usize,
    pub already_repaired: usize,
    pub order_conflict: usize,
}

/// Anonymized report emitted by [`run_redemption_repair`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RedemptionRepairReport {
    pub mode: &'static str,
    pub redemptions_total: usize,
    pub candidates: usize,
    pub matched: usize,
    pub planned: usize,
    pub written: usize,
    pub skipped: RepairSkipCounts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchState {
    Confirmed(Date),
    Ambiguous,
}

fn is_redemption(event: &Event) -> bool {
    matches!(
        event.kind,
        EventKind::CorporateAction {
            action: CorporateAction::PartialRedemption { .. }
                | CorporateAction::Redemption { .. }
                | CorporateAction::UnitRedemption { .. },
        }
    )
}

fn build_confirmed_index(
    confirmed: &[ConfirmedRedemption],
) -> HashMap<(AccountId, &str), MatchState> {
    let mut index = HashMap::with_capacity(confirmed.len());
    for item in confirmed {
        let key = (item.account, item.source_operation_id.as_str());
        match index.get(&key).copied() {
            None => {
                index.insert(key, MatchState::Confirmed(item.cash_posted));
            }
            Some(MatchState::Confirmed(existing)) if existing == item.cash_posted => {}
            Some(MatchState::Confirmed(_) | MatchState::Ambiguous) => {
                index.insert(key, MatchState::Ambiguous);
            }
        }
    }
    index
}

fn repair_idempotency_key(original: EventId) -> String {
    format!("{REPAIR_IDEMPOTENCY_PREFIX}{}", original.inner())
}

fn replacement_event(original: &Event, cash_posted: Date, predicted_sequence: u32) -> Event {
    let day = original.order.date();
    let order = original.order.source_time().map_or_else(
        || EffectiveOrder::new(day, predicted_sequence),
        |source_time| EffectiveOrder::with_source_time(day, source_time, predicted_sequence),
    );
    Event {
        id: EventId::new_random(),
        owner: original.owner,
        account: original.account,
        kind: original.kind.clone(),
        dates: EventDates {
            cash_posted: Some(CashPostedDate(cash_posted)),
            ..original.dates
        },
        order,
        legs: original.legs.clone(),
        // Clear `source_operation_id` so the original replaced row continues
        // to match repeated broker syncs in `find_duplicate`.
        provenance: original.provenance.clone().without_source_operation_id(),
        relation: Relation::Replacement {
            target: original.id,
        },
        confidence: original.confidence,
        idempotency_key: Some(repair_idempotency_key(original.id)),
    }
}

fn candidate_preserves_order(
    effective: &[Event],
    original: &Event,
    replacement: &Event,
) -> bool {
    effective.iter().all(|other| {
        other.id == original.id
            || (compare_for_replay(original, other) == compare_for_replay(replacement, other)
                && compare_for_quantity(original, other)
                    == compare_for_quantity(replacement, other))
    })
}

fn sorted_ids(
    events: &[&Event],
    cmp: impl Fn(&Event, &Event) -> std::cmp::Ordering,
    map_id: impl Fn(EventId) -> EventId,
) -> Vec<EventId> {
    let mut ordered = events.to_vec();
    ordered.sort_by(|left, right| cmp(left, right));
    ordered.into_iter().map(|event| map_id(event.id)).collect()
}

fn verify_effective_order_preserved(
    before: &[&Event],
    after: &[&Event],
    replacements: &BTreeMap<EventId, EventId>,
) -> Result<(), AppError> {
    if before.len() != after.len() {
        return Err(AppError::Invalid {
            field: "redemption_repair.effective_count".to_owned(),
            expected: before.len().to_string(),
            actual: after.len().to_string(),
        });
    }

    let map_before = |id: EventId| replacements.get(&id).copied().unwrap_or(id);
    let identity = |id: EventId| id;

    let before_replay = sorted_ids(before, compare_for_replay, map_before);
    let after_replay = sorted_ids(after, compare_for_replay, identity);
    if before_replay != after_replay {
        return Err(AppError::Invalid {
            field: "redemption_repair.replay_order".to_owned(),
            expected: "unchanged relative order under compare_for_replay".to_owned(),
            actual: "relative order changed after sequence assignment".to_owned(),
        });
    }

    let before_quantity = sorted_ids(before, compare_for_quantity, map_before);
    let after_quantity = sorted_ids(after, compare_for_quantity, identity);
    if before_quantity != after_quantity {
        return Err(AppError::Invalid {
            field: "redemption_repair.quantity_order".to_owned(),
            expected: "unchanged relative order under compare_for_quantity".to_owned(),
            actual: "relative order changed after sequence assignment".to_owned(),
        });
    }

    Ok(())
}

/// Core synchronous repair step executed inside one `Store::transact`.
///
/// Exposed as `pub` for deterministic tests (including fault/mismatch rollback
/// verification) while production callers go through [`run_redemption_repair`].
pub fn run_redemption_repair_in_tx(
    tx: &mut dyn StoreTx,
    owner: OwnerId,
    confirmed: &[ConfirmedRedemption],
    apply: bool,
) -> Result<RedemptionRepairReport, AppError> {
    run_redemption_repair_in_tx_with_hook(tx, owner, confirmed, apply, |_tx, _accepted| Ok(()))
}

/// Same as [`run_redemption_repair_in_tx`], with a hook executed right after
/// appending replacements and before post-write order verification.
pub fn run_redemption_repair_in_tx_with_hook(
    tx: &mut dyn StoreTx,
    owner: OwnerId,
    confirmed: &[ConfirmedRedemption],
    apply: bool,
    after_write: impl FnOnce(&mut dyn StoreTx, &[Event]) -> Result<(), AppError>,
) -> Result<RedemptionRepairReport, AppError> {
    let events = tx.load_events(owner)?;
    let resolution = resolve_with_supersession(&events).map_err(AppError::Correction)?;
    let supersession = resolution.supersession();
    let confirmed_index = build_confirmed_index(confirmed);

    let mut existing_keys = HashSet::new();
    let mut max_seq_by_day: HashMap<Date, u32> = HashMap::new();
    for event in &events {
        if let Some(key) = event.idempotency_key.as_deref() {
            existing_keys.insert(key.to_owned());
        }
        let day = event.order.date();
        let entry = max_seq_by_day.entry(day).or_insert(0);
        if event.order.sequence() > *entry {
            *entry = event.order.sequence();
        }
    }

    let mut working_effective: Vec<Event> = resolution
        .effective()
        .iter()
        .map(|event| (*event).clone())
        .collect();
    let mut effective_pos: HashMap<EventId, usize> = working_effective
        .iter()
        .enumerate()
        .map(|(idx, event)| (event.id, idx))
        .collect();

    let mut report = RedemptionRepairReport {
        mode: if apply { "applied" } else { "dry_run" },
        redemptions_total: 0,
        candidates: 0,
        matched: 0,
        planned: 0,
        written: 0,
        skipped: RepairSkipCounts::default(),
    };
    let mut accepted = Vec::new();
    let mut replacement_map = BTreeMap::new();

    for event in &events {
        if !is_redemption(event) {
            continue;
        }
        report.redemptions_total += 1;

        if matches!(event.relation, Relation::Reversal { .. }) {
            report.skipped.reversed += 1;
            continue;
        }
        match supersession.superseded_by(event.id) {
            Some(SupersededBy::Reversal) => {
                report.skipped.reversed += 1;
                continue;
            }
            Some(SupersededBy::Replacement(_)) => {
                report.skipped.replaced += 1;
                continue;
            }
            None if !supersession.stands(event.id) => {
                report.skipped.reversed += 1;
                continue;
            }
            None => {}
        }
        if event.dates.cash_posted.is_some() || event.dates.paid.is_some() {
            report.skipped.already_dated += 1;
            continue;
        }

        report.candidates += 1;

        let Some(operation_id) = event.provenance.source_operation_id() else {
            report.skipped.missing_source_operation_id += 1;
            continue;
        };
        let cash_posted = match confirmed_index.get(&(event.account, operation_id)).copied() {
            None => {
                report.skipped.unmatched += 1;
                continue;
            }
            Some(MatchState::Ambiguous) => {
                report.skipped.ambiguous += 1;
                continue;
            }
            Some(MatchState::Confirmed(date)) => date,
        };
        report.matched += 1;

        let key = repair_idempotency_key(event.id);
        if existing_keys.contains(&key) {
            report.skipped.already_repaired += 1;
            continue;
        }

        let day = event.order.date();
        let current_seq = max_seq_by_day.get(&day).copied().unwrap_or(0);
        if current_seq == u32::MAX {
            return Err(AppError::Invalid {
                field: "redemption_repair.sequence".to_owned(),
                expected: "a sequence value below u32::MAX".to_owned(),
                actual: "u32::MAX".to_owned(),
            });
        }
        let next_seq = current_seq + 1;
        let candidate = replacement_event(event, cash_posted, next_seq);

        if !candidate_preserves_order(&working_effective, event, &candidate) {
            report.skipped.order_conflict += 1;
            continue;
        }

        // Advance predicted state so subsequent repairs on the same day are
        // checked against this replacement's assigned sequence.
        max_seq_by_day.insert(day, next_seq);
        if let Some(pos) = effective_pos.remove(&event.id) {
            effective_pos.insert(candidate.id, pos);
            working_effective[pos] = candidate.clone();
        }
        replacement_map.insert(event.id, candidate.id);
        accepted.push(candidate);
    }

    report.planned = accepted.len();
    if !apply || accepted.is_empty() {
        return Ok(report);
    }

    let outcomes = tx.append_events_in_order(accepted.clone(), IdentityScope::Account)?;
    if outcomes.len() != accepted.len() {
        return Err(AppError::Invalid {
            field: "redemption_repair.outcomes".to_owned(),
            expected: accepted.len().to_string(),
            actual: outcomes.len().to_string(),
        });
    }
    for (outcome, expected) in outcomes.iter().zip(&accepted) {
        match outcome {
            Recorded::Inserted { id } if *id == expected.id => {}
            Recorded::Inserted { id } => {
                return Err(AppError::Invalid {
                    field: "redemption_repair.inserted_id".to_owned(),
                    expected: expected.id.inner().to_string(),
                    actual: id.inner().to_string(),
                });
            }
            Recorded::Duplicate { .. } => {
                return Err(AppError::Invalid {
                    field: "redemption_repair.duplicate".to_owned(),
                    expected: "fresh replacement insertion".to_owned(),
                    actual: "duplicate key encountered inside transaction".to_owned(),
                });
            }
        }
    }

    after_write(tx, &accepted)?;

    // Re-read the full journal inside the same transaction and verify that
    // actual assigned sequences preserve order under both comparators.
    let after_events = tx.load_events(owner)?;
    let after_resolution =
        resolve_with_supersession(&after_events).map_err(AppError::Correction)?;
    verify_effective_order_preserved(
        resolution.effective(),
        after_resolution.effective(),
        &replacement_map,
    )?;

    for (original_id, replacement_id) in &replacement_map {
        if after_resolution.supersession().superseded_by(*original_id)
            != Some(SupersededBy::Replacement(*replacement_id))
        {
            return Err(AppError::Invalid {
                field: "redemption_repair.supersession".to_owned(),
                expected: "original event replaced by new repair event".to_owned(),
                actual: "missing or mismatched replacement link".to_owned(),
            });
        }
    }

    report.written = accepted.len();
    Ok(report)
}

/// Run the one-shot redemption `cash_posted` repair inside a single
/// `Store::transact` call.
///
/// All broker network reads must happen before calling this function.
pub async fn run_redemption_repair(
    store: &dyn Store,
    owner: OwnerId,
    confirmed: Vec<ConfirmedRedemption>,
    apply: bool,
) -> Result<RedemptionRepairReport, AppError> {
    let result = store
        .transact(Box::new(move |tx| {
            let report = run_redemption_repair_in_tx(tx, owner, &confirmed, apply)?;
            Ok(Box::new(report))
        }))
        .await?;
    result
        .downcast::<RedemptionRepairReport>()
        .map(|boxed| *boxed)
        .map_err(|_| AppError::Store("unexpected redemption repair transaction result".to_owned()))
}
