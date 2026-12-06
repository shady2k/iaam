use iaam_core::event::provenance::ParserVersion;

// Re-export so `tinkoff::ChannelOperationKind` and
// `finam::ChannelOperationKind` continue to mean the same type:
// channel names remain familiar while the type behind them is shared.
pub use crate::operation_kind::ChannelOperationKind;
use iaam_core::money::{CurrencyCode, PostedMinor, Quantity};
use iaam_core::numeric::decimal::Dec;
use iaam_core::reconciliation::claim::{BalancePoint, ControlClaim};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime};

/// Finam Trade API response parser version.
pub const FINAM_PARSER_VERSION: &str = "finam-api/4";

/// Error while parsing a Finam response.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ParseError {
    #[error("Finam response is not valid JSON: {0}")]
    Json(String),
    #[error("Finam response is missing field {field}")]
    MissingField { field: &'static str },
    #[error("Finam response field {field} contains invalid value {value}")]
    InvalidField { field: &'static str, value: String },
    #[error("field {field} is not an RFC 3339 timestamp")]
    InvalidTimestamp { field: &'static str },
    #[error("field {field} is not a UUID: {value}")]
    InvalidIdentifier { field: &'static str, value: String },
    #[error("unsupported Finam currency: {value}")]
    UnsupportedCurrency { value: String },
    #[error("field {field} cannot be represented in currency minor units {currency:?}")]
    NonRepresentableFraction {
        field: &'static str,
        currency: CurrencyCode,
    },
    #[error("exact number overflow in field {field}")]
    NumericOverflow { field: &'static str },
}

/// An operation's monetary value in currency minor units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelMoney {
    pub amount: PostedMinor,
    pub currency: CurrencyCode,
}

/// A transaction received from the Finam API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelOperation {
    pub date: Option<Date>,
    pub operation_id: String,
    /// The operation kind as named by the channel. The channel dictionary
    /// decides what it becomes, and that dictionary lives in data.
    pub source_kind: String,
    pub symbol: Option<String>,
    /// The trade's executed quantity, from the contract's `trade.size`.
    pub quantity: Option<Quantity>,
    /// The money change in rubles (`change` in the contract): the
    /// non-trade rows' money.
    pub payment: Option<ChannelMoney>,
    /// The money change in the instrument's own currency (`change_original`
    /// in the contract): the trade's gross, as Finam states it.
    pub change_original: Option<ChannelMoney>,
    pub price: Option<Dec>,
    pub accrued_interest: Option<Dec>,
    /// The currency a trade states for its price and quantity. A transaction
    /// row carries its money whole and leaves this absent; a `/trades` row
    /// states no money at all, so the currency is what the adapter needs to
    /// turn its price into one.
    pub currency: Option<CurrencyCode>,
    /// The transaction's own grouping, verbatim, when the wire printed one.
    ///
    /// Deliberately NOT defaulted to `category`: the category is the
    /// operation's word, and a consumer that files the two into one slot
    /// makes a rule written on the grouping fire on rows it never described.
    pub transaction_category: Option<String>,
    pub transaction_name: Option<String>,
    pub deduplication_key: String,
    pub parser_version: ParserVersion,
    pub raw: Value,
    pub rejection: Option<ParseError>,
}

impl ChannelOperation {
    #[must_use]
    pub fn quantity_as_decimal(&self) -> Option<String> {
        self.quantity.map(|quantity| quantity.0.inner().to_string())
    }
}

/// Parse a transactions answer without network access. The published
/// response is a bare repeated list: completeness is the fetching client's
/// proof, not a field this body could name.
pub fn parse_operations(body: &str) -> Result<Vec<ChannelOperation>, ParseError> {
    let response: RawTransactionsResponse = parse_json(body)?;
    let transactions = response.transactions.ok_or(ParseError::MissingField {
        field: "transactions",
    })?;
    Ok(transactions
        .into_iter()
        .map(
            |raw| match serde_json::from_value::<RawTransaction>(raw.clone()) {
                Ok(item) => parse_operation(item, raw),
                Err(error) => rejected_operation(raw, ParseError::Json(error.to_string())),
            },
        )
        .collect())
}

/// A portfolio answer: the claims read from it, the position rows kept for
/// the symbol resolution, and the rows that could not become either.
///
/// `refused` carries each unfit row with its reason and its original JSON,
/// exactly as [`parse_operations`] carries a rejected transaction: the
/// readable rows still become claims, and the unfit rows reach the owner
/// instead of stopping the sync (iaam-vg8te.1.2).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedPortfolio {
    pub claims: Vec<ControlClaim>,
    /// Every position row this parser could read whole. The resolution to
    /// an iaam instrument runs through Finam's own asset description and
    /// the instrument directory, which is the sync adapter's work; the
    /// parser keeps the row's parts together so nothing is read twice and
    /// nothing is guessed into an instrument here.
    pub unresolved: Vec<UnresolvedPosition>,
    pub refused: Vec<RefusedPosition>,
}

/// One position row the parser could read whole, kept for the symbol
/// resolution: the symbol as the channel printed it, the quantity beside
/// it, and the row's original JSON for the refusal the sync writes when
/// the resolution fails.
#[derive(Debug, Clone, PartialEq)]
pub struct UnresolvedPosition {
    pub raw: Value,
    pub symbol: String,
    pub quantity: Quantity,
}

/// One portfolio row the channel reported that could not become a claim.
#[derive(Debug, Clone, PartialEq)]
pub struct RefusedPosition {
    /// The row as the channel printed it, kept beside the reason so the
    /// owner can read what was set aside.
    pub raw: Value,
    pub reason: ParseError,
}

/// Parse account cash and position rows.
///
/// A cash entry that cannot be read refuses the whole answer: cash is the
/// snapshot's money dimension, and a half-read list of currencies is no
/// answer to assert. A position row that cannot be read whole is set aside
/// instead — with its reason and its original JSON — because one
/// instrument's unreadable row withholds an opinion about that instrument,
/// not about the rest of the holdings (`iaam-vg8te.1.2`). A row that reads
/// whole travels in `unresolved` with its parts: the resolution of its
/// symbol to an iaam instrument runs through Finam's own asset
/// description, and never through a guess this parser would make.
pub fn parse_portfolio(body: &str) -> Result<ParsedPortfolio, ParseError> {
    let response: RawPortfolioResponse = parse_json(body)?;
    let mut claims = Vec::new();
    for cash in response.cash.unwrap_or_default() {
        let money = parse_money(&cash, "cash")?;
        claims.push(ControlClaim::CashBalance {
            currency: money.currency,
            amount: money.amount,
            at: BalancePoint::Closing,
        });
    }

    let mut unresolved = Vec::new();
    let mut refused = Vec::new();
    for raw in response.positions.unwrap_or_default() {
        let position = match serde_json::from_value::<RawPortfolioPosition>(raw.clone()) {
            Ok(position) => position,
            Err(error) => {
                refused.push(RefusedPosition {
                    raw,
                    reason: ParseError::Json(error.to_string()),
                });
                continue;
            }
        };
        let read = read_position(&position);
        match read {
            Ok((symbol, quantity)) => unresolved.push(UnresolvedPosition {
                raw,
                symbol,
                quantity,
            }),
            Err(reason) => refused.push(RefusedPosition { raw, reason }),
        }
    }
    Ok(ParsedPortfolio {
        claims,
        unresolved,
        refused,
    })
}

/// The parts of one position row this parser reads: the symbol as the
/// channel printed it and the quantity beside it. A row missing either is
/// refused with the field named, never defaulted.
fn read_position(position: &RawPortfolioPosition) -> Result<(String, Quantity), ParseError> {
    let symbol = position
        .symbol
        .as_deref()
        .ok_or(ParseError::MissingField { field: "symbol" })?;
    let quantity = position
        .quantity
        .as_ref()
        .ok_or(ParseError::MissingField { field: "quantity" })
        .and_then(|value| parse_quantity(value, "quantity"))?;
    Ok((symbol.to_owned(), quantity))
}

/// The part of Finam's asset description (`GET /v1/assets/{symbol}`) this
/// channel reads: the ISIN the asset names, when it names one. An answer
/// without an ISIN — the field absent, empty or blank — is a valid answer
/// and reads as `None`: the standing refusal case one layer up, not a
/// malformed answer. An answer that is not JSON at all is a parse error.
pub fn parse_asset(body: &str) -> Result<Option<String>, ParseError> {
    let value: Value = parse_json(body)?;
    Ok(nonempty(
        value
            .get("isin")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    ))
}

/// Parse Finam's full asset reference data without inventing absent metadata.
pub fn parse_asset_description(
    body: &str,
) -> Result<crate::BrokerInstrumentDescription, ParseError> {
    use iaam_core::instrument::InstrumentKind;
    let asset: Value = parse_json(body)?;
    let required = |field: &'static str| -> Result<String, ParseError> {
        asset
            .get(field)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .ok_or(ParseError::MissingField { field })
    };
    let optional = |field: &str| {
        asset
            .get(field)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
    };
    let kind = match optional("type")
        .as_deref()
        .map(str::to_ascii_uppercase)
        .as_deref()
    {
        Some("STOCK" | "SHARE" | "EQUITIES") => Some(InstrumentKind::Share),
        Some("BOND" | "BONDS") => Some(InstrumentKind::Bond),
        Some("ETF") => Some(InstrumentKind::Etf),
        Some("FUNDS") => Some(InstrumentKind::MutualFund),
        Some("CURRENCY" | "CURRENCIES") => Some(InstrumentKind::Currency),
        _ => None,
    };
    let lot = asset
        .get("lot_size")
        .map(|value| {
            asset_decimal(value, "lot_size")
                .ok()
                .and_then(|value| value.inner().normalize().to_string().parse::<u32>().ok())
                .filter(|n| *n > 0)
                .ok_or_else(|| ParseError::InvalidField {
                    field: "lot_size",
                    value: value.to_string(),
                })
        })
        .transpose()?;
    // The catalogue has no price-step field. Read the source decimal without
    // confusing its precision with the separate `decimals` field.
    if let Some(step) = asset.get("min_step") {
        asset_decimal(step, "min_step")?;
    }
    let price_decimals = asset
        .get("decimals")
        .map(|value| {
            value
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| ParseError::InvalidField {
                    field: "decimals",
                    value: value.to_string(),
                })
        })
        .transpose()?;
    Ok(crate::BrokerInstrumentDescription {
        isin: optional("isin"),
        ticker: required("ticker")?,
        name: required("name")?,
        kind,
        currency: parse_currency(&required("quote_currency")?)?,
        mic: optional("mic"),
        board: optional("board"),
        lot,
        price_decimals,
        blocked_tca_flag: false,
    })
}

fn asset_decimal(value: &Value, field: &'static str) -> Result<Dec, ParseError> {
    let text = value
        .as_str()
        .or_else(|| value.get("value").and_then(Value::as_str));
    text.and_then(|text| serde_json::from_value(Value::String(text.to_owned())).ok())
        .ok_or_else(|| ParseError::InvalidField {
            field,
            value: value.to_string(),
        })
}

fn parse_operation(item: RawTransaction, raw: Value) -> ChannelOperation {
    let mut rejection = None;
    let operation_id = required_or_reject(item.id, "id", &mut rejection);
    let timestamp = date_or_reject(item.timestamp, "timestamp", &mut rejection);
    let category = required_or_reject(item.category, "category", &mut rejection);
    let payment = keep_or_reject(
        item.change
            .as_ref()
            .map(|value| parse_money(value, "change"))
            .transpose(),
        &mut rejection,
    );
    let quantity = keep_or_reject(
        item.trade
            .as_ref()
            .and_then(|trade| trade.size.as_ref())
            .map(|value| parse_quantity(value, "trade.size"))
            .transpose(),
        &mut rejection,
    );
    let price = keep_or_reject(
        item.trade
            .as_ref()
            .and_then(|trade| trade.price.as_ref())
            .map(|value| parse_decimal(value, "trade.price"))
            .transpose(),
        &mut rejection,
    );
    let change_original = keep_or_reject(
        item.change_original
            .as_ref()
            .map(|value| parse_money(value, "change_original"))
            .transpose(),
        &mut rejection,
    );
    let accrued_interest = keep_or_reject(
        item.trade
            .as_ref()
            .and_then(|trade| trade.accrued_interest.as_ref())
            .map(|value| parse_decimal(value, "trade.accrued_interest"))
            .transpose(),
        &mut rejection,
    );
    ChannelOperation {
        date: timestamp,
        operation_id: operation_id.clone(),
        // Upper-casing and trimming belong to THIS channel, not the
        // dictionary: Finam writes the kind inconsistently, and a dictionary
        // that had to know about case would become code.
        source_kind: category.trim().to_ascii_uppercase(),
        symbol: nonempty(item.symbol),
        quantity,
        payment,
        change_original,
        price,
        accrued_interest,
        currency: None,
        transaction_category: nonempty(item.transaction_category),
        transaction_name: nonempty(item.transaction_name),
        deduplication_key: operation_id.clone(),
        parser_version: ParserVersion(FINAM_PARSER_VERSION.to_owned()),
        raw,
        rejection,
    }
}

fn rejected_operation(raw: Value, reason: ParseError) -> ChannelOperation {
    ChannelOperation {
        date: None,
        operation_id: String::new(),
        source_kind: String::new(),
        symbol: None,
        quantity: None,
        payment: None,
        change_original: None,
        price: None,
        accrued_interest: None,
        currency: None,
        transaction_category: None,
        transaction_name: None,
        deduplication_key: String::new(),
        parser_version: ParserVersion(FINAM_PARSER_VERSION.to_owned()),
        raw,
        rejection: Some(reason),
    }
}

fn parse_money(value: &RawMoneyValue, field: &'static str) -> Result<ChannelMoney, ParseError> {
    let units = value
        .units
        .as_deref()
        .ok_or(ParseError::MissingField { field: "units" })?
        .parse::<i128>()
        .map_err(|_| ParseError::InvalidField {
            field: "units",
            value: value.units.clone().unwrap_or_default(),
        })?;
    let currency = parse_currency(value.currency_code.as_deref().ok_or(
        ParseError::MissingField {
            field: "currency_code",
        },
    )?)?;
    if !(-999_999_999..=999_999_999).contains(&value.nanos) {
        return Err(ParseError::InvalidField {
            field: "nanos",
            value: value.nanos.to_string(),
        });
    }
    let divisor = 10_i128
        .checked_pow(9 - currency.minor_units())
        .ok_or(ParseError::NumericOverflow { field })?;
    if i128::from(value.nanos) % divisor != 0 {
        return Err(ParseError::NonRepresentableFraction { field, currency });
    }
    let scale = 10_i128
        .checked_pow(currency.minor_units())
        .ok_or(ParseError::NumericOverflow { field })?;
    let amount = units
        .checked_mul(scale)
        .and_then(|whole| whole.checked_add(i128::from(value.nanos) / divisor))
        .and_then(|amount| i64::try_from(amount).ok())
        .ok_or(ParseError::NumericOverflow { field })?;
    Ok(ChannelMoney {
        amount: PostedMinor::new(amount),
        currency,
    })
}

fn parse_quantity(value: &RawQuotation, field: &'static str) -> Result<Quantity, ParseError> {
    Ok(Quantity(parse_decimal(value, field)?))
}

fn parse_decimal(value: &RawQuotation, field: &'static str) -> Result<Dec, ParseError> {
    let text = value
        .value
        .as_deref()
        .ok_or(ParseError::MissingField { field })?;
    serde_json::from_value(Value::String(text.to_owned())).map_err(|_| ParseError::InvalidField {
        field,
        value: text.to_owned(),
    })
}

fn parse_currency(value: &str) -> Result<CurrencyCode, ParseError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "rub" | "rur" => Ok(CurrencyCode::Rub),
        "usd" => Ok(CurrencyCode::Usd),
        "eur" => Ok(CurrencyCode::Eur),
        "cny" => Ok(CurrencyCode::Cny),
        "xau" => Ok(CurrencyCode::Xau),
        _ => Err(ParseError::UnsupportedCurrency {
            value: value.to_owned(),
        }),
    }
}

fn date_or_reject(
    value: Option<String>,
    field: &'static str,
    rejection: &mut Option<ParseError>,
) -> Option<Date> {
    keep_or_reject(
        value
            .as_deref()
            .map(|value| {
                OffsetDateTime::parse(value, &Rfc3339)
                    .map(|timestamp| timestamp.date())
                    .map_err(|_| ParseError::InvalidTimestamp { field })
            })
            .transpose(),
        rejection,
    )
}

fn required_or_reject(
    value: Option<String>,
    field: &'static str,
    rejection: &mut Option<ParseError>,
) -> String {
    keep_or_reject(
        value
            .filter(|value| !value.is_empty())
            .ok_or(ParseError::MissingField { field })
            .map(Some),
        rejection,
    )
    .unwrap_or_default()
}

fn keep_or_reject<T>(
    result: Result<Option<T>, ParseError>,
    rejection: &mut Option<ParseError>,
) -> Option<T> {
    match result {
        Ok(value) => value,
        Err(error) => {
            if rejection.is_none() {
                *rejection = Some(error);
            }
            None
        }
    }
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn parse_json<T: DeserializeOwned>(body: &str) -> Result<T, ParseError> {
    serde_json::from_str(body).map_err(|error| ParseError::Json(error.to_string()))
}

/// Parse a trades answer (`GET /v1/accounts/{id}/trades`).
///
/// A trade is not a transaction: it carries no category, no money change and
/// no commission, only `trade_id`, a side, a symbol, a size, a price, the
/// currency and the accrued interest. Every row becomes a [`ChannelOperation`]
/// with the side normalized to the channel's `BUY`/`SELL` words, so one row
/// of this endpoint and one row of a trade-carrying transaction page read the
/// same way. A row that cannot be read is refused with its reason and its
/// original JSON, exactly as a transaction row is.
pub fn parse_trades(body: &str) -> Result<Vec<ChannelOperation>, ParseError> {
    let response: RawTradesResponse = parse_json(body)?;
    let trades = response
        .trades
        .ok_or(ParseError::MissingField { field: "trades" })?;
    Ok(trades
        .into_iter()
        .map(
            |raw| match serde_json::from_value::<RawAccountTrade>(raw.clone()) {
                Ok(item) => parse_account_trade(item, raw),
                Err(error) => rejected_operation(raw, ParseError::Json(error.to_string())),
            },
        )
        .collect())
}

fn parse_account_trade(item: RawAccountTrade, raw: Value) -> ChannelOperation {
    let mut rejection = None;
    // Finam does not guarantee `trade_id` on every execution: the live
    // capture found rows where only `account_id`, `timestamp`, `symbol`,
    // `side`, `size`, `price`, `accrued_interest` and `currency` are present
    // (ALX-2965 acceptance, iaam-8bgnx). Such a row is not refused here: the
    // identity it gets is a deterministic fallback the adapter derives from
    // the same stable fields, so a missing broker id loses no fact.
    let operation_id = nonempty(item.trade_id).unwrap_or_default();
    let timestamp = date_or_reject(item.timestamp, "timestamp", &mut rejection);
    let source_kind = side_or_reject(item.side, &mut rejection);
    let quantity = keep_or_reject(
        item.size
            .as_ref()
            .map(|value| parse_quantity(value, "size"))
            .transpose(),
        &mut rejection,
    );
    let price = keep_or_reject(
        item.price
            .as_ref()
            .map(|value| parse_decimal(value, "price"))
            .transpose(),
        &mut rejection,
    );
    let accrued_interest = keep_or_reject(
        item.accrued_interest
            .as_ref()
            .map(|value| parse_decimal(value, "accrued_interest"))
            .transpose(),
        &mut rejection,
    );
    let currency = keep_or_reject(
        item.currency.as_deref().map(parse_currency).transpose(),
        &mut rejection,
    );
    ChannelOperation {
        date: timestamp,
        operation_id: operation_id.clone(),
        source_kind: source_kind.unwrap_or_default(),
        symbol: nonempty(item.symbol),
        quantity,
        payment: None,
        change_original: None,
        price,
        accrued_interest,
        currency,
        transaction_category: None,
        transaction_name: None,
        deduplication_key: operation_id,
        parser_version: ParserVersion(FINAM_PARSER_VERSION.to_owned()),
        raw,
        rejection,
    }
}

/// Finam publishes the side as an enum name and some clients as its number
/// (`SIDE_BUY = 1`, `SIDE_SELL = 2`). A value neither spelling names is a
/// refusal, never a guessed direction.
fn side_or_reject(value: Option<Value>, rejection: &mut Option<ParseError>) -> Option<String> {
    let bare = value.clone().unwrap_or(Value::Null);
    let side = match &bare {
        Value::String(text) => match text.trim().to_ascii_uppercase().as_str() {
            "SIDE_BUY" | "BUY" => Some("BUY"),
            "SIDE_SELL" | "SELL" => Some("SELL"),
            _ => None,
        },
        Value::Number(number) => match number.as_i64() {
            Some(1) => Some("BUY"),
            Some(2) => Some("SELL"),
            _ => None,
        },
        _ => None,
    };
    let side = side.map(str::to_owned);
    if side.is_none() && rejection.is_none() {
        *rejection = Some(match &bare {
            Value::Null => ParseError::MissingField { field: "side" },
            other => ParseError::InvalidField {
                field: "side",
                value: other.to_string(),
            },
        });
    }
    side
}

/// The published response is a bare repeated list: the request carries a
/// limit, and no continuation field exists to read.
#[derive(Debug, Deserialize)]
struct RawTradesResponse {
    trades: Option<Vec<Value>>,
}

#[derive(Debug, Deserialize)]
struct RawAccountTrade {
    #[serde(rename = "tradeId", alias = "trade_id")]
    trade_id: Option<String>,
    #[serde(alias = "date")]
    timestamp: Option<String>,
    symbol: Option<String>,
    side: Option<Value>,
    size: Option<RawQuotation>,
    price: Option<RawQuotation>,
    #[serde(rename = "accruedInterest", alias = "accrued_interest")]
    accrued_interest: Option<RawQuotation>,
    currency: Option<String>,
}

/// The published response is a bare repeated list: the request carries a
/// limit, and no continuation field exists to read.
#[derive(Debug, Deserialize)]
struct RawTransactionsResponse {
    transactions: Option<Vec<Value>>,
}

#[derive(Debug, Deserialize)]
struct RawTransaction {
    #[serde(alias = "transactionId")]
    id: Option<String>,
    category: Option<String>,
    #[serde(alias = "date")]
    timestamp: Option<String>,
    symbol: Option<String>,
    change: Option<RawMoneyValue>,
    /// The money change in the instrument's own currency; `change` folds
    /// every instrument into rubles.
    #[serde(rename = "changeOriginal", alias = "change_original")]
    change_original: Option<RawMoneyValue>,
    trade: Option<RawTrade>,
    #[serde(alias = "transactionCategory")]
    transaction_category: Option<String>,
    #[serde(alias = "transactionName")]
    transaction_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawTrade {
    /// The executed quantity, in pieces (the contract's `Trade.size`).
    size: Option<RawQuotation>,
    price: Option<RawQuotation>,
    #[serde(alias = "accruedInterest")]
    accrued_interest: Option<RawQuotation>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawPortfolioResponse {
    // No longer read (iaam-40zv): a position no longer keys on custody, and
    // this channel's account handle is not a place of custody at all. Kept
    // on the wire struct rather than dropped, since it deserializes real
    // response data another change may still need.
    #[serde(rename = "accountId", alias = "account_id")]
    #[allow(dead_code)]
    account_id: Option<String>,
    cash: Option<Vec<RawMoneyValue>>,
    positions: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawPortfolioPosition {
    symbol: Option<String>,
    quantity: Option<RawQuotation>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawMoneyValue {
    #[serde(rename = "currencyCode", alias = "currency_code", alias = "currency")]
    currency_code: Option<String>,
    units: Option<String>,
    #[serde(default, alias = "nano")]
    nanos: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct RawQuotation {
    value: Option<String>,
}

/// Metadata published by AccountsService.GetAccount; absent fields stay absent.
pub fn parse_account_description(
    account_id: &str,
    body: &str,
) -> Result<crate::BrokerAccountDescription, serde_json::Error> {
    let value: serde_json::Map<String, Value> = serde_json::from_str(body)?;
    Ok(crate::BrokerAccountDescription {
        broker_account: account_id.to_owned(),
        account_type: value.get("type").and_then(Value::as_str).map(str::to_owned),
        status: value
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned),
        opened: value
            .get("open_account_date")
            .and_then(Value::as_str)
            .map(str::to_owned),
        ..Default::default()
    })
}
