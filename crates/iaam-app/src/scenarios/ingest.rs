//! Operation ingestion.

use iaam_core::event::Event;
use iaam_core::event::corporate_action::CorporateAction;
use iaam_core::event::kind::EventKind;
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{ImportId, ImportSessionId, PrincipalId, SourceId};
use iaam_core::instrument::InstrumentKind;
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
use crate::ports::{Principal, Recorded, StoreTx, TxResult};

/// The schedule facts a partial-redemption fact is judged against, read
/// through the transaction that will record it (ADR 0042 points 1 and 2).
pub(crate) fn journal_enrichment_within(
    tx: &mut dyn StoreTx,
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
            let offer_kinds = tx.market_source_codes(MOEX_ISS_SOURCE_ID, "offer_kind")?;
            let currencies = tx.market_source_codes(MOEX_ISS_SOURCE_ID, "currency")?;
            let loaded_schedule = crate::market_candidate::schedule_from_tx(
                tx,
                *instrument,
                crate::market_candidate::ScheduleCoordinate {
                    knowledge_as_of: &knowledge_as_of_wire,
                    as_of: Some(*effective_date),
                },
                &offer_kinds,
                &currencies,
                None,
            )?;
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

/// The route a request arrived through and whether it declared its source.
///
/// Both are properties of the request, not of a row: the route names itself in
/// an idempotency-key refusal, and only an attempt that declared no source
/// minted a fresh one and may compare across sources.
#[derive(Debug, Clone, Copy)]
pub struct SubmissionRoute {
    route: &'static str,
    source_declared: bool,
}

impl SubmissionRoute {
    #[must_use]
    pub const fn new(route: &'static str, source_declared: bool) -> Self {
        Self {
            route,
            source_declared,
        }
    }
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
    route: SubmissionRoute,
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
    submit_candidates(services, principal, "operation", None, candidates, route).await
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
    source_declared: bool,
) -> Result<Vec<Verdict>, AppError> {
    require_submit(principal)?;
    let owner = principal.owner;
    let token_id = principal.token_id;
    let events = events.to_vec();
    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            let knowledge_as_of = OffsetDateTime::now_utc();
            // One reader for the whole batch, and it is this crate: a journal
            // fact arrives as JSON and nothing outside parsed it.
            let context = NormalizationContext {
                owner,
                source,
                parser_version: ParserVersion(
                    iaam_ingest::journal_event::PARSER_VERSION.to_owned(),
                ),
            };
            let mut candidates = Vec::with_capacity(events.len());
            for submitted in &events {
                let enrichment = journal_enrichment_within(tx, submitted, knowledge_as_of)?;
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
            let verdicts = record_candidates_within(
                tx,
                PrincipalId(token_id),
                None,
                "fact",
                candidates,
                SubmissionRoute::new("POST /v1/ingest/journal-events", source_declared),
            )?;
            Ok(Box::new(verdicts) as TxResult)
        }))
        .await?;
    result
        .downcast::<Vec<Verdict>>()
        .map(|verdicts| *verdicts)
        .map_err(|_| AppError::Store("journal ingestion returned an unexpected result".to_owned()))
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
    route: SubmissionRoute,
) -> Result<Vec<Verdict>, AppError> {
    require_submit(principal)?;
    let declared_by = PrincipalId(principal.token_id);
    // One request is one transaction (ADR 0042 point 1): either every row the
    // caller submitted stands or none does. A kill between two rows leaves no
    // partial batch for an identical retry to meet as duplicates.
    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            let verdicts =
                record_candidates_within(tx, declared_by, session, field, candidates, route)?;
            Ok(Box::new(verdicts) as TxResult)
        }))
        .await?;
    result
        .downcast::<Vec<Verdict>>()
        .map(|verdicts| *verdicts)
        .map_err(|_| AppError::Store("ingestion returned an unexpected result".to_owned()))
}

/// The submission permission shared by the batch writers.
fn require_submit(principal: &Principal) -> Result<(), AppError> {
    if principal.scope.may_submit() {
        Ok(())
    } else {
        Err(AppError::Invalid {
            field: "scope".into(),
            expected: "permission to submit operations".into(),
            actual: principal.scope.code().to_owned(),
        })
    }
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
    tx: &mut dyn StoreTx,
    declared_by: PrincipalId,
    session: ImportSessionId,
    field: &'static str,
    candidates: Vec<Result<Event, Rejection>>,
) -> Result<Vec<Verdict>, AppError> {
    record_candidates_within(
        tx,
        declared_by,
        Some(session),
        field,
        candidates,
        SubmissionRoute::new("POST /v1/import-sessions/{session}/commit", true),
    )
}

/// What a row is keyed on, for deciding whether a later row of the same batch
/// repeats a command this batch already accepted.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum RowKey {
    Idempotency(String),
    Natural(SourceId, String),
}

fn row_keys(event: &Event) -> Vec<RowKey> {
    let mut keys = Vec::new();
    if let Some(key) = &event.idempotency_key {
        keys.push(RowKey::Idempotency(key.clone()));
    }
    if let Some(operation) = event.provenance.source_operation_id() {
        keys.push(RowKey::Natural(
            event.provenance.source(),
            operation.to_owned(),
        ));
    }
    keys
}

fn record_candidates_within(
    tx: &mut dyn StoreTx,
    declared_by: PrincipalId,
    session: Option<ImportSessionId>,
    field: &'static str,
    candidates: Vec<Result<Event, Rejection>>,
    route: SubmissionRoute,
) -> Result<Vec<Verdict>, AppError> {
    let mut verdicts = Vec::with_capacity(candidates.len());
    // Keys accepted by an earlier, structurally valid row of this same request.
    // A matching command under such a key is answered `Duplicate` (this batch
    // already wrote it), while a matching command whose key stood in the journal
    // before the batch is a retry and repeats `Provisional`. A structurally
    // rejected row records no key, so it cannot shadow a later valid row.
    let mut keys_accepted = std::collections::BTreeSet::new();
    // A commit of an import session keeps its own duplicate vocabulary against
    // rows written by another session; a retry of that commit is answered by
    // its stored receipt before it reaches here.
    let recognize_retry = session.is_none();
    let mut instrument_kinds = std::collections::BTreeMap::new();
    for candidate in stamp_candidates(candidates, declared_by, session) {
        // The sequence number within a day is assigned by the store in the same
        // transaction as the insert: calling «get next» separately is
        // a race that gives two events the same number (§4.8).
        match candidate {
            Ok(event) => {
                if let Some(rejection) = structural_rejection(&event, field) {
                    verdicts.push(Verdict::Rejected { rejection });
                    continue;
                }
                let keys = row_keys(&event);
                let seen_in_batch =
                    recognize_retry && keys.iter().any(|key| keys_accepted.contains(key));
                let verdict = record_candidate_within_mode(
                    tx,
                    event,
                    field,
                    CandidateMode {
                        recognize_retry,
                        route: route.route,
                        source_declared: route.source_declared,
                        seen_in_batch,
                    },
                    &mut instrument_kinds,
                )?;
                if recognize_retry {
                    keys_accepted.extend(keys);
                }
                verdicts.push(verdict);
            }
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

pub(crate) fn load_instrument_kind(
    tx: &mut dyn StoreTx,
    instrument: iaam_core::ids::InstrumentId,
    instrument_kinds: &mut std::collections::BTreeMap<
        iaam_core::ids::InstrumentId,
        Option<InstrumentKind>,
    >,
) -> Result<Option<InstrumentKind>, AppError> {
    match instrument_kinds.entry(instrument) {
        std::collections::btree_map::Entry::Occupied(entry) => Ok(*entry.get()),
        std::collections::btree_map::Entry::Vacant(entry) => {
            let loaded = tx
                .instrument(instrument)?
                .and_then(|view| view.kind.as_deref().and_then(InstrumentKind::from_code));
            Ok(*entry.insert(loaded))
        }
    }
}

/// Pure quarantine check for non-authoritative bond trades whose accrued interest is unknown.
///
/// T-Invest API orders carry an authoritative broker `payment` (which already
/// includes accrued interest) and are neither quarantined at ingress nor
/// refused in cash projection, while `accrued_interest` itself remains `None`.
/// Only confirmed `InstrumentKind::Bond` trades from non-authoritative sources
/// are quarantined so shares and untyped instruments are unaffected.
pub(crate) fn missing_bond_accrued_interest_reason(
    event: &Event,
    instrument_kind: Option<InstrumentKind>,
) -> Option<String> {
    if event
        .provenance
        .parser_version()
        .has_authoritative_trade_payment()
    {
        return None;
    }
    let EventKind::Trade {
        instrument,
        accrued_interest: None,
        ..
    } = event.kind
    else {
        return None;
    };
    if instrument_kind != Some(InstrumentKind::Bond) {
        return None;
    }
    Some(format!(
        "bond trade for instrument {} does not report accrued interest; refusing to record a cash leg with zero substituted",
        instrument.inner()
    ))
}

/// Quarantine new non-authoritative bond trades whose accrued interest is unknown.
pub(crate) fn missing_bond_accrued_interest_quarantine(
    tx: &mut dyn StoreTx,
    event: &Event,
    instrument_kinds: &mut std::collections::BTreeMap<
        iaam_core::ids::InstrumentId,
        Option<InstrumentKind>,
    >,
) -> Result<Option<String>, AppError> {
    if event
        .provenance
        .parser_version()
        .has_authoritative_trade_payment()
    {
        return Ok(None);
    }
    let EventKind::Trade {
        instrument,
        accrued_interest: None,
        ..
    } = event.kind
    else {
        return Ok(None);
    };
    let kind = load_instrument_kind(tx, instrument, instrument_kinds)?;
    Ok(missing_bond_accrued_interest_reason(event, kind))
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
    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            let verdict = record_candidate_within(tx, event, field)?;
            Ok(Box::new(verdict) as TxResult)
        }))
        .await?;
    result
        .downcast::<Verdict>()
        .map(|verdict| *verdict)
        .map_err(|_| AppError::Store("ingestion returned an unexpected verdict".to_owned()))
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
    let mut instrument_kinds = std::collections::BTreeMap::new();
    record_candidate_within_mode(
        tx,
        event,
        field,
        CandidateMode {
            recognize_retry: false,
            route: "POST /v1/documents",
            source_declared: false,
            seen_in_batch: false,
        },
        &mut instrument_kinds,
    )
}

#[derive(Debug, Clone, Copy)]
struct CandidateMode {
    recognize_retry: bool,
    route: &'static str,
    source_declared: bool,
    seen_in_batch: bool,
}

fn record_candidate_within_mode(
    tx: &mut dyn crate::ports::StoreTx,
    event: Event,
    field: &'static str,
    mode: CandidateMode,
    instrument_kinds: &mut std::collections::BTreeMap<
        iaam_core::ids::InstrumentId,
        Option<InstrumentKind>,
    >,
) -> Result<Verdict, AppError> {
    if let Some(rejection) = structural_rejection(&event, field) {
        return Ok(Verdict::Rejected { rejection });
    }
    if let Some(reason) = missing_bond_accrued_interest_quarantine(tx, &event, instrument_kinds)? {
        return Ok(Verdict::Quarantined { reason });
    }
    let owner = event.owner;
    let idempotency_key = event.idempotency_key.clone();
    let recorded = append_checked_within(tx, vec![event.clone()], IdentityScope::Source)?;
    let removal = match recorded.first() {
        Some(Recorded::Duplicate { existing }) => tx.removal_of(owner, *existing)?,
        _ => None,
    };
    if mode.recognize_retry
        && removal.is_none()
        && let Some(Recorded::Duplicate { existing }) = recorded.first()
        && let Some(held) = tx.event(owner, *existing)?
    {
        // Only an attempt that declared no source minted a fresh one; an
        // attempt that declared one is compared on it, so two declared sources
        // under one key stay two different commands.
        let same = if event.idempotency_key.is_some() && !mode.source_declared {
            event.records_same_command_under_any_source(&held)
        } else {
            event.records_same_command(&held)
        };
        if same {
            // The key is held by a fact recording this very command. When an
            // earlier accepted row of this same batch wrote it, this row is a
            // duplicate of that row; otherwise the request is a retry of the
            // first call (ADR 0042 point 4) and repeats its `Provisional`.
            if mode.seen_in_batch {
                return Ok(Verdict::Duplicate {
                    existing: *existing,
                });
            }
            return Ok(Verdict::Provisional { event: *existing });
        }
        // The same key with a different payload is refused, never answered as
        // the first command's duplicate (ADR 0042 point 4).
        if event.idempotency_key.is_some() && event.idempotency_key == held.idempotency_key {
            return Err(AppError::IdempotencyKeyReused {
                route: mode.route.to_owned(),
            });
        }
        return Err(AppError::Conflict {
            what: format!(
                "the natural key of this row is held by event {:?}, which records a different \
                 command",
                existing
            ),
        });
    }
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
