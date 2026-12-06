//! Price-basis observations for the bond question (iaam-2965).
//!
//! The published trade carries a bare `price` and the portfolio carries a
//! `current_price`; Finam documents neither unit. Three fixed enum labels
//! leave this module and nothing else: no price, quantity, commission or
//! identifier. Each label is a reading of the sample, never an inference
//! pushed past the evidence. Where two readings conflict the label is
//! `ambiguous`, which is a result, not a gap.

use std::collections::{BTreeMap, BTreeSet};

use iaam_core::numeric::approx::dec_to_f64;
use iaam_core::numeric::decimal::Dec;
use serde_json::{Value, json};

use super::{DiagnosticError, Row, decimal, field, rows};

/// The ratio of a trade price to the portfolio price of the same instrument.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Magnitude {
    Same,
    /// The ratio sits within half an order of magnitude of 100 either way.
    Hundredfold,
    /// Neither relation: a factor between roughly 3 and 30, or beyond 300.
    Intermediate,
}

/// Whether the sample paired any trade with a portfolio price at all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reading {
    Absent,
    Observed(Magnitude),
}

impl Reading {
    fn label(self) -> &'static str {
        match self {
            Self::Absent => "current_price_absent",
            Self::Observed(magnitude) => magnitude.label(),
        }
    }
}

impl Magnitude {
    fn label(self) -> &'static str {
        match self {
            Self::Same => "same_magnitude",
            Self::Hundredfold => "differs_by_100x",
            Self::Intermediate => "ambiguous",
        }
    }
}

/// How an absolute price is denominated.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Basis {
    PercentOfPar,
    MoneyPerUnit,
}

impl Basis {
    fn label(self) -> &'static str {
        match self {
            Self::PercentOfPar => "percent_of_par",
            Self::MoneyPerUnit => "money_per_unit",
        }
    }
}

pub(super) fn summarize(
    portfolio: &Value,
    transactions: &Value,
    trades: &Value,
) -> Result<Value, DiagnosticError> {
    let positions = rows(portfolio, "positions")?;
    let transactions = rows(transactions, "transactions")?;
    let trades = rows(trades, "trades")?;

    let prices = portfolio_prices(&positions);
    let magnitude = magnitude_label(&trades, &prices);
    let equity_basis = portfolio_basis(portfolio, &positions);
    let commission_basis = commission_basis(&trades, &transactions);
    Ok(json!({
        "trade_vs_portfolio_magnitude": magnitude.label(),
        "price_basis": price_basis(magnitude, equity_basis, commission_basis),
        "accrued_interest_basis": accrued_interest_basis(&trades),
    }))
}

/// The instrument part of a Finam symbol, without the venue suffix. Finam
/// spells the same instrument `SYMBOL@MISX` and `SYMBOL@RUSX` in a portfolio
/// row and may omit the suffix in a trade row.
fn base_symbol(text: &str) -> Option<String> {
    let base = text.split('@').next()?.trim();
    (!base.is_empty()).then(|| base.to_ascii_uppercase())
}

fn symbol_of(row: &Row) -> Option<String> {
    base_symbol(field(row, "symbol")?.as_str()?)
}

fn portfolio_prices(positions: &[&Row]) -> BTreeMap<String, Vec<Dec>> {
    let mut prices = BTreeMap::<String, Vec<Dec>>::new();
    for row in positions {
        let Some(symbol) = symbol_of(row) else {
            continue;
        };
        let Some(price) = field(row, "current_price").and_then(decimal) else {
            continue;
        };
        if price.is_positive() {
            prices.entry(symbol).or_default().push(price);
        }
    }
    prices
}

fn magnitude_of(price: Dec, current: Dec) -> Option<Magnitude> {
    let ratio = dec_to_f64(&price)? / dec_to_f64(&current)?;
    if !ratio.is_finite() || ratio <= 0.0 {
        return None;
    }
    let order = ratio.log10().abs();
    Some(if order <= 0.5 {
        Magnitude::Same
    } else if (1.5..=2.5).contains(&order) {
        Magnitude::Hundredfold
    } else {
        Magnitude::Intermediate
    })
}

fn magnitude_label(trades: &[&Row], prices: &BTreeMap<String, Vec<Dec>>) -> Reading {
    let mut observed = BTreeSet::new();
    for row in trades {
        let (Some(symbol), Some(price)) = (
            symbol_of(row),
            field(row, "price")
                .and_then(decimal)
                .filter(Dec::is_positive),
        ) else {
            continue;
        };
        for &current in prices.get(&symbol).into_iter().flatten() {
            if let Some(relation) = magnitude_of(price, current) {
                observed.insert(relation);
            }
        }
    }
    match observed.len() {
        0 => Reading::Absent,
        1 => Reading::Observed(*observed.first().expect("a one-item set has its item")),
        _ => Reading::Observed(Magnitude::Intermediate),
    }
}

/// Read the portfolio's own denominator from published equity: a percent of
/// nominal price understates the position by the nominal factor, so the
/// equity-to-quoted-value ratio exposes which denominator `current_price` uses.
/// Cash is removed first where the portfolio publishes it, because it is not
/// part of the quoted value.
fn portfolio_basis(portfolio: &Value, positions: &[&Row]) -> Option<Basis> {
    let account = portfolio.as_object()?;
    let equity = decimal(field(account, "equity")?)?;
    let cash = field(account, "portfolio_mc")
        .and_then(Value::as_object)
        .and_then(|portfolio| field(portfolio, "available_cash"))
        .and_then(decimal);
    let invested = match cash {
        Some(cash) => equity.checked_sub(cash).ok()?,
        None => equity,
    };
    let mut quoted = Dec::zero();
    let mut any = false;
    for row in positions {
        if field(row, "current_price_currency").and_then(Value::as_str) != Some("RUB")
            || field(row, "is_theoretical").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let (Some(quantity), Some(price)) = (
            field(row, "quantity").and_then(decimal),
            field(row, "current_price").and_then(decimal),
        ) else {
            continue;
        };
        quoted = quoted.checked_add(quantity.checked_mul(price).ok()?).ok()?;
        any = true;
    }
    if !any || !quoted.is_positive() || !invested.is_positive() {
        return None;
    }
    let scale = dec_to_f64(&invested)? / dec_to_f64(&quoted)?;
    if (0.8..=1.25).contains(&scale) {
        Some(Basis::MoneyPerUnit)
    } else if (3.0..=30.0).contains(&scale) {
        // A nominal of 1000 rubles divides a percent price into ten parts.
        Some(Basis::PercentOfPar)
    } else if (40.0..=250.0).contains(&scale) {
        // A nominal of 100 rubles divides it into a hundred.
        Some(Basis::PercentOfPar)
    } else {
        None
    }
}

/// Sum the money side of the commission transactions that name the traded
/// instrument and weigh it against `price × size`. A commission that is a
/// plausible fraction of the product makes the product the money turnover;
/// a commission well above that fraction means the product understates the
/// turnover by the nominal factor.
///
/// The threshold carries an assumption about the broker's rate band, so only
/// a reading clear of the band is returned and everything else is `None`.
fn commission_basis(trades: &[&Row], transactions: &[&Row]) -> Option<Basis> {
    let mut notional = BTreeMap::<String, Dec>::new();
    for row in trades {
        let (Some(symbol), Some(price), Some(size)) = (
            symbol_of(row),
            field(row, "price").and_then(decimal),
            field(row, "size").and_then(decimal),
        ) else {
            continue;
        };
        let Some(product) = price.checked_mul(size).ok().filter(Dec::is_positive) else {
            continue;
        };
        let entry = notional.entry(symbol).or_insert(Dec::zero());
        *entry = entry.checked_add(product).ok()?;
    }

    let mut commissions = BTreeMap::<String, Dec>::new();
    for row in transactions {
        if !names_commission(row) {
            continue;
        }
        let Some(change) = field(row, "change").and_then(decimal) else {
            continue;
        };
        let change = if change.is_negative() {
            change.checked_neg().ok()?
        } else {
            change
        };
        for symbol in row_symbols(row) {
            let entry = commissions.entry(symbol).or_insert(Dec::zero());
            *entry = entry.checked_add(change).ok()?;
        }
    }

    let mut observed = BTreeSet::new();
    for (symbol, notional) in &notional {
        let Some(commission) = commissions.get(symbol) else {
            continue;
        };
        if !commission.is_positive() || !notional.is_positive() {
            continue;
        }
        let share = dec_to_f64(commission)? / dec_to_f64(notional)?;
        if share <= 0.02 {
            observed.insert(Basis::MoneyPerUnit);
        } else if share >= 0.05 {
            observed.insert(Basis::PercentOfPar);
        }
    }
    match observed.len() {
        1 => observed.into_iter().next(),
        _ => None,
    }
}

fn names_commission(row: &Row) -> bool {
    let category = field(row, "transaction_category").filter(|value| !value.is_null());
    category
        .and_then(Value::as_i64)
        .is_some_and(|code| code == 7)
        || category
            .and_then(Value::as_str)
            .is_some_and(|text| matches!(text, "COMMISSION" | "FEE"))
        || field(row, "category")
            .and_then(Value::as_str)
            .is_some_and(|text| matches!(text, "COMMISSION" | "FEE"))
}

/// Every instrument the transaction row names, in whichever published field.
fn row_symbols(row: &Row) -> Vec<String> {
    let mut symbols = Vec::new();
    for key in ["symbol", "symbols"] {
        match field(row, key) {
            Some(Value::String(text)) => symbols.extend(
                text.split(|c: char| c == ',' || c.is_whitespace())
                    .filter_map(base_symbol),
            ),
            Some(Value::Array(items)) => symbols.extend(
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(base_symbol),
            ),
            _ => {}
        }
    }
    symbols.sort_unstable();
    symbols.dedup();
    symbols
}

fn price_basis(
    magnitude: Reading,
    portfolio: Option<Basis>,
    commission: Option<Basis>,
) -> &'static str {
    let agreed = match (portfolio, commission) {
        (Some(portfolio), Some(commission)) if portfolio != commission => return "ambiguous",
        (Some(portfolio), _) => Some(portfolio),
        (None, Some(commission)) => Some(commission),
        (None, None) => None,
    };
    match magnitude {
        // The prices are comparable, so one denominator serves both.
        Reading::Observed(Magnitude::Same) => agreed.map_or("ambiguous", Basis::label),
        // One price is roughly a hundred times the other: they cannot share a
        // denominator, and the flag names one basis for both fields.
        Reading::Observed(Magnitude::Hundredfold) => "ambiguous",
        // A factor other than one or a hundred proves no denominator, but an
        // unpaired trade price still carries the commission reading.
        Reading::Observed(Magnitude::Intermediate)
            if portfolio.is_none() && commission.is_some() =>
        {
            commission.map_or("ambiguous", Basis::label)
        }
        Reading::Observed(Magnitude::Intermediate) => "ambiguous",
        Reading::Absent => agreed.map_or("ambiguous", Basis::label),
    }
}

fn accrued_interest_basis(trades: &[&Row]) -> &'static str {
    let mut present = false;
    let mut observed = BTreeSet::new();
    let mut by_symbol = BTreeMap::<String, Vec<(Dec, Dec, Dec)>>::new();
    for row in trades {
        let Some(accrued) = field(row, "accrued_interest")
            .and_then(decimal)
            .filter(Dec::is_positive)
        else {
            continue;
        };
        present = true;
        let (Some(price), Some(size)) = (
            field(row, "price").and_then(decimal),
            field(row, "size").and_then(decimal),
        ) else {
            continue;
        };
        if !price.is_positive() || !size.is_positive() {
            continue;
        }
        // Accrued interest larger than one unit's price cannot be per unit.
        if accrued > price {
            observed.insert("per_trade");
        }
        if let Some(symbol) = symbol_of(row) {
            by_symbol
                .entry(symbol)
                .or_default()
                .push((accrued, price, size));
        }
    }
    if !present {
        return "absent";
    }
    for rows in by_symbol.values() {
        let sizes = rows
            .iter()
            .map(|&(_, _, size)| size)
            .collect::<BTreeSet<_>>();
        if rows.len() < 2 || sizes.len() < 2 {
            continue;
        }
        // Per unit, accrual tracks the price; per trade it tracks price × size.
        // Where one ratio is stable and the other moves with the size, that
        // ratio is the unit the broker published.
        let per_unit = rows
            .iter()
            .filter_map(|&(accrued, price, _)| share(accrued, price))
            .collect::<Vec<_>>();
        let per_trade = rows
            .iter()
            .filter_map(|&(accrued, price, size)| share(accrued, price.checked_mul(size).ok()?))
            .collect::<Vec<_>>();
        if per_unit.len() < 2 || per_trade.len() < 2 {
            continue;
        }
        match (spread(&per_unit), spread(&per_trade)) {
            (Some(unit), Some(trade)) if trade <= 1.5 && unit >= 2.0 => {
                observed.insert("per_trade");
            }
            (Some(unit), Some(trade)) if unit <= 1.5 && trade >= 2.0 => {
                observed.insert("per_unit");
            }
            _ => {}
        }
    }
    match observed.len() {
        1 => observed
            .into_iter()
            .next()
            .expect("a one-item set has its item"),
        _ => "ambiguous",
    }
}

fn share(numerator: Dec, denominator: Dec) -> Option<f64> {
    if !denominator.is_positive() {
        return None;
    }
    let value = dec_to_f64(&numerator)? / dec_to_f64(&denominator)?;
    (value.is_finite() && value > 0.0).then_some(value)
}

fn spread(values: &[f64]) -> Option<f64> {
    let &first = values.first()?;
    let (mut low, mut high) = (first, first);
    for &value in &values[1..] {
        low = low.min(value);
        high = high.max(value);
    }
    (low > 0.0).then_some(high / low)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(portfolio: Value, transactions: Value, trades: Value) -> Value {
        summarize(&portfolio, &transactions, &trades).unwrap()
    }

    #[test]
    fn a_percent_portfolio_and_a_small_commission_read_as_percent_of_par() {
        // Equity is ten times the quoted value: a nominal of 1000 against a
        // percent price. The commission is a tenth of a percent of the
        // product, which is implausible for a money-per-unit turnover.
        let portfolio = json!({
            "equity": {"value": "110000"},
            "portfolio_mc": {"available_cash": {"value": "10000"}},
            "positions": [
                {"symbol": "INVENTED-BOND@MISX", "quantity": {"value": "100"},
                 "current_price": {"value": "100"}, "current_price_currency": "RUB"}
            ]
        });
        let transactions = json!({"transactions": [
            {"transaction_category": 7, "symbol": "INVENTED-BOND@MISX",
             "change": {"units": "-300"}}
        ]});
        let trades = json!({"trades": [
            {"symbol": "INVENTED-BOND", "price": {"value": "100"},
             "size": {"value": "100"}}
        ]});
        let basis = report(portfolio, transactions, trades);
        assert_eq!(basis["trade_vs_portfolio_magnitude"], "same_magnitude");
        assert_eq!(basis["price_basis"], "percent_of_par");
        assert_eq!(basis["accrued_interest_basis"], "absent");
    }

    #[test]
    fn a_hundredfold_relation_names_no_shared_denominator() {
        let portfolio = json!({
            "equity": {"value": "1000"},
            "positions": [
                {"symbol": "INVENTED@MISX", "quantity": {"value": "1"},
                 "current_price": {"value": "1000"}, "current_price_currency": "RUB"}
            ]
        });
        let trades = json!({"trades": [
            {"symbol": "INVENTED", "price": {"value": "10"}, "size": {"value": "1"}}
        ]});
        let basis = report(portfolio, json!({"transactions": []}), trades);
        assert_eq!(basis["trade_vs_portfolio_magnitude"], "differs_by_100x");
        assert_eq!(basis["price_basis"], "ambiguous");
    }

    #[test]
    fn a_trade_without_a_portfolio_price_reports_the_absence() {
        let trades = json!({"trades": [
            {"symbol": "INVENTED-AWAY", "price": {"value": "10"}, "size": {"value": "1"}}
        ]});
        let basis = report(
            json!({"equity": {"value": "1"}, "positions": []}),
            json!({"transactions": []}),
            trades,
        );
        assert_eq!(
            basis["trade_vs_portfolio_magnitude"],
            "current_price_absent"
        );
    }

    #[test]
    fn the_price_a_few_times_larger_is_neither_one_nor_a_hundred() {
        let portfolio = json!({
            "equity": {"value": "1000"},
            "positions": [
                {"symbol": "INVENTED", "quantity": {"value": "1"},
                 "current_price": {"value": "1000"}, "current_price_currency": "RUB"}
            ]
        });
        let trades = json!({"trades": [
            {"symbol": "INVENTED", "price": {"value": "100"}, "size": {"value": "1"}}
        ]});
        let basis = report(portfolio, json!({"transactions": []}), trades);
        assert_eq!(basis["trade_vs_portfolio_magnitude"], "ambiguous");
    }

    #[test]
    fn accrued_interest_tracks_the_price_per_unit_and_the_product_per_trade() {
        let per_unit = json!({"trades": [
            {"symbol": "INVENTED", "price": {"value": "100"}, "size": {"value": "1"},
             "accrued_interest": {"value": "2"}},
            {"symbol": "INVENTED", "price": {"value": "110"}, "size": {"value": "10"},
             "accrued_interest": {"value": "2.2"}}
        ]});
        assert_eq!(
            report(
                json!({"positions": []}),
                json!({"transactions": []}),
                per_unit
            )["accrued_interest_basis"],
            "per_unit"
        );
        let per_trade = json!({"trades": [
            {"symbol": "INVENTED", "price": {"value": "100"}, "size": {"value": "1"},
             "accrued_interest": {"value": "2"}},
            {"symbol": "INVENTED", "price": {"value": "110"}, "size": {"value": "10"},
             "accrued_interest": {"value": "22"}}
        ]});
        assert_eq!(
            report(
                json!({"positions": []}),
                json!({"transactions": []}),
                per_trade
            )["accrued_interest_basis"],
            "per_trade"
        );
    }

    #[test]
    fn an_accrual_above_a_unit_price_is_a_trade_total() {
        let trades = json!({"trades": [
            {"symbol": "INVENTED", "price": {"value": "10"}, "size": {"value": "20"},
             "accrued_interest": {"value": "30"}}
        ]});
        assert_eq!(
            report(
                json!({"positions": []}),
                json!({"transactions": []}),
                trades
            )["accrued_interest_basis"],
            "per_trade"
        );
    }

    #[test]
    fn no_ratio_of_the_sample_leaves_confidence_ambiguous() {
        let trades = json!({"trades": [
            {"symbol": "INVENTED", "price": {"value": "100"}, "size": {"value": "1"},
             "accrued_interest": {"value": "1"}}
        ]});
        assert_eq!(
            report(
                json!({"positions": []}),
                json!({"transactions": []}),
                trades
            )["accrued_interest_basis"],
            "ambiguous"
        );
    }

    #[test]
    fn the_report_carries_only_fixed_labels() {
        let portfolio = json!({
            "equity": {"value": "110000"},
            "portfolio_mc": {"available_cash": {"value": "10000"}},
            "positions": [
                {"symbol": "PRIVATE-BOND@MISX", "quantity": {"value": "100"},
                 "current_price": {"value": "100"}, "current_price_currency": "RUB"}
            ]
        });
        let transactions = json!({"transactions": [
            {"transaction_category": 7, "symbol": "PRIVATE-BOND@MISX",
             "change": {"units": "-300"}}
        ]});
        let trades = json!({"trades": [
            {"symbol": "PRIVATE-BOND", "price": {"value": "100"},
             "size": {"value": "100"}, "accrued_interest": {"value": "2"}}
        ]});
        let exported = report(portfolio, transactions, trades).to_string();
        for secret in ["PRIVATE-BOND", "MISX", "110000", "10000", "100", "300", "2"] {
            assert!(!exported.contains(secret), "{exported}");
        }
    }
}
