//! Synchronisation of issue terms: unknown information reaches the database as unknown.

use std::sync::Mutex;

use async_trait::async_trait;
use iaam_app::error::AppError;
use iaam_app::ports::{OutboundHttp, OutboundResponse};
use iaam_app::scenarios::schedule::{SOURCE_ID, sync_issue_terms};
use iaam_core::ids::InstrumentId;
use iaam_core::instrument::{CurrencyRoles, InstrumentKind};
use iaam_core::money::CurrencyCode;
use iaam_http::HttpRequest;
use iaam_store::SqliteStore;
use iaam_store::market_source_codes::SourceCodeEntry;
use iaam_store::reference::InstrumentRecord;

const DESCRIPTION: &str = r#"{
  "description": {
    "columns": ["name", "title", "value"],
    "data": [
      ["MATDATE", "Дата погашения", "2036-02-06"],
      ["INITIALFACEVALUE", "Первоначальная номинальная стоимость", "1000"],
      ["FACEVALUE", "Номинальная стоимость", "375"],
      ["FACEUNIT", "Валюта номинала", "SUR"],
      ["COUPONFREQUENCY", "Периодичность выплаты купона в год", "2"],
      ["HASDEFAULT", "Допущен дефолт", "0"],
      ["HASTECHNICALDEFAULT", "Допущен технический дефолт", "1"]
    ]
  }
}"#;

struct Body(&'static str, Mutex<Vec<String>>);

#[async_trait]
impl OutboundHttp for Body {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        self.1.lock().expect("log").push(request.url());
        Ok(OutboundResponse {
            status: 200,
            body: self.0.as_bytes().to_vec(),
            raw_hash: "hash-terms".to_owned(),
        })
    }
}

fn store() -> (SqliteStore, InstrumentId) {
    let mut store = SqliteStore::open_in_memory().expect("in-memory database");
    let instrument = InstrumentId::new_random();
    store
        .upsert_instrument(&InstrumentRecord {
            id: instrument,
            kind: Some(InstrumentKind::Bond),
            symbol: "SU46020RMFS2".to_owned(),
            title: "OFZ 46020".to_owned(),
            currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
            lineage: None,
            metadata: None,
            blocked_tca_flag: false,
        })
        .expect("instrument created");
    store
        .extend_market_source_codes(
            SOURCE_ID,
            "source profile 2026-08-27",
            &[SourceCodeEntry {
                domain: "currency".to_owned(),
                source_code: "SUR".to_owned(),
                meaning: "RUB".to_owned(),
            }],
        )
        .expect("dictionary populated");
    (store, instrument)
}

#[tokio::test]
async fn unknown_day_count_reaches_the_database_as_null() {
    // The source provides neither a day-count basis nor a calendar. The default
    // would produce a plausibly incorrect accrued coupon interest that no test
    // using a bond with a whole number of periods would reveal.
    let (mut store, instrument) = store();
    let transport = Body(DESCRIPTION, Mutex::new(Vec::new()));
    sync_issue_terms(&mut store, &transport, instrument, "SU46020RMFS2")
        .await
        .expect("term synchronisation");

    let terms = store
        .issue_terms_at_or_before(
            &instrument.inner().to_string(),
            SOURCE_ID,
            "2100-01-01T00:00:00Z",
        )
        .expect("read")
        .expect("terms found");
    assert_eq!(terms.day_count, None);
    assert_eq!(terms.calendar, None);
    assert_eq!(terms.effective_from, None);
}

#[tokio::test]
async fn the_source_currency_code_is_stored_verbatim() {
    // SUR here and RUB in the schedule are two codes used by the same source for the same
    // currency. The source code is stored and translated by the dictionary.
    let (mut store, instrument) = store();
    let transport = Body(DESCRIPTION, Mutex::new(Vec::new()));
    sync_issue_terms(&mut store, &transport, instrument, "SU46020RMFS2")
        .await
        .expect("term synchronisation");
    let terms = store
        .issue_terms_at_or_before(
            &instrument.inner().to_string(),
            SOURCE_ID,
            "2100-01-01T00:00:00Z",
        )
        .expect("read")
        .expect("terms found");
    assert_eq!(terms.face_currency_code.as_deref(), Some("SUR"));
}

#[tokio::test]
async fn both_default_flags_survive_the_trip() {
    // A declared default makes the future schedule unreliable. Losing
    // the flag along the way means calculating the metric as though the payments
    // will be made.
    let (mut store, instrument) = store();
    let transport = Body(DESCRIPTION, Mutex::new(Vec::new()));
    sync_issue_terms(&mut store, &transport, instrument, "SU46020RMFS2")
        .await
        .expect("term synchronisation");
    let terms = store
        .issue_terms_at_or_before(
            &instrument.inner().to_string(),
            SOURCE_ID,
            "2100-01-01T00:00:00Z",
        )
        .expect("read")
        .expect("terms found");
    assert!(!terms.default_declared);
    assert!(terms.default_technical);
}

#[tokio::test]
async fn sync_issue_terms_updates_denomination_currency_and_rolls_back_atomically() {
    const USD_DESCRIPTION: &str = r#"{
  "description": {
    "columns": ["name", "title", "value"],
    "data": [
      ["MATDATE", "Дата погашения", "2028-06-24"],
      ["INITIALFACEVALUE", "Первоначальная номинальная стоимость", "1000"],
      ["FACEVALUE", "Номинальная стоимость", "1000"],
      ["FACEUNIT", "Валюта номинала", "USD"],
      ["COUPONFREQUENCY", "Периодичность выплаты купона в год", "2"],
      ["HASDEFAULT", "Допущен дефолт", "0"],
      ["HASTECHNICALDEFAULT", "Допущен технический дефолт", "0"]
    ]
  }
}"#;

    let (mut store, instrument) = store();
    store
        .extend_market_source_codes(
            SOURCE_ID,
            "source profile 2026-12-21",
            &[SourceCodeEntry {
                domain: "currency".to_owned(),
                source_code: "USD".to_owned(),
                meaning: "USD".to_owned(),
            }],
        )
        .expect("usd code added");
    store
        .connection()
        .execute_batch(
            "CREATE TRIGGER fail_denomination_update              BEFORE UPDATE OF denomination_currency ON instruments              BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .expect("trigger installed");
    let transport = Body(USD_DESCRIPTION, Mutex::new(Vec::new()));
    let err = sync_issue_terms(&mut store, &transport, instrument, "RU000TESTUSD")
        .await
        .expect_err("trigger failure must fail sync_issue_terms");
    assert!(
        err.to_string().contains("injected failure"),
        "unexpected error: {err}"
    );
    let terms = store
        .issue_terms_at_or_before(
            &instrument.inner().to_string(),
            SOURCE_ID,
            "2100-01-01T00:00:00Z",
        )
        .expect("read");
    assert!(
        terms.is_none(),
        "issue_terms write must roll back when denomination_currency update fails: {terms:?}"
    );
    assert_eq!(
        store
            .instrument(instrument)
            .expect("read instrument")
            .expect("instrument exists")
            .currencies,
        CurrencyRoles::uniform(CurrencyCode::Rub),
        "denomination_currency remains RUB after rollback"
    );

    store
        .connection()
        .execute_batch("DROP TRIGGER fail_denomination_update;")
        .expect("trigger removed");
    sync_issue_terms(&mut store, &transport, instrument, "RU000TESTUSD")
        .await
        .expect("sync succeeds without trigger");
    let terms = store
        .issue_terms_at_or_before(
            &instrument.inner().to_string(),
            SOURCE_ID,
            "2100-01-01T00:00:00Z",
        )
        .expect("read")
        .expect("terms stored");
    assert_eq!(terms.face_currency_code.as_deref(), Some("USD"));
    assert_eq!(
        store
            .instrument(instrument)
            .expect("read instrument")
            .expect("instrument exists")
            .currencies,
        CurrencyRoles {
            denomination: CurrencyCode::Usd,
            settlement: CurrencyCode::Rub,
            quote: CurrencyCode::Rub,
        }
    );
}
