//! The operator's log for money the channel cannot represent, on its own.
//!
//! `tracing` caches each callsite's interest for the whole process. A
//! thread-local `with_default` subscriber plus `rebuild_interest_cache` is
//! only sound while no other thread of this process can hit the same
//! callsites under `NoSubscriber` in the same window: that thread caches
//! `Interest::never()`, the DEBUG events never reach this test's `Capture`,
//! and the assertion fails — which is exactly what happened under
//! `cargo llvm-cov`, whose `cargo test` runs this binary's tests in parallel
//! (`iaam-broker::tinkoff_mapping`, Coverage step of `main` CI).
//!
//! This file therefore holds one test and must keep holding one: a second
//! test here or a second `#[test]` that logs through the same path brings
//! the race back. Everything else about T-Invest mapping stays in
//! `tinkoff_mapping.rs`, where parallel tests are harmless.

use std::error::Error;

use iaam_broker::tinkoff::{ParseError, parse_operations as parse_operations_page};
use iaam_core::money::{CalcMoney, CurrencyCode};
use iaam_core::numeric::decimal::Dec;

fn parse_operations(body: &str) -> Result<Vec<iaam_broker::tinkoff::ChannelOperation>, ParseError> {
    parse_operations_page(body).map(|page| page.operations)
}

fn dec(text: &str) -> Dec {
    serde_json::from_value(serde_json::Value::String(text.to_owned())).expect("decimal")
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
