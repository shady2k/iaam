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

/// The fund's ISIN, as the catalogue records it and as the exchange states it.
const ISIN: &str = "RU000TEST0002";

/// Where the exchange says the fund trades, with the board it left behind, and
/// the description the same answer carries — the exchange's own ISIN is what
/// confirms that the code is this instrument's.
const BOARDS: &str = r#"{
  "description":{"columns":["name","title","value","type"],"data":[
    ["SECID","Код","TFUND","string"],
    ["ISIN","ISIN код","RU000TEST0002","string"]
  ]},
  "boards":{"columns":["secid","boardid","engine","market","is_traded","is_primary","history_from","history_till"],"data":[
    ["TFUND","TQTF","stock","shares",0,0,"2025-01-01","2026-06-19"],
    ["TFUND","TQBR","stock","shares",1,1,"2026-06-22","2026-12-04"]
  ]}}"#;

/// The exchange lists another security under this code: the ticker `T` on MOEX
/// is not the ticker `T` a broker recorded from another venue.
const BOARDS_ANOTHER_SECURITY: &str = r#"{
  "description":{"columns":["name","title","value","type"],"data":[
    ["SECID","Код","TFUND","string"],
    ["ISIN","ISIN код","RU000OTHER001","string"]
  ]},
  "boards":{"columns":["secid","boardid","engine","market","is_traded","is_primary","history_from","history_till"],"data":[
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

/// The same market listed under another engine: a well-formed answer with no
/// board the valuation can read.
const BOARDS_OTC_ONLY: &str = r#"{
  "description":{"columns":["name","value"],"data":[["ISIN","RU000TEST0002"]]},
  "boards":{"columns":["secid","boardid","engine","market","is_traded","is_primary","history_from","history_till"],"data":[
    ["TFUND","OTCBR","otc","shares",1,1,"2020-01-01","2026-12-04"]
  ]}}"#;

/// What the exchange answers when asked where a security is listed.
#[derive(Clone, Copy)]
enum BoardsAnswer {
    /// A well-formed board list.
    Listed(&'static str),
    /// A body that is not the block it claims to be.
    Unreadable,
    /// The exchange could not be reached at all.
    Unreachable,
    /// The exchange answered with a status that is not a success.
    ServerError,
}

impl Default for BoardsAnswer {
    fn default() -> Self {
        Self::Listed(BOARDS)
    }
}

/// The exchange, answering the board list and the history it is asked for, and
/// keeping every URL so a test can read what the run actually asked.
struct Exchange {
    boards: BoardsAnswer,
    /// The Central Bank's daily sheet answers a refusal: a second source fails
    /// beside one that published.
    refuse_cbr: bool,
    urls: std::sync::Mutex<Vec<String>>,
}

impl Exchange {
    fn new(boards: BoardsAnswer, refuse_cbr: bool) -> Self {
        Self {
            boards,
            refuse_cbr,
            urls: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn urls(&self) -> Vec<String> {
        self.urls.lock().expect("request log").clone()
    }
}

#[async_trait]
impl OutboundHttp for Exchange {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        let url = request.url();
        self.urls.lock().expect("request log").push(url.clone());
        if url.contains("/iss/securities/") {
            let (status, body) = match self.boards {
                BoardsAnswer::Listed(body) => (200, body.as_bytes().to_vec()),
                BoardsAnswer::Unreadable => (200, b"{\"boards\": ".to_vec()),
                BoardsAnswer::ServerError => (503, Vec::new()),
                BoardsAnswer::Unreachable => {
                    return Err(AppError::SourceRefused {
                        origin: "moex-iss".to_owned(),
                        detail: "connection refused".to_owned(),
                    });
                }
            };
            return Ok(OutboundResponse {
                status,
                raw_hash: format!("{:064x}", body.len()),
                body,
            });
        }
        let body = if url.contains("/history/engines/stock/markets/shares/boards/TQBR/securities/")
        {
            HISTORY
        } else if url.contains("/history/engines/stock/markets/shares/boards/TQTF/securities/") {
            HISTORY_TQTF
        } else if url.contains("/history/engines/otc/markets/shares/boards/OTCBR/securities/") {
            HISTORY
        } else if url.contains("/scripts/XML_daily.asp") {
            if self.refuse_cbr {
                return Ok(OutboundResponse {
                    status: 503,
                    body: Vec::new(),
                    raw_hash: format!("{:064x}", 0),
                });
            }
            panic!("the daily sheet is asked only where a test makes it fail");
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
    exchange: Arc<Exchange>,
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
struct Setup {
    /// The board the catalogue records, if any.
    recorded_board: Option<&'static str>,
    /// The day the `moex_secid` alias became this instrument's, `None` for no
    /// alias at all.
    alias_from: Option<Date>,
    /// The ISIN the catalogue records, `None` for a record that states none.
    recorded_isin: Option<&'static str>,
    /// What the exchange answers when asked where the fund is listed.
    boards: BoardsAnswer,
    /// A second holding in dollars, so the Central Bank's daily sheet is a
    /// source of this run as well.
    dollar_holding: bool,
    /// The daily sheet answers a refusal.
    refuse_cbr: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            recorded_board: Some(RECORDED_BOARD),
            alias_from: Some(date!(2026 - 01 - 01)),
            recorded_isin: Some(ISIN),
            boards: BoardsAnswer::default(),
            dollar_holding: false,
            refuse_cbr: false,
        }
    }
}

async fn fixture(setup: Setup) -> Fixture {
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
    let exchange = Arc::new(Exchange::new(setup.boards, setup.refuse_cbr));
    services.http = exchange.clone();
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
            metadata: setup
                .recorded_board
                .map(|board| iaam_core::instrument::InstrumentMetadata {
                    board: Some(board.to_owned()),
                    ..Default::default()
                }),
        })
        .await
        .expect("instrument");
    if let Some(isin) = setup.recorded_isin {
        services
            .directory
            .record_alias(iaam_app::ports::AliasUpsert {
                namespace: iaam_core::instrument::AliasNamespace::Isin,
                value: isin.to_owned(),
                instrument,
                interval: iaam_core::instrument::AliasInterval {
                    valid_from: date!(2020 - 01 - 01),
                    valid_to: None,
                },
                source: SourceId::new_random(),
            })
            .await
            .expect("isin alias");
    }
    if let Some(valid_from) = setup.alias_from {
        services
            .directory
            .record_alias(iaam_app::ports::AliasUpsert {
                namespace: iaam_core::instrument::AliasNamespace::MoexSecid,
                value: SECID.to_owned(),
                instrument,
                interval: iaam_core::instrument::AliasInterval {
                    valid_from,
                    valid_to: None,
                },
                source: SourceId::new_random(),
            })
            .await
            .expect("alias");
    }
    seed_position(&services, owner, account, custody, instrument).await;
    if setup.dollar_holding {
        // A currency is not the exchange's to price, but a position in one is
        // only worth roubles at the Central Bank's official rate: the daily
        // sheet is a source of the run beside the fund's board.
        let dollar = InstrumentId::new_random();
        services
            .directory
            .record_instrument(InstrumentUpsert {
                id: dollar,
                kind: Some(InstrumentKind::Currency),
                symbol: "USD".to_owned(),
                title: "Dollars".to_owned(),
                currencies: CurrencyRoles::uniform(CurrencyCode::Usd),
                lineage: None,
                metadata: None,
            })
            .await
            .expect("dollar instrument");
        seed_position(&services, owner, account, custody, dollar).await;
    }
    Fixture {
        owner,
        services,
        path,
        exchange,
    }
}

#[tokio::test]
async fn a_portfolio_sync_asks_the_board_the_exchange_names_not_the_recorded_one() {
    let fixture = fixture(Setup::default()).await;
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

/// The live shape of the catalogue: a broker import records the ticker and the
/// board it printed and no `moex_secid` alias at all. The run must still price
/// the holding, which is what the `v0.1.13` acceptance found it did not.
#[tokio::test]
async fn a_position_whose_instrument_has_only_the_broker_s_ticker_is_priced() {
    let fixture = fixture(Setup {
        alias_from: None,
        ..Setup::default()
    })
    .await;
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
    let moex = outcome
        .targets
        .iter()
        .find(|target| matches!(target.target, MarketTarget::Moex { .. }))
        .unwrap_or_else(|| panic!("no MOEX target: {outcome:?}"));
    let MarketTarget::Moex { board, secid, .. } = &moex.target else {
        unreachable!("found above")
    };
    assert_eq!(secid, SECID, "the ticker the broker recorded");
    assert_eq!(board, "TQBR");
    assert_eq!(moex.row_count, 2, "{:?}", moex.row_count);
}

/// The ticker is not a fact: the exchange states another security's ISIN for
/// the same code. Nothing of it may be published under this instrument.
#[tokio::test]
async fn a_ticker_the_exchange_names_for_another_security_publishes_nothing() {
    let fixture = fixture(Setup {
        alias_from: None,
        boards: BoardsAnswer::Listed(BOARDS_ANOTHER_SECURITY),
        ..Setup::default()
    })
    .await;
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
    assert_eq!(outcome.targets[0].status, "skipped", "{outcome:?}");
    assert_eq!(
        outcome.targets[0].reason_code.as_deref(),
        Some("isin_mismatch")
    );
    assert_eq!(outcome.status(), "failed", "nothing was priced");
    let asked = fixture.exchange.urls();
    assert!(
        !asked.iter().any(|url| url.contains("/iss/history/")),
        "no history was read under a code that names somebody else: {asked:?}"
    );
}

#[tokio::test]
async fn a_holding_without_a_moex_code_is_named_rather_than_omitted() {
    // No MOEX alias and no ISIN: the ticker cannot be confirmed against the
    // exchange, so no code is taken from it.
    let fixture = fixture(Setup {
        alias_from: None,
        recorded_board: None,
        recorded_isin: None,
        ..Setup::default()
    })
    .await;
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
        Some("no_isin_alias")
    );
    assert_eq!(
        outcome.status(),
        "failed",
        "a run that priced nothing the caller holds did not succeed"
    );
}

#[tokio::test]
async fn a_backwards_interval_is_refused_before_any_source_is_read() {
    let fixture = fixture(Setup::default()).await;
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
    let fixture = fixture(Setup::default()).await;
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

/// The exchange was asked where the fund is listed and the answer could not be
/// read. That is a failed source, not a holding the run chose to leave out: the
/// caller has to see it, and the run must not answer `succeeded`.
#[tokio::test]
async fn a_board_list_that_cannot_be_read_is_a_failure_and_never_a_success() {
    for (answer, reason) in [
        (BoardsAnswer::Unreachable, "board_lookup_failed"),
        (BoardsAnswer::ServerError, "board_lookup_failed"),
        (BoardsAnswer::Unreadable, "board_lookup_unreadable"),
    ] {
        let fixture = fixture(Setup {
            boards: answer,
            ..Setup::default()
        })
        .await;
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
        let target = &outcome.targets[0];
        assert_eq!(target.status, "failed", "{target:?}");
        assert_eq!(target.reason_code.as_deref(), Some(reason), "{target:?}");
        let MarketTarget::Moex { board, secid, .. } = &target.target else {
            panic!("the exchange was asked about a MOEX security: {target:?}");
        };
        assert_eq!(secid, SECID);
        assert!(board.is_empty(), "no board was named: {target:?}");
        assert_eq!(
            outcome.status(),
            "failed",
            "a run that published nothing did not succeed"
        );
    }
}

/// The exchange answered, and it lists no board of this market for the fund:
/// another engine's board is not the answer, and the run says so instead of
/// claiming the holding priced.
#[tokio::test]
async fn a_market_the_exchange_lists_no_board_for_is_not_a_success() {
    let fixture = fixture(Setup {
        boards: BoardsAnswer::Listed(BOARDS_OTC_ONLY),
        ..Setup::default()
    })
    .await;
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
    assert_eq!(
        outcome.targets[0].status, "skipped",
        "{:?}",
        outcome.targets[0]
    );
    assert_eq!(
        outcome.targets[0].reason_code.as_deref(),
        Some("no_board_in_market")
    );
    assert_eq!(outcome.status(), "failed");
    assert!(
        fixture.exchange.urls().len() == 1,
        "no history was asked of a board the exchange never named: {:?}",
        fixture.exchange.urls()
    );
}

/// The alias names this fund only from its own day: a run reaching further back
/// would file the earlier security's prices under this instrument.
#[tokio::test]
async fn a_run_starts_no_earlier_than_the_code_became_this_instrument_s() {
    let fixture = fixture(Setup {
        alias_from: Some(date!(2026 - 08 - 21)),
        ..Setup::default()
    })
    .await;
    let outcome = sync_portfolio_market(
        &fixture.services,
        &principal(fixture.owner),
        PortfolioMarketSyncRequest {
            from: date!(2026 - 01 - 01),
            to: date!(2026 - 08 - 21),
        },
    )
    .await
    .expect("portfolio market sync");
    assert_eq!(outcome.status(), "succeeded", "{outcome:?}");

    let asked = fixture.exchange.urls();
    let history: Vec<&String> = asked
        .iter()
        .filter(|url| url.contains("/iss/history"))
        .collect();
    assert_eq!(history.len(), 1, "{asked:?}");
    assert!(
        history[0].contains("from=2026-08-21"),
        "the run must start at the day the code became this instrument's: {:?}",
        history[0]
    );
}

/// One source failed while another published: the run is `partial`, and the
/// failure is its own answer rather than a holding silently left out.
#[tokio::test]
async fn a_source_that_failed_beside_one_that_published_is_a_partial_run() {
    let fixture = fixture(Setup {
        dollar_holding: true,
        refuse_cbr: true,
        ..Setup::default()
    })
    .await;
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

    assert_eq!(outcome.status(), "partial", "{outcome:?}");
    let moex = outcome
        .targets
        .iter()
        .find(|target| matches!(target.target, MarketTarget::Moex { .. }))
        .expect("the fund is read on the exchange's board");
    assert_eq!(moex.status, "succeeded", "{moex:?}");
    let daily = outcome
        .targets
        .iter()
        .find(|target| matches!(target.target, MarketTarget::CbrDaily))
        .expect("a dollar position needs the official rate");
    assert_ne!(
        daily.status, "succeeded",
        "the sheet answered a refusal: {daily:?}"
    );
    assert_eq!(
        daily.reason_code.as_deref(),
        Some("source_http_status"),
        "the refusal is named: {daily:?}"
    );
    assert_eq!(daily.row_count, 0, "{daily:?}");
}
