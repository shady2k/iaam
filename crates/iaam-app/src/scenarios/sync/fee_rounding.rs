//! Proof that a complete T-Invest order repeats its recorded fills with a
//! different rounding of allocated commission.

use std::collections::{HashMap, HashSet};

use iaam_core::event::Event;
use iaam_core::ids::{AccountId, EventId};
use iaam_core::rules::trade_allocation::{
    is_recorded_commission_split, is_rounded_commission_split,
};
use iaam_ingest::dedup::matching_fill_commissions;
use iaam_ingest::operation::{NormalizationContext, SubmittedOperation, normalize};

use crate::ports::FillCommissionOrder;

pub(super) fn prove_repeats<'a>(
    orders: &[&FillCommissionOrder],
    recorded: impl Iterator<Item = &'a Event>,
    fresh: &[SubmittedOperation],
    repeated_keys: &HashSet<&str>,
    context: &NormalizationContext,
    account: AccountId,
) -> HashMap<String, EventId> {
    if orders.is_empty() {
        return HashMap::new();
    }

    let mut members: HashMap<&str, Vec<&Event>> = orders
        .iter()
        .flat_map(|order| {
            [
                order.source_prefix.as_str(),
                order.idempotency_prefix.as_str(),
            ]
        })
        .map(|prefix| (prefix, Vec::new()))
        .collect();
    let mut unavailable_keys = repeated_keys.clone();
    for event in recorded.filter(|event| event.owner == context.owner) {
        let idempotency_key = event.idempotency_key.as_deref();
        if event.account != account || event.provenance.source() != context.source {
            // A canonical key is reserved owner-wide. A different channel's
            // reservation cannot prove membership or resolve a competing key.
            if let Some(key) = idempotency_key
                && order_prefix(key).is_some_and(|prefix| members.contains_key(prefix))
            {
                unavailable_keys.insert(key);
            }
            continue;
        }
        for key in [event.provenance.source_operation_id(), idempotency_key]
            .into_iter()
            .flatten()
        {
            if let Some(group) = order_prefix(key).and_then(|prefix| members.get_mut(prefix)) {
                group.push(event);
            }
        }
    }
    let fresh: HashMap<_, _> = fresh
        .iter()
        .filter_map(|operation| {
            operation
                .idempotency_key
                .as_deref()
                .map(|key| (key, operation))
        })
        .collect();
    orders
        .iter()
        .filter_map(|order| prove_order(order, &members, &fresh, &unavailable_keys, context))
        .flatten()
        .collect()
}

fn order_prefix(key: &str) -> Option<&str> {
    key.split_once('#').map(|(prefix, _)| &key[..=prefix.len()])
}

fn prove_order(
    order: &FillCommissionOrder,
    members: &HashMap<&str, Vec<&Event>>,
    fresh: &HashMap<&str, &SubmittedOperation>,
    unavailable_keys: &HashSet<&str>,
    context: &NormalizationContext,
) -> Option<Vec<(String, EventId)>> {
    let recorded: HashMap<_, _> = members[order.source_prefix.as_str()]
        .iter()
        .chain(&members[order.idempotency_prefix.as_str()])
        .map(|event| (event.id, *event))
        .collect();
    if recorded.len() != order.fills.len() {
        return None;
    }
    let mut by_fill = HashMap::new();
    for event in recorded.into_values() {
        let operation_key = event.provenance.source_operation_id();
        let idempotency_key = event.idempotency_key.as_deref();
        let source_fill = operation_key.and_then(|key| key.strip_prefix(&order.source_prefix));
        let canonical_fill =
            idempotency_key.and_then(|key| key.strip_prefix(&order.idempotency_prefix));
        // A canonical key can identify a fill with older provenance. When
        // both keys claim membership they must identify the same execution.
        if let Some(source_fill) = source_fill {
            if idempotency_key.is_some() && canonical_fill != Some(source_fill) {
                return None;
            }
        } else if operation_key
            .and_then(order_prefix)
            .is_some_and(|prefix| members.contains_key(prefix))
        {
            return None;
        }
        if by_fill
            .insert(canonical_fill.or(source_fill)?, event)
            .is_some()
        {
            return None;
        }
    }

    let mut repeats = Vec::new();
    let mut weights = Vec::new();
    let mut old_split = Vec::new();
    let mut new_split = Vec::new();
    for fill in &order.fills {
        let source_key = format!("{}{}", order.source_prefix, fill.key_suffix);
        let canonical_key = format!("{}{}", order.idempotency_prefix, fill.key_suffix);
        let operation = fresh.get(canonical_key.as_str())?;
        if operation.source_operation_id.as_deref() != Some(source_key.as_str())
            || unavailable_keys.contains(source_key.as_str())
            || unavailable_keys.contains(canonical_key.as_str())
            || fill.price.currency() != order.total.currency()
        {
            return None;
        }
        let event = by_fill.remove(fill.key_suffix.as_str())?;
        let normalized = normalize(operation, context).ok()?.event;
        if crate::scenarios::ingest::structural_rejection(&normalized, "operation").is_some() {
            return None;
        }
        let (old, new) = matching_fill_commissions(event, &normalized)?;
        weights.push((fill.price, fill.quantity));
        old_split.push(old);
        new_split.push(new);
        if old != new {
            repeats.push((canonical_key, event.id));
        }
    }

    let total = order.total.amount();
    (is_rounded_commission_split(total, &weights, &new_split).ok()?
        && is_recorded_commission_split(total, &weights, &old_split).ok()?)
    .then_some(repeats)
}
