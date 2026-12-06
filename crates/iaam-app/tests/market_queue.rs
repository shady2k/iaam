//! The daily market queue: off until the deployment names series, one pass a
//! day, one target's refusal does not stop the rest, and a target is derived
//! from the journal rather than guessed from a ticker.
//!
//! The source is a fake port and the store is in memory, so nothing here
//! sleeps, reaches the network or needs a real instance.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::jobs::{
    MarketPlan, MarketSchedule, MarketScheduler, MarketSeries, default_queue_time,
};
use iaam_app::ports::{
    AliasUpsert, Clock, CustodyUpsert, InstrumentUpsert, OutboundHttp, OutboundResponse,
};
use iaam_core::custody::CustodyOrigin;
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{AccountId, CustodyId, InstrumentId, OwnerId, SourceId};
use iaam_core::instrument::InstrumentMetadata;
use iaam_core::instrument::{AliasInterval, AliasNamespace, CurrencyRoles, InstrumentKind};
use iaam_core::money::CurrencyCode;
use iaam_core::numeric::decimal::Dec;
use iaam_http::HttpRequest;
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::operation::{OperationDates, OperationKind, PARSER_VERSION};
use iaam_ingest::{SubmittedOperation, normalize};
use iaam_store::SqliteStore;
use time::macros::{date, datetime};
use time::{Date, OffsetDateTime, Time};

/// The one response the MOEX ISS history read needs: a real-shaped body for
/// an invented instrument.
const MOEX_BODY: &str = include_str!("../../../tests/fixtures/market/moex-iss-history-sber.json");
/// The CBR's daily sheet, as the source sends it.
const DAILY_SHEET: &[u8] = include_bytes!("../../../tests/fixtures/market/cbr-xml-daily.xml");
/// A key-rate answer in the CBR's own XML shape.
const KEY_RATE_BODY: &str = r#"<KeyRate xmlns="http://web.cbr.ru/">
  <KR>
    <DT>2026-08-04T00:00:00+03:00</DT>
    <Rate>16.00</Rate>
  </KR>
  <KR>
    <DT>2026-08-05T00:00:00+03:00</DT>
    <Rate>16.00</Rate>
  </KR>
</KeyRate>"#;
const RAW_HASH: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

struct FixedClock(Date);

impl Clock for FixedClock {
    fn today(&self) -> Date {
        self.0
    }
}

/// A source that counts what the queue asked for, per URL, and answers each
/// source in its own shape.
///
/// `refuse_moex` makes the exchange unreachable, so a pass with a second
/// target shows what happens to the rest; `refuse_daily` makes one date of the
/// Central Bank's sheet answer nothing, and `sheet_dated` makes it answer a
/// different sheet — the way the source answers a date it holds no sheet for.
/// A test hook run with every request's URL, for tests that stop or observe
/// the queue at a point in the pass.
/// What the exchange answers when the queue asks where a security is listed.
#[derive(Clone, Copy, Default)]
enum BoardsAnswer {
    /// The verified shape: the board the broker recorded and the one the fund
    /// trades on now.
    #[default]
    Listed,
    /// The exchange answered, and it lists no board of the configured market.
    NoBoardInMarket,
    /// The answer cannot be read as a boards block.
    Unreadable,
    /// The exchange could not be reached.
    Unreachable,
}

type RequestHook = Arc<dyn Fn(&str) + Send + Sync>;

struct QueueSource {
    sent: Mutex<BTreeMap<String, usize>>,
    urls: Mutex<Vec<String>>,
    refuse_moex: bool,
    boards: BoardsAnswer,
    refuse_daily: Mutex<BTreeMap<Date, u16>>,
    sheet_dated: Mutex<BTreeMap<Date, Date>>,
    /// Runs before each answer, so a test can stop the queue mid-pass.
    on_request: Mutex<Option<RequestHook>>,
}

impl QueueSource {
    fn new() -> Self {
        Self {
            sent: Mutex::new(BTreeMap::new()),
            urls: Mutex::new(Vec::new()),
            refuse_moex: false,
            boards: BoardsAnswer::Listed,
            refuse_daily: Mutex::new(BTreeMap::new()),
            sheet_dated: Mutex::new(BTreeMap::new()),
            on_request: Mutex::new(None),
        }
    }

    fn answering_boards(boards: BoardsAnswer) -> Self {
        Self {
            boards,
            ..Self::new()
        }
    }

    fn refusing_moex() -> Self {
        Self {
            refuse_moex: true,
            ..Self::new()
        }
    }

    fn refuse_daily(&self, day: Date, status: u16) {
        self.refuse_daily
            .lock()
            .expect("daily refusals")
            .insert(day, status);
    }

    fn allow_daily(&self, day: Date) {
        self.refuse_daily
            .lock()
            .expect("daily refusals")
            .remove(&day);
    }

    /// Answer one date with another date's sheet, as the source does for a date
    /// it holds no sheet for.
    fn sheet_dated(&self, day: Date, sheet: Date) {
        self.sheet_dated
            .lock()
            .expect("sheet dates")
            .insert(day, sheet);
    }

    fn on_request(&self, hook: RequestHook) {
        *self.on_request.lock().expect("hook") = Some(hook);
    }

    fn count(&self, needle: &str) -> usize {
        self.sent
            .lock()
            .expect("request log")
            .iter()
            .filter(|(url, _)| url.contains(needle))
            .map(|(_, count)| *count)
            .sum()
    }

    fn total(&self) -> usize {
        self.sent.lock().expect("request log").values().sum()
    }

    fn urls(&self) -> Vec<String> {
        self.urls.lock().expect("request log").clone()
    }
}

/// The date a daily-sheet request asks for.
fn requested_day(url: &str) -> Date {
    let raw = url
        .split("date_req=")
        .nth(1)
        .expect("a daily request names a date")
        .split('&')
        .next()
        .expect("a date")
        .replace("%2F", "/");
    let mut parts = raw
        .split('/')
        .map(|part| part.parse::<u32>().expect("number"));
    let (day, month, year) = (
        parts.next().expect("day"),
        parts.next().expect("month"),
        parts.next().expect("year"),
    );
    Date::from_calendar_date(
        i32::try_from(year).expect("year"),
        time::Month::try_from(u8::try_from(month).expect("month")).expect("month"),
        u8::try_from(day).expect("day"),
    )
    .expect("a calendar date")
}

/// The Central Bank's daily sheet, dated as the request asks.
fn daily_sheet_for(day: Date) -> Vec<u8> {
    let mut body = DAILY_SHEET.to_vec();
    let at = body
        .windows(10)
        .position(|window| window == b"26.08.2026")
        .expect("the fixture carries a date");
    let date = format!("{:02}.{:02}.{}", day.day(), day.month() as u8, day.year());
    body.splice(at..at + 10, date.into_bytes());
    body
}

#[async_trait]
impl OutboundHttp for QueueSource {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        let url = request.url();
        *self
            .sent
            .lock()
            .expect("request log")
            .entry(url.clone())
            .or_insert(0) += 1;
        self.urls.lock().expect("request log").push(url.clone());
        if let Some(hook) = self.on_request.lock().expect("hook").as_ref() {
            hook(&url);
        }
        if url.contains("/iss/securities/") {
            // Where the exchange lists the security: the board the broker
            // recorded is one of these, and the queue is expected to ask the
            // one the exchange makes primary rather than trusting the record.
            match self.boards {
                BoardsAnswer::Unreadable => {
                    return Ok(OutboundResponse {
                        status: 200,
                        body: b"{\"boards\": ".to_vec(),
                        raw_hash: RAW_HASH.to_owned(),
                    });
                }
                BoardsAnswer::Unreachable => {
                    return Err(AppError::SourceRefused {
                        origin: "moex-iss".to_owned(),
                        detail: "connection refused".to_owned(),
                    });
                }
                BoardsAnswer::NoBoardInMarket => {
                    return Ok(OutboundResponse {
                        status: 200,
                        body: br#"{"boards":{"columns":["secid","boardid","engine","market","is_traded","is_primary","history_from","history_till"],"data":[
                  ["SBER","TQTF","stock","bonds",0,0,"2022-07-22","2026-06-19"]
                ]}}"#
                            .to_vec(),
                        raw_hash: RAW_HASH.to_owned(),
                    });
                }
                BoardsAnswer::Listed => {}
            }
            let secid = url
                .split("/iss/securities/")
                .nth(1)
                .and_then(|rest| rest.split('.').next())
                .expect("a security code in the path");
            let body = format!(
                r#"{{"description":{{"columns":["name","value"],"data":[["ISIN","RU0009029540"]]}},
                  "boards":{{"columns":["secid","boardid","engine","market","is_traded","is_primary","history_from","history_till"],"data":[
                  ["{secid}","TQTF","stock","shares",0,0,"2022-07-22","2026-06-19"],
                  ["{secid}","TQBR","stock","shares",1,1,"2026-06-22","2026-12-04"]
                ]}}}}"#
            );
            return Ok(OutboundResponse {
                status: 200,
                body: body.into_bytes(),
                raw_hash: RAW_HASH.to_owned(),
            });
        }
        if url.contains("/iss/history") {
            if self.refuse_moex {
                return Err(AppError::SourceRefused {
                    origin: "moex-iss".to_owned(),
                    detail: "status 503".to_owned(),
                });
            }
            return Ok(OutboundResponse {
                status: 200,
                body: MOEX_BODY.as_bytes().to_vec(),
                raw_hash: RAW_HASH.to_owned(),
            });
        }
        if url.contains("DailyInfo") {
            return Ok(OutboundResponse {
                status: 200,
                body: KEY_RATE_BODY.as_bytes().to_vec(),
                raw_hash: RAW_HASH.to_owned(),
            });
        }
        if url.contains("/scripts/xml_metall.asp") {
            return Ok(OutboundResponse { status: 200, body: b"<Metall><Record Date=\"26.08.2026\" Code=\"1\"><Buy>5000,00</Buy><Sell>5000,00</Sell></Record></Metall>".to_vec(), raw_hash: RAW_HASH.to_owned() });
        }
        if url.contains("/scripts/XML_daily.asp") {
            let day = requested_day(&url);
            if let Some(status) = self
                .refuse_daily
                .lock()
                .expect("daily refusals")
                .get(&day)
                .copied()
            {
                return Ok(OutboundResponse {
                    status,
                    body: Vec::new(),
                    raw_hash: RAW_HASH.to_owned(),
                });
            }
            return Ok(OutboundResponse {
                status: 200,
                body: daily_sheet_for(
                    self.sheet_dated
                        .lock()
                        .expect("sheet dates")
                        .get(&day)
                        .copied()
                        .unwrap_or(day),
                ),
                raw_hash: RAW_HASH.to_owned(),
            });
        }
        expect_none(&url)
    }
}

fn expect_none(path: &str) -> ! {
    panic!("the queue asked for a source no test configured: {path}")
}

/// One instance: an owner token, a held position, and the catalogue entry the
/// queue reads its series from.
async fn instance(
    source: QueueSource,
    owner_instrument: Option<(InstrumentId, Option<&str>, Option<&str>)>,
) -> (Arc<AppServices>, Arc<QueueSource>) {
    let adapter = Arc::new(SqliteAdapter::new(
        SqliteStore::open_in_memory().expect("application database"),
    ));
    let mut services = AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter,
        Arc::new(FixedClock(date!(2026 - 08 - 26))),
    );
    let source = Arc::new(source);
    services.http = source.clone();
    services
        .tokens
        .claim_owner("owner".to_owned())
        .await
        .expect("the instance has one owner");
    let owner = match services.tokens.sole_owner().await.expect("owner") {
        iaam_app::ports::SoleOwner::Single(owner) => owner,
        other => panic!("one owner expected: {other:?}"),
    };

    if let Some((instrument, board, secid)) = owner_instrument {
        services
            .directory
            .record_instrument(InstrumentUpsert {
                id: instrument,
                kind: Some(InstrumentKind::Share),
                symbol: "SBER".to_owned(),
                title: "Sberbank".to_owned(),
                currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                lineage: None,
                metadata: board.map(|board| InstrumentMetadata {
                    mic: None,
                    board: Some(board.to_owned()),
                    lot: None,
                    price_decimals: None,
                }),
            })
            .await
            .expect("instrument");
        seed_position(&services, owner, instrument).await;
        if let Some(secid) = secid {
            services
                .directory
                .record_alias(AliasUpsert {
                    namespace: AliasNamespace::MoexSecid,
                    value: secid.to_owned(),
                    instrument,
                    interval: AliasInterval {
                        valid_from: date!(2020 - 01 - 01),
                        valid_to: None,
                    },
                    source: SourceId::new_random(),
                })
                .await
                .expect("alias");
        }
    }
    (Arc::new(services), source)
}

/// A held share, so the journal is not empty and the queue has a day to start
/// from.
async fn seed_position(services: &AppServices, owner: OwnerId, instrument: InstrumentId) {
    let account = AccountId::new_random();
    let custody = CustodyId::new_random();
    services
        .store
        .upsert_account(
            owner,
            iaam_app::ports::AccountView {
                id: account,
                title: "Broker".to_owned(),
                institution: None,
            },
        )
        .await
        .expect("account");
    services
        .directory
        .record_custody_place(
            owner,
            CustodyUpsert {
                id: custody,
                title: "Broker".to_owned(),
                institution: None,
                origin: CustodyOrigin::Declared,
            },
        )
        .await
        .expect("custody place");
    let operation = SubmittedOperation {
        account,
        kind: OperationKind::OpeningPosition {
            instrument,
            custody: Some(custody),
            quantity: Dec::one(),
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
    .expect("open position")
    .event;
    services
        .store
        .append_events(vec![event], IdentityScope::Source)
        .await
        .expect("append position");
}

fn plan(series: Vec<MarketSeries>) -> MarketPlan {
    MarketPlan::new(series, MarketSchedule::default().at(default_queue_time()))
}

fn shares() -> Vec<MarketSeries> {
    vec![MarketSeries::Moex {
        engine: "stock".to_owned(),
        market: "shares".to_owned(),
    }]
}

/// 19:05 Moscow time, the queue's default slot.
fn slot(day: Date) -> OffsetDateTime {
    OffsetDateTime::new_in_offset(
        day,
        Time::from_hms(16, 5, 0).expect("valid time"),
        time::UtcOffset::UTC,
    )
}

#[tokio::test]
async fn an_instance_nobody_told_about_the_queue_opens_no_source() {
    let instrument = InstrumentId::new_random();
    let (services, source) = instance(
        QueueSource::new(),
        Some((instrument, Some("TQBR"), Some("SBER"))),
    )
    .await;
    let scheduler = MarketScheduler::new(services);

    let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;

    assert!(results.is_empty(), "{results:?}");
    assert_eq!(source.total(), 0, "the queue is off by default");
}

#[tokio::test]
async fn a_configured_queue_runs_once_on_the_moscow_slot_and_again_the_next_day() {
    let instrument = InstrumentId::new_random();
    let (services, source) = instance(
        QueueSource::new(),
        Some((instrument, Some("TQBR"), Some("SBER"))),
    )
    .await;
    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(shares()));

    // 16:05 UTC is 19:05 in Moscow: the slot.
    let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].is_ok(), "{results:?}");
    assert_eq!(source.count("/iss/history"), 1);

    // A second tick the same Moscow day is not a second run.
    let again = scheduler.tick(slot(date!(2026 - 08 - 26))).await;
    assert!(again.is_empty(), "{again:?}");
    assert_eq!(source.count("/iss/history"), 1);

    // 21:00 UTC on the 26th is already the 27th in Moscow, but before its
    // slot: the queue waits for the market's evening rather than running on a
    // process-day boundary.
    let before_next_slot = scheduler.tick(datetime!(2026-08-26 21:00 UTC)).await;
    assert!(before_next_slot.is_empty(), "{before_next_slot:?}");

    let tomorrow = scheduler.tick(slot(date!(2026 - 08 - 27))).await;
    assert_eq!(tomorrow.len(), 1, "{tomorrow:?}");
    assert_eq!(source.count("/iss/history"), 2);
}

#[tokio::test]
async fn a_refusing_source_does_not_stop_the_rest_of_the_pass() {
    let instrument = InstrumentId::new_random();
    let (services, source) = instance(
        QueueSource::refusing_moex(),
        Some((instrument, Some("TQBR"), Some("SBER"))),
    )
    .await;
    let scheduler = MarketScheduler::new(services.clone());
    let mut series = shares();
    series.push(MarketSeries::CbrKeyRate);
    scheduler.set_plan(plan(series));

    let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;

    assert_eq!(results.len(), 2, "{results:?}");
    assert!(
        results.iter().filter(|result| result.is_err()).count() == 1,
        "the refusal is reported: {results:?}"
    );
    assert_eq!(
        source.count("DailyInfo"),
        1,
        "the key rate is synchronised although the exchange refused"
    );
}

/// The catalogue records no board for the instrument and the exchange names
/// one: the board list is what decides, so the instrument is followed rather
/// than dropped for the metadata a broker did not print.
#[tokio::test]
async fn an_instrument_without_a_recorded_board_is_followed_on_the_exchange_s() {
    let instrument = InstrumentId::new_random();
    let (services, source) =
        instance(QueueSource::new(), Some((instrument, None, Some("SBER")))).await;
    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(shares()));

    let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;

    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].is_ok(), "{results:?}");
    let asked = source.urls();
    assert!(
        asked.iter().any(|url| url.contains("/iss/securities/")),
        "the queue asks the exchange where the security is listed: {asked:?}"
    );
    assert_eq!(
        source.count("/boards/TQBR/"),
        1,
        "the board is the exchange's, not one invented from the ticker: {asked:?}"
    );
}

/// The board list could not be read: the recorded board is the stand-in, which
/// is the behaviour the queue had before the exchange was asked.
#[tokio::test]
async fn a_board_list_that_cannot_be_read_falls_back_to_the_recorded_board() {
    for answer in [BoardsAnswer::Unreachable, BoardsAnswer::Unreadable] {
        let instrument = InstrumentId::new_random();
        let (services, source) = instance(
            QueueSource::answering_boards(answer),
            Some((instrument, Some("TQTF"), Some("SBER"))),
        )
        .await;
        let scheduler = MarketScheduler::new(services);
        scheduler.set_plan(plan(shares()));

        let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;

        assert_eq!(results.len(), 1, "{results:?}");
        assert!(results[0].is_ok(), "{results:?}");
        assert_eq!(
            source.count("/boards/TQTF/"),
            1,
            "the recorded board is what is asked when the list cannot be read: {:?}",
            source.urls()
        );
    }
}

/// The board list could not be read and the catalogue records no board either:
/// no series can be named, and the queue says which of the two facts left it
/// without one.
#[tokio::test]
async fn an_unread_board_list_with_no_recorded_board_names_both_facts() {
    let instrument = InstrumentId::new_random();
    let (services, source) = instance(
        QueueSource::answering_boards(BoardsAnswer::Unreadable),
        Some((instrument, None, Some("SBER"))),
    )
    .await;
    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(shares()));

    let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;

    assert!(results.is_empty(), "{results:?}");
    assert_eq!(
        source.count("/iss/history"),
        0,
        "no board was named and none is invented: {:?}",
        source.urls()
    );
}

/// The exchange answered, and it lists no board of the configured market: that
/// is not a reason to ask the recorded board, which is a broker's own name and
/// answers a well-formed empty block published as a success with no rows.
#[tokio::test]
async fn a_market_the_exchange_lists_no_board_for_is_skipped_without_a_fallback() {
    let instrument = InstrumentId::new_random();
    let (services, source) = instance(
        QueueSource::answering_boards(BoardsAnswer::NoBoardInMarket),
        Some((instrument, Some("TQTF"), Some("SBER"))),
    )
    .await;
    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(shares()));

    let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;

    assert!(results.is_empty(), "{results:?}");
    assert_eq!(
        source.count("/iss/history"),
        0,
        "the recorded board is not a substitute for an exchange that listed none: {:?}",
        source.urls()
    );
}

/// A process that starts before the evening still owes the slot that came
/// last: at 08:00 Moscow on the 26th it serves the 25th once, the minutes
/// before the 26th's own slot read nothing, and 19:05 serves the 26th
/// (ALX-2590). A minute-by-minute tick must not turn one slot's run into a
/// thousand journal loads through the connection the API answers reads on.
#[tokio::test]
async fn a_process_that_starts_before_the_slot_catches_up_once() {
    let instrument = InstrumentId::new_random();
    let (services, source) = instance(
        QueueSource::new(),
        Some((instrument, Some("TQBR"), Some("SBER"))),
    )
    .await;
    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(shares()));

    // 08:00 Moscow on the 26th: yesterday's 19:05 was missed, so the pass
    // serves the 25th and asks the exchange through the 25th, not through a
    // day the market has not finished.
    let caught_up = scheduler.tick(datetime!(2026-08-26 05:00 UTC)).await;
    assert_eq!(caught_up.len(), 1, "{caught_up:?}");
    let asked = source.urls();
    assert!(
        asked
            .last()
            .is_some_and(|url| url.contains("till=2026-08-25")),
        "the catch-up asks for the slot's own day: {asked:?}"
    );
    assert_eq!(source.count("/iss/history"), 1);

    // The minutes between the catch-up and the evening's own slot read
    // nothing.
    for minute in 1..=64 {
        let now = datetime!(2026-08-26 05:00 UTC) + time::Duration::minutes(minute);
        let results = scheduler.tick(now).await;
        assert!(results.is_empty(), "tick {minute}: {results:?}");
    }
    assert_eq!(source.count("/iss/history"), 1);

    // 19:05 to 23:59 Moscow, one tick a minute: the 26th runs once.
    for minute in 0..=354 {
        let now = datetime!(2026-08-26 16:05 UTC) + time::Duration::minutes(minute);
        let results = scheduler.tick(now).await;
        if minute == 0 {
            assert_eq!(results.len(), 1, "{results:?}");
        } else {
            assert!(results.is_empty(), "tick {minute}: {results:?}");
        }
    }
    assert_eq!(source.count("/iss/history"), 2, "one pass per slot");
}

/// The Central Bank's daily sheet needs a date, not a journal: an instance
/// that holds nothing yet still gets today's rates, and one instrument the
/// queue cannot name does not take the sheet away.
#[tokio::test]
async fn the_central_bank_runs_before_any_position_exists() {
    let (services, source) = instance(QueueSource::new(), None).await;
    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(vec![MarketSeries::CbrDaily]));

    let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;

    assert_eq!(results.len(), 2, "{results:?}");
    assert!(
        results
            .iter()
            .all(|result| result.as_ref().is_ok_and(|run| run.status() == "succeeded"))
    );
    // The first run fetches the padding before its own day, so an instance
    // that starts after an outage holds recent rates rather than one date.
    assert_eq!(source.count("/scripts/XML_daily.asp"), 8);
    assert_eq!(
        requested_day(
            source
                .urls()
                .iter()
                .rfind(|url| url.contains("/scripts/XML_daily.asp"))
                .expect("the last sheet")
        ),
        date!(2026 - 08 - 26),
        "the last sheet is the day the queue runs on"
    );
}

/// A broker import records the ticker and the ISIN and no MOEX code. The
/// exchange states the same ISIN for that ticker, so the queue follows it.
#[tokio::test]
async fn a_ticker_confirmed_by_the_exchange_s_isin_is_followed() {
    let instrument = InstrumentId::new_random();
    let (services, source) =
        instance(QueueSource::new(), Some((instrument, Some("SPBRU"), None))).await;
    services
        .directory
        .record_alias(AliasUpsert {
            namespace: AliasNamespace::Isin,
            value: "RU0009029540".to_owned(),
            instrument,
            interval: AliasInterval {
                valid_from: date!(2020 - 01 - 01),
                valid_to: None,
            },
            source: SourceId::new_random(),
        })
        .await
        .expect("isin alias");
    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(shares()));

    let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].as_ref().expect("a run").status(), "succeeded");
    assert_eq!(source.count("/iss/history"), 1);
}

/// The same ticker, but the exchange's ISIN is another security's: nothing of
/// it is published under this instrument, and no history is read.
#[tokio::test]
async fn a_ticker_the_exchange_names_for_another_security_is_not_followed() {
    let instrument = InstrumentId::new_random();
    let (services, source) =
        instance(QueueSource::new(), Some((instrument, Some("SPBRU"), None))).await;
    services
        .directory
        .record_alias(AliasUpsert {
            namespace: AliasNamespace::Isin,
            value: "RU000OTHER001".to_owned(),
            instrument,
            interval: AliasInterval {
                valid_from: date!(2020 - 01 - 01),
                valid_to: None,
            },
            source: SourceId::new_random(),
        })
        .await
        .expect("isin alias");
    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(shares()));

    let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;
    assert!(results.is_empty(), "no series was followed: {results:?}");
    assert_eq!(source.count("/iss/history"), 0);
}

/// A sheet the instance missed while it was down is fetched by the run that
/// follows, not skipped by a coverage claim.
#[tokio::test]
async fn a_missed_sheet_is_fetched_by_the_next_day() {
    let (services, source) = instance(QueueSource::new(), None).await;
    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(vec![MarketSeries::CbrDaily]));

    let first = scheduler.tick(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(first[0].as_ref().expect("the sheet").status(), "succeeded");
    let published = source.urls().len();
    assert!(
        published > 1,
        "the first run fetches its padding: {published}"
    );

    source.refuse_daily(date!(2026 - 08 - 27), 500);
    let missed = scheduler.tick(slot(date!(2026 - 08 - 27))).await;
    assert_eq!(missed.len(), 2, "{missed:?}");
    let missed = missed[0].as_ref().expect("a refusal is an answer").status();
    assert_eq!(missed, "partial");

    source.allow_daily(date!(2026 - 08 - 27));
    let next = scheduler.tick(slot(date!(2026 - 08 - 28))).await;
    assert_eq!(next.len(), 2, "{next:?}");
    assert_eq!(next[0].as_ref().expect("the sheet").status(), "succeeded");
    let asked: Vec<Date> = source
        .urls()
        .iter()
        .filter(|url| url.contains("/scripts/XML_daily.asp"))
        .map(|url| requested_day(url))
        .collect();
    assert_eq!(
        &asked[asked.len() - 2..],
        &[date!(2026 - 08 - 27), date!(2026 - 08 - 28)],
        "the day that answered nothing is asked for again, then the current one"
    );
}

/// The source answers a date it holds no sheet for with an earlier sheet, and
/// a later one settles the day: the queue keeps following instead of marking
/// the day covered, and it never stalls on the day that had no sheet.
#[tokio::test]
async fn a_holiday_settles_when_a_later_sheet_exists() {
    let (services, source) = instance(QueueSource::new(), None).await;
    let scheduler = MarketScheduler::new(services);
    scheduler.set_plan(plan(vec![MarketSeries::CbrDaily]));

    let first = scheduler.tick(slot(date!(2026 - 08 - 26))).await;
    assert_eq!(first[0].as_ref().expect("the sheet").status(), "succeeded");

    // Thursday has no sheet of its own: the source answers Wednesday's.
    source.sheet_dated(date!(2026 - 08 - 27), date!(2026 - 08 - 26));
    let holiday = scheduler.tick(slot(date!(2026 - 08 - 27))).await;
    let holiday = holiday[0].as_ref().expect("an answer");
    assert_eq!(
        holiday.status(),
        "succeeded",
        "the source answered Thursday with the sheet it holds in effect"
    );
    assert_eq!(holiday.rows, 0, "the earlier sheet is not published again");

    // Friday's own sheet settles Thursday, so the queue covers through Friday
    // and does not stall on the day that had no sheet.
    let next = scheduler.tick(slot(date!(2026 - 08 - 28))).await;
    assert_eq!(next.len(), 2, "{next:?}");
    assert_eq!(next[0].as_ref().expect("the sheet").status(), "succeeded");
    let asked: Vec<Date> = source
        .urls()
        .iter()
        .filter(|url| url.contains("/scripts/XML_daily.asp"))
        .map(|url| requested_day(url))
        .collect();
    assert_eq!(
        &asked[asked.len() - 2..],
        &[date!(2026 - 08 - 27), date!(2026 - 08 - 28)],
        "the day that had no sheet is asked again, then the current one"
    );
}

/// A shutdown that arrives during a pass stops the queue from taking the next
/// target; the one under way is not interrupted.
#[tokio::test]
async fn a_shutdown_stops_the_queue_before_the_next_target() {
    let instrument = InstrumentId::new_random();
    let (services, source) = instance(
        QueueSource::new(),
        Some((instrument, Some("TQBR"), Some("SBER"))),
    )
    .await;
    let scheduler = Arc::new(MarketScheduler::new(services));
    let mut series = shares();
    series.push(MarketSeries::CbrKeyRate);
    scheduler.set_plan(plan(series));
    let stopping = scheduler.clone();
    // The pass is stopped while its first target is being read: the exchange's
    // board list is part of preparing that target, so the hook waits for the
    // history request that belongs to the run itself.
    source.on_request(Arc::new(move |url: &str| {
        if url.contains("/iss/history") {
            stopping.stop();
        }
    }));

    let results = scheduler.tick(slot(date!(2026 - 08 - 26))).await;

    assert_eq!(
        results.len(),
        1,
        "the pass stopped with its first target: {results:?}"
    );
    assert_eq!(source.count("/iss/history"), 1);
    assert_eq!(
        source.count("DailyInfo"),
        0,
        "a stopping queue does not open the next source"
    );

    // Once stopped, no further pass is taken at all.
    let after = scheduler.tick(slot(date!(2026 - 08 - 27))).await;
    assert!(after.is_empty(), "{after:?}");
    // The board list and the history read of the one target that got to run.
    assert_eq!(source.total(), 2);
}
