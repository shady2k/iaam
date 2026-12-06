//! One-off contract inspection. The only data leaving this module is a
//! report built from fixed labels or a diagnostic error without a source chain.

mod basis;
mod history;
mod portfolio;

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;

use iaam_broker::credentials::{BrokerToken, SealedToken, open};
use iaam_broker::environment::Environment;
use iaam_broker::finam::{FinamClient, FinamError};
use iaam_http::{BrokerEgress, Gateway, RequestAllowance};
use iaam_store::{SqliteStore, broker_access::SoleOwner, documents::BrokerCode};
use serde_json::{Map, Value, json};
use time::{Date, format_description::well_known::Iso8601};
use tracing::instrument::WithSubscriber;

use crate::{Places, read_broker_key};

#[derive(Debug, clap::Args)]
pub(super) struct Args {
    /// Path to a consistent SQLite backup of the instance.
    #[arg(long)]
    database_copy: PathBuf,
    /// First UTC date of the history sample (YYYY-MM-DD, inclusive).
    #[arg(long)]
    from: String,
    /// Last UTC date of the history sample (YYYY-MM-DD, inclusive).
    #[arg(long)]
    to: String,
}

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
    #[error("the copy must contain one owner with an active Finam production credential")]
    Access,
    #[error("could not read the broker key or decrypt the Finam credential")]
    Key,
    #[error("Finam egress is disabled or its switch is invalid")]
    Egress,
    #[error("could not open the instance's outbound gateway")]
    Gateway,
    #[error(
        "the Finam endpoint is locked; stop iaam serve or the process holding finam.owner before retrying the diagnostic"
    )]
    EndpointOwned,
    #[error("could not disable process logging for the Finam diagnostic")]
    Logging,
    #[error("could not read Finam {0}")]
    Read(&'static str),
    #[error("Finam returned no accounts for the credential")]
    NoAccounts,
    #[error("Finam history reached a request limit, narrow the date range")]
    PartialHistory,
    #[error("Finam {0} response has an unsupported shape")]
    Shape(&'static str),
}

/// Set the CLI's process-wide default before any broker work, including
/// tasks spawned by the gateway. Refuse if logging was already installed.
pub(super) fn quiet_process() -> Result<(), DiagnosticError> {
    tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default())
        .map_err(|_| DiagnosticError::Logging)
}

pub(super) async fn run(
    args: Args,
    get: &impl Fn(&str) -> Option<OsString>,
) -> Result<Value, DiagnosticError> {
    let parse = |text: &str| Date::parse(text, &Iso8601::DATE).map_err(|_| DiagnosticError::Range);
    let from = parse(&args.from)?;
    let to = parse(&args.to)?;
    if !(0..14).contains(&(to - from).whole_days()) || to.next_day().is_none() {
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
    let key_place = places.broker_key.map_err(|_| DiagnosticError::Places)?;
    let key = read_broker_key(&key_place.path).map_err(|_| DiagnosticError::Key)?;
    let token = credentials(&store, &key)?;
    drop(store);
    let gateway = Gateway::production_uncached(egress, &places.database.path)
        .map_err(|_| DiagnosticError::Gateway)?;
    collect(&FinamClient::new(token, Arc::new(gateway)), from, to).await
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
    let broker = BrokerCode::parse("finam").expect("fixed broker code");
    let access = store
        .find_broker_access(owner, &broker, Environment::Prod.code())
        .map_err(|_| DiagnosticError::Database)?
        .ok_or(DiagnosticError::Access)?;
    open(key, &SealedToken::of(access.nonce, access.ciphertext)).map_err(|_| DiagnosticError::Key)
}

async fn collect(client: &FinamClient, from: Date, to: Date) -> Result<Value, DiagnosticError> {
    // Mute tracing in this future even when called under a scoped subscriber.
    // Gateway tasks spawned by Tokio use the CLI's quiet process default.
    collect_with_gateway(client, from, to)
        .with_subscriber(tracing::subscriber::NoSubscriber::default())
        .await
}

async fn collect_with_gateway(
    client: &FinamClient,
    from: Date,
    to: Date,
) -> Result<Value, DiagnosticError> {
    let allowance = RequestAllowance::new(32);
    let mut accounts = client
        .get_account_ids(&allowance)
        .await
        .map_err(|error| request_error("account list", error))?;
    accounts.sort_unstable();
    accounts.dedup();
    if accounts.is_empty() {
        return Err(DiagnosticError::NoAccounts);
    }
    let mut reports = Vec::new();
    for account in accounts {
        let (portfolio, _) = client
            .get_portfolio(&account, &allowance)
            .await
            .map_err(|error| request_error("portfolio", error))?;
        let transactions = client
            .get_transactions(&account, from, to, &allowance)
            .await
            .map_err(|error| request_error("transactions", error))?;
        let trades = client
            .get_trades(&account, from, to, &allowance)
            .await
            .map_err(|error| request_error("trades", error))?;
        let portfolio = decode(&portfolio, "portfolio")?;
        let transactions = decode(&transactions, "transactions")?;
        let trades = decode(&trades, "trades")?;
        reports.push(json!({
            "portfolio": portfolio::summarize(&portfolio)?,
            "history": history::summarize(&transactions, &trades)?,
            "basis": basis::summarize(&portfolio, &transactions, &trades)?,
        }));
    }
    // The order depends only on the summaries, never on account identifiers.
    reports.sort_by_cached_key(Value::to_string);
    Ok(json!({ "accounts": reports }))
}

fn request_error(endpoint: &'static str, error: FinamError) -> DiagnosticError {
    match error {
        FinamError::EndpointOwned { .. } => DiagnosticError::EndpointOwned,
        FinamError::PartialResponse
        | FinamError::PartialTradesResponse
        | FinamError::RequestCeiling { .. } => DiagnosticError::PartialHistory,
        FinamError::MalformedResponse => DiagnosticError::Shape(endpoint),
        _ => DiagnosticError::Read(endpoint),
    }
}

fn decode(body: &str, endpoint: &'static str) -> Result<Value, DiagnosticError> {
    serde_json::from_str(body).map_err(|_| DiagnosticError::Shape(endpoint))
}

type Row = Map<String, Value>;

fn rows<'a>(body: &'a Value, key: &'static str) -> Result<Vec<&'a Row>, DiagnosticError> {
    let list = body
        .get(key)
        .and_then(Value::as_array)
        .ok_or(DiagnosticError::Shape(key))?;
    list.iter()
        .map(|item| item.as_object().ok_or(DiagnosticError::Shape(key)))
        .collect()
}

/// A decimal in whichever published wrapper it arrives: a bare string, a
/// number, a protobuf `Decimal` object with `value`, or a protobuf `Money`
/// object with `units` and `nanos`. Both parts of the money are read: a
/// commission below one unit of its currency lives entirely in `nanos`, and
/// dropping it would make the commission reading wrong rather than absent.
fn decimal(value: &Value) -> Option<iaam_core::numeric::decimal::Dec> {
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Object(object) => {
            if let Some(inner) = object.get("value") {
                match inner {
                    Value::String(text) => text.clone(),
                    Value::Number(number) => number.to_string(),
                    _ => return None,
                }
            } else {
                return money_units_and_nanos(object);
            }
        }
        _ => return None,
    };
    serde_json::from_value(Value::String(text)).ok()
}

/// A `Money` object as one decimal: `units` in whole currency units and
/// `nanos` as billionths of one. The multiplication stays in integer space so
/// no rounding creeps in before the sign is known.
fn money_units_and_nanos(
    object: &serde_json::Map<String, Value>,
) -> Option<iaam_core::numeric::decimal::Dec> {
    let units = match object.get("units")? {
        Value::String(text) => text.parse::<i128>().ok()?,
        Value::Number(number) => i128::from(number.as_i64()?),
        _ => return None,
    };
    let nanos = match object.get("nanos") {
        Some(value) => value.as_i64()?,
        None => 0,
    };
    let scaled = units
        .checked_mul(1_000_000_000)?
        .checked_add(i128::from(nanos))?;
    let sign = if scaled < 0 { "-" } else { "" };
    let magnitude = scaled.unsigned_abs();
    let text = format!(
        "{sign}{}.{:09}",
        magnitude / 1_000_000_000,
        magnitude % 1_000_000_000
    );
    serde_json::from_value(Value::String(text)).ok()
}

/// Read either protobuf JSON spelling from one fixed field name.
fn field<'a>(row: &'a Row, key: &str) -> Option<&'a Value> {
    row.get(key).or_else(|| {
        let mut words = key.split('_');
        let first = words.next()?;
        let mut camel = first.to_owned();
        for word in words {
            let mut chars = word.chars();
            camel.push(chars.next()?.to_ascii_uppercase());
            camel.extend(chars);
        }
        row.get(&camel)
    })
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::time::Instant;

    use iaam_broker::credentials::{Key, seal};
    use iaam_core::ids::OwnerId;
    use iaam_http::{GatewayError, HttpMethod, HttpRequest, HttpResponse, Outbound};
    use iaam_store::tokens::{TokenRecord, TokenScope};
    use time::macros::date;

    use super::*;

    const ACCOUNT: &str = "private-account";
    const JWT: &str = "private.session.secret";
    const TOKEN: &str = "private-broker-token";
    const SYMBOL: &str = "PRIVATE-INSTRUMENT";
    const UNKNOWN: &str = "private-unknown-field-or-name";

    enum Broker {
        Sample,
        Malformed,
        EndpointOwned,
    }

    impl Outbound for Broker {
        fn send<'a>(
            &'a self,
            request: &'a HttpRequest,
            _deadline: Option<Instant>,
        ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, GatewayError>> + Send + 'a>> {
            Box::pin(async move {
                if matches!(self, Self::EndpointOwned) {
                    assert_eq!(request.path(), "/v1/sessions");
                    return Err(GatewayError::BrokerEndpointOwned {
                        destination: iaam_http::Destination::FinamApi,
                        endpoint: UNKNOWN,
                    });
                }
                let (status, body) = match request.path() {
                    "/v1/sessions" => {
                        assert_eq!(request.method(), HttpMethod::Post);
                        (200, json!({"token": JWT}))
                    }
                    "/v1/sessions/details" => {
                        assert_eq!(request.method(), HttpMethod::Post);
                        (200, json!({"account_ids": [ACCOUNT]}))
                    }
                    "/v1/accounts/private-account" => {
                        assert_eq!(request.method(), HttpMethod::Get);
                        assert!(!request.logged_url().contains(ACCOUNT));
                        (
                            200,
                            json!({
                                "equity": {"value": "2761.90"},
                                "portfolio_mc": {"available_cash": {"value": "6.5"}},
                                "positions": [
                                    {"symbol": format!("{SYMBOL}@MISX"), "quantity": {"value":"251.4"}, "current_price":{"value":"10"}, "current_price_currency":"RUB", "flags":[UNKNOWN]},
                                    {"symbol": format!("{SYMBOL}@RUSX"), "quantity": {"value":"251.40"}, "currentPrice":{"value":"10.0"}, "currentPriceCurrency":"RUB", "flags":[UNKNOWN]},
                                    {"symbol":"invented-other-instrument", "quantity":{"value":"120.7"}, "current_price":{"value":"2"}, "current_price_currency":"RUB"},
                                ]
                            }),
                        )
                    }
                    "/v1/accounts/private-account/transactions" => {
                        check_history_request(request);
                        (
                            200,
                            json!({"transactions": [
                                {"category":"BUY","transactionCategory":"BUY","transactionName":"Покупка","change":{"units":"10941"},"timestamp":"2026-01-04T14:05:37Z","trade":{"trade_id":"private-trade-id"}},
                            {"transactionCategory":7,"transactionName":UNKNOWN,"orderId":"private-order-id","timestamp":"2026-01-04T17:05:37+03:00","change":{"units":"9305"}},
                            ]}),
                        )
                    }
                    "/v1/accounts/private-account/trades" => {
                        check_history_request(request);
                        if matches!(self, Self::Malformed) {
                            tracing::warn!(
                                account = ACCOUNT,
                                broker_text = UNKNOWN,
                                "broker refusal"
                            );
                            (
                                200,
                                json!({"error": format!("{TOKEN} {JWT} {ACCOUNT} {SYMBOL} {UNKNOWN}")}),
                            )
                        } else {
                            (
                                200,
                                json!({"trades": [
                                    {"trade_id":"private-trade-id","order_id":"private-order-id","timestamp":"2026-01-04T14:05:37Z","commission":{"value":"9305"},"accrued_interest":{"value":"1995"},"amount":{"value":"9182"},(UNKNOWN):SYMBOL},
                                    {"trade_id":"private-second-id","order_id":"private-order-id","timestamp":"2026-01-04T14:08:09Z","commission":null},
                                ]}),
                            )
                        }
                    }
                    _ => panic!("unexpected Finam endpoint"),
                };
                Ok(HttpResponse {
                    status,
                    body: body.to_string().into_bytes(),
                    ..Default::default()
                })
            })
        }
    }

    fn check_history_request(request: &HttpRequest) {
        assert_eq!(request.method(), HttpMethod::Get);
        assert!(!request.logged_url().contains(ACCOUNT));
        let url = request.url();
        assert!(url.contains("interval.start_time=2026-01-04T00%3A00%3A00Z"));
        assert!(url.contains("interval.end_time=2026-01-06T00%3A00%3A00Z"));
        assert!(url.contains("limit=1000"));
    }

    fn client(broker: Broker) -> FinamClient {
        let key = Key::from_bytes([7; 32]);
        let token = open(&key, &seal(&key, TOKEN)).unwrap();
        FinamClient::new(token, Arc::new(broker))
    }

    /// A commission below one currency unit lives entirely in `nanos`, and the
    /// basis reading would be wrong, not merely absent, if it were dropped.
    #[test]
    fn a_money_object_reads_both_its_parts() {
        let parse = |text: &str| -> iaam_core::numeric::decimal::Dec {
            serde_json::from_value(Value::String(text.to_owned())).expect("decimal")
        };
        assert_eq!(
            decimal(&json!({"units": "0", "nanos": -50_000_000})),
            Some(parse("-0.05"))
        );
        assert_eq!(
            decimal(&json!({"units": "3", "nanos": 500_000_000})),
            Some(parse("3.5"))
        );
        assert_eq!(decimal(&json!({"value": "12.34"})), Some(parse("12.34")));
    }

    #[tokio::test]
    async fn invented_contract_produces_comparisons_without_any_private_values() {
        let report = collect(
            &client(Broker::Sample),
            date!(2026 - 01 - 04),
            date!(2026 - 01 - 05),
        )
        .await
        .unwrap();
        let account = &report["accounts"][0];
        let portfolio = &account["portfolio"];
        let pair = &portfolio["venue_pairs"][0];
        assert_eq!(pair["venues"], json!(["MISX", "RUSX"]));
        assert_eq!(pair["quantity_relation"], "equal");
        assert_eq!(pair["misx_quantity_zero"], false);
        assert_eq!(
            pair["matching_fields"],
            json!([
                "quantity",
                "current_price",
                "current_price_currency",
                "flags"
            ])
        );
        assert_eq!(
            portfolio["equity_check"],
            json!({
                "status": "compared", "single_misx_matches": true, "single_rusx_matches": true, "sum_matches": false
            })
        );
        let history = &account["history"];
        assert_eq!(
            history["transaction_categories"],
            json!(["BUY", "COMMISSION"])
        );
        assert_eq!(history["transaction_names"], json!(["unknown", "Покупка"]));
        assert_eq!(
            history["commission_linkage"]["order_id"]["multiplicity"],
            json!(["many_trades_to_one_transaction"])
        );
        assert_eq!(
            history["commission_linkage"]["timestamp"]["multiplicity"],
            json!(["one_to_one"])
        );
        assert_eq!(
            history["commission_linkage"]["utc_day"]["multiplicity"],
            json!(["many_trades_to_one_transaction"])
        );
        assert_eq!(
            history["trade_linkage"]["trade_id"]["multiplicity"],
            json!(["one_to_one"])
        );
        assert!(
            history["trade_shapes"]
                .to_string()
                .contains("accrued_interest")
        );
        assert!(history["trade_shapes"].to_string().contains("amount"));
        assert!(history["trade_shapes"].to_string().contains("commission"));
        let basis = &account["basis"];
        assert_eq!(
            basis["trade_vs_portfolio_magnitude"],
            "current_price_absent"
        );
        assert_eq!(basis["price_basis"], "ambiguous");
        assert_eq!(basis["accrued_interest_basis"], "ambiguous");
        let exported = report.to_string();
        for secret in [
            ACCOUNT,
            JWT,
            TOKEN,
            SYMBOL,
            UNKNOWN,
            "private-order-id",
            "private-trade-id",
            "251.4",
            "2761.90",
            "10941",
            "9305",
            "1995",
            "9182",
            "14:05:37",
        ] {
            assert!(!exported.contains(secret));
        }
    }

    #[tokio::test]
    async fn broker_errors_drop_source_data_and_collection_mutes_scoped_tracing() {
        let reject_logs = tracing_subscriber::fmt()
            .with_writer(|| -> std::io::Sink { panic!("the diagnostic emitted a log") })
            .finish();
        let error = collect(
            &client(Broker::Malformed),
            date!(2026 - 01 - 04),
            date!(2026 - 01 - 05),
        )
        .with_subscriber(reject_logs)
        .await
        .unwrap_err();
        assert_eq!(
            crate::format_error_chain(&error),
            "Finam trades response has an unsupported shape"
        );

        let error = request_error(
            "trades",
            FinamError::UnexpectedStatus {
                status: 422,
                body: format!("{ACCOUNT} {SYMBOL} {UNKNOWN}"),
            },
        );
        assert_eq!(
            crate::format_error_chain(&error),
            "could not read Finam trades"
        );
        assert_eq!(format!("{error:?}"), "Read(\"trades\")");
    }

    #[tokio::test]
    async fn an_owned_endpoint_names_the_lock_without_gateway_details() {
        let error = collect(
            &client(Broker::EndpointOwned),
            date!(2026 - 01 - 04),
            date!(2026 - 01 - 05),
        )
        .await
        .unwrap_err();
        assert_eq!(
            crate::format_error_chain(&error),
            "the Finam endpoint is locked; stop iaam serve or the process holding finam.owner before retrying the diagnostic"
        );
        assert_eq!(format!("{error:?}"), "EndpointOwned");
    }

    #[tokio::test]
    async fn credential_read_uses_the_snapshot_and_the_command_refuses_a_database_alias() {
        let folder =
            std::env::temp_dir().join(format!("iaam-finam-diagnostic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("fixture.sqlite");
        let alias = folder.join("alias.sqlite");
        let key = Key::from_bytes([7; 32]);
        let mut store = SqliteStore::open(&path).unwrap();
        store
            .insert_token(
                &TokenRecord {
                    id: uuid::Uuid::new_v4(),
                    owner: OwnerId::new_random(),
                    label: "Fixture owner".to_owned(),
                    scope: TokenScope::Owner,
                    revoked: false,
                },
                "fixture-token-hash",
            )
            .unwrap();
        crate::provision::store_credential_and_enable_egress(
            &mut store,
            &key,
            "finam",
            Environment::Prod,
            TOKEN,
            false,
        )
        .unwrap();
        drop(store);
        let store = SqliteStore::open_read_only(&path).unwrap();
        assert_eq!(credentials(&store, &key).unwrap().expose(), TOKEN);
        assert!(matches!(
            credentials(&store, &Key::from_bytes([8; 32])),
            Err(DiagnosticError::Key)
        ));
        drop(store);

        std::fs::hard_link(&path, &alias).unwrap();
        let result = run(
            Args {
                database_copy: alias,
                from: "2026-01-04".to_owned(),
                to: "2026-01-05".to_owned(),
            },
            &|name| match name {
                "IAAM_DATABASE" => Some(path.clone().into_os_string()),
                "IAAM_BROKER_KEY_FILE" => Some(folder.join("unused-key").into_os_string()),
                _ => None,
            },
        )
        .await;
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(matches!(result, Err(DiagnosticError::Copy)), "{result:?}");
    }
}
