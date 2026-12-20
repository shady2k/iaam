//! Operation ingestion.

use iaam_core::event::Event;
use iaam_core::event::corporate_action::CorporateAction;
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{ImportId, ImportSessionId, PrincipalId, SourceId};
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::operation::NormalizationContext;
use iaam_ingest::{
    JournalEventEnrichment, JournalFact, Rejection, SubmittedJournalEvent, SubmittedOperation,
    Verdict, normalize, normalize_journal_event,
};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::AppServices;
use crate::error::AppError;
use crate::market_candidate::MOEX_ISS_SOURCE_ID;
use crate::ports::{Principal, Recorded};

pub(crate) async fn journal_enrichment(
    services: &AppServices,
    submitted: &SubmittedJournalEvent,
    knowledge_as_of: OffsetDateTime,
) -> Result<JournalEventEnrichment, AppError> {
    let knowledge_as_of_wire = knowledge_as_of
        .format(&Rfc3339)
        .map_err(|error| AppError::Store(error.to_string()))?;
    let enrichment = match &submitted.fact {
        JournalFact::CorporateAction(CorporateAction::PartialRedemption {
            instrument,
            principal_returned_per_unit,
            effective_date,
            ..
        }) => {
            let loaded_schedule = {
                let store = services.market_store.lock().await;
                let offer_kinds = store
                    .market_source_codes(MOEX_ISS_SOURCE_ID, "offer_kind")
                    .map_err(|error| AppError::Store(error.to_string()))?;
                let currencies = store
                    .market_source_codes(MOEX_ISS_SOURCE_ID, "currency")
                    .map_err(|error| AppError::Store(error.to_string()))?;
                crate::market_candidate::schedule_from_store(
                    &store,
                    *instrument,
                    crate::market_candidate::ScheduleCoordinate {
                        knowledge_as_of: &knowledge_as_of_wire,
                        as_of: Some(*effective_date),
                    },
                    &offer_kinds,
                    &currencies,
                    None,
                )?
            };
            let (schedule, snapshot_id) = match loaded_schedule {
                Some((schedule, snapshot_id)) => (Some(schedule), snapshot_id),
                None => (None, String::new()),
            };
            JournalEventEnrichment {
                basis_allocation: iaam_core::rules::resolve_basis_allocation(
                    *principal_returned_per_unit,
                    *effective_date,
                    schedule.as_ref(),
                    &snapshot_id,
                    knowledge_as_of,
                ),
            }
        }
        _ => JournalEventEnrichment::default(),
    };
    Ok(enrichment)
}

/// Where one row came from and which submission carried it.
///
/// The two travel together because they are one answer: the source says «where
/// do these rows come from» and is what deduplication is scoped by, the import
/// says «which submission carried this one» and is what a retraction is keyed
/// on. Both are derived from a declaration — see [`SourceId::declared`] and
/// [`ImportId::declared`] — and neither is ever minted at random, because a
/// caller holds no server-assigned handle after a submission and could then
/// never name its own rows again.
///
/// **Carried per row rather than hoisted over the batch.** A source is keyed on
/// one account, and a channel may name an account per row: the CSV format does,
/// so one file can carry two of the owner's accounts. Folding them into one
/// source would let a row of the first deduplicate against a row of the second.
/// A channel whose declaration names one account for the whole batch builds this
/// once and repeats it, which costs it nothing.
///
/// [`SourceId::declared`]: iaam_core::ids::SourceId::declared
/// [`ImportId::declared`]: iaam_core::ids::ImportId::declared
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowOrigin {
    pub source: SourceId,
    pub import: Option<ImportId>,
}

/// Submitting a batch of operations.
///
/// A verdict is issued **for each line**: one unrecognised operation
/// does not cancel the others (§10.1). Sequence numbers are assigned
/// by the store by date, so two operations on the same day do not merge
/// into a single ordering position.
///
/// Parsing lives here, writing is below, in [`submit_candidates`]: the input
/// for journal facts has its own parser, while the journal and its safeguards are shared.
///
/// Each row arrives with its own [`RowOrigin`]. The import in it is stamped
/// after normalisation rather than carried in [`NormalizationContext`], because
/// normalisation decides what a row *is* and the import decides nothing about
/// that: it is the handle a later retraction is keyed on, and nothing in the
/// shape of an event depends on it.
///
/// The parser version is the caller's to state and is **one per batch**, unlike
/// the origin: a route knows what read its rows, and the two routes that reach
/// this function do not agree — one takes rows a caller typed as JSON, the
/// other takes a CSV document this crate parsed. While the version was stamped
/// inside `normalize` both wrote `ingest/manual/1`, so a parsed row and a typed
/// one were indistinguishable in provenance (`iaam-h69n`).
pub async fn submit_operations(
    services: &AppServices,
    principal: &Principal,
    parser_version: &ParserVersion,
    operations: &[(RowOrigin, SubmittedOperation)],
) -> Result<Vec<Verdict>, AppError> {
    let candidates = operations
        .iter()
        .map(|(origin, operation)| {
            normalize(
                operation,
                &NormalizationContext {
                    owner: principal.owner,
                    source: origin.source,
                    parser_version: parser_version.clone(),
                },
            )
            .map(|normalized| {
                let mut event = normalized.event;
                if let Some(import) = origin.import {
                    event.provenance = event.provenance.with_import(import);
                }
                event
            })
        })
        .collect();
    // No session: this route writes straight to the journal, and a session
    // identifier stamped here would name an act that never happened.
    submit_candidates(services, principal, "operation", None, candidates).await
}

/// Ingestion of journal facts with schedule-based depreciation enrichment.
///
/// The application reads the schedule and the knowledge coordinate. The normaliser receives
/// only a prepared [`JournalEventEnrichment`], so it remains a pure
/// function and does not depend on reference data or storage.
///
/// The origin arrives as a source and an import rather than as a [`RowOrigin`]
/// per fact, and that is the one place this differs from
/// [`submit_operations`]: a declaration on this input names one account for the
/// whole batch and the route refuses a fact that names another, so a per-fact
/// origin here would be the same pair repeated with room to differ. The import
/// is still stamped after normalisation, for that function's reason:
/// normalisation decides what a fact *is*, and the handle a retraction is keyed
/// on decides nothing about that.
pub async fn submit_journal_events(
    services: &AppServices,
    principal: &Principal,
    source: SourceId,
    import: Option<ImportId>,
    events: &[SubmittedJournalEvent],
) -> Result<Vec<Verdict>, AppError> {
    let knowledge_as_of = OffsetDateTime::now_utc();
    // One reader for the whole batch, and it is this crate: a journal fact
    // arrives as JSON and nothing outside parsed it.
    let context = NormalizationContext {
        owner: principal.owner,
        source,
        parser_version: ParserVersion(iaam_ingest::journal_event::PARSER_VERSION.to_owned()),
    };
    let mut candidates = Vec::with_capacity(events.len());

    for submitted in events {
        let enrichment = journal_enrichment(services, submitted, knowledge_as_of).await?;

        candidates.push(
            normalize_journal_event(submitted, &enrichment, &context).map(|normalized| {
                let mut event = normalized.event;
                if let Some(import) = import {
                    event.provenance = event.provenance.with_import(import);
                }
                event
            }),
        );
    }

    submit_candidates(services, principal, "fact", None, candidates).await
}

/// Ingestion of prepared candidates: submission permission, form, writing, verdict.
///
/// The lower layer shared by all inputs. Each input has its own parsing —
/// operations, CSV, journal facts, — but submission permission, structural
/// core validation and writing to the append-only journal must be shared: three
/// copies of this code would silently diverge, precisely at the
/// point where an error can no longer be corrected.
///
/// The permission check is here, rather than at each input, for exactly this reason:
/// an input that forgets to call it cannot write anything.
///
/// `field` is the field name used to identify the rejection to the client: for operations it is
/// `operation`, while journal facts have their own. A rejection naming an unrelated
/// field sends the client to fix something they did not submit (§10.4).
///
/// The declaring principal is stamped here, in the same place and for the same
/// reason as the permission check: this is the one function every caller-driven
/// input passes through, so an input that forgets to stamp cannot write
/// anything. Stamping at each input instead would leave the field absent
/// wherever somebody forgot, and absent is indistinguishable from «recorded
/// before the field existed» — the one thing a retraction keyed on it must
/// never confuse (`iaam-rond`).
///
/// It is stamped on **every** submission and not only on those that name an
/// import, because the field answers who presented a fact and that question is
/// no less real for a batch that declared no label. Narrowing it to the case
/// the retraction rule needs would make the journal's answer depend on what one
/// rule happens to ask.
///
/// `session` names the import session this write is the commit of, and is
/// `None` for every route that writes without one. It is a **parameter** rather
/// than something each input stamps onto its own candidates, and that is the
/// difference between a fact somebody remembered to record and one the compiler
/// asked for: a fifth route added tomorrow cannot reach the journal without
/// saying which act it is performing. The import beside it is still stamped by
/// each input, because the import is decided while a row is being read and the
/// session is decided by the call — see [`crate::scenarios::import_session::commit_session`],
/// the only caller that passes `Some`.
pub async fn submit_candidates(
    services: &AppServices,
    principal: &Principal,
    field: &'static str,
    session: Option<ImportSessionId>,
    candidates: Vec<Result<Event, Rejection>>,
) -> Result<Vec<Verdict>, AppError> {
    if !principal.scope.may_submit() {
        return Err(AppError::Invalid {
            field: "scope".into(),
            expected: "permission to submit operations".into(),
            actual: principal.scope.code().to_owned(),
        });
    }
    let declared_by = PrincipalId(principal.token_id);

    let mut verdicts = Vec::with_capacity(candidates.len());
    for candidate in stamp_candidates(candidates, declared_by, session) {
        // The sequence number within a day is assigned by the store in the same
        // transaction as the insert: calling «get next» separately is
        // a race that gives two events the same number (§4.8).
        match candidate {
            Ok(event) => verdicts.push(record_candidate(services, event, field).await?),
            Err(rejection) => verdicts.push(Verdict::Rejected { rejection }),
        }
    }
    Ok(verdicts)
}

/// The same submission inside the caller's transaction (ADR 0042 point 1).
///
/// The import commit writes its rows through here: the verdicts are the same
/// ones [`submit_candidates`] gives — the same stamping, the same structural
/// validation, the same duplicate and quarantine answers — and only the
/// transaction boundary differs. The journal a duplicate is judged against is
/// read through the transaction's own handle, so it holds what this commit has
/// already written (ADR 0042 point 2).
pub fn submit_candidates_within(
    tx: &mut dyn crate::ports::StoreTx,
    declared_by: PrincipalId,
    session: ImportSessionId,
    field: &'static str,
    candidates: Vec<Result<Event, Rejection>>,
) -> Result<Vec<Verdict>, AppError> {
    let mut verdicts = Vec::with_capacity(candidates.len());
    for candidate in stamp_candidates(candidates, declared_by, Some(session)) {
        match candidate {
            Ok(event) => verdicts.push(record_candidate_within(tx, event, field)?),
            Err(rejection) => verdicts.push(Verdict::Rejected { rejection }),
        }
    }
    Ok(verdicts)
}

/// The stamp every submission applies to its rows, in one place.
///
/// The declaring principal and the import session a row was committed under are
/// stamped here rather than by each caller, exactly as they are in
/// [`submit_candidates`]: two loops that stamped their own would eventually
/// stamp different things, and a row whose provenance names no session cannot
/// be told from one recorded outside an import.
fn stamp_candidates(
    candidates: Vec<Result<Event, Rejection>>,
    declared_by: PrincipalId,
    session: Option<ImportSessionId>,
) -> Vec<Result<Event, Rejection>> {
    candidates
        .into_iter()
        .map(|candidate| {
            let mut event = candidate?;
            event.provenance = event.provenance.with_declared_by(declared_by);
            if let Some(session) = session {
                event.provenance = event.provenance.with_import_session(session);
            }
            Ok(event)
        })
        .collect()
}

/// Convert a structural validation failure into the row rejection shared by all inputs.
pub fn structural_rejection(event: &Event, field: &'static str) -> Option<Rejection> {
    event.validate_structure().err().map(|error| Rejection {
        field: field.to_owned(),
        expected: "event shape matching its type".into(),
        actual: error.to_string(),
    })
}

/// Refuse a batch that holds a structurally malformed fact, naming its place.
///
/// The journal is append-only: a malformed event cannot be removed from it once
/// written, so every path that writes several facts at once calls this before
/// the store sees any of them (§4.8). One function rather than a loop per write
/// path, because a second copy of the loop is a second place to forget to run
/// it.
pub fn refuse_malformed(events: &[Event]) -> Result<(), AppError> {
    for (index, event) in events.iter().enumerate() {
        if let Some(rejection) = structural_rejection(event, "event") {
            return Err(AppError::Invalid {
                field: format!("event[{index}]"),
                expected: rejection.expected,
                actual: rejection.actual,
            });
        }
    }
    Ok(())
}

/// Validate every event before making one append-only journal write.
pub async fn append_checked(
    services: &AppServices,
    events: Vec<Event>,
    scope: IdentityScope,
) -> Result<Vec<Recorded>, AppError> {
    refuse_malformed(&events)?;
    services.store.append_events(events, scope).await
}

/// The same write inside the caller's transaction (ADR 0042 point 1).
///
/// A scenario that writes several things as one request appends through here,
/// so the validation and the write stay one pair however many times a write
/// path needs them.
pub fn append_checked_within(
    tx: &mut dyn crate::ports::StoreTx,
    events: Vec<Event>,
    scope: IdentityScope,
) -> Result<Vec<Recorded>, AppError> {
    refuse_malformed(&events)?;
    tx.append_events_in_order(events, scope)
}

/// Write one candidate and report the outcome.
///
/// Structural core validation happens before writing: the journal is append-only,
/// and a malformed event cannot then be removed from it (§4.8).
pub async fn record_candidate(
    services: &AppServices,
    event: Event,
    field: &'static str,
) -> Result<Verdict, AppError> {
    if let Some(rejection) = structural_rejection(&event, field) {
        return Ok(Verdict::Rejected { rejection });
    }
    let owner = event.owner;
    let idempotency_key = event.idempotency_key.clone();
    let recorded = append_checked(services, vec![event], IdentityScope::Source).await?;
    let removal = match recorded.first() {
        Some(Recorded::Duplicate { existing }) => {
            services.store.removal_of(owner, *existing).await?
        }
        _ => None,
    };
    verdict_of(&recorded, idempotency_key.as_deref(), removal)
}

/// The same write inside the caller's transaction (ADR 0042 point 1).
///
/// The correction a duplicate is judged against is read inside the transaction
/// — one targeted question about the fact its key is held by, not the whole
/// journal. The journal read was **one per duplicate row** (`iaam-mkbfh.4`): a
/// commit of D duplicates over a journal of J events loaded and hydrated J
/// events D times inside the write lock. What the verdict needs is whether the
/// fact the key is held by was withdrawn or superseded, and the index that
/// names a fact's corrections answers exactly that.
pub fn record_candidate_within(
    tx: &mut dyn crate::ports::StoreTx,
    event: Event,
    field: &'static str,
) -> Result<Verdict, AppError> {
    if let Some(rejection) = structural_rejection(&event, field) {
        return Ok(Verdict::Rejected { rejection });
    }
    let owner = event.owner;
    let idempotency_key = event.idempotency_key.clone();
    let recorded = append_checked_within(tx, vec![event], IdentityScope::Source)?;
    let removal = match recorded.first() {
        Some(Recorded::Duplicate { existing }) => tx.removal_of(owner, *existing)?,
        _ => None,
    };
    verdict_of(&recorded, idempotency_key.as_deref(), removal)
}

/// What one written candidate answered, given the correction state of the fact
/// its key is held by.
///
/// Shared by the two doors above so that a row written inside an import commit
/// and the same row written by its own request cannot be given two different
/// verdicts for the same journal.
fn verdict_of(
    recorded: &[Recorded],
    idempotency_key: Option<&str>,
    removal: Option<crate::ports::Removal>,
) -> Result<Verdict, AppError> {
    Ok(match recorded.first() {
        Some(Recorded::Inserted { id }) => Verdict::Provisional { event: *id },
        Some(Recorded::Duplicate { existing }) => {
            if let Some(removal) = removal {
                let disposition = removal.describe();
                let identity = idempotency_key.map_or_else(
                    || "the source operation identity".to_owned(),
                    |key| format!("idempotency key {key}"),
                );
                Verdict::Quarantined {
                    reason: format!(
                        "{identity} is held by event {:?}, which was {disposition}; submit \
                         POST /v1/corrections with a new idempotency key and a replacement \
                         correction operation (relation: replacement, target: {:?}) to record \
                         the corrected value",
                        existing, existing
                    ),
                }
            } else {
                // The key is held by an event that still stands, which is the
                // ordinary duplicate: the caller sent something already
                // recorded and nothing is wrong.
                Verdict::Duplicate {
                    existing: *existing,
                }
            }
        }
        None => Verdict::Rejected {
            rejection: Rejection {
                field: "storage".into(),
                expected: "event record".into(),
                actual: "store returned no result".into(),
            },
        },
    })
}
