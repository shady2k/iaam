use std::collections::BTreeMap;

use iaam_core::numeric::decimal::Dec;
use serde_json::{Value, json};

use super::{DiagnosticError, Row, field, rows};

const POSITION_FIELDS: &[&str] = &[
    "symbol",
    "isin",
    "quantity",
    "average_price",
    "current_price",
    "maintenance_margin",
    "daily_pnl",
    "unrealized_pnl",
    "current_price_currency",
    "average_price_currency",
    "instrument_type",
    "type",
    "flags",
    "is_blocked",
    "is_theoretical",
];

pub(super) fn summarize(body: &Value) -> Result<Value, DiagnosticError> {
    let positions = rows(body, "positions")?;
    let mut by_symbol = BTreeMap::<_, (Vec<_>, Vec<_>)>::new();
    for row in &positions {
        let Some((symbol, venue)) = field(row, "symbol")
            .and_then(Value::as_str)
            .and_then(|symbol| symbol.rsplit_once('@'))
            .filter(|(symbol, _)| !symbol.is_empty())
        else {
            continue;
        };
        let (misx, rusx) = match venue {
            "MISX" | "RUSX" => by_symbol.entry(symbol).or_default(),
            _ => continue,
        };
        match venue {
            "MISX" => misx.push(*row),
            "RUSX" => rusx.push(*row),
            _ => unreachable!(),
        }
    }

    let mut pairs = Vec::new();
    let mut ambiguous_groups = false;
    for (misx, rusx) in by_symbol.into_values() {
        match (misx.as_slice(), rusx.as_slice()) {
            ([misx], [rusx]) => pairs.push((*misx, *rusx)),
            ([], _) | (_, []) => {}
            _ => ambiguous_groups = true,
        }
    }
    let control = match pairs.as_slice() {
        [(misx, rusx)] if !ambiguous_groups => compare_equity(body, &positions, misx, rusx),
        _ => None,
    };
    let mut comparisons = pairs
        .into_iter()
        .map(|(misx, rusx)| compare_fields(misx, rusx))
        .collect::<Vec<_>>();
    comparisons.sort_by_cached_key(Value::to_string);
    Ok(json!({
        "venue_pairs": comparisons,
        "ambiguous_groups": ambiguous_groups,
        "equity_check": control.unwrap_or_else(|| json!({ "status": "unavailable" })),
    }))
}

fn compare_fields(misx: &Row, rusx: &Row) -> Value {
    let mut matching = Vec::new();
    let mut differing = Vec::new();
    let mut missing = Vec::new();
    for &key in POSITION_FIELDS {
        match (field(misx, key), field(rusx, key)) {
            (None, None) => missing.push(key),
            (Some(left), Some(right)) if left == right => matching.push(key),
            (Some(left), Some(right)) if numeric_equal(key, left, right) => matching.push(key),
            _ => differing.push(key),
        }
    }
    let left = field(misx, "quantity").and_then(decimal);
    let right = field(rusx, "quantity").and_then(decimal);
    let relation = match left.zip(right) {
        Some((left, right)) if left == right => "equal",
        Some(_) => "different",
        None => "unavailable",
    };
    json!({
        "venues": ["MISX", "RUSX"],
        "matching_fields": matching,
        "differing_fields": differing,
        "fields_absent_on_both": missing,
        "quantity_relation": relation,
        "misx_quantity_zero": left.map(|value| value.is_zero()),
        "rusx_quantity_zero": right.map(|value| value.is_zero()),
    })
}

fn numeric_equal(key: &str, left: &Value, right: &Value) -> bool {
    matches!(
        key,
        "quantity"
            | "current_price"
            | "average_price"
            | "maintenance_margin"
            | "daily_pnl"
            | "unrealized_pnl"
    ) && decimal(left)
        .zip(decimal(right))
        .is_some_and(|(left, right)| left == right)
}

fn decimal(value: &Value) -> Option<Dec> {
    let text = value.as_str().or_else(|| value.get("value")?.as_str())?;
    serde_json::from_value(Value::String(text.to_owned())).ok()
}

/// Test three hypotheses against the published equity and available cash for
/// a Moscow Exchange account. Only make comparisons when every row can be
/// valued with a stated RUB price and there is exactly one unambiguous pair.
fn compare_equity(body: &Value, positions: &[&Row], misx: &Row, rusx: &Row) -> Option<Value> {
    let account = body.as_object()?;
    let equity = decimal(field(account, "equity")?)?;
    let portfolio = field(account, "portfolio_mc")?.as_object()?;
    let available = decimal(field(portfolio, "available_cash")?)?;
    let mut other = vec![available];
    for &row in positions {
        if !std::ptr::eq(row, misx) && !std::ptr::eq(row, rusx) {
            other.push(position_value(row)?);
        }
    }
    let baseline = Dec::sum(&other).ok()?;
    let misx = position_value(misx)?;
    let rusx = position_value(rusx)?;
    Some(json!({
        "status": "compared",
        "single_misx_matches": Dec::sum(&[baseline, misx]).ok()? == equity,
        "single_rusx_matches": Dec::sum(&[baseline, rusx]).ok()? == equity,
        "sum_matches": Dec::sum(&[baseline, misx, rusx]).ok()? == equity,
    }))
}

fn position_value(position: &Row) -> Option<Dec> {
    if field(position, "current_price_currency")?.as_str()? != "RUB"
        || field(position, "is_theoretical").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    decimal(field(position, "quantity")?)?
        .checked_mul(decimal(field(position, "current_price")?)?)
        .ok()
}
