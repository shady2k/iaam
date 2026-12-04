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
