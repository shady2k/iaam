//! Read-only T-Invest reconciliation diagnostic.
//!
//! One command answers two questions about a copy of the database the
//! operator was handed, without writing to it and without printing any
//! identifier, amount, date or raw payload it reads:
//!
//! 1. What stands behind each open broker refusal: which reconciliation
//!    dimensions it withheld, which journal operation kind it carries, the
//!    signs of its quantity and payment, whether a journal event with its own
//!    operation identifier exists (and whether that match is ambiguous), and
//!    how far the nearest withdrawal of the same instrument is.
//! 2. Where the broker's own money movements and the journal's monetary legs
//!    differ, grouped by the operation kind both sides name, per currency and
//!    with the pairing between broker rows and journal events counted.
//!
//! Everything printed is either a fixed label from this module's own
//! vocabularies, a code from the embedded T-Invest kind dictionary, or the
//! sign and order of magnitude of a number. Values are only ever compared
//! here: the report is a comparison, never a value.
//!
//! The broker is read through the two documented read-only calls the sync
//! itself uses — the portfolio and the legacy operations listing — over the
//! instance's own outbound gateway and quota. The response bodies never leave
//! this module and no error body or error chain is printed: a failure becomes
//! an `error_kind` and, where T-Invest answered, its `status_code`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;

use iaam_broker::credentials::{BrokerToken, SealedToken, open};
use iaam_broker::environment::Environment;
use iaam_broker::tinkoff::dictionary_seed::TINKOFF_OPERATION_KINDS;
use iaam_broker::tinkoff::{TinkoffClient, TinkoffError};
use iaam_core::ids::AccountId;
use iaam_core::instrument::InstrumentKind;
use iaam_http::{BrokerEgress, Gateway, RequestAllowance};
use iaam_store::SqliteStore;
use iaam_store::broker_access::SoleOwner;
use iaam_store::documents::BrokerCode;
use iaam_store::tinvest_diagnostic::{
    DiagnosticCashTotal, DiagnosticEvent, DiagnosticInstrumentKind, DiagnosticRefusal,
    DiagnosticSecurityLeg,
};
use serde_json::{Map, Value, json};
use time::format_description::well_known::Iso8601;
use time::{Date, Duration};

use crate::config::Places;
use crate::read_broker_key;

/// The longest window the command accepts.
///
/// Two weeks is enough for the single reconciliation interval under
/// investigation and small enough that the legacy listing stays one bounded
/// answer; a wider question is a different diagnostic, not a longer one.
const MAX_DAYS: i64 = 14;

/// Days around the refusal in which a withdrawal of the same instrument is
/// looked for.
const WITHDRAWAL_WINDOW_DAYS: i64 = 60;

/// One read-only T-Invest reconciliation diagnostic.
#[derive(Debug, clap::Args)]
pub(super) struct Args {
    /// Path to a consistent SQLite copy of the instance, separate from the
    /// configured database.
    #[arg(long)]
    database_copy: PathBuf,
    /// First UTC date of the window (YYYY-MM-DD, inclusive).
    #[arg(long)]
    from: String,
    /// Last UTC date of the window (YYYY-MM-DD, inclusive).
    #[arg(long)]
    to: String,
}

/// What the command refuses with.
///
/// Every text is fixed and names no value: the error a caller reads cannot
/// carry an account, an amount, a date or a response body, because there is
/// nothing here to carry one.
#[derive(Debug, thiserror::Error)]
pub(super) enum DiagnosticError {
    #[error("use an inclusive UTC range of at most 14 days in YYYY-MM-DD format")]
    Range,
    #[error("the instance paths could not be resolved")]
    Places,
    #[error("the database copy must be a separate file from the configured instance database")]
    Copy,
    #[error("could not open or read the database copy")]
    Database,
    #[error("the copy must contain one owner with an active T-Invest production credential")]
    Access,
    #[error("could not read the broker key or decrypt the T-Invest credential")]
    Key,
    #[error("T-Invest egress is disabled or its switch is invalid")]
    Egress,
    #[error("could not open the instance's outbound gateway")]
    Gateway,
}

pub(super) async fn run(
    args: Args,
    get: &impl Fn(&str) -> Option<OsString>,
) -> Result<Value, DiagnosticError> {
    let parse = |text: &str| Date::parse(text, &Iso8601::DATE).map_err(|_| DiagnosticError::Range);
    let from = parse(&args.from)?;
    let to = parse(&args.to)?;
    let days = (to - from).whole_days();
    if !(0..=MAX_DAYS).contains(&days) || to.next_day().is_none() {
        return Err(DiagnosticError::Range);
    }

    let places = Places::from_lookup(get).map_err(|_| DiagnosticError::Places)?;
    let copy = std::fs::metadata(&args.database_copy).map_err(|_| DiagnosticError::Database)?;
    let instance = std::fs::metadata(&places.database.path).map_err(|_| DiagnosticError::Places)?;
    if (copy.dev(), copy.ino()) == (instance.dev(), instance.ino()) {
        return Err(DiagnosticError::Copy);
    }
    let store =
        SqliteStore::open_read_only(&args.database_copy).map_err(|_| DiagnosticError::Database)?;
    let stored = store
        .broker_egress()
        .map_err(|_| DiagnosticError::Database)?;
    let egress = BrokerEgress::resolve(get, stored.enabled).map_err(|_| DiagnosticError::Egress)?;
    if egress == BrokerEgress::Off {
        return Err(DiagnosticError::Egress);
    }
    let key_place = places
        .broker_key
        .as_ref()
        .map_err(|_| DiagnosticError::Places)?;
    let key = read_broker_key(&key_place.path).map_err(|_| DiagnosticError::Key)?;
    let token = credentials(&store, &key)?;
    let gateway = Gateway::production_uncached(egress, &places.database.path)
        .map_err(|_| DiagnosticError::Gateway)?;
    let client = TinkoffClient::new(Environment::Prod, token, Arc::new(gateway));
    collect(&store, &client, from, to).await
}

fn credentials(
    store: &SqliteStore,
    key: &iaam_broker::credentials::Key,
) -> Result<BrokerToken, DiagnosticError> {
    let SoleOwner::Single(owner) = store
        .sole_token_owner()
        .map_err(|_| DiagnosticError::Database)?
    else {
        return Err(DiagnosticError::Access);
    };
    let broker = BrokerCode::parse("tinkoff").expect("fixed broker code");
    let access = store
        .find_broker_access(owner, &broker, Environment::Prod.code())
        .map_err(|_| DiagnosticError::Database)?
        .ok_or(DiagnosticError::Access)?;
    open(key, &SealedToken::of(access.nonce, access.ciphertext)).map_err(|_| DiagnosticError::Key)
}

/// Everything the copy alone can answer.
struct CopyRows {
    account: AccountId,
    refusals: Vec<DiagnosticRefusal>,
    events: Vec<DiagnosticEvent>,
    withdrawals: Vec<DiagnosticSecurityLeg>,
    cash: Vec<DiagnosticCashTotal>,
    instrument_kinds: HashMap<String, Option<String>>,
}

async fn collect(
    store: &SqliteStore,
    client: &TinkoffClient,
    from: Date,
    to: Date,
) -> Result<Value, DiagnosticError> {
    let SoleOwner::Single(owner) = store
        .sole_token_owner()
        .map_err(|_| DiagnosticError::Database)?
    else {
        return Err(DiagnosticError::Access);
    };
    let bound: HashMap<_, _> = store
        .diagnostic_tinvest_bindings(owner)
        .map_err(|_| DiagnosticError::Database)?
        .into_iter()
        .map(|binding| (binding.account, binding.broker_account))
        .collect();
    let rows = read_copy(store, from, to, &bound)?;

    let allowance = RequestAllowance::new(host_requests(rows.len()));
    let from_timestamp = format!("{from}T00:00:00Z");
    let to_timestamp = format!("{to}T23:59:59.999999999Z");

    let mut reports = Vec::new();
    for (index, account) in rows.into_iter().enumerate() {
        let mut report = Map::new();
        report.insert("label".to_owned(), json!(format!("account-{}", index + 1)));
        let refusals: Vec<Value> = account
            .refusals
            .iter()
            .map(|refusal| refusal_view(refusal, &account))
            .collect();
        report.insert(
            "refusals".to_owned(),
            json!({"open": refusals.len(), "rows": refusals}),
        );

        let Some(broker_account) = bound.get(&account.account) else {
            report.insert(
                "broker".to_owned(),
                json!({"state": "unbound", "error_kind": Value::Null}),
            );
            report.insert("cash".to_owned(), cash_comparison(&account.cash, &[]));
            report.insert(
                "operations".to_owned(),
                json!({
                    "types": [],
                    "pairing": pairing(&account.events, &[]),
                    "limitations": ["broker_rows_unavailable_unbound"],
                }),
            );
            reports.push(Value::Object(report));
            continue;
        };

        let portfolio = client.get_portfolio(broker_account, None, &allowance).await;
        let operations = client
            .get_legacy_operations(
                broker_account,
                (&from_timestamp, &to_timestamp),
                None,
                &allowance,
            )
            .await;

        let (broker_cash, portfolio_failure) = match &portfolio {
            Ok((body, _)) => (broker_cash_rows(body), None),
            Err(error) => (Vec::new(), Some(error_view(error))),
        };
        let (broker_operations, operations_failure) = match &operations {
            Ok(body) => (broker_operation_rows(body), None),
            Err(error) => (Vec::new(), Some(error_view(error))),
        };
        report.insert(
            "broker".to_owned(),
            match portfolio_failure
                .clone()
                .or_else(|| operations_failure.clone())
            {
                Some(error) => json!({"state": "failed", "error": error}),
                None => json!({"state": "answered", "error": Value::Null}),
            },
        );
        report.insert(
            "cash".to_owned(),
            cash_comparison(&account.cash, &broker_cash),
        );
        report.insert(
            "operations".to_owned(),
            operations_comparison(&account.events, &broker_operations),
        );
        reports.push(Value::Object(report));
    }

    let mut report = Map::new();
    report.insert("window_days".to_owned(), json!(days_inclusive(from, to)));
    report.insert("accounts".to_owned(), Value::Array(reports));
    report.insert(
        "limitations".to_owned(),
        json!([
            "journal_cash_sums_cash_fee_tax_principal_legs_without_perimeter_or_claims",
            "refusals_are_read_from_the_copy_only",
            "withdrawal_window_is_a_day_distance_not_a_linked_operation",
            "legacy_operation_ids_may_differ_from_cursor_operation_ids",
            "journal_events_outside_the_window_are_not_read",
        ]),
    );
    Ok(Value::Object(report))
}

/// Requests the broker reads need: portfolio and operations per account, with
/// a small spare.
fn host_requests(accounts: usize) -> u32 {
    2u32.saturating_mul(u32::try_from(accounts).unwrap_or(u32::MAX))
        .saturating_add(2)
}

fn read_copy(
    store: &SqliteStore,
    from: Date,
    to: Date,
    bound: &HashMap<AccountId, String>,
) -> Result<Vec<CopyRows>, DiagnosticError> {
    let SoleOwner::Single(owner) = store
        .sole_token_owner()
        .map_err(|_| DiagnosticError::Database)?
    else {
        return Err(DiagnosticError::Access);
    };
    let from_text = from.to_string();
    let through_text = to.to_string();
    // The withdrawal comparison looks on both sides of the window: a partial
    // redemption may have settled before the refused row was printed.
    let expanded_from = from
        .checked_sub(Duration::days(WITHDRAWAL_WINDOW_DAYS))
        .unwrap_or(Date::MIN);
    let expanded_to = to
        .checked_add(Duration::days(WITHDRAWAL_WINDOW_DAYS))
        .unwrap_or(Date::MAX);

    let accounts = store
        .diagnostic_accounts(owner)
        .map_err(|_| DiagnosticError::Database)?;
    let kinds: HashMap<String, Option<String>> = store
        .diagnostic_instrument_kinds()
        .map_err(|_| DiagnosticError::Database)?
        .into_iter()
        .map(|DiagnosticInstrumentKind { instrument, kind }| (instrument, kind))
        .collect();
    // Only the accounts this diagnostic is about: the ones bound to a
    // T-Invest account, plus any that carry a T-Invest refusal even after a
    // binding was removed — the refusal is the owner's open question and must
    // still be answered.
    let mut rows: BTreeMap<AccountId, CopyRows> = accounts
        .into_iter()
        .filter(|account| bound.contains_key(&account.id))
        .map(|account| {
            (
                account.id,
                CopyRows {
                    account: account.id,
                    refusals: Vec::new(),
                    events: Vec::new(),
                    withdrawals: Vec::new(),
                    cash: Vec::new(),
                    instrument_kinds: kinds.clone(),
                },
            )
        })
        .collect();
    let refusals = store
        .diagnostic_tinvest_refusals(owner, &from_text, &through_text)
        .map_err(|_| DiagnosticError::Database)?;
    for refusal in &refusals {
        if rows.contains_key(&refusal.account) {
            continue;
        }
        rows.insert(
            refusal.account,
            CopyRows {
                account: refusal.account,
                refusals: Vec::new(),
                events: Vec::new(),
                withdrawals: Vec::new(),
                cash: Vec::new(),
                instrument_kinds: kinds.clone(),
            },
        );
    }
    for refusal in refusals {
        if let Some(rows) = rows.get_mut(&refusal.account) {
            rows.refusals.push(refusal);
        }
    }
    for event in store
        .diagnostic_tinvest_events(owner, &from_text, &through_text)
        .map_err(|_| DiagnosticError::Database)?
    {
        if let Some(rows) = rows.get_mut(&event.account) {
            rows.events.push(event);
        }
    }
    for leg in store
        .diagnostic_security_legs(owner, &expanded_from.to_string(), &expanded_to.to_string())
        .map_err(|_| DiagnosticError::Database)?
    {
        if let Some(rows) = rows.get_mut(&leg.account) {
            rows.withdrawals.push(leg);
        }
    }
    for total in store
        .diagnostic_cash_totals(owner, &through_text)
        .map_err(|_| DiagnosticError::Database)?
    {
        if let Some(rows) = rows.get_mut(&total.account) {
            rows.cash.push(total);
        }
    }
    Ok(rows.into_values().collect())
}

fn days_inclusive(from: Date, to: Date) -> i64 {
    (to - from).whole_days() + 1
}

/// A broker failure as the only two facts the report may carry about it.
fn error_view(error: &TinkoffError) -> Value {
    let (kind, status) = match error {
        TinkoffError::Unreachable { status, .. } => ("unreachable", *status),
        TinkoffError::RequestCeiling { .. } => ("request_ceiling", None),
        TinkoffError::InvalidToken => ("invalid_token", None),
        TinkoffError::MethodUnavailable { .. } => ("method_unavailable", None),
        TinkoffError::UnexpectedStatus { status, .. } => ("unexpected_status", Some(*status)),
        TinkoffError::PartialResponse => ("partial_response", None),
        TinkoffError::MalformedResponse => ("malformed_response", None),
        TinkoffError::RequestSerialization => ("request_serialization", None),
        TinkoffError::Transport(_) => ("transport", None),
        TinkoffError::Gateway(_) => ("gateway", None),
    };
    json!({"error_kind": kind, "status_code": status})
}

/// The broker's own kind name for a channel code, from the embedded
/// dictionary. A code the dictionary does not hold is `other`, never the
/// broker's word: the report's vocabulary is ours, not the source's.
fn kind_code(source_kind: Option<&str>) -> &'static str {
    let Some(source_kind) = source_kind.filter(|code| !code.is_empty()) else {
        return "other";
    };
    TINKOFF_OPERATION_KINDS
        .iter()
        .find(|(code, _)| *code == source_kind)
        .map_or("other", |(_, kind)| *kind)
}

/// A money value's signed magnitude bucket, in minor units.
fn bucket(minor: i64) -> String {
    let magnitude = match minor.unsigned_abs() {
        0 => "zero",
        1..=99 => "lt_1",
        100..=9_999 => "1_to_100",
        10_000..=999_999 => "100_to_10000",
        _ => "ge_10000",
    };
    if minor == 0 {
        magnitude.to_owned()
    } else if minor < 0 {
        format!("negative:{magnitude}")
    } else {
        format!("positive:{magnitude}")
    }
}

fn sign(minor: i64) -> &'static str {
    match minor {
        0 => "zero",
        _ if minor < 0 => "negative",
        _ => "positive",
    }
}

/// A decimal `units`/`nano` pair as signed minor units.
fn amount_minor(value: &Value) -> Option<i64> {
    let units = value
        .get("units")
        .and_then(Value::as_str)
        .unwrap_or("0")
        .parse::<i64>()
        .ok()?;
    let nano = value.get("nano").and_then(Value::as_i64).unwrap_or(0);
    let whole = units.checked_mul(100)?;
    // A nano is a billionth; a minor unit is a hundredth, so a nano is ten
    // million of a minor unit. Truncation is deliberate: the bucket only needs
    // the order of magnitude.
    whole.checked_add(nano / 10_000_000)
}

/// A money value as its currency and signed minor units.
fn money(value: Option<&Value>) -> Option<(String, i64)> {
    let value = value?;
    let currency = value.get("currency")?.as_str()?.to_ascii_uppercase();
    Some((currency, amount_minor(value)?))
}

struct BrokerCash {
    currency: String,
    minor: i64,
}

#[derive(Copy, Clone, Default)]
struct BrokerAggregate {
    payment: i64,
    rows: usize,
    unpaired_rows: usize,
    unpaired_payment: i64,
}

struct BrokerOperation {
    kind: &'static str,
    currency: String,
    payment: Option<i64>,
    operation_id: Option<String>,
}

/// Cash rows from the portfolio: positions whose instrument type is a
/// currency, summed per currency.
fn broker_cash_rows(body: &str) -> Vec<BrokerCash> {
    let Ok(body) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let mut totals: BTreeMap<String, i64> = BTreeMap::new();
    for position in body
        .get("positions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if position.get("instrumentType").and_then(Value::as_str) != Some("currency") {
            continue;
        }
        // A currency row states its code beside the quantity, not inside it.
        let Some(currency) = position.get("currency").and_then(Value::as_str) else {
            continue;
        };
        let Some(minor) = position.get("quantity").and_then(amount_minor) else {
            continue;
        };
        let currency = currency.to_ascii_uppercase();
        let entry = totals.entry(currency).or_insert(0);
        *entry = entry.saturating_add(minor);
    }
    totals
        .into_iter()
        .map(|(currency, minor)| BrokerCash { currency, minor })
        .collect()
}

/// Operation rows from the legacy listing, narrowed to what is compared.
fn broker_operation_rows(body: &str) -> Vec<BrokerOperation> {
    let Ok(body) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    body.get("operations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| {
            let (currency, payment) = money(row.get("payment"))
                .map_or((String::new(), None), |(currency, minor)| {
                    (currency, Some(minor))
                });
            BrokerOperation {
                kind: kind_code(row.get("operationType").and_then(Value::as_str)),
                currency,
                payment,
                operation_id: row
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned),
            }
        })
        .collect()
}

/// The journal's side only, for an account whose broker half was not read.
fn cash_comparison(journal: &[DiagnosticCashTotal], broker: &[BrokerCash]) -> Value {
    let mut currencies: BTreeSet<String> = journal
        .iter()
        .map(|row| row.currency.to_ascii_uppercase())
        .collect();
    currencies.extend(broker.iter().map(|row| row.currency.clone()));
    let mut journal_totals: BTreeMap<String, i64> = BTreeMap::new();
    for row in journal {
        let entry = journal_totals
            .entry(row.currency.to_ascii_uppercase())
            .or_insert(0);
        *entry = entry.saturating_add(row.minor);
    }
    let broker_totals: BTreeMap<&str, i64> = broker
        .iter()
        .map(|row| (row.currency.as_str(), row.minor))
        .collect();
    let rows: Vec<Value> = currencies
        .into_iter()
        .map(|currency| {
            let journal_side = journal_totals.get(&currency).copied();
            let broker_side = broker_totals.get(currency.as_str()).copied();
            let difference = match (journal_side, broker_side) {
                (Some(journal), Some(broker)) => Some(bucket(journal.saturating_sub(broker))),
                _ => None,
            };
            json!({
                "currency": currency,
                "broker": broker_side.map_or("absent".to_owned(), bucket),
                "journal": journal_side.map_or("absent".to_owned(), bucket),
                "difference": difference.map_or(Value::Null, Value::String),
            })
        })
        .collect();
    json!({
        "method": "broker_portfolio_currency_rows_vs_journal_money_legs_through_to",
        "currencies": rows,
        "limitations": [
            "journal_side_is_a_plain_leg_sum_not_a_reconciliation_balance",
            "broker_side_is_the_present_portfolio_of_the_read",
        ],
    })
}

/// The broker's operation rows against the journal's, per kind and currency.
fn operations_comparison(events: &[DiagnosticEvent], broker: &[BrokerOperation]) -> Value {
    let mut journal: BTreeMap<(&'static str, String), i64> = BTreeMap::new();
    let mut without_source_kind = 0usize;
    for event in events {
        if event.source_kind.is_none() {
            without_source_kind += 1;
        }
        for (currency, minor) in &event.cash {
            let entry = journal
                .entry((
                    kind_code(event.source_kind.as_deref()),
                    currency.to_ascii_uppercase(),
                ))
                .or_insert(0);
            *entry = entry.saturating_add(*minor);
        }
    }
    let journal_ids: HashMap<&str, usize> = {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for event in events {
            if let Some(id) = event
                .source_operation_id
                .as_deref()
                .filter(|id| !id.is_empty())
            {
                *counts.entry(id).or_insert(0) += 1;
            }
        }
        counts
    };
    let mut broker_rows: BTreeMap<(&'static str, String), BrokerAggregate> = BTreeMap::new();
    for operation in broker {
        let entry = broker_rows
            .entry((operation.kind, operation.currency.clone()))
            .or_default();
        entry.rows += 1;
        if let Some(payment) = operation.payment {
            entry.payment = entry.payment.saturating_add(payment);
        }
        let unpaired = operation
            .operation_id
            .as_deref()
            .is_none_or(|id| !journal_ids.contains_key(id));
        if unpaired {
            entry.unpaired_rows += 1;
            if let Some(payment) = operation.payment {
                entry.unpaired_payment = entry.unpaired_payment.saturating_add(payment);
            }
        }
    }
    let mut keys: BTreeSet<(&'static str, String)> = journal.keys().cloned().collect();
    keys.extend(broker_rows.keys().cloned());
    let types: Vec<Value> = keys
        .into_iter()
        .map(|(kind, currency)| {
            let journal_side = journal.get(&(kind, currency.clone())).copied();
            let broker_side = broker_rows
                .get(&(kind, currency.clone()))
                .copied()
                .unwrap_or_default();
            let BrokerAggregate {
                payment: broker_payment,
                rows: broker_count,
                unpaired_rows,
                unpaired_payment,
            } = broker_side;
            let difference = journal_side.map(|journal| bucket(journal.saturating_sub(broker_payment)));
            json!({
                "operation_kind": kind,
                "currency": currency,
                "broker_rows": broker_count,
                "broker_payment": if broker_count == 0 { "absent".to_owned() } else { bucket(broker_payment) },
                "journal": journal_side.map_or("absent".to_owned(), bucket),
                "difference": difference.map_or(Value::Null, Value::String),
                "journal_absent_rows": unpaired_rows,
                "journal_absent_payment": if unpaired_rows == 0 { "absent".to_owned() } else { bucket(unpaired_payment) },
            })
        })
        .collect();
    let mut limitations = Vec::new();
    if broker.is_empty() {
        limitations.push("broker_operations_unavailable");
    }
    if without_source_kind > 0 {
        limitations.push("journal_events_without_source_kind_grouped_as_other");
    }
    json!({
        "types": types,
        "pairing": pairing(events, broker),
        "journal_events_without_source_kind": without_source_kind,
        "limitations": limitations,
    })
}

/// How broker rows and journal events pair on the broker's own identifier.
fn pairing(events: &[DiagnosticEvent], broker: &[BrokerOperation]) -> Value {
    let mut journal: HashMap<&str, Vec<&DiagnosticEvent>> = HashMap::new();
    let mut journal_unidentified = 0usize;
    for event in events {
        match event
            .source_operation_id
            .as_deref()
            .filter(|id| !id.is_empty())
        {
            Some(id) => journal.entry(id).or_default().push(event),
            None => journal_unidentified += 1,
        }
    }
    let mut paired = 0usize;
    let mut paired_kind_mismatch = 0usize;
    let mut journal_absent = 0usize;
    let mut ambiguous = 0usize;
    let mut unidentified = 0usize;
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for operation in broker {
        let Some(id) = operation.operation_id.as_deref() else {
            unidentified += 1;
            continue;
        };
        seen.insert(id);
        match journal.get(id).map(Vec::as_slice) {
            None | Some([]) => journal_absent += 1,
            Some([event]) => {
                paired += 1;
                if kind_code(event.source_kind.as_deref()) != operation.kind {
                    paired_kind_mismatch += 1;
                }
            }
            Some(_) => ambiguous += 1,
        }
    }
    let broker_absent = journal.keys().filter(|id| !seen.contains(*id)).count();
    json!({
        "broker_rows": broker.len(),
        "paired": paired,
        "paired_kind_mismatch": paired_kind_mismatch,
        "journal_absent": journal_absent,
        "broker_absent": broker_absent,
        "ambiguous": ambiguous,
        "broker_unidentified": unidentified,
        "journal_unidentified": journal_unidentified,
    })
}

/// One refusal, reduced to codes this module owns.
fn refusal_view(refusal: &DiagnosticRefusal, account: &CopyRows) -> Value {
    let dimensions: Vec<&str> = refusal
        .dimensions
        .split('|')
        .filter(|code| !code.is_empty())
        .map(|code| match code {
            "cash" | "positions" | "income" | "tax_basis" => code,
            _ => "other",
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let branch = refusal
        .reason
        .split_once(':')
        .map(|(field, _)| field.trim())
        .map_or("other", |field| match field {
            "quantity" => "quantity",
            "payment" => "payment",
            "price" => "price",
            "dates" | "date" => "dates",
            "instrument" | "instrument_uid" | "figi" => "instrument",
            "amount" | "amount_minor" => "amount",
            "currency" => "currency",
            "account" => "account",
            "to" => "transfer_target",
            _ => "other",
        });

    let payload: Option<Value> = serde_json::from_str(&refusal.payload).ok();
    let kind = payload
        .as_ref()
        .and_then(|payload| payload.get("kind"))
        .and_then(Value::as_object)
        .and_then(|kind| kind.iter().next());
    let operation_kind = kind.map_or("other", |(name, _)| operation_kind_code(name));
    let body = kind.map(|(_, body)| body);
    let source_operation_type = payload
        .as_ref()
        .and_then(|payload| payload.get("source_kind"))
        .and_then(Value::as_str)
        .map_or("absent", |code| kind_code(Some(code)));

    let instrument = body
        .and_then(|body| body.get("instrument"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let instrument_kind = instrument.map_or("absent", |id| {
        account
            .instrument_kinds
            .get(id)
            .and_then(|kind| kind.as_deref())
            .and_then(InstrumentKind::from_code)
            .map_or("unknown", InstrumentKind::code)
    });

    let payment_sign = payment_sign(operation_kind, body);
    let quantity_sign = match operation_kind {
        "buy" | "opening_position" => "positive",
        "sell" | "securities_transfer_out" => "negative",
        _ => "none",
    };

    let operation_id = payload
        .as_ref()
        .and_then(|payload| payload.get("source_operation_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let journal_match = match operation_id {
        None => "unidentified",
        Some(id) => match account
            .events
            .iter()
            .filter(|event| event.source_operation_id.as_deref() == Some(id))
            .count()
        {
            0 => "absent",
            1 => "matched",
            _ => "ambiguous",
        },
    };

    json!({
        "dimensions": dimensions,
        "branch": branch,
        "operation_kind": operation_kind,
        "source_operation_type": source_operation_type,
        "instrument_kind": instrument_kind,
        "payment_sign": payment_sign,
        "quantity_sign": quantity_sign,
        "journal_match": journal_match,
        "withdrawal_window": withdrawal_window(instrument, &payload, account),
    })
}

/// The journal operation kind behind a refusal, by its stored variant name.
fn operation_kind_code(variant: &str) -> &'static str {
    match variant {
        "CurrencyExchange" => "currency_exchange",
        "Deposit" => "deposit",
        "Withdrawal" => "withdrawal",
        "Refund" => "refund",
        "Transfer" => "transfer",
        "OwnAccountMovement" => "own_account_movement",
        "Buy" => "buy",
        "Sell" => "sell",
        "SecuritiesTransferOut" => "securities_transfer_out",
        "Income" => "income",
        "Fee" => "fee",
        "Tax" => "tax",
        "OpeningCash" => "opening_cash",
        "StatedSecuritiesValue" => "stated_securities_value",
        "OpeningPosition" => "opening_position",
        "Valuation" => "valuation",
        _ => "other",
    }
}

/// The sign of the cash the refused operation would move.
///
/// The variants carry positive amounts by construction, so the sign belongs to
/// the kind: a buy pays out, a sale receives, a withdrawal leaves. Where the
/// variant itself states a signed amount, that sign is used.
fn payment_sign(operation_kind: &str, body: Option<&Value>) -> &'static str {
    match operation_kind {
        "deposit" | "refund" | "income" | "sell" => "positive",
        "withdrawal" | "transfer" | "fee" | "buy" => "negative",
        "tax" | "opening_cash" | "stated_securities_value" => body
            .and_then(|body| body.get("amount_minor"))
            .and_then(Value::as_i64)
            .map_or("unknown", sign),
        "own_account_movement" => match body
            .and_then(|body| body.get("movement"))
            .and_then(Value::as_str)
        {
            Some("in") => "positive",
            Some("out") => "negative",
            _ => "unknown",
        },
        "currency_exchange" => "both",
        "securities_transfer_out" | "opening_position" | "valuation" => "none",
        _ => "unknown",
    }
}

/// How many days separate the refused operation from the nearest journal
/// withdrawal of the same instrument, as a bucket.
fn withdrawal_window(
    instrument: Option<&str>,
    payload: &Option<Value>,
    account: &CopyRows,
) -> &'static str {
    let Some(instrument) = instrument else {
        return "instrument_absent";
    };
    let Some(day) = payload
        .as_ref()
        .and_then(|payload| payload.get("dates"))
        .and_then(operation_day)
    else {
        return "date_absent";
    };
    let nearest = account
        .withdrawals
        .iter()
        .filter(|leg| leg.instrument == instrument)
        .filter(|leg| leg.quantity.starts_with('-'))
        .filter_map(|leg| Date::parse(&leg.day, &Iso8601::DATE).ok())
        .map(|withdrawal| (withdrawal - day).whole_days().abs())
        .filter(|days| *days <= WITHDRAWAL_WINDOW_DAYS)
        .min();
    match nearest {
        None => "none",
        Some(0) => "same_day",
        Some(1..=7) => "1_to_7_days",
        Some(8..=30) => "8_to_30_days",
        Some(_) => "31_to_60_days",
    }
}

/// The day an operation is dated by: the same precedence the journal uses.
fn operation_day(dates: &Value) -> Option<Date> {
    ["trade", "cash_posted", "paid", "settled"]
        .into_iter()
        .find_map(|field| {
            dates
                .get(field)
                .and_then(Value::as_str)
                .and_then(|day| Date::parse(day, &Iso8601::DATE).ok())
        })
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::time::Instant;

    use iaam_broker::credentials::{Key, seal};
    use iaam_broker::environment::Method;
    use iaam_http::{GatewayError, HttpRequest, HttpResponse, Outbound};
    use rusqlite::params;
    use time::macros::date;

    use super::*;

    const OWNER: &str = "11111111-1111-1111-1111-111111111111";
    const ACCOUNT: &str = "22222222-2222-2222-2222-222222222222";
    const SOURCE: &str = "33333333-3333-3333-3333-333333333333";
    const INSTRUMENT: &str = "44444444-4444-4444-4444-444444444444";
    const BROKER_ACCOUNT: &str = "private-broker-account";
    const TICKER: &str = "PRIVATE-TICKER";
    const TOKEN: &str = "private-broker-token";
    const OPERATION: &str = "private-operation-id";
    const UNKNOWN_CODE: &str = "OPERATION_TYPE_PRIVATE_UNKNOWN";

    struct Broker {
        reject: bool,
    }

    impl Outbound for Broker {
        fn send<'a>(
            &'a self,
            request: &'a HttpRequest,
            _deadline: Option<Instant>,
        ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, GatewayError>> + Send + 'a>> {
            Box::pin(async move {
                let path = request.path();
                let (status, body) = if path.ends_with("OperationsService/GetPortfolio") {
                    assert!(!request.logged_url().contains(BROKER_ACCOUNT));
                    (
                        200,
                        json!({
                            "positions": [
                                {"instrumentType": "currency", "currency": "rub",
                                 "quantity": {"units": "6123", "nano": 0}},
                                {"instrumentType": "share", "ticker": TICKER,
                                 "quantity": {"units": "3", "nano": 0}},
                            ]
                        }),
                    )
                } else if path.ends_with("OperationsService/GetOperations") {
                    assert!(!request.logged_url().contains(BROKER_ACCOUNT));
                    if self.reject {
                        return Err(GatewayError::SecondGateway);
                    }
                    {
                        (
                            200,
                            json!({"operations": [
                                {"id": OPERATION, "operationType": "OPERATION_TYPE_BUY",
                                 "payment": {"units": "-7319", "nano": 0, "currency": "rub"}},
                                {"id": "private-ignored-operation",
                                 "operationType": "OPERATION_TYPE_SERVICE_FEE",
                                 "payment": {"units": "-83", "nano": 0, "currency": "rub"}},
                                {"id": "private-unpaired-operation",
                                 "operationType": UNKNOWN_CODE,
                                 "payment": {"units": "47", "nano": 0, "currency": "rub"}},
                            ]}),
                        )
                    }
                } else {
                    panic!("unexpected T-Invest endpoint");
                };
                Ok(HttpResponse {
                    status,
                    body: body.to_string().into_bytes(),
                    ..Default::default()
                })
            })
        }
    }

    fn client(reject: bool) -> TinkoffClient {
        let key = Key::from_bytes([7; 32]);
        let token = open(&key, &seal(&key, TOKEN)).expect("token opens");
        TinkoffClient::new(Environment::Prod, token, Arc::new(Broker { reject }))
    }

    fn store() -> SqliteStore {
        let store = SqliteStore::open_in_memory().expect("in-memory store");
        let conn = store.connection();
        conn.execute(
            "INSERT INTO api_tokens (id, owner, label, token_hash, scope, created_at)
             VALUES (?1, ?2, 'invented', 'invented-hash', 'owner', '2026-01-01T00:00:00Z')",
            params!["55555555-5555-5555-5555-555555555555", OWNER],
        )
        .expect("owner");
        conn.execute(
            "INSERT INTO accounts (id, owner, title, created_at)
             VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z')",
            params![ACCOUNT, OWNER, "private account title"],
        )
        .expect("account");
        conn.execute(
            "INSERT INTO broker_access
                 (id, owner, broker, scope, nonce, ciphertext, created_at, environment)
             VALUES (?1, ?2, 'tinkoff', 'read', X'00', X'00', '2026-01-01T00:00:00Z', 'prod')",
            params![SOURCE, OWNER],
        )
        .expect("access");
        conn.execute(
            "INSERT INTO broker_account_bindings
                 (owner, account, broker, broker_account, recorded_at)
             VALUES (?1, ?2, 'tinkoff', ?3, '2026-01-01T00:00:00Z')",
            params![OWNER, ACCOUNT, BROKER_ACCOUNT],
        )
        .expect("binding");
        conn.execute(
            "INSERT INTO instruments
                 (id, kind, symbol, title, denomination_currency, settlement_currency,
                  quote_currency, created_at)
             VALUES (?1, 'bond', ?2, 'invented instrument', 'rub', 'rub', 'rub',
                     '2026-01-01T00:00:00Z')",
            params![INSTRUMENT, TICKER],
        )
        .expect("instrument");

        // A buy: cash and fee leave, the security arrives.
        event(
            conn,
            Event {
                id: "66666666-6666-6666-6666-666666666666",
                kind: "trade",
                day: "2026-01-05",
                source: Source {
                    operation: Some(OPERATION),
                    kind: Some("OPERATION_TYPE_BUY"),
                },
            },
            &[("cash", -731_900, "rub"), ("fee", -8_300, "rub")],
            Some(("-2", INSTRUMENT)),
        );
        // A deposit: money enters.
        event(
            conn,
            Event {
                id: "77777777-7777-7777-7777-777777777777",
                kind: "cash_in",
                day: "2026-01-06",
                source: Source {
                    operation: Some("private-deposit-operation"),
                    kind: Some("OPERATION_TYPE_INPUT"),
                },
            },
            &[("cash", 1_543_210, "rub")],
            None,
        );
        // A partial redemption: principal arrives, the position shrinks.
        event(
            conn,
            Event {
                id: "88888888-8888-8888-8888-888888888888",
                kind: "corporate_action",
                day: "2026-01-07",
                source: Source {
                    operation: Some("private-redemption-operation"),
                    kind: Some("OPERATION_TYPE_BOND_REPAYMENT"),
                },
            },
            &[("principal", 431_190, "rub")],
            Some(("-1", INSTRUMENT)),
        );

        conn.execute(
            "INSERT INTO sync_refusals
                 (id, owner, account, source, row_key, range_from, range_to, dimensions,
                  reason, payload, settled, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, '2026-01-05', '2026-01-07', 'cash|positions',
                     'quantity: expected a positive decimal, received a negative one',
                     ?6, 0, '2026-01-08T00:00:00Z')",
            params![
                "99999999-9999-9999-9999-999999999999",
                OWNER,
                ACCOUNT,
                SOURCE,
                "private-row-key",
                json!({
                    "account": ACCOUNT,
                    "kind": {"Buy": {
                        "instrument": INSTRUMENT,
                        "custody": null,
                        "quantity": "1.5",
                        "gross_minor": 1_000,
                        "fee_minor": 10,
                        "accrued_interest_minor": null,
                        "currency": "rub",
                    }},
                    "dates": {"trade": "2026-01-05"},
                    "source_kind": "OPERATION_TYPE_BUY",
                    "source_operation_id": "private-refused-operation",
                })
                .to_string(),
            ],
        )
        .expect("refusal");
        store
    }

    /// How the channel recorded one invented event: the broker's own operation
    /// identifier and its word for the kind, where the row carried them.
    struct Source<'a> {
        operation: Option<&'a str>,
        kind: Option<&'a str>,
    }

    /// One invented journal event's own columns, beside its legs.
    struct Event<'a> {
        id: &'a str,
        kind: &'a str,
        day: &'a str,
        source: Source<'a>,
    }

    fn event(
        conn: &rusqlite::Connection,
        row: Event<'_>,
        money_legs: &[(&str, i64, &str)],
        security: Option<(&str, &str)>,
    ) {
        let Event {
            id,
            kind,
            day,
            source,
        } = row;
        conn.execute(
            "INSERT INTO events
                 (id, owner, account, kind, effective_date, sequence, confidence,
                  relation_kind, recorded_at, source, raw_hash, parser_version,
                  source_operation_id, source_kind)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, 'known', 'none', '2026-01-08T00:00:00Z',
                     ?6, 'invented-hash', 'invented/1', ?7, ?8)",
            params![
                id,
                OWNER,
                ACCOUNT,
                kind,
                day,
                SOURCE,
                source.operation,
                source.kind
            ],
        )
        .expect("event");
        for (ordinal, (leg_kind, amount, currency)) in money_legs.iter().enumerate() {
            // A principal leg names the instrument it returns principal of;
            // the money legs name none.
            let instrument = (*leg_kind == "principal")
                .then_some(security.map(|(_, it)| it))
                .flatten();
            conn.execute(
                "INSERT INTO event_legs
                     (event, ordinal, kind, account, instrument, amount, currency)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    i64::try_from(ordinal).expect("small ordinal"),
                    leg_kind,
                    ACCOUNT,
                    instrument,
                    amount,
                    currency
                ],
            )
            .expect("money leg");
        }
        if let Some((quantity, instrument)) = security {
            conn.execute(
                "INSERT INTO event_legs
                     (event, ordinal, kind, account, instrument, quantity)
                 VALUES (?1, ?2, 'security_quantity', ?3, ?4, ?5)",
                params![
                    id,
                    i64::try_from(money_legs.len()).expect("small ordinal"),
                    ACCOUNT,
                    instrument,
                    quantity
                ],
            )
            .expect("security leg");
        }
    }

    #[tokio::test]
    async fn invented_copy_yields_allowlisted_codes_and_no_private_value() {
        let store = store();
        let report = collect(
            &store,
            &client(false),
            date!(2026 - 01 - 05),
            date!(2026 - 01 - 07),
        )
        .await
        .expect("report");

        let account = &report["accounts"][0];
        assert_eq!(account["label"], "account-1");
        assert_eq!(account["broker"]["state"], "answered");

        // The refusal: closed codes only, and the nearest withdrawal is found.
        let refusal = &account["refusals"]["rows"][0];
        assert_eq!(refusal["dimensions"], json!(["cash", "positions"]));
        assert_eq!(refusal["branch"], "quantity");
        assert_eq!(refusal["operation_kind"], "buy");
        assert_eq!(refusal["source_operation_type"], "buy");
        assert_eq!(refusal["instrument_kind"], "bond");
        assert_eq!(refusal["payment_sign"], "negative");
        assert_eq!(refusal["quantity_sign"], "positive");
        assert_eq!(refusal["journal_match"], "absent");
        assert_eq!(refusal["withdrawal_window"], "same_day");
        assert_eq!(account["refusals"]["open"], 1);

        // The broker's cash against the journal's plain leg sum.
        let cash = &account["cash"]["currencies"][0];
        assert_eq!(cash["currency"], "RUB");
        assert_eq!(cash["broker"], "positive:100_to_10000");
        // The journal's plain legs sum to 12 342.00 RUB, past the 10 000 RUB
        // bucket boundary; only the bucket, never the figure, is printed.
        assert_eq!(cash["journal"], "positive:ge_10000");
        assert!(
            account["cash"]["limitations"]
                .to_string()
                .contains("plain_leg_sum_not_a_reconciliation_balance")
        );

        // Paired and unpaired operation kinds, by our dictionary's names.
        let types = account["operations"]["types"]
            .as_array()
            .expect("operation rows");
        let buy = types
            .iter()
            .find(|row| row["operation_kind"] == "buy")
            .expect("buy row");
        assert_eq!(buy["broker_rows"], 1);
        assert_eq!(buy["journal_absent_rows"], 0);
        let fee = types
            .iter()
            .find(|row| row["operation_kind"] == "commission")
            .expect("commission row");
        assert_eq!(fee["journal"], "absent");
        assert_eq!(fee["journal_absent_rows"], 1);
        let other = types
            .iter()
            .find(|row| row["operation_kind"] == "other")
            .expect("other row");
        assert_eq!(other["journal_absent_rows"], 1);
        assert_eq!(account["operations"]["pairing"]["broker_rows"], json!(3));
        assert_eq!(account["operations"]["pairing"]["paired"], json!(1));
        // Two broker rows have no journal event: the ignored commission and the
        // operation kind the dictionary does not know.
        assert_eq!(account["operations"]["pairing"]["journal_absent"], json!(2));
        assert_eq!(
            account["operations"]["pairing"]["broker_unidentified"],
            json!(0)
        );

        // No value from the invented copy or the broker answer survives.
        let exported = report.to_string();
        for secret in [
            ACCOUNT,
            SOURCE,
            INSTRUMENT,
            BROKER_ACCOUNT,
            TICKER,
            OWNER,
            "private account title",
            "private-operation-id",
            "private-ignored-operation",
            "private-unpaired-operation",
            "private-deposit-operation",
            "private-redemption-operation",
            "private-refused-operation",
            "private-row-key",
            UNKNOWN_CODE,
            "OPERATION_TYPE_BUY",
            "2026-01-05",
            "2026-01-07",
            "6123",
            "7319",
            "154321",
            "731900",
            "431190",
            "1.5",
        ] {
            assert!(!exported.contains(secret), "leaked: {secret}");
        }
    }

    #[tokio::test]
    async fn a_broker_error_keeps_only_its_kind_and_status() {
        let store = store();
        let report = collect(
            &store,
            &client(true),
            date!(2026 - 01 - 05),
            date!(2026 - 01 - 07),
        )
        .await
        .expect("report");
        let account = &report["accounts"][0];
        assert_eq!(account["broker"]["state"], "failed");
        assert_eq!(account["broker"]["error"]["error_kind"], "gateway");
        assert_eq!(account["broker"]["error"]["status_code"], Value::Null);
        // The copy's own half stays: a broker refusal costs no refusal analysis.
        assert_eq!(account["refusals"]["open"], 1);
    }

    #[test]
    fn an_unexpected_status_is_reduced_to_its_code_and_body_never_printed() {
        let error = TinkoffError::UnexpectedStatus {
            status: 400,
            body: format!("{TOKEN} {BROKER_ACCOUNT} {INSTRUMENT}"),
        };
        let view = error_view(&error);
        assert_eq!(view["error_kind"], "unexpected_status");
        assert_eq!(view["status_code"], 400);
        let printed = view.to_string();
        for secret in [TOKEN, BROKER_ACCOUNT, INSTRUMENT] {
            assert!(!printed.contains(secret), "leaked: {secret}");
        }
    }

    #[tokio::test]
    async fn an_unbound_account_reports_its_limits_instead_of_guessing() {
        let store = store();
        store
            .connection()
            .execute(
                "DELETE FROM broker_account_bindings WHERE owner = ?1",
                params![OWNER],
            )
            .expect("unbind");
        // A refusal survives the binding: the owner's question is still answered.
        let report = collect(
            &store,
            &client(false),
            date!(2026 - 01 - 05),
            date!(2026 - 01 - 07),
        )
        .await
        .expect("report");
        let account = &report["accounts"][0];
        assert_eq!(account["broker"]["state"], "unbound");
        assert_eq!(account["refusals"]["open"], 1);
        assert_eq!(account["cash"]["currencies"][0]["broker"], "absent");
        assert!(
            account["operations"]["limitations"]
                .to_string()
                .contains("broker_rows_unavailable_unbound")
        );
    }

    #[test]
    fn every_dictionary_kind_is_a_code_and_an_unknown_one_is_other() {
        for (code, kind) in TINKOFF_OPERATION_KINDS {
            assert_eq!(kind_code(Some(code)), *kind);
            assert_ne!(*kind, *code);
        }
        assert_eq!(kind_code(Some(UNKNOWN_CODE)), "other");
        assert_eq!(kind_code(None), "other");
    }

    #[test]
    fn buckets_keep_the_sign_and_only_the_order_of_magnitude() {
        assert_eq!(bucket(0), "zero");
        assert_eq!(bucket(5), "positive:lt_1");
        assert_eq!(bucket(-5), "negative:lt_1");
        assert_eq!(bucket(100), "positive:1_to_100");
        assert_eq!(bucket(-12_345), "negative:100_to_10000");
        assert_eq!(bucket(1_234_567), "positive:ge_10000");
        // Two values of the same order and sign are indistinguishable.
        assert_eq!(bucket(2_000), bucket(9_000));
    }

    fn invented_account(byte: u8) -> AccountId {
        AccountId(uuid::Uuid::from_bytes([byte; 16]))
    }

    #[test]
    fn host_requests_counts_two_calls_per_account_plus_the_two_documents() {
        assert_eq!(host_requests(0), 2);
        assert_eq!(host_requests(3), 8);
        // A count that cannot be a request count saturates instead of wrapping.
        assert_eq!(host_requests(usize::MAX), u32::MAX);
    }

    #[test]
    fn days_inclusive_counts_both_ends() {
        assert_eq!(
            days_inclusive(date!(2026 - 01 - 05), date!(2026 - 01 - 05)),
            1
        );
        assert_eq!(
            days_inclusive(date!(2026 - 01 - 05), date!(2026 - 01 - 07)),
            3
        );
    }

    #[test]
    fn every_broker_failure_reduces_to_a_kind_and_a_status() {
        let cases = [
            (
                TinkoffError::Unreachable {
                    status: Some(503),
                    attempts: 3,
                    retry_after: std::time::Duration::from_secs(5),
                },
                "unreachable",
                Some(503),
            ),
            (
                TinkoffError::Unreachable {
                    status: None,
                    attempts: 1,
                    retry_after: std::time::Duration::ZERO,
                },
                "unreachable",
                None,
            ),
            (
                TinkoffError::RequestCeiling { ceiling: 10 },
                "request_ceiling",
                None,
            ),
            (TinkoffError::InvalidToken, "invalid_token", None),
            (
                TinkoffError::MethodUnavailable {
                    method: Method::Portfolio,
                    environment: Environment::Prod,
                },
                "method_unavailable",
                None,
            ),
            (
                TinkoffError::UnexpectedStatus {
                    status: 418,
                    body: "private body".to_owned(),
                },
                "unexpected_status",
                Some(418),
            ),
            (TinkoffError::PartialResponse, "partial_response", None),
            (TinkoffError::MalformedResponse, "malformed_response", None),
            (
                TinkoffError::RequestSerialization,
                "request_serialization",
                None,
            ),
            (
                TinkoffError::Transport(iaam_http::HttpError::Network),
                "transport",
                None,
            ),
            (
                TinkoffError::Gateway(GatewayError::SecondGateway),
                "gateway",
                None,
            ),
        ];
        for (error, kind, status) in cases {
            let view = error_view(&error);
            assert_eq!(view["error_kind"], kind, "{kind}");
            assert_eq!(
                view["status_code"],
                status.map_or(Value::Null, |status| json!(status)),
                "{kind}"
            );
            assert!(!view.to_string().contains("private body"), "no body");
        }
    }

    #[test]
    fn an_amount_is_units_and_nanos_in_minor_units() {
        assert_eq!(
            amount_minor(&json!({"units": "12", "nano": 0})),
            Some(1_200)
        );
        assert_eq!(amount_minor(&json!({"units": "-3", "nano": 0})), Some(-300));
        // A nano is a billionth and a minor unit a hundredth: it truncates to
        // the hundredth, which is all the bucket needs.
        assert_eq!(
            amount_minor(&json!({"units": "1", "nano": 990_000_000})),
            Some(199)
        );
        assert_eq!(amount_minor(&json!({"nano": 0})), Some(0));
        assert_eq!(
            amount_minor(&json!({"units": "not a number", "nano": 0})),
            None
        );
        assert_eq!(
            amount_minor(&json!({"units": "9223372036854775807", "nano": 0})),
            None,
            "an amount that overflows a minor unit is not guessed"
        );
    }

    #[test]
    fn money_is_a_currency_and_its_minor_amount_or_nothing() {
        assert_eq!(
            money(Some(&json!({"units": "5", "nano": 0, "currency": "rub"}))),
            Some(("RUB".to_owned(), 500))
        );
        assert_eq!(money(Some(&json!({"units": "5", "nano": 0}))), None);
        assert_eq!(
            money(Some(&json!({"units": "5", "nano": 0, "currency": 7}))),
            None
        );
        assert_eq!(money(None), None);
    }

    #[test]
    fn broker_cash_rows_keep_only_currency_positions_and_sum_them() {
        let body = json!({
            "positions": [
                {"instrumentType": "currency", "currency": "rub",
                 "quantity": {"units": "10", "nano": 0}},
                {"instrumentType": "currency", "currency": "rub",
                 "quantity": {"units": "5", "nano": 0}},
                {"instrumentType": "currency", "currency": "usd",
                 "quantity": {"units": "2", "nano": 0}},
                {"instrumentType": "share", "currency": "rub",
                 "quantity": {"units": "999", "nano": 0}},
                {"instrumentType": "currency", "quantity": {"units": "1", "nano": 0}},
                {"instrumentType": "currency", "currency": "rub"},
            ]
        })
        .to_string();
        let rows = broker_cash_rows(&body);
        assert_eq!(
            rows.iter()
                .map(|row| (row.currency.as_str(), row.minor))
                .collect::<Vec<_>>(),
            vec![("RUB", 1_500), ("USD", 200)]
        );
        assert!(broker_cash_rows("not json").is_empty());
        assert!(broker_cash_rows("{}").is_empty());
    }

    #[test]
    fn broker_operation_rows_name_the_kind_and_keep_the_payment() {
        let body = json!({"operations": [
            {"id": "private-id", "operationType": "OPERATION_TYPE_BUY",
             "payment": {"units": "-7", "nano": 0, "currency": "rub"}},
            {"id": "", "operationType": UNKNOWN_CODE},
            {"operationType": "OPERATION_TYPE_BUY",
             "payment": {"units": "1", "nano": 0}},
        ]})
        .to_string();
        let rows = broker_operation_rows(&body);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].kind, "buy");
        assert_eq!(rows[0].currency, "RUB");
        assert_eq!(rows[0].payment, Some(-700));
        assert_eq!(rows[0].operation_id.as_deref(), Some("private-id"));
        assert_eq!(rows[1].kind, "other");
        assert_eq!(rows[1].payment, None);
        assert_eq!(rows[1].operation_id, None, "an empty id is no id");
        assert_eq!(rows[2].payment, None, "a payment without currency is none");
        assert!(broker_operation_rows("not json").is_empty());
        assert!(broker_operation_rows("{}").is_empty());
    }

    #[test]
    fn every_payload_variant_has_a_kind_code_and_an_unknown_one_is_other() {
        let known = [
            "CurrencyExchange",
            "Deposit",
            "Withdrawal",
            "Refund",
            "Transfer",
            "OwnAccountMovement",
            "Buy",
            "Sell",
            "SecuritiesTransferOut",
            "Income",
            "Fee",
            "Tax",
            "OpeningCash",
            "StatedSecuritiesValue",
            "OpeningPosition",
            "Valuation",
        ];
        let mut codes = std::collections::BTreeSet::new();
        for variant in known {
            let code = operation_kind_code(variant);
            assert_ne!(code, "other", "{variant} must be named");
            assert!(codes.insert(code), "{variant} shares a code");
        }
        assert_eq!(operation_kind_code("Invented"), "other");
    }

    #[test]
    fn payment_sign_follows_the_operation_kind() {
        for kind in ["deposit", "refund", "income", "sell"] {
            assert_eq!(payment_sign(kind, None), "positive", "{kind}");
        }
        for kind in ["withdrawal", "transfer", "fee", "buy"] {
            assert_eq!(payment_sign(kind, None), "negative", "{kind}");
        }
        for kind in ["tax", "opening_cash", "stated_securities_value"] {
            assert_eq!(payment_sign(kind, None), "unknown", "{kind}");
            assert_eq!(
                payment_sign(kind, Some(&json!({"amount_minor": -5}))),
                "negative",
                "{kind}"
            );
            assert_eq!(
                payment_sign(kind, Some(&json!({"amount_minor": 5}))),
                "positive",
                "{kind}"
            );
        }
        assert_eq!(payment_sign("own_account_movement", None), "unknown");
        assert_eq!(
            payment_sign("own_account_movement", Some(&json!({"movement": "in"}))),
            "positive"
        );
        assert_eq!(
            payment_sign("own_account_movement", Some(&json!({"movement": "out"}))),
            "negative"
        );
        assert_eq!(payment_sign("currency_exchange", None), "both");
        for kind in ["securities_transfer_out", "opening_position", "valuation"] {
            assert_eq!(payment_sign(kind, None), "none", "{kind}");
        }
        assert_eq!(payment_sign("invented", None), "unknown");
    }

    #[test]
    fn operation_day_prefers_the_trade_date() {
        assert_eq!(
            operation_day(&json!({"settled": "2026-01-09", "trade": "2026-01-05"})),
            Some(date!(2026 - 01 - 05))
        );
        assert_eq!(
            operation_day(&json!({"paid": "2026-01-07"})),
            Some(date!(2026 - 01 - 07))
        );
        assert_eq!(operation_day(&json!({"settled": "not a date"})), None);
        assert_eq!(operation_day(&json!({})), None);
    }

    fn copy_with_withdrawal(day: &str, instrument: &str, quantity: &str) -> CopyRows {
        CopyRows {
            account: invented_account(1),
            refusals: Vec::new(),
            events: Vec::new(),
            withdrawals: vec![DiagnosticSecurityLeg {
                account: invented_account(1),
                instrument: instrument.to_owned(),
                quantity: quantity.to_owned(),
                day: day.to_owned(),
            }],
            cash: Vec::new(),
            instrument_kinds: HashMap::new(),
        }
    }

    #[test]
    fn withdrawal_window_names_the_nearest_withdrawal_of_the_same_instrument() {
        let account = copy_with_withdrawal("2026-01-05", "instrument", "-1");
        let payload = json!({"dates": {"trade": "2026-01-05"}});
        assert_eq!(
            withdrawal_window(Some("instrument"), &Some(payload.clone()), &account),
            "same_day"
        );
        assert_eq!(
            withdrawal_window(None, &Some(payload.clone()), &account),
            "instrument_absent"
        );
        assert_eq!(
            withdrawal_window(Some("instrument"), &Some(json!({})), &account),
            "date_absent"
        );
        assert_eq!(
            withdrawal_window(Some("other"), &Some(payload.clone()), &account),
            "none",
            "another instrument's withdrawal is not this one's"
        );
        // A receipt is no withdrawal.
        let receipt = copy_with_withdrawal("2026-01-05", "instrument", "1");
        assert_eq!(
            withdrawal_window(Some("instrument"), &Some(payload.clone()), &receipt),
            "none"
        );
        for (day, bucket) in [
            ("2026-01-08", "1_to_7_days"),
            ("2026-01-16", "8_to_30_days"),
            ("2026-02-20", "31_to_60_days"),
            ("2026-04-01", "none"),
        ] {
            let account = copy_with_withdrawal(day, "instrument", "-1");
            assert_eq!(
                withdrawal_window(Some("instrument"), &Some(payload.clone()), &account),
                bucket,
                "{day}"
            );
        }
    }
}
