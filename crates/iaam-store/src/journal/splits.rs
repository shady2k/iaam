//! The invariant shared by ordered append and archive restore.

use std::collections::{BTreeMap, BTreeSet};

use iaam_core::event::corporate_action::{
    CorporateAction, MOEX_ISS_SPLIT_SOURCE, MOEX_SPLIT_NOTICES, SplitIdentity,
};
use iaam_core::event::correction::{self, Supersession};
use iaam_core::event::kind::EventKind;
use iaam_core::event::{Event, Relation};
use iaam_core::ids::{AccountId, EventId, InstrumentId};
use iaam_core::instrument::AliasNamespace;
use iaam_core::reconciliation::evidence::IdentityScope;
use time::Date;

use crate::{StoreError, reference::AliasRecord};

type SplitSlot = (AccountId, InstrumentId, Date);

#[derive(Default)]
pub(crate) struct IssAliases<'a> {
    by_code: BTreeMap<(AliasNamespace, &'a str), Vec<&'a AliasRecord>>,
    isins: BTreeMap<InstrumentId, Vec<&'a AliasRecord>>,
}

impl<'a> IssAliases<'a> {
    pub(crate) fn new(aliases: &'a [AliasRecord]) -> Self {
        let mut index = Self::default();
        for alias in aliases {
            if matches!(
                alias.namespace,
                AliasNamespace::MoexSecid | AliasNamespace::Isin
            ) {
                index
                    .by_code
                    .entry((alias.namespace, alias.value.as_str()))
                    .or_default()
                    .push(alias);
            }
            if alias.namespace == AliasNamespace::Isin {
                index.isins.entry(alias.instrument).or_default().push(alias);
            }
        }
        index
    }

    pub(crate) fn validate(&self, event: &Event) -> Result<(), StoreError> {
        let EventKind::CorporateAction {
            action:
                CorporateAction::Split {
                    instrument,
                    effective_date: day,
                    identity,
                    ..
                },
        } = &event.kind
        else {
            return Ok(());
        };
        let Some(identity) = identity else {
            return Err(conflict("ISS event has no dated identity".to_owned()));
        };
        let at = |namespace, value| {
            self.by_code
                .get(&(namespace, value))
                .into_iter()
                .flatten()
                .copied()
                .filter(|alias| alias.interval.covers(*day))
        };
        let unique = |namespace, value| {
            let mut matches = at(namespace, value);
            matches
                .next()
                .is_some_and(|alias| alias.instrument == *instrument)
                && matches.all(|alias| alias.instrument == *instrument)
        };
        let no_other_isin = self
            .isins
            .get(instrument)
            .into_iter()
            .flatten()
            .filter(|alias| alias.interval.covers(*day))
            .all(|alias| alias.value == identity.isin);
        if !unique(AliasNamespace::MoexSecid, identity.secid.as_str())
            || !unique(AliasNamespace::Isin, identity.isin.as_str())
            || !no_other_isin
        {
            return Err(conflict(format!(
                "SECID {} and ISIN {} do not resolve uniquely to instrument {} on {day}",
                identity.secid,
                identity.isin,
                instrument.inner()
            )));
        }
        let notice = MOEX_SPLIT_NOTICES
            .iter()
            .find(|(secid, date, _, _)| *secid == identity.secid && date == day);
        let supported = match notice {
            Some((_, _, isin, reference)) => {
                *isin == identity.isin && *reference == identity.reference
            }
            None => {
                identity.reference == SplitIdentity::catalogue_reference(&identity.secid, *day)
                    && day.next_day().is_some_and(|end| {
                        at(AliasNamespace::MoexSecid, identity.secid.as_str()).any(|alias| {
                            alias.source == MOEX_ISS_SPLIT_SOURCE
                                && alias.interval.valid_from == *day
                                && alias.interval.valid_to == Some(end)
                        })
                    })
            }
        };
        if !supported {
            return Err(conflict(format!(
                "missing dated proof for SECID {} on {day}",
                identity.secid
            )));
        }
        Ok(())
    }
}

fn action_slot(event: &Event) -> Option<(SplitSlot, bool)> {
    match &event.kind {
        EventKind::CorporateAction {
            action:
                CorporateAction::Split {
                    instrument,
                    effective_date,
                    ..
                },
        } => Some(((event.account, *instrument, *effective_date), true)),
        EventKind::CorporateAction {
            action:
                CorporateAction::Conversion {
                    predecessor,
                    successor,
                    effective_date,
                    ..
                },
        } if predecessor == successor => {
            Some(((event.account, *predecessor, *effective_date), false))
        }
        _ => None,
    }
}

pub(crate) fn may_add_split_effect(event: &Event) -> bool {
    action_slot(event).is_some() && !matches!(event.relation, Relation::Reversal { .. })
}

pub(crate) fn identity_scope(event: &Event, default: IdentityScope) -> IdentityScope {
    if event.provenance.source() == MOEX_ISS_SPLIT_SOURCE {
        IdentityScope::Account
    } else {
        default
    }
}

fn conflict(detail: String) -> StoreError {
    StoreError::SplitConflict { detail }
}

pub(super) fn supersession(events: &[Event]) -> Result<Supersession, StoreError> {
    // The journal permits corrections whose original is not held. Outside
    // this owner's history they cannot change an effective split slot.
    let ids: BTreeSet<_> = events.iter().map(|event| event.id).collect();
    let relations: Vec<_> = events
        .iter()
        .filter_map(|event| {
            let relation = match event.relation {
                Relation::Reversal { target } if !ids.contains(&target) => return None,
                Relation::Replacement { target } if !ids.contains(&target) => Relation::None,
                relation => relation,
            };
            Some((event.id, relation))
        })
        .collect();
    correction::resolve_supersession(&relations)
        .map_err(|error| conflict(format!("cannot resolve corrections: {error}")))
}

pub(crate) fn validate_effective_slots(events: &[Event]) -> Result<(), StoreError> {
    if !events
        .iter()
        .any(|event| action_slot(event).is_some_and(|(_, split)| split))
    {
        return Ok(());
    }
    let effective = supersession(events)?;
    let mut slots = BTreeMap::new();
    for event in events.iter().filter(|event| effective.stands(event.id)) {
        let Some((slot, is_split)) = action_slot(event) else {
            continue;
        };
        if let Some((previous, previous_is_split)) = slots.insert(slot, (event.id, is_split))
            && (is_split || previous_is_split)
        {
            let (account, instrument, day) = slot;
            return Err(conflict(format!(
                "events {} and {} overlap for account {}, instrument {} on {day}",
                previous.inner(),
                event.id.inner(),
                account.inner(),
                instrument.inner(),
            )));
        }
    }
    Ok(())
}

pub(crate) fn is_iss_split(event: &Event) -> bool {
    event.provenance.source() == MOEX_ISS_SPLIT_SOURCE
        && action_slot(event).is_some_and(|(_, split)| split)
        && matches!(event.relation, Relation::None)
}

/// Duplicates for ISS rows are checked against content rather than accepting
/// the strongest stored key as proof that the observation is unchanged.
pub(crate) fn validate_iss_duplicate(event: &Event, existing: &Event) -> Result<(), StoreError> {
    let same_identity = |action: &CorporateAction, other: &CorporateAction| {
        matches!((action, other), (
            CorporateAction::Split { instrument, effective_date, ratio, identity },
            CorporateAction::Split { instrument: other_instrument, effective_date: other_date, ratio: other_ratio, identity: other_identity },
        ) if instrument == other_instrument && effective_date == other_date && ratio == other_ratio
            && identity.as_ref().zip(other_identity.as_ref()).is_some_and(|(left, right)|
                left.secid == right.secid && left.isin == right.isin))
    };
    if event.account == existing.account
        && event.provenance.source() == existing.provenance.source()
        && event.provenance.source_operation_id() == existing.provenance.source_operation_id()
        && matches!((&event.kind, &existing.kind), (
            EventKind::CorporateAction { action }, EventKind::CorporateAction { action: other },
        ) if same_identity(action, other))
    {
        return Ok(());
    }
    Err(conflict(format!(
        "ISS row {} changes the instrument or terms of event {}",
        event
            .provenance
            .source_operation_id()
            .unwrap_or("(missing source row)"),
        existing.id.inner()
    )))
}

pub(super) fn refuse_retracted(id: EventId) -> StoreError {
    conflict(format!(
        "ISS event {} was retracted or superseded",
        id.inner()
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use iaam_core::dates::{EffectiveOrder, EventDates};
    use iaam_core::event::Confidence;
    use iaam_core::event::corporate_action::SplitRatio;
    use iaam_core::event::kind::OpeningAssertions;
    use iaam_core::event::leg::Leg;
    use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
    use iaam_core::ids::{OwnerId, SourceId};
    use iaam_core::instrument::{AliasInterval, CurrencyRoles};
    use iaam_core::money::{CurrencyCode, Money, PostedMinor, Quantity};
    use iaam_core::numeric::decimal::Dec;
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use rust_decimal::Decimal;
    use time::macros::date;

    use super::*;
    use crate::SqliteStore;
    use crate::journal::Appended;
    use crate::reference::{AccountRecord, InstrumentRecord};

    fn planning_reads(pairs: usize) -> (usize, usize) {
        let mut store = SqliteStore::open_in_memory().unwrap();
        let owner = OwnerId::new_random();
        let account = AccountId::new_random();
        store
            .upsert_account(&AccountRecord {
                owner,
                id: account,
                title: "Test account".to_owned(),
                institution: None,
            })
            .unwrap();
        let day = date!(2026 - 06 - 15);
        let broker = SourceId::new_random();
        let raw = RawHash::parse(&"1".repeat(64)).unwrap();
        let base = Event {
            id: EventId::new_random(),
            owner,
            account,
            kind: EventKind::OpeningCash {
                amount: Money::new(PostedMinor::new(0), CurrencyCode::Rub),
            },
            dates: EventDates::empty(),
            order: EffectiveOrder::new(day.previous_day().unwrap(), 0),
            legs: vec![Leg::cash(
                account,
                Money::new(PostedMinor::new(0), CurrencyCode::Rub),
            )],
            provenance: Provenance::new(broker, raw.clone(), ParserVersion("fixture/1".to_owned())),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: None,
        };
        store
            .append_event_in_order(&base, IdentityScope::Account)
            .unwrap();
        let mut proposed = Vec::new();
        for pair in 0..pairs {
            let instrument = InstrumentId::new_random();
            let secid = format!("FIX{pair}");
            let isin = format!("XX{pair:010}");
            store
                .upsert_instrument(&InstrumentRecord {
                    id: instrument,
                    kind: None,
                    symbol: secid.clone(),
                    title: secid.clone(),
                    currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                    lineage: None,
                    metadata: None,
                    blocked_tca_flag: false,
                })
                .unwrap();
            for (namespace, value) in [
                (AliasNamespace::MoexSecid, &secid),
                (AliasNamespace::Isin, &isin),
            ] {
                store
                    .record_alias(&AliasRecord {
                        namespace,
                        value: value.clone(),
                        instrument,
                        interval: AliasInterval {
                            valid_from: day,
                            valid_to: day.next_day(),
                        },
                        source: MOEX_ISS_SPLIT_SOURCE,
                    })
                    .unwrap();
            }
            let unit = Quantity(Dec::new(Decimal::ONE));
            let opening = Event {
                id: EventId::new_random(),
                kind: EventKind::OpeningPosition {
                    instrument,
                    quantity: unit,
                    cost_basis: None,
                    assertions: OpeningAssertions::default(),
                },
                legs: vec![Leg::security_without_custody(account, instrument, unit)],
                ..base.clone()
            };
            store
                .append_event_in_order(&opening, IdentityScope::Account)
                .unwrap();
            let identity = SplitIdentity {
                reference: SplitIdentity::catalogue_reference(&secid, day),
                secid,
                isin,
            };
            let operation = identity.row_key(day);
            let key = identity.idempotency_key(account, day);
            proposed.push(Event {
                id: EventId::new_random(),
                kind: EventKind::CorporateAction {
                    action: CorporateAction::Split {
                        instrument,
                        effective_date: day,
                        ratio: SplitRatio::new(1, 10).unwrap(),
                        identity: Some(identity),
                    },
                },
                order: EffectiveOrder::new(day, 0),
                legs: vec![],
                provenance: Provenance::new(
                    MOEX_ISS_SPLIT_SOURCE,
                    raw.clone(),
                    ParserVersion("fixture/1".to_owned()),
                )
                .with_source_operation_id(operation),
                idempotency_key: Some(key),
                ..base.clone()
            });
            proposed.push(Event {
                id: EventId::new_random(),
                kind: EventKind::SecuritiesTransferOut {
                    instrument,
                    quantity: Quantity(Dec::new(Decimal::ONE)),
                },
                order: EffectiveOrder::new(day, 0),
                legs: vec![Leg::security_without_custody(
                    account,
                    instrument,
                    Quantity(Dec::new(-Decimal::ONE)),
                )],
                ..base.clone()
            });
        }

        let reads = Arc::new(Mutex::new((0, 0)));
        let captured = Arc::clone(&reads);
        store
            .connection_mut()
            .trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |event: TraceEvent<'_>| {
                    let TraceEvent::Stmt(_, sql) = event else {
                        return;
                    };
                    let sql = sql.trim_start();
                    if sql.starts_with("SELECT id FROM events WHERE owner")
                        && sql.contains("ORDER BY effective_date")
                    {
                        captured.lock().unwrap().0 += 1;
                    }
                    if sql.starts_with("SELECT") && sql.contains("FROM instrument_aliases") {
                        captured.lock().unwrap().1 += 1;
                    }
                }),
            )
            .unwrap();
        // These are the two StoreTx reads used by the planner, followed by the
        // common append. Count only planning reads, not SQL needed to write
        // or read back each new event.
        let recorded = store
            .with_immediate_transaction(
                |error| error,
                |tx| {
                    assert_eq!(tx.load_events_for_append_within(owner)?.len(), pairs + 1);
                    assert_eq!(tx.list_aliases_for_append_within()?.len(), pairs * 2);
                    tx.append_events_in_order_within(&proposed, IdentityScope::Account)
                },
            )
            .unwrap();
        assert_eq!(recorded.len(), pairs * 2);
        assert!(
            recorded
                .iter()
                .all(|outcome| matches!(outcome, Appended::Inserted { .. }))
        );
        *reads.lock().unwrap()
    }

    #[test]
    fn split_append_reuses_the_planners_owner_and_alias_reads_for_a_batch() {
        assert_eq!(planning_reads(1), (1, 1));
        assert_eq!(planning_reads(4), (1, 1));
    }
}
