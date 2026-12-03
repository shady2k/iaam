//! Anonymised T-Invest response samples captured from the sandbox.
//!
//! Expected values are written out manually from the samples, rather than
//! computed by the same code the tests exercise.

use std::error::Error;

use iaam_broker::tinkoff::{
    ParseError, TINKOFF_PARSER_VERSION, parse_operations as parse_operations_page, parse_portfolio,
    parse_portfolio_positions,
};
use iaam_core::event::provenance::ParserVersion;
use iaam_core::money::{CalcMoney, CurrencyCode, PostedMinor};
use iaam_core::numeric::decimal::Dec;
use iaam_core::reconciliation::claim::{BalancePoint, ControlClaim};

fn parse_operations(body: &str) -> Result<Vec<iaam_broker::tinkoff::ChannelOperation>, ParseError> {
    parse_operations_page(body).map(|page| page.operations)
}
use time::macros::time;

fn dec(text: &str) -> Dec {
    serde_json::from_value(serde_json::Value::String(text.to_owned())).expect("decimal")
}

#[test]
fn tax_rows_preserve_signed_payment_and_named_instrument() -> Result<(), Box<dyn Error>> {
    use iaam_broker::operation_kind::{ChannelOperationKind, OperationKindDictionary};
    use iaam_broker::tinkoff::dictionary_seed::TINKOFF_OPERATION_KINDS;

    let (dictionary, unreadable) =
        OperationKindDictionary::build(TINKOFF_OPERATION_KINDS.iter().copied());
    assert!(unreadable.is_empty());
    for (source_kind, units, nano, expected_minor, instrument) in [
        (
            "OPERATION_TYPE_DIVIDEND_TAX",
            "-11",
            -250_000_000,
            -1125,
            Some("00000000-0000-4000-8000-000000000071"),
        ),
        ("OPERATION_TYPE_TAX", "-8", 0, -800, None),
        (
            "OPERATION_TYPE_TAX_CORRECTION",
            "-3",
            -500_000_000,
            -350,
            None,
        ),
        (
            "OPERATION_TYPE_TAX_CORRECTION",
            "3",
            500_000_000,
            350,
            Some("00000000-0000-4000-8000-000000000072"),
        ),
    ] {
        let body = serde_json::json!({
            "hasNext": false,
            "items": [{
                "cursor": "invented-tax-cursor",
                "brokerAccountId": "invented-tax-account",
                "id": "invented-tax-row",
                "date": "2026-08-20T10:11:12Z",
                "type": source_kind,
                "state": "OPERATION_STATE_EXECUTED",
                "instrumentUid": instrument,
                "payment": {"units": units, "nano": nano, "currency": "rub"}
            }]
        });
        let operations = parse_operations(&body.to_string())?;
        let operation = &operations[0];
        assert_eq!(operation.rejection, None, "{source_kind}");
        assert_eq!(
            dictionary.kind_of(&operation.source_kind),
            ChannelOperationKind::Tax
        );
        assert_eq!(
            operation.payment.expect("payment").amount,
            PostedMinor::new(expected_minor)
        );
        assert_eq!(operation.instrument_uid.as_deref(), instrument);
        assert_eq!(
            operation.parser_version,
            ParserVersion(TINKOFF_PARSER_VERSION.to_owned())
        );
    }
    Ok(())
}

#[test]
fn tinkoff_commission_is_exact_and_does_not_reject_the_trade() -> Result<(), Box<dyn Error>> {
    let body = include_str!("../../../tests/fixtures/api/tinkoff-operations.json");
    let operations = parse_operations(body)?;
    assert_eq!(operations.len(), 4);

    let operation = operations
        .iter()
        .find(|operation| operation.operation_id == "06896b3e-038c-4970-85f2-fd5fc2dfb306")
        .ok_or("sample does not contain the SBER purchase")?;
    // Parsing no longer classifies: it preserves the source word unchanged,
    // while the channel dictionary decides what it becomes.
    assert_eq!(operation.source_kind, "OPERATION_TYPE_BUY");
    assert_eq!(
        operation.broker_account_id,
        "d87ca671-f5fd-4aa6-81f8-56aeaa2af6a4"
    );
    assert_eq!(
        operation.payment.as_ref().map(|money| money.amount),
        Some(PostedMinor::new(-27_013))
    );
    assert_eq!(
        operation.price,
        Some(CalcMoney::new(dec("270.13"), CurrencyCode::Rub))
    );
    assert_eq!(
        operation.commission,
        Some(CalcMoney::new(dec("-0.135065"), CurrencyCode::Rub))
    );
    assert_eq!(operation.source_time, Some(time!(09:13:11.088291)));
    assert_eq!(operation.quantity_as_decimal(), Some("1".to_owned()));
    assert_eq!(
        operation.parser_version,
        ParserVersion(TINKOFF_PARSER_VERSION.to_owned())
    );
    assert_eq!(
        operation.deduplication_key,
        "d87ca671-f5fd-4aa6-81f8-56aeaa2af6a4/06896b3e-038c-4970-85f2-fd5fc2dfb306"
    );
    assert_eq!(operation.rejection, None);

    let rejected = operations
        .iter()
        .find(|operation| operation.operation_id == "7aa1cf04-71c7-4b62-81c7-7f27ec4cfb8d")
        .ok_or("sample does not contain the fee")?;
    assert!(matches!(
        rejected.rejection.as_ref(),
        Some(ParseError::NonRepresentableFraction {
            field: "payment",
            currency: CurrencyCode::Rub,
        })
    ));
    assert_eq!(
        rejected.raw["payment"]["units"],
        serde_json::Value::String("0".to_owned())
    );
    Ok(())
}

#[test]
fn keeps_a_sub_minor_unit_price_exact_without_rejecting_the_order() -> Result<(), Box<dyn Error>> {
    let operations = parse_operations(
        r#"{
            "hasNext": false,
            "items": [{
                "cursor": "cursor-price",
                "brokerAccountId": "invented-account",
                "id": "invented-order",
                "date": "2026-08-20T10:11:12Z",
                "type": "OPERATION_TYPE_BUY",
                "state": "OPERATION_STATE_EXECUTED",
                "quantityDone": "2",
                "payment": {"units": "-197", "nano": -530000000, "currency": "rub"},
                "price": {"units": "98", "nano": 765000000, "currency": "rub"},
                "tradesInfo": {"trades": [{
                    "num": "invented-fill",
                    "date": "2026-08-20T10:11:12Z",
                    "quantity": "2",
                    "price": {"units": "98", "nano": 765000000, "currency": "rub"}
                }]}
            }]
        }"#,
    )?;
    let operation = &operations[0];
    assert_eq!(operation.rejection, None);
    assert_eq!(
        operation.price,
        Some(CalcMoney::new(dec("98.765"), CurrencyCode::Rub))
    );
    assert_eq!(
        operation.trades[0].price,
        operation.price.expect("order price")
    );
    let gross =
        iaam_core::money::gross_for_fill(operation.trades[0].price, operation.trades[0].quantity)?;
    assert_eq!(gross, CalcMoney::new(dec("197.53"), CurrencyCode::Rub));
    assert_eq!(gross.rounded_minor()?, PostedMinor::new(19_753));
    assert_eq!(
        operation.payment.expect("payment").amount,
        PostedMinor::new(-19_753)
    );
    Ok(())
}

#[test]
fn keeps_a_rejected_row_and_its_source() -> Result<(), Box<dyn Error>> {
    let operations = parse_operations(
        r#"{
            "hasNext": false,
            "items": [{
                "id": "op",
                "payment": "not-a-money-object"
            }]
        }"#,
    )?;
    assert_eq!(operations.len(), 1);
    assert!(matches!(
        operations[0].rejection.as_ref(),
        Some(ParseError::Json(_))
    ));
    assert_eq!(
        operations[0].raw["id"],
        serde_json::Value::String("op".to_owned())
    );
    Ok(())
}

#[test]
fn rejects_a_missing_date_without_dropping_the_row() -> Result<(), Box<dyn Error>> {
    let operations = parse_operations(
        r#"{
            "hasNext": false,
            "items": [{
                "id": "op",
                "brokerAccountId": "account",
                "cursor": "cursor",
                "type": "OPERATION_TYPE_INPUT",
                "state": "OPERATION_STATE_EXECUTED"
            }]
        }"#,
    )?;
    assert!(matches!(
        operations[0].rejection.as_ref(),
        Some(ParseError::MissingField { field: "date" })
    ));
    Ok(())
}

#[test]
fn refuses_a_partial_operations_page() {
    let result = parse_operations(r#"{"hasNext":true,"items":[]}"#);
    assert!(matches!(result, Err(ParseError::PartialResponse)));
}

#[test]
fn parses_portfolio_into_cash_and_position_claims() -> Result<(), Box<dyn Error>> {
    let mut portfolio: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/api/tinkoff-portfolio.json"
    ))?;
    // The adapter adds the currency after resolving the position with CurrencyBy.
    portfolio["positions"][0]["currency"] = serde_json::json!("rub");
    let parsed = parse_portfolio(&portfolio.to_string())?;

    assert!(parsed.refused.is_empty(), "{:?}", parsed.refused);
    assert_eq!(parsed.claims.len(), 2);
    assert!(parsed.claims.iter().any(|claim| matches!(
        claim,
        ControlClaim::CashBalance {
            currency: CurrencyCode::Rub,
            amount,
            at: BalancePoint::Closing,
        } if *amount == PostedMinor::new(19_972_973)
    )));
    assert!(parsed.claims.iter().any(|claim| matches!(
        claim,
        ControlClaim::PositionQuantity {
            quantity,
            at: BalancePoint::Closing,
            ..
        } if quantity.0.inner().to_string() == "1"
    )));
    assert_eq!(
        parsed
            .claims
            .iter()
            .filter(|claim| matches!(claim, ControlClaim::PositionQuantity { .. }))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn maps_each_currency_position_without_aggregate_totals() -> Result<(), Box<dyn Error>> {
    let parsed = parse_portfolio(
        r#"{
            "totalAmountCurrencies": {"currency": "usd", "units": "999", "nano": 0},
            "positions": [
                {
                    "instrumentType": "currency",
                    "currency": "rub",
                    "quantity": {"units": "199729", "nano": 730000000},
                    "currentPrice": {"currency": "rub", "units": "1", "nano": 0}
                },
                {
                    "instrumentType": "currency",
                    "currency": "usd",
                    "quantity": {"units": "10", "nano": 500000000},
                    "averagePositionPrice": {"currency": "usd", "units": "1", "nano": 0}
                }
            ]
        }"#,
    )?;

    assert!(parsed.refused.is_empty(), "{:?}", parsed.refused);
    assert_eq!(parsed.claims.len(), 2);
    assert!(parsed.claims.iter().any(|claim| matches!(
        claim,
        ControlClaim::CashBalance {
            currency: CurrencyCode::Rub,
            amount,
            ..
        } if *amount == PostedMinor::new(19_972_973)
    )));
    assert!(parsed.claims.iter().any(|claim| matches!(
        claim,
        ControlClaim::CashBalance {
            currency: CurrencyCode::Usd,
            amount,
            ..
        } if *amount == PostedMinor::new(1_050)
    )));
    assert!(
        !parsed
            .claims
            .iter()
            .any(|claim| matches!(claim, ControlClaim::PositionQuantity { .. }))
    );
    Ok(())
}

#[test]
fn refuses_money_that_cannot_be_represented_in_minor_units() -> Result<(), Box<dyn Error>> {
    #[derive(Clone, Default)]
    struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("capture lock")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    for level in [tracing::Level::DEBUG, tracing::Level::INFO] {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .without_time()
            .with_max_level(level)
            .finish();
        tracing::subscriber::with_default(subscriber, || -> Result<(), Box<dyn Error>> {
            tracing::callsite::rebuild_interest_cache();
            for (units, nano) in [("0001", 1), ("-1", -1)] {
                let source_payment = serde_json::json!({
                    "units": units, "nano": nano, "currency": "rub"
                });
                let body = serde_json::json!({
                    "hasNext": false,
                    "items": [{
                        "cursor": "c",
                        "brokerAccountId": "a",
                        "id": "op",
                        "date": "2026-08-20T10:11:12Z",
                        "type": "OPERATION_TYPE_BUY",
                        "state": "OPERATION_STATE_EXECUTED",
                        "instrumentType": "bond",
                        "instrumentKind": "INSTRUMENT_TYPE_BOND",
                        "ticker": "INVENTED-BOND",
                        "figi": "INVENTED-FIGI",
                        "instrumentUid": "01234567-89ab-cdef-0123-456789abcdef",
                        "positionUid": "fedcba98-7654-3210-fedc-ba9876543210",
                        "quantity": "0007",
                        "price": {"units": "0002", "nano": 123456789, "currency": "rub"},
                        "payment": source_payment
                    }]
                });
                let operations = parse_operations(&body.to_string())?;
                assert!(matches!(
                    operations[0].rejection.as_ref(),
                    Some(ParseError::NonRepresentableFraction {
                        field: "payment",
                        currency: CurrencyCode::Rub,
                    })
                ));
                assert_eq!(operations[0].payment, None);
                assert_eq!(operations[0].raw["payment"], source_payment);
                assert_eq!(operations[0].raw["quantity"], "0007");
                assert_eq!(operations[0].raw["price"], body["items"][0]["price"]);
                assert_eq!(operations[0].quantity_as_decimal().as_deref(), Some("7"));
                assert_eq!(
                    operations[0].price,
                    Some(CalcMoney::new(dec("2.123456789"), CurrencyCode::Rub))
                );
            }
            Ok(())
        })?;
        let text = String::from_utf8(capture.0.lock().expect("capture lock").clone())?;
        if level == tracing::Level::DEBUG {
            for expected in [
                "DEBUG",
                "subminor_payment_unrepresentable",
                "field=\"payment\"",
                "source_units=\"0001\"",
                "source_currency=\"rub\"",
                "source_nano=1",
                "source_units=\"-1\"",
                "source_nano=-1",
                "currency=\"RUB\"",
                "minor_units=2",
                "nano_per_minor=10000000",
                "remainder_nano=1",
                "remainder_nano=-1",
                "operation_id=\"op\"",
                "source_kind=\"OPERATION_TYPE_BUY\"",
                "source_instrument_type=\"bond\"",
                "source_instrument_kind=\"INSTRUMENT_TYPE_BOND\"",
                "source_ticker=\"INVENTED-BOND\"",
                "source_figi=\"INVENTED-FIGI\"",
                "source_instrument_uid=\"01234567-89ab-cdef-0123-456789abcdef\"",
                "source_position_uid=\"fedcba98-7654-3210-fedc-ba9876543210\"",
                "source_quantity=\"0007\"",
                "source_price_units=\"0002\"",
                "source_price_nano=123456789",
                "source_price_currency=\"rub\"",
            ] {
                assert!(text.contains(expected), "missing {expected}: {text}");
            }
        } else {
            assert!(
                text.is_empty(),
                "source figures must not appear at INFO: {text}"
            );
        }
    }
    Ok(())
}

/// One position row the channel printed with identifiers that are not UUIDs
/// is set aside with its reason instead of refusing the whole answer: the
/// readable row still becomes a claim, and the unfit row reaches the owner
/// with its reason and its original JSON (iaam-vg8te.1.2).
#[test]
fn a_position_without_uuid_identifiers_is_set_aside_and_the_rest_imports() {
    let parsed = parse_portfolio(
        r#"{
            "positions": [
                {
                    "quantity": {"units": "1", "nano": 0},
                    "positionUid": "not-a-uuid",
                    "instrumentUid": "also-not-a-uuid"
                },
                {
                    "quantity": {"units": "2", "nano": 0},
                    "positionUid": "f1a60ae6-3f1e-43c8-8d46-042df0fdc97a",
                    "instrumentUid": "1c004240-d18d-46e1-8ac1-2aa05ebfdb38"
                }
            ]
        }"#,
    )
    .expect("the answer parses: the unfit row is set aside, not fatal");

    assert_eq!(parsed.claims.len(), 1, "{:?}", parsed.claims);
    assert_eq!(parsed.refused.len(), 1, "{:?}", parsed.refused);
    assert!(matches!(
        &parsed.refused[0].reason,
        ParseError::InvalidIdentifier {
            field: "instrumentUid",
            ..
        }
    ));
    assert_eq!(
        parsed.refused[0].raw["instrumentUid"],
        serde_json::Value::String("also-not-a-uuid".to_owned())
    );
}

/// This is the defect `iaam-1u7b` exists to fix, using the report's own
/// example: ten held, of which four blocked. The old `RawPortfolioPosition`
/// had no field for `blocked` or `blockedLots`, so a response like this one
/// vanished at deserialisation and reached the caller as an unqualified
/// "ten". The body here is written from scratch, not sourced from any real
/// portfolio.
///
/// A reader of `ControlClaim::PositionQuantity` alone still cannot see the
/// encumbrance — that claim has no field for it, and widening it is a
/// different, in-flight change — but `parse_portfolio` used to be the
/// *only* way to read a T-Invest portfolio, which made the blocked quantity
/// unrecoverable once parsed. It no longer is: `parse_portfolio_positions`
/// is the boundary that keeps the broker's statement intact.
#[test]
fn a_blocked_quantity_reported_by_the_broker_is_not_discarded() -> Result<(), Box<dyn Error>> {
    let body = r#"{
        "positions": [{
            "instrumentType": "share",
            "quantity": {"units": "10", "nano": 0},
            "quantityLots": {"units": "10", "nano": 0},
            "blocked": true,
            "blockedLots": {"units": "4", "nano": 0},
            "positionUid": "f1a60ae6-3f1e-43c8-8d46-042df0fdc97a",
            "instrumentUid": "1c004240-d18d-46e1-8ac1-2aa05ebfdb38",
            "classCode": "TQBR"
        }]
    }"#;

    let parsed_positions = parse_portfolio_positions(body)?;
    assert!(
        parsed_positions.refused.is_empty(),
        "{:?}",
        parsed_positions.refused
    );
    let position = parsed_positions
        .positions
        .first()
        .ok_or("sample does not contain the position")?;

    assert_eq!(position.quantity.0.inner().to_string(), "10");
    assert_eq!(position.blocked, Some(true));
    assert_eq!(
        position
            .blocked_lots
            .as_ref()
            .map(|quantity| quantity.0.inner().to_string()),
        Some("4".to_owned())
    );
    assert_eq!(
        position
            .quantity_lots
            .as_ref()
            .map(|quantity| quantity.0.inner().to_string()),
        Some("10".to_owned())
    );
    assert_eq!(position.class_code.as_deref(), Some("TQBR"));
    assert_eq!(parsed_positions.positions.len(), 1);

    // `ControlClaim::PositionQuantity` still cannot express the
    // encumbrance today: this is not this task's gap to close (a
    // concurrent change to that claim is in flight), and the test makes
    // the boundary explicit rather than leaving it to be rediscovered. A
    // reader of the claim alone sees "ten held" with nothing to say four of
    // them are blocked.
    let parsed = parse_portfolio(body)?;
    let claim_quantity = parsed.claims.iter().find_map(|claim| match claim {
        ControlClaim::PositionQuantity { quantity, .. } => Some(quantity.0.inner().to_string()),
        _ => None,
    });
    assert_eq!(claim_quantity, Some("10".to_owned()));

    Ok(())
}

/// A row one of whose stated fields cannot be read is refused with that
/// reason, never dropped silently: the caller sees exactly which row and
/// which field the channel's answer lost (iaam-vg8te.1.2).
#[test]
fn refuses_an_unparsable_blocked_quantity_rather_than_dropping_it() {
    let parsed = parse_portfolio_positions(
        r#"{
            "positions": [{
                "instrumentType": "share",
                "quantity": {"units": "1", "nano": 0},
                "positionUid": "f1a60ae6-3f1e-43c8-8d46-042df0fdc97a",
                "instrumentUid": "1c004240-d18d-46e1-8ac1-2aa05ebfdb38",
                "blocked": true,
                "blockedLots": {"nano": 0}
            }]
        }"#,
    )
    .expect("the answer parses: the unfit row is refused, not fatal");

    assert!(parsed.positions.is_empty(), "{:?}", parsed.positions);
    assert_eq!(parsed.refused.len(), 1, "{:?}", parsed.refused);
    assert!(matches!(
        &parsed.refused[0].reason,
        ParseError::MissingField {
            field: "blockedLots",
        }
    ));
}

/// `virtualPositions` is part of the wire schema and this parser declines to
/// read it (see the comment on `RawPortfolioResponse`). A non-trivial value
/// there must not break parsing of the fields this system does read.
#[test]
fn a_non_empty_virtual_positions_array_does_not_break_parsing() -> Result<(), Box<dyn Error>> {
    let parsed = parse_portfolio(
        r#"{
            "positions": [{
                "instrumentType": "share",
                "quantity": {"units": "1", "nano": 0},
                "positionUid": "f1a60ae6-3f1e-43c8-8d46-042df0fdc97a",
                "instrumentUid": "1c004240-d18d-46e1-8ac1-2aa05ebfdb38"
            }],
            "virtualPositions": [{
                "positionUid": "f1a60ae6-3f1e-43c8-8d46-042df0fdc97a",
                "instrumentUid": "1c004240-d18d-46e1-8ac1-2aa05ebfdb38",
                "quantity": {"units": "1", "nano": 0}
            }]
        }"#,
    )?;
    assert_eq!(parsed.claims.len(), 1);
    Ok(())
}
