//! Uploading and re-parsing reports.
//!
//! The report parser remains in `iaam-ingest`; this scenario only selects
//! it, records the parsed transactions and returns the outcome for each row.

use iaam_core::dates::{EffectiveOrder, EventDates};
use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
use iaam_core::event::{Confidence, Event, Relation};
use iaam_core::ids::{AccountId, EventId, OwnerId, PrincipalId, SourceId};
use iaam_core::instrument::AliasInterval;
use iaam_core::reconciliation::claim::AssertionPeriod;
use iaam_ingest::Verdict;
use iaam_ingest::csv_source::{Directory, ParsedRow};
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::operation::{NormalizationContext, normalize};
use iaam_ingest::report::finam::FinamParser;
use iaam_ingest::report::tinkoff::TinkoffParser;
use iaam_ingest::report::workbook::Workbook;
use iaam_ingest::report::{Broker, ParsedReport, ReportFormat as ParsedFormat, ReportParser};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::AppServices;
use crate::error::AppError;
use crate::ports::{
    AccountDetailView, AliasView, CustodyView, DocumentStored, DocumentToKeep, Principal,
    RequestReceipt, StoreTx, TxResult,
};
use crate::scenarios::import_session::AccountDirectory;

/// Route key in `request_receipts` for `POST /v1/documents` retries by the
/// document's content hash (ADR 0042 point 4). Explicit reparse does not share
/// this receipt so it can re-read a stored document after directory or parser
/// updates.
const DOCUMENT_RECEIPT_ROUTE: &str = "POST /v1/documents";
/// A single upload outcome with the row number from the source sheet.
#[derive(Debug, Clone, PartialEq)]
pub struct DocumentRowVerdict {
    pub row: u64,
    pub verdict: Verdict,
}

/// Document parsing result.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadedDocument {
    pub document_hash: String,
    pub source: SourceId,
    pub broker: Broker,
    pub format: ParsedFormat,
    pub parser_version: ParserVersion,
    pub period: Option<iaam_core::reconciliation::claim::AssertionPeriod>,
    pub rows: Vec<DocumentRowVerdict>,
}

enum UploadPreparation {
    Replayed(UploadedDocument),
    Parse(Directory),
}

struct ParsedDocument {
    parser_version: ParserVersion,
    broker: Broker,
    format: ParsedFormat,
    report: ParsedReport,
}

/// Parses and records a report without rejecting the document because of one bad row.
///
/// Any existing replay receipt is checked before reading the directory or
/// opening the workbook (ADR 0042 point 4). On a first upload, the directory
/// snapshot is read once, workbook parsing runs outside the write lock, and a
/// single write transaction then rechecks the receipt and directory freshness
/// before committing the document, its parsed rows, its control assertions and
/// the replay receipt (ADR 0042 points 1–4).
pub async fn upload_report(
    services: &AppServices,
    principal: &Principal,
    bytes: &[u8],
    account: Option<AccountId>,
) -> Result<UploadedDocument, AppError> {
    require_submit(principal)?;

    let raw_hash = hex_hash(bytes);
    let directory =
        match prepare_upload(services, principal.owner, raw_hash.clone(), account).await? {
            UploadPreparation::Replayed(replayed) => return Ok(replayed),
            UploadPreparation::Parse(directory) => directory,
        };

    upload_report_with_directory(services, principal, bytes, raw_hash, directory, account).await
}

async fn prepare_upload(
    services: &AppServices,
    owner: OwnerId,
    raw_hash: RawHash,
    account: Option<AccountId>,
) -> Result<UploadPreparation, AppError> {
    // Check the natural-key receipt outside a write transaction before reading
    // any directory table or opening the workbook, so a lost-response retry
    // returns the first answer even if a directory read would fail or change,
    // and never holds the write lock (ADR 0042 point 4).
    if let Some(stored) = services
        .store
        .request_receipt(owner, DOCUMENT_RECEIPT_ROUTE, raw_hash.as_str())
        .await?
    {
        let replayed = replay_or_conflict(&stored, account, raw_hash.as_str())?;
        return Ok(UploadPreparation::Replayed(replayed));
    }
    let directory = load_directory(services, owner).await?;
    Ok(UploadPreparation::Parse(directory))
}

async fn upload_report_with_directory(
    services: &AppServices,
    principal: &Principal,
    bytes: &[u8],
    raw_hash: RawHash,
    directory: Directory,
    account: Option<AccountId>,
) -> Result<UploadedDocument, AppError> {
    let parsed = parse_document(bytes, &directory)?;
    let request_hash = document_request_hash(
        parsed.broker,
        parsed.format,
        &parsed.parser_version,
        account,
    )?;
    let owner = principal.owner;
    let declared_by = PrincipalId(principal.token_id);
    let body = bytes.to_vec();

    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            // Recheck the natural-key receipt in case a concurrent upload
            // committed while this call was parsing the workbook (ADR 0042
            // point 4).
            if let Some(stored) =
                tx.request_receipt(owner, DOCUMENT_RECEIPT_ROUTE, raw_hash.as_str())?
            {
                let replayed = replay_or_conflict(&stored, account, raw_hash.as_str())?;
                return Ok(Box::new(replayed) as TxResult);
            }

            ensure_directory_unchanged(tx, owner, &directory, raw_hash.as_str())?;

            let (uploaded, inserted) = write_parsed_report_within(
                tx,
                DocumentWrite {
                    owner,
                    declared_by,
                    account,
                    raw_hash: raw_hash.clone(),
                    body,
                },
                &parsed,
            )?;
            // Only record a receipt when this call inserted the document row:
            // a pre-existing document without a receipt must not freeze a later
            // duplicate or quarantined verdict as the first answer.
            if inserted {
                tx.record_request_receipt(
                    owner,
                    DOCUMENT_RECEIPT_ROUTE,
                    raw_hash.as_str(),
                    &RequestReceipt {
                        request_hash,
                        response_status: 200,
                        response_body: encode_document_receipt(&uploaded)?,
                    },
                )?;
            }
            Ok(Box::new(uploaded) as TxResult)
        }))
        .await?;

    result
        .downcast::<UploadedDocument>()
        .map(|uploaded| *uploaded)
        .map_err(|_| AppError::Store("document upload returned an unexpected result".to_owned()))
}

/// Re-parses the document the system kept, or the one the caller supplied.
///
/// The bytes are optional because every upload is stored: an agent that wants a
/// document parsed again names it by its hash and holds none of the owner's
/// data, which is the arrangement the design requires of it. Supplying them
/// remains possible, and their hash is still checked, for documents uploaded
/// before the system began storing sources — those recorded facts and kept no
/// body, so a reparse of one has nothing to read. That fallback closes behind
/// itself: parsing the supplied bytes stores them, and the next reparse of the
/// same document needs none.
///
/// Explicit reparse does not read or overwrite the `POST /v1/documents` upload
/// receipt, so fixing the directory or upgrading the parser allows previously
/// missed rows to be recorded. It still runs inside one transaction, rechecks
/// directory freshness before committing, and deduplicates existing document,
/// row and control assertion keys so repeating it writes no duplicates.
pub async fn reparse_report(
    services: &AppServices,
    principal: &Principal,
    document_hash: &str,
    bytes: Option<&[u8]>,
    account: Option<AccountId>,
) -> Result<UploadedDocument, AppError> {
    // The scope is checked before the store is touched: a caller who may not
    // submit must not learn from the refusal whether a document with this hash
    // exists (§14).
    require_submit(principal)?;
    let Some(requested) = RawHash::parse(document_hash) else {
        return Err(AppError::Invalid {
            field: "document".into(),
            expected: "SHA-256 of the source document".into(),
            actual: document_hash.to_owned(),
        });
    };
    let body = if let Some(bytes) = bytes {
        let actual = hex_hash(bytes);
        if actual != requested {
            return Err(AppError::Invalid {
                field: "document".into(),
                expected: "source with the specified SHA-256".into(),
                actual: actual.as_str().to_owned(),
            });
        }
        bytes.to_vec()
    } else {
        let stored = services
            .store
            .load_document_body(principal.owner, requested.clone())
            .await?;
        let Some(body) = stored else {
            return Err(AppError::Invalid {
                field: "document".into(),
                expected: "a document the system kept, or its bytes in the request body".into(),
                actual: "nothing stored under this hash, and no bytes sent: the document was \
                         uploaded before the system began storing sources, or belongs to \
                         another owner"
                    .into(),
            });
        };
        body
    };
    let directory = load_directory(services, principal.owner).await?;
    reparse_report_with_directory(services, principal, &body, requested, directory, account).await
}

async fn reparse_report_with_directory(
    services: &AppServices,
    principal: &Principal,
    bytes: &[u8],
    raw_hash: RawHash,
    directory: Directory,
    account: Option<AccountId>,
) -> Result<UploadedDocument, AppError> {
    let parsed = parse_document(bytes, &directory)?;
    let owner = principal.owner;
    let declared_by = PrincipalId(principal.token_id);
    let body = bytes.to_vec();

    let result = services
        .store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            ensure_directory_unchanged(tx, owner, &directory, raw_hash.as_str())?;
            let (uploaded, _inserted) = write_parsed_report_within(
                tx,
                DocumentWrite {
                    owner,
                    declared_by,
                    account,
                    raw_hash,
                    body,
                },
                &parsed,
            )?;
            Ok(Box::new(uploaded) as TxResult)
        }))
        .await?;

    result
        .downcast::<UploadedDocument>()
        .map(|uploaded| *uploaded)
        .map_err(|_| AppError::Store("document reparse returned an unexpected result".to_owned()))
}

fn parse_document(bytes: &[u8], directory: &Directory) -> Result<ParsedDocument, AppError> {
    let workbook = Workbook::open(bytes).map_err(|error| AppError::Invalid {
        field: "document".into(),
        expected: "supported report workbook".into(),
        actual: error.to_string(),
    })?;
    let parser = detect_parser(&workbook)?;
    let parser_version = parser.version();
    let broker = parser.broker();
    let format = parser.format();
    let report = parser.parse(&workbook, directory);
    Ok(ParsedDocument {
        parser_version,
        broker,
        format,
        report,
    })
}

struct DocumentWrite {
    owner: OwnerId,
    declared_by: PrincipalId,
    account: Option<AccountId>,
    raw_hash: RawHash,
    body: Vec<u8>,
}

fn write_parsed_report_within(
    tx: &mut dyn StoreTx,
    write: DocumentWrite,
    parsed: &ParsedDocument,
) -> Result<(UploadedDocument, bool), AppError> {
    let DocumentWrite {
        owner,
        declared_by,
        account,
        raw_hash,
        body,
    } = write;
    let report = &parsed.report;
    if account.is_none() && !report.sections.claims().is_empty() {
        return Err(AppError::Invalid {
            field: "account".into(),
            expected: "account identifier for control sections".into(),
            actual: "not specified".into(),
        });
    }
    let control_target = match account {
        Some(account) => {
            let Some(period) = report.period else {
                return Err(AppError::Invalid {
                    field: "period".into(),
                    expected: "reporting period".into(),
                    actual: "not specified".into(),
                });
            };
            Some((account, period))
        }
        None => None,
    };

    // The document is kept before its rows become facts, inside the same
    // transaction, so a kill or error leaves neither the document nor any
    // of its rows or control assertions behind (ADR 0042 point 1).
    let stored_document = tx.keep_document(DocumentToKeep {
        id: SourceId::new_random(),
        owner,
        broker: parsed.broker.code().to_owned(),
        format: parsed.format.code().to_owned(),
        parser_version: parsed.parser_version.clone(),
        document_hash: raw_hash.clone(),
        body,
    })?;
    let (source, inserted) = match stored_document {
        DocumentStored::Inserted { id } => (id, true),
        DocumentStored::AlreadyPresent { existing } => (existing, false),
    };
    let mut rows =
        submit_rows_within(tx, owner, source, &parsed.parser_version, &raw_hash, report)?;

    for unsupported in &report.unsupported {
        rows.push(DocumentRowVerdict {
            row: unsupported.locator.row,
            verdict: Verdict::Unsupported {
                reason: unsupported.reason.code().to_owned(),
            },
        });
    }
    rows.sort_by_key(|row| row.row);

    if let Some((account, period)) = control_target {
        append_control_assertions_within(
            tx,
            AssertionOrigin {
                owner,
                declared_by,
                account,
                source,
                parser_version: parsed.parser_version.clone(),
            },
            period,
            &raw_hash,
            report,
        )?;
    }

    let uploaded = UploadedDocument {
        document_hash: raw_hash.as_str().to_owned(),
        source,
        broker: parsed.broker,
        format: parsed.format,
        parser_version: parsed.parser_version.clone(),
        period: report.period,
        rows,
    };
    Ok((uploaded, inserted))
}

async fn load_directory(services: &AppServices, owner: OwnerId) -> Result<Directory, AppError> {
    let accounts = services.store.list_account_details(owner).await?;
    let places = services.directory.list_custody_places(owner).await?;
    let aliases = services.directory.list_aliases().await?;
    Ok(directory_from_views(accounts, places, aliases))
}

fn load_directory_within(tx: &mut dyn StoreTx, owner: OwnerId) -> Result<Directory, AppError> {
    let accounts = tx.list_account_details(owner)?;
    let places = tx.list_custody_places(owner)?;
    let aliases = tx.list_aliases()?;
    Ok(directory_from_views(accounts, places, aliases))
}

fn directory_from_views(
    accounts: Vec<AccountDetailView>,
    places: Vec<CustodyView>,
    aliases: Vec<AliasView>,
) -> Directory {
    let mut directory = Directory {
        accounts: AccountDirectory::from_accounts(accounts).names(),
        ..Directory::default()
    };
    for place in places {
        directory
            .custodies
            .entry(place.title)
            .or_default()
            .push(place.id);
    }
    for ids in directory.custodies.values_mut() {
        ids.sort();
    }
    for alias in aliases {
        directory.instruments.entry(alias.value).or_default().push((
            alias.namespace,
            AliasInterval {
                valid_from: alias.valid_from,
                valid_to: alias.valid_to,
            },
            alias.instrument,
        ));
    }
    for entries in directory.instruments.values_mut() {
        entries.sort_by(|left, right| {
            (&left.0, left.1.valid_from, left.1.valid_to, left.2).cmp(&(
                &right.0,
                right.1.valid_from,
                right.1.valid_to,
                right.2,
            ))
        });
    }
    directory
}

fn ensure_directory_unchanged(
    tx: &mut dyn StoreTx,
    owner: OwnerId,
    expected: &Directory,
    document_hash: &str,
) -> Result<(), AppError> {
    let current = load_directory_within(tx, owner)?;
    if current != *expected {
        return Err(AppError::Conflict {
            what: format!(
                "directory changed while parsing document {document_hash}; retry the request"
            ),
        });
    }
    Ok(())
}

fn replay_or_conflict(
    stored: &RequestReceipt,
    account: Option<AccountId>,
    document_hash: &str,
) -> Result<UploadedDocument, AppError> {
    let replayed = decode_document_receipt(&stored.response_body)?;
    let parser = parser_for(replayed.broker, replayed.format)?;
    let request_hash =
        document_request_hash(replayed.broker, replayed.format, &parser.version(), account)?;
    if stored.request_hash == request_hash {
        return Ok(replayed);
    }
    Err(AppError::Conflict {
        what: format!(
            "document {document_hash} was already recorded under another account or parser version"
        ),
    })
}

fn parser_for(broker: Broker, format: ParsedFormat) -> Result<&'static dyn ReportParser, AppError> {
    static TINKOFF: TinkoffParser = TinkoffParser;
    static FINAM: FinamParser = FinamParser;
    match (broker, format) {
        (Broker::Tinkoff, ParsedFormat::Xlsx) => Ok(&TINKOFF),
        (Broker::Finam, ParsedFormat::Xls) => Ok(&FINAM),
        (broker, format) => Err(AppError::Store(format!(
            "document upload answer contains unsupported broker/format pair: {}/{}",
            broker.code(),
            format.code()
        ))),
    }
}

/// The permission both entry points need.
///
/// One function rather than the same check written twice: a reparse that
/// forgot it would let a read-only token drive an ingestion.
fn require_submit(principal: &Principal) -> Result<(), AppError> {
    if principal.scope.may_submit() {
        return Ok(());
    }
    Err(AppError::Invalid {
        field: "scope".into(),
        expected: "permission to submit transactions".into(),
        actual: principal.scope.code().to_owned(),
    })
}

fn detect_parser(workbook: &Workbook) -> Result<&'static dyn ReportParser, AppError> {
    // The list is fixed and exhaustive: adding a broker requires an explicit
    // change to the selection point, not a silent fallback parser.
    static TINKOFF: TinkoffParser = TinkoffParser;
    static FINAM: FinamParser = FinamParser;
    let mut found: Option<&'static dyn ReportParser> = None;
    for parser in [&TINKOFF as &dyn ReportParser, &FINAM as &dyn ReportParser] {
        if !parser.recognises(workbook) {
            continue;
        }
        if let Some(first) = found {
            return Err(AppError::Invalid {
                field: "document".into(),
                expected: "workbook unambiguously identified by a single parser".into(),
                actual: format!("{} and {}", first.broker().code(), parser.broker().code()),
            });
        }
        found = Some(parser);
    }
    found.ok_or_else(|| AppError::Invalid {
        field: "document".into(),
        expected: "supported T-Investments or Finam report".into(),
        actual: "workbook not recognised".into(),
    })
}

fn submit_rows_within(
    tx: &mut dyn StoreTx,
    owner: OwnerId,
    source: SourceId,
    parser_version: &ParserVersion,
    raw_hash: &RawHash,
    report: &ParsedReport,
) -> Result<Vec<DocumentRowVerdict>, AppError> {
    let mut rows = Vec::with_capacity(report.rows.len());
    let document_hash = raw_hash.as_str();
    for located in &report.rows {
        let ParsedRow::Operation(operation) = &located.outcome else {
            if let ParsedRow::Rejected(rejection) = &located.outcome {
                rows.push(DocumentRowVerdict {
                    row: located.locator.row,
                    verdict: Verdict::Rejected {
                        rejection: rejection.clone(),
                    },
                });
            }
            continue;
        };
        let mut normalized = match normalize(
            operation,
            &NormalizationContext {
                owner,
                source,
                // The report parser that recognised this workbook, and the one
                // place this channel says so. It used to be stamped here a
                // second time, over an `ingest/manual/1` `normalize` had
                // already written, which is how every other channel came to
                // record a version nothing had read it with (`iaam-h69n`).
                parser_version: parser_version.clone(),
            },
        ) {
            Ok(normalized) => normalized,
            Err(rejection) => {
                rows.push(DocumentRowVerdict {
                    row: located.locator.row,
                    verdict: Verdict::Rejected { rejection },
                });
                continue;
            }
        };
        // The hash, and nothing else. A report row is identified by the
        // document it came off and its locator (§10.6, level 4), while
        // `normalize` has no document and fingerprints the row's own contents.
        // Rebuilding the whole provenance to change this one field is what used
        // to drop every other field the normaliser had filled.
        normalized.event.provenance = normalized.event.provenance.with_raw_hash(raw_hash.clone());
        normalized.event.idempotency_key = Some(format!(
            "report:{document_hash}:row:{}",
            located.locator.row
        ));
        // Shape, persistence and verdict are the shared ingestion foundation: a local copy here
        // would silently diverge from operations (`scenarios/ingest.rs`).
        let verdict =
            crate::scenarios::ingest::record_candidate_within(tx, normalized.event, "operation")?;
        rows.push(DocumentRowVerdict {
            row: located.locator.row,
            verdict,
        });
    }
    Ok(rows)
}

/// Where the assertions came from: owner, account and parsing provenance.
///
/// A dedicated type rather than five consecutive parameters: arguments with the same meaning,
/// listed in sequence, are eventually swapped — and the account
/// silently ends up under the wrong owner because both fields have the same type.
struct AssertionOrigin {
    owner: OwnerId,
    declared_by: PrincipalId,
    account: AccountId,
    source: SourceId,
    parser_version: ParserVersion,
}

fn append_control_assertions_within(
    tx: &mut dyn StoreTx,
    origin: AssertionOrigin,
    period: AssertionPeriod,
    raw_hash: &RawHash,
    report: &ParsedReport,
) -> Result<(), AppError> {
    let AssertionOrigin {
        owner,
        declared_by,
        account,
        source,
        parser_version,
    } = origin;
    let document_hash = raw_hash.as_str();
    let provenance =
        Provenance::new(source, raw_hash.clone(), parser_version).with_declared_by(declared_by);
    let events: Vec<Event> = report
        .sections
        .claims()
        .into_iter()
        .enumerate()
        .map(|(sequence, claim)| Event {
            id: EventId::new_random(),
            owner,
            account,
            kind: iaam_core::event::kind::EventKind::ControlAssertion { period, claim },
            dates: EventDates::empty(),
            order: EffectiveOrder::new(period.to, sequence as u32),
            legs: Vec::new(),
            provenance: provenance.clone(),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: Some(format!("report:{document_hash}:control:{sequence}")),
        })
        .collect();
    if !events.is_empty() {
        let _ = crate::scenarios::ingest::append_checked_within(tx, events, IdentityScope::Source)?;
    }
    Ok(())
}

#[derive(Serialize)]
struct DocumentRequestFingerprint<'a> {
    broker: &'a str,
    format: &'a str,
    parser_version: &'a str,
    account: Option<uuid::Uuid>,
}

fn document_request_hash(
    broker: Broker,
    format: ParsedFormat,
    parser_version: &ParserVersion,
    account: Option<AccountId>,
) -> Result<String, AppError> {
    let fingerprint = DocumentRequestFingerprint {
        broker: broker.code(),
        format: format.code(),
        parser_version: &parser_version.0,
        account: account.map(|id| id.inner()),
    };
    let encoded = serde_json::to_vec(&fingerprint).map_err(|error| {
        AppError::Store(format!(
            "document request fingerprint could not be encoded: {error}"
        ))
    })?;
    let digest = Sha256::digest(&encoded);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[derive(Serialize, Deserialize)]
struct StoredDocumentReceipt {
    document_hash: String,
    source: SourceId,
    broker: String,
    format: String,
    parser_version: ParserVersion,
    period: Option<AssertionPeriod>,
    rows: Vec<StoredRowVerdict>,
}

#[derive(Serialize, Deserialize)]
struct StoredRowVerdict {
    row: u64,
    verdict: Verdict,
}

fn encode_document_receipt(document: &UploadedDocument) -> Result<String, AppError> {
    let receipt = StoredDocumentReceipt {
        document_hash: document.document_hash.clone(),
        source: document.source,
        broker: document.broker.code().to_owned(),
        format: document.format.code().to_owned(),
        parser_version: document.parser_version.clone(),
        period: document.period,
        rows: document
            .rows
            .iter()
            .map(|row| StoredRowVerdict {
                row: row.row,
                verdict: row.verdict.clone(),
            })
            .collect(),
    };
    serde_json::to_string(&receipt).map_err(|error| {
        AppError::Store(format!(
            "document upload answer could not be recorded: {error}"
        ))
    })
}

fn decode_document_receipt(raw: &str) -> Result<UploadedDocument, AppError> {
    let receipt: StoredDocumentReceipt = serde_json::from_str(raw).map_err(|error| {
        AppError::Store(format!(
            "document upload answer cannot be read by this build: {error}"
        ))
    })?;
    let broker = match receipt.broker.as_str() {
        "tinkoff" => Broker::Tinkoff,
        "finam" => Broker::Finam,
        other => {
            return Err(AppError::Store(format!(
                "document upload answer contains unknown broker code: {other}"
            )));
        }
    };
    let format = match receipt.format.as_str() {
        "xlsx" => ParsedFormat::Xlsx,
        "xls" => ParsedFormat::Xls,
        other => {
            return Err(AppError::Store(format!(
                "document upload answer contains unknown report format: {other}"
            )));
        }
    };
    Ok(UploadedDocument {
        document_hash: receipt.document_hash,
        source: receipt.source,
        broker,
        format,
        parser_version: receipt.parser_version,
        period: receipt.period,
        rows: receipt
            .rows
            .into_iter()
            .map(|row| DocumentRowVerdict {
                row: row.row,
                verdict: row.verdict,
            })
            .collect(),
    })
}

/// The document's identity.
///
/// The return type is [`RawHash`] rather than a string because the digest of a
/// SHA-256 is always a valid one: handing back a string would oblige every
/// caller to re-parse it and to write an arm for a failure that cannot occur.
pub(super) fn hex_hash(bytes: &[u8]) -> RawHash {
    let digest = Sha256::digest(bytes);
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    RawHash::parse(&hex).expect("a SHA-256 digest is 64 hexadecimal characters")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use iaam_core::custody::CustodyOrigin;
    use iaam_core::ids::{AccountId, CustodyId, InstrumentId, OwnerId, SourceId};
    use iaam_core::instrument::{AliasInterval, AliasNamespace, CurrencyRoles};
    use iaam_core::money::CurrencyCode;
    use iaam_store::SqliteStore;
    use iaam_store::reference::{AccountRecord, AliasRecord, CustodyRecord, InstrumentRecord};
    use time::macros::date;
    use uuid::Uuid;

    use super::{
        hex_hash, load_directory, reparse_report_with_directory, upload_report_with_directory,
    };
    use crate::AppServices;
    use crate::adapters::sqlite::SqliteAdapter;
    use crate::error::AppError;
    use crate::ports::{Clock, Principal, Scope};

    const SYNTHETIC_REPORT: &[u8] =
        include_bytes!("../../../../tests/fixtures/reports/tinkoff-synthetic.xlsx").as_slice();

    struct FixedClock;

    impl Clock for FixedClock {
        fn today(&self) -> time::Date {
            date!(2026 - 02 - 01)
        }
    }

    fn test_services() -> (AppServices, tempfile_path::TempDb) {
        let db = tempfile_path::TempDb::new("doc-stale-dir");
        let store = SqliteStore::open(&db.path).expect("create database");
        let adapter = Arc::new(SqliteAdapter::new(store));
        let services = AppServices::new(
            adapter.clone(),
            adapter.clone(),
            adapter.clone(),
            adapter,
            Arc::new(FixedClock),
        );
        (services, db)
    }

    mod tempfile_path {
        use std::path::PathBuf;
        use uuid::Uuid;

        pub struct TempDb {
            dir: PathBuf,
            pub path: PathBuf,
        }

        impl TempDb {
            pub fn new(label: &str) -> Self {
                let dir = std::env::temp_dir().join(format!("iaam-{label}-{}", Uuid::new_v4()));
                std::fs::create_dir_all(&dir).expect("temp dir");
                let path = dir.join("iaam.db");
                Self { dir, path }
            }
        }

        impl Drop for TempDb {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
    }

    #[test]
    fn document_identity_is_a_stable_sha256_hex() {
        assert_eq!(
            hex_hash(b"iaam").as_str(),
            "9b04d18aa56c16fde8f892a4ca34726b65abd2e2f2c9e9e03b475775f6e345e2"
        );
    }

    #[tokio::test]
    async fn upload_and_reparse_refuse_with_conflict_when_printed_name_is_reassigned_before_write()
    {
        let (services, db) = test_services();
        let owner = OwnerId::new_random();
        let account_a = AccountId::new_random();
        let account_b = AccountId::new_random();
        let custody = CustodyId::new_random();
        let instrument = InstrumentId::new_random();
        let principal = Principal {
            token_id: Uuid::new_v4(),
            owner,
            scope: Scope::Owner,
        };

        {
            let store = SqliteStore::open_existing(&db.path).expect("reopen to seed");
            store
                .upsert_account(&AccountRecord {
                    id: account_a,
                    owner,
                    title: "INVEST-001".to_owned(),
                    institution: Some("Invented Broker".to_owned()),
                })
                .expect("seed account a");
            store
                .upsert_account(&AccountRecord {
                    id: account_b,
                    owner,
                    title: "OTHER-001".to_owned(),
                    institution: Some("Invented Broker".to_owned()),
                })
                .expect("seed account b");
            store
                .upsert_custody_place(&CustodyRecord {
                    id: custody,
                    owner,
                    title: "НРД".to_owned(),
                    institution: Some("Invented Depository".to_owned()),
                    origin: CustodyOrigin::Declared,
                })
                .expect("seed custody");
            store
                .upsert_instrument(&InstrumentRecord {
                    id: instrument,
                    kind: None,
                    symbol: "BOND-X".to_owned(),
                    title: "Invented Bond X".to_owned(),
                    blocked_tca_flag: false,
                    currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                    lineage: None,
                    metadata: None,
                })
                .expect("seed instrument");
            store
                .record_alias(&AliasRecord {
                    namespace: AliasNamespace::Ticker,
                    value: "BOND-X".to_owned(),
                    instrument,
                    interval: AliasInterval {
                        valid_from: date!(1900 - 01 - 01),
                        valid_to: None,
                    },
                    source: SourceId::declared(owner, account_a, "seed"),
                })
                .expect("seed alias");
        }

        let stale_directory = load_directory(&services, owner)
            .await
            .expect("load initial directory");

        // Reassign the printed name from account A to account B while keeping both accounts.
        {
            let store = SqliteStore::open_existing(&db.path).expect("reopen to reassign title");
            store
                .upsert_account(&AccountRecord {
                    id: account_a,
                    owner,
                    title: "OLD-001".to_owned(),
                    institution: Some("Invented Broker".to_owned()),
                })
                .expect("rename account a");
            store
                .upsert_account(&AccountRecord {
                    id: account_b,
                    owner,
                    title: "INVEST-001".to_owned(),
                    institution: Some("Invented Broker".to_owned()),
                })
                .expect("assign printed name to account b");
        }

        let raw_hash = hex_hash(SYNTHETIC_REPORT);
        let upload = upload_report_with_directory(
            &services,
            &principal,
            SYNTHETIC_REPORT,
            raw_hash.clone(),
            stale_directory.clone(),
            Some(account_a),
        )
        .await;
        assert!(
            matches!(upload, Err(AppError::Conflict { .. })),
            "upload must refuse stale directory with Conflict: {upload:?}"
        );

        let reparse = reparse_report_with_directory(
            &services,
            &principal,
            SYNTHETIC_REPORT,
            raw_hash,
            stale_directory,
            Some(account_a),
        )
        .await;
        assert!(
            matches!(reparse, Err(AppError::Conflict { .. })),
            "reparse must refuse stale directory with Conflict: {reparse:?}"
        );

        let reopened = SqliteStore::open_existing(&db.path).expect("reopen to verify empty");
        for table in ["source_documents", "events", "request_receipts"] {
            let count: i64 = reopened
                .connection()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count rows");
            assert_eq!(count, 0, "expected {table} to stay empty after conflict");
        }
    }
}
