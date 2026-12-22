//! Bond payment schedule synchronisation (§2.10 of the E3.4 spec).
//!
//! There are three differences from `sync_market`, each addressing a specific
//! pitfall:
//!
//! 1. **Pagination.** `sync_market` fetches one page at offset zero.
//!    Here the offset increases while at least one block returns rows: the source
//!    silently limits a page to one hundred rows, and the first request for a long issue
//!    returns a closed schedule ten years shorter than the real one.
//! 2. **Dictionary-based code translation.** Nominal repayment type, offer right type
//!    and currency codes are translated by reading the dictionary. An unknown code —
//!    causes failure naming the code, rather than skipping the row: a skipped row
//!    silently shortens the schedule.
//! 3. **Structural validation.** Completeness comprises three independent assertions,
//!    and «the source was read to the end» does not constitute completeness.
//!
//! An invariant violation does **not** cancel writing the snapshot: the snapshot is what
//! the source actually sent, and deleting it would mean losing
//! evidence. What is invalidated is the schedule's suitability for calculation.

use std::collections::BTreeMap;

use iaam_core::ids::InstrumentId;
use iaam_core::money::CurrencyCode;
use iaam_market::moex::bondization::{
    INDEXED_FACE_VALUE_TYPE, parse_bondization_page_with_indexing,
};
use iaam_market::moex::description::{parse_description, terms_request};
use iaam_market::moex::{PAGE_LIMIT, ScheduleQuery, schedule_request};
use iaam_market::observation::ObservedAt;
use iaam_market::schedule::completeness::{Completeness, validate_moex_profile};
use iaam_market::schedule::terms::IssueTerms;
use iaam_market::schedule::{
    CouponAmount, CouponPeriod, Knowledge, OfferWindow, PrincipalRepayment,
};
use iaam_store::market::MarketStore;
use iaam_store::schedule::{
    CouponPeriodRow, IssueTermsRow, OfferWindowRow, PrincipalRepaymentRow, ScheduleSnapshotRow,
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::error::AppError;
use crate::ports::OutboundHttp;

/// Schedule source identifier.
pub const SOURCE_ID: &str = "moex-iss";

/// Maximum number of pages.
///
/// A safeguard, not an expectation: an issue with monthly coupons over
/// thirty years has four pages. Exiting on the counter causes failure with a reason,
/// rather than a silent return: a silent return would be the same truncation, only
/// done by us.
const MAX_PAGES: u32 = 100;

/// What to synchronise.
#[derive(Debug, Clone)]
pub struct ScheduleSyncRequest {
    pub instrument: InstrumentId,
    pub secid: String,
}

/// Observable run state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleSyncResult {
    pub snapshot_id: String,
    /// Whether a new snapshot was written. `false` means the content matched
    /// the previous snapshot, and this is not an error but an event in the run trace.
    pub written: bool,
    pub pages_seen: Vec<u32>,
    pub completeness: Completeness,
}

fn invalid(field: &str, expected: &str, actual: &str) -> AppError {
    AppError::Invalid {
        field: field.to_owned(),
        expected: expected.to_owned(),
        actual: actual.to_owned(),
    }
}

/// What the source answered about one issue's payment schedule, before any
/// dictionary is consulted.
///
/// Reading and translating are separate steps because a publication does all
/// its network calls first and then writes one transaction (ADR 0042): the
/// dictionary the codes are translated through is read inside that
/// transaction, not before it.
pub(crate) struct ParsedSchedule {
    pub(crate) coupon_periods: Vec<CouponPeriod>,
    pub(crate) principal_repayments: Vec<PrincipalRepayment>,
    pub(crate) offer_windows: Vec<OfferWindow>,
    pub(crate) pages_seen: Vec<u32>,
    pub(crate) completeness: Completeness,
    pub(crate) observed_at: OffsetDateTime,
}

/// The three dictionaries the schedule's codes are translated through.
///
/// They are read together and passed as one value: a translation that
/// consulted two of them and skipped the third is the shape of a schedule
/// whose currency silently changed.
pub(crate) struct ScheduleDictionaries {
    pub(crate) repayment_kinds: BTreeMap<String, String>,
    pub(crate) offer_kinds: BTreeMap<String, String>,
    pub(crate) currencies: BTreeMap<String, String>,
}

/// One issue's schedule as the store's rows, with the verdict recorded beside
/// them.
pub(crate) struct ScheduleRows {
    pub(crate) header: ScheduleSnapshotRow,
    pub(crate) coupons: Vec<CouponPeriodRow>,
    pub(crate) repayments: Vec<PrincipalRepaymentRow>,
    pub(crate) windows: Vec<OfferWindowRow>,
    pub(crate) pages_seen: Vec<u32>,
    pub(crate) completeness: Completeness,
    /// Whether the schedule may be used for calculation.
    pub(crate) validated: bool,
    /// Why it may not, when the profile gave a reason.
    pub(crate) reason: Option<String>,
}

/// The source codes of one area, read from the store at hand.
pub(crate) fn source_codes(
    store: &MarketStore,
    domain: &str,
) -> Result<BTreeMap<String, String>, AppError> {
    store
        .market_source_codes(SOURCE_ID, domain)
        .map_err(|error| invalid("dictionary", domain, &error.to_string()))
}

/// The three dictionaries a schedule is translated through.
pub(crate) fn dictionaries(store: &MarketStore) -> Result<ScheduleDictionaries, AppError> {
    Ok(ScheduleDictionaries {
        repayment_kinds: source_codes(store, "principal_repayment_kind")?,
        offer_kinds: source_codes(store, "offer_kind")?,
        currencies: source_codes(store, "currency")?,
    })
}

/// Read and parse one issue's payment schedule.
///
/// The result is evidence, not a decision: whether it may be used for
/// calculation is [`schedule_rows`]'s verdict, and an issue outside the
/// profile keeps its parsed rows and loses only its suitability.
pub(crate) async fn read_schedule(
    transport: &dyn OutboundHttp,
    secid: &str,
    indexed_principal: bool,
) -> Result<ParsedSchedule, AppError> {
    let observed_at = ObservedAt(OffsetDateTime::now_utc());

    let mut coupon_periods: Vec<CouponPeriod> = Vec::new();
    let mut principal_repayments: Vec<PrincipalRepayment> = Vec::new();
    let mut offer_windows: Vec<OfferWindow> = Vec::new();
    let mut pages_seen: Vec<u32> = Vec::new();

    for page_index in 0..MAX_PAGES {
        let start = page_index * PAGE_LIMIT;
        let response = transport
            .send(schedule_request(ScheduleQuery { secid, start }))
            .await?;
        if !(200..300).contains(&response.status) {
            return Err(invalid(
                "status",
                "successful source response",
                &response.status.to_string(),
            ));
        }
        pages_seen.push(start);
        let page =
            parse_bondization_page_with_indexing(&response.body, observed_at, indexed_principal)
                .map_err(|error| invalid("body", "parseable schedule", &error.to_string()))?;
        // The result set ends only when a page is empty in ALL blocks at once.
        // The offset is shared, and amortisations end before coupons.
        if page.total_rows == 0 {
            break;
        }
        coupon_periods.extend(page.coupon_periods);
        principal_repayments.extend(page.principal_repayments);
        offer_windows.extend(page.offer_windows);

        if page_index + 1 == MAX_PAGES {
            return Err(invalid(
                "pages",
                "schedule shorter than the page limit",
                &MAX_PAGES.to_string(),
            ));
        }
    }

    let completeness = validate_moex_profile(&coupon_periods, &principal_repayments);
    Ok(ParsedSchedule {
        coupon_periods,
        principal_repayments,
        offer_windows,
        pages_seen,
        completeness,
        observed_at: observed_at.0,
    })
}

/// Translate a parsed schedule through the dictionaries and turn it into the
/// store's rows.
///
/// An unknown code fails here by name rather than being skipped: a skipped
/// row silently shortens the schedule, and «Other» would be a deliberate
/// decision not to parse it, which nobody made.
pub(crate) fn schedule_rows(
    parsed: &ParsedSchedule,
    instrument: InstrumentId,
    dictionaries: &ScheduleDictionaries,
) -> Result<ScheduleRows, AppError> {
    for repayment in &parsed.principal_repayments {
        if !dictionaries
            .repayment_kinds
            .contains_key(&repayment.source_kind)
        {
            return Err(invalid(
                "principal_repayment_kind",
                "code known to the source dictionary",
                &repayment.source_kind,
            ));
        }
    }
    for window in &parsed.offer_windows {
        if !dictionaries.offer_kinds.contains_key(&window.source_kind) {
            return Err(invalid(
                "offer_kind",
                "code known to the source dictionary",
                &window.source_kind,
            ));
        }
    }
    for period in &parsed.coupon_periods {
        if let CouponAmount::AmountFixed { currency, .. } = &period.amount
            && !dictionaries.currencies.contains_key((*currency).code())
        {
            return Err(invalid(
                "currency",
                "currency code known to the source dictionary",
                (*currency).code(),
            ));
        }
    }

    let (validated, reason) = match &parsed.completeness {
        Completeness::Validated => (true, None),
        Completeness::Incomplete { reason } => (false, Some(reason.clone())),
        // The issue is outside the profile's scope: the invariants do not
        // apply, so they cannot be declared satisfied.
        Completeness::Unknown => (false, Some("issue outside the source profile".to_owned())),
    };

    let coupons = parsed
        .coupon_periods
        .iter()
        .map(coupon_row)
        .collect::<Vec<_>>();
    let repayments = parsed
        .principal_repayments
        .iter()
        .map(repayment_row)
        .collect::<Vec<_>>();
    let windows = parsed
        .offer_windows
        .iter()
        .map(window_row)
        .collect::<Vec<_>>();
    let header = ScheduleSnapshotRow {
        instrument_id: instrument.inner().to_string(),
        source_id: SOURCE_ID.to_owned(),
        observed_at: parsed
            .observed_at
            .format(&Rfc3339)
            .map_err(|error| invalid("observed_at", "RFC 3339", &error.to_string()))?,
        content_hash: content_hash(&coupons, &repayments, &windows),
    };
    Ok(ScheduleRows {
        header,
        coupons,
        repayments,
        windows,
        pages_seen: parsed.pages_seen.clone(),
        completeness: parsed.completeness.clone(),
        validated,
        reason,
    })
}

/// Synchronise the payment schedule of one issue.
pub async fn sync_schedule(
    store: &mut MarketStore,
    transport: &dyn OutboundHttp,
    request: ScheduleSyncRequest,
) -> Result<ScheduleSyncResult, AppError> {
    let now_rfc3339 = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|error| invalid("observed_at", "RFC 3339", &error.to_string()))?;
    let indexed_principal = store
        .issue_terms_latest_face_value_type(
            &request.instrument.inner().to_string(),
            SOURCE_ID,
            &now_rfc3339,
        )
        .map_err(|error| invalid("issue_terms", "stored issue terms", &error.to_string()))?
        .as_deref()
        == Some(INDEXED_FACE_VALUE_TYPE);
    let parsed = read_schedule(transport, &request.secid, indexed_principal).await?;
    let rows = schedule_rows(&parsed, request.instrument, &dictionaries(store)?)?;
    let outcome = store
        .record_schedule_snapshot(&rows.header, &rows.coupons, &rows.repayments, &rows.windows)
        .map_err(|error| invalid("snapshot", "snapshot to be written", &error.to_string()))?;
    store
        .record_schedule_completeness(
            &outcome.snapshot_id,
            true,
            rows.validated,
            rows.reason.as_deref(),
            &rows.pages_seen,
        )
        .map_err(|error| {
            invalid(
                "completeness",
                "completeness to be recorded",
                &error.to_string(),
            )
        })?;

    Ok(ScheduleSyncResult {
        snapshot_id: outcome.snapshot_id,
        written: outcome.written,
        pages_seen: rows.pages_seen,
        completeness: rows.completeness,
    })
}

/// The issue's conditions as the source stated them, before translation.
pub(crate) struct ParsedTerms {
    pub(crate) terms: IssueTerms,
    pub(crate) observed_at: OffsetDateTime,
}

/// Read and parse the issue's conditions.
///
/// The conditions have their own endpoint, effective axis (`effective_from`)
/// and append-only table: they are read beside the schedule, not as a step of
/// it. Every run that reads them records an observation with its own
/// `observed_at` — what the source said that day — and deduplication is the
/// schedule snapshot's rule, not theirs.
pub(crate) async fn read_terms(
    transport: &dyn OutboundHttp,
    instrument: InstrumentId,
    secid: &str,
) -> Result<ParsedTerms, AppError> {
    let observed_at = ObservedAt(OffsetDateTime::now_utc());
    let response = transport.send(terms_request(secid)).await?;
    if !(200..300).contains(&response.status) {
        return Err(invalid(
            "status",
            "successful source response",
            &response.status.to_string(),
        ));
    }
    let terms = parse_description(&response.body, instrument, observed_at)
        .map_err(|error| invalid("body", "description to be parsed", &error.to_string()))?;
    Ok(ParsedTerms {
        terms,
        observed_at: observed_at.0,
    })
}

/// Translate parsed conditions into the store's row.
///
/// The currency code is stored as supplied by the source, but the dictionary
/// must know it: an unknown code reaching the database would become a second
/// currency alongside the rouble, and the positions would silently diverge.
pub(crate) fn terms_row(
    parsed: &ParsedTerms,
    instrument: InstrumentId,
    currencies: &BTreeMap<String, String>,
) -> Result<IssueTermsRow, AppError> {
    let terms = &parsed.terms;
    if let Knowledge::Known(code) = &terms.face_currency_code
        && !currencies.contains_key(code)
    {
        return Err(invalid(
            "currency",
            "currency code known to the source dictionary",
            code,
        ));
    }
    Ok(IssueTermsRow {
        instrument_id: instrument.inner().to_string(),
        source_id: SOURCE_ID.to_owned(),
        observed_at: parsed
            .observed_at
            .format(&Rfc3339)
            .map_err(|error| invalid("observed_at", "RFC 3339", &error.to_string()))?,
        // Unknown reaches the database as NULL. A default value
        // here would be plausible but incorrect accrued coupon interest.
        effective_from: terms.effective_from.known().map(ToString::to_string),
        maturity_date: terms.maturity_date.known().map(ToString::to_string),
        initial_face_value: terms
            .initial_face_value
            .known()
            .map(|value| value.inner().to_string()),
        current_face_value: terms
            .current_face_value
            .known()
            .map(|value| value.inner().to_string()),
        face_value_type: terms.face_value_type.known().cloned(),
        face_currency_code: terms.face_currency_code.known().cloned(),
        coupon_periods_per_year: terms
            .coupon_periods_per_year
            .known()
            .map(|value| i64::from(*value)),
        day_count: terms.day_count.known().cloned(),
        calendar: terms.calendar.known().cloned(),
        default_declared: terms.default_flags.declared,
        default_technical: terms.default_flags.technical,
    })
}

/// The obligation currency named by issue terms, translated through the
/// source dictionary. Unknown codes yield `None` rather than a guess.
pub(crate) fn face_currency(
    row: &IssueTermsRow,
    currencies: &BTreeMap<String, String>,
) -> Option<CurrencyCode> {
    row.face_currency_code
        .as_deref()
        .and_then(|code| currencies.get(code))
        .and_then(|meaning| CurrencyCode::from_code(meaning))
}

/// Synchronise issue terms.
///
/// A separate scenario rather than a schedule synchronisation step: issue terms have their own
/// endpoint, effective axis (`effective_from`) and append-only
/// table. Combining them would mean recording a new observation of the issue terms
/// every time the schedule changed, and vice versa.
pub async fn sync_issue_terms(
    store: &mut MarketStore,
    transport: &dyn OutboundHttp,
    instrument: InstrumentId,
    secid: &str,
) -> Result<(), AppError> {
    let parsed = read_terms(transport, instrument, secid).await?;
    let currencies = source_codes(store, "currency")?;
    let row = terms_row(&parsed, instrument, &currencies)?;
    let updated_currency = face_currency(&row, &currencies);
    store.with_immediate_transaction(
        |error| {
            invalid(
                "issue_terms",
                "issue terms to be recorded",
                &error.to_string(),
            )
        },
        |store| {
            store.record_issue_terms_within(&row).map_err(|error| {
                invalid(
                    "issue_terms",
                    "issue terms to be recorded",
                    &error.to_string(),
                )
            })?;
            if let Some(currency) = updated_currency {
                store
                    .update_instrument_denomination_currency_within(instrument, currency)
                    .map_err(|error| {
                        invalid(
                            "instrument",
                            "instrument denomination currency to be refreshed",
                            &error.to_string(),
                        )
                    })?;
            }
            Ok(())
        },
    )?;
    Ok(())
}

fn coupon_row(period: &CouponPeriod) -> CouponPeriodRow {
    let (status, per_unit, currency, rate) = match &period.amount {
        CouponAmount::AmountFixed { per_unit, currency } => (
            "amount_fixed",
            Some(per_unit.inner().to_string()),
            Some(currency.code().to_owned()),
            None,
        ),
        CouponAmount::RateFixedAmountUndetermined { rate_percent } => (
            "rate_fixed_amount_undetermined",
            None,
            None,
            Some(rate_percent.inner().to_string()),
        ),
        CouponAmount::Undetermined => ("undetermined", None, None, None),
    };
    CouponPeriodRow {
        period_start: period.period_start.to_string(),
        accrual_end: period.accrual_end.to_string(),
        payment_date: period.payment_date.to_string(),
        record_date: period.record_date.known().map(ToString::to_string),
        amount_status: status.to_owned(),
        amount_per_unit: per_unit,
        amount_currency: currency,
        rate_percent: rate,
        source_entry_id: period.source_entry_id.clone(),
    }
}

fn repayment_row(repayment: &PrincipalRepayment) -> PrincipalRepaymentRow {
    PrincipalRepaymentRow {
        repayment_date: repayment.repayment_date.to_string(),
        share_percent: repayment.share_percent.inner().to_string(),
        source_kind: repayment.source_kind.clone(),
        source_entry_id: repayment.source_entry_id.clone(),
    }
}

fn window_row(window: &OfferWindow) -> OfferWindowRow {
    OfferWindowRow {
        execution_date: window.execution_date.to_string(),
        submission_start: window.submission_start.known().map(ToString::to_string),
        submission_end: window.submission_end.known().map(ToString::to_string),
        price_percent: window
            .price_percent
            .known()
            .map(|value| value.inner().to_string()),
        agent: window.agent.known().cloned(),
        source_kind: window.source_kind.clone(),
        source_entry_id: window.source_entry_id.clone(),
    }
}

/// Snapshot content hash.
///
/// Calculated from table rows, not the response body: the body changes because of
/// fields outside the domain (current face value in each row,
/// rouble equivalent, number of days to maturity), and hashing it would mark
/// an unchanged schedule as changed every day.
fn content_hash(
    coupons: &[CouponPeriodRow],
    repayments: &[PrincipalRepaymentRow],
    windows: &[OfferWindowRow],
) -> String {
    let mut hasher = Sha256::new();
    for row in coupons {
        hasher.update(
            format!(
                "c|{}|{}|{}|{:?}|{}|{:?}|{:?}|{:?}\n",
                row.period_start,
                row.accrual_end,
                row.payment_date,
                row.record_date,
                row.amount_status,
                row.amount_per_unit,
                row.amount_currency,
                row.rate_percent
            )
            .as_bytes(),
        );
    }
    for row in repayments {
        hasher.update(
            format!(
                "p|{}|{}|{}\n",
                row.repayment_date, row.share_percent, row.source_kind
            )
            .as_bytes(),
        );
    }
    for row in windows {
        hasher.update(
            format!(
                "o|{}|{:?}|{:?}|{:?}|{:?}|{}\n",
                row.execution_date,
                row.submission_start,
                row.submission_end,
                row.price_percent,
                row.agent,
                row.source_kind
            )
            .as_bytes(),
        );
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
