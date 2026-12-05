use std::collections::{BTreeMap, BTreeSet};

use iaam_broker::finam::dictionary_seed::FINAM_OPERATION_KINDS;
use serde_json::{Value, json};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

use super::{DiagnosticError, Row, field, rows};

const HISTORY_FIELDS: &[&str] = &[
    "id",
    "trade_id",
    "order_id",
    "account_id",
    "category",
    "timestamp",
    "symbol",
    "symbols",
    "side",
    "change",
    "change_original",
    "change_qty",
    "trade",
    "transaction_category",
    "transaction_name",
    "size",
    "price",
    "accrued_interest",
    "currency",
    "commission",
    "amount",
    "value",
    "comment",
    "client_order_id",
];
const TRADE_DETAILS: &[&str] = &[
    "trade_id",
    "order_id",
    "timestamp",
    "size",
    "price",
    "accrued_interest",
    "commission",
    "amount",
    "value",
];
const MONEY_FIELDS: &[&str] = &[
    "value",
    "amount",
    "units",
    "nanos",
    "currency_code",
    "currency",
];
const CATEGORIES: &[&str] = &[
    "OTHERS",
    "WITHDRAW",
    "INCOME",
    "TAX",
    "INHERITANCE",
    "TRANSFER",
    "CONTRACT_TERMINATION",
    "OUTCOMES",
    "FINE",
    "LOAN",
    "TRADE",
    "REPO",
];
const NAMES: &[&str] = &[
    "Купонный доход",
    "Дивиденды",
    "Доход по предоставлениям займа",
    "Брокерская комиссия",
    "Комиссия за плечо",
    "Покупка",
    "Продажа",
];

pub(super) fn summarize(transactions: &Value, trades: &Value) -> Result<Value, DiagnosticError> {
    let transactions = rows(transactions, "transactions")?;
    let trades = rows(trades, "trades")?;
    let labels = |key, allowed: &[&'static str]| {
        transactions
            .iter()
            .map(|row| label(field(row, key), allowed))
            .collect::<BTreeSet<_>>()
    };
    let categories = FINAM_OPERATION_KINDS
        .iter()
        .map(|(code, _)| *code)
        .chain(CATEGORIES.iter().copied())
        .collect::<Vec<_>>();
    let commissions = transactions
        .iter()
        .copied()
        .filter(|row| raw_categories(row).any(|code| matches!(code, "COMMISSION" | "FEE")))
        .collect::<Vec<_>>();
    let trade_transactions = transactions
        .iter()
        .copied()
        .filter(|row| {
            field(row, "trade").is_some_and(Value::is_object)
                || raw_categories(row).any(|code| {
                    code == "TRADE"
                        || FINAM_OPERATION_KINDS
                            .iter()
                            .any(|&(known, kind)| known == code && matches!(kind, "buy" | "sell"))
                })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "transaction_categories": labels("transaction_category", &categories),
        "transaction_names": labels("transaction_name", NAMES),
        "legacy_categories": labels("category", &categories),
        "transaction_shapes": shapes(&transactions, HISTORY_FIELDS),
        "transaction_trade_shapes": nested_shapes(&transactions, "trade", TRADE_DETAILS),
        "trade_shapes": shapes(&trades, HISTORY_FIELDS),
        "commission_transaction_shapes": shapes(&commissions, HISTORY_FIELDS),
        "trade_commission_shapes": nested_shapes(&trades, "commission", MONEY_FIELDS),
        "trade_linkage": linkage(&trades, &trade_transactions),
        "commission_linkage": linkage(&trades, &commissions),
    }))
}

fn raw_categories(row: &Row) -> impl Iterator<Item = &str> {
    ["transaction_category", "category"]
        .into_iter()
        .filter_map(move |key| field(row, key).and_then(Value::as_str))
}

fn label(value: Option<&Value>, allowed: &[&'static str]) -> &'static str {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return "missing";
    };
    allowed
        .iter()
        .copied()
        .find(|label| value.as_str() == Some(*label))
        .unwrap_or("unknown")
}

fn shapes(rows: &[&Row], allowed: &[&str]) -> BTreeSet<(Vec<String>, Vec<String>)> {
    rows.iter()
        .map(|row| {
            let present = allowed
                .iter()
                .filter(|key| field(row, key).is_some())
                .map(|key| (*key).to_owned())
                .collect();
            let populated = allowed
                .iter()
                .filter(|key| field(row, key).is_some_and(|value| !value.is_null()))
                .map(|key| (*key).to_owned())
                .collect();
            (present, populated)
        })
        .collect()
}

fn nested_shapes(
    rows: &[&Row],
    key: &str,
    allowed: &[&str],
) -> BTreeSet<(Vec<String>, Vec<String>)> {
    let objects = rows
        .iter()
        .filter_map(|row| field(row, key).and_then(Value::as_object))
        .collect::<Vec<_>>();
    shapes(&objects, allowed)
}

fn linkage(trades: &[&Row], transactions: &[&Row]) -> Value {
    json!({
        "trade_id": overlap(trades, transactions, |row| id(row, "trade_id")),
        "order_id": overlap(trades, transactions, |row| id(row, "order_id")),
        "timestamp": overlap(trades, transactions, timestamp),
        "symbol_and_timestamp": overlap(trades, transactions, |row| {
            Some((id(row, "symbol")?, timestamp(row)?))
        }),
        "utc_day": overlap(trades, transactions, |row| timestamp(row).map(|time| time.date())),
    })
}

fn id(row: &Row, key: &str) -> Option<String> {
    match history_field(row, key)? {
        Value::String(id) if !id.trim().is_empty() => Some(id.to_owned()),
        Value::Number(id) if id.is_i64() || id.is_u64() => Some(id.to_string()),
        _ => None,
    }
}

fn timestamp(row: &Row) -> Option<OffsetDateTime> {
    let text = history_field(row, "timestamp")?.as_str()?;
    OffsetDateTime::parse(text, &Rfc3339)
        .ok()
        .map(|time| time.to_offset(UtcOffset::UTC))
}

fn history_field<'a>(row: &'a Row, key: &str) -> Option<&'a Value> {
    field(row, key)
        .filter(|value| !value.is_null())
        .or_else(|| {
            field(row, "trade")
                .and_then(Value::as_object)
                .and_then(|trade| field(trade, key))
        })
}

fn multiplicity<Key: Ord>(
    rows: &[&Row],
    key: &impl Fn(&Row) -> Option<Key>,
) -> (BTreeMap<Key, usize>, bool) {
    let mut counts = BTreeMap::new();
    let mut missing = false;
    for row in rows {
        if let Some(key) = key(row) {
            *counts.entry(key).or_default() += 1;
        } else {
            missing = true;
        }
    }
    (counts, missing)
}

fn overlap<Key: Ord>(
    trades: &[&Row],
    transactions: &[&Row],
    key: impl Fn(&Row) -> Option<Key>,
) -> Value {
    let (trades, missing_trade_keys) = multiplicity(trades, &key);
    let (transactions, missing_transaction_keys) = multiplicity(transactions, &key);
    let patterns = trades
        .iter()
        .filter_map(|(key, left)| {
            Some(match (*left, *transactions.get(key)?) {
                (1, 1) => "one_to_one",
                (1, _) => "one_trade_to_many_transactions",
                (_, 1) => "many_trades_to_one_transaction",
                _ => "many_to_many",
            })
        })
        .collect::<BTreeSet<_>>();
    json!({
        "multiplicity": patterns,
        "trade_keys_missing": missing_trade_keys,
        "transaction_keys_missing": missing_transaction_keys,
        "unmatched_trade_keys": trades.keys().any(|key| !transactions.contains_key(key)),
        "unmatched_transaction_keys": transactions.keys().any(|key| !trades.contains_key(key)),
    })
}
