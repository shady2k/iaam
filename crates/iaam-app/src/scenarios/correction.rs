//! Corrections (§4.8): the owner's route from a request into the journal.
//!
//! The core already decides what a correction *means*.
//! [`iaam_core::event::correction::resolve`] excludes a reversed or replaced
//! event from the effective set, and refuses a target the journal does not
//! contain or a second replacement of the same event. Nothing here re-decides
//! any of that, and there is deliberately no second notion of an effective set:
//! this scenario turns a request into candidate events, asks `resolve` whether
//! the journal would still resolve **with those candidates in it**, and writes
//! them only then.
//!
//! The order matters because the journal is append-only. A correction `resolve`
//! would reject cannot be taken back once written: it would fail every later
//! read of the journal rather than only the request that introduced it, and
//! every report the owner has would stop being computable.

use std::collections::{BTreeMap, BTreeSet};

use iaam_core::dates::EffectiveOrder;
use iaam_core::event::correction::{CorrectionError, resolve};
use iaam_core::event::kind::{EventKind, FeeOrigin, IncomeKind};
use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
use iaam_core::event::{Event, Relation};
use iaam_core::ids::{AccountId, ClassificationRuleId, EventId, ImportId, PrincipalId, SourceId};
use iaam_core::money::{CurrencyCode, Money};
use iaam_core::projection::ProjectionError;
use iaam_core::projection::balances::Balances;
use iaam_ingest::classification::{Classification, Movement};
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::observation::{ObservedCounterparty, ObservedDirection, ObservedRow, RowIdentity};
use iaam_ingest::operation::{NormalizationContext, OperationDates};
use iaam_ingest::{SubmittedOperation, Verdict, normalize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::AppServices;
use crate::error::AppError;
use crate::ports::{Principal, Recorded, RequestReceipt, StoreTx, TxResult};
use crate::scenarios::accounts::{
    IdempotencyRequest, IdempotentResponse, check_receipt, downcast_response,
};
use crate::scenarios::import_session::AccountDirectory;

/// Parser version stamped on every correction fact.
///
/// A correction is produced by this code, not by whatever parsed the row it
/// corrects, and provenance answers «which software wrote this fact» (§4.1).
pub const CORRECTION_PARSER_VERSION: &str = "correction/1";

/// Channel under which correction facts are recorded.
///
/// A correction did not arrive through the file that carried the fact it
/// corrects; it arrived because the owner said so. Recording it under the
/// corrected import's own source would also put a replacement inside the very
/// set that [`correct_import`] sweeps, so correcting an import twice would
/// retract the corrections made the first time.
pub const CORRECTION_CHANNEL: &str = "correction";

/// Route key prefix for natural-key receipts on event correction batches
/// (ADR 0042 point 4).
pub const CORRECT_EVENTS_NATURAL_ROUTE: &str = "POST /v1/corrections#natural";

/// Route key for `request_receipts` on import retractions (client-supplied `Idempotency-Key`).
pub const CORRECT_IMPORT_ROUTE: &str = "POST /v1/corrections/imports";

/// Route key prefix for natural-key receipts on import retractions (retries
/// without `Idempotency-Key`, ADR 0042 point 4).
pub const CORRECT_IMPORT_NATURAL_ROUTE: &str = "POST /v1/corrections/imports#natural";

/// How a caller names the import to retract: either an already-resolved
/// [`ImportTarget`] or a declared account reference, channel and optional
/// label resolved against the owner's account directory inside the same
/// transaction as the retraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportCorrectionTarget {
    Resolved(ImportTarget),
    Declared {
        account: String,
        channel: String,
        label: Option<String>,
    },
}

/// What the owner asks a correction to do to one event.
///
/// The replacement carries the operation submitted beside the target rather than
/// a patch of it: a fact is submitted whole, and a partial correction would make
/// the journal hold a value nobody ever stated.
#[derive(Debug, Clone, PartialEq)]
pub enum CorrectionRequest {
    /// Retract the target. It stays in the journal and stops being effective.
    Reversal { target: EventId },
    /// Supersede the target with the operation submitted beside it.
    ///
    /// Boxed because the operation is far larger than an identifier, and an
    /// enum sized for its largest variant would be copied on every reversal.
    Replacement {
        target: EventId,
        operation: Box<SubmittedOperation>,
    },
    /// Reclassify the target using the server's classification vocabulary.
    ///
    /// This expands to a reversal and a replacement. The replacement operation
    /// is derived from the target's recorded observation and this classification,
    /// so a received transfer is filed from its sending account without asking
    /// the caller to assemble a second fact.
    Reclassification {
        target: EventId,
        classification: Classification,
    },
}

impl CorrectionRequest {
    /// The event this correction is about. Every shape names one.
    #[must_use]
    pub const fn target(&self) -> EventId {
        match self {
            Self::Reversal { target }
            | Self::Replacement { target, .. }
            | Self::Reclassification { target, .. } => *target,
        }
    }
}

/// Which import a correction retracts.
///
/// Two variants rather than one identity, because the journal holds two kinds
/// of row. A submission that named its import stamped that name on every row
/// it carried, and is retracted by name. A submission that named none — every
/// row recorded before an import could be named, and every channel that
/// declares no source at all — left nothing finer than the source it arrived
/// through, so the only honest thing to retract is all of it. Saying that in
/// the type stops the second case from being reached by accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportTarget {
    /// One named import, and nothing else that came through its source.
    Named { source: SourceId, import: ImportId },
    /// Everything that arrived through one source without naming an import.
    Unnamed { source: SourceId },
}

impl ImportTarget {
    /// The source the rows arrived through, whether or not they named an
    /// import. Reported back to the caller, never the thing matched on.
    #[must_use]
    pub const fn source(self) -> SourceId {
        match self {
            Self::Named { source, .. } | Self::Unnamed { source } => source,
        }
    }

    #[must_use]
    const fn import(self) -> Option<ImportId> {
        match self {
            Self::Named { import, .. } => Some(import),
            Self::Unnamed { .. } => None,
        }
    }

    /// Does this event belong to the import being retracted?
    ///
    /// A named target matches on the import alone: the import already implies
    /// its source, and a row cannot carry one import under two sources. An
    /// unnamed target matches rows that named no import **and** arrived through
    /// the named source — without the first half it would sweep every named
    /// import of that source as well, which is the defect this replaced.
    fn covers(self, event: &Event) -> bool {
        match self {
            Self::Named { import, .. } => event.provenance.import() == Some(import),
            Self::Unnamed { source } => {
                event.provenance.import().is_none() && event.provenance.source() == source
            }
        }
    }
}

/// What one correction did, and the standing decision behind the row it touched.
///
/// The verdict alone was the whole answer, and it left the owner's own question
/// unanswered. He corrects one row of a group a rule filed; the rule is not part
/// of the correction and is still in force, so the next row of the same shape is
/// filed the same way. Two acts, and nothing linked them.
///
/// It rides the correction's own answer rather than waiting to be asked for. The
/// moment he has just said a fact was wrong is the moment the standing decision
/// behind it is worth naming, and a caller that must make a second call to learn
/// it will not make one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CorrectionOutcome {
    pub verdict: Verdict,
    /// The rule that filed the corrected row, where the fact names one.
    ///
    /// `Some` for a row a standing rule filed and for a row settled by the
    /// owner's own answer that also minted a rule — both are, per
    /// [`iaam_core::event::provenance::RuleSettlement::rule`], a rule behind
    /// the row. `None` in the other two states, which are different states
    /// from each other and from both of these. A fact saying a reading ran
    /// and no rule matched has no standing decision behind it, so there is
    /// nothing to name. A fact recording nothing about rules at all — every
    /// fact written before that recording existed, and every path that
    /// writes without reading a row against the rules — is not evidence that
    /// no rule filed it, and nothing here turns the silence into the claim
    /// that he decided the row by hand.
    pub standing_rule: Option<StandingRule>,
}

/// A rule that filed a corrected row and that the correction left in force.
///
/// It is a statement, never an offer: retiring a rule or rewriting it is the
/// owner's own act under his own credential, and nothing in a correction
/// performs it or asks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StandingRule {
    /// The rule that filed the row. The identifier is what the act of retiring
    /// it takes, so it is what a caller needs in order to offer him that act.
    pub rule: ClassificationRuleId,
    /// The version of the rule the fact was filed under.
    pub version: u32,
    /// Rows this rule filed that still count once this correction is written.
    ///
    /// The cost of the two acts this notice does not perform, as a number.
    /// Retiring the rule or rewriting it changes what happens to rows read from
    /// now on and nothing else: these stay exactly as they are, and each one he
    /// disagrees with is a correction of its own.
    ///
    /// Counted over every recorded version of the rule and over both ways a row
    /// can carry it — filed by the standing rule on its own, or settled by the
    /// answer that minted it — because retiring the rule is by rule, not by how
    /// each row came to be filed. Rows this same request corrects are excluded
    /// — he has just dealt with them — and so are rows already reversed or
    /// replaced, which stopped counting before he asked.
    pub still_filed: usize,
}
/// Cash figures for one account in an import correction preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCorrectionFigure {
    pub currency: CurrencyCode,
    pub before: Money,
    pub after: Money,
}

/// Facts and cash figures affected on one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCorrectionAccount {
    pub account: AccountId,
    pub facts: usize,
    pub figures: Vec<ImportCorrectionFigure>,
}

/// The journal impact of retracting an import, computed before any write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCorrectionPreview {
    pub from: Option<time::Date>,
    pub to: Option<time::Date>,
    pub accounts: Vec<ImportCorrectionAccount>,
}

/// Outcome of correcting one whole declared import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCorrectionOutcome {
    /// The source identity the retracted rows arrived through.
    pub source: SourceId,
    /// The import identity the correction was keyed on, absent when the
    /// correction named the unnamed rows of a source.
    pub import: Option<ImportId>,
    /// Effective events this import still had in the journal.
    pub affected: usize,
    /// Reversed by an earlier correction: a repeat run reports these and
    /// writes nothing.
    pub already_reversed: usize,
    /// Reversal facts written by this run.
    pub written: usize,
    /// The impact summary computed from the same target set before writing.
    pub preview: ImportCorrectionPreview,
    /// Whether this call only previewed and deliberately wrote no facts.
    pub dry_run: bool,
}

/// Build the impact of removing `targets` and adding `additions` to the
/// effective journal.
///
/// The before and after figures are folded from the exact effective set used
/// for target selection and the exact candidate facts the correction will write.
/// This is deliberately the scenario's preview, rather than a transport-side
/// second read or a guessed delta.
fn preview_with(
    effective: &[&Event],
    targets: &[&Event],
    facts: &[&Event],
    additions: &[&Event],
) -> Result<ImportCorrectionPreview, AppError> {
    let target_ids: BTreeSet<EventId> = targets.iter().map(|event| event.id).collect();
    let mut fact_counts: BTreeMap<AccountId, usize> = BTreeMap::new();
    let mut figure_keys = BTreeSet::new();
    let mut from: Option<time::Date> = None;
    let mut to: Option<time::Date> = None;

    for event in targets {
        let date = event.order.date();
        from = Some(from.map_or(date, |current| current.min(date)));
        to = Some(to.map_or(date, |current| current.max(date)));
    }
    for event in facts {
        for account in touched(event) {
            *fact_counts.entry(account).or_default() += 1;
        }
        for leg in &event.legs {
            if let Some(money) = leg.cash_effect() {
                figure_keys.insert((leg.account, money.currency()));
            }
        }
    }

    let fold = |events: &[&Event]| -> Result<Balances, AppError> {
        let mut balances = Balances::new();
        for event in events {
            balances
                .apply(event)
                .map_err(ProjectionError::from)
                .map_err(AppError::from_projection)?;
        }
        Ok(balances)
    };
    let before = fold(effective)?;
    let mut after_refs: Vec<&Event> = effective
        .iter()
        .copied()
        .filter(|event| !target_ids.contains(&event.id))
        .collect();
    after_refs.extend(
        additions
            .iter()
            .copied()
            .filter(|event| !matches!(event.relation, Relation::Reversal { .. })),
    );
    let after = fold(&after_refs)?;

    let mut figures_by_account: BTreeMap<AccountId, Vec<ImportCorrectionFigure>> = BTreeMap::new();
    for (account, currency) in figure_keys {
        let zero = || Money::new(iaam_core::money::PostedMinor::new(0), currency);
        figures_by_account
            .entry(account)
            .or_default()
            .push(ImportCorrectionFigure {
                currency,
                before: before.cash(account, currency).unwrap_or_else(zero),
                after: after.cash(account, currency).unwrap_or_else(zero),
            });
    }

    Ok(ImportCorrectionPreview {
        from,
        to,
        accounts: fact_counts
            .into_iter()
            .map(|(account, facts)| ImportCorrectionAccount {
                account,
                facts,
                figures: figures_by_account.remove(&account).unwrap_or_default(),
            })
            .collect(),
    })
}

fn preview_for(
    effective: &[&Event],
    targets: &[Event],
) -> Result<ImportCorrectionPreview, AppError> {
    let target_refs: Vec<&Event> = targets.iter().collect();
    preview_with(effective, &target_refs, &target_refs, &[])
}

/// Correct the events the owner names, one correction fact each.
///
/// All or nothing: unlike an import, whose rows are unknown to the caller and
/// therefore judged one at a time (§10.1), a correction batch is one deliberate
/// act. A request that names an event the journal does not hold is a mistake
/// about the journal, and applying the half of it that happened to resolve
/// would leave the owner unable to say which half.
pub async fn correct_events(
    services: &AppServices,
    principal: &Principal,
    acknowledge_retraction: bool,
    corrections: &[CorrectionRequest],
) -> Result<Vec<CorrectionOutcome>, AppError> {
    may_correct(principal)?;
    acknowledged(acknowledge_retraction)?;
    if corrections.is_empty() {
        return Err(AppError::Invalid {
            field: "corrections".to_owned(),
            expected: "at least one correction".to_owned(),
            actual: "an empty list".to_owned(),
        });
    }

    // One deliberate act is one transaction (ADR 0042 point 1). The journal the
    // request is judged against is read inside that transaction (point 2), so
    // another writer's fact is part of the judgement, and a plan that no longer
    // holds is refused rather than written over a stale reading.
    let principal = principal.clone();
    let corrections = corrections.to_vec();
    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            let outcomes = correct_events_inside(tx, &principal, &corrections)?;
            Ok(Box::new(outcomes) as TxResult)
        }))
        .await?;
    result
        .downcast::<Vec<CorrectionOutcome>>()
        .map(|outcomes| *outcomes)
        .map_err(|_| AppError::Store("correction returned an unexpected result".to_owned()))
}

/// The body of [`correct_events`], inside the store's transaction.
fn correct_events_inside(
    tx: &mut dyn StoreTx,
    principal: &Principal,
    corrections: &[CorrectionRequest],
) -> Result<Vec<CorrectionOutcome>, AppError> {
    let events = tx.load_events_through(principal.owner, time::Date::MAX)?;

    let mut candidate_sets = Vec::with_capacity(corrections.len());
    {
        let by_id: BTreeMap<EventId, &Event> =
            events.iter().map(|event| (event.id, event)).collect();
        for (index, correction) in corrections.iter().enumerate() {
            candidate_sets.push(candidate_for(principal, &by_id, index, correction)?);
        }
    }

    let removals = RemovalIndex::from_journal(&events);

    // A retry is recognised before `resolve` can refuse the state the first
    // call left behind (ADR 0042 point 4). Its key is the correction's own,
    // derived from the target, and the payload must be the same command.
    // Running this check before replaying a stored receipt also preserves
    // conflict refusals when a held key's fact was later removed or reused
    // for a different command.
    let answers = recorded_corrections(&events, &removals, &candidate_sets)?;

    let natural_route = receipt_route_for(CORRECT_EVENTS_NATURAL_ROUTE, principal);
    let natural_key = natural_corrections_key(corrections);
    if let Some(replayed) = tx.request_receipt(principal.owner, &natural_route, &natural_key)? {
        let outcomes: Vec<CorrectionOutcome> = serde_json::from_str(&replayed.response_body)
            .map_err(|error| AppError::Store(format!("decode correction receipt: {error}")))?;
        if outcomes
            .iter()
            .all(|outcome| !outcome_was_removed(&removals, outcome))
        {
            return Ok(outcomes);
        }
    }

    // Read off the journal as it stands, before the candidates join it: the
    // question is what the owner's rules have already decided, and a reversal
    // this request is about to write is not part of that.
    let standing = standing_rules(&events, corrections)?;

    let mut to_write = Vec::new();
    for (candidates, answers) in candidate_sets.iter().zip(&answers) {
        for (candidate, answer) in candidates.iter().zip(answers) {
            if answer.is_none() {
                to_write.push(candidate.clone());
            }
        }
    }
    // Nothing new is no reason to judge a journal the request did not touch: a
    // retry of an accepted correction is answered from what it finds.
    let recorded = if to_write.is_empty() {
        Vec::new()
    } else {
        let to_write = checked_against_resolve(events, to_write)?;
        // The journal is append-only: a structurally malformed fact must not
        // reach it, because nothing could then remove it.
        crate::scenarios::ingest::refuse_malformed(&to_write)?;
        tx.append_events_in_order(to_write, IdentityScope::Source)?
    };

    let mut recorded = recorded.into_iter();
    let outcomes: Vec<CorrectionOutcome> = standing
        .into_iter()
        .zip(answers)
        .map(|(standing_rule, answers)| {
            let mut verdict = None;
            for answer in answers {
                verdict = Some(match answer {
                    // This request's first call already wrote the fact, and its
                    // answer is rebuilt rather than replaced by `Duplicate`.
                    Some(answer) => answer,
                    None => match recorded
                        .next()
                        .expect("one store outcome for every candidate written")
                    {
                        Recorded::Inserted { id } => Verdict::Provisional { event: id },
                        // A duplicate this pre-check did not see: a source
                        // operation identifier, or the same key twice in one
                        // batch. The store's answer stands.
                        Recorded::Duplicate { existing } => Verdict::Duplicate { existing },
                    },
                });
            }
            CorrectionOutcome {
                // Reclassification writes a reversal plus a replacement. The
                // replacement is the fact that now stands, so it is the
                // acknowledgement's representative event.
                verdict: verdict.expect("every correction request produces at least one candidate"),
                standing_rule,
            }
        })
        .collect();

    let response_body = serde_json::to_string(&outcomes)
        .map_err(|error| AppError::Store(format!("encode correction receipt: {error}")))?;
    tx.record_request_receipt(
        principal.owner,
        &natural_route,
        &natural_key,
        &RequestReceipt {
            request_hash: natural_key.clone(),
            response_status: 200,
            response_body,
        },
    )?;

    Ok(outcomes)
}

/// Natural retry key for an event correction batch: a deterministic digest of
/// the ordered correction requests so an identical retry replays the exact
/// first answer (ADR 0042 point 4), including when the batch names the same
/// correction twice or writes no new facts.
fn natural_corrections_key(corrections: &[CorrectionRequest]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"corrections-v1\0");
    hasher.update((corrections.len() as u64).to_be_bytes());
    for correction in corrections {
        match correction {
            CorrectionRequest::Reversal { target } => {
                hasher.update(b"reversal\0");
                hasher.update(target.inner().as_bytes());
            }
            CorrectionRequest::Replacement { target, operation } => {
                hasher.update(b"replacement\0");
                hasher.update(target.inner().as_bytes());
                let payload = serde_json::to_vec(operation)
                    .expect("replacement operation serializes to JSON");
                hasher.update((payload.len() as u64).to_be_bytes());
                hasher.update(&payload);
            }
            CorrectionRequest::Reclassification {
                target,
                classification,
            } => {
                hasher.update(b"reclassification\0");
                hasher.update(target.inner().as_bytes());
                hash_classification(&mut hasher, *classification);
            }
        }
        hasher.update(b"\0");
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("batch:{hex}")
}

fn hash_classification(hasher: &mut Sha256, classification: Classification) {
    match classification {
        Classification::InternalTransfer { to } => {
            hasher.update(b"internal_transfer\0");
            hasher.update(to.inner().as_bytes());
        }
        Classification::ExternalFlow => {
            hasher.update(b"external_flow");
        }
        Classification::Fee { origin } => {
            hasher.update(b"fee\0");
            let tag: &[u8] = match origin {
                FeeOrigin::Brokerage => b"brokerage",
                FeeOrigin::Depositary => b"depositary",
                FeeOrigin::AccountMaintenance => b"account_maintenance",
                FeeOrigin::MarginInterest => b"margin_interest",
                FeeOrigin::Other => b"other",
            };
            hasher.update(tag);
        }
        Classification::Refund => {
            hasher.update(b"refund");
        }
        Classification::Income { kind } => {
            hasher.update(b"income\0");
            let tag: &[u8] = match kind {
                None => b"none",
                Some(IncomeKind::Coupon) => b"coupon",
                Some(IncomeKind::Dividend) => b"dividend",
                Some(IncomeKind::DepositInterest) => b"deposit_interest",
                Some(IncomeKind::SecuritiesLendingIncome) => b"securities_lending_income",
            };
            hasher.update(tag);
        }
        Classification::OwnAccountMovement => {
            hasher.update(b"own_account_movement");
        }
    }
}

fn outcome_was_removed(removals: &RemovalIndex, outcome: &CorrectionOutcome) -> bool {
    let event_id = match outcome.verdict {
        Verdict::Provisional { event } | Verdict::Duplicate { existing: event } => Some(event),
        _ => None,
    };
    event_id.is_some_and(|id| removals.is_removed(id))
}

/// What the journal already answers for each candidate, wherever it answers.
///
/// `Some(verdict)` where an event already holds the candidate's key **and**
/// records the same command: the request is a retry, and the verdict is the one
/// its first call gave, reconstructed rather than replaced by a bare
/// `Duplicate` (ADR 0042 point 4). `None` where the candidate has no key, no
/// event holds it, or the holder is not this correction — those go to the write
/// path, whose `refuse_occupied_keys` names the conflict a differently held key
/// is.
///
/// **Recognised before `resolve` runs.** The first call's own facts make the
/// journal refuse the retry for the state that call created — a second reversal
/// of an event this request already reversed — so a repeat must be answered
/// here, ahead of that refusal, and must write nothing.
///
/// **The first answer, not a new one.** A key whose fact a later correction
/// removed is refused here exactly as `refuse_occupied_keys` refuses it on the
/// write path, so a retry cannot answer «accepted» about a fact that no longer
/// stands. A key an earlier candidate of this same request already carried was
/// a `Duplicate` when the store reached this candidate, and is answered so
/// again: the alternative is a retry that reports as `Provisional` a write its
/// first call declined.
fn recorded_corrections(
    journal: &[Event],
    removals: &RemovalIndex,
    candidates: &[Vec<Event>],
) -> Result<Vec<Vec<Option<Verdict>>>, AppError> {
    let by_key: BTreeMap<&str, &Event> = journal
        .iter()
        .filter_map(|event| Some((event.idempotency_key.as_deref()?, event)))
        .collect();
    let mut claimed: BTreeSet<&str> = BTreeSet::new();
    let mut answers = Vec::with_capacity(candidates.len());
    for correction in candidates {
        let mut row = Vec::with_capacity(correction.len());
        for candidate in correction {
            let Some(key) = candidate.idempotency_key.as_deref() else {
                row.push(None);
                continue;
            };
            // Whether an earlier candidate of this request carried this key:
            // the store found it occupied by the time it reached this one, so
            // its answer then was `Duplicate` whatever it answered first.
            let repeated = !claimed.insert(key);
            let Some(existing) = by_key.get(key) else {
                row.push(None);
                continue;
            };
            // A key held by an ordinary fact or by a different correction is
            // left to `refuse_occupied_keys`, whose refusal names the conflict
            // the caller must resolve.
            if !same_correction_identity(candidate, existing) {
                row.push(None);
                continue;
            }
            if !same_command(candidate, existing) {
                return Err(AppError::Conflict {
                    what: format!(
                        "correction idempotency key {key} is held by event {:?}, which records \
                         a different correction",
                        existing.id
                    ),
                });
            }
            if let Some(disposition) = removals.disposition(existing.id) {
                return Err(occupied_key_refusal(key, existing, disposition));
            }
            row.push(Some(if repeated {
                Verdict::Duplicate {
                    existing: existing.id,
                }
            } else {
                Verdict::Provisional { event: existing.id }
            }));
        }
        answers.push(row);
    }
    Ok(answers)
}

/// Is `existing` the same correction of the same target as `candidate`?
///
/// A key names one target's correction; an event with the same key but another
/// relation or target is not this command, and the occupied-key refusal is the
/// one that should answer it.
fn same_correction_identity(candidate: &Event, existing: &Event) -> bool {
    candidate.relation == existing.relation
}

/// Does `existing` record the same command as `candidate`?
///
/// Four things differ on a replay by construction and are not part of the
/// command: the identifier this request minted, the sequence the store
/// assigned, the transfer link generated per attempt, and the credential that
/// presented the fact. Everything else is what the command stated, so a
/// difference in any of it is a different command under one key — including
/// the date and the source's time of day, which a caller can change while
/// keeping the same key.
fn same_command(candidate: &Event, existing: &Event) -> bool {
    candidate.records_same_command(existing)
}

/// The standing rule behind each corrected row, in the order they were asked for.
///
/// The journal is resolved a second time here, and only when it buys something:
/// a request none of whose targets names a rule — under
/// [`iaam_core::event::provenance::RuleSettlement::rule`], which reads a rule
/// out of a standing [`iaam_core::event::provenance::RuleSettlement::Rule`]
/// and out of an
/// [`iaam_core::event::provenance::RuleSettlement::AnsweredMintingRule`]
/// alike — has nothing to count, and folding a whole journal to answer
/// «nothing» is the cost every correction would pay for the notice a few of
/// them carry.
///
/// A target the journal does not hold cannot reach this — `candidate_for` has
/// already refused the request — and if one somehow did, it says nothing rather
/// than failing the correction: a notice is not worth refusing a write over.
fn standing_rules(
    journal: &[Event],
    corrections: &[CorrectionRequest],
) -> Result<Vec<Option<StandingRule>>, AppError> {
    let by_id: BTreeMap<EventId, &Event> = journal.iter().map(|event| (event.id, event)).collect();
    let targets: Vec<Option<&Event>> = corrections
        .iter()
        .map(|correction| by_id.get(&correction.target()).copied())
        .collect();
    if !targets
        .iter()
        .flatten()
        .any(|target| target.provenance.settling_rule().is_some())
    {
        return Ok(vec![None; corrections.len()]);
    }

    let effective = resolve(journal).map_err(AppError::Correction)?;
    let corrected: BTreeSet<EventId> = corrections.iter().map(CorrectionRequest::target).collect();
    Ok(targets
        .into_iter()
        .map(|target| target.and_then(|target| standing_rule_for(target, &effective, &corrected)))
        .collect())
}

/// The rule behind one corrected row, and what it still files.
///
/// The four states a fact can be in reach the answer as themselves, through
/// [`iaam_core::event::provenance::RuleSettlement::rule`]: a standing
/// [`iaam_core::event::provenance::RuleSettlement::Rule`] names itself, and
/// so does an
/// [`iaam_core::event::provenance::RuleSettlement::AnsweredMintingRule`] —
/// the owner's own answer minted it, and the group that one decision reached
/// is exactly the rows the answer settled plus the rows the rule went on to
/// file, so both route through the same name.
/// [`iaam_core::event::provenance::RuleSettlement::NoRule`] is a reading
/// that matched none of his rules and leaves nothing to name. And a fact
/// that records nothing is not that one either: reading the silence as «no
/// rule filed this» would tell him he had decided by hand a row one of his
/// rules may well have decided for him.
fn standing_rule_for(
    target: &Event,
    effective: &[&Event],
    corrected: &BTreeSet<EventId>,
) -> Option<StandingRule> {
    let (rule, version) = target.provenance.settling_rule()?;
    let still_filed = effective
        .iter()
        .filter(|event| !corrected.contains(&event.id))
        .filter(|event| {
            event
                .provenance
                .settling_rule()
                .is_some_and(|(filed_by, _)| filed_by == rule)
        })
        .count();
    Some(StandingRule {
        rule,
        version,
        still_filed,
    })
}

/// One import-retraction request: what to retract, whether it is a preview,
/// and whether the caller acknowledged that retracted facts stop counting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCorrectionRequest {
    pub acknowledge_retraction: bool,
    pub dry_run: bool,
    pub target: ImportCorrectionTarget,
}

/// Retract every effective event one declared import left in the journal.
///
/// The key is the declared import, because that is the handle a caller actually
/// holds after submitting a batch: the event identifiers were minted by the
/// server and the row identifiers belong to the file. Deriving that identity
/// from the account, the channel and the label belongs to the caller, which is
/// where the declaration was made; this takes the identity itself, so nothing
/// here can disagree with what ingestion wrote.
///
/// It is the import and not the source, because a source is not an import: two
/// months of one account exported the same way arrive through one source, and
/// keying on it would retract both when the caller named one.
///
/// One request, and one reversal **fact** per reversed event: a flag
/// saying «this import is retracted» would be a second, non-journal notion of
/// what is effective, and the append-only journal would no longer be the whole
/// account of what the owner knows.
///
/// **Who may call it.** The owner, for any import. An agent, for an import it
/// declared itself and nothing has been built on — see
/// [`undoes_only_its_own_declaration`] for the four conditions and for why they
/// are decided here rather than at the transport. Unlike [`correct_events`],
/// this route has an extra journal-bound precondition because an arbitrary
/// import target can include facts the agent did not submit. The distinction is
/// evidence about the target, not a second scope grade.
pub async fn correct_import<F>(
    services: &AppServices,
    principal: &Principal,
    request: ImportCorrectionRequest,
    idempotency: Option<IdempotencyRequest>,
    encode_receipt: F,
) -> Result<IdempotentResponse<ImportCorrectionOutcome>, AppError>
where
    F: FnOnce(&ImportCorrectionOutcome) -> Result<(u16, String), AppError> + Send + 'static,
{
    may_retract_an_import(principal)?;

    // One deliberate retraction is one transaction (ADR 0042 points 1, 2 and 4):
    // the caller-scoped Idempotency-Key check, input validation, account
    // directory resolution, journal read, natural-key retry check, `recorded_at`
    // metadata read, reversal append and receipt writes all observe and mutate
    // the same snapshot.
    let principal = principal.clone();
    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            let response =
                correct_import_inside(tx, &principal, request, idempotency, encode_receipt)?;
            Ok(Box::new(response) as TxResult)
        }))
        .await?;
    downcast_response(result, "import correction returned an unexpected result")
}

/// Scope a receipt route to the caller's authority: all owner tokens share
/// administrative authority over the owner's portfolio, whereas each agent
/// token is its own [`PrincipalId`] and must never read an owner's or another
/// agent's stored response.
fn receipt_route_for(base: &str, principal: &Principal) -> String {
    if principal.scope.may_administer() {
        base.to_owned()
    } else {
        format!("{base}#agent:{}", principal.token_id)
    }
}

/// Natural retry key for an import retraction: the resolved target plus the
/// exact sorted set of covered event ids that are reversed once the retraction
/// lands. If new rows are later imported into the same target and retracted,
/// the set grows and gets its own natural key without colliding.
fn natural_retraction_key(target: ImportTarget, reversed_covered: &BTreeSet<EventId>) -> String {
    let mut hasher = Sha256::new();
    match target {
        ImportTarget::Named { source, import } => {
            hasher.update(b"named\0");
            hasher.update(source.inner().as_bytes());
            hasher.update(b"\0");
            hasher.update(import.inner().as_bytes());
        }
        ImportTarget::Unnamed { source } => {
            hasher.update(b"unnamed\0");
            hasher.update(source.inner().as_bytes());
        }
    }
    hasher.update(b"\0");
    for id in reversed_covered {
        hasher.update(id.inner().as_bytes());
        hasher.update(b"\0");
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("target:{hex}")
}

fn validate_declared_channel(raw: &str) -> Result<&str, AppError> {
    let channel = raw.trim();
    if channel.is_empty() || channel.len() > 32 {
        return Err(AppError::Invalid {
            field: "source.channel".to_owned(),
            expected: "a short channel name such as file, paste or manual".to_owned(),
            actual: raw.to_owned(),
        });
    }
    Ok(channel)
}

fn validate_declared_label(raw: Option<&str>) -> Result<Option<&str>, AppError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(AppError::Invalid {
            field: "source.label".to_owned(),
            expected: "a label of 1 to 128 characters naming this import, such as a \
                       statement period or an export file name"
                .to_owned(),
            actual: raw.to_owned(),
        });
    }
    Ok(Some(trimmed))
}

fn correct_import_inside<F>(
    tx: &mut dyn StoreTx,
    principal: &Principal,
    request: ImportCorrectionRequest,
    idempotency: Option<IdempotencyRequest>,
    encode_receipt: F,
) -> Result<IdempotentResponse<ImportCorrectionOutcome>, AppError>
where
    F: FnOnce(&ImportCorrectionOutcome) -> Result<(u16, String), AppError>,
{
    let idem_route = receipt_route_for(CORRECT_IMPORT_ROUTE, principal);
    if let Some(replayed) = check_receipt(tx, principal.owner, &idem_route, idempotency.as_ref())
        .map_err(|err| match err {
            AppError::IdempotencyKeyReused { .. } => AppError::IdempotencyKeyReused {
                route: CORRECT_IMPORT_ROUTE.to_owned(),
            },
            other => other,
        })?
    {
        return Ok(IdempotentResponse::Replayed {
            status: replayed.response_status,
            body: replayed.response_body,
        });
    }

    let dry_run = request.dry_run;
    let target = match request.target {
        ImportCorrectionTarget::Resolved(target) => {
            if !dry_run {
                acknowledged(request.acknowledge_retraction)?;
            }
            target
        }
        ImportCorrectionTarget::Declared {
            account,
            channel,
            label,
        } => {
            let channel = validate_declared_channel(&channel)?;
            let label = validate_declared_label(label.as_deref())?;
            if !dry_run {
                acknowledged(request.acknowledge_retraction)?;
            }
            let accounts = tx.list_account_details(principal.owner)?;
            let resolved = AccountDirectory::from_accounts(accounts).resolve_declared(&account)?;
            let source = SourceId::declared(principal.owner, resolved.id, channel);
            match label {
                Some(label) => ImportTarget::Named {
                    source,
                    import: ImportId::declared(principal.owner, resolved.id, channel, label),
                },
                None => ImportTarget::Unnamed { source },
            }
        }
    };

    let events = tx.load_events_through(principal.owner, time::Date::MAX)?;
    let natural_route = receipt_route_for(CORRECT_IMPORT_NATURAL_ROUTE, principal);

    let (effective, targets, reversed_covered) = {
        let effective = resolve(&events).map_err(AppError::Correction)?;
        let targets: Vec<Event> = effective
            .iter()
            .filter(|event| target.covers(event))
            .map(|event| (*event).clone())
            .collect();

        let by_id: BTreeMap<EventId, &Event> =
            events.iter().map(|event| (event.id, event)).collect();
        // A relation scan rather than an idempotency lookup: an occupied key
        // does not prove that the event holding it reverses this import. The
        // targets are a set because two reversals of one event are two facts
        // but one retraction.
        let reversed: BTreeSet<EventId> = events
            .iter()
            .filter_map(|event| match event.relation {
                Relation::Reversal { target } => Some(target),
                Relation::None | Relation::Replacement { .. } => None,
            })
            .collect();
        let reversed_covered: BTreeSet<EventId> = reversed
            .iter()
            .copied()
            .filter(|target_event| {
                by_id
                    .get(target_event)
                    .is_some_and(|event| target.covers(event))
            })
            .collect();

        // Natural-key retry recognition (ADR 0042 point 4): when every covered
        // row is already reversed and this same caller previously committed the
        // retraction of this exact set, return the stored first answer before
        // any state-dependent refusal (such as an agent's condition 3) or a
        // zero-write repeat summary.
        if !dry_run && targets.is_empty() && !reversed_covered.is_empty() {
            let natural_key = natural_retraction_key(target, &reversed_covered);
            if let Some(replayed) =
                tx.request_receipt(principal.owner, &natural_route, &natural_key)?
            {
                if let Some(idempotency) = idempotency {
                    tx.record_request_receipt(
                        principal.owner,
                        &idem_route,
                        &idempotency.key,
                        &RequestReceipt {
                            request_hash: idempotency.request_hash,
                            response_status: replayed.response_status,
                            response_body: replayed.response_body.clone(),
                        },
                    )?;
                }
                return Ok(IdempotentResponse::Replayed {
                    status: replayed.response_status,
                    body: replayed.response_body,
                });
            }
        }

        // Checked against the journal this correction is computed from, and not
        // in a step before it: see [`check_retraction_declaration`] and [`check_no_blocking_assertion`].
        if !principal.scope.may_administer() {
            let covered: Vec<&Event> = events.iter().filter(|event| target.covers(event)).collect();
            check_retraction_declaration(principal, target, &covered, &targets)?;
            let overlaps = overlapping_assertions(&covered, &effective);
            let ids: Vec<EventId> = overlaps
                .iter()
                .flat_map(|overlap| {
                    std::iter::once(overlap.assertion.id).chain(overlap.rows.iter().copied())
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let recorded_at = if ids.is_empty() {
                BTreeMap::new()
            } else {
                tx.event_recorded_at(principal.owner, &ids)?
            };
            check_no_blocking_assertion(&overlaps, &recorded_at)?;
        }

        (effective, targets, reversed_covered)
    };

    let already_reversed = reversed_covered.len();
    let affected = targets.len();
    let preview = preview_for(&effective, &targets)?;
    if dry_run {
        return Ok(IdempotentResponse::Executed(ImportCorrectionOutcome {
            source: target.source(),
            import: target.import(),
            affected,
            already_reversed,
            written: 0,
            preview,
            dry_run: true,
        }));
    }

    let mut reversed_after = reversed_covered;
    let (written, already_reversed) = if targets.is_empty() {
        (0, already_reversed)
    } else {
        let declared_by = PrincipalId(principal.token_id);
        let candidates: Vec<Event> = targets
            .iter()
            .map(|target| reversal_for(target, declared_by))
            .collect();
        let candidates = checked_against_resolve(events, candidates)?;
        let recorded =
            crate::scenarios::ingest::append_checked_within(tx, candidates, IdentityScope::Source)?;

        let mut written = 0;
        let mut already_reversed = already_reversed;
        for (target_event, outcome) in targets.iter().zip(recorded) {
            reversed_after.insert(target_event.id);
            match outcome {
                Recorded::Inserted { .. } => written += 1,
                // The key is derived from the target, so an occupied one means this
                // event was reversed before. `refuse_occupied_keys` has already
                // ruled out the case where something else holds it.
                Recorded::Duplicate { .. } => already_reversed += 1,
            }
        }
        (written, already_reversed)
    };

    let outcome = ImportCorrectionOutcome {
        source: target.source(),
        import: target.import(),
        affected,
        already_reversed,
        written,
        preview,
        dry_run: false,
    };
    if written > 0 || idempotency.is_some() {
        let (response_status, response_body) = encode_receipt(&outcome)?;
        if written > 0 {
            let natural_key = natural_retraction_key(target, &reversed_after);
            tx.record_request_receipt(
                principal.owner,
                &natural_route,
                &natural_key,
                &RequestReceipt {
                    request_hash: natural_key.clone(),
                    response_status,
                    response_body: response_body.clone(),
                },
            )?;
        }
        if let Some(idempotency) = idempotency {
            tx.record_request_receipt(
                principal.owner,
                &idem_route,
                &idempotency.key,
                &RequestReceipt {
                    request_hash: idempotency.request_hash,
                    response_status,
                    response_body,
                },
            )?;
        }
    }

    Ok(IdempotentResponse::Executed(outcome))
}

/// A correction is two append-only facts: a reversal and, where requested, its
/// replacement. Another correction can put the journal back, so an agent token
/// may submit this operation. The route still requires the owner's answer in
/// its request; admitting the call does not let the agent invent one.
///
/// Import-wide retraction has a narrower, evidence-based rule in
/// [`correct_import`]. That rule is not a second scope grade: it proves that
/// the agent declared every covered row and that no later decision depends on
/// those rows.
///
/// The scope test is therefore about whether the append-only correction has a
/// named undo, not about whether a report changes as a consequence.
fn may_correct(principal: &Principal) -> Result<(), AppError> {
    if principal.scope.may_submit() {
        Ok(())
    } else {
        Err(AppError::Invalid {
            field: "scope".to_owned(),
            expected: "permission to submit corrections".to_owned(),
            actual: principal.scope.code().to_owned(),
        })
    }
}

/// Who may ask to retract a whole declared import at all.
///
/// The floor, not the rule. It admits the owner and the agent and refuses a
/// read-only token, exactly as submission does; what an agent may retract is
/// then decided by [`undoes_only_its_own_declaration`] against the journal,
/// because that question cannot be answered from a scope alone.
fn may_retract_an_import(principal: &Principal) -> Result<(), AppError> {
    if principal.scope.may_submit() {
        Ok(())
    } else {
        Err(AppError::Invalid {
            field: "scope".to_owned(),
            expected: "permission to submit operations".to_owned(),
            actual: principal.scope.code().to_owned(),
        })
    }
}

/// The bound on an agent's retraction: it may take back its own declaration and
/// nothing else (`iaam-rond`).
///
/// **The doctrine.** Retracting an import you yourself declared returns the
/// journal to the state before you acted; no decision of the owner's is
/// reversed, because none was made. Retracting anything else is a judgement
/// about his history. The gate is therefore not "which route is this" but "what
/// does this act do to the owner's decisions", and the four conditions below are
/// that sentence made checkable.
///
/// 1. **The declaration named a label.** An unnamed target sweeps every row of
///    an account and channel that named no import — rows from before imports
///    could be named, and from channels that declare no source. That set is not
///    anybody's declaration, so no caller can claim it as its own.
/// 2. **Every event the target covers was submitted under this very credential.**
///    Not "under some agent token": a token is the finest identity there is (see
///    [`PrincipalId`]), and an import both the owner and the agent submitted
///    rows into is one the owner has a stake in. Absent provenance fails the
///    check rather than passing it — a fact recorded before anyone was written
///    down names no declarer, and reading that silence as "mine" would hand
///    every pre-existing import to whoever asked first.
/// 3. **Every event the target covers is still effective.** One already reversed
///    or replaced is one somebody has already ruled on: the transfer pairing
///    that superseded an outgoing leg, a correction the owner made by hand.
///    Sweeping the remainder would be finishing a judgement the agent did not
///    make. An identical retry of this very token's own committed retraction is
///    recognised by its natural-key receipt (ADR 0042 point 4) before this
///    check runs; any row reversed or replaced by another actor still fails it.
/// 4. **Nothing has been reconciled against it.** No effective control
///    assertion outside the target covers the effective date of a target row on
///    an account that row moves, unless the assertion was recorded strictly
///    before that row. If the recorded times are equal or cannot establish that
///    the assertion came first (missing, unparseable, or the fallback epoch),
///    the retraction is refused. An assertion the target itself covers does not
///    block: it is being retracted along with the rows it was about.
///
/// **Why the check is here and not beside the caller.** Every one of these is a
/// predicate over the journal, and it is the same transaction snapshot the
/// reversal is computed from — `load_events_through` has already read it,
/// `event_recorded_at` reads the stamps on the same `StoreTx`, `resolve` has
/// already folded it, and the relation scan below already walks it. A check
/// made in a step before `correct_import` would run against its own read, and
/// between that read and the write the owner can record the very assertion
/// condition 4 exists to protect. One transaction, one decision.
/// Conditions 1–3 of agent import retraction, checked before scanning
/// control assertions or reading `recorded_at` stamps so a missing label,
/// foreign token, or partially superseded import fails without extra reads.
fn check_retraction_declaration(
    principal: &Principal,
    target: ImportTarget,
    covered: &[&Event],
    effective_covered: &[Event],
) -> Result<(), AppError> {
    let Some(import) = target.import() else {
        return Err(AppError::Invalid {
            field: "source.label".to_owned(),
            expected: "the label this import was declared under: without one, the request \
                       reaches every row of the account and channel that named no \
                       import, which is nobody's declaration to take back"
                .to_owned(),
            actual: "absent".to_owned(),
        });
    };

    let declared_by = PrincipalId(principal.token_id);
    let foreign = covered
        .iter()
        .filter(|event| event.provenance.declared_by() != Some(declared_by))
        .count();
    if foreign > 0 {
        return Err(AppError::Invalid {
            field: "source".to_owned(),
            expected: "an import every row of which this token declared".to_owned(),
            actual: format!(
                "import {} holds {foreign} of {} rows submitted under another \
                 credential, or under none recorded",
                import.inner(),
                covered.len()
            ),
        });
    }

    if covered.len() != effective_covered.len() {
        return Err(AppError::Invalid {
            field: "source".to_owned(),
            expected: "an import none of whose rows has been reversed or replaced".to_owned(),
            actual: format!(
                "{} of {} rows are no longer effective",
                covered.len() - effective_covered.len(),
                covered.len()
            ),
        });
    }

    Ok(())
}

struct AssertionOverlap<'a> {
    assertion: &'a Event,
    period: &'a iaam_core::reconciliation::claim::AssertionPeriod,
    rows: Vec<EventId>,
}

/// Find every effective control assertion outside `covered` that overlaps at
/// least one covered row on both account and effective date, computed once and
/// shared between `event_recorded_at` and [`check_no_blocking_assertion`].
fn overlapping_assertions<'a>(
    covered: &[&Event],
    effective: &'a [&Event],
) -> Vec<AssertionOverlap<'a>> {
    let covered_ids: BTreeSet<EventId> = covered.iter().map(|event| event.id).collect();
    let covered_touched: Vec<(&Event, BTreeSet<AccountId>)> = covered
        .iter()
        .map(|event| (*event, touched(event)))
        .collect();
    let mut overlaps = Vec::new();
    for event in effective {
        let EventKind::ControlAssertion { period, .. } = &event.kind else {
            continue;
        };
        if covered_ids.contains(&event.id) {
            continue;
        }
        let rows: Vec<EventId> = covered_touched
            .iter()
            .filter(|(row, accounts)| {
                accounts.contains(&event.account) && period.contains(row.order.date())
            })
            .map(|(row, _)| row.id)
            .collect();
        if !rows.is_empty() {
            overlaps.push(AssertionOverlap {
                assertion: event,
                period,
                rows,
            });
        }
    }
    overlaps
}

/// Condition 4 of agent import retraction over the precomputed overlaps.
fn check_no_blocking_assertion(
    overlaps: &[AssertionOverlap<'_>],
    recorded_at: &BTreeMap<EventId, String>,
) -> Result<(), AppError> {
    for overlap in overlaps {
        let blocks = overlap
            .rows
            .iter()
            .any(|row_id| !recorded_strictly_before(recorded_at, overlap.assertion.id, *row_id));
        if blocks {
            return Err(AppError::Invalid {
                field: "source".to_owned(),
                expected: "an import nothing has been reconciled against".to_owned(),
                actual: format!(
                    "control assertion {} covers {}..={} on an account these rows moved",
                    overlap.assertion.id.inner(),
                    overlap.period.from,
                    overlap.period.to
                ),
            });
        }
    }
    Ok(())
}

fn usable_recorded_at(
    recorded_at: &BTreeMap<EventId, String>,
    id: EventId,
) -> Option<OffsetDateTime> {
    let raw = recorded_at.get(&id)?;
    let parsed = OffsetDateTime::parse(raw, &Rfc3339).ok()?;
    (parsed != OffsetDateTime::UNIX_EPOCH).then_some(parsed)
}

fn recorded_strictly_before(
    recorded_at: &BTreeMap<EventId, String>,
    assertion: EventId,
    row: EventId,
) -> bool {
    match (
        usable_recorded_at(recorded_at, assertion),
        usable_recorded_at(recorded_at, row),
    ) {
        (Some(assertion_at), Some(row_at)) => assertion_at < row_at,
        _ => false,
    }
}

/// Every account an event moves, not only the one it is filed under.
///
/// A cash transfer is filed against one account and moves two, so an assertion
/// about the far side is reconciled against this row just as much. Widening the
/// set can only refuse more retractions, which is the direction a bound whose
/// evidence is incomplete should err in.
fn touched(event: &Event) -> BTreeSet<AccountId> {
    std::iter::once(event.account)
        .chain(event.legs.iter().map(|leg| leg.account))
        .collect()
}

/// A correction is stated, never implied.
///
/// Custody repair already demands an acknowledgement before retracting facts a
/// later synchronisation may not restore; the same is true of every correction,
/// and more besides: the retracted fact stops counting in reports the owner has
/// already read.
fn acknowledged(acknowledge_retraction: bool) -> Result<(), AppError> {
    if acknowledge_retraction {
        Ok(())
    } else {
        Err(AppError::Invalid {
            field: "acknowledge_retraction".to_owned(),
            expected: "true: a retracted fact stops counting in every report, and \
                       re-submitting the same rows does not bring it back"
                .to_owned(),
            actual: "false".to_owned(),
        })
    }
}

/// Ask `resolve` whether the journal survives these candidates, then hand them
/// back for writing.
///
/// The journal is consumed rather than cloned: a correction of a large import
/// would otherwise copy every event the owner has in order to check a handful
/// of new ones.
fn checked_against_resolve(
    journal: Vec<Event>,
    candidates: Vec<Event>,
) -> Result<Vec<Event>, AppError> {
    let candidate_ids: Vec<EventId> = candidates.iter().map(|event| event.id).collect();
    let boundary = journal.len();
    let mut prospective = journal;
    prospective.extend(candidates);
    if let Err(error) = resolve(&prospective) {
        return Err(correction_refusal(&error, &candidate_ids));
    }
    let candidates = prospective.split_off(boundary);
    refuse_occupied_keys(&prospective, &candidates)?;
    Ok(candidates)
}

/// Name the correction `resolve` refused, or report a journal that did not
/// resolve before this request touched it.
///
/// The distinction is the whole point of this function. A request that would
/// break the journal is the caller's to fix and names the field they sent; a
/// journal that does not resolve on its own is our defect, carries no field
/// anyone could correct, and must not be reported as a bad request.
fn correction_refusal(error: &CorrectionError, candidates: &[EventId]) -> AppError {
    let (blamed, expected) = match error {
        CorrectionError::DanglingTarget { correction, target } => (
            Some((*correction, *target)),
            "an identifier of an event already in this owner's journal",
        ),
        CorrectionError::ConflictingReplacements {
            target,
            first,
            second,
        } => {
            let blamed = [*first, *second]
                .into_iter()
                .find(|id| candidates.contains(id));
            (
                blamed.map(|correction| (correction, *target)),
                "an event no other replacement already supersedes",
            )
        }
        // Two events with one identifier cannot come from a request: every
        // candidate is minted here with a fresh identifier.
        CorrectionError::DuplicateEvent { .. } => (None, ""),
    };

    let Some((correction, target)) = blamed else {
        return AppError::Correction(error.clone());
    };
    let Some(index) = candidates.iter().position(|id| *id == correction) else {
        return AppError::Correction(error.clone());
    };
    AppError::Invalid {
        field: format!("corrections[{index}].target"),
        expected: expected.to_owned(),
        actual: target.inner().to_string(),
    }
}

/// Refuse a correction whose idempotency key is already occupied.
///
/// Keys identify submissions forever, including facts that no longer count.
/// A key held by an unrelated live event is still the old conflict. A key held
/// by an event that a reversal or replacement removed from the effective
/// journal needs a different answer: it is occupied, but the event named by
/// the duplicate is not still standing, and the caller must state the
/// replacement correction explicitly.
fn refuse_occupied_keys(journal: &[Event], candidates: &[Event]) -> Result<(), AppError> {
    let occupied: BTreeMap<&str, &Event> = journal
        .iter()
        .filter_map(|event| Some((event.idempotency_key.as_deref()?, event)))
        .collect();
    let mut removals: Option<RemovalIndex> = None;
    for candidate in candidates {
        let Some(key) = candidate.idempotency_key.as_deref() else {
            continue;
        };
        let Some(existing) = occupied.get(key) else {
            continue;
        };
        let removals = removals.get_or_insert_with(|| RemovalIndex::from_journal(journal));
        if let Some(disposition) = removals.disposition(existing.id) {
            return Err(occupied_key_refusal(key, existing, disposition));
        }
        if existing.relation != candidate.relation {
            return Err(AppError::Conflict {
                what: format!(
                    "correction idempotency key {key} is held by event {:?}, which is not this correction",
                    existing.id
                ),
            });
        }
    }
    Ok(())
}

/// The refusal for a key held by a fact a correction removed.
///
/// One refusal, written once, because both paths reach it: the write path
/// (`refuse_occupied_keys`) and the retry path
/// ([`recorded_corrections`]), and a retry whose key's fact was later
/// withdrawn or superseded must get the same answer and the same remedy as the
/// first attempt would get today.
fn occupied_key_refusal(key: &str, existing: &Event, disposition: &str) -> AppError {
    AppError::Conflict {
        what: format!(
            "correction idempotency key {key} is held by event {:?}, which was {disposition}; \
             submit POST /v1/corrections with a new idempotency key and a replacement \
             correction operation (relation: replacement, target: {:?}) to record the \
             corrected value",
            existing.id, existing.id
        ),
    }
}

/// Single-pass index of events that a later reversal or replacement removed
/// from the journal's effective set.
struct RemovalIndex {
    withdrawn: BTreeSet<EventId>,
    superseded: BTreeSet<EventId>,
}

impl RemovalIndex {
    fn from_journal(journal: &[Event]) -> Self {
        let mut withdrawn = BTreeSet::new();
        let mut superseded = BTreeSet::new();
        for event in journal {
            match event.relation {
                Relation::Reversal { target } => {
                    withdrawn.insert(target);
                }
                Relation::Replacement { target } => {
                    superseded.insert(target);
                }
                Relation::None => {}
            }
        }
        Self {
            withdrawn,
            superseded,
        }
    }

    fn disposition(&self, event: EventId) -> Option<&'static str> {
        match (
            self.withdrawn.contains(&event),
            self.superseded.contains(&event),
        ) {
            (true, true) => Some("withdrawn and superseded"),
            (true, false) => Some("withdrawn"),
            (false, true) => Some("superseded"),
            (false, false) => None,
        }
    }

    fn is_removed(&self, event: EventId) -> bool {
        self.withdrawn.contains(&event) || self.superseded.contains(&event)
    }
}

/// Build the append-only facts one correction writes.
fn candidate_for(
    principal: &Principal,
    by_id: &BTreeMap<EventId, &Event>,
    index: usize,
    correction: &CorrectionRequest,
) -> Result<Vec<Event>, AppError> {
    match correction {
        CorrectionRequest::Reversal { target } => {
            let original = by_id
                .get(target)
                .ok_or_else(|| unknown_target(index, *target))?;
            if matches!(original.relation, Relation::Reversal { .. }) {
                return Err(AppError::Invalid {
                    field: format!("corrections[{index}].target"),
                    expected: "an event carrying a fact: a reversal is never part of the \
                               effective set, so reversing one changes nothing"
                        .to_owned(),
                    actual: target.inner().to_string(),
                });
            }
            Ok(vec![reversal_for(
                original,
                PrincipalId(principal.token_id),
            )])
        }
        CorrectionRequest::Replacement { target, operation } => {
            let original = by_id
                .get(target)
                .ok_or_else(|| unknown_target(index, *target))?;
            Ok(vec![replacement_for(
                principal, *target, operation, index, original,
            )?])
        }
        CorrectionRequest::Reclassification {
            target,
            classification,
        } => {
            let original = by_id
                .get(target)
                .ok_or_else(|| unknown_target(index, *target))?;
            if matches!(original.relation, Relation::Reversal { .. }) {
                return Err(AppError::Invalid {
                    field: format!("corrections[{index}].target"),
                    expected: "an event carrying a fact: a reversal is never part of the \
                               effective set, so it cannot be reclassified"
                        .to_owned(),
                    actual: target.inner().to_string(),
                });
            }
            let mut candidates = vec![reversal_for(original, PrincipalId(principal.token_id))];
            candidates.push(reclassification_for(
                principal.owner,
                original,
                *classification,
                Some(PrincipalId(principal.token_id)),
                index,
            )?);
            Ok(candidates)
        }
    }
}

fn replacement_for(
    principal: &Principal,
    target: EventId,
    operation: &SubmittedOperation,
    index: usize,
    _original: &Event,
) -> Result<Event, AppError> {
    let source = SourceId::declared(principal.owner, operation.account, CORRECTION_CHANNEL);
    let normalized = normalize(
        operation,
        &NormalizationContext {
            owner: principal.owner,
            source,
            // A replacement is written by this code, exactly as the
            // reversal beside it is, and [`CORRECTION_PARSER_VERSION`]
            // already says it is stamped on *every* correction fact.
            parser_version: ParserVersion(CORRECTION_PARSER_VERSION.to_owned()),
        },
    )
    .map_err(|rejection| AppError::Invalid {
        field: format!("corrections[{index}].operation.{}", rejection.field),
        expected: rejection.expected,
        actual: rejection.actual,
    })?;
    let mut event = normalized.event;
    event.provenance = event
        .provenance
        .with_declared_by(PrincipalId(principal.token_id));
    event.relation = Relation::Replacement { target };
    Ok(event)
}

/// Build the replacement fact for a reclassification.
///
/// The target event is read back into the observation shape and resolved through
/// the same classifier seam used by intake. In particular, an incoming row
/// becomes an operation filed on the sending account when the classification
/// names the far side.
fn reclassification_for(
    owner: iaam_core::ids::OwnerId,
    original: &Event,
    classification: Classification,
    declared_by: Option<PrincipalId>,
    index: usize,
) -> Result<Event, AppError> {
    let observed = observed_for(original, index)?;
    let mut operation = observed
        .resolve(classification, observed.movement())
        .map_err(|rejection| AppError::Invalid {
            field: format!("corrections[{index}].classified_as.{}", rejection.field),
            expected: rejection.expected,
            actual: rejection.actual,
        })?;
    operation.idempotency_key = Some(format!(
        "correction/reclassification/{}",
        original.id.inner()
    ));
    let source = SourceId::declared(owner, operation.account, CORRECTION_CHANNEL);
    let normalized = normalize(
        &operation,
        &NormalizationContext {
            owner,
            source,
            parser_version: ParserVersion(CORRECTION_PARSER_VERSION.to_owned()),
        },
    )
    .map_err(|rejection| AppError::Invalid {
        field: format!("corrections[{index}].classified_as.{}", rejection.field),
        expected: rejection.expected,
        actual: rejection.actual,
    })?;
    let mut event = normalized.event;
    if let Some(declared_by) = declared_by {
        event.provenance = event.provenance.with_declared_by(declared_by);
    }
    event.relation = Relation::Replacement {
        target: original.id,
    };
    Ok(event)
}

/// Build the two facts a recomputation plan would append, without a caller
/// principal. The plan needs their shape and balances, not an attribution.
pub(crate) fn reclassification_candidates_for_plan(
    owner: iaam_core::ids::OwnerId,
    original: &Event,
    classification: Classification,
    index: usize,
) -> Result<Vec<Event>, AppError> {
    Ok(vec![
        reversal_for_with(original, None),
        reclassification_for(owner, original, classification, None, index)?,
    ])
}

/// Preview a complete recomputation plan in one fold.
pub(crate) fn preview_for_reclassification_batch(
    effective: &[&Event],
    targets: &[&Event],
    candidates: &[Event],
) -> Result<ImportCorrectionPreview, AppError> {
    let facts: Vec<&Event> = candidates.iter().collect();
    preview_with(effective, targets, &facts, &facts)
}

fn observed_for(original: &Event, index: usize) -> Result<ObservedRow, AppError> {
    let subject =
        crate::scenarios::classification::subject(original).ok_or_else(|| AppError::Invalid {
            field: format!("corrections[{index}].target"),
            expected: "a cash statement fact that can be reclassified".to_owned(),
            actual: format!("{:?}", original.kind),
        })?;
    let direction = match subject.movement {
        Some(Movement::In) => ObservedDirection::In,
        Some(Movement::Out) => ObservedDirection::Out,
        None => ObservedDirection::Unknown,
    };
    let counterparty = match subject.counterparty {
        iaam_ingest::classification::Counterparty::Named(name) => ObservedCounterparty::Named(name),
        iaam_ingest::classification::Counterparty::OwnAccount(account) => {
            ObservedCounterparty::Named(account.inner().to_string())
        }
        iaam_ingest::classification::Counterparty::Unknown => ObservedCounterparty::Unknown,
    };
    let far_side = subject.far_side;
    let cash = original
        .legs
        .iter()
        .find_map(|leg| leg.cash_effect())
        .or(match &original.kind {
            EventKind::UnresolvedOwnAccountMovement { amount } => Some(*amount),
            _ => None,
        })
        .ok_or_else(|| AppError::Invalid {
            field: format!("corrections[{index}].target"),
            expected: "a cash statement fact with a cash leg".to_owned(),
            actual: "no cash leg".to_owned(),
        })?;
    Ok(ObservedRow {
        account: original.account,
        direction,
        amount_minor: cash.amount().raw(),
        currency: cash.currency(),
        counterparty,
        far_side,
        source_kind: original.provenance.source_kind().map(str::to_owned),
        source_category: original.provenance.source_category().map(str::to_owned),
        owner_category: original.provenance.owner_category().map(str::to_owned),
        source_code: original.provenance.source_code().map(str::to_owned),
        description: original.provenance.description().map(str::to_owned),
        dates: OperationDates {
            trade: original.dates.trade.map(|date| date.inner()),
            settled: original.dates.settled.map(|date| date.inner()),
            cash_posted: original.dates.cash_posted.map(|date| date.inner()),
            paid: original.dates.paid.map(|date| date.inner()),
        },
        source_time: original.order.source_time(),
        identity: RowIdentity {
            document: None,
            row: original.provenance.source_operation_id().map(str::to_owned),
            idempotency_key: None,
        },
    })
}

fn unknown_target(index: usize, target: EventId) -> AppError {
    AppError::Invalid {
        field: format!("corrections[{index}].target"),
        expected: "an identifier of an event in this owner's journal".to_owned(),
        actual: target.inner().to_string(),
    }
}

/// The reversal fact for one event.
///
/// Kind and legs are copied because the event must pass structural validation
/// before it is written, and a reversal that carried no legs would be a
/// malformed event in an append-only journal. They never post: `resolve` drops
/// every reversal from the effective set.
fn reversal_for(original: &Event, declared_by: PrincipalId) -> Event {
    reversal_for_with(original, Some(declared_by))
}

fn reversal_for_with(original: &Event, declared_by: Option<PrincipalId>) -> Event {
    let idempotency_key = format!("correction/reversal/{}", original.id.inner());
    let raw_hash = hash_of(&idempotency_key);
    // Sequence zero: the store assigns the real one within the day in the
    // same transaction as the insert (§4.8).
    let order = original.order.source_time().map_or_else(
        || EffectiveOrder::new(original.order.date(), 0),
        |source_time| EffectiveOrder::with_source_time(original.order.date(), source_time, 0),
    );

    let mut provenance = Provenance::new(
        SourceId::declared(original.owner, original.account, CORRECTION_CHANNEL),
        raw_hash,
        ParserVersion(CORRECTION_PARSER_VERSION.to_owned()),
    );
    if let Some(declared_by) = declared_by {
        provenance = provenance.with_declared_by(declared_by);
    }
    Event {
        id: EventId::new_random(),
        owner: original.owner,
        account: original.account,
        kind: original.kind.clone(),
        dates: original.dates,
        order,
        legs: original.legs.clone(),
        provenance,
        relation: Relation::Reversal {
            target: original.id,
        },
        confidence: original.confidence,
        idempotency_key: Some(idempotency_key),
    }
}

fn hash_of(key: &str) -> RawHash {
    let digest = Sha256::digest(key.as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    RawHash::parse(&hex)
        .unwrap_or_else(|| unreachable!("SHA-256 output is always a valid raw hash"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use iaam_core::dates::{CashPostedDate, EventDates};
    use iaam_core::event::Confidence;
    use iaam_core::event::kind::EventKind;
    use iaam_core::event::leg::Leg;
    use iaam_core::event::provenance::RuleSettlement;
    use iaam_core::ids::{AccountId, ClassificationRuleId, OwnerId};
    use iaam_core::money::{CurrencyCode, Money, PostedMinor};
    use time::macros::date;

    use crate::ports::Scope;

    fn owner() -> OwnerId {
        OwnerId(uuid::Uuid::from_u128(1))
    }

    fn account() -> AccountId {
        AccountId(uuid::Uuid::from_u128(2))
    }

    fn deposit(id: u128, source: SourceId) -> Event {
        let amount = Money::new(PostedMinor::new(1_000), CurrencyCode::Rub);
        Event {
            id: EventId(uuid::Uuid::from_u128(id)),
            owner: owner(),
            account: account(),
            kind: EventKind::CashIn { amount },
            dates: EventDates::for_cash(CashPostedDate(date!(2026 - 03 - 01))),
            order: EffectiveOrder::new(date!(2026 - 03 - 01), 1),
            legs: vec![Leg::cash(account(), amount)],
            provenance: Provenance::new(
                source,
                RawHash::parse(&"a".repeat(64)).expect("hash"),
                ParserVersion("test".to_owned()),
            ),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: None,
        }
    }

    /// A transfer is filed against one account and moves two, and an assertion
    /// about the far side is reconciled against the row just as much.
    ///
    /// Asserted at the helper rather than through the API because the API cannot
    /// reach it: the far account of a transfer is not what the request names, so
    /// a bound reading only `event.account` would pass every end-to-end test and
    /// still let an agent retract rows a reconciled balance was computed from.
    #[test]
    fn the_accounts_an_event_touches_include_the_far_side_of_a_transfer() {
        let far = AccountId(uuid::Uuid::from_u128(3));
        let amount = Money::new(PostedMinor::new(1_000), CurrencyCode::Rub);
        let mut event = deposit(9, SourceId::new_random());
        event.legs = vec![Leg::cash(account(), amount), Leg::cash(far, amount)];

        let touched = touched(&event);

        assert!(
            touched.contains(&account()),
            "the account it is filed under"
        );
        assert!(touched.contains(&far), "and the one its other leg moves");
    }

    #[test]
    fn import_preview_reports_dates_accounts_and_before_after_cash() {
        let source = SourceId::new_random();
        let original = deposit(1, source);
        let later = deposit(2, source);
        let preview = preview_for(&[&original, &later], std::slice::from_ref(&original))
            .expect("preview should fold the effective journal");

        assert_eq!(preview.from, Some(date!(2026 - 03 - 01)));
        assert_eq!(preview.to, Some(date!(2026 - 03 - 01)));
        assert_eq!(preview.accounts.len(), 1);
        assert_eq!(preview.accounts[0].account, account());
        assert_eq!(preview.accounts[0].facts, 1);
        assert_eq!(
            preview.accounts[0].figures[0].before,
            Money::new(PostedMinor::new(2_000), CurrencyCode::Rub)
        );
        assert_eq!(
            preview.accounts[0].figures[0].after,
            Money::new(PostedMinor::new(1_000), CurrencyCode::Rub)
        );
    }

    #[test]
    fn a_reversal_keeps_the_facts_of_its_target_and_names_this_build() {
        let original = deposit(1, SourceId::new_random());
        let declared_by = PrincipalId(uuid::Uuid::from_u128(4));
        let reversal = reversal_for(&original, declared_by);

        assert_eq!(
            reversal.relation,
            Relation::Reversal {
                target: original.id
            }
        );
        assert_ne!(reversal.id, original.id, "a new fact, not the old one");
        assert_eq!(reversal.kind, original.kind);
        assert_eq!(reversal.legs, original.legs);
        assert_eq!(reversal.account, original.account);
        assert_eq!(
            reversal.provenance.parser_version(),
            &ParserVersion(CORRECTION_PARSER_VERSION.to_owned())
        );
        assert_eq!(reversal.provenance.declared_by(), Some(declared_by));
        assert_eq!(
            reversal.provenance.source(),
            SourceId::declared(owner(), account(), CORRECTION_CHANNEL),
            "the correction arrived through the correction channel, not the import"
        );
        assert_eq!(
            reversal.idempotency_key.as_deref(),
            Some(format!("correction/reversal/{}", original.id.inner()).as_str())
        );
        assert!(
            reversal.validate_structure().is_ok(),
            "a reversal must be writable into an append-only journal"
        );
    }

    #[test]
    fn a_replacement_names_the_correction_that_wrote_it_and_not_the_import() {
        // Both halves of one channel must name the same writer.
        // [`CORRECTION_PARSER_VERSION`] says it is stamped on *every*
        // correction fact, and it was not: the replacement went through
        // `normalize`, which stamped `ingest/manual/1` from a constant of its
        // own, so a reversal and the replacement beside it disagreed about what
        // had written them (`iaam-h69n`).
        let original = deposit(1, SourceId::new_random());
        let principal = Principal {
            token_id: uuid::Uuid::from_u128(4),
            owner: owner(),
            scope: Scope::Owner,
        };
        let by_id = BTreeMap::from([(original.id, &original)]);
        let replacement = CorrectionRequest::Replacement {
            target: original.id,
            operation: Box::new(SubmittedOperation {
                account: account(),
                kind: iaam_ingest::operation::OperationKind::Deposit {
                    amount_minor: 2_000,
                    currency: CurrencyCode::Rub,
                },
                dates: iaam_ingest::operation::OperationDates {
                    cash_posted: Some(date!(2026 - 03 - 01)),
                    ..iaam_ingest::operation::OperationDates::default()
                },
                source_time: None,
                idempotency_key: None,
                source_operation_id: None,
                source_position_id: None,
                source_category: None,
                owner_category: None,
                source_code: None,
                source_kind: None,
                description: None,
                counterparty: None,
            }),
        };

        let event = candidate_for(&principal, &by_id, 0, &replacement)
            .expect("a valid replacement")
            .into_iter()
            .next()
            .expect("replacement candidate");

        assert_eq!(
            event.provenance.parser_version(),
            &ParserVersion(CORRECTION_PARSER_VERSION.to_owned()),
            "a replacement is written by this code, exactly as the reversal beside it is"
        );
        assert_eq!(
            event.provenance.parser_version(),
            reversal_for(&original, PrincipalId(uuid::Uuid::from_u128(4)))
                .provenance
                .parser_version(),
            "one channel, one writer: the two halves must not disagree"
        );
        assert_eq!(
            event.provenance.source(),
            SourceId::declared(owner(), account(), CORRECTION_CHANNEL)
        );
        assert_eq!(
            event.provenance.declared_by(),
            Some(PrincipalId(principal.token_id))
        );
    }

    /// A row settled the way `settlement` says, for tests that need a state
    /// [`filed_by_rule`] does not build.
    fn settled_by(id: u128, settlement: RuleSettlement) -> Event {
        let mut event = deposit(id, SourceId::new_random());
        event.provenance = event.provenance.clone().with_rule_settlement(settlement);
        event
    }

    /// A row one of the owner's standing rules filed, at that version of it.
    fn filed_by_rule(id: u128, rule: ClassificationRuleId, version: u32) -> Event {
        settled_by(id, RuleSettlement::Rule { rule, version })
    }

    #[test]
    fn reclassifying_a_received_row_files_the_transfer_on_the_sender() {
        let sender = AccountId(uuid::Uuid::from_u128(3));
        let amount = Money::new(PostedMinor::new(1_000), CurrencyCode::Rub);
        let received = deposit(7, SourceId::new_random());

        let replacement = reclassification_for(
            owner(),
            &received,
            Classification::InternalTransfer { to: sender },
            None,
            0,
        )
        .expect("a received row has a direction for a transfer");

        assert_eq!(replacement.account, sender);
        match replacement.kind {
            EventKind::CashTransfer {
                from,
                to,
                amount: moved,
                ..
            } => {
                assert_eq!(from, sender);
                assert_eq!(to, account());
                assert_eq!(moved, amount);
            }
            other => panic!("expected a transfer replacement, got {other:?}"),
        }
        assert!(
            replacement.legs.iter().any(|leg| leg.account == sender
                // Stated, not derived: the architecture guard refuses monetary
                // arithmetic in this crate, tests included, and a test that
                // computes its own expectation would agree with the code by
                // sharing its mistake.
                && leg.money == Some(Money::new(PostedMinor::new(-1_000), CurrencyCode::Rub))),
            "the sender leg is an outflow"
        );
        assert!(
            replacement
                .legs
                .iter()
                .any(|leg| leg.account == account() && leg.money == Some(amount)),
            "the receiving leg remains an inflow"
        );
    }

    #[test]
    fn reclassifying_a_directionless_own_account_row_preserves_its_unresolved_amount() {
        let amount = Money::new(PostedMinor::new(1_000), CurrencyCode::Rub);
        let mut unresolved = deposit(8, SourceId::new_random());
        unresolved.kind = EventKind::UnresolvedOwnAccountMovement { amount };
        unresolved.legs.clear();

        let replacement = reclassification_for(
            owner(),
            &unresolved,
            Classification::OwnAccountMovement,
            None,
            0,
        )
        .expect("the unresolved own-account amount is enough for this classification");

        assert_eq!(replacement.account, account());
        assert_eq!(
            replacement.kind,
            EventKind::UnresolvedOwnAccountMovement { amount }
        );
        assert!(replacement.legs.is_empty());
    }

    #[test]
    fn reclassification_preview_includes_both_written_facts_and_the_far_account() {
        let sender = AccountId(uuid::Uuid::from_u128(3));
        let received = deposit(9, SourceId::new_random());
        let replacement = reclassification_for(
            owner(),
            &received,
            Classification::InternalTransfer { to: sender },
            None,
            0,
        )
        .expect("the transfer replacement");
        let candidates = vec![reversal_for_with(&received, None), replacement];
        let effective = vec![&received];
        let targets = vec![&received];

        let preview = preview_for_reclassification_batch(&effective, &targets, &candidates)
            .expect("the plan preview");

        let receiver = preview
            .accounts
            .iter()
            .find(|entry| entry.account == account())
            .expect("the receiving account");
        let sender_side = preview
            .accounts
            .iter()
            .find(|entry| entry.account == sender)
            .expect("the sending account");
        assert_eq!(receiver.facts, 2, "reversal and replacement touch receiver");
        assert_eq!(
            sender_side.facts, 1,
            "replacement adds the sender-side fact"
        );
        assert_eq!(
            sender_side.figures[0].after,
            Money::new(PostedMinor::new(-1_000), CurrencyCode::Rub)
        );
    }
    /// The owner's own case: a rule filed a group and one row of it is wrong.
    ///
    /// Correcting that row does nothing to the rule, so the answer names the
    /// rule and how much of his journal it still decides — which is what
    /// retiring or rewriting it would leave exactly as it is.
    #[test]
    fn a_corrected_row_a_rule_filed_names_the_rule_and_what_it_still_files() {
        let rule = ClassificationRuleId(uuid::Uuid::from_u128(11));
        let corrected = filed_by_rule(1, rule, 3);
        let sibling = filed_by_rule(2, rule, 3);
        let unrelated = deposit(3, SourceId::new_random());
        let journal = vec![corrected.clone(), sibling, unrelated];
        let effective = resolve(&journal).expect("a journal that resolves");

        let standing = standing_rule_for(&corrected, &effective, &BTreeSet::from([corrected.id]))
            .expect("the rule that filed the row is still standing");

        assert_eq!(standing.rule, rule);
        assert_eq!(standing.version, 3, "the version that filed this row");
        assert_eq!(
            standing.still_filed, 1,
            "the sibling, and not the row being corrected nor the row no rule filed"
        );
    }

    /// His own case, and the one the previous wave left uncovered: the row he
    /// answered is part of the group, so correcting it must name the standing
    /// decision exactly as correcting a row the rule filed later does.
    #[test]
    fn a_corrected_row_his_answer_minted_a_rule_from_names_that_rule() {
        let rule = ClassificationRuleId(uuid::Uuid::from_u128(11));
        let corrected = settled_by(1, RuleSettlement::AnsweredMintingRule { rule, version: 1 });
        let filed_later = filed_by_rule(2, rule, 1);
        let journal = vec![corrected.clone(), filed_later];
        let effective = resolve(&journal).expect("a journal that resolves");

        let standing = standing_rule_for(&corrected, &effective, &BTreeSet::from([corrected.id]))
            .expect("the rule his answer minted is still standing");

        assert_eq!(standing.rule, rule);
        assert_eq!(standing.still_filed, 1, "the row the rule filed afterwards");
    }

    /// A reading ran and none of his rules matched: he settled the row himself,
    /// his directory recognised the far side, or the caller stated it outright.
    ///
    /// There is no standing decision behind the row, so there is nothing to say
    /// about one, and the answer says nothing.
    #[test]
    fn a_corrected_row_no_rule_settled_says_nothing_about_a_rule() {
        let mut corrected = deposit(1, SourceId::new_random());
        corrected.provenance = corrected
            .provenance
            .clone()
            .with_rule_settlement(RuleSettlement::NoRule);
        let journal = vec![corrected.clone()];
        let effective = resolve(&journal).expect("a journal that resolves");

        assert!(
            standing_rule_for(&corrected, &effective, &BTreeSet::from([corrected.id])).is_none(),
            "no rule stands behind this row, so the correction names none"
        );
    }

    /// The state every fact written before the recording existed is in.
    ///
    /// Absence is «nothing was recorded», never «no rule of mine filed this».
    /// A rule may well have filed the row; nobody wrote down that it did. An
    /// answer that turned the silence into the sentence for `no_rule` would tell
    /// him he had decided by hand a row one of his rules decided for him.
    #[test]
    fn a_corrected_row_from_before_the_recording_existed_says_nothing_about_a_rule() {
        let corrected = deposit(1, SourceId::new_random());
        assert!(
            corrected.provenance.rule_settlement().is_none(),
            "the state under test is the fact that records nothing at all"
        );
        let journal = vec![corrected.clone()];
        let effective = resolve(&journal).expect("a journal that resolves");

        assert!(
            standing_rule_for(&corrected, &effective, &BTreeSet::from([corrected.id])).is_none(),
            "nothing was recorded, so nothing is claimed either way"
        );
    }

    /// What the rule still files is what it files **after** this request lands.
    ///
    /// A row this batch is also correcting is one he has just dealt with, and a
    /// row somebody already retracted stopped counting before he asked. Counting
    /// either would overstate what retiring the rule would leave behind, which
    /// is the one number this notice exists to give him.
    #[test]
    fn what_a_rule_still_files_excludes_this_request_and_what_is_already_retracted() {
        let rule = ClassificationRuleId(uuid::Uuid::from_u128(11));
        let corrected = filed_by_rule(1, rule, 3);
        let also_corrected = filed_by_rule(2, rule, 3);
        let already_reversed = filed_by_rule(3, rule, 3);
        let reversal = reversal_for(&already_reversed, PrincipalId(uuid::Uuid::from_u128(4)));
        let untouched = filed_by_rule(4, rule, 3);
        let journal = vec![
            corrected.clone(),
            also_corrected.clone(),
            already_reversed,
            reversal,
            untouched,
        ];
        let effective = resolve(&journal).expect("a journal that resolves");

        let standing = standing_rule_for(
            &corrected,
            &effective,
            &BTreeSet::from([corrected.id, also_corrected.id]),
        )
        .expect("the rule is still standing");

        assert_eq!(
            standing.still_filed, 1,
            "only the row this request leaves alone and nothing has retracted"
        );
    }

    #[test]
    fn reversing_the_same_event_twice_produces_the_same_key() {
        let original = deposit(1, SourceId::new_random());
        assert_eq!(
            reversal_for(&original, PrincipalId(uuid::Uuid::from_u128(4))).idempotency_key,
            reversal_for(&original, PrincipalId(uuid::Uuid::from_u128(4))).idempotency_key,
            "a repeat correction must deduplicate rather than write a second fact"
        );
    }

    #[test]
    fn resolve_refuses_a_dangling_target_and_the_refusal_names_the_correction() {
        let missing = EventId(uuid::Uuid::from_u128(99));
        let mut orphan = deposit(1, SourceId::new_random());
        orphan.id = EventId(uuid::Uuid::from_u128(7));
        orphan.relation = Relation::Reversal { target: missing };

        let error = checked_against_resolve(Vec::new(), vec![orphan.clone()])
            .expect_err("a target that does not exist cannot be written");
        let AppError::Invalid {
            field,
            actual,
            expected,
        } = error
        else {
            panic!("a bad request, not a broken journal");
        };
        assert_eq!(field, "corrections[0].target");
        assert_eq!(actual, missing.inner().to_string());
        assert!(expected.contains("journal"), "{expected}");
    }

    #[test]
    fn a_journal_that_did_not_resolve_before_the_request_is_not_the_callers_fault() {
        // The dangling reversal is already in the journal; the request adds a
        // correction that is itself sound. Blaming the caller's field would send
        // them to fix an identifier they never sent.
        let mut broken = deposit(1, SourceId::new_random());
        broken.relation = Relation::Reversal {
            target: EventId(uuid::Uuid::from_u128(99)),
        };
        let sound = deposit(2, SourceId::new_random());
        let candidate = reversal_for(&sound, PrincipalId(uuid::Uuid::from_u128(4)));

        let error = checked_against_resolve(vec![broken, sound], vec![candidate])
            .expect_err("the journal does not resolve");
        assert!(
            matches!(error, AppError::Correction(_)),
            "expected a broken journal, got {error:?}"
        );
    }

    #[test]
    fn a_second_replacement_of_one_event_names_the_correction_that_conflicts() {
        let source = SourceId::new_random();
        let original = deposit(1, source);
        let mut first = deposit(2, source);
        first.relation = Relation::Replacement {
            target: original.id,
        };
        let mut second = deposit(3, source);
        second.relation = Relation::Replacement {
            target: original.id,
        };

        let error = checked_against_resolve(vec![original.clone(), first], vec![second])
            .expect_err("one event cannot be replaced twice");
        let AppError::Invalid { field, actual, .. } = error else {
            panic!("a bad request, not a broken journal");
        };
        assert_eq!(field, "corrections[0].target");
        assert_eq!(actual, original.id.inner().to_string());
    }

    #[test]
    fn a_correction_key_held_by_an_unrelated_event_is_a_conflict() {
        let original = deposit(1, SourceId::new_random());
        let candidate = reversal_for(&original, PrincipalId(uuid::Uuid::from_u128(4)));
        let mut squatter = deposit(2, SourceId::new_random());
        squatter.idempotency_key = candidate.idempotency_key.clone();

        let error = checked_against_resolve(vec![original, squatter], vec![candidate])
            .expect_err("the key is held by an ordinary operation");
        let AppError::Conflict { what } = error else {
            panic!("expected a conflict, got {error:?}");
        };
        assert!(what.contains("not this correction"), "{what}");
        assert!(!what.contains("withdrawn"), "{what}");
        assert!(!what.contains("superseded"), "{what}");
    }

    #[test]
    fn a_correction_key_held_by_a_withdrawn_event_requires_a_replacement() {
        let source = SourceId::new_random();
        let mut original = deposit(1, source);
        original.idempotency_key = Some("corrected-value".to_owned());
        let reversal = reversal_for(&original, PrincipalId(uuid::Uuid::from_u128(4)));

        let mut candidate = deposit(2, source);
        candidate.relation = Relation::Replacement {
            target: original.id,
        };
        candidate.idempotency_key = original.idempotency_key.clone();

        let error = checked_against_resolve(vec![original.clone(), reversal], vec![candidate])
            .expect_err("an occupied key from a withdrawn event is not reusable");
        let AppError::Conflict { what } = error else {
            panic!("expected a conflict, got {error:?}");
        };
        assert!(what.contains("withdrawn"), "{what}");
        assert!(what.contains("POST /v1/corrections"), "{what}");
        assert!(what.contains("relation: replacement"), "{what}");
        assert!(what.contains("replacement correction operation"), "{what}");
        assert!(what.contains("new idempotency key"), "{what}");
        assert!(what.contains(&original.id.inner().to_string()), "{what}");
        assert!(!what.contains("duplicate"), "{what}");
    }

    #[test]
    fn a_correction_key_held_by_a_superseded_event_requires_a_replacement() {
        let source = SourceId::new_random();
        let original = deposit(1, source);
        let mut superseded = deposit(2, source);
        superseded.idempotency_key = Some("superseded-value".to_owned());
        superseded.relation = Relation::Replacement {
            target: original.id,
        };
        let mut current = deposit(3, source);
        current.relation = Relation::Replacement {
            target: superseded.id,
        };

        let mut candidate = deposit(4, source);
        candidate.relation = Relation::Reversal {
            target: superseded.id,
        };
        candidate.idempotency_key = superseded.idempotency_key.clone();

        let error =
            checked_against_resolve(vec![original, superseded.clone(), current], vec![candidate])
                .expect_err("a key held by a superseded event is not reusable");
        let AppError::Conflict { what } = error else {
            panic!("expected a conflict, got {error:?}");
        };
        assert!(what.contains("superseded"), "{what}");
        assert!(what.contains("POST /v1/corrections"), "{what}");
        assert!(what.contains("relation: replacement"), "{what}");
        assert!(what.contains("replacement correction operation"), "{what}");
        assert!(what.contains("new idempotency key"), "{what}");
        assert!(what.contains(&superseded.id.inner().to_string()), "{what}");
        assert!(!what.contains("duplicate"), "{what}");
    }

    #[test]
    fn a_repeat_of_the_same_correction_remains_an_idempotent_duplicate() {
        let original = deposit(1, SourceId::new_random());
        let existing = reversal_for(&original, PrincipalId(uuid::Uuid::from_u128(4)));
        let candidate = reversal_for(&original, PrincipalId(uuid::Uuid::from_u128(4)));

        assert!(
            checked_against_resolve(vec![original, existing], vec![candidate]).is_ok(),
            "the same correction key remains eligible for the store's duplicate verdict"
        );
    }

    #[test]
    fn a_named_import_covers_its_own_rows_and_no_others() {
        let source = SourceId::declared(owner(), account(), "file");
        let january = ImportId::declared(owner(), account(), "file", "january");
        let february = ImportId::declared(owner(), account(), "file", "february");

        let mut in_january = deposit(1, source);
        in_january.provenance = in_january.provenance.clone().with_import(january);
        let mut in_february = deposit(2, source);
        in_february.provenance = in_february.provenance.clone().with_import(february);
        let unnamed = deposit(3, source);

        let target = ImportTarget::Named {
            source,
            import: february,
        };
        assert!(target.covers(&in_february));
        assert!(
            !target.covers(&in_january),
            "retracting one import must not reach another through the same source"
        );
        assert!(
            !target.covers(&unnamed),
            "rows that named no import are not part of a named one"
        );
        assert_eq!(target.source(), source);
        assert_eq!(target.import(), Some(february));
    }

    #[test]
    fn the_unnamed_target_takes_only_rows_that_named_no_import() {
        let source = SourceId::declared(owner(), account(), "file");
        let other_source = SourceId::declared(owner(), account(), "paste");
        let import = ImportId::declared(owner(), account(), "file", "january");

        let mut named = deposit(1, source);
        named.provenance = named.provenance.clone().with_import(import);
        let unnamed = deposit(2, source);
        let elsewhere = deposit(3, other_source);

        let target = ImportTarget::Unnamed { source };
        assert!(target.covers(&unnamed));
        assert!(
            !target.covers(&named),
            "an unlabelled retraction must not sweep the imports that were labelled"
        );
        assert!(!target.covers(&elsewhere));
        assert_eq!(target.import(), None);
    }

    #[test]
    fn an_acknowledgement_is_required_and_names_its_own_field() {
        let AppError::Invalid { field, actual, .. } =
            acknowledged(false).expect_err("a bare call is refused")
        else {
            panic!("expected an invalid request");
        };
        assert_eq!(field, "acknowledge_retraction");
        assert_eq!(actual, "false");
        assert!(acknowledged(true).is_ok());
    }

    #[test]
    fn an_agent_may_submit_a_correction_and_a_read_only_token_may_not() {
        use crate::ports::Scope;

        assert!(
            may_correct(&Principal {
                token_id: uuid::Uuid::from_u128(3),
                owner: owner(),
                scope: Scope::Agent,
            })
            .is_ok()
        );

        let principal = Principal {
            token_id: uuid::Uuid::from_u128(3),
            owner: owner(),
            scope: Scope::ReadOnly,
        };
        let AppError::Invalid { field, actual, .. } =
            may_correct(&principal).expect_err("a read-only token may not correct")
        else {
            panic!("expected an invalid request");
        };
        assert_eq!(field, "scope");
        assert_eq!(actual, Scope::ReadOnly.code());

        assert!(
            may_correct(&Principal {
                token_id: uuid::Uuid::from_u128(3),
                owner: owner(),
                scope: Scope::Owner,
            })
            .is_ok()
        );
    }

    fn assertion_event(
        id: u128,
        acc: AccountId,
        from: time::Date,
        to: time::Date,
        source: SourceId,
        declared_by: Option<PrincipalId>,
    ) -> Event {
        use iaam_core::reconciliation::claim::{AssertionPeriod, BalancePoint, ControlClaim};
        let mut provenance = Provenance::new(
            source,
            RawHash::parse(&"b".repeat(64)).expect("hash"),
            ParserVersion("test".to_owned()),
        );
        if let Some(principal) = declared_by {
            provenance = provenance.with_declared_by(principal);
        }
        Event {
            id: EventId(uuid::Uuid::from_u128(id)),
            owner: owner(),
            account: acc,
            kind: EventKind::ControlAssertion {
                period: AssertionPeriod::between(from, to).expect("period"),
                claim: ControlClaim::CashBalance {
                    at: BalancePoint::Closing,
                    currency: CurrencyCode::Rub,
                    amount: PostedMinor::new(1_000),
                },
            },
            dates: EventDates::for_cash(CashPostedDate(to)),
            order: EffectiveOrder::new(to, 1),
            legs: Vec::new(),
            provenance,
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: None,
        }
    }

    fn declared_deposit(
        id: u128,
        acc: AccountId,
        day: time::Date,
        source: SourceId,
        import: ImportId,
        declared_by: PrincipalId,
    ) -> Event {
        let mut event = deposit(id, source);
        event.account = acc;
        event.dates = EventDates::for_cash(CashPostedDate(day));
        event.order = EffectiveOrder::new(day, 1);
        event.legs = vec![Leg::cash(
            acc,
            Money::new(PostedMinor::new(1_000), CurrencyCode::Rub),
        )];
        event.provenance = event
            .provenance
            .with_import(import)
            .with_declared_by(declared_by);
        event
    }

    #[test]
    fn assertion_recorded_order_governs_agent_import_retraction() {
        use crate::ports::Scope;
        let token = uuid::Uuid::from_u128(77);
        let declared_by = PrincipalId(token);
        let principal = Principal {
            token_id: token,
            owner: owner(),
            scope: Scope::Agent,
        };
        let acc = account();
        let other = AccountId(uuid::Uuid::from_u128(3));
        let source = SourceId::declared(owner(), acc, "session");
        let import = ImportId::declared(owner(), acc, "session", "imp-1");
        let target = ImportTarget::Named { source, import };
        let row = declared_deposit(10, acc, date!(2026 - 03 - 10), source, import, declared_by);
        let assertion = assertion_event(
            20,
            acc,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
            SourceId::new_random(),
            None,
        );
        let journal = [row.clone(), assertion.clone()];
        let effective = vec![&journal[0], &journal[1]];
        let covered_eff = vec![row.clone()];

        let covered = vec![&journal[0]];
        check_retraction_declaration(&principal, target, &covered, &covered_eff)
            .expect("declaration conditions 1-3 pass");
        let overlaps = overlapping_assertions(&covered, &effective);
        assert_eq!(overlaps.len(), 1);
        assert_eq!(overlaps[0].assertion.id, assertion.id);
        assert_eq!(overlaps[0].rows, vec![row.id]);

        // Conditions 1-3 refuse missing label, foreign token, and non-effective rows.
        assert!(
            check_retraction_declaration(
                &principal,
                ImportTarget::Unnamed { source },
                &covered,
                &covered_eff,
            )
            .is_err()
        );
        let outsider = Principal {
            token_id: uuid::Uuid::new_v4(),
            owner: owner(),
            scope: Scope::Agent,
        };
        assert!(check_retraction_declaration(&outsider, target, &covered, &covered_eff).is_err());
        assert!(check_retraction_declaration(&principal, target, &covered, &[]).is_err());

        let stamps = |a: &str, r: &str| {
            BTreeMap::from([(assertion.id, a.to_owned()), (row.id, r.to_owned())])
        };

        // Strictly earlier allows (including subsecond comparison where text order differs).
        assert!(
            check_no_blocking_assertion(
                &overlaps,
                &stamps("2026-03-20T10:00:00Z", "2026-03-20T10:00:00.4Z"),
            )
            .is_ok()
        );
        // Strictly later blocks.
        assert!(
            check_no_blocking_assertion(
                &overlaps,
                &stamps("2026-03-20T10:00:00.4Z", "2026-03-20T10:00:00Z"),
            )
            .is_err()
        );
        // Equal instants block, including distinct RFC 3339 offsets (no UUID tiebreak).
        assert!(
            check_no_blocking_assertion(
                &overlaps,
                &stamps("2026-03-20T13:00:00+03:00", "2026-03-20T10:00:00Z"),
            )
            .is_err()
        );
        // Missing, unparseable, and fallback epoch timestamps all fail closed.
        for bad in [
            BTreeMap::new(),
            BTreeMap::from([(row.id, "2026-03-20T10:00:00Z".to_owned())]),
            stamps("not-rfc3339", "2026-03-20T10:00:00Z"),
            stamps("1970-01-01T00:00:00Z", "2026-03-20T10:00:00Z"),
            stamps("2026-03-20T09:00:00Z", "1970-01-01T00:00:00Z"),
        ] {
            assert!(
                check_no_blocking_assertion(&overlaps, &bad).is_err(),
                "expected refusal for stamps {bad:?}"
            );
        }

        // Mismatched (account, date) pairs across two covered rows do not cross-block.
        let row_a = declared_deposit(11, acc, date!(2026 - 03 - 05), source, import, declared_by);
        let row_b = declared_deposit(
            12,
            other,
            date!(2026 - 03 - 20),
            source,
            import,
            declared_by,
        );
        let late_assertion = assertion_event(
            21,
            acc,
            date!(2026 - 03 - 15),
            date!(2026 - 03 - 25),
            SourceId::new_random(),
            None,
        );
        let mixed = [row_a.clone(), row_b.clone(), late_assertion.clone()];
        let mixed_eff = vec![&mixed[0], &mixed[1], &mixed[2]];
        let mixed_overlaps = overlapping_assertions(&[&mixed[0], &mixed[1]], &mixed_eff);
        assert!(
            mixed_overlaps.is_empty(),
            "no single covered row both moves acc and falls in 15..=25"
        );
        let all_late = BTreeMap::from([
            (row_a.id, "2026-03-20T09:00:00Z".to_owned()),
            (row_b.id, "2026-03-20T09:00:00Z".to_owned()),
            (late_assertion.id, "2026-03-20T12:00:00Z".to_owned()),
        ]);
        assert!(check_no_blocking_assertion(&mixed_overlaps, &all_late).is_ok());

        // Assertion covered by the target itself does not block.
        let own_assertion = assertion_event(
            22,
            acc,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
            source,
            Some(declared_by),
        );
        let mut own_assertion = own_assertion;
        own_assertion.provenance = own_assertion.provenance.with_import(import);
        let self_journal = [row.clone(), own_assertion.clone()];
        let self_eff = vec![&self_journal[0], &self_journal[1]];
        let self_overlaps =
            overlapping_assertions(&[&self_journal[0], &self_journal[1]], &self_eff);
        assert!(self_overlaps.is_empty());
        assert!(check_no_blocking_assertion(&self_overlaps, &BTreeMap::new()).is_ok());
    }

    #[test]
    fn natural_corrections_key_distinguishes_all_request_and_classification_variants() {
        let target = EventId(uuid::Uuid::from_u128(101));
        let other_account = AccountId(uuid::Uuid::from_u128(202));
        let replacement_op = SubmittedOperation {
            account: account(),
            kind: iaam_ingest::operation::OperationKind::Deposit {
                amount_minor: 2_000,
                currency: CurrencyCode::Rub,
            },
            dates: iaam_ingest::operation::OperationDates {
                cash_posted: Some(date!(2026 - 03 - 01)),
                ..iaam_ingest::operation::OperationDates::default()
            },
            source_time: None,
            idempotency_key: None,
            source_operation_id: None,
            source_position_id: None,
            source_category: None,
            owner_category: None,
            source_code: None,
            source_kind: None,
            description: None,
            counterparty: None,
        };

        let requests = vec![
            CorrectionRequest::Reversal { target },
            CorrectionRequest::Replacement {
                target,
                operation: Box::new(replacement_op),
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::InternalTransfer { to: other_account },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::ExternalFlow,
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Fee {
                    origin: FeeOrigin::Brokerage,
                },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Fee {
                    origin: FeeOrigin::Depositary,
                },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Fee {
                    origin: FeeOrigin::AccountMaintenance,
                },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Fee {
                    origin: FeeOrigin::MarginInterest,
                },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Fee {
                    origin: FeeOrigin::Other,
                },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Refund,
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Income { kind: None },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Income {
                    kind: Some(IncomeKind::Coupon),
                },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Income {
                    kind: Some(IncomeKind::Dividend),
                },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Income {
                    kind: Some(IncomeKind::DepositInterest),
                },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::Income {
                    kind: Some(IncomeKind::SecuritiesLendingIncome),
                },
            },
            CorrectionRequest::Reclassification {
                target,
                classification: Classification::OwnAccountMovement,
            },
        ];

        let mut seen = BTreeSet::new();
        for request in &requests {
            let key = natural_corrections_key(std::slice::from_ref(request));
            assert_eq!(
                key,
                natural_corrections_key(std::slice::from_ref(request)),
                "natural key must be deterministic"
            );
            assert!(
                seen.insert(key),
                "every request and classification variant must hash to a distinct natural key"
            );
        }
        assert_eq!(seen.len(), requests.len());
    }

    #[test]
    fn outcome_was_removed_handles_provisional_duplicate_and_other_verdicts() {
        let source = SourceId::new_random();
        let target = deposit(301, source);
        let mut reversal = deposit(302, source);
        reversal.relation = Relation::Reversal { target: target.id };
        let untouched = EventId(uuid::Uuid::from_u128(303));
        let removals = RemovalIndex::from_journal(&[target.clone(), reversal]);

        let provisional_removed = CorrectionOutcome {
            verdict: Verdict::Provisional { event: target.id },
            standing_rule: None,
        };
        let provisional_standing = CorrectionOutcome {
            verdict: Verdict::Provisional { event: untouched },
            standing_rule: None,
        };
        let duplicate_removed = CorrectionOutcome {
            verdict: Verdict::Duplicate {
                existing: target.id,
            },
            standing_rule: None,
        };
        let duplicate_standing = CorrectionOutcome {
            verdict: Verdict::Duplicate {
                existing: untouched,
            },
            standing_rule: None,
        };
        let other_verdict = CorrectionOutcome {
            verdict: Verdict::Accepted { event: target.id },
            standing_rule: None,
        };

        assert!(outcome_was_removed(&removals, &provisional_removed));
        assert!(!outcome_was_removed(&removals, &provisional_standing));
        assert!(outcome_was_removed(&removals, &duplicate_removed));
        assert!(!outcome_was_removed(&removals, &duplicate_standing));
        assert!(!outcome_was_removed(&removals, &other_verdict));
    }

    #[test]
    fn removal_index_disposition_distinguishes_withdrawn_superseded_and_both() {
        let source = SourceId::new_random();
        let standing = deposit(401, source);
        let withdrawn_only = deposit(402, source);
        let superseded_only = deposit(403, source);
        let both = deposit(404, source);

        let mut rev_withdrawn = deposit(412, source);
        rev_withdrawn.relation = Relation::Reversal {
            target: withdrawn_only.id,
        };
        let mut rep_superseded = deposit(413, source);
        rep_superseded.relation = Relation::Replacement {
            target: superseded_only.id,
        };
        let mut rev_both = deposit(414, source);
        rev_both.relation = Relation::Reversal { target: both.id };
        let mut rep_both = deposit(415, source);
        rep_both.relation = Relation::Replacement { target: both.id };

        let index = RemovalIndex::from_journal(&[
            standing.clone(),
            withdrawn_only.clone(),
            superseded_only.clone(),
            both.clone(),
            rev_withdrawn,
            rep_superseded,
            rev_both,
            rep_both,
        ]);

        assert_eq!(index.disposition(standing.id), None);
        assert!(!index.is_removed(standing.id));

        assert_eq!(index.disposition(withdrawn_only.id), Some("withdrawn"));
        assert!(index.is_removed(withdrawn_only.id));

        assert_eq!(index.disposition(superseded_only.id), Some("superseded"));
        assert!(index.is_removed(superseded_only.id));

        assert_eq!(index.disposition(both.id), Some("withdrawn and superseded"));
        assert!(index.is_removed(both.id));
    }
}
