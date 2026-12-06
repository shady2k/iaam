use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use crate::credentials::BrokerToken;
use iaam_http::gateway::{Clock, SystemClock};
use iaam_http::{
    Destination, GatewayError, HttpRequest, Outbound, RequestAllowance, RequestBody, Secret,
};
use serde_json::Value;
use thiserror::Error;
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime, Time};

/// The limit one transactions request names (`TransactionsRequest.limit`
/// in the published contract). The contract publishes no maximum and no
/// continuation: an answer carrying exactly this many transactions may
/// continue past the page, so the fetched interval narrows until an
/// answer stays under the limit, and only a single day that still
/// reaches it is refused — never silently truncated.
const TRANSACTIONS_LIMIT: i32 = 1_000;

/// What Finam answers with when it names no other lifetime (it names none
/// today): the portal's FAQ states a session token lives 15 minutes
/// (https://api.finam.ru/getting-started/).
const SESSION_LIFETIME: Duration = Duration::from_secs(15 * 60);

/// A token with more than this left is reused; one at or inside the margin
/// is exchanged anew, so a call never starts on a token that dies under it.
const RENEW_BEFORE: Duration = Duration::from_secs(30);

/// HTTP access errors for the Finam Trade API.
///
/// No variant carries the token: a rejected body is kept with it hidden.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FinamError {
    /// The transport could not be set up — a client or a trust root this
    /// build could not construct. A fault of this build, not of Finam or the
    /// network: retrying meets the same fault.
    #[error("the transport to Finam could not be built: {reason}")]
    TransportNotBuilt { reason: String },
    /// Finam kept failing transiently, or the circuit to it is open; the same
    /// request may succeed after `retry_after`.
    #[error(
        "Finam is unavailable after {attempts} attempts (last status {status:?}); retry after {retry_after:?}"
    )]
    Unavailable {
        status: Option<u16>,
        attempts: u32,
        retry_after: Duration,
    },
    #[error("Finam token is invalid")]
    InvalidToken,
    #[error("unexpected HTTP status {status}: {body}")]
    UnexpectedStatus { status: u16, body: String },
    /// The gateway refused the call before sending it: its budget table has
    /// no row for Finam, which is a fault of this build, not of the request.
    #[error("the outbound gateway refused the Finam call: {reason}")]
    Gateway { reason: String },
    /// Another iaam process holds the endpoint's lifetime lock.
    #[error(
        "broker endpoint {endpoint} is owned by another iaam process; use that process or stop it before retrying"
    )]
    EndpointOwned { endpoint: &'static str },
    /// The process-level egress switch or the instance's tally refused before
    /// the transport. This is operational configuration, not an adapter bug.
    #[error("the Finam request cannot leave this machine: {reason}")]
    EgressRefused {
        reason: String,
        retry_after: Option<Duration>,
    },
    /// This sync has spent every request attempt it is allowed.
    #[error(
        "Finam request ceiling of {ceiling} attempts reached; the range is too long for one sync; narrow it and sync again"
    )]
    RequestCeiling { ceiling: u32 },
    /// The account id cannot be represented as one canonical API path segment.
    #[error(
        "Finam account id cannot be used in the account endpoint path; use a non-empty id other than . or .. without /, \\, %, ?, or #"
    )]
    InvalidAccountId,
    /// A symbol cannot be represented as one canonical API path segment.
    #[error(
        "Finam symbol cannot be used in the asset endpoint path; use a non-empty symbol other than . or .. without /, \\, %, ?, or #"
    )]
    InvalidSymbol,
    /// A single day's transactions answer reached the request's limit, and
    /// a single day cannot be split further: whether more transactions lie
    /// past the page cannot be proven from the wire, so the interval is
    /// refused rather than fetched truncated.
    #[error(
        "Finam transactions answer for a single day reached the request limit; the interval cannot be proven complete"
    )]
    PartialResponse,
    /// The requested trade window reached the page limit.
    #[error("Finam trade history reached the request limit; narrow the diagnostic date range")]
    PartialTradesResponse,
    #[error("successful response does not match the JSON schema")]
    MalformedResponse,
}

/// A session token of the Trade API, the moment it stops working, and the
/// moment it was issued — all read against the client's own clock.
#[derive(Clone)]
struct Session {
    token: Secret,
    expires_at: Instant,
    issued_at: Instant,
}

/// Finam HTTP client returning raw response bodies.
///
/// Every request goes through the process's one outbound gateway, which owns
/// the budget, the retries and the breaker; this client only describes the
/// request and classifies what comes back. The owner's secret travels once,
/// in the body of the exchange for a session token; every other call carries
/// that token, and never the secret on the wire — though each read also
/// binds the secret as the access identity its response-cache key is made
/// from, which the gateway digests and never sends.
pub struct FinamClient {
    token: BrokerToken,
    gateway: Arc<dyn Outbound>,
    /// What a session's `expires_at` reads against. The system clock in
    /// production; a fake a test can turn forward, so no test sleeps a
    /// session old.
    clock: Arc<dyn Clock>,
    /// The live session, while one is worth reusing.
    session: Mutex<Option<Session>>,
    /// The limit a transactions request names; the contract's `limit`,
    /// fixed for this build and narrowed around in tests.
    transactions_limit: i32,
    /// Serialises the exchange of the secret for a session token: of the
    /// simultaneous callers that found nothing live, the first through the
    /// gate exchanges and the rest reuse what it stored — Finam's own
    /// token manager makes a repeated start a no-op for the same reason.
    /// The cache lock above guards reads and stores only; the exchange
    /// itself is a network call and must not hold it.
    exchanging: tokio::sync::Mutex<()>,
}

impl FinamClient {
    /// Create a client over the shared gateway; the secret remains in a
    /// zeroizing wrapper.
    #[must_use]
    pub fn new(token: BrokerToken, gateway: Arc<dyn Outbound>) -> Self {
        Self::with_clock(token, gateway, Arc::new(SystemClock), TRANSACTIONS_LIMIT)
    }

    fn with_clock(
        token: BrokerToken,
        gateway: Arc<dyn Outbound>,
        clock: Arc<dyn Clock>,
        transactions_limit: i32,
    ) -> Self {
        Self {
            token,
            gateway,
            clock,
            session: Mutex::new(None),
            transactions_limit,
            exchanging: tokio::sync::Mutex::new(()),
        }
    }

    /// Return the raw body of the account's current portfolio, beside the
    /// moment the answer was observed: the transport's own stamp for a live
    /// answer, and the stored stamp of the first fetch for one served from
    /// the response cache. The moment lets a caller date the answer
    /// truthfully — a `Current` portfolio fetched yesterday and served
    /// today is still dated yesterday (`iaam-vg8te.1.1`). `None` when the
    /// transport gave no moment.
    pub async fn get_portfolio(
        &self,
        account_id: &str,
        allowance: &RequestAllowance,
    ) -> Result<(String, Option<SystemTime>), FinamError> {
        validate_account_id(account_id)?;
        self.get_account(account_id, "", &[], allowance).await
    }

    /// Return the raw body of the account's transactions for a whole
    /// interval, under the published contract: the request names a limit,
    /// and the answer is a bare repeated list with no continuation to
    /// follow. Completeness is proven by narrowing: an answer that reaches
    /// the limit may continue past the page, so the interval splits at its
    /// middle day and each half is asked again until every answer stays
    /// under the limit. A single day whose answer still reaches it has no
    /// smaller interval to ask, and is refused rather than truncated.
    ///
    /// iaam's date range is inclusive at both ends, Finam's
    /// `interval.start_time` inclusive and its `interval.end_time`
    /// exclusive ([`typeInterval` in Finam's generated
    /// contract](https://github.com/FinamWeb/finam-trade-api/blob/main/docs/swagger/api.swagger.json)):
    /// [from, to] is asked as the half-open instant range [from 00:00,
    /// (to + 1 day) 00:00). When an answer reaches the limit and the
    /// range splits, the halves meet exactly on the same instant and
    /// cover every moment of the interval exactly once between them.
    pub async fn get_transactions(
        &self,
        account_id: &str,
        from: Date,
        to: Date,
        allowance: &RequestAllowance,
    ) -> Result<String, FinamError> {
        validate_account_id(account_id)?;
        let transactions = self
            .transactions_interval(account_id, from, to, allowance)
            .await?;
        Ok(serde_json::json!({ "transactions": transactions }).to_string())
    }

    /// Read one short, inclusive UTC date range of trade history for contract inspection.
    /// A full page cannot establish coverage, so the caller must narrow the range.
    pub async fn get_trades(
        &self,
        account_id: &str,
        from: Date,
        to: Date,
        allowance: &RequestAllowance,
    ) -> Result<String, FinamError> {
        validate_account_id(account_id)?;
        if from > to {
            return Ok(serde_json::json!({ "trades": [] }).to_string());
        }
        let query = self.history_query(from, to)?;
        let (body, _) = self
            .get_account(account_id, "/trades", &query, allowance)
            .await?;
        let value: Value =
            serde_json::from_str(&body).map_err(|_| FinamError::MalformedResponse)?;
        let trades = value
            .get("trades")
            .and_then(Value::as_array)
            .ok_or(FinamError::MalformedResponse)?;
        if trades.len() >= usize::try_from(self.transactions_limit).unwrap_or(usize::MAX) {
            return Err(FinamError::PartialTradesResponse);
        }
        Ok(body)
    }

    /// The trades of one date interval, whole, as one JSON body with the
    /// endpoint's own `trades` list. The endpoint publishes the same limit
    /// and no continuation as the transactions endpoint, so the interval
    /// splits in halves exactly as [`Self::transactions_interval`] does and
    /// only a single day that still reaches the limit is refused.
    pub async fn get_trades_interval(
        &self,
        account_id: &str,
        from: Date,
        to: Date,
        allowance: &RequestAllowance,
    ) -> Result<String, FinamError> {
        validate_account_id(account_id)?;
        let trades = self
            .trades_interval(account_id, from, to, allowance)
            .await?;
        Ok(serde_json::json!({ "trades": trades }).to_string())
    }

    fn trades_interval<'a>(
        &'a self,
        account_id: &'a str,
        from: Date,
        to: Date,
        allowance: &'a RequestAllowance,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Value>, FinamError>> + Send + 'a>> {
        Box::pin(async move {
            if from > to {
                return Ok(Vec::new());
            }
            let trades = self.trades_page(account_id, from, to, allowance).await?;
            let limit = usize::try_from(self.transactions_limit).unwrap_or(usize::MAX);
            if trades.len() < limit {
                return Ok(trades);
            }
            let whole_days = (to - from).whole_days();
            if whole_days == 0 {
                return Err(FinamError::PartialTradesResponse);
            }
            let middle = from + time::Duration::days(whole_days / 2);
            let mut merged = self
                .trades_interval(account_id, from, middle, allowance)
                .await?;
            let after_middle = middle.next_day().ok_or(FinamError::PartialTradesResponse)?;
            let rest = self
                .trades_interval(account_id, after_middle, to, allowance)
                .await?;
            merged.extend(rest);
            Ok(merged)
        })
    }

    async fn trades_page(
        &self,
        account_id: &str,
        from: Date,
        to: Date,
        allowance: &RequestAllowance,
    ) -> Result<Vec<Value>, FinamError> {
        let query = self.history_query(from, to)?;
        let (body, _) = self
            .get_account(account_id, "/trades", &query, allowance)
            .await?;
        let value: Value =
            serde_json::from_str(&body).map_err(|_| FinamError::MalformedResponse)?;
        let trades = value
            .get("trades")
            .and_then(Value::as_array)
            .ok_or(FinamError::MalformedResponse)?;
        Ok(trades.clone())
    }

    /// Return the raw body of the asset's description (`GET
    /// /v1/assets/{symbol}`): the instrument as Finam itself names it, the
    /// ISIN among the fields. The symbol is sent exactly one path segment,
    /// `@` kept literal as RFC 3986 allows there; the optional
    /// `?account_id` the contract names is not sent, because the answer
    /// this channel reads — the ISIN — describes the instrument, not an
    /// account, and one answer then serves every account of the access.
    pub async fn get_asset(
        &self,
        symbol: &str,
        account_id: &str,
        allowance: &RequestAllowance,
    ) -> Result<String, FinamError> {
        validate_symbol(symbol)?;
        validate_account_id(account_id)?;
        let (body, _, _) = self
            .authorized(allowance, |token| {
                HttpRequest::get_with_symbol_path_segment(
                    Destination::FinamApi,
                    "/v1/assets/",
                    symbol,
                )
                // The live API answered a bare asset read with
                // `Invalid arguments: account_id`: the account scope is
                // required in prod however the docs call it optional
                // (found by the live walk, iaam-vg8te.1.3).
                .with_query("account_id", account_id)
                // The account scope rides the query, so the query is what a
                // logged line would print: the number is withheld from it the
                // same way the transaction route withholds its path segment.
                .with_private_query_value(account_id)
                .with_bare_token(token)
                .with_request_allowance(allowance.clone())
            })
            .await?;
        Ok(body)
    }

    /// The transactions of one date interval, whole. The recursion is
    /// boxed because it splits itself in two; its depth is the interval's
    /// day count halved down to one. The split keeps the coverage whole:
    /// the left half is [from, middle], the right [after middle, to], and
    /// since each is asked as [start 00:00, (end + 1 day) 00:00), the left
    /// half's end instant equals the right half's start — the halves
    /// cover every instant of the whole interval exactly once between
    /// them, the middle day included.
    fn transactions_interval<'a>(
        &'a self,
        account_id: &'a str,
        from: Date,
        to: Date,
        allowance: &'a RequestAllowance,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Value>, FinamError>> + Send + 'a>> {
        Box::pin(async move {
            if from > to {
                return Ok(Vec::new());
            }
            let transactions = self
                .transactions_page(account_id, from, to, allowance)
                .await?;
            let limit = usize::try_from(self.transactions_limit).unwrap_or(usize::MAX);
            if transactions.len() < limit {
                return Ok(transactions);
            }
            let whole_days = (to - from).whole_days();
            if whole_days == 0 {
                return Err(FinamError::PartialResponse);
            }
            let middle = from + time::Duration::days(whole_days / 2);
            let mut merged = self
                .transactions_interval(account_id, from, middle, allowance)
                .await?;
            let after_middle = middle.next_day().ok_or(FinamError::PartialResponse)?;
            let rest = self
                .transactions_interval(account_id, after_middle, to, allowance)
                .await?;
            merged.extend(rest);
            Ok(merged)
        })
    }

    /// One request of the interval fetch: the page the contract answers
    /// with, its transactions as the wire printed them. iaam's inclusive
    /// [from, to] goes on the wire as the half-open instant range
    /// [from 00:00, (to + 1 day) 00:00), because Finam's
    /// `interval.end_time` is exclusive — an end at midnight of `to`
    /// itself would leave the whole `to` day outside the request.
    async fn transactions_page(
        &self,
        account_id: &str,
        from: Date,
        to: Date,
        allowance: &RequestAllowance,
    ) -> Result<Vec<Value>, FinamError> {
        let query = self.history_query(from, to)?;
        let (body, _) = self
            .get_account(account_id, "/transactions", &query, allowance)
            .await?;
        let value: Value =
            serde_json::from_str(&body).map_err(|_| FinamError::MalformedResponse)?;
        let transactions = value
            .get("transactions")
            .and_then(Value::as_array)
            .ok_or(FinamError::MalformedResponse)?;
        Ok(transactions.clone())
    }

    fn history_query(
        &self,
        from: Date,
        to: Date,
    ) -> Result<[(&'static str, String); 3], FinamError> {
        let end = to.next_day().ok_or(FinamError::PartialResponse)?;
        Ok([
            ("interval.start_time", rfc3339_midnight(from)),
            ("interval.end_time", rfc3339_midnight(end)),
            ("limit", self.transactions_limit.to_string()),
        ])
    }

    /// The account ids the access sees, from `POST /v1/sessions/details`.
    pub async fn get_account_ids(
        &self,
        allowance: &RequestAllowance,
    ) -> Result<Vec<String>, FinamError> {
        let (body, _, token) = self
            .authorized(allowance, |token| {
                // The token rides the body only: the published contract gives
                // this method no Authorization header, unlike the data
                // methods. Reading twice changes nothing.
                HttpRequest::post(
                    Destination::FinamApi,
                    "/v1/sessions/details",
                    RequestBody::Json(serde_json::json!({ "token": token }).to_string()),
                )
                .with_request_allowance(allowance.clone())
                .with_redaction_word(token)
                .idempotent()
            })
            .await?;
        let value: Value =
            serde_json::from_str(&body).map_err(|_| FinamError::MalformedResponse)?;
        let ids = value
            .get("account_ids")
            .and_then(Value::as_array)
            .ok_or(FinamError::MalformedResponse)?;
        let ids: Vec<String> = ids
            .iter()
            .map(|id| {
                id.as_str()
                    .map(str::to_owned)
                    .ok_or(FinamError::MalformedResponse)
            })
            .collect::<Result<Vec<_>, _>>()?;
        // The answer describes the very token the call carried, so its
        // created/expires span is that token's true lifetime — applied only
        // after the answer has fully checked out, and only to the session
        // that still holds that token.
        if let Some(lifetime) = lifetime_of(&value) {
            self.correct_session_lifetime(token.expose(), lifetime);
        }
        Ok(ids)
    }

    /// Read the metadata published for one account, through the shared account request.
    pub async fn get_account_description(
        &self,
        account_id: &str,
        allowance: &RequestAllowance,
    ) -> Result<crate::BrokerAccountDescription, FinamError> {
        validate_account_id(account_id)?;
        let (body, _) = self.get_account(account_id, "", &[], allowance).await?;
        super::parse::parse_account_description(account_id, &body)
            .map_err(|_| FinamError::MalformedResponse)
    }

    /// Send a reading call over the session token: the body and the moment
    /// the answer was observed, as the authorized plumbing surfaced them.
    async fn get_account(
        &self,
        account_id: &str,
        suffix: &str,
        query: &[(&str, String)],
        allowance: &RequestAllowance,
    ) -> Result<(String, Option<SystemTime>), FinamError> {
        let query = query.to_vec();
        self.authorized(allowance, move |token| {
            // The account number is a private segment: it reaches the wire
            // and the policy check, but never the log of the call.
            let mut request = HttpRequest::get_with_private_path_segment(
                Destination::FinamApi,
                "/v1/accounts/",
                account_id,
                suffix,
            )
            .with_bare_token(token)
            .with_request_allowance(allowance.clone());
            for (key, value) in &query {
                request = request.with_query(key, value);
            }
            request
        })
        .await
        .map(|(body, observed_at, _)| (body, observed_at))
    }

    /// Send an authorized call: the session token is the bearer. The
    /// request also binds the owner's stable access identity — the
    /// long-lived broker secret — so the response cache keys the read on
    /// the access, not on the rotating session token: a renewed token
    /// does not re-send a read the same access already has cached. A 401
    /// to the session token is answered with one shared renewal and one
    /// retry; the second 401 is a refusal. Returns the body, the moment
    /// the finally-carried answer was observed, and the token that
    /// carried it.
    async fn authorized(
        &self,
        allowance: &RequestAllowance,
        build: impl Fn(&str) -> HttpRequest,
    ) -> Result<(String, Option<SystemTime>, Secret), FinamError> {
        let session = self.session(allowance).await?;
        let request = build(session.token.expose()).with_cache_identity(self.token.expose());
        let step = match self.raw(&request).await {
            Ok((body, observed_at)) => return Ok((body, observed_at, session.token.clone())),
            Err(step) => step,
        };
        if !step.is_unauthorized() {
            return Err(step.into_error(self.token.expose(), Some(session.token.expose())));
        }
        let fresh = self.renewed(&session, allowance).await?;
        let request = build(fresh.token.expose()).with_cache_identity(self.token.expose());
        match self.raw(&request).await {
            Ok((body, observed_at)) => Ok((body, observed_at, fresh.token.clone())),
            Err(step) => Err(step.into_error(self.token.expose(), Some(fresh.token.expose()))),
        }
    }

    /// The session to carry: the remembered one while it lives, else a
    /// fresh exchange. A caller that found nothing live queues on the
    /// exchange gate and looks once more before exchanging: of several
    /// simultaneous first calls, the first through the gate pays for the
    /// session and the rest reuse it.
    async fn session(&self, allowance: &RequestAllowance) -> Result<Session, FinamError> {
        if let Some(live) = self.live_session() {
            return Ok(live);
        }
        let _gate = self.exchanging.lock().await;
        if let Some(live) = self.live_session() {
            return Ok(live);
        }
        let fresh = self.exchange(allowance).await?;
        self.keep(fresh.clone());
        Ok(fresh)
    }

    /// The session to retry a refused call with: one renewal among every
    /// caller the refusal hit. The first through the gate exchanges; the
    /// rest find a live session that is not the refused one and carry it —
    /// a concurrent renewal has already replaced the token Finam rejected.
    async fn renewed(
        &self,
        refused: &Session,
        allowance: &RequestAllowance,
    ) -> Result<Session, FinamError> {
        let _gate = self.exchanging.lock().await;
        if let Some(live) = self.live_session() {
            if live.token.expose() != refused.token.expose() {
                return Ok(live);
            }
        }
        let fresh = self.exchange(allowance).await?;
        self.keep(fresh.clone());
        Ok(fresh)
    }

    /// The session cache, taken even through a poison.
    ///
    /// A panic while the lock is held poisons it, but the data it guards
    /// stays consistent — every writer stores one whole session — so the
    /// lock is recovered from rather than panicked on: one poisoned call
    /// must not take the channel down until the process restarts.
    fn cache(&self) -> MutexGuard<'_, Option<Session>> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The remembered session while it has more than the renewal margin
    /// left. The lock guards a read only: the exchange never happens under
    /// it.
    fn live_session(&self) -> Option<Session> {
        let guard = self.cache();
        let session = guard.as_ref()?;
        let left = session
            .expires_at
            .checked_duration_since(self.clock.now())?;
        (left > RENEW_BEFORE).then(|| session.clone())
    }

    /// Remember the fresh session unless a concurrent call already put a
    /// longer-lived one there.
    fn keep(&self, fresh: Session) {
        let mut guard = self.cache();
        if guard
            .as_ref()
            .is_none_or(|current| current.expires_at <= fresh.expires_at)
        {
            *guard = Some(fresh);
        }
    }
    /// Re-anchor the live session's end on the lifetime its details answer
    /// stated. The anchor stays the session's own issuance moment, so a
    /// correction moves only the end, and only on the client's clock. The
    /// answer names the token it described: a concurrent renewal may have
    /// replaced that session since, and a stranger's end is not ours to
    /// write.
    fn correct_session_lifetime(&self, token: &str, lifetime: Duration) {
        let mut guard = self.cache();
        if let Some(session) = guard.as_mut() {
            if session.token.expose() == token {
                session.expires_at = session.issued_at + lifetime;
            }
        }
    }

    /// Exchange the secret for a session token (`POST /v1/sessions`): the
    /// one call that carries the secret, in the body alone, as the method's
    /// page shows (https://api.finam.ru/docs/rest/authservice_auth.md/).
    /// The answer names the token and nothing else, so its lifetime is the
    /// documented one until a details answer corrects it. Minting a
    /// session has no effect on the account, so the gateway may repeat it
    /// like any read.
    async fn exchange(&self, allowance: &RequestAllowance) -> Result<Session, FinamError> {
        // The anchor precedes the send: Finam creates the token between
        // the request and the answer, so measuring its life from the
        // request can only renew early, never late.
        let issued_at = self.clock.now();
        let request = HttpRequest::post(
            Destination::FinamApi,
            "/v1/sessions",
            RequestBody::Json(serde_json::json!({ "secret": self.token.expose() }).to_string()),
        )
        .idempotent()
        .with_request_allowance(allowance.clone())
        .with_redaction_word(self.token.expose());
        let response = self
            .gateway
            .send(&request, None)
            .await
            .map_err(|error| classify_refusal(error, self.token.expose(), None))?;
        let value: Value =
            serde_json::from_slice(&response.body).map_err(|_| FinamError::MalformedResponse)?;
        let token = value
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if token.is_empty() {
            return Err(FinamError::MalformedResponse);
        }
        Ok(Session {
            token: Secret::new(token),
            issued_at,
            expires_at: issued_at + SESSION_LIFETIME,
        })
    }

    /// Send the request through the gateway and return its body beside the
    /// moment the answer was observed. The gateway stamps a live answer it
    /// accepted and a served one with the stored moment of its first fetch;
    /// the moment rides on here so a caller can date the answer by its own
    /// observation time (`iaam-vg8te.1.1`).
    async fn raw(&self, request: &HttpRequest) -> Result<(String, Option<SystemTime>), Step> {
        let response = self
            .gateway
            .send(request, None)
            .await
            .map_err(Step::Refused)?;
        let body = String::from_utf8(response.body).map_err(|_| Step::Malformed)?;
        Ok((body, response.observed_at))
    }
}

fn validate_account_id(account_id: &str) -> Result<(), FinamError> {
    if account_id.is_empty()
        || matches!(account_id, "." | "..")
        || account_id.contains(['/', '\\', '%', '?', '#'])
    {
        return Err(FinamError::InvalidAccountId);
    }
    Ok(())
}

/// The same one-segment rule the account ids keep, control characters
/// included: the symbol becomes one path segment of the asset read, and
/// the gateway's budget key refuses the same shapes on the raw path.
fn validate_symbol(symbol: &str) -> Result<(), FinamError> {
    if symbol.is_empty()
        || matches!(symbol, "." | "..")
        || symbol.contains(['/', '\\', '%', '?', '#'])
        || symbol.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(FinamError::InvalidSymbol);
    }
    Ok(())
}

/// What a sent call came back with, before Finam's meaning is laid over it.
enum Step {
    /// The gateway did not complete the call.
    Refused(GatewayError),
    /// The answer was not text; no meaning can be read from it.
    Malformed,
}

impl Step {
    /// Finam's meaning of the step, with every secret cut out of a kept body.
    fn into_error(self, secret: &str, token: Option<&str>) -> FinamError {
        match self {
            Self::Refused(error) => classify_refusal(error, secret, token),
            Self::Malformed => FinamError::MalformedResponse,
        }
    }

    /// Whether Finam refused the session token the call carried.
    fn is_unauthorized(&self) -> bool {
        matches!(
            self,
            Self::Refused(GatewayError::Rejected { status: 401, .. })
        )
    }
}

fn rfc3339_midnight(date: Date) -> String {
    OffsetDateTime::new_utc(date, Time::MIDNIGHT)
        .format(&Rfc3339)
        .unwrap_or_else(|_| format!("{date}T00:00:00Z"))
}

/// The lifetime a details answer states for the token it describes: the
/// span from `created_at` to `expires_at`, both RFC 3339. `None` when the
/// answer names either end unreadably — the documented lifetime stands.
fn lifetime_of(value: &Value) -> Option<Duration> {
    let created = OffsetDateTime::parse(value.get("created_at")?.as_str()?, &Rfc3339).ok()?;
    let expires = OffsetDateTime::parse(value.get("expires_at")?.as_str()?, &Rfc3339).ok()?;
    Duration::try_from(expires - created).ok()
}

/// Finam's meaning of a call the gateway did not complete. The refused body
/// is kept with every secret cut out: the session token (the gateway has
/// usually cut it already), then the owner's secret, which no layer before
/// this one knows to look for.
fn classify_refusal(error: GatewayError, secret: &str, token: Option<&str>) -> FinamError {
    if let GatewayError::BrokerEndpointOwned { endpoint, .. } = error {
        return FinamError::EndpointOwned { endpoint };
    }
    if error.is_broker_egress_refusal() {
        return FinamError::EgressRefused {
            reason: error.to_string(),
            retry_after: error.retry_after(),
        };
    }
    if let GatewayError::RequestCeiling { ceiling, .. } = error {
        return FinamError::RequestCeiling { ceiling };
    }
    if let Some(retry_after) = error.retry_after() {
        return FinamError::Unavailable {
            status: error.status(),
            attempts: error.attempts(),
            retry_after,
        };
    }
    match error {
        GatewayError::Rejected { status, body, .. } => {
            classify_rejection(status, body.as_bytes(), secret, token)
        }
        GatewayError::Transport { error, .. } => FinamError::TransportNotBuilt {
            reason: error.to_string(),
        },
        other => FinamError::Gateway {
            reason: other.to_string(),
        },
    }
}

/// Finam's meaning of a status the gateway would not retry.
fn classify_rejection(status: u16, body: &[u8], secret: &str, token: Option<&str>) -> FinamError {
    match status {
        401 | 403 => FinamError::InvalidToken,
        status => {
            let kept = String::from_utf8_lossy(body);
            let kept = redact_token(&kept, secret);
            let kept = redact_token(&kept, token.unwrap_or_default());
            FinamError::UnexpectedStatus { status, body: kept }
        }
    }
}
fn redact_token(body: &str, token: &str) -> String {
    if token.is_empty() {
        body.to_owned()
    } else {
        body.replace(token, "<token hidden>")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FinamClient, FinamError, RENEW_BEFORE, SESSION_LIFETIME, TRANSACTIONS_LIMIT,
        classify_rejection,
    };
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime};

    use iaam_http::gateway::{BUDGETS, Budget, Clock, MethodScope, Sleeper, Transport};
    use iaam_http::{
        Destination, Gateway, GatewayError, HttpError, HttpRequest, HttpResponse, RequestAllowance,
    };
    use time::format_description::well_known::Rfc3339;
    use time::macros::date;
    use time::{OffsetDateTime, Time};

    use super::classify_refusal;
    use crate::credentials::{Key, open, seal};

    /// The owner's secret, invented; the session tokens are invented too.
    const SECRET: &str = "finam-invented-secret";
    const JWT_ONE: &str = "invented.jwt.one";
    const JWT_TWO: &str = "invented.jwt.two";
    const JWT_THREE: &str = "invented.jwt.three";

    /// An exchange answer naming the given session token.
    fn session_answer(token: &str) -> String {
        format!(r#"{{"token":"{token}"}}"#)
    }

    /// A clock that moves only when something sleeps on it or a test turns
    /// it forward: no test sleeps for a session to grow old.
    struct FakeTime {
        now: Mutex<Instant>,
        slept: Mutex<Vec<Duration>>,
        wall: Mutex<SystemTime>,
    }

    impl FakeTime {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                now: Mutex::new(Instant::now()),
                slept: Mutex::new(Vec::new()),
                wall: Mutex::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)),
            })
        }

        fn slept(&self) -> Vec<Duration> {
            self.slept.lock().expect("sleeps").clone()
        }

        fn advance(&self, by: Duration) {
            *self.now.lock().expect("clock") += by;
        }
    }

    impl Clock for FakeTime {
        fn now(&self) -> Instant {
            *self.now.lock().expect("clock")
        }

        fn now_boot(&self) -> Result<iaam_http::gateway::BootTime, String> {
            let elapsed = self
                .wall
                .lock()
                .expect("wall clock")
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_err(|error| error.to_string())?;
            Ok(iaam_http::gateway::BootTime::new("test-boot", elapsed))
        }
    }

    impl Sleeper for FakeTime {
        fn sleep(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            self.slept.lock().expect("sleeps").push(delay);
            *self.now.lock().expect("clock") += delay;
            *self.wall.lock().expect("wall clock") += delay;
            Box::pin(async {})
        }
    }

    /// An endpoint that answers from a script, then with a default status,
    /// and remembers each request it received.
    struct Scripted {
        script: Mutex<VecDeque<Result<HttpResponse, HttpError>>>,
        default_status: u16,
        received: Mutex<Vec<HttpRequest>>,
    }

    impl Scripted {
        fn answering(default_status: u16) -> Self {
            Self {
                script: Mutex::new(VecDeque::new()),
                default_status,
                received: Mutex::new(Vec::new()),
            }
        }

        fn then(self, status: u16, body: &str) -> Self {
            self.script
                .lock()
                .expect("script")
                .push_back(Ok(response(status, body)));
            self
        }

        fn then_fault(self, fault: HttpError) -> Self {
            self.script.lock().expect("script").push_back(Err(fault));
            self
        }
    }

    /// The gateway owns its transport; the test keeps a second handle to see
    /// what reached the endpoint.
    struct Shared(Arc<Scripted>);

    impl Transport for Shared {
        async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
            let endpoint = &self.0;
            endpoint
                .received
                .lock()
                .expect("received")
                .push(request.clone());
            endpoint
                .script
                .lock()
                .expect("script")
                .pop_front()
                .unwrap_or_else(|| Ok(response(endpoint.default_status, "")))
        }
    }

    /// A Finam endpoint that makes every multi-day transactions answer full
    /// and every single-day answer complete. A long interval therefore keeps
    /// splitting without introducing a second pagination mechanism.
    #[derive(Default)]
    struct FullIntervals {
        received: Mutex<Vec<HttpRequest>>,
    }

    struct FullIntervalsTransport(Arc<FullIntervals>);

    impl Transport for FullIntervalsTransport {
        async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
            self.0
                .received
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request.clone());
            if request.url() == "https://api.finam.ru/v1/sessions" {
                return Ok(response(200, &session_answer(JWT_ONE)));
            }
            let (start, end) = asked_interval(&request.url());
            if end - start > time::Duration::days(1) {
                Ok(response(
                    200,
                    r#"{"transactions":[{"id":"full-interval"}]}"#,
                ))
            } else {
                Ok(response(200, r#"{"transactions":[]}"#))
            }
        }
    }

    /// The state behind a [`Driven`] endpoint: it remembers every request
    /// and answers by kind — the exchange with a fresh token each time, the
    /// data calls with a 401 for the first `refused` of them and `200 {}`
    /// after. A test of simultaneous callers must not depend on the order
    /// they reach the wire, so a positional script will not do.
    struct Counted {
        refused: usize,
        exchanges: AtomicUsize,
        data: AtomicUsize,
        received: Mutex<Vec<HttpRequest>>,
    }

    impl Counted {
        fn refusing_first(refused: usize) -> Self {
            Self {
                refused,
                exchanges: AtomicUsize::new(0),
                data: AtomicUsize::new(0),
                received: Mutex::new(Vec::new()),
            }
        }
    }

    /// The transport the gateway drives: the same instance the test reads
    /// back through.
    struct Driven(Arc<Counted>);

    impl Transport for Driven {
        async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
            // Yield once before answering: concurrent callers genuinely
            // overlap instead of one finishing before the other starts.
            tokio::task::yield_now().await;
            let endpoint = &self.0;
            endpoint
                .received
                .lock()
                .expect("received")
                .push(request.clone());
            if request.url() == "https://api.finam.ru/v1/sessions" {
                let n = endpoint.exchanges.fetch_add(1, Ordering::SeqCst);
                return Ok(response(
                    200,
                    &session_answer(&format!("invented.jwt.{}", n + 1)),
                ));
            }
            let n = endpoint.data.fetch_add(1, Ordering::SeqCst);
            if n < endpoint.refused {
                Ok(response(401, ""))
            } else {
                Ok(response(200, "{}"))
            }
        }
    }

    /// The first exchange mints `invented.jwt.1`, the renewal `.2`.
    const FIRST_TOKEN: &str = "invented.jwt.1";
    const RENEWED_TOKEN: &str = "invented.jwt.2";

    fn counted_client(endpoint: &Arc<Counted>) -> (Arc<FinamClient>, Arc<FakeTime>) {
        let time = FakeTime::new();
        let client = client_with_transport(
            BUDGETS,
            Driven(Arc::clone(endpoint)),
            &time,
            TRANSACTIONS_LIMIT,
        );
        (Arc::new(client), time)
    }

    /// Two callers of one client, run together on the single-thread test
    /// runtime: each parks at its first wire yield, so they truly overlap.
    async fn two_concurrent_calls(
        client: &Arc<FinamClient>,
    ) -> (Result<String, FinamError>, Result<String, FinamError>) {
        let first = {
            let client = Arc::clone(client);
            tokio::spawn(async move {
                client
                    .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
                    .await
                    .map(|(body, _)| body)
            })
        };
        let second = {
            let client = Arc::clone(client);
            tokio::spawn(async move {
                client
                    .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
                    .await
                    .map(|(body, _)| body)
            })
        };
        tokio::join!(async { first.await.expect("first task joins") }, async {
            second.await.expect("second task joins")
        },)
    }

    fn response(status: u16, body: &str) -> HttpResponse {
        HttpResponse {
            status,
            body: body.as_bytes().to_vec(),
            retry_after: None,
            ..Default::default()
        }
    }

    fn broker_egress_directory() -> std::path::PathBuf {
        static SEQUENCE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "iaam-broker-finam-test-{}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).expect("egress directory created");
        std::fs::write(
            directory.join("outbound-tally"),
            "iaam-outbound-tally-v4\ngeneration\t0\nboot\tfixture-boot\nhigh-water\t0\n",
        )
        .expect("initialized tally created");
        std::fs::write(directory.join("outbound-tally-generation"), "0\n")
            .expect("initialized generation created");
        directory
    }

    fn client_over(
        budgets: &'static [Budget],
        endpoint: &Arc<Scripted>,
    ) -> (FinamClient, Arc<FakeTime>) {
        client_with_limit(budgets, endpoint, TRANSACTIONS_LIMIT)
    }

    /// The same client, naming a smaller transactions limit: the contract's
    /// `limit` is a request field, and a scripted "page full" answer needs
    /// a page small enough to fill.
    fn client_with_limit(
        budgets: &'static [Budget],
        endpoint: &Arc<Scripted>,
        transactions_limit: i32,
    ) -> (FinamClient, Arc<FakeTime>) {
        let time = FakeTime::new();
        let client = client_with_transport(
            budgets,
            Shared(Arc::clone(endpoint)),
            &time,
            transactions_limit,
        );
        (client, time)
    }

    /// A client over a transport of the test's choosing, reading the same
    /// fake clock the gateway does; `new` keeps the system clock.
    fn client_with_transport(
        budgets: &'static [Budget],
        transport: impl Transport + 'static,
        time: &Arc<FakeTime>,
        transactions_limit: i32,
    ) -> FinamClient {
        let directory = broker_egress_directory();
        let gateway = Gateway::with_parts_in_directory(
            transport,
            budgets,
            Arc::clone(time) as Arc<dyn Clock>,
            Arc::clone(time) as Arc<dyn Sleeper>,
            iaam_http::BrokerEgress::On,
            &directory,
        )
        .expect("the budget table is valid");
        let key = Key::from_bytes([7; 32]);
        let secret = open(&key, &seal(&key, SECRET)).expect("an invented secret");
        FinamClient::with_clock(
            secret,
            Arc::new(gateway),
            Arc::clone(time) as Arc<dyn Clock>,
            transactions_limit,
        )
    }

    /// The transactions read names the broker's account number in its path.
    /// The request keeps that spelling for the wire and the policy check, and
    /// offers a logged route with the number withheld: the gateway, which
    /// logs every call, prints the second.
    #[tokio::test]
    async fn a_transactions_request_masks_the_account_number_only_in_its_logged_route() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, r#"{"transactions":[]}"#),
        );
        let (client, _time) = client_over(BUDGETS, &endpoint);

        client
            .get_transactions(
                "invented-account",
                date!(2026 - 03 - 01),
                date!(2026 - 03 - 01),
                &RequestAllowance::new(10),
            )
            .await
            .expect("an empty transactions answer");

        let received = endpoint.received.lock().expect("received").clone();
        let transactions = received
            .iter()
            .find(|request| request.path().contains("/transactions"))
            .expect("the transactions request reached the transport");
        assert!(
            transactions.url().contains("invented%2Daccount")
                && transactions.url().contains("/transactions"),
            "the wire keeps the broker's number: {}",
            transactions.url()
        );
        assert!(
            transactions
                .logged_url()
                .contains("/v1/accounts/<redacted>/transactions"),
            "the logged route withholds it: {}",
            transactions.logged_url()
        );
        assert!(!transactions.logged_url().contains("invented-account"));
        assert_eq!(
            transactions.path(),
            "/v1/accounts/invented-account/transactions",
            "the policy check still sees the real path"
        );
    }

    #[tokio::test]
    async fn trade_history_refuses_a_full_page_instead_of_claiming_coverage() {
        let page = serde_json::json!({"trades": vec![serde_json::json!({}); 1_000]}).to_string();
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, &page),
        );
        let (client, _time) = client_over(BUDGETS, &endpoint);
        assert_eq!(
            client
                .get_trades(
                    "invented-account",
                    date!(2026 - 03 - 01),
                    date!(2026 - 03 - 01),
                    &RequestAllowance::new(10),
                )
                .await,
            Err(FinamError::PartialTradesResponse)
        );
    }

    /// A trades endpoint whose multi-day answers fill the page and whose
    /// single-day answers do not: the interval must split down to days and
    /// merge every day exactly once.
    struct SplitTrades;

    impl Transport for SplitTrades {
        async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
            if request.url() == "https://api.finam.ru/v1/sessions" {
                return Ok(response(200, &session_answer(JWT_ONE)));
            }
            let (start, end) = asked_interval(&request.url());
            let trades = if (end - start).whole_days() == 1 {
                serde_json::json!({
                    "trades": [{ "trade_id": format!("day-{}", start.date()) }]
                })
            } else {
                serde_json::json!({
                    "trades": [
                        { "trade_id": "page-left" },
                        { "trade_id": "page-right" },
                    ]
                })
            };
            Ok(response(200, &trades.to_string()))
        }
    }

    /// A trades answer that always fills the page, whatever the interval.
    struct FullTrades;

    impl Transport for FullTrades {
        async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
            if request.url() == "https://api.finam.ru/v1/sessions" {
                return Ok(response(200, &session_answer(JWT_ONE)));
            }
            let trades = serde_json::json!({
                "trades": [
                    { "trade_id": "page-left" },
                    { "trade_id": "page-right" },
                ]
            });
            Ok(response(200, &trades.to_string()))
        }
    }

    #[tokio::test]
    async fn trade_history_splits_a_full_page_and_keeps_every_day_once() {
        let time = FakeTime::new();
        let client = client_with_transport(BUDGETS, SplitTrades, &time, 2);
        let body = client
            .get_trades_interval(
                "Main",
                date!(2024 - 01 - 01),
                date!(2024 - 01 - 03),
                &iaam_http::RequestAllowance::new(20),
            )
            .await
            .expect("the interval splits down to days");

        let merged: serde_json::Value = serde_json::from_str(&body).expect("merged body");
        let ids: Vec<&str> = merged["trades"]
            .as_array()
            .expect("merged trades")
            .iter()
            .map(|trade| trade["trade_id"].as_str().expect("trade id"))
            .collect();
        assert_eq!(
            ids,
            ["day-2024-01-01", "day-2024-01-02", "day-2024-01-03"],
            "each day appears once, in order, and none is lost"
        );
    }

    #[tokio::test]
    async fn a_full_single_day_trades_page_is_refused_instead_of_truncated() {
        let time = FakeTime::new();
        let client = client_with_transport(BUDGETS, FullTrades, &time, 2);
        let allowance = iaam_http::RequestAllowance::new(20);

        assert_eq!(
            client
                .get_trades_interval(
                    "Main",
                    date!(2024 - 01 - 01),
                    date!(2024 - 01 - 01),
                    &allowance,
                )
                .await,
            Err(FinamError::PartialTradesResponse)
        );
        assert_eq!(
            client
                .get_trades_interval(
                    "Main",
                    date!(2024 - 01 - 05),
                    date!(2024 - 01 - 01),
                    &allowance,
                )
                .await
                .expect("an empty range asks nothing"),
            r#"{"trades":[]}"#
        );
    }

    /// No refusal names a secret: neither the owner's, nor a session token.
    fn assert_no_secret(error: &FinamError) {
        for hidden in [SECRET, JWT_ONE, JWT_TWO] {
            assert!(!error.to_string().contains(hidden), "{error}");
            assert!(!format!("{error:?}").contains(hidden), "{error:?}");
        }
    }

    #[tokio::test]
    async fn calls_carry_the_session_token_and_only_the_exchange_carries_the_secret() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}")
                .then(200, r#"{"transactions":[]}"#),
        );
        let (client, _) = client_over(BUDGETS, &endpoint);

        client
            .get_portfolio("Main Account", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("portfolio");
        client
            .get_transactions(
                "Main",
                date!(2024 - 01 - 01),
                date!(2024 - 02 - 01),
                &iaam_http::RequestAllowance::new(u32::MAX),
            )
            .await
            .expect("transactions");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 3);
        let exchange = &received[0];
        assert_eq!(exchange.url(), "https://api.finam.ru/v1/sessions");
        assert_eq!(exchange.bearer(), None);
        assert_eq!(
            exchange.body().map(iaam_http::RequestBody::payload),
            Some(r#"{"secret":"finam-invented-secret"}"#),
        );
        assert_eq!(
            received[1].url(),
            "https://api.finam.ru/v1/accounts/Main%20Account"
        );
        assert_eq!(
            received[2].url(),
            "https://api.finam.ru/v1/accounts/Main/transactions\
             ?interval.start_time=2024-01-01T00%3A00%3A00Z\
             &interval.end_time=2024-02-02T00%3A00%3A00Z\
             &limit=1000"
        );
        for request in received.iter().skip(1) {
            // Finam documents `Authorization: <token>`, no scheme word.
            assert_eq!(
                request
                    .authorization()
                    .map(|value| value.expose().to_owned()),
                Some(JWT_ONE.to_owned())
            );
        }
    }

    #[tokio::test]
    async fn unsafe_account_ids_are_refused_before_the_session_or_data_request() {
        for account_id in ["", ".", "..", "/", "\\", "%2e%2e", "?", "#"] {
            let endpoint = Arc::new(Scripted::answering(200));
            let (client, _) = client_over(BUDGETS, &endpoint);

            let error = client
                .get_portfolio(account_id, &iaam_http::RequestAllowance::new(u32::MAX))
                .await
                .expect_err("unsafe account id must be refused");

            assert!(
                error.to_string().contains("Finam account id"),
                "{account_id:?}: {error}"
            );
            assert!(
                endpoint.received.lock().expect("received").is_empty(),
                "{account_id:?} reached transport"
            );
        }
    }

    #[tokio::test]
    async fn an_asset_read_names_the_symbol_with_the_at_literal_on_the_wire() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, r#"{"isin":"RU000AFIXTUR"}"#),
        );
        let (client, _) = client_over(BUDGETS, &endpoint);

        let body = client
            .get_asset(
                "SBER@MISX",
                "9999999",
                &iaam_http::RequestAllowance::new(u32::MAX),
            )
            .await
            .expect("asset read");

        assert_eq!(body, r#"{"isin":"RU000AFIXTUR"}"#);
        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].url(), "https://api.finam.ru/v1/sessions");
        assert_eq!(
            received[1].url(),
            "https://api.finam.ru/v1/assets/SBER@MISX?account_id=9999999",
            "RFC 3986 admits @ in a path segment, and the live API scopes the asset read to the account"
        );
        assert_eq!(
            received[1]
                .authorization()
                .map(|value| value.expose().to_owned()),
            Some(JWT_ONE.to_owned())
        );
    }

    #[tokio::test]
    async fn every_authorized_read_carries_the_access_identity_of_the_secret() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}")
                .then(200, r#"{"transactions":[]}"#),
        );
        let (client, _) = client_over(BUDGETS, &endpoint);

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("portfolio");
        client
            .get_asset(
                "SBER@MISX",
                "9999999",
                &iaam_http::RequestAllowance::new(u32::MAX),
            )
            .await
            .expect("asset");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 3);
        // The exchange is the one call that carries the secret itself and
        // is never cached; it binds no cache identity.
        assert_eq!(
            received[0]
                .cache_identity()
                .map(|identity| identity.expose()),
            None
        );
        for request in received.iter().skip(1) {
            assert_eq!(
                request.cache_identity().map(|identity| identity.expose()),
                Some(SECRET),
                "{} binds the broker secret as its cache identity",
                request.url()
            );
        }
    }

    #[tokio::test]
    async fn unsafe_symbols_are_refused_before_the_session_or_asset_request() {
        for symbol in ["", ".", "..", "/", "\\", "%40", "?", "#", "SBER\nMISX"] {
            let endpoint = Arc::new(Scripted::answering(200));
            let (client, _) = client_over(BUDGETS, &endpoint);

            let error = client
                .get_asset(
                    symbol,
                    "9999999",
                    &iaam_http::RequestAllowance::new(u32::MAX),
                )
                .await
                .expect_err("unsafe symbol must be refused");

            assert!(
                error.to_string().contains("Finam symbol"),
                "{symbol:?}: {error}"
            );
            assert!(
                endpoint.received.lock().expect("received").is_empty(),
                "{symbol:?} reached transport"
            );
        }
    }

    #[tokio::test]
    async fn the_session_is_exchanged_once_and_reused() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}")
                .then(200, "{}")
                .then(200, "{}"),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);

        for _ in 0..3 {
            client
                .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
                .await
                .expect("portfolio");
        }

        assert_eq!(endpoint.received.lock().expect("received").len(), 4);
        assert_eq!(
            time.slept(),
            std::iter::once(Duration::from_secs(60))
                .chain(std::iter::repeat_n(Duration::from_secs(1), 3))
                .collect::<Vec<_>>(),
            "the first send waits after boot, then four sends share host spacing"
        );
    }

    /// **Simultaneous first calls share one exchange.** Both callers find
    /// no live session; of the two, only the first through the exchange
    /// gate pays for the session, the second finds it stored and reuses
    /// it — the auth budget is spent once, not once per caller.
    #[tokio::test]
    async fn simultaneous_first_calls_exchange_once() {
        let endpoint = Arc::new(Counted::refusing_first(0));
        let (client, _) = counted_client(&endpoint);

        let (first, second) = two_concurrent_calls(&client).await;
        assert_eq!(first.expect("the first call"), "{}");
        assert_eq!(second.expect("the second call"), "{}");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 3, "two data calls over one exchange");
        let exchanges = received
            .iter()
            .filter(|request| request.url() == "https://api.finam.ru/v1/sessions")
            .count();
        assert_eq!(exchanges, 1, "one exchange, not one per caller");
        for request in received.iter().skip(1) {
            assert_eq!(
                request.bearer().map(|token| token.expose()),
                Some(FIRST_TOKEN)
            );
        }
    }

    /// The endpoint serialises simultaneous callers. One 401 is committed
    /// before the queued call sends; the refused call renews once and retries,
    /// while the queued call cannot overlap its status.
    #[tokio::test]
    async fn a_401_is_renewed_once_while_a_second_call_waits_on_the_endpoint() {
        let endpoint = Arc::new(Counted::refusing_first(1));
        let (client, time) = counted_client(&endpoint);

        let (first, second) = two_concurrent_calls(&client).await;
        assert_eq!(first.expect("the first retry"), "{}");
        assert_eq!(second.expect("the second retry"), "{}");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(
            received.len(),
            5,
            "one refusal, two successful data calls, two exchanges"
        );
        let exchanges = received
            .iter()
            .filter(|request| request.url() == "https://api.finam.ru/v1/sessions")
            .count();
        assert_eq!(exchanges, 2, "the initial exchange plus one shared renewal");
        let retried = received
            .iter()
            .filter(|request| request.bearer().map(|token| token.expose()) == Some(RENEWED_TOKEN))
            .count();
        assert_eq!(
            retried, 1,
            "the refused caller retries on the renewed token"
        );
        let first_token_calls = received
            .iter()
            .filter(|request| request.bearer().map(|token| token.expose()) == Some(FIRST_TOKEN))
            .count();
        assert_eq!(
            first_token_calls, 2,
            "both first data calls carried the refused token"
        );
        assert_eq!(
            time.slept(),
            std::iter::once(Duration::from_secs(60))
                .chain(std::iter::repeat_n(Duration::from_secs(1), 4))
                .collect::<Vec<_>>(),
            "the first send waits after boot, then five sends share host spacing"
        );
    }

    /// **A poisoned cache lock is recovered from, not panicked on.** A
    /// panic while the lock is held poisons a std mutex; the guarded data
    /// is one whole session either way, so the next call takes the lock
    /// and carries on instead of panicking with it until restart.
    #[tokio::test]
    async fn a_poisoned_cache_lock_is_recovered_from_not_panicked_on() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}"),
        );
        let (client, _) = client_over(BUDGETS, &endpoint);

        // Whatever the code that would one day hold the cache lock across
        // a panic looks like, the shape is this: a panic while it is held.
        // The test poisons the lock the same way such a panic would.
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = client.session.lock().expect("the stand-in holds the lock");
            panic!("the stand-in poisons the cache lock");
        }));
        assert!(poisoned.is_err(), "the stand-in did panic");

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the call after the poison carries on");

        assert_eq!(
            endpoint.received.lock().expect("received").len(),
            2,
            "the exchange went through after the poison"
        );
    }

    #[tokio::test]
    async fn a_session_past_its_expiry_is_exchanged_again() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}")
                .then(200, &session_answer(JWT_TWO))
                .then(200, "{}"),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);
        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the first session");

        time.advance(SESSION_LIFETIME);

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the renewed session");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 4);
        assert_eq!(received[2].url(), "https://api.finam.ru/v1/sessions");
        assert_eq!(
            received[3].bearer().map(|token| token.expose()),
            Some(JWT_TWO)
        );
    }

    #[tokio::test]
    async fn a_session_inside_the_renewal_margin_is_exchanged_again() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}")
                .then(200, &session_answer(JWT_TWO))
                .then(200, "{}"),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);
        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the first session");

        // One second into the margin: the token still works, but a call
        // starting now gets a fresh one.
        time.advance(SESSION_LIFETIME - RENEW_BEFORE + Duration::from_secs(1));

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the renewed session");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 4);
        assert_eq!(
            received[3].bearer().map(|token| token.expose()),
            Some(JWT_TWO)
        );
    }

    #[tokio::test]
    async fn a_session_at_the_margin_itself_is_exchanged_again() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}")
                .then(200, &session_answer(JWT_TWO))
                .then(200, "{}"),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);
        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the first session");

        // Exactly the margin left: renewed. Only a session with more than
        // the margin left is reused.
        time.advance(SESSION_LIFETIME - RENEW_BEFORE);

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the renewed session");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 4);
        assert_eq!(
            received[3].bearer().map(|token| token.expose()),
            Some(JWT_TWO)
        );
    }

    #[tokio::test]
    async fn a_longer_lived_session_survives_a_shorter_one_kept_later() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}"),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);
        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the first session");

        client.keep(super::Session {
            token: iaam_http::Secret::new(JWT_TWO),
            issued_at: time.now(),
            expires_at: time.now() + Duration::from_secs(60),
        });

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("portfolio");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 3);
        assert_eq!(
            received[2].bearer().map(|token| token.expose()),
            Some(JWT_ONE)
        );
    }

    #[test]
    fn the_session_lives_the_documented_fifteen_minutes() {
        // The portal's FAQ states the number (15 minutes); the renewal
        // pace follows it, not the other way round.
        assert_eq!(SESSION_LIFETIME, Duration::from_secs(15 * 60));
    }

    /// The portfolio read surfaces the moment the answer was observed: the
    /// gateway dates a live answer with its wall clock, and the read
    /// carries it beside the body — the app cannot see the transport's
    /// `HttpResponse`, so this is where the moment enters the channel
    /// (`iaam-vg8te.1.1`).
    #[tokio::test]
    async fn a_portfolio_answer_surfaces_the_moment_it_was_observed() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, r#"{"positions":[]}"#),
        );
        let (client, _) = client_over(BUDGETS, &endpoint);

        let (_, observed_at) = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("portfolio");

        assert!(
            observed_at.is_some(),
            "a live answer is dated by the gateway's clock"
        );
    }

    #[tokio::test]
    async fn a_401_on_a_data_call_is_answered_with_one_renewal_and_one_retry() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(401, "")
                .then(200, &session_answer(JWT_TWO))
                .then(200, r#"{"id":"Main"}"#),
        );
        let (client, _) = client_over(BUDGETS, &endpoint);

        let (body, _) = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the retry succeeds");

        assert_eq!(body, r#"{"id":"Main"}"#);
        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 4);
        assert_eq!(
            received[1].bearer().map(|token| token.expose()),
            Some(JWT_ONE)
        );
        assert_eq!(
            received[3].bearer().map(|token| token.expose()),
            Some(JWT_TWO)
        );
        // The retried read keeps the access identity of the first: the
        // response cache key follows the stable secret, and the answer
        // survives the renewal.
        for data in [&received[1], &received[3]] {
            assert_eq!(
                data.cache_identity().map(|identity| identity.expose()),
                Some(SECRET),
                "{} carries the broker secret as its cache identity",
                data.url()
            );
        }
    }

    #[tokio::test]
    async fn a_second_401_is_a_refusal_and_stops_the_retry() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(401, "")
                .then(200, &session_answer(JWT_TWO))
                .then(401, ""),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);

        let error = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect_err("refused after the renewed call is refused too");

        assert_eq!(error, FinamError::InvalidToken);
        // Two exchanges, two data calls: one renewal, one retry, then the
        // refusal. Each send observes host spacing; a 401 adds no gateway
        // retry backoff.
        assert_eq!(endpoint.received.lock().expect("received").len(), 4);
        assert_eq!(
            time.slept(),
            [
                Duration::from_secs(60),
                Duration::from_secs(1),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ]
        );
        assert_no_secret(&error);
    }

    #[tokio::test]
    async fn a_403_names_the_access_and_sends_nothing_again() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(403, ""),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);

        let error = client
            .get_transactions(
                "Main",
                date!(2024 - 01 - 01),
                date!(2024 - 02 - 01),
                &iaam_http::RequestAllowance::new(u32::MAX),
            )
            .await
            .expect_err("403 is refused");

        assert_eq!(error, FinamError::InvalidToken);
        assert_eq!(endpoint.received.lock().expect("received").len(), 2);
        assert_eq!(
            time.slept(),
            [Duration::from_secs(60), Duration::from_secs(1)]
        );
        assert_no_secret(&error);
    }

    #[tokio::test]
    async fn a_503_is_retried_through_the_gateway() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(503, "")
                .then(200, r#"{"id":"Main"}"#),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);

        let (body, _) = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the retry succeeds");

        assert_eq!(body, r#"{"id":"Main"}"#);
        assert_eq!(endpoint.received.lock().expect("received").len(), 3);
        assert_eq!(
            time.slept(),
            [
                Duration::from_secs(60),
                Duration::from_secs(1),
                iaam_http::gateway::FIRST_BACKOFF,
            ]
        );
    }

    #[tokio::test]
    async fn a_503_to_the_end_says_when_to_try_again_without_the_token() {
        let endpoint = Arc::new(Scripted::answering(503).then(200, &session_answer(JWT_ONE)));
        let (client, _) = client_over(BUDGETS, &endpoint);

        let error = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect_err("every attempt fails");

        assert_eq!(
            endpoint.received.lock().expect("received").len(),
            1 + iaam_http::gateway::ATTEMPTS as usize,
        );
        match &error {
            FinamError::Unavailable {
                status,
                attempts,
                retry_after,
            } => {
                assert_eq!(*status, Some(503));
                assert_eq!(*attempts, iaam_http::gateway::ATTEMPTS);
                assert!(!retry_after.is_zero());
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        assert_no_secret(&error);
    }

    #[tokio::test]
    async fn a_429_to_the_end_is_the_persisted_minimum_host_pause() {
        let endpoint = Arc::new(Scripted::answering(429).then(200, &session_answer(JWT_ONE)));
        let (client, _) = client_over(BUDGETS, &endpoint);

        let error = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect_err("the broker host is paused");

        match &error {
            FinamError::EgressRefused {
                reason,
                retry_after: Some(retry_after),
            } => {
                assert!(reason.contains("paused after status 429"), "{reason}");
                assert!(reason.contains("reopens at"), "{reason}");
                assert_eq!(*retry_after, Duration::from_secs(60));
            }
            other => panic!("expected EgressRefused, got {other:?}"),
        }
        assert_eq!(endpoint.received.lock().expect("received").len(), 2);
    }
    #[test]
    fn the_daily_egress_ceiling_keeps_its_operational_detail() {
        let error = classify_refusal(
            GatewayError::DailyCeiling {
                destination: Destination::FinamApi,
                ceiling: 1_000,
                resets_at: "Tue, 01 Jan 2030 00:00:00 GMT".to_owned(),
                retry_after: Duration::from_secs(60),
            },
            SECRET,
            Some(JWT_ONE),
        );

        let FinamError::EgressRefused {
            reason,
            retry_after,
        } = &error
        else {
            panic!("daily ceiling was collapsed into {error:?}");
        };
        assert!(reason.contains("1000"), "{reason}");
        assert!(reason.contains("Tue, 01 Jan 2030 00:00:00 GMT"), "{reason}");
        assert_eq!(*retry_after, Some(Duration::from_secs(60)));
        assert_no_secret(&error);
    }

    /// The gateway has already cut the session token out of a rejected
    /// body by the time the client sees it; the client cuts the owner's
    /// secret, which no layer before this one knows to look for.
    #[tokio::test]
    async fn a_rejected_body_is_kept_with_the_secret_hidden() {
        let endpoint = Arc::new(
            Scripted::answering(400)
                .then(200, &session_answer(JWT_ONE))
                .then(400, &format!("bad {SECRET}")),
        );
        let (client, _) = client_over(BUDGETS, &endpoint);

        let error = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect_err("400 is refused");

        // The gateway scrubs the access identity (the broker secret) from the
        // rejected body before the client's own token redaction runs, so the
        // finished message carries the gateway marker; the client's marker
        // covers the session token itself. Whatever the label, the secret is
        // hidden either way.
        assert_eq!(
            error,
            FinamError::UnexpectedStatus {
                status: 400,
                body: "bad <redacted>".to_owned(),
            }
        );
        assert_no_secret(&error);
    }

    #[tokio::test]
    async fn an_exchange_that_cannot_complete_is_the_call_s_refusal() {
        let endpoint = Arc::new(Scripted::answering(503));
        let (client, _) = client_over(BUDGETS, &endpoint);

        let error = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect_err("every attempt of the exchange fails");

        assert!(
            matches!(
                error,
                FinamError::Unavailable { status: Some(503), attempts, .. }
                    if attempts == iaam_http::gateway::ATTEMPTS
            ),
            "{error:?}"
        );
        assert_no_secret(&error);
    }

    #[tokio::test]
    async fn a_401_to_the_exchange_itself_is_a_refusal_not_a_renewal() {
        let endpoint = Arc::new(Scripted::answering(401));
        let (client, _) = client_over(BUDGETS, &endpoint);

        let error = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect_err("the secret itself is refused");

        assert_eq!(error, FinamError::InvalidToken);
        assert_eq!(endpoint.received.lock().expect("received").len(), 1);
        assert_no_secret(&error);
    }

    #[tokio::test]
    async fn an_exchange_answer_without_a_token_is_malformed() {
        for body in ["{}", r#"{"token":""}"#] {
            let endpoint = Arc::new(Scripted::answering(200).then(200, body));
            let (client, _) = client_over(BUDGETS, &endpoint);

            let error = client
                .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
                .await
                .expect_err("no token, no session");

            assert_eq!(error, FinamError::MalformedResponse);
        }
    }

    /// A client or trust root that could not be built is this build's
    /// fault: retrying later meets it again, so it is neither "unavailable"
    /// nor a network refusal.
    #[tokio::test]
    async fn a_client_that_cannot_be_built_is_a_fault_of_this_build_not_retried() {
        for fault in [
            HttpError::ClientNotBuilt("invented".to_owned()),
            HttpError::TrustAnchorNotParsed("invented".to_owned()),
        ] {
            let expected = FinamError::TransportNotBuilt {
                reason: fault.to_string(),
            };
            let endpoint = Arc::new(Scripted::answering(200).then_fault(fault));
            let (client, time) = client_over(BUDGETS, &endpoint);

            let error = client
                .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
                .await
                .expect_err("no client, no request");

            assert_eq!(error, expected);
            assert_eq!(endpoint.received.lock().expect("received").len(), 1);
            assert_eq!(time.slept(), [Duration::from_secs(60)]);
            assert_no_secret(&error);
        }
    }

    #[tokio::test]
    async fn a_network_fault_closes_egress_without_retrying() {
        let endpoint = Arc::new(Scripted::answering(200));
        endpoint
            .script
            .lock()
            .expect("script")
            .push_back(Err(HttpError::Network));
        let (client, time) = client_over(BUDGETS, &endpoint);

        let error = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect_err("an outcome without a status closes egress");

        assert!(
            matches!(
                error,
                FinamError::EgressRefused {
                    retry_after: Some(retry_after),
                    ..
                } if retry_after == Duration::from_secs(90)
            ),
            "{error:?}"
        );
        assert_eq!(endpoint.received.lock().expect("received").len(), 1);
        assert_eq!(time.slept(), [Duration::from_secs(60)]);
    }

    /// A table with no Finam row: a build fault the gateway catches.
    static NO_FINAM: &[Budget] = &[Budget {
        destination: Destination::MoexIss,
        scope: MethodScope::Shared,
        documented: None,
        used: 1,
        window: Duration::from_secs(1),
    }];

    #[tokio::test]
    async fn a_missing_budget_row_is_a_gateway_refusal_and_sends_nothing() {
        let endpoint = Arc::new(Scripted::answering(200));
        let (client, _) = client_over(NO_FINAM, &endpoint);

        let error = client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect_err("no budget, no request");

        assert!(matches!(error, FinamError::Gateway { .. }), "{error:?}");
        assert!(endpoint.received.lock().expect("received").is_empty());
        assert_no_secret(&error);
    }

    /// One Finam request a minute per method: tight enough to show which
    /// budget a call draws on.
    static ONE_PER_METHOD: &[Budget] = &[
        Budget {
            destination: Destination::FinamApi,
            scope: MethodScope::Named("AccountsService.GetAccount"),
            documented: Some(200),
            used: 1,
            window: Duration::from_secs(60),
        },
        Budget {
            destination: Destination::FinamApi,
            scope: MethodScope::Named("AccountsService.Transactions"),
            documented: Some(200),
            used: 1,
            window: Duration::from_secs(60),
        },
        Budget {
            destination: Destination::FinamApi,
            scope: MethodScope::Named("AuthService.Sessions"),
            documented: Some(200),
            used: 1,
            window: Duration::from_secs(60),
        },
    ];

    #[tokio::test]
    async fn each_method_draws_on_its_own_budget() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}")
                .then(200, r#"{"transactions":[]}"#)
                .then(200, "{}"),
        );
        let (client, time) = client_over(ONE_PER_METHOD, &endpoint);

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("portfolio");
        client
            .get_transactions(
                "Main",
                date!(2024 - 01 - 01),
                date!(2024 - 02 - 01),
                &iaam_http::RequestAllowance::new(u32::MAX),
            )
            .await
            .expect("transactions");
        assert_eq!(
            time.slept(),
            [
                Duration::from_secs(60),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ],
            "the first send waits after boot, then the three sends share host spacing"
        );

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("portfolio again");
        assert_eq!(
            time.slept(),
            [
                Duration::from_secs(60),
                Duration::from_secs(1),
                Duration::from_secs(1),
                Duration::from_secs(59),
            ]
        );
        // One exchange for four calls: the session rides its own budget.
        assert_eq!(endpoint.received.lock().expect("received").len(), 4);
    }

    #[tokio::test]
    async fn account_ids_come_from_the_details_answer() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, r#"{"account_ids":["One","Two"],"readonly":true}"#),
        );
        let (client, _) = client_over(BUDGETS, &endpoint);

        let ids = client
            .get_account_ids(&iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the accounts");

        assert_eq!(ids, vec!["One".to_owned(), "Two".to_owned()]);
        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 2);
        let details = &received[1];
        assert_eq!(details.url(), "https://api.finam.ru/v1/sessions/details");
        // The published contract passes this token in the body and gives
        // the method no Authorization header.
        assert!(details.authorization().is_none());
        assert_eq!(
            details.body().map(iaam_http::RequestBody::payload),
            Some(r#"{"token":"invented.jwt.one"}"#),
        );
    }

    #[tokio::test]
    async fn a_details_answer_without_account_ids_is_malformed() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, r#"{"readonly":true}"#),
        );
        let (client, _) = client_over(BUDGETS, &endpoint);

        let error = client
            .get_account_ids(&iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect_err("no ids, no answer");

        assert_eq!(error, FinamError::MalformedResponse);
    }

    /// The details answer describes the very token the call carried: a
    /// ten-minute span there means the session dies ten minutes in, not
    /// the documented fifteen.
    #[tokio::test]
    async fn the_details_answer_corrects_the_session_s_lifetime() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}")
                .then(
                    200,
                    r#"{"account_ids":["One"],"created_at":"2026-01-01T00:00:00Z",
                       "expires_at":"2026-01-01T00:10:00Z"}"#,
                )
                .then(200, &session_answer(JWT_TWO))
                .then(200, "{}"),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the first session");
        client
            .get_account_ids(&iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the accounts");

        // One second inside the corrected margin: the ten-minute token is
        // exchanged anew, though the uncorrected fifteen-minute assumption
        // would still call it good for four more minutes and reuse it.
        let corrected = Duration::from_secs(10 * 60);
        time.advance(corrected - RENEW_BEFORE + Duration::from_secs(1));

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the renewed session");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 5);
        assert_eq!(received[3].url(), "https://api.finam.ru/v1/sessions");
        assert_eq!(
            received[4].bearer().map(|token| token.expose()),
            Some(JWT_TWO)
        );
    }

    /// The answer naming the documented lifetime leaves the session exactly
    /// as alive as the default did: no early renewal may creep in.
    #[tokio::test]
    async fn a_full_lifetime_details_answer_leaves_the_session_alive() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}")
                .then(
                    200,
                    r#"{"account_ids":["One"],"created_at":"2026-01-01T00:00:00Z",
                       "expires_at":"2026-01-01T00:15:00Z"}"#,
                )
                .then(200, "{}"),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the first session");
        client
            .get_account_ids(&iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the accounts");

        time.advance(Duration::from_secs(60));
        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("portfolio");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 4);
        assert_eq!(
            received[3].bearer().map(|token| token.expose()),
            Some(JWT_ONE)
        );
    }

    /// A correction names the token its answer described: a stale answer
    /// for the long-gone first token must not rewrite a newer session's
    /// end, even with a span that expired long ago.
    #[tokio::test]
    async fn a_stale_correction_leaves_a_newer_session_alone() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, "{}")
                .then(200, &session_answer(JWT_TWO))
                .then(200, "{}")
                .then(200, &session_answer(JWT_THREE))
                .then(200, "{}"),
        );
        let (client, time) = client_over(BUDGETS, &endpoint);

        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the first session");

        // Past the margin: the renewal puts the second token in the cache.
        time.advance(SESSION_LIFETIME - RENEW_BEFORE + Duration::from_secs(1));
        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the renewed session");

        // A stale answer for the long-gone first token names that token's
        // long-over span. It is not this session's to inherit: left
        // unguarded it would drag the second token's end to now.
        client.correct_session_lifetime(JWT_ONE, Duration::from_secs(60));

        time.advance(Duration::from_secs(60));
        client
            .get_portfolio("Main", &iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("portfolio");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 5);
        assert_eq!(
            received[4].bearer().map(|token| token.expose()),
            Some(JWT_TWO)
        );
    }

    #[tokio::test]
    async fn a_401_before_the_details_is_renewed_and_retried_once() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(401, "")
                .then(200, &session_answer(JWT_TWO))
                .then(200, r#"{"account_ids":["Three"]}"#),
        );
        let (client, _) = client_over(BUDGETS, &endpoint);

        let ids = client
            .get_account_ids(&iaam_http::RequestAllowance::new(u32::MAX))
            .await
            .expect("the retry succeeds");

        assert_eq!(ids, vec!["Three".to_owned()]);
        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 4);
        assert!(received[3].authorization().is_none());
        assert_eq!(
            received[3].body().map(iaam_http::RequestBody::payload),
            Some(r#"{"token":"invented.jwt.two"}"#),
        );
    }

    #[test]
    fn classifies_auth_and_unexpected_statuses() {
        assert!(matches!(
            classify_rejection(401, b"", "secret", None),
            FinamError::InvalidToken
        ));
        assert!(matches!(
            classify_rejection(403, b"", "secret", Some("token")),
            FinamError::InvalidToken
        ));
        assert!(matches!(
            classify_rejection(404, b"failure", "secret", None),
            FinamError::UnexpectedStatus { status: 404, .. }
        ));
    }

    #[test]
    fn unexpected_status_never_prints_a_secret() {
        let secret = "owner-secret-value";
        let token = "session-jwt-value";
        let error = classify_rejection(
            404,
            b"upstream owner-secret-value and session-jwt-value",
            secret,
            Some(token),
        );
        for hidden in [secret, token] {
            assert!(!error.to_string().contains(hidden));
            assert!(!format!("{error:?}").contains(hidden));
        }
    }

    /// An answer carrying exactly the limit may continue past the page:
    /// the interval splits at its middle day and each half is asked again,
    /// and the merged answer keeps the wire's order. Finam's
    /// `interval.end_time` is exclusive, so iaam's inclusive date range is
    /// asked as the half-open instant range [from 00:00, (to + 1 day)
    /// 00:00), and the split keeps that coverage whole: the halves meet
    /// exactly, and between them cover every instant — the split day and
    /// the `to` day included — exactly once.
    #[tokio::test]
    async fn a_response_that_reaches_the_limit_splits_the_interval() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(
                    200,
                    r#"{"transactions":[{"id":"first-one"},{"id":"first-two"}]}"#,
                )
                .then(200, r#"{"transactions":[{"id":"left"}]}"#)
                .then(200, r#"{"transactions":[{"id":"right"}]}"#),
        );
        let (client, _) = client_with_limit(BUDGETS, &endpoint, 2);

        let body = client
            .get_transactions(
                "Main",
                date!(2024 - 01 - 01),
                date!(2024 - 02 - 01),
                &iaam_http::RequestAllowance::new(u32::MAX),
            )
            .await
            .expect("the whole interval is fetched");

        let received = endpoint.received.lock().expect("received");
        assert_eq!(received.len(), 4, "one page per split, one exchange");
        let full = "https://api.finam.ru/v1/accounts/Main/transactions\
             ?interval.start_time=2024-01-01T00%3A00%3A00Z\
             &interval.end_time=2024-02-02T00%3A00%3A00Z&limit=2";
        let left = "https://api.finam.ru/v1/accounts/Main/transactions\
             ?interval.start_time=2024-01-01T00%3A00%3A00Z\
             &interval.end_time=2024-01-17T00%3A00%3A00Z&limit=2";
        let right = "https://api.finam.ru/v1/accounts/Main/transactions\
             ?interval.start_time=2024-01-17T00%3A00%3A00Z\
             &interval.end_time=2024-02-02T00%3A00%3A00Z&limit=2";
        assert_eq!(received[1].url(), full, "the asked interval goes first");
        assert_eq!(
            received[2].url(),
            left,
            "the first half narrows the interval"
        );
        assert_eq!(
            received[3].url(),
            right,
            "the second half takes the days after the middle day"
        );

        // The exact strings above pin the wire form; the instants prove the
        // coverage they promise.
        let (whole_start, whole_end) = asked_interval(&received[1].url());
        let (left_start, left_end) = asked_interval(&received[2].url());
        let (right_start, right_end) = asked_interval(&received[3].url());
        assert_eq!(
            left_end, right_start,
            "the halves meet exactly: between them they cover every instant of the interval once — none missed, none shared",
        );
        assert_eq!(left_start, whole_start, "the left half opens the interval");
        assert_eq!(right_end, whole_end, "the right half closes the interval");
        // The split day — iaam's middle day, January 16 — lies wholly inside
        // the left half, and the `to` day, February 1, wholly inside the
        // right half: the days an exclusive end at midnight would leave out.
        let split_day = OffsetDateTime::new_utc(date!(2024 - 01 - 16), Time::MIDNIGHT);
        let after_split = OffsetDateTime::new_utc(date!(2024 - 01 - 17), Time::MIDNIGHT);
        assert!(
            left_start <= split_day && after_split <= left_end,
            "the split day is requested by the left half: {left_start}..{left_end}"
        );
        let to_day = OffsetDateTime::new_utc(date!(2024 - 02 - 01), Time::MIDNIGHT);
        let after_to = OffsetDateTime::new_utc(date!(2024 - 02 - 02), Time::MIDNIGHT);
        assert!(
            right_start <= to_day && after_to <= right_end,
            "the to day is requested by the right half: {right_start}..{right_end}"
        );

        let merged: serde_json::Value = serde_json::from_str(&body).expect("merged body");
        let ids: Vec<&str> = merged["transactions"]
            .as_array()
            .expect("merged transactions")
            .iter()
            .map(|transaction| transaction["id"].as_str().expect("id"))
            .collect();
        // The halves re-cover the full page's interval, so its rows come
        // back inside them: the merge appends only the halves, and no
        // transaction is carried twice.
        assert_eq!(ids, ["left", "right"]);
    }

    #[tokio::test]
    async fn full_intervals_stop_at_three_hundred_transport_attempts() {
        let endpoint = Arc::new(FullIntervals::default());
        let time = FakeTime::new();
        let client = client_with_transport(
            BUDGETS,
            FullIntervalsTransport(Arc::clone(&endpoint)),
            &time,
            1,
        );
        let allowance = iaam_http::RequestAllowance::new(300);
        let result = client
            .get_transactions(
                "Main",
                date!(2024 - 01 - 01),
                date!(2024 - 12 - 31),
                &allowance,
            )
            .await;
        let Err(error) = result else {
            panic!("the 301st request was not refused");
        };

        assert!(matches!(error, FinamError::RequestCeiling { ceiling: 300 }));
        let received = endpoint
            .received
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(received.len(), 300);
        assert_eq!(
            received
                .iter()
                .filter(|request| request.url() == "https://api.finam.ru/v1/sessions")
                .count(),
            1,
            "the session exchange spends one of the same 300 attempts"
        );
        assert!(error.to_string().contains("narrow"));
    }

    /// The half-open instant range a transactions request named, read back
    /// out of the URL the gateway received.
    fn asked_interval(url: &str) -> (OffsetDateTime, OffsetDateTime) {
        fn decode(value: &str) -> String {
            value
                .replace("%2D", "-")
                .replace("%2E", ".")
                .replace("%3A", ":")
                .replace("%5F", "_")
        }
        let query = url.split('?').nth(1).expect("the request names a query");
        let mut start = None;
        let mut end = None;
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').expect("a key=value pair");
            match decode(key).as_str() {
                "interval.start_time" => start = Some(decode(value)),
                "interval.end_time" => end = Some(decode(value)),
                _ => {}
            }
        }
        let parse = |value: Option<String>, field: &str| {
            OffsetDateTime::parse(&value.expect(field), &Rfc3339).expect(field)
        };
        (parse(start, "a start_time"), parse(end, "an end_time"))
    }

    /// A single day has no smaller interval to ask: an answer that reaches
    /// the limit there is refused, never fetched truncated.
    #[tokio::test]
    async fn an_answer_for_one_day_that_reaches_the_limit_is_refused() {
        let endpoint = Arc::new(
            Scripted::answering(200)
                .then(200, &session_answer(JWT_ONE))
                .then(200, r#"{"transactions":[{"id":"one"},{"id":"two"}]}"#),
        );
        let (client, _) = client_with_limit(BUDGETS, &endpoint, 2);

        let error = client
            .get_transactions(
                "Main",
                date!(2024 - 01 - 01),
                date!(2024 - 01 - 01),
                &iaam_http::RequestAllowance::new(u32::MAX),
            )
            .await
            .expect_err("a full single day cannot be proven complete");

        assert!(
            matches!(error, FinamError::PartialResponse),
            "the refusal names the unprovable interval: {error}"
        );
        assert_eq!(
            endpoint.received.lock().expect("received").len(),
            2,
            "one exchange, one refused page, no further request"
        );
    }

    /// An interval that names no days holds no transactions: nothing is
    /// asked, and the empty answer is the whole truth.
    #[tokio::test]
    async fn an_interval_that_names_no_days_sends_no_request() {
        let endpoint = Arc::new(Scripted::answering(200));
        let (client, _) = client_over(BUDGETS, &endpoint);

        let body = client
            .get_transactions(
                "Main",
                date!(2024 - 02 - 01),
                date!(2024 - 01 - 01),
                &iaam_http::RequestAllowance::new(u32::MAX),
            )
            .await
            .expect("an empty interval is an empty answer");

        assert_eq!(body, r#"{"transactions":[]}"#);
        assert!(
            endpoint.received.lock().expect("received").is_empty(),
            "no request may be spent on an interval with no days"
        );
    }
}
