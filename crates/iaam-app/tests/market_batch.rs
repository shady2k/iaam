//! One market sync for the whole portfolio, on the boards the exchange names.
//!
//! The instrument's catalogue entry records the board a broker printed
//! (`SPBRU`), which is not a board MOEX ISS publishes history for, and the fund
//! trades on `TQBR`. The run must read the exchange's own board list and ask for
//! `TQBR`, or the position stays unvalued while the sync answers success with no
//! rows (`iaam-84p7w`).

use std::sync::Arc;

use async_trait::async_trait;
use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::ports::{
    AccountView, Clock, CustodyUpsert, InstrumentUpsert, OutboundHttp, OutboundResponse, Principal,
    Scope,
};
use iaam_app::scenarios::market_batch::{
    MarketTarget, PortfolioMarketSyncRequest, sync_portfolio_market,
};
use iaam_core::custody::CustodyOrigin;
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{AccountId, CustodyId, InstrumentId, OwnerId, SourceId};
use iaam_core::instrument::{CurrencyRoles, InstrumentKind};
use iaam_core::money::CurrencyCode;
use iaam_core::numeric::decimal::Dec;
use iaam_http::HttpRequest;
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::operation::{OperationDates, OperationKind, PARSER_VERSION};
use iaam_ingest::{SubmittedOperation, normalize};
use iaam_store::SqliteStore;
use rust_decimal::Decimal;
use time::Date;
use time::macros::date;
use uuid::Uuid;

/// The fund this fixture describes. Fictional from end to end.
const SECID: &str = "TFUND";

/// The board a broker printed and the catalogue recorded. The exchange
/// publishes no history under it.
const RECORDED_BOARD: &str = "SPBRU";

/// Where the exchange says the fund trades, with the board it left behind.
const BOARDS: &str = r#"{"boards":{"columns":["secid","boardid","engine","market","is_traded","is_primary","history_from","history_till"],"data":[
  ["TFUND","TQTF","stock","shares",0,0,"2025-01-01","2026-06-19"],
  ["TFUND","TQBR","stock","shares",1,1,"2026-06-22","2026-12-04"]
]}}"#;

/// Two trading days, in the shape the exchange publishes them.
const HISTORY: &str = r#"{"history":{
  "columns":["BOARDID","TRADEDATE","SECID","CLOSE","CURRENCYID","FACEUNIT","TRADINGSESSION"],
  "data":[
    ["TQBR","2026-08-20","TFUND",1.55,"SUR","RUB",3],
    ["TQBR","2026-08-21","TFUND",1.56,"SUR","RUB",3]
  ]}}"#;

/// The days the fund traded before it moved board.
const HISTORY_TQTF: &str = r#"{"history":{
  "columns":["BOARDID","TRADEDATE","SECID","CLOSE","CURRENCYID","FACEUNIT","TRADINGSESSION"],
  "data":[
    ["TQTF","2026-06-10","TFUND",1.50,"SUR","RUB",3]
  ]}}"#;

struct Exchange;

#[async_trait]
impl OutboundHttp for Exchange {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        let url = request.url();
        let body = if url.contains("/iss/securities/") {
            BOARDS
        } else if url.contains("/history/engines/stock/markets/shares/boards/TQBR/securities/") {
            HISTORY
        } else if url.contains("/history/engines/stock/markets/shares/boards/TQTF/securities/") {
            HISTORY_TQTF
        } else {
            panic!("the run asked for a source this fixture does not describe: {url}");
        };
        Ok(OutboundResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
            raw_hash: format!("{:064x}", body.len()),
        })
    }
}

struct FixedClock(Date);

impl Clock for FixedClock {
    fn today(&self) -> Date {
        self.0
    }
}

fn dec(text: &str) -> Dec {
    Dec::new(Decimal::from_str_exact(text).expect("decimal literal"))
}

fn principal(owner: OwnerId) -> Principal {
    Principal {
        token_id: Uuid::new_v4(),
        owner,
        scope: Scope::Owner,
    }
}

struct Fixture {
    owner: OwnerId,
    services: AppServices,
    path: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let mut file = self.path.clone().into_os_string();
            file.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(file));
        }
    }
}

async fn seed_position(
    services: &AppServices,
    owner: OwnerId,
    account: AccountId,
    custody: CustodyId,
    instrument: InstrumentId,
) {
    let operation = SubmittedOperation {
        account,
        kind: OperationKind::OpeningPosition {
            instrument,
            custody: Some(custody),
            quantity: dec("10"),
            cost_basis_minor: None,
            currency: CurrencyCode::Rub,
            assertions: None,
        },
        dates: OperationDates {
            trade: Some(date!(2026 - 08 - 01)),
            settled: Some(date!(2026 - 08 - 01)),
            cash_posted: Some(date!(2026 - 08 - 01)),
            paid: None,
        },
        source_time: None,
        idempotency_key: None,
        source_operation_id: None,
        source_position_id: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        source_kind: None,
        description: None,
        counterparty: None,
    };
    let event = normalize(
        &operation,
        &iaam_ingest::operation::NormalizationContext {
            owner,
            source: SourceId::new_random(),
            parser_version: ParserVersion(PARSER_VERSION.to_owned()),
        },
    )
    .unwrap_or_else(|error| panic!("normalize position: {error:?}"))
    .event;
    services
        .store
        .append_events(vec![event], IdentityScope::Source)
        .await
        .expect("position appended");
}

/// One instance: a held fund whose catalogue board is the broker's own name,
/// the exchange's board list, and the exchange's history.
async fn fixture(metadata_board: Option<&str>, with_alias: bool) -> Fixture {
    let owner = OwnerId::new_random();
    let account = AccountId::new_random();
    let instrument = InstrumentId::new_random();
    let custody = CustodyId::new_random();
    let path = std::env::temp_dir().join(format!("iaam-market-batch-{}.db", Uuid::new_v4()));
    let mut store = SqliteStore::open(&path).expect("market writer");
    iaam_app::adapters::sqlite::refresh_market_source_codes(&mut store).expect("dictionary seeded");
    let market_store = SqliteStore::open_existing(&path).expect("market reader");
    let adapter = Arc::new(SqliteAdapter::new(store));
    let mut services = AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock(date!(2026 - 08 - 26))),
    );
    services.http = Arc::new(Exchange);
    services.market_store = Arc::new(tokio::sync::Mutex::new(market_store));
    services
        .directory
        .record_custody_place(
            owner,
            CustodyUpsert {
                id: custody,
                title: "Main Custody".to_owned(),
                institution: None,
                origin: CustodyOrigin::Declared,
            },
        )
        .await
        .expect("custody place");
    services
        .store
        .upsert_account(
            owner,
            AccountView {
                id: account,
                title: "broker".to_owned(),
                institution: None,
            },
        )
        .await
        .expect("account");
    services
        .directory
        .record_instrument(InstrumentUpsert {
            id: instrument,
            kind: Some(InstrumentKind::Etf),
            symbol: SECID.to_owned(),
            title: "Test fund".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: metadata_board.map(|board| iaam_core::instrument::InstrumentMetadata {
                board: Some(board.to_owned()),
                ..Default::default()
            }),
        })
        .await
        .expect("instrument");
    if with_alias {
        services
            .directory
            .record_alias(iaam_app::ports::AliasUpsert {
                namespace: iaam_core::instrument::AliasNamespace::MoexSecid,
                value: SECID.to_owned(),
                instrument,
                interval: iaam_core::instrument::AliasInterval {
                    valid_from: date!(2026 - 01 - 01),
                    valid_to: None,
                },
                source: SourceId::new_random(),
            })
            .await
            .expect("alias");
    }
    seed_position(&services, owner, account, custody, instrument).await;
    Fixture {
        owner,
        services,
        path,
    }
}

#[tokio::test]
async fn a_portfolio_sync_asks_the_board_the_exchange_names_not_the_recorded_one() {
    let fixture = fixture(Some(RECORDED_BOARD), true).await;
    let outcome = sync_portfolio_market(
        &fixture.services,
        &principal(fixture.owner),
        PortfolioMarketSyncRequest {
            from: date!(2026 - 08 - 20),
            to: date!(2026 - 08 - 21),
        },
    )
    .await
    .expect("portfolio market sync");

    assert_eq!(outcome.status(), "succeeded", "{outcome:?}");
    let moex: Vec<_> = outcome
        .targets
        .iter()
        .filter(|target| matches!(target.target, MarketTarget::Moex { .. }))
        .collect();
    assert_eq!(moex.len(), 1, "{outcome:?}");
    let MarketTarget::Moex { board, secid, .. } = &moex[0].target else {
        unreachable!("filtered above")
    };
    assert_eq!(board, "TQBR", "the exchange's board, not the broker's name");
    assert_eq!(secid, SECID);
    assert_eq!(moex[0].status, "succeeded");
    assert_eq!(moex[0].row_count, 2, "{:?}", moex[0]);
}

#[tokio::test]
async fn a_holding_without_a_moex_code_is_named_rather_than_omitted() {
    let fixture = fixture(None, false).await;
    let outcome = sync_portfolio_market(
        &fixture.services,
        &principal(fixture.owner),
        PortfolioMarketSyncRequest {
            from: date!(2026 - 08 - 20),
            to: date!(2026 - 08 - 21),
        },
    )
    .await
    .expect("portfolio market sync");

    assert_eq!(outcome.targets.len(), 1, "{outcome:?}");
    assert_eq!(outcome.targets[0].status, "skipped");
    assert_eq!(
        outcome.targets[0].reason_code.as_deref(),
        Some("no_moex_secid_alias")
    );
    assert_eq!(
        outcome.status(),
        "failed",
        "a run that priced nothing the caller holds did not succeed"
    );
}

#[tokio::test]
async fn a_backwards_interval_is_refused_before_any_source_is_read() {
    let fixture = fixture(Some(RECORDED_BOARD), true).await;
    let error = sync_portfolio_market(
        &fixture.services,
        &principal(fixture.owner),
        PortfolioMarketSyncRequest {
            from: date!(2026 - 08 - 21),
            to: date!(2026 - 08 - 20),
        },
    )
    .await
    .expect_err("a backwards interval");
    assert!(
        matches!(error, AppError::Invalid { ref field, .. } if field == "to"),
        "{error:?}"
    );
}

/// The fund moved board inside the interval: each board answers for the days it
/// carried the security, and the run reads both instead of leaving half the
/// history behind.
#[tokio::test]
async fn an_interval_that_spans_a_board_move_is_read_on_both_boards() {
    let fixture = fixture(Some(RECORDED_BOARD), true).await;
    let outcome = sync_portfolio_market(
        &fixture.services,
        &principal(fixture.owner),
        PortfolioMarketSyncRequest {
            from: date!(2026 - 06 - 01),
            to: date!(2026 - 08 - 21),
        },
    )
    .await
    .expect("portfolio market sync");

    let boards: Vec<String> = outcome
        .targets
        .iter()
        .filter_map(|target| match &target.target {
            MarketTarget::Moex { board, .. } => Some(board.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(boards, ["TQTF", "TQBR"], "{outcome:?}");
    assert!(
        outcome
            .targets
            .iter()
            .all(|target| target.status == "succeeded")
    );
    assert_eq!(outcome.status(), "succeeded");
}
