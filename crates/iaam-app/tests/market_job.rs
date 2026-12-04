//! The daily market job keeps its pace when its source fails: the day's
//! attempt was made, and the next one is tomorrow, not the scheduler's next
//! minute. The attempt is not a publication, though: tomorrow's window still
//! reaches back to the history nobody has yet.
//!
//! The source is a fake port, so nothing here sleeps or touches the network.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::jobs::MarketSyncJob;
use iaam_app::ports::{Clock, OutboundHttp, OutboundResponse};
use iaam_app::sync::MarketSource;
use iaam_http::HttpRequest;
use iaam_store::SqliteStore;
use time::macros::{date, datetime};

struct FixedClock(time::Date);

impl Clock for FixedClock {
    fn today(&self) -> time::Date {
        self.0
    }
}

/// A source that answers every request with the same refusal and counts
/// the requests it was sent.
struct FailingSource {
    refusal: fn() -> AppError,
    sent: Arc<AtomicUsize>,
    /// The URLs asked for, so a test can read the range each attempt covered.
    asked: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl OutboundHttp for FailingSource {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        self.asked.lock().expect("request log").push(
            request
                .body()
                .map(|body| body.payload().to_owned())
                .unwrap_or_else(|| request.url()),
        );
        Err((self.refusal)())
    }
}

fn unreachable() -> AppError {
    AppError::SourceUnreachable {
        origin: "cbr".to_owned(),
        detail: "failed 5 attempts".to_owned(),
        retry_after: Some(Duration::from_secs(30)),
    }
}

fn refused() -> AppError {
    AppError::SourceRefused {
        origin: "cbr".to_owned(),
        detail: "status 404".to_owned(),
    }
}

/// One job and the handles a test reads its traffic through.
type Fixture = (
    MarketSyncJob,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<String>>>,
    Arc<SqliteAdapter>,
);

fn job(refusal: fn() -> AppError) -> Fixture {
    let adapter = Arc::new(SqliteAdapter::new(
        SqliteStore::open_in_memory().expect("application database"),
    ));
    let mut services = AppServices::new(
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        adapter.clone(),
        Arc::new(FixedClock(date!(2026 - 08 - 26))),
    );
    let sent = Arc::new(AtomicUsize::new(0));
    let asked = Arc::new(Mutex::new(Vec::new()));
    services.http = Arc::new(FailingSource {
        refusal,
        sent: Arc::clone(&sent),
        asked: Arc::clone(&asked),
    });
    let job = MarketSyncJob::new(
        Arc::new(services),
        MarketSource::CbrKeyRate,
        date!(2026 - 01 - 15),
    );
    (job, sent, asked, adapter)
}

async fn keeps_its_daily_pace(refusal: fn() -> AppError) {
    let (job, sent, asked, _adapter) = job(refusal);

    let first = job.run_if_due(datetime!(2026-08-26 19:00 UTC)).await;
    let a_minute_later = job.run_if_due(datetime!(2026-08-26 19:01 UTC)).await;
    let late_that_day = job.run_if_due(datetime!(2026-08-26 23:59 UTC)).await;

    assert!(
        first.is_err(),
        "the failure reaches the scheduler: {first:?}"
    );
    assert!(
        matches!(a_minute_later, Ok(None)),
        "the job ran again the same day: {a_minute_later:?}"
    );
    assert!(matches!(late_that_day, Ok(None)), "{late_that_day:?}");
    assert_eq!(sent.load(Ordering::SeqCst), 1);
    // The attempt is spent; nothing was published.
    assert_eq!(job.state().attempted(), Some(date!(2026 - 08 - 26)));
    assert_eq!(job.state().last_run(), None);
    assert!(
        asked.lock().expect("request log")[0].contains("<fromDate>2026-01-08T00:00:00</fromDate>"),
        "the first attempt reaches back to the history: {asked:?}"
    );

    let next_day = job.run_if_due(datetime!(2026-08-27 19:00 UTC)).await;

    assert!(next_day.is_err(), "{next_day:?}");
    assert_eq!(sent.load(Ordering::SeqCst), 2, "the next day tries again");
    // A failed attempt must not shrink tomorrow's range to the correction
    // window: the history the instance still does not hold is asked for again.
    assert!(
        asked.lock().expect("request log")[1].contains("<fromDate>2026-01-08T00:00:00</fromDate>"),
        "the failed attempt cut the initial history: {asked:?}"
    );
}

#[tokio::test]
async fn an_unreachable_source_is_tried_again_tomorrow_not_next_minute() {
    keeps_its_daily_pace(unreachable).await;
}

#[tokio::test]
async fn a_refusing_source_is_tried_again_tomorrow_not_next_minute() {
    keeps_its_daily_pace(refused).await;
}

/// A series another run holds is not the day's answer: its lease is an
/// availability limit, and the same day tries again once it runs out.
#[tokio::test]
async fn a_series_another_run_holds_is_tried_again_the_same_day() {
    let (job, sent, _asked, adapter) = job(unreachable);
    let series = iaam_store::market::SeriesKey {
        source_id: "cbr".to_owned(),
        dataset: "key_rate".to_owned(),
        series_key: "key_rate".to_owned(),
    };
    let store: &dyn iaam_app::ports::Store = adapter.as_ref();
    let held_run = store
        .begin_market_run(
            series,
            date!(2026 - 01 - 15),
            date!(2026 - 08 - 26),
            time::OffsetDateTime::now_utc() + time::Duration::minutes(10),
        )
        .await
        .expect("the other run holds the series");

    let held = job.run_if_due(datetime!(2026-08-26 19:00 UTC)).await;

    assert!(
        matches!(held, Err(AppError::SyncInProgress { .. })),
        "{held:?}"
    );
    assert_eq!(sent.load(Ordering::SeqCst), 0, "no source was opened");
    assert_eq!(job.state().attempted(), None, "the attempt was not spent");
    assert_eq!(job.state().last_run(), None);

    // The other run finishes: the tick after it is worth making, and it is
    // the same day.
    let closing = held_run;
    store
        .transact(Box::new(move |tx: &mut dyn iaam_app::ports::StoreTx| {
            tx.finish_run(
                &closing,
                iaam_store::market::RunOutcome::Failed {
                    reason: "the other run gave up".to_owned(),
                },
                None,
            )?;
            Ok(Box::new(()) as iaam_app::ports::TxResult)
        }))
        .await
        .expect("the other run closed");

    let later = job.run_if_due(datetime!(2026-08-26 19:11 UTC)).await;

    assert!(later.is_err(), "{later:?}");
    assert_eq!(sent.load(Ordering::SeqCst), 1, "the same day tried again");
    assert_eq!(job.state().attempted(), Some(date!(2026 - 08 - 26)));
}
