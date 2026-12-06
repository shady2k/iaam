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
use iaam_broker::tinkoff::parse::parse_currency_description;
use iaam_broker::tinkoff::{InstrumentIdType, TinkoffClient, TinkoffError};
use iaam_core::ids::AccountId;
use iaam_core::instrument::InstrumentKind;
use iaam_core::money::CurrencyCode;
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

/// The longest window the command accepts, in days.
///
/// Two weeks is enough for the single reconciliation interval under
/// investigation and small enough that the legacy listing stays one bounded
/// answer; a wider question is a different diagnostic, not a longer one. Both
/// ends are counted, so the greatest accepted distance between them is
/// `MAX_DAYS - 1`.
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
    if !(0..MAX_DAYS).contains(&days) || to.next_day().is_none() {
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
            report.insert("cash".to_owned(), cash_comparison(&account.cash, &[], 0));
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

        let (broker_cash, unresolved, portfolio_failure) = match &portfolio {
            Ok((body, _)) => match resolve_cash_currencies(client, body, &allowance).await {
                Ok((rows, unresolved)) => (rows, unresolved, None),
                Err(error) => (Vec::new(), 0, Some(error_view(&error))),
            },
            Err(error) => (Vec::new(), 0, Some(error_view(error))),
        };
        let (broker_operations, operations_failure) = match &operations {
            Ok(body) => (broker_operation_rows(body), None),
            Err(error) => (Vec::new(), Some(error_view(error))),
        };
        // Both failures are named: one answered and one did not is a different
        // state from neither answering, and the reader is the one who must
        // know which question is unanswered.
        let state = match (&portfolio_failure, &operations_failure) {
            (None, None) => "answered",
            (Some(_), None) | (None, Some(_)) => "partial",
            (Some(_), Some(_)) => "failed",
        };
        report.insert(
            "broker".to_owned(),
            json!({
                "state": state,
                "errors": {
                    "portfolio": portfolio_failure.unwrap_or(Value::Null),
                    "operations": operations_failure.clone().unwrap_or(Value::Null),
                },
            }),
        );
        report.insert(
            "cash".to_owned(),
            cash_comparison(&account.cash, &broker_cash, unresolved),
        );
        report.insert(
            "operations".to_owned(),
            operations_comparison(
                &account.events,
                &broker_operations,
                operations_failure.is_none(),
            ),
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

/// Requests the broker reads need: a portfolio and an operations listing per
/// account, one description per currency a portfolio can hold, and a small
/// spare.
fn host_requests(accounts: usize) -> u32 {
    // The five currencies this system accounts in: a portfolio cannot name
    // more, so the description reads are bounded by that.
    const CURRENCY_DESCRIPTIONS: u32 = 5;
    let per_account = 2u32.saturating_add(CURRENCY_DESCRIPTIONS);
    per_account
        .saturating_mul(u32::try_from(accounts).unwrap_or(u32::MAX))
        .saturating_add(2)
}

/// Cash rows with the currency each position names.
///
/// A raw portfolio position names a currency only by its instrument UID: the
/// code comes from a description call, which the sync itself makes. Without
/// it a currency position would be dropped and the report would call the
/// broker's side `absent` while the broker had answered — a false answer. One
/// description read per currency position (at most the currencies this system
/// accounts in) is what keeps that answer true, and a position still without a
/// code after it is counted, never guessed.
async fn resolve_cash_currencies(
    client: &TinkoffClient,
    body: &str,
    allowance: &RequestAllowance,
) -> Result<(Vec<BrokerCash>, usize), TinkoffError> {
    let mut parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    if let Some(positions) = parsed.get_mut("positions").and_then(Value::as_array_mut) {
        for position in positions.iter_mut() {
            if position.get("instrumentType").and_then(Value::as_str) != Some("currency") {
                continue;
            }
            if position.get("currency").and_then(Value::as_str).is_some() {
                continue;
            }
            let Some(uid) = position
                .get("instrumentUid")
                .and_then(Value::as_str)
                .filter(|uid| !uid.is_empty())
            else {
                continue;
            };
            let described = client
                .get_currency(uid, InstrumentIdType::Uid, None, allowance)
                .await?;
            let code = parse_currency_description(&described)
                .ok()
                .map(|description| description.nominal.currency().code().to_owned());
            if let Some(code) = code {
                position["currency"] = Value::String(code);
            }
        }
    }
    Ok(broker_cash_rows(&parsed.to_string()))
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

/// A decimal `units`/`nano` pair as signed minor units of `currency`.
///
/// The scale is the currency's own: two decimal places for the fiat codes and
/// four for a gram of gold, so a gold account is not reported a hundred times
/// over. A nano is a billionth of the unit, so its divisor is what ten raised
/// to the remaining places is. Truncation is deliberate: the bucket only needs
/// the order of magnitude.
fn amount_minor(currency: CurrencyCode, value: &Value) -> Option<i64> {
    let units = value
        .get("units")
        .and_then(Value::as_str)
        .unwrap_or("0")
        .parse::<i64>()
        .ok()?;
    let nano = value.get("nano").and_then(Value::as_i64).unwrap_or(0);
    let scale = 10i64.checked_pow(currency.minor_units())?;
    let divisor = 10i64.checked_pow(9u32.checked_sub(currency.minor_units())?)?;
    let whole = units.checked_mul(scale)?;
    whole.checked_add(nano / divisor)
}

/// A money value as its currency and signed minor units.
///
/// The currency must be one this system accounts in; anything else is `None`
/// rather than the broker's own string, which is what keeps an arbitrary code
/// out of the report.
fn money(value: Option<&Value>) -> Option<(CurrencyCode, i64)> {
    let value = value?;
    let currency = CurrencyCode::from_code(&value.get("currency")?.as_str()?.to_ascii_uppercase())?;
    Some((currency, amount_minor(currency, value)?))
}

struct BrokerCash {
    currency: CurrencyCode,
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
    currency: Option<CurrencyCode>,
    payment: Option<i64>,
    operation_id: Option<String>,
}

/// Cash rows from the portfolio: positions whose instrument type is a
/// currency, summed per currency, and the positions whose currency the wire
/// did not carry.
///
/// The raw portfolio names a currency position by its instrument UID and
/// leaves the code to a separate description call, so a row can arrive without
/// one. Such a row is counted, never dropped in silence: a comparison that
/// says `absent` while the broker did answer is a false answer, and the count
/// is what tells the reader which of the two happened.
fn broker_cash_rows(body: &str) -> (Vec<BrokerCash>, usize) {
    let Ok(body) = serde_json::from_str::<Value>(body) else {
        return (Vec::new(), 0);
    };
    let mut totals: BTreeMap<CurrencyCode, i64> = BTreeMap::new();
    let mut unresolved = 0usize;
    for position in body
        .get("positions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if position.get("instrumentType").and_then(Value::as_str) != Some("currency") {
            continue;
        }
        // A currency row states its code beside the quantity, not inside it,
        // and only after the adapter's description call: without one the row
        // is unresolved, not absent.
        let Some(currency) = position
            .get("currency")
            .and_then(Value::as_str)
            .and_then(|code| CurrencyCode::from_code(&code.to_ascii_uppercase()))
        else {
            unresolved += 1;
            continue;
        };
        let Some(minor) = position
            .get("quantity")
            .and_then(|quantity| amount_minor(currency, quantity))
        else {
            unresolved += 1;
            continue;
        };
        let entry = totals.entry(currency).or_insert(0);
        *entry = entry.saturating_add(minor);
    }
    let rows = totals
        .into_iter()
        .map(|(currency, minor)| BrokerCash { currency, minor })
        .collect();
    (rows, unresolved)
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
        // The legacy listing is asked without a state filter and answers
        // cancelled and in-progress rows too; neither has moved money yet, so
        // neither belongs in a comparison against journal legs.
        .filter(|row| {
            !matches!(
                row.get("state").and_then(Value::as_str),
                Some("OPERATION_STATE_CANCELED" | "OPERATION_STATE_PROGRESS")
            )
        })
        .map(|row| {
            let (currency, payment) = money(row.get("payment"))
                .map_or((None, None), |(currency, minor)| {
                    (Some(currency), Some(minor))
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

/// The journal's side against the broker's portfolio cash, per currency.
///
/// Either side may be missing, and the difference is computed only when both
/// answered: a difference against an unanswered side would be the whole
/// side's own magnitude wearing the name of a discrepancy.
fn cash_comparison(
    journal: &[DiagnosticCashTotal],
    broker: &[BrokerCash],
    unresolved: usize,
) -> Value {
    let mut journal_totals: BTreeMap<CurrencyCode, i64> = BTreeMap::new();
    let mut outside = 0usize;
    for row in journal {
        match CurrencyCode::from_code(&row.currency.to_ascii_uppercase()) {
            Some(currency) => {
                let entry = journal_totals.entry(currency).or_insert(0);
                *entry = entry.saturating_add(row.minor);
            }
            None => outside += 1,
        }
    }
    let mut broker_totals: BTreeMap<CurrencyCode, i64> = BTreeMap::new();
    for row in broker {
        let entry = broker_totals.entry(row.currency).or_insert(0);
        *entry = entry.saturating_add(row.minor);
    }
    let mut currencies: BTreeSet<CurrencyCode> = journal_totals.keys().copied().collect();
    currencies.extend(broker_totals.keys().copied());
    let rows: Vec<Value> = currencies
        .into_iter()
        .map(|currency| {
            let journal_side = journal_totals.get(&currency).copied();
            let broker_side = broker_totals.get(&currency).copied();
            let difference = match (journal_side, broker_side) {
                (Some(journal), Some(broker)) => Some(bucket(journal.saturating_sub(broker))),
                _ => None,
            };
            json!({
                "currency": currency.code(),
                "broker": broker_side.map_or("absent".to_owned(), bucket),
                "journal": journal_side.map_or("absent".to_owned(), bucket),
                "difference": difference.map_or(Value::Null, Value::String),
            })
        })
        .collect();
    let mut limitations = vec![
        "journal_side_is_a_plain_leg_sum_not_a_reconciliation_balance",
        "broker_side_is_the_present_portfolio_of_the_read",
    ];
    if unresolved > 0 {
        limitations.push("broker_cash_rows_without_a_resolved_currency");
    }
    if outside > 0 {
        limitations.push("journal_currency_outside_the_accounting_vocabulary");
    }
    json!({
        "method": "broker_portfolio_currency_rows_vs_journal_money_legs_through_to",
        "currencies": rows,
        "broker_unresolved_rows": unresolved,
        "limitations": limitations,
    })
}

/// The broker's operation rows against the journal's, per kind and currency.
fn operations_comparison(
    events: &[DiagnosticEvent],
    broker: &[BrokerOperation],
    broker_answered: bool,
) -> Value {
    let mut journal: BTreeMap<(&'static str, CurrencyCode), i64> = BTreeMap::new();
    let mut without_source_kind = 0usize;
    let mut outside = 0usize;
    for event in events {
        if event.source_kind.is_none() {
            without_source_kind += 1;
        }
        for (currency, minor) in &event.cash {
            let Some(currency) = CurrencyCode::from_code(&currency.to_ascii_uppercase()) else {
                outside += 1;
                continue;
            };
            let entry = journal
                .entry((kind_code(event.source_kind.as_deref()), currency))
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
    let mut broker_rows: BTreeMap<(&'static str, Option<CurrencyCode>), BrokerAggregate> =
        BTreeMap::new();
    for operation in broker {
        let entry = broker_rows
            .entry((operation.kind, operation.currency))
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
    let mut keys: BTreeSet<(&'static str, Option<CurrencyCode>)> = journal
        .keys()
        .map(|(kind, currency)| (*kind, Some(*currency)))
        .collect();
    keys.extend(broker_rows.keys().copied());
    let types: Vec<Value> = keys
        .into_iter()
        .map(|(kind, currency)| {
            let journal_side = currency.and_then(|currency| journal.get(&(kind, currency)).copied());
            let broker_side = broker_rows
                .get(&(kind, currency))
                .copied()
                .unwrap_or_default();
            let BrokerAggregate {
                payment: broker_payment,
                rows: broker_count,
                unpaired_rows,
                unpaired_payment,
            } = broker_side;
            // A difference needs both sides: against an unanswered broker the
            // journal's own magnitude is not a discrepancy.
            let difference = match (journal_side, broker_count) {
                (Some(journal), count) if count > 0 => {
                    Some(bucket(journal.saturating_sub(broker_payment)))
                }
                _ => None,
            };
            json!({
                "operation_kind": kind,
                "currency": currency.map_or("absent".to_owned(), |currency| currency.code().to_owned()),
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
    if !broker_answered {
        limitations.push("broker_operations_unavailable");
    }
    if broker.is_empty() && broker_answered {
        limitations.push("broker_operations_answered_empty");
    }
    if without_source_kind > 0 {
        limitations.push("journal_events_without_source_kind_grouped_as_other");
    }
    if outside > 0 {
        limitations.push("journal_currency_outside_the_accounting_vocabulary");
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

    let payload: Option<Value> = serde_json::from_str(&refusal.payload).ok();
    // The sync writes a refusal's payload in one of two shapes: a mapped
    // `SubmittedOperation` (the `kind` object names the variant) or, for a
    // quarantine and for a fund or bond redemption set aside, the broker's own
    // wire row. Both are refusals of the same channel, and the questions are
    // asked of both.
    let mapped = payload
        .as_ref()
        .filter(|payload| payload.get("kind").is_some());
    let wire = payload
        .as_ref()
        .filter(|payload| payload.get("kind").is_none());

    let branch = refusal_branch(&refusal.reason, mapped.is_some());

    let kind = mapped
        .and_then(|payload| payload.get("kind"))
        .and_then(Value::as_object)
        .and_then(|kind| kind.iter().next());
    let body = kind.map(|(_, body)| body);
    let source_code = mapped
        .and_then(|payload| payload.get("source_kind"))
        .and_then(Value::as_str)
        .or_else(|| wire.and_then(wire_operation_type));
    let operation_kind = match kind {
        Some((name, _)) => operation_kind_code(name),
        // A wire row names its kind by the broker's code and nowhere else.
        None => kind_code(source_code),
    };
    let source_operation_type = source_code.map_or("other", |code| kind_code(Some(code)));

    // A wire row names the instrument by its broker UID; the redemption
    // refusal's own sentence names the catalogue instrument it is about,
    // which is what the journal's legs are keyed by.
    let instrument = instrument_in_sentence(&refusal.reason)
        .or_else(|| {
            body.and_then(|body| body.get("instrument"))
                .and_then(Value::as_str)
        })
        .or_else(|| wire.and_then(wire_instrument_uid))
        .filter(|id| !id.is_empty());
    let instrument_kind = instrument.map_or("absent", |id| {
        account
            .instrument_kinds
            .get(id)
            .and_then(|kind| kind.as_deref())
            .and_then(InstrumentKind::from_code)
            .map_or("unknown", InstrumentKind::code)
    });

    let payment_sign = match (kind, wire) {
        (Some(_), _) => payment_sign(operation_kind, body),
        // The refused wire row states a signed payment itself.
        (None, Some(wire)) => wire_sign(wire.get("payment")),
        (None, None) => "unknown",
    };
    let quantity_sign = match (kind, wire) {
        (Some(_), _) => match operation_kind {
            "buy" | "opening_position" => "positive",
            "sell" | "securities_transfer_out" => "negative",
            _ => "none",
        },
        (None, Some(wire)) => wire_sign(wire.get("quantity")),
        (None, None) => "none",
    };

    let operation_id = mapped
        .and_then(|payload| payload.get("source_operation_id"))
        .and_then(Value::as_str)
        .or_else(|| wire.and_then(|wire| wire.get("id")).and_then(Value::as_str))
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

    let day = match (kind, wire) {
        (Some(_), _) => payload
            .as_ref()
            .and_then(|payload| payload.get("dates"))
            .and_then(operation_day),
        (None, Some(wire)) => wire_day(wire),
        (None, None) => None,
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
        "withdrawal_window": withdrawal_window(instrument, day, account),
    })
}

/// The refusal's own reading of why the row was set aside, as a closed code.
///
/// A mapped row's sentence starts with the field it judged; the sync's own
/// quarantines and the redemption refusal write plain sentences, and each
/// prefix is mapped here so no sentence reaches the report.
fn refusal_branch(reason: &str, mapped: bool) -> &'static str {
    if mapped {
        return match reason
            .split_once(':')
            .map(|(field, _)| field.trim())
            .unwrap_or("")
        {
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
        };
    }
    let lower = reason.to_ascii_lowercase();
    for (prefix, branch) in [
        ("kind_not_in_dictionary", "kind_not_in_dictionary"),
        ("fund unit redemption", "fund_redemption"),
        (
            "ambiguous fund withdrawal/redemption pair",
            "ambiguous_redemption_pair",
        ),
        ("bond redemption reports zero quantity", "zero_quantity"),
        ("currency portfolio row refused", "currency_row_refused"),
        ("quantity:", "quantity"),
        ("payment:", "payment"),
        ("price:", "price"),
        ("instrument", "instrument"),
    ] {
        if lower.starts_with(prefix) {
            return branch;
        }
    }
    "other"
}

/// The broker's own operation type on a wire refusal row.
fn wire_operation_type(row: &Value) -> Option<&str> {
    [
        "operationType",
        "operation_type",
        "transactionType",
        "transaction_type",
        "type",
        "kind",
    ]
    .into_iter()
    .find_map(|field| row.get(field).and_then(Value::as_str))
}

fn wire_instrument_uid(row: &Value) -> Option<&str> {
    ["instrumentUid", "instrument_uid", "figi"]
        .into_iter()
        .find_map(|field| row.get(field).and_then(Value::as_str))
}

/// The sign of a signed wire value, whether it states units or a plain number.
fn wire_sign(value: Option<&Value>) -> &'static str {
    let Some(value) = value else {
        return "unknown";
    };
    let units = value
        .get("units")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| value.as_str().map(str::to_owned))
        .or_else(|| value.as_i64().map(|number| number.to_string()));
    let nano = value.get("nano").and_then(Value::as_i64);
    match units.as_deref().map(str::trim) {
        Some(units) if units.starts_with('-') => "negative",
        Some(units) if !units.is_empty() && units != "0" => "positive",
        // A whole part of zero still carries the sign in its nanos: half a
        // unit is a positive or a negative payment, not a zero one.
        Some(_) => match nano {
            Some(nano) if nano < 0 => "negative",
            Some(nano) if nano > 0 => "positive",
            _ => "zero",
        },
        None => "unknown",
    }
}

/// The day a wire refusal row states, from its own date field.
fn wire_day(row: &Value) -> Option<Date> {
    ["date", "tradeDate", "trade_date", "settlementDate"]
        .into_iter()
        .filter_map(|field| row.get(field).and_then(Value::as_str))
        .find_map(|moment| {
            Date::parse(moment, &Iso8601::DATE).ok().or_else(|| {
                time::OffsetDateTime::parse(moment, &Iso8601::DEFAULT)
                    .ok()
                    .map(time::OffsetDateTime::date)
            })
        })
}

/// The catalogue instrument a refusal's own sentence names, if it names one.
fn instrument_in_sentence(reason: &str) -> Option<&str> {
    reason
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_ascii_hexdigit() && c != '-'))
        .find(|word| word.len() == 36 && word.split('-').map(str::len).eq([8, 4, 4, 4, 12]))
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
    day: Option<Date>,
    account: &CopyRows,
) -> &'static str {
    let Some(instrument) = instrument else {
        return "instrument_absent";
    };
    let Some(day) = day else {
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
        /// Answer the portfolio the way the wire does: a currency position
        /// names its instrument, not its code, and the code is described by a
        /// separate call.
        describe_currency: bool,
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
                    let cash = if self.describe_currency {
                        json!({"instrumentType": "currency",
                               "instrumentUid": "private-currency-uid",
                               "quantity": {"units": "2", "nano": 0}})
                    } else {
                        json!({"instrumentType": "currency", "currency": "rub",
                               "quantity": {"units": "6123", "nano": 0}})
                    };
                    (
                        200,
                        json!({
                            "positions": [
                                cash,
                                {"instrumentType": "share", "ticker": TICKER,
                                 "quantity": {"units": "3", "nano": 0}},
                            ]
                        }),
                    )
                } else if path.ends_with("InstrumentsService/CurrencyBy") {
                    assert!(!request.logged_url().contains("private-currency-uid"));
                    (
                        200,
                        json!({"instrument": {
                            "isoCurrencyName": "XAU",
                            "nominal": {"units": "1", "nano": 0, "currency": "XAU"},
                            "currency": "rub",
                            "lot": 1,
                        }}),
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
        client_with_mock(Broker {
            reject,
            describe_currency: false,
        })
    }

    fn client_with_mock(broker: Broker) -> TinkoffClient {
        let key = Key::from_bytes([7; 32]);
        let token = open(&key, &seal(&key, TOKEN)).expect("token opens");
        TinkoffClient::new(Environment::Prod, token, Arc::new(broker))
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
            TOKEN,
            UNKNOWN_CODE,
            "OPERATION_TYPE_BUY",
            "OPERATION_TYPE_SERVICE_FEE",
            "OPERATION_TYPE_INPUT",
            "OPERATION_TYPE_BOND_REPAYMENT",
            "invented instrument",
            "invented-hash",
            "expected a positive decimal",
            "received a negative one",
            "2026-01-05",
            "2026-01-06",
            "2026-01-07",
            "2026-01-08",
            "6123",
            "7319",
            "154321",
            "731900",
            "431190",
            "8300",
            "12342",
            "1.5",
            "55555555-5555-5555-5555-555555555555",
            "66666666-6666-6666-6666-666666666666",
            "77777777-7777-7777-7777-777777777777",
            "88888888-8888-8888-8888-888888888888",
            "99999999-9999-9999-9999-999999999999",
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
        // The portfolio answered and the operations did not: the report says
        // which of the two questions is unanswered instead of calling both
        // failed or both answered.
        assert_eq!(account["broker"]["state"], "partial");
        assert_eq!(account["broker"]["errors"]["portfolio"], Value::Null);
        assert_eq!(
            account["broker"]["errors"]["operations"]["error_kind"],
            "gateway"
        );
        assert_eq!(
            account["broker"]["errors"]["operations"]["status_code"],
            Value::Null
        );
        // The portfolio answered, so its cash side is read and not absent.
        assert_eq!(
            account["cash"]["currencies"][0]["broker"],
            "positive:100_to_10000"
        );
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

    fn arguments(from: &str, to: &str) -> Args {
        Args {
            database_copy: PathBuf::from("/nonexistent/invented-copy.sqlite"),
            from: from.to_owned(),
            to: to.to_owned(),
        }
    }

    #[tokio::test]
    async fn the_window_is_at_most_fourteen_days_and_both_ends_are_counted() {
        let nowhere = |_: &str| None;
        for (from, to) in [
            ("2026-01-01", "2026-01-15"),
            ("2026-01-05", "2026-01-01"),
            ("not a date", "2026-01-05"),
            ("2026-01-01", "not a date"),
        ] {
            assert!(
                matches!(
                    run(arguments(from, to), &nowhere).await,
                    Err(DiagnosticError::Range)
                ),
                "{from}..{to} must be refused as a range"
            );
        }
        // Fourteen days inclusive is accepted as a range: it fails later, on a
        // copy that is not there, never with the range's own refusal.
        for (from, to) in [("2026-01-01", "2026-01-14"), ("2026-01-05", "2026-01-05")] {
            let refusal = run(arguments(from, to), &nowhere).await;
            assert!(
                !matches!(refusal, Err(DiagnosticError::Range)),
                "{from}..{to} is within the window"
            );
        }
    }

    #[test]
    fn host_requests_counts_two_calls_per_account_plus_the_two_documents() {
        assert_eq!(host_requests(0), 2);
        assert_eq!(host_requests(3), 23);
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
    fn an_amount_is_units_and_nanos_in_the_currency_s_minor_units() {
        let rub = CurrencyCode::Rub;
        assert_eq!(
            amount_minor(rub, &json!({"units": "12", "nano": 0})),
            Some(1_200)
        );
        assert_eq!(
            amount_minor(rub, &json!({"units": "-3", "nano": 0})),
            Some(-300)
        );
        // A nano is a billionth and a minor unit a hundredth: it truncates to
        // the hundredth, which is all the bucket needs.
        assert_eq!(
            amount_minor(rub, &json!({"units": "1", "nano": 990_000_000})),
            Some(199)
        );
        // Gold is accounted in ten-thousandths of a gram: the same reading is
        // a hundred times larger, which is the whole point of the currency's
        // own scale.
        assert_eq!(
            amount_minor(CurrencyCode::Xau, &json!({"units": "12", "nano": 0})),
            Some(120_000)
        );
        assert_eq!(
            amount_minor(
                CurrencyCode::Xau,
                &json!({"units": "1", "nano": 990_000_000})
            ),
            Some(19_900)
        );
        assert_eq!(amount_minor(rub, &json!({"nano": 0})), Some(0));
        assert_eq!(
            amount_minor(rub, &json!({"units": "not a number", "nano": 0})),
            None
        );
        assert_eq!(
            amount_minor(rub, &json!({"units": "9223372036854775807", "nano": 0})),
            None,
            "an amount that overflows a minor unit is not guessed"
        );
    }

    #[test]
    fn money_is_a_currency_and_its_minor_amount_or_nothing() {
        assert_eq!(
            money(Some(&json!({"units": "5", "nano": 0, "currency": "rub"}))),
            Some((CurrencyCode::Rub, 500))
        );
        assert_eq!(
            money(Some(&json!({"units": "5", "nano": 0, "currency": "XAU"}))),
            Some((CurrencyCode::Xau, 50_000))
        );
        assert_eq!(money(Some(&json!({"units": "5", "nano": 0}))), None);
        assert_eq!(
            money(Some(&json!({"units": "5", "nano": 0, "currency": 7}))),
            None
        );
        // A code outside the accounting vocabulary is no currency here: the
        // broker's own string never reaches the report.
        assert_eq!(
            money(Some(
                &json!({"units": "5", "nano": 0, "currency": "private-currency"})
            )),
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
                {"instrumentType": "currency", "currency": "xau",
                 "quantity": {"units": "2", "nano": 0}},
                {"instrumentType": "share", "currency": "rub",
                 "quantity": {"units": "999", "nano": 0}},
                // A raw portfolio row names no currency until the description
                // call: it is counted as unresolved, never dropped in silence.
                {"instrumentType": "currency", "quantity": {"units": "1", "nano": 0}},
                {"instrumentType": "currency", "currency": "rub"},
                {"instrumentType": "currency", "currency": "private-currency",
                 "quantity": {"units": "1", "nano": 0}},
            ]
        })
        .to_string();
        let (rows, unresolved) = broker_cash_rows(&body);
        assert_eq!(
            rows.iter()
                .map(|row| (row.currency.code(), row.minor))
                .collect::<Vec<_>>(),
            vec![("RUB", 1_500), ("USD", 200), ("XAU", 20_000)]
        );
        assert_eq!(unresolved, 3, "no quantity, no code and a foreign code");
        let (rows, unresolved) = broker_cash_rows("not json");
        assert!(rows.is_empty());
        assert_eq!(unresolved, 0);
        let (rows, unresolved) = broker_cash_rows("{}");
        assert!(rows.is_empty());
        assert_eq!(unresolved, 0);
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
        assert_eq!(rows[0].currency, Some(CurrencyCode::Rub));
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
        let day = Some(date!(2026 - 01 - 05));
        assert_eq!(
            withdrawal_window(Some("instrument"), day, &account),
            "same_day"
        );
        assert_eq!(withdrawal_window(None, day, &account), "instrument_absent");
        assert_eq!(
            withdrawal_window(Some("instrument"), None, &account),
            "date_absent"
        );
        assert_eq!(
            withdrawal_window(Some("other"), day, &account),
            "none",
            "another instrument's withdrawal is not this one's"
        );
        // A receipt is no withdrawal.
        let receipt = copy_with_withdrawal("2026-01-05", "instrument", "1");
        assert_eq!(withdrawal_window(Some("instrument"), day, &receipt), "none");
        for (day, bucket) in [
            ("2026-01-08", "1_to_7_days"),
            ("2026-01-16", "8_to_30_days"),
            ("2026-02-20", "31_to_60_days"),
            ("2026-04-01", "none"),
        ] {
            let account = copy_with_withdrawal(day, "instrument", "-1");
            assert_eq!(
                withdrawal_window(Some("instrument"), Some(date!(2026 - 01 - 05)), &account),
                bucket,
                "{day}"
            );
        }
    }

    fn wire_refusal(payload: Value, reason: &str) -> DiagnosticRefusal {
        DiagnosticRefusal {
            account: invented_account(1),
            dimensions: "cash|positions".to_owned(),
            reason: reason.to_owned(),
            payload: payload.to_string(),
        }
    }

    #[test]
    fn a_wire_refusal_names_its_operation_and_its_instrument_from_its_own_row() {
        let mut account = copy_with_withdrawal("2026-01-05", INSTRUMENT, "-1");
        account.instrument_kinds.insert(
            INSTRUMENT.to_owned(),
            Some(InstrumentKind::MutualFund.code().to_owned()),
        );
        let refusal = wire_refusal(
            json!({
                "id": "private-wire-operation",
                "type": "OPERATION_TYPE_SELL",
                "instrumentUid": INSTRUMENT,
                "date": "2026-01-05T10:00:00Z",
                "quantity": "-1.5",
                "payment": {"units": "500", "nano": 0, "currency": "rub"},
            }),
            "fund unit redemption of instrument this-is-not-a-uuid: 1.5 units withdrawn;              the instrument is not a fund unit",
        );
        let view = refusal_view(&refusal, &account);
        // The sentence names no catalogue instrument here, so the kind is the
        // wire row's own and the branch is the redemption's.
        assert_eq!(view["branch"], "fund_redemption");
        assert_eq!(view["operation_kind"], "sell");
        assert_eq!(view["source_operation_type"], "sell");
        assert_eq!(view["quantity_sign"], "negative");
        assert_eq!(view["payment_sign"], "positive");
        assert_eq!(view["journal_match"], "absent");
        assert_eq!(view["withdrawal_window"], "same_day");
        for secret in [
            "private-wire-operation",
            "private-broker-instrument",
            INSTRUMENT,
        ] {
            assert!(!view.to_string().contains(secret), "leaked: {secret}");
        }
    }

    #[test]
    fn a_redemption_sentence_names_the_instrument_the_journal_keys_by() {
        let mut account = copy_with_withdrawal("2026-01-05", INSTRUMENT, "-1");
        account.instrument_kinds.insert(
            INSTRUMENT.to_owned(),
            Some(InstrumentKind::MutualFund.code().to_owned()),
        );
        let refusal = wire_refusal(
            json!({"id": "private-wire-operation", "type": "OPERATION_TYPE_SELL",
                   "date": "2026-01-05T10:00:00Z"}),
            &format!(
                "fund unit redemption of instrument {INSTRUMENT}: 1.5 units withdrawn; \
                 redemption is partial"
            ),
        );
        let view = refusal_view(&refusal, &account);
        assert_eq!(view["instrument_kind"], "mutual_fund");
        assert_eq!(view["withdrawal_window"], "same_day");
        assert!(!view.to_string().contains(INSTRUMENT));
    }

    #[test]
    fn every_sync_sentence_has_a_closed_branch() {
        for (reason, branch) in [
            (
                "fund unit redemption of instrument x: 1 units withdrawn; r",
                "fund_redemption",
            ),
            (
                "bond redemption reports zero quantity and the journal holds no positive position",
                "zero_quantity",
            ),
            (
                "kind_not_in_dictionary: OPERATION_TYPE_PRIVATE",
                "kind_not_in_dictionary",
            ),
            (
                "ambiguous fund withdrawal/redemption pair: two withdrawals",
                "ambiguous_redemption_pair",
            ),
            (
                "currency portfolio row refused: no description",
                "currency_row_refused",
            ),
            ("quantity: expected a positive decimal", "quantity"),
            ("an invented sentence", "other"),
        ] {
            assert_eq!(refusal_branch(reason, false), branch, "{reason}");
        }
        // A mapped row reads its field before the colon.
        assert_eq!(
            refusal_branch("quantity: expected a positive decimal", true),
            "quantity"
        );
        assert_eq!(refusal_branch("invented", true), "other");
    }

    #[tokio::test]
    async fn a_currency_position_is_described_rather_than_dropped() {
        let store = store();
        let report = collect(
            &store,
            &client_with_mock(Broker {
                reject: false,
                describe_currency: true,
            }),
            date!(2026 - 01 - 05),
            date!(2026 - 01 - 07),
        )
        .await
        .expect("report");
        let cash = &report["accounts"][0]["cash"];
        let gold = cash["currencies"]
            .as_array()
            .expect("currency rows")
            .iter()
            .find(|row| row["currency"] == "XAU")
            .expect("the described currency's row");
        // Two grams of gold are 20 000 ten-thousandths, not 200 hundredths:
        // the position is read in its own currency's scale.
        assert_eq!(gold["broker"], "positive:100_to_10000");
        assert_eq!(cash["broker_unresolved_rows"], 0);
        assert!(
            !cash["limitations"]
                .to_string()
                .contains("without_a_resolved_currency")
        );
        // The description request carries the instrument, never the account.
        assert!(!report.to_string().contains("private-currency-uid"));
    }

    #[test]
    fn a_wire_sign_reads_the_nanos_a_zero_whole_part_leaves() {
        assert_eq!(
            wire_sign(Some(&json!({"units": "-3", "nano": 0}))),
            "negative"
        );
        assert_eq!(
            wire_sign(Some(&json!({"units": "3", "nano": 0}))),
            "positive"
        );
        assert_eq!(wire_sign(Some(&json!({"units": "0", "nano": 0}))), "zero");
        assert_eq!(
            wire_sign(Some(&json!({"units": "0", "nano": -500_000_000}))),
            "negative",
            "half a unit is not a zero payment"
        );
        assert_eq!(
            wire_sign(Some(&json!({"units": "0", "nano": 500_000_000}))),
            "positive"
        );
        assert_eq!(
            wire_sign(Some(&json!({}))),
            "unknown",
            "no value is no sign"
        );
        assert_eq!(wire_sign(None), "unknown");
    }
}
