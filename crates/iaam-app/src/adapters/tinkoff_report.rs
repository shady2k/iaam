//! Resolve only subminor trade payments from the broker's settled report.

use super::*;
use iaam_broker::tinkoff::{
    ReportRead, needs_report_payment, parse_broker_report_page, parse_broker_report_task,
    resolve_report_payment,
};

// The live broker rejects periods over 31 inclusive calendar days (30064).
const REPORT_PERIOD_DAYS: i64 = 31;
const REPORT_OPERATION_MARGIN_DAYS: i64 = 15;
// Also bound callers that have no sync deadline.
const REPORT_PENDING_RETRIES: u32 = 8;

#[derive(Default)]
pub(super) struct SettlementReport {
    pub rows: Vec<serde_json::Value>,
    pub windows: Vec<(Date, Date)>,
    pub refusals: HashMap<usize, String>,
}

/// Read near affected operations, rather than replaying the full sync history.
pub(super) fn report_windows(dates: &[Date], from: Date, to: Date) -> Vec<(Date, Date)> {
    let mut dates: Vec<_> = dates.to_vec();
    dates.sort_unstable();
    dates.dedup();
    let margin = time::Duration::days(REPORT_OPERATION_MARGIN_DAYS);
    let mut windows: Vec<(Date, Date)> = Vec::new();
    for date in dates {
        if windows.last().is_some_and(|(_, end)| date <= *end) {
            continue;
        }
        let (start, end) = if from <= date && date <= to {
            (
                date.saturating_sub(margin).max(from),
                date.saturating_add(margin).min(to),
            )
        } else {
            (date.saturating_sub(margin), date.saturating_add(margin))
        };
        if let Some((previous_start, previous_end)) = windows.last_mut()
            && start <= previous_end.saturating_add(time::Duration::days(1))
            && (end - *previous_start).whole_days() < REPORT_PERIOD_DAYS
        {
            *previous_end = end;
        } else {
            // Do not request overlapping dates twice when the next affected
            // operation lies just beyond the previous report window.
            let start = windows.last().map_or(start, |(_, previous_end)| {
                start.max(previous_end.saturating_add(time::Duration::days(1)))
            });
            windows.push((start, end));
        }
    }
    windows
}

fn split_report_period(from: Date, to: Date) -> Vec<(Date, Date)> {
    let mut windows = Vec::new();
    let mut start = from;
    while start <= to {
        let end = start
            .saturating_add(time::Duration::days(REPORT_PERIOD_DAYS - 1))
            .min(to);
        windows.push((start, end));
        if end == to {
            break;
        }
        start = end.saturating_add(time::Duration::days(1));
    }
    windows
}

fn poll_fits_deadline(deadline: Option<Instant>, delay: std::time::Duration) -> bool {
    deadline.is_none_or(|deadline| {
        deadline.saturating_duration_since(tokio::time::Instant::now().into_std()) > delay
    })
}

impl TinkoffChannel {
    pub(super) async fn resolve_report_payments(
        &self,
        operations: &mut [ChannelOperation],
        account: &str,
        from: Date,
        to: Date,
        context: BrokerRequestContext<'_>,
    ) -> Result<SettlementReport, BrokerError> {
        let dates: Vec<_> = operations
            .iter()
            .filter(|operation| needs_report_payment(operation))
            .filter_map(|operation| operation.date)
            .collect();
        let mut report = SettlementReport {
            windows: report_windows(&dates, from, to),
            ..SettlementReport::default()
        };
        tracing::debug!(
            phase = "resolve_report_payment", affected_dates = ?dates,
            window_count = report.windows.len(), windows = ?report.windows,
            "planned broker settlement report windows"
        );
        let mut completed = 0;
        for &window in &report.windows {
            match self
                .read_report_window(account, window, context, false, ReportRead::Fresh)
                .await
            {
                Ok(window_rows) => {
                    report.rows.extend(window_rows);
                    completed += 1;
                }
                Err(BrokerError::Refused { .. } | BrokerError::Unparsable { .. }) => {
                    tracing::warn!(
                        phase = "resolve_report_payment",
                        "broker report unavailable; subminor payments remain refused"
                    );
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        for (index, operation) in operations.iter_mut().enumerate() {
            if !needs_report_payment(operation) {
                continue;
            }
            let evidence = if operation.date.is_some_and(|date| {
                report.windows[..completed]
                    .iter()
                    .any(|&(from, to)| from <= date && date <= to)
            }) {
                resolve_report_payment(operation, &report.rows)
            } else {
                Err("settlement report for the trade date is unavailable or incomplete".to_owned())
            };
            match evidence {
                Ok(mut resolved) => {
                    resolved
                        .instrument_uid
                        .clone_from(&operation.instrument_uid);
                    *operation = resolved;
                }
                Err(reason) => {
                    tracing::warn!(
                        phase = "resolve_report_payment",
                        operation_id = operation.operation_id,
                        reason,
                        "trade payment remains refused"
                    );
                    report.refusals.insert(index, reason);
                }
            }
        }
        Ok(report)
    }

    pub(super) async fn read_settlement_report(
        &self,
        account: &str,
        from: Date,
        to: Date,
        context: BrokerRequestContext<'_>,
    ) -> Result<Vec<serde_json::Value>, BrokerError> {
        let mut rows = Vec::new();
        for (from, to) in split_report_period(from, to) {
            rows.extend(
                self.read_report_window(account, (from, to), context, false, ReportRead::Cached)
                    .await?,
            );
        }
        Ok(rows)
    }

    pub(super) async fn read_diagnostic_report(
        &self,
        account: &str,
        from: Date,
        to: Date,
        context: BrokerRequestContext<'_>,
    ) -> Result<Vec<serde_json::Value>, BrokerError> {
        let mut rows = Vec::new();
        for (from, to) in split_report_period(from, to) {
            rows.extend(
                self.read_report_window(account, (from, to), context, true, ReportRead::Cached)
                    .await?,
            );
        }
        Ok(rows)
    }

    async fn read_report_window(
        &self,
        account: &str,
        period: (Date, Date),
        context: BrokerRequestContext<'_>,
        diagnostic: bool,
        read: ReportRead,
    ) -> Result<Vec<serde_json::Value>, BrokerError> {
        let (from, to) = period;
        if (diagnostic
            && context.allowance.remaining() <= iaam_http::gateway::DIAGNOSTIC_REQUEST_RESERVE)
            || !self.client.wait_diagnostic_report(context.deadline).await
            || (diagnostic && !self.client.diagnostic_report_allowed().await)
        {
            tracing::debug!(
                phase = "broker_report", from = %from, to = %to,
                status = "skipped", reason = "low_rate_capacity_or_host_pause",
                "broker report deferred"
            );
            return Err(unparsable(
                "broker report deferred to preserve broker capacity".to_owned(),
            ));
        }
        tracing::debug!(
            phase = "broker_report", step = "generate",
            from = %from, to = %to, "requesting broker settlement report"
        );
        let response = self
            .client
            .generate_broker_report(
                account,
                (&rfc3339_midnight(from), &rfc3339_operation_end(to)),
                context.deadline,
                context.allowance,
                read,
            )
            .await;
        trace_report_response("generate", None, period, &response);
        let body = response.map_err(tinkoff_error)?;
        let task = parse_broker_report_task(&body).map_err(|error| {
            tracing::warn!(
                phase = "broker_report",
                step = "generate",
                failure = "task_parse",
                "broker report response could not be parsed"
            );
            parse_error(error)
        })?;
        let mut rows = Vec::new();
        let mut page_number = 0;
        let mut expected_count = None;
        loop {
            // 30058 is the published asynchronous-task-not-ready response.
            // The shared allowance and deadline apply to every poll, too.
            let mut polls = 0;
            let body = loop {
                if (diagnostic
                    && context.allowance.remaining()
                        <= iaam_http::gateway::DIAGNOSTIC_REQUEST_RESERVE)
                    || !self.client.wait_diagnostic_report(context.deadline).await
                    || (diagnostic && !self.client.diagnostic_report_allowed().await)
                {
                    tracing::debug!(
                        phase = "broker_report", from = %from, to = %to,
                        page = page_number, status = "skipped", reason = "low_rate_capacity_or_host_pause",
                        "broker report deferred"
                    );
                    return Err(unparsable(
                        "broker report deferred to preserve broker capacity".to_owned(),
                    ));
                }
                tracing::debug!(
                    phase = "broker_report", step = "get", page = page_number,
                    from = %from, to = %to,
                    "requesting broker settlement report page"
                );
                let response = self
                    .client
                    .get_broker_report(
                        &task,
                        page_number,
                        context.deadline,
                        context.allowance,
                        read,
                    )
                    .await;
                trace_report_response("get", Some(page_number), period, &response);
                match response {
                    Err(TinkoffError::UnexpectedStatus { status: 400, body })
                        if report_not_ready(&body) && polls < REPORT_PENDING_RETRIES =>
                    {
                        let delay = std::time::Duration::from_secs((1 << polls).min(30));
                        if !poll_fits_deadline(context.deadline, delay) {
                            tracing::debug!(
                                phase = "broker_report", step = "get",
                                from = %from, to = %to, page = page_number,
                                wait_ms = delay.as_millis(), reason = "sync_deadline_before_poll",
                                "broker report pending poll omitted"
                            );
                            return Err(unparsable(
                                "broker report pending past sync deadline".to_owned(),
                            ));
                        }
                        polls += 1;
                        tracing::debug!(
                            phase = "broker_report", step = "get",
                            from = %from, to = %to, page = page_number, poll = polls,
                            wait_ms = delay.as_millis(), reason = "report_task_not_ready",
                            "broker report pending poll waits"
                        );
                        tokio::time::sleep(delay).await;
                    }
                    response => break response.map_err(tinkoff_error)?,
                }
            };
            let page = parse_broker_report_page(&body).map_err(|error| {
                tracing::warn!(
                    phase = "broker_report",
                    step = "get",
                    page = page_number,
                    failure = "page_parse",
                    "broker report response could not be parsed"
                );
                parse_error(error)
            })?;
            if page.page != page_number
                || page.pages_count < 0
                || expected_count.is_some_and(|count| count != page.items_count)
            {
                tracing::warn!(
                    phase = "broker_report",
                    step = "get",
                    page = page_number,
                    failure = "pagination_metadata_changed",
                    "broker report pagination invalid"
                );
                return Err(unparsable(
                    "broker report pagination metadata changed".to_owned(),
                ));
            }
            tracing::debug!(
                phase = "broker_report", step = "get", from = %from, to = %to,
                page = page_number, received_rows = page.broker_report.len(),
                "broker report page received"
            );
            expected_count = Some(page.items_count);
            let empty = page.broker_report.is_empty();
            rows.extend(page.broker_report);
            if rows.len() == page.items_count {
                tracing::debug!(
                    phase = "broker_report", from = %from, to = %to,
                    received_rows = rows.len(), "broker report window complete"
                );
                return Ok(rows);
            }
            if empty || rows.len() > page.items_count || page_number >= page.pages_count {
                tracing::warn!(
                    phase = "broker_report",
                    step = "get",
                    page = page_number,
                    failure = "incomplete",
                    received_rows = rows.len(),
                    expected_rows = page.items_count,
                    "broker report pagination invalid"
                );
                return Err(unparsable("broker report is incomplete".to_owned()));
            }
            page_number += 1;
        }
    }
}

/// Select only the gateway's documented error code; never its body and never
/// its message. The code is the machine-readable part a log may print; the
/// message is the broker's own prose, which may name the account or describe
/// the report, so it stays in the response the adapter parses and out of every
/// line an operator reads.
fn report_error_code(body: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    value
        .get("code")
        .or_else(|| value.get("error_code"))
        .and_then(|code| {
            code.as_str()
                .map(str::to_owned)
                .or_else(|| code.as_u64().map(|code| code.to_string()))
        })
}

/// One report call's line: the stage, the page, the range, the status and the
/// gateway's error code. Never the account number the report was asked for and
/// never the broker's message text: this path runs on every daily pass, and a
/// number or a response body in it is a number or a body in the log.
fn trace_report_response(
    step: &str,
    page: Option<i32>,
    (from, to): (Date, Date),
    response: &Result<String, TinkoffError>,
) {
    let (status, code) = match response {
        Ok(_) => (Some(200), None),
        Err(TinkoffError::UnexpectedStatus { status, body }) => {
            (Some(*status), report_error_code(body))
        }
        Err(TinkoffError::Unreachable { status, .. }) => (*status, None),
        Err(TinkoffError::InvalidToken) => (Some(401), None),
        Err(_) => (None, None),
    };
    let failure = match response {
        Ok(_) => None,
        Err(TinkoffError::UnexpectedStatus { .. }) => Some("unexpected_status"),
        Err(TinkoffError::Unreachable { .. }) => Some("unreachable"),
        Err(TinkoffError::RequestCeiling { .. }) => Some("request_ceiling"),
        Err(TinkoffError::InvalidToken) => Some("invalid_token"),
        Err(TinkoffError::MethodUnavailable { .. }) => Some("method_unavailable"),
        Err(TinkoffError::PartialResponse) => Some("partial_response"),
        Err(TinkoffError::MalformedResponse) => Some("malformed_response"),
        Err(TinkoffError::RequestSerialization) => Some("request_serialization"),
        Err(TinkoffError::Transport(_)) => Some("transport"),
        Err(TinkoffError::Gateway(_)) => Some("gateway"),
    };
    macro_rules! trace_response {
        ($level:ident) => {
            tracing::$level!(
                phase = "broker_report",
                step,
                page,
                from = %from,
                to = %to,
                status,
                broker_error_code = code.as_deref(),
                succeeded = response.is_ok(),
                failure,
                "broker settlement report response"
            );
        };
    }
    let pending = matches!(response,
        Err(TinkoffError::UnexpectedStatus { status: 400, body }) if report_not_ready(body)
    );
    if response.is_ok() || pending {
        trace_response!(debug);
    } else {
        trace_response!(warn);
    }
}

fn report_not_ready(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let code_is = |expected: u64| {
        ["code", "error_code"].iter().any(|field| {
            value.get(field).is_some_and(|code| {
                code.as_u64() == Some(expected)
                    || code.as_str().and_then(|code| code.parse::<u64>().ok()) == Some(expected)
            })
        })
    };
    code_is(30058)
        || (code_is(3)
            && ["message", "description"].iter().any(|field| {
                matches!(
                    value.get(field).and_then(serde_json::Value::as_str),
                    Some(
                        "30058"
                            | "Task not completed yet, please try again later"
                            | "Task not completed yet, please try again later."
                    )
                )
            }))
}

#[cfg(test)]
mod tests {
    use super::super::fake::{self, Answer};
    use super::*;
    use iaam_broker::credentials::{Key, open, seal};
    use iaam_broker::environment::Environment;
    use tracing::instrument::WithSubscriber;

    #[derive(Clone, Default)]
    struct ReportLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for ReportLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("report log").extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn report_channel(gateway: Arc<dyn iaam_http::Outbound>) -> TinkoffChannel {
        let key = Key::from_bytes([5; 32]);
        let token = open(&key, &seal(&key, "invented-report-token")).expect("token");
        let store = iaam_store::SqliteStore::open_in_memory().expect("catalogue");
        TinkoffChannel::new(
            TinkoffClient::new(Environment::Prod, token, gateway),
            SourceId::new_random(),
            OperationKindDictionary::default(),
            Arc::new(crate::adapters::sqlite::SqliteAdapter::new(store)),
        )
    }

    #[tokio::test]
    async fn report_failure_logs_selected_gateway_fields_without_raw_payload() {
        let (gateway, requests, _) = fake::gateway(
            vec![Answer::status(
                400,
                r#"{"code":30064,"message":"Invented report failure","details":"private-extra","payment":{"units":"123"}}"#,
            )],
            None,
        );
        let channel = report_channel(gateway);
        let writer = ReportLog::default();
        let capture = writer.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .without_time()
            .with_writer(move || capture.clone())
            .finish();
        let allowance = iaam_http::RequestAllowance::new(8);
        let result = channel
            .read_settlement_report(
                "invented-report-account",
                time::macros::date!(2025 - 12 - 30),
                time::macros::date!(2026 - 01 - 02),
                BrokerRequestContext {
                    deadline: None,
                    allowance: &allowance,
                    known: &[],
                },
            )
            .with_subscriber(subscriber)
            .await;
        assert!(matches!(result, Err(BrokerError::Refused { .. })));
        assert_eq!(requests.lock().expect("requests").len(), 1);
        let logs = String::from_utf8(writer.0.lock().expect("report log").clone()).expect("UTF-8");
        for field in ["generate", "2025-12-30", "2026-01-02", "400", "30064"] {
            assert!(logs.contains(field), "missing {field}: {logs}");
        }
        // The account the report was asked for and the gateway's own message
        // are the broker's data: the line keeps the stage, the range, the
        // status and the published code, and leaves both out (iaam-fq7qb).
        for excluded in [
            "invented-report-account",
            "Invented report failure",
            "private-extra",
            "payment",
            "invented-report-token",
        ] {
            assert!(!logs.contains(excluded), "leaked {excluded}: {logs}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pending_report_polls_wait_and_stop_at_the_retry_bound() {
        let (gateway, requests, _) = fake::gateway(
            vec![Answer::status(
                200,
                r#"{"generateBrokerReportResponse":{"taskId":"invented-task"}}"#,
            )],
            Some(Answer::status(400, r#"{"code":30058}"#)),
        );
        let channel = report_channel(gateway);
        let allowance = iaam_http::RequestAllowance::new(16);
        let start = tokio::time::Instant::now();
        let result = channel
            .read_settlement_report(
                "invented-report-account",
                time::macros::date!(2026 - 01 - 01),
                time::macros::date!(2026 - 01 - 02),
                BrokerRequestContext {
                    deadline: None,
                    allowance: &allowance,
                    known: &[],
                },
            )
            .await;
        assert!(matches!(result, Err(BrokerError::Refused { .. })));
        assert_eq!(requests.lock().expect("requests").len(), 10);
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(121));
    }

    #[tokio::test]
    async fn both_report_uses_wait_for_the_method_reset() {
        for diagnostic in [false, true] {
            let mut generated = Answer::status(
                200,
                r#"{"generateBrokerReportResponse":{"taskId":"invented-task"}}"#,
            );
            generated.remaining = Some(0);
            generated.reset = Some(std::time::Duration::from_secs(7));
            let mut answers = vec![
                generated,
                Answer::status(
                    200,
                    r#"{"getBrokerReportResponse":{"brokerReport":[],"itemsCount":0,"pagesCount":0,"page":0}}"#,
                ),
            ];
            if diagnostic {
                answers.insert(0, Answer::status(200, "{}"));
            }
            let (gateway, requests, clock) = fake::gateway(answers, None);
            let channel = report_channel(gateway);
            if diagnostic {
                channel
                    .client
                    .get_accounts(&iaam_http::RequestAllowance::new(16))
                    .await
                    .unwrap();
                requests.lock().unwrap().clear();
            }
            let allowance = iaam_http::RequestAllowance::new(16);
            let rows = channel
                .read_report_window(
                    "invented-report-account",
                    (
                        time::macros::date!(2026 - 01 - 01),
                        time::macros::date!(2026 - 01 - 02),
                    ),
                    BrokerRequestContext {
                        deadline: None,
                        allowance: &allowance,
                        known: &[],
                    },
                    diagnostic,
                    ReportRead::Cached,
                )
                .await
                .expect("report after method reset");
            assert!(rows.is_empty());
            assert_eq!(requests.lock().expect("requests").len(), 2);
            assert!(
                clock
                    .slept()
                    .iter()
                    .any(|wait| *wait >= std::time::Duration::from_secs(7))
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pending_report_does_not_wait_past_the_original_deadline() {
        let start = tokio::time::Instant::now();
        assert!(!poll_fits_deadline(
            Some(start.into_std() + std::time::Duration::from_millis(500)),
            std::time::Duration::from_secs(1),
        ));
        assert_eq!(start.elapsed(), std::time::Duration::ZERO);
        assert!(!poll_fits_deadline(
            Some(start.into_std()),
            std::time::Duration::from_secs(1)
        ));
        assert!(poll_fits_deadline(
            Some(start.into_std() + std::time::Duration::from_secs(2)),
            std::time::Duration::from_secs(1)
        ));
    }

    #[tokio::test]
    async fn settlement_report_splits_period_at_31_inclusive_days() {
        let mut answers = Vec::new();
        for _ in 0..3 {
            answers.push(Answer::status(
                200,
                r#"{"generateBrokerReportResponse":{"taskId":"invented-task"}}"#,
            ));
            answers.push(Answer::status(200,
                r#"{"getBrokerReportResponse":{"brokerReport":[],"itemsCount":0,"pagesCount":0,"page":0}}"#));
        }
        let (gateway, requests, _) = fake::gateway(answers, None);
        let channel = report_channel(gateway);
        let allowance = iaam_http::RequestAllowance::new(8);
        let from = time::macros::date!(2025 - 12 - 15);
        let to = time::macros::date!(2026 - 02 - 15);
        let rows = channel
            .read_settlement_report(
                "invented-report-account",
                from,
                to,
                BrokerRequestContext {
                    deadline: None,
                    allowance: &allowance,
                    known: &[],
                },
            )
            .await
            .expect("empty reports");
        assert!(rows.is_empty());
        let requests = requests.lock().expect("requests");
        let windows = split_report_period(from, to);
        assert_eq!(requests.len(), windows.len() * 2);
        for (request, (start, end)) in requests.iter().step_by(2).zip(windows) {
            assert!(request.contains(&rfc3339_midnight(start)));
            assert!(request.contains(&rfc3339_operation_end(end)));
            assert!((end - start).whole_days() < REPORT_PERIOD_DAYS);
        }
    }

    #[test]
    fn long_period_windows_cover_every_date_once_including_leap_day() {
        let from = time::macros::date!(2024 - 01 - 31);
        let to = time::macros::date!(2026 - 02 - 01);
        let windows = split_report_period(from, to);
        assert_eq!(windows.first().unwrap().0, from);
        assert_eq!(windows.last().unwrap().1, to);
        for &(start, end) in &windows {
            assert!((end - start).whole_days() < REPORT_PERIOD_DAYS);
        }
        for pair in windows.windows(2) {
            assert_eq!(pair[0].1.next_day().unwrap(), pair[1].0);
        }
    }

    #[test]
    fn affected_dates_reuse_nearby_windows_without_scanning_full_history() {
        use time::macros::date;
        let dates = [
            date!(2026 - 08 - 20),
            date!(2026 - 08 - 21),
            date!(2026 - 10 - 20),
        ];
        let windows = report_windows(&dates, date!(2020 - 01 - 01), date!(2026 - 11 - 01));
        assert_eq!(windows.len(), 2);
        for date in dates {
            assert!(
                windows
                    .iter()
                    .any(|(start, end)| *start <= date && date <= *end)
            );
        }
        for (start, end) in windows {
            assert!((end - start).whole_days() < REPORT_PERIOD_DAYS);
            assert!(start > date!(2026 - 01 - 01));
        }
        assert!(report_windows(&[], date!(2020 - 01 - 01), date!(2026 - 11 - 01)).is_empty());
    }

    #[test]
    fn operation_date_outside_sync_bounds_still_has_a_report_window() {
        use time::macros::date;
        let operation = date!(2026 - 08 - 20);
        let windows = report_windows(&[operation], date!(2026 - 09 - 01), date!(2026 - 09 - 30));
        assert_eq!(windows.len(), 1);
        assert!(windows[0].0 <= operation && operation <= windows[0].1);
        assert!((windows[0].1 - windows[0].0).whole_days() < REPORT_PERIOD_DAYS);
    }

    #[tokio::test]
    async fn settlement_payment_requests_only_the_affected_operation_window() {
        use time::macros::date;
        let body = serde_json::json!({"hasNext": false, "items": [{
            "cursor":"invented", "brokerAccountId":"invented", "id":"invented", "figi":"FIGI1",
            "date":"2026-08-20T10:00:00Z", "type":"OPERATION_TYPE_BUY", "state":"OPERATION_STATE_EXECUTED",
            "quantity":"92", "payment":{"currency":"rub", "units":"-173", "nano":-926000000},
            "tradesInfo":{"trades":[{"num":"trade-1", "date":"2026-08-20T10:00:00Z", "quantity":"92",
                "price":{"currency":"rub", "units":"1", "nano":890500000}}]}
        }]});
        let mut operations = parse_operations(&body.to_string()).unwrap().operations;
        assert!(needs_report_payment(&operations[0]));
        let (gateway, requests, _) = fake::gateway(
            vec![
                Answer::status(
                    200,
                    r#"{"generateBrokerReportResponse":{"taskId":"invented-task"}}"#,
                ),
                Answer::status(
                    200,
                    r#"{"getBrokerReportResponse":{"brokerReport":[],"itemsCount":0,"pagesCount":0,"page":0}}"#,
                ),
            ],
            None,
        );
        let channel = report_channel(gateway);
        let allowance = iaam_http::RequestAllowance::new(8);
        channel
            .resolve_report_payments(
                &mut operations,
                "invented",
                date!(2020 - 01 - 01),
                date!(2026 - 11 - 01),
                BrokerRequestContext {
                    deadline: None,
                    allowance: &allowance,
                    known: &[],
                },
            )
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let request: serde_json::Value = serde_json::from_str(&requests[0]).unwrap();
        let period = &request["generateBrokerReportRequest"];
        let start = OffsetDateTime::parse(
            period["from"].as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let end = OffsetDateTime::parse(
            period["to"].as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        assert!(end - start <= time::Duration::days(REPORT_PERIOD_DAYS));
        assert!(start.date() <= operations[0].date.unwrap());
        assert!(end.date() >= operations[0].date.unwrap());
        assert!(start.date() > date!(2026 - 01 - 01));
    }

    #[test]
    fn report_error_code_selects_only_the_published_code() {
        assert_eq!(
            report_error_code(r#"{"code":"30058","message":"Pending","details":"excluded"}"#),
            Some("30058".to_owned())
        );
        assert_eq!(report_error_code("invalid response"), None);
        assert_eq!(
            report_error_code(r#"{"errorCode":30064,"errorMessage":"not published fields"}"#),
            None
        );
    }

    #[test]
    fn only_report_pending_code_is_polled() {
        assert!(super::report_not_ready(r#"{"code":30058}"#));
        assert!(super::report_not_ready(r#"{"code":"30058"}"#));
        assert!(super::report_not_ready(
            r#"{"error_code":3,"message":"Task not completed yet, please try again later"}"#
        ));
        assert!(super::report_not_ready(
            r#"{"code":"3","message":"Task not completed yet, please try again later."}"#
        ));
        assert!(super::report_not_ready(r#"{"code":3,"message":"30058"}"#));
        assert!(super::report_not_ready(
            r#"{"error_code":3,"description":"Task not completed yet, please try again later"}"#
        ));
        assert!(super::report_not_ready(
            r#"{"code":3,"description":"Task not completed yet, please try again later."}"#
        ));
        assert!(!super::report_not_ready(
            r#"{"code":3,"description":"other failure"}"#
        ));
        assert!(!super::report_not_ready(
            r#"{"code":3,"message":"other failure"}"#
        ));
        assert!(!super::report_not_ready(
            r#"{"code":3,"message":"prefix Task not completed yet, please try again later"}"#
        ));
        assert!(!super::report_not_ready(
            r#"{"code":30059,"message":"Task not completed yet, please try again later"}"#
        ));
        assert!(!super::report_not_ready(r#"{"code":30059}"#));
        assert!(!super::report_not_ready("invalid"));
    }
}
