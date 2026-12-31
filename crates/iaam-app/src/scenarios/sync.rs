//! Synchronisation of a single broker channel with the fact journal.
//!
//! The scenario does not calculate balances: it accepts operations and control
//! assertions, while reconciliation remains a pure `iaam-core` function.

use crate::AppServices;
use crate::actions::row_name_text;
use crate::error::AppError;
use crate::ports::{
    BrokerChannel, BrokerJournalKeys, BrokerRequestContext, FillCommissionOrder,
    PendingFullRedemption, PortfolioAsOf, PortfolioSnapshot, Principal, Quarantined, Recorded,
    Store, StoreTx, SyncRefusalFilter, TxResult,
};
use crate::scenarios::coverage_gap;
use crate::scenarios::schedule::{
    ParsedSchedule, ParsedTerms, SOURCE_ID as SCHEDULE_SOURCE_ID, ScheduleDictionaries,
    face_currency, read_schedule, read_terms, schedule_rows, terms_row,
};
use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates};
use iaam_core::event::correction::{Supersession, resolve_supersession};
use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
use iaam_core::event::source_row::{RefusedRow, RowName, SourceRowKey};
use iaam_core::event::{Confidence, Event, Relation, compare_replay_key};
use iaam_core::ids::InstrumentId;
use iaam_core::ids::{AccountId, EventId, OwnerId, PrincipalId, SourceId};
use iaam_core::money::Quantity;
use iaam_core::projection::balances::{Balances, PositionKey};
use iaam_core::reconciliation::{Dimension, claim::ControlClaim, evidence::SourceChannel};
use iaam_http::{HttpRequest, RequestAllowance};
use iaam_ingest::dedup::{
    self, DedupDecision, DocumentContext, IdentityScope, KnownRecord, RecordedFact,
};
use iaam_ingest::operation::NormalizationContext;
use iaam_ingest::{Rejection, Verdict, normalize};
use iaam_market::cbr::key_rate::key_rate_request;
use iaam_market::cbr::{daily_request, dynamic_request};
use iaam_market::moex::{HistoryQuery, history_request};
use iaam_market::{
    AccruedInterestObservation, FxObservation, KeyRateObservation, PriceKind, PriceObservation,
};
use iaam_store::broker_snapshot::{BlockedArrivalOutcome, BrokerBlockedArrivalRecord};
use iaam_store::documents::BrokerCode;
use iaam_store::market::{
    AccruedInterestRow, Coverage, FxRow, KeyRateRow, PriceRow, RunHandle, RunOutcome, SeriesKey,
};
use iaam_store::sync_refusals::SyncRefusalRecord;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use time::Date;
use time::OffsetDateTime;
use uuid::Uuid;

#[path = "sync/fee_rounding.rs"]
mod fee_rounding;
#[path = "sync_splits.rs"]
mod splits;

/// Why no control assertion was recorded, when none was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssertionsWithheld {
    /// The current portfolio does not describe any day in the requested interval.
    PortfolioDescribesAnotherDay { as_of: Date },
    /// A live portfolio observation is not a daily closing assertion.
    PortfolioObservationNotClosing { as_of: Option<Date> },
}

impl AssertionsWithheld {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::PortfolioDescribesAnotherDay { .. } => "portfolio_describes_another_day",
            Self::PortfolioObservationNotClosing { .. } => "portfolio_observation_not_closing",
        }
    }
}

/// What initiated one broker synchronisation.
///
/// The manual route presents a token, and every fact records that credential.
/// The daily queue presents none: the instance acts on the owner's standing
/// words, and recording a made-up token identifier would name a credential
/// nobody presented. `Schedule` therefore stamps no `declared_by` at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOrigin {
    /// A caller's token, stamped on every fact it declared.
    Token(PrincipalId),
    /// The daily queue, which presents no credential.
    Schedule,
}

impl SyncOrigin {
    /// How the log names the origin: never a token, never the owner's id.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Token(_) => "token",
            Self::Schedule => "schedule",
        }
    }

    fn declare(self, provenance: Provenance) -> Provenance {
        match self {
            Self::Token(principal) => provenance.with_declared_by(principal),
            Self::Schedule => provenance,
        }
    }
}

/// Result of synchronising one channel for one interval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub recorded: Vec<Verdict>,
    pub duplicates: usize,
    pub possible_duplicates: usize,
    /// Rows this synchronisation set aside with a reason instead of
    /// recording — rejected as unreadable, or quarantined as unrecordable.
    /// A count over `recorded`, published because the owner asks "how much
    /// did not come through" before reading the rows (iaam-vg8te.1.2).
    pub set_aside: usize,
    pub assertions: usize,
    pub assertions_withheld: Option<AssertionsWithheld>,
    /// True when this sync recorded the binding itself: no binding stood,
    /// the access saw exactly one account, and it was taken. The binding
    /// itself is read through the account's own route, not repeated here.
    pub binding_recorded: bool,
    /// True when the channel reported a trade whose settlement evidence falls
    /// outside the requested interval. The fact is kept, but the interval is
    /// not covered: a scheduled run reports this instead of claiming a whole
    /// read.
    pub out_of_interval_trade: bool,
}

impl SyncOutcome {
    /// Why the requested interval is not fully covered, or `None` when it is.
    ///
    /// The code is stable and carries no row, no account number and no body:
    /// it is what the daily queue logs beside its range and outcome.
    #[must_use]
    pub fn partial_reason(&self) -> Option<&'static str> {
        if self.out_of_interval_trade {
            Some("out_of_interval_trade")
        } else if self.set_aside > 0 {
            Some("rows_set_aside")
        } else {
            self.assertions_withheld.map(AssertionsWithheld::code)
        }
    }
}

/// How long a whole broker sync may take, from its start.
///
/// Every request of the sync — each operations page, then the portfolio —
/// is made under this one deadline, so a broker that slows to a crawl ends
/// the sync with a refusal instead of holding its account indefinitely.
pub const SYNC_DEADLINE: Duration = Duration::from_secs(15 * 60);
/// Maximum transport attempts one broker sync may send, retries included.
///
/// The sync mints one allowance and carries it through account discovery,
/// session exchange, operations pages and portfolio.
pub const BROKER_SYNC_REQUEST_CEILING: u32 = 300;

/// Why a broker row whose identifier the journal already holds is set aside.
///
/// One sentence, one place: the accepted rows and the journal rows are refused
/// for the same reason, and the owner reads the same words whichever of the two
/// the broker sent (`iaam-mkbfh.9`, ALX-2713 finding 2).
const CHANGED_UNDER_RECORDED_IDENTITY: &str = concat!(
    "the broker states an identifier this journal already records with different content: ",
    "a recorded fact is corrected through the corrections route, never re-sent under its ",
    "own identity, so this row is set aside until it is settled"
);

/// One visible broker account and its existing binding for this owner.
pub struct ListedBrokerAccount {
    pub description: crate::ports::BrokerAccountDescription,
    pub bound_account: Option<AccountId>,
}

/// Read the access's accounts and existing bindings without changing owner or sync data.
pub async fn list_broker_accounts(
    services: &AppServices,
    principal: &Principal,
    broker: &BrokerCode,
) -> Result<Vec<ListedBrokerAccount>, AppError> {
    if !principal.scope.may_submit() {
        return Err(AppError::Invalid {
            field: "scope".to_owned(),
            expected: "permission to list broker accounts".to_owned(),
            actual: principal.scope.code().to_owned(),
        });
    }
    let channel = services
        .channels
        .clone()
        .open(principal.owner, broker.as_str())
        .await?;
    let allowance = RequestAllowance::new(BROKER_SYNC_REQUEST_CEILING);
    let known = Vec::new();
    let descriptions = channel
        .fetch_account_descriptions(BrokerRequestContext {
            deadline: Some(tokio::time::Instant::now().into_std() + SYNC_DEADLINE),
            allowance: &allowance,
            known: &known,
        })
        .await
        .map_err(broker_error)?;
    let mut bindings = std::collections::HashMap::new();
    for account in services.store.list_accounts(principal.owner).await? {
        if let Some(number) = services
            .store
            .broker_account_binding(principal.owner, account.id, broker)
            .await?
        {
            bindings.insert(number, account.id);
        }
    }
    Ok(descriptions
        .into_iter()
        .map(|description| ListedBrokerAccount {
            bound_account: bindings.get(&description.broker_account).copied(),
            description,
        })
        .collect())
}

/// The accounts a broker sync is running for, in this process.
///
/// Two syncs of one account would each read the journal before the other
/// wrote to it, and each send the broker the same requests against one
/// budget. In memory is enough: one process serves the instance.
#[derive(Debug, Default)]
pub struct RunningSyncs(Mutex<HashSet<(OwnerId, AccountId)>>);

impl RunningSyncs {
    /// Whether some run holds `(owner, account)` right now.
    ///
    /// The daily queue asks before it opens a channel: an account a manual sync
    /// occupies needs no connection, no access read and no dictionary write,
    /// and opening one only to be refused put the queue's writes beside the
    /// sync's own for every minute of the hold.
    #[must_use]
    pub fn is_held(&self, owner: OwnerId, account: AccountId) -> bool {
        self.running().contains(&(owner, account))
    }

    /// Claims `(owner, account)` for one sync, or refuses while another holds it.
    fn claim(&self, owner: OwnerId, account: AccountId) -> Result<SyncClaim<'_>, AppError> {
        if self.running().insert((owner, account)) {
            Ok(SyncClaim {
                running: self,
                key: (owner, account),
            })
        } else {
            Err(AppError::AccountSyncInProgress {
                account: account.inner().to_string(),
            })
        }
    }

    // A panic while the set is held leaves it consistent — every change is
    // one insert or one remove — so a poisoned lock is still a usable one.
    fn running(&self) -> MutexGuard<'_, HashSet<(OwnerId, AccountId)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One running sync's hold on its account, released however the sync ends:
/// an answer, an error or a panic.
struct SyncClaim<'a> {
    running: &'a RunningSyncs,
    key: (OwnerId, AccountId),
}

impl Drop for SyncClaim<'_> {
    fn drop(&mut self) {
        self.running.running().remove(&self.key);
    }
}

/// Retrieves the broker's operations and portfolio and records new facts.
///
/// Matching against the existing journal is performed before calling the store:
/// both gates apply the channel's declared identity scope to source operation identifiers.
/// Reconciliation of two independent channels must still recognise the same operation even
/// from different sources. A probable duplicate of a **keyed** row is not removed: it is a
/// hint at the §10.6 level, so it enters the journal as a new fact. A row that names no
/// identity of its own does not — the hint there would be the only thing standing between
/// the journal and a second copy of one line, and ADR 0042 point 4 keeps such a row refused
/// instead.
/// One broker synchronisation, whole: which broker the binding is kept
/// under, whose account the facts belong to, and the interval to read.
///
/// A struct rather than five loose arguments so that adding one does not
/// silently reorder the ones already there (§15.1), the way
/// [`MarketSyncRequest`] does for the market sync beside it. The channel is
/// deliberately not a field: it is a live connection the caller opened, not
/// a description of what is being asked.
#[derive(Debug, Clone)]
pub struct BrokerSyncRequest {
    pub broker_code: BrokerCode,
    pub account: AccountId,
    pub from: Date,
    pub to: Date,
}

/// One broker synchronisation presented by a caller's token.
///
/// The credential's scope is checked here, and the token's identifier is what
/// every fact this sync records names. The daily queue does not come through
/// this door: it presents no token, and
/// [`sync_broker_scheduled`] says so.
pub async fn sync_broker(
    services: &AppServices,
    principal: &Principal,
    broker: &dyn BrokerChannel,
    request: BrokerSyncRequest,
) -> Result<SyncOutcome, AppError> {
    if !principal.scope.may_submit() {
        return Err(AppError::Invalid {
            field: "scope".to_owned(),
            expected: "permission to synchronise the broker".to_owned(),
            actual: principal.scope.code().to_owned(),
        });
    }
    sync_broker_as(
        services,
        principal.owner,
        SyncOrigin::Token(PrincipalId(principal.token_id)),
        broker,
        request,
    )
    .await
}

/// One broker synchronisation presented by the daily queue.
///
/// The same scenario, the same account lock and the same atomic write as the
/// HTTP route; only the initiator differs. No token is forged: the facts name
/// no `declared_by`, which is the honest answer for an instance acting on its
/// owner's standing words.
pub async fn sync_broker_scheduled(
    services: &AppServices,
    owner: OwnerId,
    broker: &dyn BrokerChannel,
    request: BrokerSyncRequest,
) -> Result<SyncOutcome, AppError> {
    sync_broker_as(services, owner, SyncOrigin::Schedule, broker, request).await
}

/// Retrieves the broker's operations and portfolio and records new facts.
#[tracing::instrument(
    name = "broker_sync",
    skip_all,
    fields(
        broker = %request.broker_code.as_str(),
        account = %request.account.inner(),
        from = %request.from,
        to = %request.to,
        initiator = origin.code()
    )
)]
async fn sync_broker_as(
    services: &AppServices,
    owner: OwnerId,
    origin: SyncOrigin,
    broker: &dyn BrokerChannel,
    request: BrokerSyncRequest,
) -> Result<SyncOutcome, AppError> {
    let BrokerSyncRequest {
        broker_code,
        account,
        from,
        to,
    } = request;

    tracing::info!(
        phase = "start",
        initiator = origin.code(),
        "broker sync started"
    );
    let _claim = services.running_syncs.claim(owner, account)?;
    // Gateway timers and this deadline must share Tokio's clock, including
    // when the runtime clock is paused independently of real setup time.
    let deadline = Some(tokio::time::Instant::now().into_std() + SYNC_DEADLINE);
    let allowance = RequestAllowance::new(BROKER_SYNC_REQUEST_CEILING);
    // A broker may return an operation outside its requested interval. Its exact
    // recorded identity still avoids redundant enrichment, wherever it was dated.
    //
    // This reading is a **hint for the fetch, and never the decision**: what is
    // a duplicate is decided inside the transaction, against the journal as it
    // stands there, because a sync that fetched for minutes would otherwise
    // decide from a reading taken before its first network call (ADR 0042
    // point 2).
    let initial_known = known_records(&services.store.load_events_through(owner, Date::MAX).await?);
    let broker_context = BrokerRequestContext {
        deadline,
        allowance: &allowance,
        known: &initial_known,
    };

    // The account the broker is asked for is its own number, never our
    // identifier (`iaam-xzz5.3.2`). A stored binding is the word that stands;
    // without one the access is asked what it sees: exactly one number is
    // taken and held for the binding, several are refused with the
    // candidates named — the owner binds one, the sync never guesses — and
    // none is refused too. Every refusal below happens before anything is
    // fetched for the interval or written to the journal.
    let binding = services
        .store
        .broker_account_binding(owner, account, &broker_code)
        .await?;
    let (broker_account, pending_binding) = match binding {
        Some(number) => (number, None),
        None => {
            let candidates = broker
                .fetch_accounts(broker_context)
                .await
                .map_err(broker_error)?
                .into_iter()
                .map(|account| account.broker_account)
                .collect::<Vec<_>>();
            match candidates.as_slice() {
                [] => {
                    return Err(AppError::BrokerAccountUnseen {
                        broker: broker_code.as_str().to_owned(),
                    });
                }
                [one] => (one.clone(), Some(one.clone())),
                several => {
                    return Err(AppError::BrokerAccountAmbiguous {
                        broker: broker_code.as_str().to_owned(),
                        candidates: several.to_vec(),
                    });
                }
            }
        }
    };

    tracing::info!(
        phase = "fetch_operations",
        status = "start",
        "broker sync phase"
    );
    let parsed = broker
        .fetch_operations(account, &broker_account, from, to, broker_context)
        .await
        .map_err(broker_error)?;
    tracing::info!(
        phase = "fetch_operations",
        status = "complete",
        accepted = parsed.accepted.len() + parsed.journal.len() + parsed.pending_redemptions.len(),
        quarantined = parsed.quarantined.len(),
        "broker sync phase complete"
    );
    let channel = broker.channel();
    let split_aware = broker.uses_moex_splits();
    let mut accepted = parsed.accepted;
    // A gateway may filter by order date while the fact uses its trade date.
    // Keep the fact, but do not assert completeness for an interval it falls
    // outside. A movement in either requested axis is intentionally in the
    // response; one outside both is retained, but bars confirmation.
    let has_out_of_interval_trade = parsed.has_out_of_interval_trade
        || accepted.iter().any(|operation| {
            operation.dates.trade.is_some_and(|trade| {
                let in_accounting = (from..=to).contains(&trade);
                let in_quantity = split_aware
                    && operation.source_time.is_some_and(|time| {
                        let day = iaam_core::event::quantity::moscow_day(
                            trade.with_time(time).assume_utc(),
                        );
                        (from..=to).contains(&day)
                    });
                !in_accounting && !in_quantity
            })
        });
    // A row that names no identity of its own is given the one its channel's
    // statement order implies, and only when the channel states that order
    // (ADR 0042 point 4). It is stamped here, while the list is still the
    // channel's: the write below sorts the rows by date, and the occurrence a
    // key counts is the channel's, not this sync's (iaam-mkbfh.2).
    if broker.same_day_rows_keep_their_order() {
        let stamped = dedup::stamp_statement_row_keys(&mut accepted, channel.source);
        if stamped > 0 {
            tracing::debug!(
                phase = "map",
                rows = stamped,
                source = %channel.source.inner(),
                "keyless broker rows given their statement occurrence"
            );
        }
    }
    // Both answers are fetched before the first write: a portfolio that fails
    // after the operations were recorded would leave a journal the refusal
    // claims is unchanged. An out-of-interval trade withholds every
    // assertion, so its portfolio is not asked for at all. A split-aware
    // channel still reads it: its cash and non-position claims stand.
    tracing::info!(
        phase = "fetch_portfolio",
        status = "start",
        "broker sync phase"
    );
    let snapshot = if has_out_of_interval_trade && !split_aware {
        tracing::info!(
            phase = "fetch_portfolio",
            status = "skipped",
            reason = "out_of_interval_trade",
            claims = 0,
            refused = 0,
            "broker sync phase complete"
        );
        None
    } else {
        let snapshot = broker
            .fetch_portfolio(account, &broker_account, to, broker_context)
            .await
            .map_err(broker_error)?;
        tracing::info!(
            phase = "fetch_portfolio",
            status = "complete",
            claims = snapshot.claims.len(),
            refused = snapshot.refused.len(),
            "broker sync phase complete"
        );
        Some(snapshot)
    };
    // The sync's fetches have succeeded — both answers, wherever the
    // portfolio is asked for at all: an out-of-interval trade withholds
    // every assertion, so its portfolio is never requested. Only now does
    // the discovery made above stand. A sync that fails before this point
    // — a fetch refused, unreadable, or past its deadline — leaves no
    // binding, so a retry asks the access what it sees again instead of
    // trusting a number nothing confirmed.
    //
    // Everything the sync writes from here is one transaction, opened after
    // the last network call (ADR 0042 point 1): the binding, every fact, the
    // coverage gap, the assertions and the owner's refusal questions land
    // together or not at all, and a read that depends on this sync's own
    // earlier writes sees them (point 2), including the payment schedule read
    // for each journal fact.
    // MOEX's public register is a network read, so it is taken before the
    // transaction opens; what it means for the journal is decided inside it.
    let split = if split_aware {
        let register = splits::read_register(services, broker_context).await;
        let instruments = if register.is_ok() {
            services.directory.list_instruments().await?
        } else {
            Vec::new()
        };
        Some(SplitWrite {
            register,
            instruments,
        })
    } else {
        None
    };
    let write = SyncWrite {
        owner,
        origin,
        account,
        from,
        to,
        broker_code: broker_code.clone(),
        channel: channel.clone(),
        identity_scope: broker.identity_scope(),
        today: services.clock.today(),
        accepted,
        report_backed_fills: parsed.report_backed_fills,
        fill_commission_orders: parsed.fill_commission_orders,
        quarantined: parsed.quarantined,
        journal: journal_rows(parsed.journal, parsed.pending_redemptions),
        snapshot,
        pending_binding,
        broker_account: broker_account.clone(),
        deadline: broker_context.deadline,
        out_of_interval_trade: has_out_of_interval_trade,
        split,
    };
    let work = move |tx: &mut dyn StoreTx| -> Result<TxResult, AppError> {
        let written = write_sync(tx, write)?;
        Ok(Box::new(written) as TxResult)
    };
    let written = services.store.transact(Box::new(work)).await?;
    let SyncWritten {
        outcome,
        diagnostic_instruments,
        missing_fund_units,
    } = *written
        .downcast::<SyncWritten>()
        .map_err(|_| AppError::Store("broker sync returned an unexpected result".to_owned()))?;
    // The channel's own diagnostics are asked for only once the attempt has
    // committed: they advise the owner, and nothing this sync writes depends
    // on their answer.
    if !missing_fund_units.is_empty() {
        broker
            .diagnose_missing_fund_units(
                &missing_fund_units.into_iter().collect::<Vec<_>>(),
                &broker_account,
                (from, to),
                broker_context,
            )
            .await;
    }
    if !diagnostic_instruments.is_empty() {
        broker
            .diagnose_instruments(
                &diagnostic_instruments.into_iter().collect::<Vec<_>>(),
                &broker_account,
                (from, to),
                broker_context,
            )
            .await;
    }
    Ok(outcome)
}

/// One sync's writes, as the value its transaction runs.
///
/// The network is over before this exists: it carries the fetch results and the
/// binding the access's discovery earned. Its journal facts are enriched from
/// the payment schedule inside the transaction, where that read belongs.
struct SyncWrite {
    owner: OwnerId,
    /// What presented these rows: a caller's token, or the daily queue.
    origin: SyncOrigin,
    account: AccountId,
    from: Date,
    to: Date,
    broker_code: BrokerCode,
    channel: SourceChannel,
    identity_scope: IdentityScope,
    /// The day this sync runs, which dates a portfolio answer that names none.
    today: Date,
    accepted: Vec<iaam_ingest::operation::SubmittedOperation>,
    report_backed_fills: BTreeSet<String>,
    fill_commission_orders: Vec<FillCommissionOrder>,
    quarantined: Vec<Quarantined>,
    /// Journal facts and pending redemptions, in the order they are resolved.
    journal: Vec<JournalRow>,
    /// The portfolio answer; `None` when an out-of-interval trade withheld it.
    snapshot: Option<PortfolioSnapshot>,
    /// The binding the access's discovery earned, if no binding stood.
    pending_binding: Option<String>,
    /// The broker number this sync asked for, whatever earned it: the stored
    /// binding, or the one discovery found. Checked again inside the
    /// transaction, because a binding another request records while this sync
    /// is on the network would make the facts it fetched someone else's.
    broker_account: String,
    /// The sync's deadline, so the audit stops before it as the diagnostics do.
    deadline: Option<std::time::Instant>,
    /// Whether the channel reported a trade whose settlement evidence falls
    /// outside the requested interval.
    out_of_interval_trade: bool,
    /// What a channel that processes MOEX stock splits needs besides its
    /// operations; `None` for every other channel.
    split: Option<SplitWrite>,
}

/// The network reads the split planner needs, taken before the transaction.
struct SplitWrite {
    /// MOEX ISS's register, or why it could not be read whole.
    register: Result<Vec<iaam_market::moex::StockSplit>, String>,
    instruments: Vec<crate::ports::InstrumentView>,
}

/// One journal row in the write's order: a supplied fact, or a pending
/// redemption resolved as the write reaches it. Both are enriched from the
/// schedule inside the transaction.
type JournalRow = (
    Date,
    Result<iaam_ingest::SubmittedJournalEvent, PendingFullRedemption>,
);

/// What one sync's transaction leaves behind: its answer, and the instruments
/// the channel is asked about once the transaction has committed.
struct SyncWritten {
    outcome: SyncOutcome,
    diagnostic_instruments: BTreeSet<InstrumentId>,
    missing_fund_units: BTreeSet<InstrumentId>,
}

/// The journal facts and pending redemptions, in the date order the write
/// resolves them.
fn journal_rows(
    facts: Vec<iaam_ingest::SubmittedJournalEvent>,
    pending_redemptions: Vec<PendingFullRedemption>,
) -> Vec<JournalRow> {
    let mut rows: Vec<JournalRow> = facts
        .into_iter()
        .map(|submitted| {
            let date = match &submitted.fact {
                iaam_ingest::JournalFact::CorporateAction(action) => action.effective_date(),
                iaam_ingest::JournalFact::OfferExercise { day, .. } => *day,
            };
            (date, Ok(submitted))
        })
        .chain(
            pending_redemptions
                .into_iter()
                .map(|pending| (pending.effective_date, Err(pending))),
        )
        .collect();
    rows.sort_by_key(|(date, _)| *date);
    rows
}

/// One sync's writes in one transaction: the binding, every fact, the coverage
/// gap, the assertions and the owner's refusal questions land together or not
/// at all (ADR 0042 point 1), and a read that depends on this sync's own
/// earlier writes — the holding an outbound transfer would take below zero, the
/// position a full redemption retires — sees them because it runs inside the
/// same transaction (point 2).
fn write_sync(tx: &mut dyn StoreTx, write: SyncWrite) -> Result<SyncWritten, AppError> {
    let SyncWrite {
        owner,
        origin,
        account,
        from,
        to,
        broker_code,
        channel,
        identity_scope,
        today,
        mut accepted,
        report_backed_fills,
        fill_commission_orders,
        quarantined,
        journal,
        snapshot,
        pending_binding,
        broker_account,
        deadline,
        out_of_interval_trade,
        split,
    } = write;
    let split_aware = split.is_some();

    // The journal the write is decided against is read **here**, inside the
    // transaction. It sees every fact another request recorded while this
    // one was fetching (ADR 0042 point 2). The pre-fetch reading was a hint
    // that spared the channel redundant lookups.
    //
    // It is read **once**, and every position question the write asks is
    // answered from that reading plus the rows it appends itself
    // (`iaam-mkbfh.9`, ALX-2712 finding 3). The read is bounded by the last day
    // any of those questions is dated: the interval's own end, the rows about
    // to be written and the redemptions about to be resolved.
    let journal_bound = accepted
        .iter()
        .filter_map(|row| row.dates.effective_date())
        .chain(journal.iter().map(|(day, _)| *day))
        .chain(std::iter::once(to))
        .max()
        .unwrap_or(to);
    let mut instrument_kinds = std::collections::BTreeMap::new();
    let mut journal_read = SyncJournal::new(tx.load_events_through(owner, journal_bound)?);
    let mut known = known_records(journal_read.through(journal_bound));
    let (mut operation_ids, mut idempotency_keys) = (BTreeSet::new(), BTreeSet::new());
    let mut repeated_keys = HashSet::new();
    let keys = accepted
        .iter()
        .map(|row| {
            (
                row.source_operation_id.as_deref(),
                row.idempotency_key.as_deref(),
            )
        })
        .chain(journal.iter().map(|(_, row)| match row {
            Ok(row) => (
                row.source_operation_id.as_deref(),
                row.idempotency_key.as_deref(),
            ),
            Err(row) => (
                Some(row.source_operation_id.as_str()),
                Some(row.idempotency_key.as_str()),
            ),
        }));
    for (operation_id, idempotency_key) in keys {
        if let Some(key) = operation_id
            && !operation_ids.insert(key)
        {
            repeated_keys.insert(key);
        }
        if let Some(key) = idempotency_key
            && !idempotency_keys.insert(key)
        {
            repeated_keys.insert(key);
        }
    }
    let commission_candidates: Vec<_> = fill_commission_orders
        .iter()
        .filter(|order| {
            identity_scope == IdentityScope::Account
                && order.broker_account == broker_account
                && order
                    .fills
                    .iter()
                    .all(|fill| fill.reported_commission.is_none())
        })
        .collect();
    let order_prefixes: Vec<_> = commission_candidates
        .iter()
        .map(|order| {
            (
                order.source_prefix.as_str(),
                order.idempotency_prefix.as_str(),
            )
        })
        .collect();
    let later =
        if operation_ids.is_empty() && idempotency_keys.is_empty() && order_prefixes.is_empty() {
            Vec::new()
        } else {
            tx.load_events_by_broker_keys_after(
                owner,
                (
                    channel.source,
                    (identity_scope == IdentityScope::Account).then_some(account),
                ),
                journal_bound,
                BrokerJournalKeys {
                    operation_ids: &operation_ids.iter().copied().collect::<Vec<_>>(),
                    idempotency_keys: &idempotency_keys.iter().copied().collect::<Vec<_>>(),
                    order_prefixes: &order_prefixes,
                },
            )?
        };
    // Extra hits for order membership do not participate in ordinary dedup.
    for event in later.iter().filter(|event| {
        event.provenance.source_operation_id().is_some_and(|key| {
            event.provenance.source() == channel.source
                && (identity_scope != IdentityScope::Account || event.account == account)
                && operation_ids.contains(key)
        }) || event
            .idempotency_key
            .as_deref()
            .is_some_and(|key| idempotency_keys.contains(key))
    }) {
        known.push(known_record(event, event.id));
    }

    // The binding is rechecked for the same reason. A number another request
    // bound while this sync was on the network is not the number this sync
    // asked for, so the facts it holds are about another account's access and
    // the whole attempt is refused rather than written under this one.
    if let Some(bound) = tx.broker_account_binding(owner, account, &broker_code)?
        && bound != broker_account
    {
        return Err(AppError::Conflict {
            what: format!(
                "the broker account bound to account {} changed while this sync ran: the \
                 synchronisation fetched {} and the binding now names {}",
                account.inner(),
                broker_account,
                bound
            ),
        });
    }
    // A split-aware channel adopts its discovery with the movement batch below,
    // which rechecks the binding itself.
    let discovered = pending_binding.is_some();
    let mut binding_recorded = match pending_binding {
        Some(number) if !split_aware => {
            // A binding that appeared in the meantime is not written twice: the
            // insert is the same fact, and the number was checked to be this
            // sync's above.
            if tx
                .broker_account_binding(owner, account, &broker_code)?
                .is_none()
            {
                tx.record_broker_account_binding(owner, account, &broker_code, number)?;
            }
            true
        }
        _ => false,
    };
    let normalization = NormalizationContext {
        owner,
        source: channel.source,
        parser_version: channel.parser_version.clone(),
    };
    let rounding_repeats = fee_rounding::prove_repeats(
        &commission_candidates,
        journal_read.through(journal_bound).iter().chain(&later),
        &accepted,
        &repeated_keys,
        &normalization,
        account,
    );
    tracing::info!(
        phase = "map",
        status = "start",
        accepted = accepted.len() + journal.len(),
        "broker sync phase start"
    );
    let mut diagnostic_instruments = if split_aware {
        BTreeSet::new()
    } else {
        audit_outbound_transfers(journal_read.through(to), account, deadline)?
    };
    let mut missing_fund_units = std::collections::BTreeSet::new();
    let mut recorded = Vec::new();
    let mut duplicates = 0;
    let mut possible_duplicates = 0;
    // Every refused row is named. A row the source identified is keyed by that
    // identifier; one it did not is keyed by a fingerprint of its raw payload,
    // which a later import of the same unchanged row reproduces exactly. A
    // portfolio row the channel reported but nothing here could turn into a
    // claim is refused the same way — an operation and a position are set
    // aside alike (iaam-vg8te.1.2).
    // The same set-aside rows are built twice on purpose: the gap event keeps
    // what the attempt was — keys and dimensions, nothing more — while the
    // refusal records keep what the owner can act on — each row with its
    // reason and original payload (iaam-vg8te.1.2). The records are written
    // with everything else this attempt writes, so nothing of a killed attempt
    // reaches the owner; see [`keep_refusal_questions`].
    let refusal_context = RefusalContext {
        owner,
        account,
        channel: &channel,
        from,
        to,
    };
    let mut refusals: Vec<RefusedRow> = Vec::new();
    let mut refusal_records: Vec<SyncRefusalRecord> = Vec::new();
    let quarantined_rows = quarantined.iter().chain(
        snapshot
            .as_ref()
            .map(|snapshot| snapshot.refused.as_slice())
            .unwrap_or_default(),
    );
    for (row_index, row) in quarantined_rows.enumerate() {
        tracing::debug!(
            phase = "map",
            row_index,
            operation_type = quarantined_operation_type(&row.raw),
            reason = %row.reason,
            "broker sync row quarantined"
        );
        let key = SourceRowKey {
            source: channel.source,
            row: fingerprint_of(&row.raw),
        };
        let dimensions = row.dimensions.clone();
        refusals.push(RefusedRow {
            split: None,
            key: key.clone(),
            dimensions: dimensions.clone(),
        });
        refusal_records.push(refusal_record(
            &refusal_context,
            &key,
            &dimensions,
            row.reason.clone(),
            serde_json::to_string(&row.raw).unwrap_or_else(|_| row.raw.to_string()),
        ));
    }

    // Mapping and appending share the loop so deduplication sees prior writes.
    tracing::info!(
        phase = "write",
        status = "start",
        rows = accepted.len() + journal.len(),
        "broker sync phase start"
    );
    // Broker pages may arrive newest first. Earlier buys must stand before
    // checking a later outbound transfer against the journal.
    accepted.sort_by_key(|operation| {
        (
            operation.dates.effective_date(),
            operation.source_time.is_none(),
            operation.source_time,
        )
    });
    // A split-aware channel's movements are admitted by the batch planner below,
    // in quantity order, so within this loop only a provisional view stands
    // for the rows already seen.
    let mut assessments = if split_aware {
        known.clone()
    } else {
        Vec::new()
    };
    let mut deferred = Vec::new();
    for (row_index, operation) in accepted.into_iter().enumerate() {
        let context = DocumentContext {
            account: operation.account,
            document: None,
            sheet: None,
            row: None,
            broker_api_source: Some(channel.source),
            identity_scope,
        };
        let normalized = match normalize(&operation, &normalization) {
            Ok(normalized) => normalized,
            Err(rejection) => {
                tracing::debug!(
                    phase = "map",
                    row_index,
                    operation_type = operation_kind_name(&operation.kind),
                    reason = "normalization_rejected",
                    field = %rejection.field,
                    "broker sync row rejected"
                );
                let row = refused_row(&operation, channel.source);
                refusals.push(row.clone());
                refusal_records.push(refusal_record(
                    &refusal_context,
                    &row.key,
                    &row.dimensions,
                    rejection_sentence(&rejection),
                    serde_json::to_string(&operation)
                        .unwrap_or_else(|_| format!("{:?}", operation.dates)),
                ));
                recorded.push(Verdict::Rejected { rejection });
                continue;
            }
        };
        let mut event = normalized.event;
        event.provenance = origin.declare(event.provenance);
        if let Some(rejection) = crate::scenarios::ingest::structural_rejection(&event, "operation")
        {
            tracing::debug!(
                phase = "map",
                row_index,
                operation_type = operation_kind_name(&operation.kind),
                reason = "structure_rejected",
                field = %rejection.field,
                "broker sync row rejected"
            );
            let row = refused_row(&operation, channel.source);
            refusals.push(row.clone());
            refusal_records.push(refusal_record(
                &refusal_context,
                &row.key,
                &row.dimensions,
                rejection_sentence(&rejection),
                serde_json::to_string(&operation)
                    .unwrap_or_else(|_| format!("{:?}", operation.dates)),
            ));
            recorded.push(Verdict::Rejected { rejection });
            continue;
        }
        if let Some(reason) = crate::scenarios::ingest::missing_bond_accrued_interest_quarantine(
            tx,
            &event,
            &mut instrument_kinds,
        )? {
            tracing::debug!(
                phase = "map",
                row_index,
                operation_type = operation_kind_name(&operation.kind),
                reason = "missing_bond_accrued_interest",
                "broker sync row quarantined"
            );
            let mut row = refused_row(&operation, channel.source);
            row.dimensions = [Dimension::Cash, Dimension::Positions]
                .into_iter()
                .collect();
            refusals.push(row.clone());
            refusal_records.push(refusal_record(
                &refusal_context,
                &row.key,
                &row.dimensions,
                reason.clone(),
                serde_json::to_string(&operation)
                    .unwrap_or_else(|_| format!("{:?}", operation.dates)),
            ));
            recorded.push(Verdict::Quarantined { reason });
            continue;
        }
        let from_report = operation
            .idempotency_key
            .as_ref()
            .is_some_and(|key| report_backed_fills.contains(key));
        let seen: &[KnownRecord] = if split_aware { &assessments } else { &known };
        let (decision, rule) = if from_report {
            dedup::assess_report_execution(&operation, &context, seen, Some(&event))
        } else {
            dedup::assess_operation(&operation, &context, seen, Some(&event))
        };
        let (decision, rule) = resolve_trade_accrued_conflict(
            tx,
            &event,
            seen,
            decision,
            rule,
            &mut instrument_kinds,
        )?;
        let (decision, rule) = match decision {
            DedupDecision::Conflict { key, existing }
                if operation
                    .idempotency_key
                    .as_ref()
                    .and_then(|key| rounding_repeats.get(key))
                    == Some(&existing) =>
            {
                (
                    DedupDecision::Duplicate { key, existing },
                    dedup::DedupRule::KeyMatchCommissionRounding,
                )
            }
            decision => (decision, rule),
        };
        trace_dedup_decision(
            row_index,
            channel.source,
            operation.source_operation_id.as_deref().unwrap_or(""),
            &decision,
            rule,
        );
        let possible_duplicate = match &decision {
            DedupDecision::PossibleDuplicate { of, level } => Some((*of, *level)),
            DedupDecision::Duplicate { .. }
            | DedupDecision::Conflict { .. }
            | DedupDecision::Fresh => None,
        };
        match decision {
            DedupDecision::Duplicate { existing, .. } => {
                duplicates += 1;
                recorded.push(Verdict::Duplicate { existing });
                continue;
            }
            // The broker states an identifier it already used and a different
            // fact under it. Not a duplicate, and not written either: the row
            // the journal holds is the owner's record of a fact the broker has
            // since changed, and a fact is corrected, never re-sent
            // (`POST /v1/corrections`). Set aside, it stays in front of him
            // until he settles it — reported as a duplicate it was gone
            // (`iaam-mkbfh.9`, ALX-2713 finding 2).
            DedupDecision::Conflict { existing, .. } => {
                let reason = CHANGED_UNDER_RECORDED_IDENTITY;
                tracing::debug!(
                    phase = "map",
                    row_index,
                    operation_type = operation_kind_name(&operation.kind),
                    reason = "same_identifier_other_content",
                    source_operation_id = ?operation.source_operation_id,
                    source = %channel.source.inner(),
                    recorded_event = %existing.inner(),
                    "broker sync row set aside: its identifier is recorded with other content"
                );
                let row = refused_row(&operation, channel.source);
                refusals.push(row.clone());
                refusal_records.push(refusal_record(
                    &refusal_context,
                    &row.key,
                    &row.dimensions,
                    reason.to_owned(),
                    serde_json::to_string(&operation)
                        .unwrap_or_else(|_| format!("{:?}", operation.dates)),
                ));
                recorded.push(Verdict::Quarantined {
                    reason: reason.to_owned(),
                });
                continue;
            }
            DedupDecision::Fresh | DedupDecision::PossibleDuplicate { .. } => {}
        }
        // A row that names **no** identity of its own and matches a recorded
        // fact only by its content is not written (ADR 0042 point 4). The match
        // is a hint, not an identity: filing it topped the journal up with a
        // second copy of the same line whenever the channel's order was not a
        // fact, and the `possible_duplicate` verdict made that look deliberate.
        // A channel that states the order of identical rows stamped a key
        // above, so such a row never arrives here; one that does is refused
        // with its reason, which is how the owner is asked to settle it.
        if possible_duplicate.is_some()
            && operation.source_operation_id.is_none()
            && operation.idempotency_key.is_none()
        {
            let reason = "row names no identity of its own and matches a recorded fact only \
                          by content: the channel states no stable order for identical rows, so \
                          the match is a hint and not an identity; settle it and feed it again \
                          with a source identifier";
            tracing::debug!(
                phase = "map",
                row_index,
                operation_type = operation_kind_name(&operation.kind),
                reason = "keyless_possible_duplicate",
                source = %channel.source.inner(),
                "broker sync keyless row set aside as ambiguous"
            );
            let row = refused_row(&operation, channel.source);
            refusals.push(row.clone());
            refusal_records.push(refusal_record(
                &refusal_context,
                &row.key,
                &row.dimensions,
                reason.to_owned(),
                serde_json::to_string(&operation)
                    .unwrap_or_else(|_| format!("{:?}", operation.dates)),
            ));
            recorded.push(Verdict::Quarantined {
                reason: reason.to_owned(),
            });
            continue;
        }

        if split_aware {
            // Only movements that can still be refused by the quantity guard
            // must stay out of the provisional dedup view.
            if !matches!(
                event.kind,
                iaam_core::event::kind::EventKind::SecuritiesTransferOut { .. }
            ) {
                assessments.push(known_record(&event, event.id));
            }
            deferred.push((row_index, operation, event, possible_duplicate, rule));
            continue;
        }

        if let iaam_core::event::kind::EventKind::SecuritiesTransferOut {
            instrument,
            quantity,
        } = event.kind
        {
            // The holding is answered from the journal this sync read once and
            // keeps current, so it includes the rows written above.
            let held = held_quantity_before_transfer(&mut journal_read, &event)?;
            if held.0 < quantity.0 {
                let reason = "outbound securities transfer would take position below zero";
                tracing::debug!(
                    phase = "map",
                    source_operation_id = ?operation.source_operation_id,
                    instrument = %instrument.inner(),
                    held_quantity = %held.0.inner(),
                    requested_quantity = %quantity.0.inner(),
                    reason,
                    "broker outbound transfer set aside"
                );
                diagnostic_instruments.insert(instrument);
                let mut row = refused_row(&operation, channel.source);
                row.dimensions = [Dimension::Positions, Dimension::TaxBasis]
                    .into_iter()
                    .collect();
                refusal_records.push(refusal_record(
                    &refusal_context,
                    &row.key,
                    &row.dimensions,
                    reason.to_owned(),
                    serde_json::to_string(&operation).expect("operation serializes"),
                ));
                refusals.push(row);
                recorded.push(Verdict::Quarantined {
                    reason: reason.to_owned(),
                });
                continue;
            }
        }

        let result = tracing::info_span!(
            "broker_sync_row",
            row_index,
            operation_type = operation_kind_name(&operation.kind)
        )
        .in_scope(|| {
            crate::scenarios::ingest::append_checked_within(tx, vec![event.clone()], identity_scope)
        })?;
        if matches!(result.first(), Some(Recorded::Duplicate { .. })) {
            let reason =
                "storage reserved this row's identity but its content could not be verified";
            let row = refused_row(&operation, channel.source);
            refusal_records.push(refusal_record(
                &refusal_context,
                &row.key,
                &row.dimensions,
                reason.to_owned(),
                serde_json::to_string(&operation)
                    .unwrap_or_else(|_| format!("{:?}", operation.dates)),
            ));
            refusals.push(row);
            recorded.push(Verdict::Quarantined {
                reason: reason.to_owned(),
            });
            continue;
        }
        journal_read.appended(&event, &result);
        let verdict = verdict_from_recorded(&result, &mut duplicates);
        let verdict = possible_duplicate_verdict(
            PossibleDuplicateOf {
                row_index,
                operation: &operation,
                source: channel.source,
                possible: possible_duplicate,
                rule,
            },
            verdict,
            &mut possible_duplicates,
        );
        if let Some(event_id) = event_id_from_verdict(&verdict) {
            known.push(known_record(&event, event_id));
        }
        recorded.push(verdict);
    }

    // A split-aware channel's movements, the splits they cross and the gaps a
    // refused split leaves are admitted together, in quantity order.
    let mut position_confirmation_blocked = split_aware && out_of_interval_trade;
    if let Some(split) = split {
        // A position row this attempt refused leaves the quantity before any
        // split in this window unproven: the planner's fold cannot see a
        // movement the sync dropped, so it must not scale a balance on it.
        let position_gap_from = refusals
            .iter()
            .any(|row| row.dimensions.contains(&Dimension::Positions))
            .then_some(from);
        let batch = splits::Batch {
            owner,
            account,
            origin,
            broker: broker_code.clone(),
            number: broker_account.clone(),
            discovered,
            scope: identity_scope,
            from,
            through: to,
            position_gap_from,
            register: Some(split.register),
            instruments: split.instruments,
            movements: deferred
                .iter()
                .map(|(_, _, event, _, _)| event.clone())
                .collect(),
        };
        let mut batch_result = splits::plan_and_write(tx, batch)?;
        binding_recorded |= batch_result.binding_recorded;
        position_confirmation_blocked |=
            batch_result.position_confirmation_blocked || !batch_result.refusals.is_empty();
        let mut inserted = HashMap::new();
        for (event, appended) in &batch_result.appended {
            journal_read.appended(event, std::slice::from_ref(appended));
            if let Recorded::Inserted { id } = appended {
                inserted.insert(*id, event);
            }
        }
        for refusal in batch_result.refusals {
            let key = SourceRowKey {
                source: iaam_core::event::corporate_action::MOEX_ISS_SPLIT_SOURCE,
                row: RowName::Given(refusal.row),
            };
            let dimensions: BTreeSet<Dimension> = [Dimension::Positions, Dimension::TaxBasis]
                .into_iter()
                .collect();
            let reason = format!("MOEX ISS split on {}: {}", refusal.date, refusal.reason);
            let mut record = refusal_record(
                &refusal_context,
                &key,
                &dimensions,
                reason.clone(),
                refusal.raw,
            );
            if let Some(position) = refusal.position {
                // The typed gap was written with the movement batch and uses
                // its historical boundary, not the requested operation start.
                record.range_from = position.effective_date.to_string();
            } else {
                refusals.push(RefusedRow {
                    key,
                    dimensions,
                    split: None,
                });
            }
            refusal_records.push(record);
            recorded.push(Verdict::Quarantined { reason });
        }
        for split in batch_result.splits {
            recorded.push(verdict_from_recorded(&[split], &mut duplicates));
        }
        for (row_index, operation, event, possible_duplicate, rule) in deferred {
            let outcome = batch_result.movements.remove(&event.id).ok_or_else(|| {
                AppError::Store("missing movement outcome in split batch".to_owned())
            })?;
            let result = match outcome {
                Ok(outcome) => vec![outcome],
                Err(reason) => {
                    if let iaam_core::event::kind::EventKind::SecuritiesTransferOut {
                        instrument,
                        ..
                    } = event.kind
                    {
                        diagnostic_instruments.insert(instrument);
                    }
                    let mut row = refused_row(&operation, channel.source);
                    row.dimensions = [Dimension::Positions, Dimension::TaxBasis]
                        .into_iter()
                        .collect();
                    refusal_records.push(refusal_record(
                        &refusal_context,
                        &row.key,
                        &row.dimensions,
                        reason.clone(),
                        serde_json::to_string(&operation).expect("operation serializes"),
                    ));
                    refusals.push(row);
                    recorded.push(Verdict::Quarantined { reason });
                    continue;
                }
            };
            if let Some(Recorded::Duplicate { existing }) = result.first() {
                // Outbound transfers enter the dedup view only once the
                // quantity guard has admitted them. A repeat in this batch
                // can therefore match a transfer the earlier pass never saw.
                let reason = if let Some(prior) = inserted.get(existing) {
                    let context = DocumentContext {
                        account: operation.account,
                        document: None,
                        sheet: None,
                        row: None,
                        broker_api_source: Some(channel.source),
                        identity_scope,
                    };
                    let prior_records = [known_record(prior, *existing)];
                    let (decision, rule) =
                        dedup::assess_operation(&operation, &context, &prior_records, Some(&event));
                    let (decision, rule) = resolve_trade_accrued_conflict(
                        tx,
                        &event,
                        &prior_records,
                        decision,
                        rule,
                        &mut instrument_kinds,
                    )?;
                    trace_dedup_decision(
                        row_index,
                        channel.source,
                        operation.source_operation_id.as_deref().unwrap_or(""),
                        &decision,
                        rule,
                    );
                    if matches!(decision, DedupDecision::Duplicate { .. }) {
                        duplicates += 1;
                        recorded.push(Verdict::Duplicate {
                            existing: *existing,
                        });
                        continue;
                    }
                    CHANGED_UNDER_RECORDED_IDENTITY
                } else {
                    "storage reserved this row's identity but its content could not be verified"
                };
                let row = refused_row(&operation, channel.source);
                refusal_records.push(refusal_record(
                    &refusal_context,
                    &row.key,
                    &row.dimensions,
                    reason.to_owned(),
                    serde_json::to_string(&operation)
                        .unwrap_or_else(|_| format!("{:?}", operation.dates)),
                ));
                refusals.push(row);
                recorded.push(Verdict::Quarantined {
                    reason: reason.to_owned(),
                });
                continue;
            }
            let verdict = verdict_from_recorded(&result, &mut duplicates);
            let verdict = possible_duplicate_verdict(
                PossibleDuplicateOf {
                    row_index,
                    operation: &operation,
                    source: channel.source,
                    possible: possible_duplicate,
                    rule,
                },
                verdict,
                &mut possible_duplicates,
            );
            if let Some(event_id) = event_id_from_verdict(&verdict) {
                known.push(known_record(&event, event_id));
            }
            recorded.push(verdict);
        }
    }

    // What became of each blocked asset's derived arrival, carried to the
    // snapshot write below so that the portfolio answer, the arrival history
    // and the facts they describe are one transaction (`iaam-xzz5.11`).
    let mut blocked_arrivals: Vec<BrokerBlockedArrivalRecord> = Vec::new();
    let knowledge_as_of = OffsetDateTime::now_utc();
    // Resolve repayments in date order, after this sync's position movements
    // have entered the journal. Each lookup is bounded to the repayment date.
    for (row_index, (_, submission)) in journal.into_iter().enumerate() {
        let submitted = match submission {
            Ok(submitted) => submitted,
            Err(pending) => {
                let context = DocumentContext {
                    account: pending.account,
                    document: None,
                    sheet: None,
                    row: None,
                    broker_api_source: Some(channel.source),
                    identity_scope,
                };
                // Identity is checked before looking up holdings: on a repeat
                // sync the previously recorded redemption has already retired them.
                let key = dedup::DedupKey::SourceOperationId(pending.source_operation_id.clone());
                let digest = Sha256::digest(pending.raw.as_bytes());
                let fingerprint = RawHash::parse(
                    &digest
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>(),
                )
                .expect("fingerprint is SHA-256");
                let (decision, rule) =
                    dedup::assess_with_rule(Some(&key), &fingerprint, &context, &known);
                trace_dedup_decision(
                    row_index,
                    channel.source,
                    &pending.source_operation_id,
                    &decision,
                    rule,
                );
                // A previous attempt may have reached the journal before
                // reaching the snapshot write. Recover its outcome here, on the
                // journal this transaction sees, so a replayed sync reports the
                // arrival it already recorded instead of deriving a second one.
                let arrival_exists = pending.withdrawal_operation_id.as_ref().is_some_and(|id| {
                    let identity = blocked_arrival_identity(id);
                    known.iter().any(|record| {
                        record.account == pending.account
                            && record.source == channel.source
                            && record.source_operation_id.as_deref() == Some(identity.as_str())
                    })
                });
                if arrival_exists {
                    blocked_arrivals.push(arrival_record(
                        &pending,
                        BlockedArrivalOutcome::AlreadyRecorded,
                    ));
                }
                if let DedupDecision::Duplicate { existing, .. } = decision {
                    maybe_repair_redemption_cash_posted(
                        &mut journal_read,
                        tx,
                        &mut known,
                        origin,
                        &channel,
                        identity_scope,
                        existing,
                        pending.cash_posted,
                        journal_bound.max(pending.effective_date),
                    )?;
                    duplicates += 1;
                    recorded.push(Verdict::Duplicate { existing });
                    continue;
                }
                let mut resolved = resolve_full_redemption(&mut journal_read, tx, &pending)?;
                if !arrival_exists
                    && resolved.as_ref().is_err_and(|refusal| refusal.zero_holding)
                    && (pending.withdrawal_operation_id.is_some()
                        || pending.blocked_tca_flag
                        || tx
                            .instrument(pending.instrument)?
                            .is_some_and(|instrument| instrument.blocked_tca_flag))
                {
                    match derived_blocked_arrival(
                        &mut journal_read,
                        tx,
                        owner,
                        origin,
                        &channel,
                        &pending,
                    )? {
                        BlockedArrivalDerivation::Withheld { code, detail } => {
                            blocked_arrivals.push(BrokerBlockedArrivalRecord {
                                code: Some(code.to_owned()),
                                detail: Some(detail),
                                ..arrival_record(&pending, BlockedArrivalOutcome::SetAside)
                            });
                        }
                        BlockedArrivalDerivation::Derived(event) => {
                            let event = *event;
                            let key = event
                                .provenance
                                .source_operation_id()
                                .map(|id| dedup::DedupKey::SourceOperationId(id.to_owned()));
                            let (decision, _) = dedup::assess_with_rule(
                                key.as_ref(),
                                event.provenance.raw_hash(),
                                &context,
                                &known,
                            );
                            if matches!(decision, DedupDecision::Duplicate { .. }) {
                                blocked_arrivals.push(arrival_record(
                                    &pending,
                                    BlockedArrivalOutcome::AlreadyRecorded,
                                ));
                            } else {
                                let result = crate::scenarios::ingest::append_checked_within(
                                    tx,
                                    vec![event.clone()],
                                    identity_scope,
                                )?;
                                journal_read.appended(&event, &result);
                                let verdict = verdict_from_recorded(&result, &mut duplicates);
                                let outcome = if let Some(event_id) =
                                    event_id_from_verdict(&verdict)
                                {
                                    known.push(known_record(&event, event_id));
                                    tracing::info!(
                                        instrument = %pending.instrument.inner(),
                                        withdrawal_operation_id = ?pending.withdrawal_operation_id,
                                        redemption_operation_id = %pending.source_operation_id,
                                        "blocked-asset units arrival derived from withdrawal"
                                    );
                                    tracing::debug!(
                                        instrument = %pending.instrument.inner(),
                                        withdrawal_bound = ?pending.withdrawal_date,
                                        "derived arrival date is a withdrawal bound, not the true arrival date"
                                    );
                                    BlockedArrivalOutcome::Recorded
                                } else if matches!(verdict, Verdict::Duplicate { .. }) {
                                    BlockedArrivalOutcome::AlreadyRecorded
                                } else {
                                    return Err(AppError::Store(
                                        "blocked arrival append returned no recording result"
                                            .to_owned(),
                                    ));
                                };
                                blocked_arrivals.push(arrival_record(&pending, outcome));
                                recorded.push(verdict);
                            }
                            resolved = resolve_full_redemption(&mut journal_read, tx, &pending)?;
                        }
                    }
                }
                match resolved {
                    Ok(submitted) => submitted,
                    Err(refusal) => {
                        if refusal.missing_fund_units {
                            missing_fund_units.insert(pending.instrument);
                        }
                        let reason = refusal.reason;
                        diagnostic_instruments.insert(pending.instrument);
                        tracing::debug!(phase = "map", row_index, reason = %reason, "broker full redemption set aside");
                        let key = SourceRowKey {
                            source: channel.source,
                            row: RowName::Given(pending.source_operation_id),
                        };
                        let dimensions = [Dimension::Cash, Dimension::Positions]
                            .into_iter()
                            .collect();
                        refusal_records.push(refusal_record(
                            &refusal_context,
                            &key,
                            &dimensions,
                            reason.clone(),
                            pending.raw,
                        ));
                        refusals.push(RefusedRow {
                            key,
                            dimensions,
                            split: None,
                        });
                        recorded.push(Verdict::Quarantined { reason });
                        continue;
                    }
                }
            }
        };
        let enrichment =
            crate::scenarios::ingest::journal_enrichment_within(tx, &submitted, knowledge_as_of)?;
        let context = DocumentContext {
            account: submitted.account,
            document: None,
            sheet: None,
            row: None,
            broker_api_source: Some(channel.source),
            identity_scope,
        };
        let normalized = iaam_ingest::normalize_journal_event(
            &submitted,
            &enrichment,
            &NormalizationContext {
                owner,
                source: channel.source,
                parser_version: channel.parser_version.clone(),
            },
        )
        .and_then(|normalized| {
            if let Some(rejection) =
                crate::scenarios::ingest::structural_rejection(&normalized.event, "journal")
            {
                Err(rejection)
            } else {
                Ok(normalized)
            }
        });
        let mut event = match normalized {
            Ok(normalized) => normalized.event,
            Err(rejection) => {
                tracing::debug!(phase = "map", row_index, reason = %rejection_sentence(&rejection), "broker journal row rejected");
                let row = refused_journal_row(&submitted, channel.source);
                refusal_records.push(refusal_record(
                    &refusal_context,
                    &row.key,
                    &row.dimensions,
                    rejection_sentence(&rejection),
                    serde_json::to_string(&submitted).expect("journal serializes"),
                ));
                refusals.push(row);
                recorded.push(Verdict::Rejected { rejection });
                continue;
            }
        };
        event.provenance = origin.declare(event.provenance);
        let (decision, rule) = dedup::assess_journal_event(&event, &context, &known);
        trace_dedup_decision(
            row_index,
            channel.source,
            submitted.source_operation_id.as_deref().unwrap_or(""),
            &decision,
            rule,
        );
        match decision {
            DedupDecision::Duplicate { existing, .. } => {
                maybe_repair_redemption_cash_posted(
                    &mut journal_read,
                    tx,
                    &mut known,
                    origin,
                    &channel,
                    identity_scope,
                    existing,
                    submitted.cash_posted,
                    journal_bound.max(event.order.date()),
                )?;
                duplicates += 1;
                recorded.push(Verdict::Duplicate { existing });
                continue;
            }
            DedupDecision::Conflict { .. } => {
                let row = refused_journal_row(&submitted, channel.source);
                refusal_records.push(refusal_record(
                    &refusal_context,
                    &row.key,
                    &row.dimensions,
                    CHANGED_UNDER_RECORDED_IDENTITY.to_owned(),
                    serde_json::to_string(&submitted).expect("journal serializes"),
                ));
                refusals.push(row);
                recorded.push(Verdict::Quarantined {
                    reason: CHANGED_UNDER_RECORDED_IDENTITY.to_owned(),
                });
                continue;
            }
            DedupDecision::PossibleDuplicate { .. } | DedupDecision::Fresh => {}
        }
        // The rule the accepted rows above already follow, stated here because
        // this loop wrote first and asked afterwards: a journal row that names
        // **no** identity of its own and matches a recorded fact only by its
        // content is set aside, never written (ADR 0042 point 4). Written, it
        // would enter the journal once per repeat — the normaliser mints a
        // fresh identifier for a fact whose channel states none
        // (`iaam-ingest::journal_event`), so nothing would recognise the second
        // copy — and a partial repayment would be counted twice.
        if submitted.source_operation_id.is_none()
            && submitted.idempotency_key.is_none()
            && matches!(&decision, DedupDecision::PossibleDuplicate { .. })
        {
            let reason = "the broker's journal row names no identity of its own and matches a \
                          recorded fact only by content: the channel states no stable order for \
                          identical rows, so the match is a hint and not an identity; settle it \
                          and feed it again with a source identifier";
            tracing::debug!(
                phase = "map",
                row_index,
                reason = "keyless_journal_possible_duplicate",
                source = %channel.source.inner(),
                "broker journal row set aside as ambiguous"
            );
            let row = refused_journal_row(&submitted, channel.source);
            refusal_records.push(refusal_record(
                &refusal_context,
                &row.key,
                &row.dimensions,
                reason.to_owned(),
                serde_json::to_string(&submitted).expect("journal serializes"),
            ));
            refusals.push(row);
            recorded.push(Verdict::Quarantined {
                reason: reason.to_owned(),
            });
            continue;
        }
        let result = crate::scenarios::ingest::append_checked_within(
            tx,
            vec![event.clone()],
            identity_scope,
        )?;
        if matches!(result.first(), Some(Recorded::Duplicate { .. })) {
            let reason =
                "storage reserved this row's identity but its content could not be verified";
            let row = refused_journal_row(&submitted, channel.source);
            refusal_records.push(refusal_record(
                &refusal_context,
                &row.key,
                &row.dimensions,
                reason.to_owned(),
                serde_json::to_string(&submitted).expect("journal serializes"),
            ));
            refusals.push(row);
            recorded.push(Verdict::Quarantined {
                reason: reason.to_owned(),
            });
            continue;
        }
        journal_read.appended(&event, &result);
        let verdict = verdict_from_recorded(&result, &mut duplicates);
        let verdict = match (decision, event_id_from_verdict(&verdict)) {
            (DedupDecision::PossibleDuplicate { of, level }, Some(event)) => {
                possible_duplicates += 1;
                tracing::debug!(
                    phase = "map",
                    row_index,
                    verdict = "possible_duplicate",
                    source_operation_id = ?submitted.source_operation_id,
                    dedup_level = level.number(),
                    rule = rule.code(),
                    source = %channel.source.inner(),
                    match_basis = "canonical_fingerprint",
                    matched_fields = ?dedup::journal_fingerprint_fields(&submitted),
                    event = %event.inner(),
                    existing_event = %of.inner(),
                    "broker sync possible duplicate (present fields covered by equal fingerprints)"
                );
                Verdict::PossibleDuplicate { event, of, level }
            }
            _ => verdict,
        };
        if let Some(event_id) = event_id_from_verdict(&verdict) {
            known.push(known_record(&event, event_id));
        }
        recorded.push(verdict);
    }

    tracing::info!(
        phase = "map",
        status = "complete",
        rows = recorded.len(),
        rejected = set_aside(&recorded),
        quarantined = refusal_records.len() - set_aside(&recorded),
        duplicates,
        possible_duplicates,
        "broker sync phase complete"
    );

    // A refused row is reported whatever else happens to this response: its
    // reason names what is missing, and it reaches the owner nowhere else. A
    // set-aside position row reaches the owner the same way.
    recorded.extend(quarantined.iter().map(|row| Verdict::Quarantined {
        reason: row.reason.clone(),
    }));
    recorded.extend(
        snapshot
            .as_ref()
            .map(|snapshot| snapshot.refused.iter())
            .unwrap_or_default()
            .map(|row| Verdict::Quarantined {
                reason: row.reason.clone(),
            }),
    );
    u32::try_from(refusals.len()).map_err(|_| AppError::Invalid {
        field: "refused".to_owned(),
        expected: "at most u32::MAX rows".to_owned(),
        actual: refusals.len().to_string(),
    })?;
    // `None` where the refusals taint nothing — an attempt that refused only
    // valuations withheld no confirmation from anybody — and the whole block is
    // then skipped, because a gap that taints nothing is not a fact.
    //
    // A refusal belongs to the source that refused it: MOEX's split rows are
    // their own channel, so their gap is not folded into the broker's.
    let position_coverage_complete = !refusals
        .iter()
        .any(|row| row.dimensions.contains(&Dimension::Positions));
    let iss_channel = splits::source_channel();
    let mut by_source = std::collections::BTreeMap::<_, Vec<_>>::new();
    for row in refusals {
        by_source.entry(row.key.source).or_default().push(row);
    }
    for (source, rows) in by_source {
        let source_channel = if source == iss_channel.source {
            &iss_channel
        } else {
            &channel
        };
        let Some(mut gap) = coverage_gap_event(
            AssertionTarget {
                owner,
                account,
                from,
                to,
            },
            rows,
            source_channel,
        ) else {
            continue;
        };
        let key = gap.idempotency_key.clone();
        if let Some(existing) = known.iter().find_map(|record| {
            (record.idempotency_key.as_deref() == key.as_deref()).then_some(record.event)
        }) {
            duplicates += 1;
            recorded.push(Verdict::Duplicate { existing });
        } else {
            gap.provenance = origin.declare(gap.provenance);
            let result = crate::scenarios::ingest::append_checked_within(
                tx,
                vec![gap.clone()],
                identity_scope,
            )?;
            let verdict = verdict_from_recorded(&result, &mut duplicates);
            if let Some(event_id) = event_id_from_verdict(&verdict) {
                known.push(known_record(&gap, event_id));
            }
            recorded.push(verdict);
        }
    }
    tracing::info!(
        phase = "write",
        status = "complete",
        rows = recorded.len(),
        duplicates,
        possible_duplicates,
        set_aside = set_aside(&recorded),
        binding_recorded,
        "broker sync phase complete"
    );
    // The portfolio answer is stored here, inside the sync's transaction:
    // every append above succeeded, and the snapshot is the broker's own
    // reading of the account, independent of whether this sync's assertions
    // stand. A kill after this point leaves the answer, the arrival history it
    // produced and the journal it describes together or leaves none of them
    // (`iaam-xzz5.8`, `iaam-xzz5.11`, ADR 0042 point 1).
    if let Some(fetched) = snapshot.as_ref() {
        crate::scenarios::broker_snapshot::keep_broker_snapshot_within(
            tx,
            crate::scenarios::broker_snapshot::SnapshotTarget {
                owner,
                account,
                broker: broker_code.as_str(),
                from,
                to,
            },
            fetched,
            &channel,
            &blocked_arrivals,
            position_coverage_complete && !position_confirmation_blocked,
        )?;
    }
    tracing::info!(
        phase = "assertions",
        status = "start",
        claims = snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.claims.len()),
        "broker sync phase"
    );
    // An out-of-interval trade remains its own early-return condition, which is
    // why no portfolio was fetched for it; refusals only add the coverage gap
    // above and do not suppress the portfolio answer.
    let Some(snapshot) = snapshot else {
        // The refusals were discovered above; the writes they accompany
        // succeeded, so the questions they raise stand. The portfolio was
        // not asked for (an out-of-interval trade withholds it), so snapshot
        // refusals cannot exist here by construction.
        // The questions this sync raised stand, but nothing settles: the
        // portfolio was never fetched, so the rows that are not in this
        // sync's refusal list are merely the rows it never re-read.
        keep_refusal_questions(tx, &refusal_context, &refusal_records, false)?;
        tracing::info!(
            phase = "assertions",
            status = "skipped",
            reason = "out_of_interval_trade",
            assertions = 0,
            "broker sync phase complete"
        );
        let set_aside = set_aside(&recorded);
        return Ok(SyncWritten {
            outcome: SyncOutcome {
                recorded,
                duplicates,
                possible_duplicates,
                set_aside,
                assertions: 0,
                assertions_withheld: None,
                binding_recorded,
                out_of_interval_trade,
            },
            diagnostic_instruments,
            missing_fund_units,
        });
    };
    // A cached answer still describes the day it was observed. Only a
    // transport that supplied no date falls back to the sync clock.
    let observed_on = snapshot.observed_on.unwrap_or(today);
    let describes_another_day = snapshot.as_of != PortfolioAsOf::Requested && observed_on != to;
    let assertions_withheld = match snapshot.as_of {
        PortfolioAsOf::Observation => {
            // A broker-certified intraday cut (if provided) can drive the
            // observation report, but is not an assertion of day's close.
            Some(AssertionsWithheld::PortfolioObservationNotClosing {
                as_of: snapshot.observed_on,
            })
        }
        PortfolioAsOf::Current if describes_another_day => {
            Some(AssertionsWithheld::PortfolioDescribesAnotherDay { as_of: observed_on })
        }
        PortfolioAsOf::Requested | PortfolioAsOf::Current => None,
    };
    // Same-day cash figures are part of the observations this sync did make.
    // A portfolio read on a different day has no claims for this interval.
    if describes_another_day {
        // As above: the operations and the gap were written, so the refused
        // rows are questions the owner can act on; only the assertions were
        // withheld. The withholding is exactly why nothing settles: the
        // portfolio was read but not affirmed, so position refusals absent
        // from this sync's list were not demonstrably re-read whole. A sync
        // that ended in an error would never reach here.
        keep_refusal_questions(tx, &refusal_context, &refusal_records, false)?;
        tracing::info!(
            phase = "assertions",
            status = "skipped",
            reason = assertions_withheld.map(AssertionsWithheld::code),
            assertions = 0,
            "broker sync phase complete"
        );
        let set_aside = set_aside(&recorded);
        return Ok(SyncWritten {
            outcome: SyncOutcome {
                recorded,
                duplicates,
                possible_duplicates,
                set_aside,
                assertions: 0,
                assertions_withheld,
                binding_recorded,
                out_of_interval_trade,
            },
            diagnostic_instruments,
            missing_fund_units,
        });
    }

    let assertion_claims = snapshot.claims.len();
    let assertion_duplicates_before = duplicates;
    let mut assertions = 0;
    for (index, claim) in snapshot.claims.into_iter().enumerate() {
        if claim.dimension() == Dimension::Positions
            && (position_confirmation_blocked || assertions_withheld.is_some())
        {
            continue;
        }
        let mut event = assertion_event(
            AssertionTarget {
                owner,
                account,
                from,
                to,
            },
            claim,
            &channel,
            index as u32 + 1,
        );
        event.provenance = origin.declare(event.provenance);
        let key = event.idempotency_key.clone();
        if let Some(existing) = known.iter().find_map(|record| {
            (record.idempotency_key.as_deref() == key.as_deref()).then_some(record.event)
        }) {
            duplicates += 1;
            recorded.push(Verdict::Duplicate { existing });
            continue;
        }
        let result = crate::scenarios::ingest::append_checked_within(
            tx,
            vec![event.clone()],
            identity_scope,
        )?;
        let verdict = verdict_from_recorded(&result, &mut duplicates);
        if matches!(verdict, Verdict::Provisional { .. }) {
            assertions += 1;
        }
        if let Some(event_id) = event_id_from_verdict(&verdict) {
            known.push(known_record(&event, event_id));
        }
        recorded.push(verdict);
    }

    // Every append this sync made has succeeded by here; the refused rows are
    // now questions the owner can act on. Only this full path settles: the
    // portfolio was fetched and the assertions were not withheld, so a row
    // absent from this sync's refusal list was re-read whole and is no
    // longer refused.
    //
    // A read that could only observe settles nothing, however many claims it
    // wrote, for the reason the withheld-case branch gives: the rows absent
    // from this refusal list were not demonstrably re-read whole.
    keep_refusal_questions(
        tx,
        &refusal_context,
        &refusal_records,
        !position_confirmation_blocked && assertions_withheld.is_none(),
    )?;
    tracing::info!(
        phase = "assertions",
        status = "complete",
        claims = assertion_claims,
        assertions,
        duplicates = duplicates - assertion_duplicates_before,
        "broker sync phase complete"
    );
    let set_aside = set_aside(&recorded);
    Ok(SyncWritten {
        outcome: SyncOutcome {
            recorded,
            duplicates,
            possible_duplicates,
            set_aside,
            assertions,
            assertions_withheld,
            binding_recorded,
            out_of_interval_trade,
        },
        diagnostic_instruments,
        missing_fund_units,
    })
}

/// What a recorded operation matched when it was only a possible duplicate.
struct PossibleDuplicateOf<'a> {
    row_index: usize,
    operation: &'a iaam_ingest::operation::SubmittedOperation,
    source: SourceId,
    possible: Option<(EventId, dedup::DedupLevel)>,
    rule: dedup::DedupRule,
}

/// The verdict of a recorded operation, naming the fact it may repeat when the
/// dedup assessment found one.
fn possible_duplicate_verdict(
    matched: PossibleDuplicateOf<'_>,
    verdict: Verdict,
    possible_duplicates: &mut usize,
) -> Verdict {
    let PossibleDuplicateOf {
        row_index,
        operation,
        source,
        possible,
        rule,
    } = matched;
    match (possible, event_id_from_verdict(&verdict)) {
        (Some((of, level)), Some(event)) => {
            *possible_duplicates += 1;
            tracing::debug!(
                phase = "map",
                row_index,
                operation_type = operation_kind_name(&operation.kind),
                verdict = "possible_duplicate",
                source_operation_id = ?operation.source_operation_id,
                dedup_level = level.number(),
                rule = rule.code(),
                source = %source.inner(),
                match_basis = "canonical_fingerprint",
                matched_fields = ?dedup::fingerprint_fields(operation),
                event = %event.inner(),
                existing_event = %of.inner(),
                "broker sync possible duplicate (present fields covered by equal fingerprints)"
            );
            Verdict::PossibleDuplicate { event, of, level }
        }
        _ => verdict,
    }
}

fn trace_dedup_decision(
    row_index: usize,
    source: iaam_core::ids::SourceId,
    source_operation_id: &str,
    decision: &DedupDecision,
    rule: dedup::DedupRule,
) {
    let verdict = match decision {
        DedupDecision::Duplicate { .. } => "duplicate",
        DedupDecision::Conflict { .. } => "conflict",
        DedupDecision::Fresh => "fresh",
        DedupDecision::PossibleDuplicate { .. } => "possible_duplicate",
    };
    tracing::debug!(
        phase = "map",
        row_index,
        source = %source.inner(),
        source_operation_id,
        rule = rule.code(),
        verdict,
        "broker sync dedup assessment"
    );
}

/// Only a named type field, never the raw row or a structured kind payload.
fn quarantined_operation_type(raw: &serde_json::Value) -> &str {
    [
        "operation_type",
        "operationType",
        "transaction_type",
        "transactionType",
        "type",
        "kind",
    ]
    .into_iter()
    .find_map(|key| raw.get(key).and_then(serde_json::Value::as_str))
    .unwrap_or("unparsed")
}

/// The operation variant only: its Debug representation also contains amounts.
fn operation_kind_name(kind: &iaam_ingest::operation::OperationKind) -> &'static str {
    use iaam_ingest::operation::OperationKind;
    match kind {
        OperationKind::Deposit { .. } => "Deposit",
        OperationKind::Withdrawal { .. } => "Withdrawal",
        OperationKind::Refund { .. } => "Refund",
        OperationKind::Transfer { .. } => "Transfer",
        OperationKind::OwnAccountMovement { .. } => "OwnAccountMovement",
        OperationKind::Buy { .. } => "Buy",
        OperationKind::Sell { .. } => "Sell",
        OperationKind::CurrencyExchange { .. } => "CurrencyExchange",
        OperationKind::SecuritiesTransferOut { .. } => "SecuritiesTransferOut",
        OperationKind::Income { .. } => "Income",
        OperationKind::Fee { .. } => "Fee",
        OperationKind::Tax { .. } => "Tax",
        OperationKind::OpeningCash { .. } => "OpeningCash",
        OperationKind::StatedSecuritiesValue { .. } => "StatedSecuritiesValue",
        OperationKind::OpeningPosition { .. } => "OpeningPosition",
        OperationKind::Valuation { .. } => "Valuation",
    }
}

/// A broker that is down or says no is not our store failing: each is told
/// apart so the caller learns whether to wait or to fix the access. What stays
/// `Store` is a failure on our side of the call — an answer we could not read,
/// an adapter bug, access not set up as it must be.
fn broker_error(error: crate::ports::BrokerError) -> AppError {
    use crate::ports::BrokerError;
    match error {
        BrokerError::Unreachable {
            broker,
            detail,
            retry_after,
        } => AppError::SourceUnreachable {
            origin: broker,
            detail,
            retry_after,
        },
        BrokerError::RequestCeiling { broker, ceiling } => AppError::SyncRequestCeiling {
            origin: broker,
            ceiling,
        },
        // What to fix is the broker's own advice: the source-general refusal
        // cannot know that the access configured for the owner is the culprit.
        BrokerError::Refused { broker, detail } => AppError::SourceRefused {
            origin: broker,
            detail: format!("{detail}; check the broker access configured for this owner"),
        },
        // An answer that cannot be read is the source's answer failing, not
        // our store: the classification alone says whose side failed, and a
        // repeat of the same call meets the same unreadable answer.
        BrokerError::Unparsable { broker, detail } => AppError::SourceUnreadable {
            origin: broker,
            detail,
        },
        other @ (BrokerError::Adapter { .. }
        | BrokerError::NoAccess { .. }
        | BrokerError::ScopeNotReadOnly { .. }) => {
            AppError::Store(format!("broker synchronisation: {other}"))
        }
    }
}

/// Rows this synchronisation set aside: refused with a reason rather than
/// recorded. Derived over the answer's own verdicts, so the count and the
/// list cannot disagree.
fn set_aside(recorded: &[Verdict]) -> usize {
    recorded
        .iter()
        .filter(|verdict| {
            matches!(
                verdict,
                Verdict::Rejected { .. } | Verdict::Quarantined { .. }
            )
        })
        .count()
}

/// Fingerprint of a raw source row, for a row the source did not identify.
///
/// Deliberately over the canonical JSON of the payload rather than its Debug
/// rendering: this string is persisted inside a coverage gap and compared by a
/// later import, so a formatting change between compiler versions must not
/// silently make it a different row.
fn fingerprint_of(raw: &serde_json::Value) -> RowName {
    let canonical = serde_json::to_string(raw).unwrap_or_else(|_| raw.to_string());
    let digest = Sha256::digest(canonical.as_bytes());
    RowName::Fingerprint(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// A refusal of an operation that reached normalisation.
///
/// The source's own identifier is preferred; an operation that carries none is
/// fingerprinted over its serialised form, which is stable for the same input.
fn refused_row(
    operation: &iaam_ingest::operation::SubmittedOperation,
    source: iaam_core::ids::SourceId,
) -> RefusedRow {
    let row = match operation.source_operation_id.as_deref() {
        Some(id) if !id.is_empty() => RowName::Given(id.to_owned()),
        // An empty identifier is not an identifier.
        _ => {
            let canonical = serde_json::to_string(operation)
                .unwrap_or_else(|_| format!("{:?}", operation.dates));
            let digest = Sha256::digest(canonical.as_bytes());
            RowName::Fingerprint(digest.iter().map(|byte| format!("{byte:02x}")).collect())
        }
    };
    RefusedRow {
        split: None,
        key: SourceRowKey { source, row },
        dimensions: coverage_gap::operation_dimensions(&operation.kind),
    }
}

/// The human sentence a rejection reads as, naming what is missing.
fn rejection_sentence(rejection: &Rejection) -> String {
    format!(
        "{}: expected {}, received {}",
        rejection.field, rejection.expected, rejection.actual
    )
}

/// The one sync-shaped identity every refusal record and the settle share:
/// whose rows, over which interval, on which channel. Folded together so the
/// record builder and the settle take few parameters (iaam-vg8te.1.2).
struct RefusalContext<'a> {
    owner: OwnerId,
    account: AccountId,
    channel: &'a SourceChannel,
    from: Date,
    to: Date,
}

/// One refused row as the owner's question: the row's key, the interval the
/// sync covered, the dimensions it withheld, the reason and the original
/// payload. Everything the coverage-gap event deliberately does not carry
/// (iaam-vg8te.1.2): the event keeps the attempt statement, this record keeps
/// what the owner can act on.
fn refusal_record(
    context: &RefusalContext<'_>,
    key: &SourceRowKey,
    dimensions: &BTreeSet<Dimension>,
    reason: String,
    payload: String,
) -> SyncRefusalRecord {
    SyncRefusalRecord {
        id: Uuid::new_v4(),
        owner: context.owner,
        account: context.account,
        source: key.source.inner().to_string(),
        row_key: row_name_text(&key.row),
        // ISO dates, inclusive ends: the same interval the gap event names,
        // so the report's read (same source, overlapping interval) finds it.
        range_from: context.from.to_string(),
        range_to: context.to.to_string(),
        dimensions: dimensions
            .iter()
            .map(|dimension| dimension.code())
            .collect::<Vec<_>>()
            .join("|"),
        reason,
        payload,
        settled: false,
    }
}

/// Answer the owner's questions this sync left standing: upsert every row it
/// refused, and — only when `settle` is true — settle the rows it no longer
/// refuses among those whose interval the sync's own covers. Written inside the
/// sync's own transaction, so the questions are the attempt's: a killed attempt
/// leaves none, and a failed one cannot mint a question its failure should not
/// (iaam-vg8te.1.2).
///
/// The upsert half runs for every successful sync: the rows this sync did
/// refuse are questions that stand even when the rest of the sync was
/// partial. The settle half is exactly as guarded as its flag: an incomplete
/// sync has no answer about the rows it never re-read, so their absence from
/// its refusal list proves nothing, and settling them would close the owner's
/// question on silence (iaam-vg8te.1.2).
fn keep_refusal_questions(
    tx: &mut dyn StoreTx,
    context: &RefusalContext<'_>,
    records: &[SyncRefusalRecord],
    settle: bool,
) -> Result<(), AppError> {
    for record in records {
        tx.upsert_sync_refusal(record.clone())?;
    }
    if !settle {
        return Ok(());
    }
    let row_keys: Vec<String> = records
        .iter()
        .map(|record| record.row_key.clone())
        .collect();
    tx.settle_sync_refusals_besides(
        SyncRefusalFilter {
            owner: context.owner,
            account: context.account,
            source: context.channel.source.inner().to_string(),
            from: context.from.to_string(),
            to: context.to.to_string(),
        },
        &row_keys,
    )
}

/// This channel's refusals, as the gap that says so.
///
/// The event itself is built by [`coverage_gap::gap_event`], which both writers
/// share: what a gap **is** — dimensions derived from its rows, a count that is
/// the number of rows, nothing written where nothing is tainted — must not
/// differ between the sync path and an import commit. What is decided here is
/// the pair that legitimately does differ: how this attempt is named, and the
/// provenance it stands under.
///
/// The identity deliberately uses the channel's source and parser version,
/// while omitting the document, because each assertion is a separate singleton
/// document group. It also carries only the **count** of refused rows and not
/// which ones they were, which is the defect iaam-lg4q names: a row refused,
/// repaired, and a different row refused later collide on this key and the
/// second gap is dropped as a duplicate. It is left as it is here on purpose —
/// iaam-rnmd is the task that fixes it, and changing this key in passing would
/// silently re-record every gap the journal already holds under a new identity.
fn coverage_gap_event(
    target: AssertionTarget,
    rows: Vec<RefusedRow>,
    channel: &SourceChannel,
) -> Option<Event> {
    let AssertionTarget {
        owner,
        account,
        from,
        to,
    } = target;
    let dimensions: BTreeSet<Dimension> = rows
        .iter()
        .flat_map(|row| row.dimensions.iter().copied())
        .collect();
    let identity = format!(
        "sync-coverage-gap/{account:?}/{from}/{to}/{:?}/{:?}/{dimensions:?}/{}",
        channel.source,
        channel.parser_version,
        rows.len()
    );
    let identity = if channel.source == splits::source_channel().source {
        // Two refusals of different ISS rows can share the same count and
        // interval. An unchanged retry is the same gap, not a changed row.
        let keys: BTreeSet<_> = rows.iter().map(|row| &row.key).collect();
        format!("{identity}/{keys:?}")
    } else {
        identity
    };
    let digest = Sha256::digest(identity.as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let raw_hash = RawHash::parse(&hex)
        .unwrap_or_else(|| unreachable!("hexadecimal SHA-256 is always a valid RawHash"));
    coverage_gap::gap_event(
        coverage_gap::GapTarget {
            owner,
            account,
            period: iaam_core::reconciliation::claim::AssertionPeriod { from, to },
        },
        rows,
        Provenance::new(channel.source, raw_hash, channel.parser_version.clone()),
        identity,
    )
}

/// Inspect the effective chronology even on a repeat sync whose rows deduplicate.
/// Historical facts are not silently changed: the warning names the retraction needed.
fn audit_outbound_transfers(
    events: &[Event],
    account: AccountId,
    deadline: Option<std::time::Instant>,
) -> Result<BTreeSet<InstrumentId>, AppError> {
    use iaam_core::event::kind::EventKind;

    let deadline_reached = || {
        let reached = deadline.is_some_and(|deadline| {
            deadline.saturating_duration_since(tokio::time::Instant::now().into_std())
                <= crate::ports::BROKER_DIAGNOSTIC_RESERVE
        });
        if reached {
            tracing::debug!(
                phase = "audit_outbound_transfers",
                status = "skipped",
                reason = "sync_deadline_near_or_elapsed",
                "outbound transfer audit stopped at sync deadline"
            );
        }
        reached
    };
    if deadline_reached() {
        return Ok(BTreeSet::new());
    }
    let effective = iaam_core::event::correction::resolve(events).map_err(AppError::Correction)?;
    let mut balances = Balances::new();
    let mut affected = BTreeSet::new();
    for event in effective {
        if deadline_reached() {
            break;
        }
        if event.account == account
            && let EventKind::SecuritiesTransferOut {
                instrument,
                quantity,
            } = event.kind
        {
            let held = balances
                .position(&PositionKey {
                    account,
                    instrument,
                })
                .unwrap_or_else(Quantity::zero);
            if held.0 < quantity.0 {
                affected.insert(instrument);
                tracing::warn!(
                    phase = "audit_outbound_transfers",
                    event = %event.id.inner(),
                    source = %event.provenance.source().inner(),
                    source_operation_id = ?event.provenance.source_operation_id(),
                    instrument = %instrument.inner(),
                    account = %account.inner(),
                    held_quantity = %held.0.inner(),
                    requested_quantity = %quantity.0.inner(),
                    "recorded outbound securities transfer took position below zero; retract this event explicitly"
                );
            }
        }
        balances
            .apply(event)
            .map_err(iaam_core::projection::ProjectionError::from)
            .map_err(AppError::from_projection)?;
    }
    Ok(affected)
}

/// A transaction's journal read plus the facts it has since appended. The balance
/// fold can advance across dates until a correction or a backdated write changes
/// the prefix it depends on.
struct SyncJournal {
    events: Vec<Event>,
    correction_days: BTreeSet<Date>,
    supersession: Option<ResolvedCorrections>,
    folded: Option<(Date, usize, Balances)>,
}

struct ResolvedCorrections {
    last_correction: Date,
    through: Date,
    relations: Supersession,
}

impl SyncJournal {
    fn new(mut events: Vec<Event>) -> Self {
        // The store loads equal keys in assigned sequence order. The stable
        // sort preserves that order while using the same key as core replay.
        events.sort_by(compare_replay_key);
        let correction_days = events
            .iter()
            .filter(|event| event.relation != Relation::None)
            .map(|event| event.order.date())
            .collect();
        Self {
            events,
            correction_days,
            supersession: None,
            folded: None,
        }
    }

    fn through(&self, day: Date) -> &[Event] {
        let end = self
            .events
            .partition_point(|event| event.order.date() <= day);
        &self.events[..end]
    }

    fn appended(&mut self, event: &Event, recorded: &[Recorded]) {
        if !matches!(recorded.first(), Some(Recorded::Inserted { .. })) {
            return;
        }

        // SQLite assigns the next sequence for the day, so the event follows
        // every equal replay key even though this copy has no assigned sequence.
        let at = self
            .events
            .partition_point(|held| !compare_replay_key(held, event).is_gt());
        self.events.insert(at, event.clone());

        if event.relation != Relation::None {
            self.correction_days.insert(event.order.date());
            self.supersession = None;
            self.folded = None;
        } else if self
            .folded
            .as_ref()
            .is_some_and(|(day, _, _)| event.order.date() < *day)
        {
            self.folded = None;
        }
    }

    /// Resolve the correction set as of the requested day. In a historical
    /// sync a later reversal must not remove a fact the earlier prefix still held.
    /// A backward query validates its own prefix, including the correction targets.
    fn prepare(&mut self, day: Date) -> Result<(), AppError> {
        let latest = self.correction_days.range(..=day).next_back().copied();
        let reusable = match &self.supersession {
            Some(resolved) => latest == Some(resolved.last_correction) && day >= resolved.through,
            None => latest.is_none(),
        };
        if reusable {
            return Ok(());
        }
        self.supersession = if let Some(latest) = latest {
            let relations = self
                .through(day)
                .iter()
                .map(|event| (event.id, event.relation))
                .collect::<Vec<_>>();
            Some(ResolvedCorrections {
                last_correction: latest,
                through: day,
                relations: resolve_supersession(&relations).map_err(AppError::Correction)?,
            })
        } else {
            None
        };
        self.folded = None;
        Ok(())
    }

    fn effective_through(&mut self, day: Date) -> Result<impl Iterator<Item = &Event>, AppError> {
        self.prepare(day)?;
        Ok(self.through(day).iter().filter(|event| self.stands(event)))
    }

    fn stands(&self, event: &Event) -> bool {
        // Plain rows appended after resolving corrections also stand unless a
        // correction names them.
        !matches!(event.relation, Relation::Reversal { .. })
            && self
                .supersession
                .as_ref()
                .is_none_or(|resolved| resolved.relations.superseded_by(event.id).is_none())
    }

    fn position(
        &mut self,
        key: &PositionKey,
        day: Date,
        source_time: Option<time::Time>,
    ) -> Result<Option<Quantity>, AppError> {
        self.prepare(day)?;
        let (_, start, mut balances) = self
            .folded
            .take()
            .filter(|(before, _, _)| *before <= day)
            .unwrap_or_else(|| (day, 0, Balances::new()));
        let before_day = self
            .events
            .partition_point(|event| event.order.date() < day);
        apply_sync_balances(
            &mut balances,
            self.events[start..before_day]
                .iter()
                .filter(|event| self.stands(event)),
        )?;

        // Same-day checks have their own time bound. Preserve the start of the
        // day so another same-day row can be checked with its own bound.
        let mut through = balances.clone();
        apply_sync_balances(
            &mut through,
            self.through(day)[before_day..].iter().filter(|event| {
                self.stands(event)
                    && !source_time
                        .zip(event.order.source_time())
                        .is_some_and(|(bound, at)| at > bound)
            }),
        )?;
        self.folded = Some((day, before_day, balances));
        Ok(through.position(key))
    }
}

fn apply_sync_balances<'a>(
    balances: &mut Balances,
    events: impl IntoIterator<Item = &'a Event>,
) -> Result<(), AppError> {
    for event in events {
        balances
            .apply(event)
            .map_err(iaam_core::projection::ProjectionError::from)
            .map_err(AppError::from_projection)?;
    }
    Ok(())
}

/// The holding of the transfer's instrument before the transfer, answered from
/// the sync's own reading of the journal, so it includes the rows this sync has
/// just written (ADR 0042 point 2).
fn held_quantity_before_transfer(
    journal: &mut SyncJournal,
    transfer: &Event,
) -> Result<Quantity, AppError> {
    let iaam_core::event::kind::EventKind::SecuritiesTransferOut { instrument, .. } = transfer.kind
    else {
        unreachable!("only outbound transfers need a position check")
    };
    Ok(journal
        .position(
            &PositionKey {
                account: transfer.account,
                instrument,
            },
            transfer.order.date(),
            transfer.order.source_time(),
        )?
        .unwrap_or_else(Quantity::zero))
}

struct FullRedemptionRefusal {
    reason: String,
    missing_fund_units: bool,
    zero_holding: bool,
}

/// Restores only units proved by a paired withdrawal of a blocked instrument.
/// Its date bounds the missing history; it does not assert an acquisition date.
///
/// A read of the catalogue and of the journal, both inside the sync's
/// transaction: the journal because the history is this sync's through `bound`,
/// the catalogue because it is the same connection (ADR 0042 point 2).
fn derived_blocked_arrival(
    journal: &mut SyncJournal,
    tx: &mut dyn StoreTx,
    owner: OwnerId,
    origin: SyncOrigin,
    channel: &SourceChannel,
    pending: &PendingFullRedemption,
) -> Result<BlockedArrivalDerivation, AppError> {
    use iaam_ingest::operation::{OperationDates, OperationKind, SubmittedOperation};

    let (Some(quantity), Some(withdrawal_id), Some(bound)) = (
        pending.withdrawn_quantity,
        pending.withdrawal_operation_id.as_ref(),
        pending.withdrawal_date,
    ) else {
        return Ok(BlockedArrivalDerivation::Withheld {
            code: "no_paired_withdrawal",
            detail: format!(
                "redemption {} names no paired withdrawal with a date and a quantity, so nothing \
                 bounds the missing history",
                pending.source_operation_id
            ),
        });
    };
    if !quantity.0.is_positive() {
        return Ok(BlockedArrivalDerivation::Withheld {
            code: "non_positive_withdrawn_quantity",
            detail: format!(
                "the paired withdrawal of redemption {} retired no units, so there is no \
                 quantity to restore",
                pending.source_operation_id
            ),
        });
    }
    let instrument = tx.instrument(pending.instrument)?;
    if !instrument.is_some_and(|instrument| instrument.blocked_tca_flag) {
        return Ok(BlockedArrivalDerivation::Withheld {
            code: "instrument_not_blocked",
            detail: format!(
                "instrument {} is not under the blocked flag in this system's catalogue, so an \
                 arrival is not restored from a withdrawal",
                pending.instrument.inner()
            ),
        });
    }
    if !pending.blocked_tca_flag && tracing::enabled!(tracing::Level::DEBUG) {
        let blocking_handles = tx.blocked_instrument_handles(pending.instrument)?;
        tracing::debug!(
            instrument = %pending.instrument.inner(),
            withdrawal_operation_id = %withdrawal_id,
            redemption_operation_id = %pending.source_operation_id,
            withdrawal_handle_blocked_tca_flag = false,
            ?blocking_handles,
            "catalogue instrument blocked by another broker handle"
        );
    }
    if journal
        .effective_through(pending.effective_date)?
        .any(|event| {
            let derived = event
                .provenance
                .source_operation_id()
                .is_some_and(|id| id.starts_with("derived-blocked-arrival/withdrawal/"));
            !derived
                && event.legs.iter().any(|leg| {
                    leg.account == pending.account
                        && leg.instrument == Some(pending.instrument)
                        && leg.kind == iaam_core::event::leg::LegKind::SecurityQuantity
                        && leg
                            .quantity
                            .is_some_and(|quantity| quantity.0.is_positive())
                })
        })
    {
        tracing::debug!(
            instrument = %pending.instrument.inner(),
            withdrawal_operation_id = %withdrawal_id,
            reason = "recorded_arrival_exists",
            "blocked-asset arrival not derived from a zero balance after recorded arrivals"
        );
        return Ok(BlockedArrivalDerivation::Withheld {
            code: "recorded_arrival_exists",
            detail: format!(
                "instrument {} has a recorded arrival that is not itself derived, so a zero \
                 balance is not from a missing arrival",
                pending.instrument.inner()
            ),
        });
    }
    let identity = blocked_arrival_identity(withdrawal_id);
    let operation = SubmittedOperation {
        account: pending.account,
        kind: OperationKind::OpeningPosition {
            instrument: pending.instrument,
            custody: None,
            quantity: quantity.0,
            cost_basis_minor: None,
            currency: pending.compensation.currency(),
            assertions: Some(iaam_core::event::kind::OpeningAssertions::default()),
        },
        dates: OperationDates {
            settled: Some(bound),
            ..OperationDates::default()
        },
        source_time: None,
        idempotency_key: Some(identity.clone()),
        source_operation_id: Some(identity),
        source_position_id: None,
        source_category: None,
        owner_category: None,
        source_code: None,
        source_kind: None,
        description: Some(format!(
            "Derived from broker withdrawal {withdrawal_id} paired with redemption {}; \
             no arrival exists in the operations stream. Date {bound} is this \
             paired withdrawal bound, not the true arrival date. Acquisition date \
             and cost basis are unknown.",
            pending.source_operation_id,
        )),
        counterparty: None,
    };
    let mut event = normalize(
        &operation,
        &NormalizationContext {
            owner,
            source: channel.source,
            parser_version: channel.parser_version.clone(),
        },
    )
    .map_err(|rejection| AppError::Invalid {
        field: rejection.field,
        expected: rejection.expected,
        actual: rejection.actual,
    })?
    .event;
    event.confidence = Confidence::Estimated;
    event.provenance = origin.declare(event.provenance);
    if let Some(rejection) =
        crate::scenarios::ingest::structural_rejection(&event, "derived_arrival")
    {
        return Err(AppError::Invalid {
            field: rejection.field,
            expected: rejection.expected,
            actual: rejection.actual,
        });
    }
    Ok(BlockedArrivalDerivation::Derived(Box::new(event)))
}

/// What the blocked-asset derivation produced, or why it produced nothing.
///
/// The reason used to exist only as a debug line; the diagnostic read
/// (`iaam-xzz5.11`) needs it as a code, so it travels with the decision and is
/// written to the arrival history in the same transaction.
enum BlockedArrivalDerivation {
    // Boxed: the event is the large half of this type, and the withheld reason
    // is small; the derivation happens once per paired withdrawal, so the
    // indirection costs nothing on the path that matters.
    Derived(Box<Event>),
    Withheld { code: &'static str, detail: String },
}

fn blocked_arrival_identity(withdrawal_id: &str) -> String {
    format!("derived-blocked-arrival/withdrawal/{withdrawal_id}")
}

fn arrival_record(
    pending: &PendingFullRedemption,
    outcome: BlockedArrivalOutcome,
) -> BrokerBlockedArrivalRecord {
    BrokerBlockedArrivalRecord {
        instrument: pending.instrument,
        withdrawal_operation_id: pending.withdrawal_operation_id.clone(),
        redemption_operation_id: Some(pending.source_operation_id.clone()),
        outcome,
        code: None,
        detail: None,
    }
}

/// The position a full redemption retires, answered from the sync's own reading
/// of the journal: the position movements this sync has just written decide it
/// (ADR 0042 point 2).
fn resolve_full_redemption(
    journal: &mut SyncJournal,
    tx: &mut dyn StoreTx,
    pending: &PendingFullRedemption,
) -> Result<Result<iaam_ingest::SubmittedJournalEvent, FullRedemptionRefusal>, AppError> {
    use iaam_core::event::corporate_action::CorporateAction;
    let held = journal.position(
        &PositionKey {
            account: pending.account,
            instrument: pending.instrument,
        },
        pending.effective_date,
        None,
    )?;
    if let Some(withdrawn) = pending.withdrawn_quantity {
        let held = held.unwrap_or_else(iaam_core::money::Quantity::zero);
        if !held.0.is_positive() || held.0 < withdrawn.0 {
            let reason = if !held.0.is_positive() {
                "units never arrived in the operations stream"
            } else {
                "withdrawn units exceed the holding recorded in the operations stream"
            };
            tracing::debug!(
                phase = "map",
                instrument = %pending.instrument.inner(),
                withdrawal_operation_id = ?pending.withdrawal_operation_id,
                redemption_operation_id = %pending.source_operation_id,
                withdrawn_quantity = %withdrawn.0.inner(),
                held_quantity = %held.0.inner(),
                reason,
                "fund unit redemption set aside; no arrival inferred"
            );
            return Ok(Err(FullRedemptionRefusal {
                reason: format!(
                    "fund unit redemption of instrument {}: {} units withdrawn; {reason}",
                    pending.instrument.inner(),
                    withdrawn.0.inner()
                ),
                missing_fund_units: !held.0.is_positive(),
                zero_holding: held == iaam_core::money::Quantity::zero(),
            }));
        }
    }
    let Some(quantity) = pending
        .withdrawn_quantity
        .or(held)
        .filter(|quantity| quantity.0.is_positive())
    else {
        if tracing::enabled!(tracing::Level::DEBUG) {
            trace_full_redemption_refusal(
                tx,
                pending,
                journal.effective_through(pending.effective_date)?,
            );
        }
        return Ok(Err(FullRedemptionRefusal {
            reason: format!(
                "bond redemption reports zero quantity and the journal holds no positive position of this instrument on this account at {}; history may start after the holding",
                pending.effective_date
            ),
            missing_fund_units: false,
            zero_holding: held
                .is_none_or(|quantity| quantity == iaam_core::money::Quantity::zero()),
        }));
    };
    let partial =
        pending.withdrawn_quantity.is_some() && held.is_some_and(|held| quantity.0 < held.0);
    let action = if partial {
        CorporateAction::UnitRedemption {
            instrument: pending.instrument,
            custody: None,
            quantity,
            principal_returned_per_unit: iaam_core::money::ReturnedPrincipal::Posted(
                pending.compensation,
            ),
            compensation: pending.compensation,
            effective_date: pending.effective_date,
            record_date: None,
            grounds: None,
        }
    } else {
        CorporateAction::Redemption {
            instrument: pending.instrument,
            custody: None,
            quantity,
            principal_returned_per_unit: iaam_core::money::ReturnedPrincipal::Posted(
                pending.compensation,
            ),
            compensation: pending.compensation,
            effective_date: pending.effective_date,
            record_date: None,
            grounds: None,
        }
    };
    Ok(Ok(iaam_ingest::SubmittedJournalEvent {
        account: pending.account,
        fact: iaam_ingest::JournalFact::CorporateAction(action),
        cash_posted: pending.cash_posted,
        idempotency_key: Some(pending.idempotency_key.clone()),
        source_operation_id: Some(pending.source_operation_id.clone()),
    }))
}

fn trace_full_redemption_refusal<'a>(
    tx: &mut dyn StoreTx,
    pending: &PendingFullRedemption,
    events: impl IntoIterator<Item = &'a Event>,
) {
    use iaam_core::event::kind::{EventKind, TradeSide};

    let raw = serde_json::from_str::<serde_json::Value>(&pending.raw).unwrap_or_default();
    let ticker = tx.instrument(pending.instrument);
    let aliases = tx.list_aliases();
    let isin = aliases.as_ref().ok().and_then(|aliases| {
        aliases.iter().find(|alias| {
            alias.instrument == pending.instrument
                && alias.namespace == "isin"
                && alias.valid_from <= pending.effective_date
                && alias.valid_to.is_none_or(|to| pending.effective_date < to)
        })
    });
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    let mut first = None;
    let mut last = None;
    let mut buys = 0;
    let mut sells = 0;
    // Inbound securities transfers are quarantined, not journal facts.
    let transfers_in = 0;
    let mut transfers_out = 0;
    for event in events {
        let has_instrument_leg = event.legs.iter().any(|leg| {
            leg.account == pending.account && leg.instrument == Some(pending.instrument)
        });
        let names_instrument = match &event.kind {
            EventKind::Income { instrument, .. } | EventKind::Tax { instrument, .. } => {
                *instrument == Some(pending.instrument)
            }
            EventKind::Valuation { instrument, .. } => *instrument == pending.instrument,
            EventKind::ControlAssertion {
                claim: ControlClaim::PositionQuantity { instrument, .. },
                ..
            } => *instrument == pending.instrument,
            _ => false,
        };
        if !has_instrument_leg && !(event.account == pending.account && names_instrument) {
            continue;
        }
        *counts.entry(event.kind.discriminant()).or_default() += 1;
        if let Some(date) = event.dates.effective_date() {
            first = Some(first.map_or(date, |first: Date| first.min(date)));
            last = Some(last.map_or(date, |last: Date| last.max(date)));
        }
        match event.kind {
            EventKind::Trade {
                side: TradeSide::Buy,
                ..
            } => buys += 1,
            EventKind::Trade {
                side: TradeSide::Sell,
                ..
            } => sells += 1,
            EventKind::SecuritiesTransferOut { .. } => transfers_out += 1,
            _ => {}
        }
    }
    tracing::debug!(
        phase = "map",
        operation_id = %pending.source_operation_id,
        instrument = %pending.instrument.inner(),
        account = %pending.account.inner(),
        ticker = ?raw.get("ticker").and_then(serde_json::Value::as_str),
        figi = ?raw.get("figi").and_then(serde_json::Value::as_str),
        instrument_uid = ?raw.get("instrumentUid").and_then(serde_json::Value::as_str),
        position_uid = ?raw.get("positionUid").and_then(serde_json::Value::as_str),
        catalogue_ticker = ?ticker.as_ref().ok().and_then(|instrument| instrument.as_ref()).map(|instrument| instrument.symbol.as_str()),
        isin = ?isin.map(|alias| alias.value.as_str()),
        catalogue_lookup_failed = ticker.is_err() || aliases.is_err(),
        history_through = %pending.effective_date,
        facts_by_kind = ?counts,
        first_fact_date = ?first,
        last_fact_date = ?last,
        buys,
        sells,
        transfers_in,
        transfers_out,
        "full redemption has no positive journal position"
    );
}

fn refused_journal_row(
    submitted: &iaam_ingest::SubmittedJournalEvent,
    source: SourceId,
) -> RefusedRow {
    RefusedRow {
        split: None,
        key: SourceRowKey {
            source,
            row: submitted
                .source_operation_id
                .clone()
                .map(RowName::Given)
                .unwrap_or_else(|| {
                    fingerprint_of(&serde_json::to_value(submitted).expect("journal serializes"))
                }),
        },
        dimensions: [Dimension::Cash, Dimension::Positions]
            .into_iter()
            .collect(),
    }
}

fn known_records(events: &[Event]) -> Vec<KnownRecord> {
    events
        .iter()
        .map(|event| known_record(event, event.id))
        .collect()
}

/// Repair a previously recorded standing cash corporate action whose
/// `dates.cash_posted` is `None` by appending a `Relation::Replacement`.
///
/// Matches by the defect's own shape (a standing `PartialRedemption`,
/// `Redemption`, or `UnitRedemption` lacking `cash_posted`), never by parser
/// version. Idempotent: walks any replacement chain to its standing head and
/// skips events that already carry `cash_posted` or have been reversed.
#[allow(clippy::too_many_arguments)]
fn maybe_repair_redemption_cash_posted(
    journal_read: &mut SyncJournal,
    tx: &mut dyn StoreTx,
    known: &mut Vec<KnownRecord>,
    origin: SyncOrigin,
    channel: &SourceChannel,
    identity_scope: IdentityScope,
    existing: EventId,
    cash_posted: Option<Date>,
    journal_bound: Date,
) -> Result<Option<EventId>, AppError> {
    let Some(cash_posted) = cash_posted else {
        return Ok(None);
    };
    journal_read.prepare(journal_bound)?;
    let mut head_id = existing;
    loop {
        match journal_read
            .supersession
            .as_ref()
            .and_then(|resolved| resolved.relations.superseded_by(head_id))
        {
            Some(iaam_core::event::correction::SupersededBy::Replacement(next)) => head_id = next,
            Some(iaam_core::event::correction::SupersededBy::Reversal) => return Ok(None),
            None => break,
        }
    }
    let Some(current) = journal_read
        .through(journal_bound)
        .iter()
        .find(|event| event.id == head_id)
        .cloned()
    else {
        return Ok(None);
    };
    if !journal_read.stands(&current) || current.dates.cash_posted.is_some() {
        return Ok(None);
    }
    let is_cash_redemption = matches!(
        current.kind,
        iaam_core::event::kind::EventKind::CorporateAction {
            action: iaam_core::event::corporate_action::CorporateAction::PartialRedemption { .. }
                | iaam_core::event::corporate_action::CorporateAction::Redemption { .. }
                | iaam_core::event::corporate_action::CorporateAction::UnitRedemption { .. }
        }
    );
    if !is_cash_redemption {
        return Ok(None);
    }
    let mut replacement = current.clone();
    replacement.id = EventId::new_random();
    replacement.dates.cash_posted = Some(iaam_core::dates::CashPostedDate(cash_posted));
    replacement.relation = Relation::Replacement { target: current.id };
    replacement.provenance = origin.declare(iaam_core::event::provenance::Provenance::new(
        channel.source,
        current.provenance.raw_hash().clone(),
        channel.parser_version.clone(),
    ));
    replacement.idempotency_key = Some(format!("repair/cash-posted/{}", current.id.inner()));
    let result = crate::scenarios::ingest::append_checked_within(
        tx,
        vec![replacement.clone()],
        identity_scope,
    )?;
    if let Some(Recorded::Inserted { id: event_id, .. }) = result.first() {
        journal_read.appended(&replacement, &result);
        known.push(known_record(&replacement, *event_id));
        return Ok(Some(*event_id));
    }
    Ok(None)
}

/// Upgrade a `None -> Some(0)` trade match to a conflict for confirmed bonds,
/// looking up the instrument kind only after the identity and content match.
fn resolve_trade_accrued_conflict(
    tx: &mut dyn StoreTx,
    event: &Event,
    seen: &[KnownRecord],
    decision: DedupDecision,
    rule: dedup::DedupRule,
    instrument_kinds: &mut std::collections::BTreeMap<
        InstrumentId,
        Option<iaam_core::instrument::InstrumentKind>,
    >,
) -> Result<(DedupDecision, dedup::DedupRule), AppError> {
    resolve_trade_accrued_conflict_with(event, seen, decision, rule, |instrument| {
        crate::scenarios::ingest::load_instrument_kind(tx, instrument, instrument_kinds)
    })
}

fn resolve_trade_accrued_conflict_with(
    event: &Event,
    seen: &[KnownRecord],
    decision: DedupDecision,
    rule: dedup::DedupRule,
    mut lookup_kind: impl FnMut(
        InstrumentId,
    ) -> Result<Option<iaam_core::instrument::InstrumentKind>, AppError>,
) -> Result<(DedupDecision, dedup::DedupRule), AppError> {
    let (
        DedupDecision::Duplicate { key, existing },
        dedup::DedupRule::KeyMatchRecordedFact,
        iaam_core::event::kind::EventKind::Trade {
            instrument,
            accrued_interest: Some(fresh_accrued),
            ..
        },
    ) = (&decision, rule, &event.kind)
    else {
        return Ok((decision, rule));
    };
    if fresh_accrued.amount().raw() != 0 {
        return Ok((decision, rule));
    }
    let legacy_missing = seen
        .iter()
        .find(|record| record.event == *existing)
        .and_then(|record| record.fact.as_ref())
        .is_some_and(RecordedFact::has_trade_without_accrued_interest);
    if !legacy_missing {
        return Ok((decision, rule));
    }
    if lookup_kind(*instrument)? == Some(iaam_core::instrument::InstrumentKind::Bond) {
        return Ok((
            DedupDecision::Conflict {
                key: key.clone(),
                existing: *existing,
            },
            dedup::DedupRule::SameIdentityChangedContent,
        ));
    }
    Ok((decision, rule))
}

fn known_record(event: &Event, event_id: EventId) -> KnownRecord {
    let row = event.provenance.row();
    KnownRecord {
        event: event_id,
        source: event.provenance.source(),
        account: event.account,
        source_operation_id: event.provenance.source_operation_id().map(str::to_owned),
        idempotency_key: event.idempotency_key.clone(),
        fingerprint: event.provenance.raw_hash().clone(),
        fact: Some(RecordedFact::of(event)),
        document: row.map(|locator| locator.document.clone()),
        sheet: row.and_then(|locator| locator.sheet.clone()),
        row: row.map(|locator| locator.row),
    }
}

fn verdict_from_recorded(recorded: &[Recorded], duplicates: &mut usize) -> Verdict {
    match recorded.first() {
        Some(Recorded::Inserted { id }) => Verdict::Provisional { event: *id },
        Some(Recorded::Duplicate { existing }) => {
            *duplicates += 1;
            Verdict::Duplicate {
                existing: *existing,
            }
        }
        None => Verdict::Rejected {
            rejection: iaam_ingest::Rejection {
                field: "storage".to_owned(),
                expected: "event recording result".to_owned(),
                actual: "storage returned no result".to_owned(),
            },
        },
    }
}

fn event_id_from_verdict(verdict: &Verdict) -> Option<EventId> {
    match verdict {
        Verdict::Provisional { event }
        | Verdict::Accepted { event }
        | Verdict::Discrepancy { event, .. }
        | Verdict::PossibleDuplicate { event, .. } => Some(*event),
        Verdict::Duplicate { .. }
        | Verdict::NeedsReconciliation { .. }
        | Verdict::NeedsClassification { .. }
        | Verdict::Unsupported { .. }
        | Verdict::Rejected { .. }
        | Verdict::Quarantined { .. }
        | Verdict::NoFact { .. } => None,
    }
}

/// Whose assertion and for which interval.
///
/// A separate type rather than four consecutive parameters: the owner and account are
/// different things of the same kind, while the two interval dates can be swapped
/// unnoticed, after which reconciliation will never match anything.
struct AssertionTarget {
    owner: OwnerId,
    account: AccountId,
    from: Date,
    to: Date,
}

fn assertion_event(
    target: AssertionTarget,
    claim: ControlClaim,
    channel: &SourceChannel,
    order: u32,
) -> Event {
    let AssertionTarget {
        owner,
        account,
        from,
        to,
    } = target;
    // Keep this identity parser-independent for the document hash. A channel
    // is independent only when both its parser version and document differ;
    // including the parser version here would falsely make a reparse independent.
    let identity = format!(
        "sync-assertion/{account:?}/{from}/{to}/{:?}/{:?}",
        channel.source, claim
    );
    // The idempotency key adds the parser version to distinguish corrected
    // parses, while the document hash above stays unchanged for that reparse.
    let idempotency_key = format!("{identity}/{:?}", channel.parser_version);
    let digest = Sha256::digest(identity.as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let raw_hash = RawHash::parse(&hex)
        .unwrap_or_else(|| unreachable!("hexadecimal SHA-256 is always a valid RawHash"));
    Event {
        id: EventId::new_random(),
        owner,
        account,
        kind: iaam_core::event::kind::EventKind::ControlAssertion {
            period: iaam_core::reconciliation::claim::AssertionPeriod { from, to },
            claim,
        },
        dates: EventDates::for_cash(CashPostedDate(to)),
        order: EffectiveOrder::new(to, order),
        legs: Vec::new(),
        provenance: Provenance::new(
            channel.source,
            raw_hash,
            ParserVersion(channel.parser_version.0.clone()),
        ),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: Some(idempotency_key),
    }
}
/// A specific source and manual run series.
#[derive(Debug, Clone)]
pub enum MarketSource {
    Moex {
        engine: String,
        market: String,
        board: String,
        secid: String,
        instrument: InstrumentId,
    },
    CbrDaily,
    CbrGold,
    CbrDynamic {
        cbr_currency_id: String,
        to: iaam_core::money::CurrencyCode,
    },
    CbrKeyRate,
}

/// A narrow manual synchronisation request. The scheduler is deliberately absent:
/// scheduling will be added in the next part of the epic.
#[derive(Debug, Clone)]
pub struct MarketSyncRequest {
    pub source: MarketSource,
    pub from: Date,
    pub to: Date,
}

/// Observable run state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketSyncResult {
    pub outcome: RunOutcome,
    pub rows: usize,
    pub covered: Option<Coverage>,
    /// Stable code of a partial result, and `None` for a published one.
    ///
    /// The run's log line carries this instead of a body or a message: an
    /// operator reads why nothing was published, and the detail stays in the
    /// run's own record.
    pub reason_code: Option<&'static str>,
    /// The last day of the window whose own sheet this run published, for a
    /// series that answers one sheet per day. The queue advances on it, so a
    /// day settled by an earlier sheet is asked for again until its own answer
    /// arrives; a run that published none leaves it `None`.
    pub own_through: Option<Date>,
}

impl MarketSyncResult {
    #[must_use]
    pub const fn status(&self) -> &'static str {
        match self.outcome {
            RunOutcome::Succeeded => "succeeded",
            RunOutcome::Partial { .. } => "partial",
            RunOutcome::Failed { .. } => "failed",
        }
    }

    /// The run published its rows: nothing was held back.
    #[must_use]
    pub const fn published(&self) -> bool {
        matches!(self.outcome, RunOutcome::Succeeded)
    }
}

/// The most pages one history read follows.
///
/// Twenty thousand daily rows is more than a century of trading days for one
/// security, so the bound is about a stuck cursor, not about the source: a
/// result this long means the offset stopped advancing.
const MAX_HISTORY_PAGES: u32 = 200;

/// Why a run published nothing.
///
/// Codes travel with the result and into the log; the message that names the
/// detail stays inside the run's record.
const PARTIAL_HTTP_STATUS: &str = "source_http_status";
const PARTIAL_MALFORMED: &str = "malformed_response";
const PARTIAL_STALLED: &str = "source_cursor_stalled";
/// A day asked of the daily sheet has no sheet of its own yet, and the source
/// has published nothing later that would settle it as a non-trading day.
const PARTIAL_SHEET_ABSENT: &str = "source_sheet_absent";

/// How far before a metals window the file is read to find the price still in
/// effect at its start: two weeks covers the New Year holidays, when the CBR
/// publishes nothing for ten days.
const GOLD_LOOKBACK_DAYS: i64 = 14;

/// One source read, before any of it is published.
enum Read {
    /// What the source said, and the range it proves.
    ///
    /// Boxed: a bond read carries the parsed schedule and issue terms beside
    /// the price rows, and the enum is otherwise sized by the widest variant
    /// for every source, including the ones that carry a single page.
    Fetched(Box<Fetched>),
    /// The read stopped early: nothing is published, and the code says why.
    Refused { code: &'static str, detail: String },
}

struct Fetched {
    publication: Publication,
    coverage: Coverage,
    raw_hash: String,
    /// The catalogue identity the rows name, for a MOEX series.
    instrument: Option<InstrumentId>,
    /// The schedule and issue terms a bond's price is quoted against.
    ///
    /// Present only for a bond series; the price publication does not need
    /// them, and a reader of the quotation does.
    bond: Option<BondEvidence>,
    /// The last day of the window this run published a sheet of its own for,
    /// for a source that answers one sheet per day.
    ///
    /// The queue advances its boundary on this and not on the run's success: a
    /// range that ends on a day the source answered with an earlier sheet is
    /// settled for the report, but the source has not published that day's own
    /// sheet yet, and the next run must ask for it again.
    own_through: Option<Date>,
}

/// What a bond series' run read beside its prices.
///
/// Both halves are optional: a source that fails one of them provides no
/// evidence for it, and the issue stays unvalued rather than valued against a
/// guessed principal.
struct BondEvidence {
    schedule: Option<ParsedSchedule>,
    terms: Option<ParsedTerms>,
}

impl Read {
    fn refused(code: &'static str, detail: impl Into<String>) -> Self {
        Self::Refused {
            code,
            detail: detail.into(),
        }
    }
}

/// Synchronise one series without publishing incomplete rows.
///
/// The scenario is the only boundary between `iaam-market` and `iaam-store`:
/// first the source's domain observations are parsed, then here they
/// are converted into textual table rows.
///
/// Two writes, and no third (ADR 0042): the series' lease before the network,
/// and then everything the fetch produced — every page and the run's
/// completion — in one transaction, so a kill anywhere in it publishes nothing
/// and a kill after it publishes all of it.
pub async fn sync_market(
    store: &dyn Store,
    transport: &dyn crate::ports::OutboundHttp,
    request: MarketSyncRequest,
) -> Result<MarketSyncResult, AppError> {
    if request.to < request.from {
        return Err(AppError::Invalid {
            field: "to".to_owned(),
            expected: "date no earlier than from".to_owned(),
            actual: request.to.to_string(),
        });
    }
    if let MarketSource::CbrDynamic { to, .. } = &request.source
        && *to != iaam_core::money::CurrencyCode::Rub
    {
        return Err(AppError::Invalid {
            field: "source.to".to_owned(),
            expected: "RUB for official CBR rates".to_owned(),
            actual: to.code().to_owned(),
        });
    }

    let series = series_for(&request.source);
    let handle = store
        .begin_market_run(
            series,
            request.from,
            request.to,
            OffsetDateTime::now_utc() + time::Duration::minutes(10),
        )
        .await?;

    let read = match read_source(transport, &request).await {
        Ok(read) => read,
        // A source that is down or says no is the caller's answer, not a run
        // outcome: it decides whether to wait or to fix the request. The run
        // is still closed, or the series' lease would stay held.
        Err(error @ (AppError::SourceUnreachable { .. } | AppError::SourceRefused { .. })) => {
            partial(store, &handle, error.code(), error.to_string()).await?;
            return Err(error);
        }
        // Any other transport failure is ours, and is answered as the partial
        // run it produced.
        Err(error) => {
            return partial(store, &handle, error.code(), error.to_string()).await;
        }
    };
    let fetched = match read {
        Read::Fetched(fetched) => *fetched,
        Read::Refused { code, detail } => return partial(store, &handle, code, detail).await,
    };
    let covered = fetched.coverage;
    let own_through = fetched.own_through;
    let rows = match publish(store, &handle, fetched).await {
        Ok(rows) => rows,
        Err(error) => return Err(fail_run(store, &handle, error).await),
    };
    Ok(MarketSyncResult {
        outcome: RunOutcome::Succeeded,
        rows,
        covered: Some(covered),
        reason_code: None,
        own_through,
    })
}

/// Read one source into the rows a publication carries.
///
/// Nothing is written until the whole read is in hand: a range is published
/// whole or not at all, so the completeness boundary never speaks for rows the
/// source did not answer for.
async fn read_source(
    transport: &dyn crate::ports::OutboundHttp,
    request: &MarketSyncRequest,
) -> Result<Read, AppError> {
    let read = match &request.source {
        MarketSource::Moex { .. } => read_moex(transport, request).await,
        // The daily sheet answers one date, so reaching a range means asking
        // for every business day of it: the sheet of a day the instance
        // missed while it was down is fetched by the run that follows.
        MarketSource::CbrDaily => read_cbr_daily(transport, request).await,
        MarketSource::CbrDynamic { .. } | MarketSource::CbrGold | MarketSource::CbrKeyRate => {
            read_one(transport, request).await
        }
    }?;
    match read {
        Read::Refused { code, detail } => Ok(Read::Refused { code, detail }),
        Read::Fetched(mut fetched) => {
            // A bond is quoted as a percentage of a principal that only the
            // schedule and the issue terms name. They are read beside the
            // prices, before the one publication transaction, as ADR 0042
            // requires of every network call.
            if let MarketSource::Moex {
                engine,
                market,
                secid,
                instrument,
                ..
            } = &request.source
                && engine == "stock"
                && market == "bonds"
            {
                fetched.bond = Some(read_bond_evidence(transport, *instrument, secid).await);
            }
            Ok(Read::Fetched(fetched))
        }
    }
}

/// What a bond series' schedule and issue terms say, or why neither is known.
async fn read_bond_evidence(
    transport: &dyn crate::ports::OutboundHttp,
    instrument: InstrumentId,
    secid: &str,
) -> BondEvidence {
    // Read issue terms first so schedule parsing knows whether the exchange
    // confirmed inflation-indexed principal (`FACEVALUE_TYPE = 'Индексированный'`).
    let terms = match read_terms(transport, instrument, secid).await {
        Ok(parsed) => Some(parsed),
        Err(error) => {
            tracing::warn!(
                secid,
                error = %error,
                "bond issue terms not read; the prices are published without them"
            );
            None
        }
    };
    let indexed_principal = terms.as_ref().is_some_and(|parsed| {
        parsed.terms.face_value_type.known().map(String::as_str)
            == Some(iaam_market::moex::bondization::INDEXED_FACE_VALUE_TYPE)
    });
    let schedule = match read_schedule(transport, secid, indexed_principal).await {
        Ok(parsed) => Some(parsed),
        // The run publishes prices, and its range is what it was asked for.
        // A schedule the source did not answer for is absent evidence, not a
        // reason to withhold prices the source did answer for: a guessed
        // principal would be worse than an unvalued holding.
        Err(error) => {
            tracing::warn!(
                secid,
                error = %error,
                "bond schedule not read; the prices are published without it"
            );
            None
        }
    };
    BondEvidence { schedule, terms }
}

/// One response, one publication: a source that answers a whole range at once.
async fn read_one(
    transport: &dyn crate::ports::OutboundHttp,
    request: &MarketSyncRequest,
) -> Result<Read, AppError> {
    // The metals file answers a range, so the range asked of it reaches back
    // far enough to hold the price still in effect when the requested window
    // begins: a window of non-publication days has no price of its own, and the
    // one it carries is the last the source published before it.
    let asked_from = match request.source {
        MarketSource::CbrGold => request.from - time::Duration::days(GOLD_LOOKBACK_DAYS),
        _ => request.from,
    };
    let response = transport
        .send(request_for(&request.source, asked_from, request.to))
        .await?;
    if !(200..300).contains(&response.status) {
        return Ok(Read::refused(
            PARTIAL_HTTP_STATUS,
            format!("source returned HTTP {}", response.status),
        ));
    }
    let observed_at = iaam_market::ObservedAt(OffsetDateTime::now_utc());
    let parsed = match parse_response(&request.source, &response.body, observed_at) {
        Ok(parsed) => parsed,
        Err(error) => return Ok(Read::refused(PARTIAL_MALFORMED, error.to_string())),
    };
    // Gold settles a window of non-publication days only on evidence: the file
    // must hold a price in effect when the window begins (that is what the
    // lookback above is for), and a day the file has no price for carries it.
    // An answer with no price at all — a failed or not-yet-written file — is a
    // refusal, exactly as it was before, so nothing is covered without it.
    if let MarketSource::CbrGold = request.source {
        let today = OffsetDateTime::now_utc()
            .to_offset(crate::jobs::market_offset())
            .date();
        if request.from > today {
            return Ok(Read::refused(
                PARTIAL_SHEET_ABSENT,
                format!("{}: the range starts after today", request.from),
            ));
        }
        let in_effect = matches!(&parsed, ParsedObservations::Fx(rows) if !rows.is_empty());
        if !in_effect {
            return Ok(Read::refused(
                PARTIAL_SHEET_ABSENT,
                format!(
                    "{}: no price in effect within {GOLD_LOOKBACK_DAYS} days before it",
                    request.from
                ),
            ));
        }
    }
    // The answer's own days settle the coverage: the requested span is an ask,
    // not a fact about the days a CBR answer published (iaam-gteu6).
    let coverage = coverage_for(request, &parsed);
    let publication = match parsed {
        ParsedObservations::Fx(rows) => Publication::Fx(rows.iter().map(fx_row).collect()),
        ParsedObservations::KeyRates(rows) => {
            Publication::KeyRates(rows.iter().map(key_rate_row).collect())
        }
        ParsedObservations::Prices { prices, accrued } => Publication::Prices {
            prices: prices.iter().map(price_row).collect(),
            accrued: accrued.iter().map(accrued_interest_row).collect(),
        },
    };
    Ok(Read::Fetched(Box::new(Fetched {
        publication,
        coverage,
        raw_hash: response.raw_hash,
        instrument: instrument_of(&request.source),
        bond: None,
        own_through: None,
    })))
}

/// A history read, page after page.
///
/// The exchange answers history in chunks, and its first chunk of a long range
/// is a full page: taking it for the whole range records a gap in the series
/// that nothing later can tell from a day the security did not trade. The
/// read follows the cursor's offset until the page reaches its total, and the
/// range is published only when it got there.
async fn read_moex(
    transport: &dyn crate::ports::OutboundHttp,
    request: &MarketSyncRequest,
) -> Result<Read, AppError> {
    let MarketSource::Moex {
        engine,
        market,
        board,
        secid,
        ..
    } = &request.source
    else {
        // `read_source` routes only a MOEX series here; the other sources
        // answer a whole range at once.
        return Ok(Read::refused(
            PARTIAL_MALFORMED,
            "a paged read was asked of a source that answers a whole range".to_owned(),
        ));
    };
    let mut prices = Vec::new();
    let mut accrued = Vec::new();
    let mut hashes = Vec::new();
    let mut start = 0;
    let mut pages = 0u32;
    let observed_at = iaam_market::ObservedAt(OffsetDateTime::now_utc());
    loop {
        if pages == MAX_HISTORY_PAGES {
            return Ok(Read::refused(
                PARTIAL_STALLED,
                format!("the source answered more than {MAX_HISTORY_PAGES} pages"),
            ));
        }
        pages += 1;
        let response = transport
            .send(history_request(HistoryQuery {
                engine,
                market,
                board,
                secid,
                from: request.from,
                till: request.to,
                start,
            }))
            .await?;
        if !(200..300).contains(&response.status) {
            return Ok(Read::refused(
                PARTIAL_HTTP_STATUS,
                format!("source returned HTTP {}", response.status),
            ));
        }
        let body = match core::str::from_utf8(&response.body) {
            Ok(body) => body,
            Err(error) => {
                return Ok(Read::refused(
                    PARTIAL_MALFORMED,
                    format!("MOEX response is not UTF-8: {error}"),
                ));
            }
        };
        match parse_response(&request.source, &response.body, observed_at) {
            Ok(ParsedObservations::Prices {
                prices: page_prices,
                accrued: page_accrued,
            }) => {
                prices.extend(page_prices.iter().map(price_row));
                accrued.extend(page_accrued.iter().map(accrued_interest_row));
            }
            Ok(_) => {
                return Ok(Read::refused(
                    PARTIAL_MALFORMED,
                    "a MOEX history response carried no prices".to_owned(),
                ));
            }
            Err(error) => return Ok(Read::refused(PARTIAL_MALFORMED, error.to_string())),
        }
        hashes.push(response.raw_hash);
        let cursor = match iaam_market::moex::parse::page_cursor(body) {
            Ok(cursor) => cursor,
            Err(error) => return Ok(Read::refused(PARTIAL_MALFORMED, error.to_string())),
        };
        match cursor {
            Some(cursor) if !cursor.ends() => {
                let next = cursor.next_start();
                if next <= start {
                    return Ok(Read::refused(
                        PARTIAL_STALLED,
                        format!("the source cursor stayed at {start}"),
                    ));
                }
                start = next;
            }
            _ => break,
        }
    }
    Ok(Read::Fetched(Box::new(Fetched {
        publication: Publication::Prices { prices, accrued },
        coverage: Coverage {
            from: request.from,
            to: request.to,
        },
        raw_hash: page_provenance(hashes),
        instrument: instrument_of(&request.source),
        bond: None,
        own_through: None,
    })))
}

/// The CBR's daily sheet, one business day at a time.
///
/// A range cannot be asked of this source, and publishing the whole range for
/// the one sheet that was fetched is a claim nobody made good on: a skipped
/// weekday would leave a hole the boundary says does not exist.
///
/// A day is covered when the source answered for it: the sheet the CBR holds in
/// effect is the answer to "which rates apply on this date", and its own `Date`
/// says when it was written. A sheet dated later than the day asked is not an
/// answer about it, and a `404` or a malformed reply covers nothing; either
/// leaves the day open for the run that follows.
///
/// The queue moves its boundary on a sheet of the source's own, not on the
/// run's success (`MarketSyncJob::advanced`), so a day settled by an earlier
/// sheet is asked again and the CBR's own sheet replaces the carried rate when
/// it appears. A range that would reach past today stops at today.
async fn read_cbr_daily(
    transport: &dyn crate::ports::OutboundHttp,
    request: &MarketSyncRequest,
) -> Result<Read, AppError> {
    let mut rows = Vec::new();
    let mut hashes = Vec::new();
    // The latest date the source published a sheet for, whichever day was asked.
    let mut latest_sheet: Option<Date> = None;
    // The last day of the range whose answer carried a sheet dated that day.
    let mut last_own_sheet: Option<Date> = None;
    // Whether every day of the range was answered with a sheet that speaks for
    // that day: its own, or an earlier one the source says is still in effect.
    let mut every_day_answered = true;
    let observed_at = iaam_market::ObservedAt(OffsetDateTime::now_utc());
    let mut day = request.from;
    while day <= request.to {
        let response = transport.send(daily_request(day)).await?;
        // The same answer as another date's sheet: the source holds no sheet
        // for this day. It is neither a claim about the day nor a failure of
        // this run, so only the sheet dates collected below settle it.
        if response.status == 404 {
            // The date has no sheet at all: the source did not answer for it,
            // so nothing in this run can settle it.
            every_day_answered = false;
            day += time::Duration::days(1);
            continue;
        }
        if !(200..300).contains(&response.status) {
            return Ok(Read::refused(
                PARTIAL_HTTP_STATUS,
                format!("{day}: source returned HTTP {}", response.status),
            ));
        }
        let parsed = match parse_response(&request.source, &response.body, observed_at) {
            Ok(ParsedObservations::Fx(parsed)) => parsed,
            Ok(_) => {
                return Ok(Read::refused(
                    PARTIAL_MALFORMED,
                    format!("{day}: a daily response carried no rates"),
                ));
            }
            Err(error) => {
                return Ok(Read::refused(PARTIAL_MALFORMED, format!("{day}: {error}")));
            }
        };
        // The sheet carries its own date, and a sheet of another date is not
        // published a second time under the day that happened to ask for it.
        let Some(sheet) = parsed.first().map(|row| row.trade_date.0) else {
            return Ok(Read::refused(
                PARTIAL_MALFORMED,
                format!("{day}: a daily response carried no rates"),
            ));
        };
        latest_sheet = Some(latest_sheet.map_or(sheet, |latest| latest.max(sheet)));
        // A sheet dated after the day asked for is not an answer about that
        // day: it cannot settle it either.
        if sheet > day {
            every_day_answered = false;
        }
        if sheet == day {
            rows.extend(parsed.iter().map(fx_row));
            hashes.push(response.raw_hash);
            last_own_sheet = Some(day);
        }
        day += time::Duration::days(1);
    }

    // A day that has not happened yet cannot be settled by an answer about it:
    // the CBR answers a future date with the sheet it holds now, and the sheet
    // of that date is written later, on the day itself. The queue never asks
    // for a future day; a manual call can, and its answer must stop at today.
    let today = OffsetDateTime::now_utc()
        .to_offset(crate::jobs::market_offset())
        .date();
    let end = request.to.min(today);
    if end < request.from {
        return Ok(Read::refused(
            PARTIAL_SHEET_ABSENT,
            format!("{}: the range starts after today", request.from),
        ));
    }
    // Every day below the latest sheet is settled: the archive holds everything
    // up to that date. The latest day itself is settled by its own sheet, or —
    // where the source answered every day of the range with a sheet it declares
    // in effect — by that answer: the source is asked "which rates are in effect
    // on this date", so its reply settles the date it replied about. A `404`, a
    // malformed answer or a sheet dated after the day asked keeps the day open,
    // and the run that follows asks for it again.
    let settled_to = if every_day_answered {
        Some(end)
    } else {
        latest_sheet.map(|latest| {
            let through_latest = latest - time::Duration::days(1);
            last_own_sheet.map_or(through_latest, |own| own.max(through_latest))
        })
    };
    match (latest_sheet, settled_to) {
        (Some(_), Some(settled)) if settled >= end => Ok(Read::Fetched(Box::new(Fetched {
            publication: Publication::Fx(rows),
            coverage: Coverage {
                from: request.from,
                to: end,
            },
            raw_hash: page_provenance(hashes),
            instrument: instrument_of(&request.source),
            bond: None,
            own_through: last_own_sheet,
        }))),
        (Some(latest), settled) => {
            let asked = settled.map_or(request.from, |settled| settled + time::Duration::days(1));
            Ok(Read::refused(
                PARTIAL_SHEET_ABSENT,
                format!("{asked}: the source's latest sheet is dated {latest}"),
            ))
        }
        (None, _) => Ok(Read::refused(
            PARTIAL_MALFORMED,
            "no business day in the requested range".to_owned(),
        )),
    }
}

/// The catalogue identity a read names, for a MOEX series.
fn instrument_of(source: &MarketSource) -> Option<InstrumentId> {
    match source {
        MarketSource::Moex { instrument, .. } => Some(*instrument),
        // Gold names a currency pair series, not a catalogue instrument.
        MarketSource::CbrDaily
        | MarketSource::CbrDynamic { .. }
        | MarketSource::CbrGold
        | MarketSource::CbrKeyRate => None,
    }
}

/// One provenance coordinate for a publication made of several responses.
///
/// One page keeps its own hash. Several pages cannot share one body's hash, so
/// the coordinate names exactly the set of bodies the rows came from.
fn page_provenance(hashes: Vec<String>) -> String {
    if let [hash] = hashes.as_slice() {
        return hash.clone();
    }
    use sha2::Digest;
    let mut digest = sha2::Sha256::new();
    for hash in &hashes {
        digest.update(hash.as_bytes());
        digest.update(b"\n");
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// One response's observations, after the source's shapes have become the
/// store's rows and before the store sees them.
///
/// Prices and accrued interest travel together because one MOEX row carries
/// both; FX and key rates are whole responses of their own.
enum Publication {
    Prices {
        prices: Vec<PriceRow>,
        accrued: Vec<AccruedInterestRow>,
    },
    Fx(Vec<FxRow>),
    KeyRates(Vec<KeyRateRow>),
}

/// The days a run's answer proves, written into the run's own coverage.
///
/// A CBR answer names the days it published, one record per day, and the requested
/// span says nothing about them: the source lags by a day, skips weekends and skips
/// holidays. Recording the requested end would let `/v1/market/fx` call a period
/// complete that no rate reached — one published row was enough for the whole
/// requested boundary.
fn coverage_for(request: &MarketSyncRequest, parsed: &ParsedObservations) -> Coverage {
    let today = OffsetDateTime::now_utc()
        .to_offset(crate::jobs::market_offset())
        .date();
    let published_through = match (&request.source, parsed) {
        // The answer's own days settle the coverage, and a day that has not
        // come yet is not answered by a file that holds no rate for it.
        (MarketSource::CbrDynamic { .. }, ParsedObservations::Fx(observations)) => observations
            .iter()
            .map(|observation| observation.trade_date.0)
            .max()
            .map(|last| last.min(request.to))
            .or(Some(request.to.min(today))),
        // The metals file answers a range: every day of it is answered, and a
        // day without a price of its own is a day the source published none for
        // — its price is the one the file declares in effect. The answer is
        // capped at today, because a day that has not come has no price yet.
        (MarketSource::CbrGold, _) => {
            return Coverage {
                from: request.from,
                to: request.to.min(today),
            };
        }
        _ => None,
    };
    let to = published_through.unwrap_or(request.to);
    Coverage {
        // Only the daily sheet files one day at a time; a range source covers
        // the span it asked for as far as it published, so a metals run that
        // answers Thursday through Monday covers Thursday through Monday and
        // not just its last rate date.
        from: if matches!(request.source, MarketSource::CbrDaily) {
            to
        } else {
            request.from
        },
        to,
    }
}

/// Publish one response: its pages and the run's completion in one
/// transaction, returning the number of rows written.
async fn publish(
    store: &dyn Store,
    handle: &RunHandle,
    fetched: Fetched,
) -> Result<usize, AppError> {
    let Fetched {
        publication,
        coverage,
        raw_hash,
        instrument,
        bond,
        own_through: _,
    } = fetched;
    let run = handle.clone();
    let work = move |tx: &mut dyn StoreTx| -> Result<TxResult, AppError> {
        if let Some(id) = instrument
            && tx.instrument(id)?.is_none()
        {
            return Err(AppError::NotFound {
                what: "instrument",
                id: id.inner().to_string(),
            });
        }
        let written = match publication {
            Publication::Prices { prices, accrued } => {
                tx.record_prices(&run, &raw_hash, &prices)?
                    + tx.record_accrued_interest(&run, &raw_hash, &accrued)?
            }
            Publication::Fx(rows) => tx.record_fx(&run, &raw_hash, &rows)?,
            Publication::KeyRates(rows) => tx.record_key_rate(&run, &raw_hash, &rows)?,
        };
        // The schedule and the terms are what a later valuation reads for the
        // principal and the accrued coupon. They enter the same transaction as
        // the prices: a kill leaves the observation and what it is quoted
        // against together, or leaves neither (ADR 0042 point 1). An
        // incomplete schedule is still written as evidence; its verdict, not
        // its absence, keeps it out of the calculation.
        //
        // A source code this build's dictionary does not know is the one
        // failure that does not sink the publication: the exchange changes
        // offer wording, and a corporate issue may state its face in a
        // currency the dictionary has no row for. `Invalid` therefore skips
        // that part only — the unknown code is never written to the database —
        // while a store failure still rolls the whole transaction back. The
        // standalone `sync_schedule` and `sync_issue_terms` keep refusing
        // outright: a caller that asked for the schedule alone gets its
        // answer.
        if let Some(bond) = bond {
            let instrument = instrument.ok_or_else(|| {
                AppError::Store(
                    "a bond schedule was read for a source with no instrument".to_owned(),
                )
            })?;
            let currencies = tx.market_source_codes(SCHEDULE_SOURCE_ID, "currency")?;
            if let Some(schedule) = &bond.schedule {
                let dictionaries = ScheduleDictionaries {
                    repayment_kinds: tx
                        .market_source_codes(SCHEDULE_SOURCE_ID, "principal_repayment_kind")?,
                    offer_kinds: tx.market_source_codes(SCHEDULE_SOURCE_ID, "offer_kind")?,
                    currencies: currencies.clone(),
                };
                match schedule_rows(schedule, instrument, &dictionaries) {
                    Ok(rows) => {
                        let outcome = tx.record_schedule_snapshot(
                            &rows.header,
                            &rows.coupons,
                            &rows.repayments,
                            &rows.windows,
                        )?;
                        tx.record_schedule_completeness(
                            &outcome.snapshot_id,
                            true,
                            rows.validated,
                            rows.reason.as_deref(),
                            &rows.pages_seen,
                        )?;
                    }
                    // The translation refused a source code: keep the prices
                    // and the run, and leave the issue unvalued rather than
                    // valued against a schedule the dictionary cannot read.
                    Err(error @ AppError::Invalid { .. }) => tracing::warn!(
                        instrument = %instrument.inner(),
                        error = %error,
                        "bond schedule not recorded; its prices are published without it"
                    ),
                    Err(error) => return Err(error),
                }
            }
            if let Some(terms) = &bond.terms {
                match terms_row(terms, instrument, &currencies) {
                    Ok(row) => {
                        tx.record_issue_terms(&row)?;
                        // The catalogue row may predate the exchange terms
                        // (broker registration records the settlement
                        // currency), so every recorded observation refreshes
                        // the obligation currency from FACEUNIT. A currency
                        // code the dictionary cannot translate is left as the
                        // catalogue holds it rather than guessed.
                        if let Some(currency) = face_currency(&row, &currencies) {
                            tx.update_instrument_denomination_currency(instrument, currency)?;
                        }
                    }
                    Err(error @ AppError::Invalid { .. }) => tracing::warn!(
                        instrument = %instrument.inner(),
                        error = %error,
                        "bond issue terms not recorded; their prices are published without them"
                    ),
                    Err(error) => return Err(error),
                }
            }
        }
        tx.finish_run(&run, RunOutcome::Succeeded, Some(coverage))?;
        Ok(Box::new(written) as TxResult)
    };
    let published = store.transact(Box::new(work)).await?;
    published
        .downcast::<usize>()
        .map(|rows| *rows)
        .map_err(|_| AppError::Store("market publication returned an unexpected result".to_owned()))
}

/// Synchronise the market through the application's assembled dependencies.
///
/// The server calls this façade rather than accessing the storage adapter:
/// source and recording orchestration remains in `iaam-app`.
pub async fn sync_market_with_services(
    services: &AppServices,
    request: MarketSyncRequest,
) -> Result<MarketSyncResult, AppError> {
    // Reject an unknown catalogue identity before acquiring a lease or calling
    // the source. Broker snapshots do not themselves register instruments.
    if let MarketSource::Moex { instrument, .. } = &request.source
        && services.directory.instrument(*instrument).await?.is_none()
    {
        return Err(AppError::NotFound {
            what: "instrument",
            id: instrument.inner().to_string(),
        });
    }
    // The main connection, not the market one: publication is one transaction
    // with everything else a request writes (ADR 0042 point 1).
    sync_market(services.store.as_ref(), services.http.as_ref(), request).await
}

fn request_for(source: &MarketSource, from: Date, to: Date) -> HttpRequest {
    match source {
        MarketSource::Moex {
            engine,
            market,
            board,
            secid,
            ..
        } => history_request(HistoryQuery {
            engine,
            market,
            board,
            secid,
            from,
            till: to,
            start: 0,
        }),
        MarketSource::CbrDaily => daily_request(to),
        MarketSource::CbrGold => iaam_market::cbr::metals_request(from, to),
        MarketSource::CbrDynamic {
            cbr_currency_id, ..
        } => dynamic_request(from, to, cbr_currency_id),
        MarketSource::CbrKeyRate => key_rate_request(from, to),
    }
}

enum ParsedObservations {
    Prices {
        prices: Vec<PriceObservation>,
        accrued: Vec<AccruedInterestObservation>,
    },
    Fx(Vec<FxObservation>),
    KeyRates(Vec<KeyRateObservation>),
}

fn parse_response(
    source: &MarketSource,
    body: &[u8],
    observed_at: iaam_market::ObservedAt,
) -> Result<ParsedObservations, AppError> {
    match source {
        MarketSource::Moex {
            instrument,
            engine,
            market,
            ..
        } => {
            let body = core::str::from_utf8(body)
                .map_err(|error| AppError::Store(format!("MOEX response is not UTF-8: {error}")))?;
            let prices = iaam_market::moex::parse::parse_history(
                body,
                *instrument,
                observed_at,
                iaam_market::moex::parse::MarketSegment { engine, market },
            )
            .map_err(|error| AppError::Store(error.to_string()))?;
            // The same response, the same knowledge coordinate: accrued interest is in the same
            // row as the price and requires no second request.
            let accrued =
                iaam_market::moex::parse::parse_accrued_interest(body, *instrument, observed_at)
                    .map_err(|error| AppError::Store(error.to_string()))?;
            Ok(ParsedObservations::Prices { prices, accrued })
        }
        MarketSource::CbrDaily => {
            let body = iaam_market::cbr::fx::decode_cp1251(body);
            iaam_market::cbr::fx::parse_daily(&body, observed_at)
                .map(ParsedObservations::Fx)
                .map_err(|error| AppError::Store(error.to_string()))
        }
        MarketSource::CbrGold => {
            let body = iaam_market::cbr::fx::decode_cp1251(body);
            iaam_market::cbr::fx::parse_gold(&body, observed_at)
                .map(ParsedObservations::Fx)
                .map_err(|error| AppError::Store(error.to_string()))
        }
        MarketSource::CbrDynamic {
            cbr_currency_id, ..
        } => {
            let body = iaam_market::cbr::fx::decode_cp1251(body);
            iaam_market::cbr::fx::parse_dynamic(&body, cbr_currency_id, observed_at)
                .map(ParsedObservations::Fx)
                .map_err(|error| AppError::Store(error.to_string()))
        }
        MarketSource::CbrKeyRate => {
            let body = core::str::from_utf8(body).map_err(|error| {
                AppError::Store(format!("Central Bank response is not UTF-8: {error}"))
            })?;
            iaam_market::cbr::key_rate::parse_key_rate(body, observed_at)
                .map(ParsedObservations::KeyRates)
                .map_err(|error| AppError::Store(error.to_string()))
        }
    }
}

fn series_for(source: &MarketSource) -> SeriesKey {
    match source {
        MarketSource::Moex {
            instrument, board, ..
        } => crate::scenarios::market_reference::moex_price_series(*instrument, board),
        MarketSource::CbrDaily => SeriesKey {
            source_id: "cbr".to_owned(),
            dataset: "fx".to_owned(),
            series_key: iaam_market::cbr::fx::CBR_DAILY_SERIES.to_owned(),
        },
        MarketSource::CbrGold => SeriesKey {
            source_id: "cbr".to_owned(),
            dataset: "fx".to_owned(),
            series_key: iaam_market::cbr::fx::XAU_RUB_SERIES.to_owned(),
        },
        MarketSource::CbrDynamic {
            cbr_currency_id,
            to,
            ..
        } => SeriesKey {
            source_id: "cbr".to_owned(),
            dataset: "fx".to_owned(),
            // The run fetched one pair, so the pair names it. An identifier the
            // CBR dictionary does not map keeps the request's own spelling: its
            // records are skipped by the parser, so the run publishes no rows.
            series_key: iaam_market::cbr::fx::currency_for_cbr_id(cbr_currency_id).map_or_else(
                || format!("{cbr_currency_id}:{}", to.code()),
                |from| iaam_market::cbr::fx::fx_series_key(from, *to),
            ),
        },
        MarketSource::CbrKeyRate => SeriesKey {
            source_id: "cbr".to_owned(),
            dataset: "key_rate".to_owned(),
            series_key: "key_rate".to_owned(),
        },
    }
}

fn price_row(observation: &PriceObservation) -> PriceRow {
    PriceRow {
        instrument_id: observation.instrument.inner().to_string(),
        board: observation.venue.board.clone(),
        session: observation.venue.session,
        trade_date: observation.trade_date.0.to_string(),
        kind: price_kind(observation.kind).to_owned(),
        observed_at: observation
            .observed_at
            .0
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| observation.observed_at.0.to_string()),
        price: observation.price.inner().to_string(),
        currency: observation.currency.code().to_owned(),
        quotation_basis: observation.basis.code().to_owned(),
        basis_evidence: observation.basis_evidence.clone(),
        executability: executability(observation.executability).to_owned(),
    }
}

fn accrued_interest_row(observation: &AccruedInterestObservation) -> AccruedInterestRow {
    AccruedInterestRow {
        instrument_id: observation.instrument.inner().to_string(),
        board: observation.venue.board.clone(),
        session: observation.venue.session,
        trade_date: observation.trade_date.0.to_string(),
        observed_at: observation
            .observed_at
            .0
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| observation.observed_at.0.to_string()),
        per_unit: observation.per_unit.value().inner().to_string(),
        currency: observation.per_unit.currency().code().to_owned(),
    }
}

fn fx_row(observation: &FxObservation) -> FxRow {
    FxRow {
        from_code: observation.from.code().to_owned(),
        to_code: observation.to.code().to_owned(),
        trade_date: observation.trade_date.0.to_string(),
        observed_at: observation
            .observed_at
            .0
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| observation.observed_at.0.to_string()),
        nominal: observation.nominal,
        value: observation.value.inner().to_string(),
        unit_rate: observation.unit_rate.inner().to_string(),
    }
}

fn key_rate_row(observation: &KeyRateObservation) -> KeyRateRow {
    KeyRateRow {
        trade_date: observation.trade_date.0.to_string(),
        observed_at: observation
            .observed_at
            .0
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| observation.observed_at.0.to_string()),
        rate: observation.rate.inner().to_string(),
    }
}

fn price_kind(kind: PriceKind) -> &'static str {
    match kind {
        PriceKind::Close => "close",
        PriceKind::LegalClose => "legal_close",
        PriceKind::WeightedAverage => "weighted_average",
        PriceKind::MarketPrice2 => "market_price_2",
        PriceKind::MarketPrice3 => "market_price_3",
        PriceKind::AdmittedQuote => "admitted_quote",
    }
}

fn executability(value: iaam_market::Executability) -> &'static str {
    match value {
        iaam_market::Executability::Executable => "executable",
        iaam_market::Executability::IndicativePreviousClose => "indicative_previous_close",
    }
}

/// Close the run after a failed publication and answer with the failure.
///
/// The publication's own transaction has already rolled back, so this is a
/// second transaction that writes nothing but the completion: without it the
/// series' lease would stay held until it expired.
async fn fail_run(store: &dyn Store, handle: &RunHandle, error: AppError) -> AppError {
    let reason = error.to_string();
    let _ = close_run(store, handle, RunOutcome::Failed { reason }).await;
    error
}

async fn partial(
    store: &dyn Store,
    handle: &RunHandle,
    code: &'static str,
    detail: String,
) -> Result<MarketSyncResult, AppError> {
    tracing::warn!(
        series = %handle.series.series_key,
        reason = code,
        detail = %detail,
        "market series read stopped before publication"
    );
    close_run(
        store,
        handle,
        RunOutcome::Partial {
            reason: format!("{code}: {detail}"),
        },
    )
    .await?;
    Ok(MarketSyncResult {
        outcome: RunOutcome::Partial { reason: detail },
        rows: 0,
        covered: None,
        reason_code: Some(code),
        own_through: None,
    })
}

/// Complete a run without publishing anything.
async fn close_run(
    store: &dyn Store,
    handle: &RunHandle,
    outcome: RunOutcome,
) -> Result<(), AppError> {
    let run = handle.clone();
    store
        .transact(Box::new(move |tx: &mut dyn StoreTx| {
            tx.finish_run(&run, outcome, None)?;
            Ok(Box::new(()) as TxResult)
        }))
        .await
        .map(|_| ())
}

#[cfg(test)]
mod origin_tests {
    use super::*;

    fn provenance() -> Provenance {
        Provenance::new(
            SourceId::new_random(),
            RawHash::parse(&"c".repeat(64)).expect("hash"),
            ParserVersion("queue-test/1".to_owned()),
        )
    }

    /// The scheduled pass presents no credential, and it must not invent one:
    /// a made-up token id would be indistinguishable in the journal from a
    /// token somebody actually held.
    #[test]
    fn the_daily_queue_stamps_no_declared_by() {
        let stamped = SyncOrigin::Schedule.declare(provenance());
        assert_eq!(stamped.declared_by(), None);
    }

    /// The manual route keeps the credential that presented the facts.
    #[test]
    fn a_token_origin_keeps_its_attribution() {
        let principal = PrincipalId::new_random();
        let stamped = SyncOrigin::Token(principal).declare(provenance());
        assert_eq!(stamped.declared_by(), Some(principal));
    }
}

#[cfg(test)]
mod market_tests {
    use super::*;
    use crate::ports::{OutboundHttp, OutboundResponse};
    use async_trait::async_trait;
    use iaam_core::instrument::{CurrencyRoles, InstrumentKind};
    use iaam_core::money::CurrencyCode;
    use iaam_store::market::MarketStore;
    use iaam_store::reference::InstrumentRecord;
    use std::sync::Mutex;
    use time::macros::{date, datetime};

    /// A file-backed store, the adapter the scenario publishes through, and a
    /// second connection the assertions read with.
    ///
    /// Publication is one transaction on the main connection (ADR 0042 point
    /// 1), and the adapter owns that connection; a reader of the same file is
    /// what the server's market routes have, and what the test must read with
    /// to see what a reader would.
    struct Disk {
        directory: std::path::PathBuf,
        path: std::path::PathBuf,
        adapter: crate::adapters::sqlite::SqliteAdapter,
    }

    impl Disk {
        fn new() -> Self {
            let directory =
                std::env::temp_dir().join(format!("iaam-sync-market-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).expect("temporary directory");
            let path = directory.join("iaam.sqlite");
            let store = MarketStore::open(&path).expect("store");
            Self {
                directory,
                path,
                adapter: crate::adapters::sqlite::SqliteAdapter::new(store),
            }
        }

        fn seed_instrument(&self, instrument: InstrumentId) {
            self.reader()
                .upsert_instrument(&InstrumentRecord {
                    id: instrument,
                    kind: Some(InstrumentKind::Share),
                    symbol: "SBER".to_owned(),
                    title: "Sberbank".to_owned(),
                    blocked_tca_flag: false,
                    currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                    lineage: None,
                    metadata: None,
                })
                .expect("instrument");
        }

        /// The same database as a reader sees it.
        fn reader(&self) -> MarketStore {
            MarketStore::open_existing(&self.path).expect("read connection")
        }
    }

    impl Drop for Disk {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    #[test]
    fn one_bond_response_yields_both_prices_and_accrued_interest() {
        // ACCINT arrives in the same row as CLOSE. A second request
        // for it would be an unnecessary call to the source and a second
        // knowledge coordinate for the same row.
        let body = std::fs::read("../../tests/fixtures/market/moex-iss-history-ofz.json").unwrap();
        let parsed = parse_response(
            &MarketSource::Moex {
                instrument: iaam_core::ids::InstrumentId::new_random(),
                engine: "stock".to_owned(),
                market: "bonds".to_owned(),
                board: "TQOB".to_owned(),
                secid: "SU26238RMFS4".to_owned(),
            },
            &body,
            iaam_market::ObservedAt(datetime!(2026-08-27 12:00:00 UTC)),
        )
        .unwrap();
        let ParsedObservations::Prices { prices, accrued } = parsed else {
            panic!("bond response must yield both types of observation");
        };
        assert!(!prices.is_empty());
        assert!(!accrued.is_empty());
    }

    struct FixtureTransport {
        body: Vec<u8>,
        status: u16,
    }

    #[async_trait]
    impl OutboundHttp for FixtureTransport {
        async fn send(&self, _request: HttpRequest) -> Result<OutboundResponse, AppError> {
            Ok(OutboundResponse {
                status: self.status,
                raw_hash: "fixture-hash".to_owned(),
                body: self.body.clone(),
            })
        }
    }

    /// A source that answers through a closure and records what it was asked.
    ///
    /// The pages of one history read and the sheets of one daily range differ
    /// per request, so a single fixed answer cannot test them.
    struct ScriptedTransport<F> {
        answer: F,
        asked: Mutex<Vec<String>>,
    }

    impl<F> ScriptedTransport<F>
    where
        F: Fn(&HttpRequest) -> (u16, Vec<u8>) + Send + Sync,
    {
        fn new(answer: F) -> Self {
            Self {
                answer,
                asked: Mutex::new(Vec::new()),
            }
        }

        fn asked(&self) -> Vec<String> {
            self.asked.lock().expect("request log").clone()
        }
    }

    #[async_trait]
    impl<F> OutboundHttp for ScriptedTransport<F>
    where
        F: Fn(&HttpRequest) -> (u16, Vec<u8>) + Send + Sync,
    {
        async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
            let asked = {
                let mut asked = self.asked.lock().expect("request log");
                asked.push(request.url());
                asked.len()
            };
            let (status, body) = (self.answer)(&request);
            Ok(OutboundResponse {
                status,
                body,
                raw_hash: format!("page-hash-{asked}"),
            })
        }
    }

    /// One page of an invented history answer: `rows` daily rows from `index`
    /// of `total`, in the shape the exchange sends them.
    fn history_page(index: usize, total: usize, rows: usize) -> Vec<u8> {
        let mut data = Vec::new();
        for offset in 0..rows {
            let day = date!(2026 - 01 - 01) + time::Duration::days((index + offset) as i64);
            data.push(serde_json::json!([
                "TQBR",
                day.to_string(),
                100.5,
                3,
                "SUR",
            ]));
        }
        serde_json::json!({
            "history": {
                "columns": ["BOARDID", "TRADEDATE", "CLOSE", "TRADINGSESSION", "CURRENCYID"],
                "data": data,
            },
            "history.cursor": {
                "columns": ["INDEX", "TOTAL", "PAGESIZE"],
                "metadata": {},
                "data": [[index, total, 100]],
            }
        })
        .to_string()
        .into_bytes()
    }

    /// A CBR date as the source writes it: `DD.MM.YYYY`.
    fn dotted(day: Date) -> String {
        format!(
            "{:02}.{:02}.{}",
            day.day(),
            u8::from(day.month()),
            day.year()
        )
    }

    /// The CBR's daily sheet, dated as the request asks.
    ///
    /// The fixture is `windows-1251` and carries its own date in the root
    /// element; the parser reads the date from there, so two sheets of one
    /// range must differ in it or they collide on the same key.
    fn daily_sheet_for(day: Date) -> Vec<u8> {
        let mut body =
            include_bytes!("../../../../tests/fixtures/market/cbr-xml-daily.xml").to_vec();
        let at = body
            .windows(10)
            .position(|window| window == b"26.08.2026")
            .expect("the fixture carries a date");
        let date = format!("{:02}.{:02}.{}", day.day(), day.month() as u8, day.year());
        body.splice(at..at + 10, date.into_bytes());
        body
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

    fn cbr_daily_series() -> SeriesKey {
        SeriesKey {
            source_id: "cbr".to_owned(),
            dataset: "fx".to_owned(),
            series_key: iaam_market::cbr::fx::CBR_DAILY_SERIES.to_owned(),
        }
    }

    #[tokio::test]
    async fn revised_daily_run_proves_only_its_pair_and_interval() {
        let disk = Disk::new();
        let transport = ScriptedTransport::new(|request: &HttpRequest| {
            let day = requested_day(&request.url());
            let sheet = if day == date!(2026 - 08 - 23) {
                date!(2026 - 08 - 22)
            } else {
                day
            };
            (200, daily_sheet_for(sheet))
        });
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDaily,
                from: date!(2026 - 08 - 22),
                to: date!(2026 - 08 - 24),
            },
        )
        .await
        .expect("sync");
        assert_eq!(result.status(), "succeeded");
        let reader = disk.reader();
        let knowledge = "9999-12-31T23:59:59Z";
        assert!(
            reader
                .cbr_carry_evidenced(
                    ("USD", "RUB"),
                    (iaam_market::cbr::fx::CBR_DAILY_SERIES, None),
                    date!(2026 - 08 - 22),
                    date!(2026 - 08 - 23),
                    knowledge
                )
                .unwrap()
        );
        assert!(
            !reader
                .cbr_carry_evidenced(
                    ("XAU", "RUB"),
                    (iaam_market::cbr::fx::XAU_RUB_SERIES, None),
                    date!(2026 - 08 - 22),
                    date!(2026 - 08 - 23),
                    knowledge
                )
                .unwrap()
        );
        assert!(
            !reader
                .cbr_carry_evidenced(
                    ("USD", "RUB"),
                    (iaam_market::cbr::fx::CBR_DAILY_SERIES, None),
                    date!(2026 - 08 - 22),
                    date!(2026 - 08 - 25),
                    knowledge
                )
                .unwrap()
        );
    }

    /// The shape of the evidence the weekend carry rests on: a run asked for
    /// Thursday through Monday answers a sheet of its own for the working days
    /// and the latest sheet for the weekend, and its coverage names the whole
    /// span it settled.
    #[tokio::test]
    async fn a_thursday_to_monday_run_covers_the_weekend_from_the_friday_sheet() {
        let disk = Disk::new();
        let transport = ScriptedTransport::new(|request: &HttpRequest| {
            let day = requested_day(&request.url());
            // Saturday and Sunday have no sheet of their own: the source answers
            // the one it holds last, Friday's.
            let sheet = if day == date!(2026 - 08 - 22) || day == date!(2026 - 08 - 23) {
                date!(2026 - 08 - 21)
            } else {
                day
            };
            (200, daily_sheet_for(sheet))
        });
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDaily,
                from: date!(2026 - 08 - 20),
                to: date!(2026 - 08 - 24),
            },
        )
        .await
        .expect("sync");
        assert_eq!(result.status(), "succeeded", "{result:?}");
        assert_eq!(
            result.covered,
            Some(Coverage {
                from: date!(2026 - 08 - 20),
                to: date!(2026 - 08 - 24),
            }),
            "the coverage names every day the run settled"
        );
        assert_eq!(
            transport.asked().len(),
            5,
            "one request per calendar day of the range"
        );
        let reader = disk.reader();
        let knowledge = "9999-12-31T23:59:59Z";
        for weekend in [date!(2026 - 08 - 22), date!(2026 - 08 - 23)] {
            assert!(
                reader
                    .cbr_carry_evidenced(
                        ("USD", "RUB"),
                        (iaam_market::cbr::fx::CBR_DAILY_SERIES, None),
                        date!(2026 - 08 - 21),
                        weekend,
                        knowledge,
                    )
                    .expect("weekend evidence"),
                "Friday's rate is carried over {weekend}, evidenced by the run's coverage"
            );
            assert!(
                !reader
                    .cbr_carry_evidenced(
                        ("XAU", "RUB"),
                        (iaam_market::cbr::fx::XAU_RUB_SERIES, None),
                        date!(2026 - 08 - 21),
                        weekend,
                        knowledge,
                    )
                    .expect("gold evidence"),
                "a currency's weekend evidence says nothing about gold"
            );
        }
    }

    /// A range of weekend days alone is settled by the source's own answer:
    /// every day of it was asked, and the source replied with the sheet it holds
    /// in effect. The earlier rates are not republished under the weekend's
    /// dates, and the coverage they get is what carries the rate onto them.
    #[tokio::test]
    async fn a_weekend_only_range_is_settled_by_the_sheet_in_effect() {
        let disk = Disk::new();
        let transport =
            ScriptedTransport::new(|_: &HttpRequest| (200, daily_sheet_for(date!(2026 - 08 - 21))));
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDaily,
                from: date!(2026 - 08 - 22),
                to: date!(2026 - 08 - 23),
            },
        )
        .await
        .expect("sync");
        assert_eq!(result.status(), "succeeded", "{result:?}");
        assert_eq!(result.rows, 0, "Friday's sheet is not republished");
        assert_eq!(
            result.covered.map(|coverage| (coverage.from, coverage.to)),
            Some((date!(2026 - 08 - 22), date!(2026 - 08 - 23))),
            "the answered weekend is the covered one"
        );
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            Some(date!(2026 - 08 - 23)),
            "the answered weekend is settled, not refused"
        );
    }

    #[tokio::test]
    async fn gold_sync_publishes_per_gram_and_refuses_ambiguous_quotes() {
        let disk = Disk::new();
        let valid = br#"<Metall><Record Date="05.12.2026" Code="1"><Buy>5000,00</Buy><Sell>5000,00</Sell></Record></Metall>"#;
        let request = || MarketSyncRequest {
            source: MarketSource::CbrGold,
            from: date!(2026 - 12 - 05),
            to: date!(2026 - 12 - 05),
        };
        let transport = FixtureTransport {
            body: valid.to_vec(),
            status: 200,
        };
        assert_eq!(
            sync_market(&disk.adapter, &transport, request())
                .await
                .expect("sync")
                .status(),
            "succeeded"
        );
        let reader = disk.reader();
        let rows = reader
            .fx_between(
                "cbr",
                "fx",
                "XAU",
                "RUB",
                iaam_store::market::MarketWindow {
                    from: "2026-12-05",
                    to: "2026-12-05",
                    knowledge_as_of: "9999-12-31T23:59:59Z",
                },
            )
            .expect("read");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].nominal, 1);
        assert_eq!(rows[0].unit_rate, "5000.00");
        let bad = FixtureTransport {
            body: String::from_utf8(valid.to_vec())
                .unwrap()
                .replace("<Sell>5000,00", "<Sell>5001,00")
                .into_bytes(),
            status: 200,
        };
        let refused = sync_market(&disk.adapter, &bad, request())
            .await
            .expect("refusal");
        assert_eq!(refused.status(), "partial");
        assert_eq!(refused.reason_code, Some("malformed_response"));

        // One divergent date costs that date alone: the source's other days
        // are exact and are published.
        let mixed = br#"<Metall>
            <Record Date="04.12.2026" Code="1"><Buy>5000,00</Buy><Sell>5000,00</Sell></Record>
            <Record Date="05.12.2026" Code="1"><Buy>5002,00</Buy><Sell>5001,00</Sell></Record>
        </Metall>"#;
        let transport = FixtureTransport {
            body: mixed.to_vec(),
            status: 200,
        };
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrGold,
                from: date!(2026 - 12 - 04),
                to: date!(2026 - 12 - 05),
            },
        )
        .await
        .expect("the unambiguous date");
        assert_eq!(result.status(), "succeeded");
        assert_eq!(result.rows, 1, "only the date that names one price");
    }

    /// A metals answer is a range: it names every date it published, so its
    /// coverage runs from the requested start to the last published date — a
    /// run that covered only its own last date would leave every earlier day
    /// looking unpublished.
    #[tokio::test]
    async fn a_gold_range_run_covers_from_the_requested_start() {
        let disk = Disk::new();
        // The days are built from today, not written down: a range that ends in
        // the future is capped at today, and a literal date would become a trap.
        let today = OffsetDateTime::now_utc()
            .to_offset(crate::jobs::market_offset())
            .date();
        let start = today - time::Duration::days(3);
        let middle = today - time::Duration::days(1);
        let body = format!(
            r#"<Metall>
            <Record Date="{start}" Code="1"><Buy>5000,00</Buy><Sell>5000,00</Sell></Record>
            <Record Date="{middle}" Code="1"><Buy>5001,00</Buy><Sell>5001,00</Sell></Record>
        </Metall>"#,
            start = dotted(start),
            middle = dotted(middle),
        );
        let transport = FixtureTransport {
            body: body.into_bytes(),
            status: 200,
        };
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrGold,
                from: start,
                to: today,
            },
        )
        .await
        .expect("sync");
        assert_eq!(result.status(), "succeeded");
        assert_eq!(result.rows, 2);
        assert_eq!(
            result.covered,
            Some(Coverage {
                from: start,
                to: today,
            }),
            "the span the answer settled, not its last price date twice"
        );
        let complete = disk
            .reader()
            .fx_complete_through_at_or_before(
                "cbr",
                "fx",
                ("XAU", "RUB"),
                start,
                "9999-12-31T23:59:59Z",
            )
            .expect("boundary");
        assert_eq!(complete, Some(today));
    }

    #[tokio::test]
    async fn a_fixture_transport_publishes_market_rows_without_network() {
        let disk = Disk::new();
        let instrument = InstrumentId::new_random();
        disk.seed_instrument(instrument);
        let body = include_bytes!("../../../../tests/fixtures/market/moex-iss-history-sber.json");
        let transport = FixtureTransport {
            body: body.to_vec(),
            status: 200,
        };
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::Moex {
                    engine: "stock".to_owned(),
                    market: "shares".to_owned(),
                    board: "TQBR".to_owned(),
                    secid: "SBER".to_owned(),
                    instrument,
                },
                from: date!(2026 - 08 - 03),
                to: date!(2026 - 08 - 21),
            },
        )
        .await
        .expect("synchronisation");

        let first_observed_at: String = disk
            .reader()
            .connection()
            .query_row(
                "SELECT observed_at FROM price_observations
                 ORDER BY observed_at ASC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("time of first observation");

        let first_count: i64 = disk
            .reader()
            .connection()
            .query_row("SELECT COUNT(*) FROM price_observations", [], |row| {
                row.get(0)
            })
            .expect("number of first observations");

        let repeated = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::Moex {
                    engine: "stock".to_owned(),
                    market: "shares".to_owned(),
                    board: "TQBR".to_owned(),
                    secid: "SBER".to_owned(),
                    instrument,
                },
                from: date!(2026 - 08 - 03),
                to: date!(2026 - 08 - 21),
            },
        )
        .await
        .expect("repeat synchronisation");

        let second_observed_at: String = disk
            .reader()
            .connection()
            .query_row(
                "SELECT observed_at FROM price_observations
                 ORDER BY observed_at DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("time of repeat observation");
        let second_count: i64 = disk
            .reader()
            .connection()
            .query_row("SELECT COUNT(*) FROM price_observations", [], |row| {
                row.get(0)
            })
            .expect("number of repeat observations");
        assert!(second_observed_at > first_observed_at);
        assert_eq!(
            second_count,
            first_count + i64::try_from(repeated.rows).unwrap()
        );

        assert_eq!(repeated.status(), "succeeded");
        assert_eq!(repeated.rows, result.rows);

        assert_eq!(result.status(), "succeeded");
        assert!(result.rows > 0);
        assert_eq!(
            disk.reader()
                .complete_through(&SeriesKey {
                    source_id: "moex-iss".to_owned(),
                    dataset: "prices".to_owned(),
                    series_key: format!("{}:TQBR", instrument.inner()),
                })
                .expect("boundary"),
            Some(date!(2026 - 08 - 21))
        );
    }

    /// A source that refused through every retry.
    struct UnreachableSource;

    #[async_trait]
    impl OutboundHttp for UnreachableSource {
        async fn send(&self, _request: HttpRequest) -> Result<OutboundResponse, AppError> {
            Err(AppError::SourceUnreachable {
                origin: "cbr".to_owned(),
                detail: "failed 5 attempts".to_owned(),
                retry_after: Some(std::time::Duration::from_secs(30)),
            })
        }
    }

    /// An unreachable source reaches the caller as itself, so the route can say
    /// when to come back; the run it opened is still closed, or the next sync
    /// of the series would find its lease held.
    #[tokio::test]
    async fn an_unreachable_source_is_returned_and_its_run_is_closed() {
        let disk = Disk::new();
        let request = MarketSyncRequest {
            source: MarketSource::CbrKeyRate,
            from: date!(2026 - 02 - 01),
            to: date!(2026 - 02 - 28),
        };

        for _ in 0..2 {
            let error = sync_market(&disk.adapter, &UnreachableSource, request.clone())
                .await
                .expect_err("the source is unreachable");
            match error {
                AppError::SourceUnreachable {
                    origin,
                    retry_after,
                    ..
                } => {
                    assert_eq!(origin, "cbr");
                    assert_eq!(retry_after, Some(std::time::Duration::from_secs(30)));
                }
                other => panic!("expected an unreachable source, got {other:?}"),
            }
        }
        assert_eq!(
            disk.reader()
                .complete_through(&SeriesKey {
                    source_id: "cbr".to_owned(),
                    dataset: "key_rate".to_owned(),
                    series_key: "key_rate".to_owned(),
                })
                .expect("boundary"),
            None
        );
    }

    /// A Central Bank daily page is FX observations, published like any other
    /// page: its rows and the run's completion in one transaction.
    #[tokio::test]
    async fn a_daily_fx_response_publishes_rates_and_advances_the_boundary() {
        let disk = Disk::new();
        let transport = ScriptedTransport::new(|request: &HttpRequest| {
            (200, daily_sheet_for(requested_day(&request.url())))
        });
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDaily,
                from: date!(2026 - 08 - 26),
                to: date!(2026 - 08 - 26),
            },
        )
        .await
        .expect("synchronisation");

        assert_eq!(result.status(), "succeeded");
        assert!(result.rows > 0, "the invented page carries rates");
        assert_eq!(
            result.covered,
            Some(Coverage {
                from: date!(2026 - 08 - 26),
                to: date!(2026 - 08 - 26),
            })
        );
        let written: i64 = disk
            .reader()
            .connection()
            .query_row("SELECT COUNT(*) FROM fx_observations", [], |row| row.get(0))
            .expect("rates written");
        assert!(written > 0, "the page's rows are written, not only counted");
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            Some(date!(2026 - 08 - 26))
        );
        // The reader's question, asked the way `GET /v1/market/fx` asks it: the pair
        // the page carried, not the file's own name. This is the read that returned
        // nothing while the rates sat in the store (iaam-gteu6).
        assert_eq!(
            disk.reader()
                .fx_complete_through_at_or_before(
                    "cbr",
                    "fx",
                    ("USD", "RUB"),
                    date!(2026 - 08 - 26),
                    "2099-01-01T00:00:00Z",
                )
                .expect("pair boundary"),
            Some(date!(2026 - 08 - 26))
        );
        let pair_rows = disk
            .reader()
            .fx_between(
                "cbr",
                "fx",
                "USD",
                "RUB",
                iaam_store::market::MarketWindow {
                    from: "2026-08-26",
                    to: "2026-08-26",
                    knowledge_as_of: "2099-01-01T00:00:00Z",
                },
            )
            .expect("pair rows");
        assert_eq!(pair_rows.len(), 1, "the day's dollar rate is readable");
    }

    /// A dynamic CBR request fetches one pair, so the pair names the run: the same
    /// derivation the read uses, rather than the source's own identifier.
    #[tokio::test]
    async fn a_dynamic_fx_response_is_published_under_its_pair() {
        let disk = Disk::new();
        let transport = FixtureTransport {
            body: include_bytes!("../../../../tests/fixtures/market/cbr-xml-dynamic-usd.xml")
                .to_vec(),
            status: 200,
        };
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDynamic {
                    cbr_currency_id: "R01235".to_owned(),
                    to: iaam_core::money::CurrencyCode::Rub,
                },
                from: date!(2026 - 08 - 03),
                to: date!(2026 - 08 - 26),
            },
        )
        .await
        .expect("synchronisation");

        assert_eq!(result.status(), "succeeded");
        assert!(result.rows > 0, "the invented series carries rates");
        let pair = SeriesKey {
            source_id: "cbr".to_owned(),
            dataset: "fx".to_owned(),
            series_key: iaam_market::cbr::fx::fx_series_key(
                iaam_core::money::CurrencyCode::Usd,
                iaam_core::money::CurrencyCode::Rub,
            ),
        };
        assert_eq!(
            disk.reader().complete_through(&pair).expect("boundary"),
            Some(date!(2026 - 08 - 26)),
            "the run is named by the pair it fetched"
        );
        assert_eq!(
            disk.reader()
                .fx_complete_through_at_or_before(
                    "cbr",
                    "fx",
                    ("USD", "RUB"),
                    date!(2026 - 08 - 03),
                    "2099-01-01T00:00:00Z",
                )
                .expect("pair boundary"),
            Some(date!(2026 - 08 - 26))
        );
    }

    /// A metals range made only of days the CBR publishes no price for is
    /// settled by the file's own answer: the prices it declares in effect are
    /// the ones those days carry, and the run claims them instead of refusing.
    #[tokio::test]
    async fn a_gold_weekend_window_is_settled_by_the_file_in_effect() {
        let disk = Disk::new();
        let today = OffsetDateTime::now_utc()
            .to_offset(crate::jobs::market_offset())
            .date();
        let price_day = today - time::Duration::days(3);
        let first = FixtureTransport {
            body: format!(
                r#"<Metall><Record Date="{}" Code="1"><Buy>5000,00</Buy><Sell>5000,00</Sell></Record></Metall>"#,
                dotted(price_day)
            )
            .into_bytes(),
            status: 200,
        };
        let published = sync_market(
            &disk.adapter,
            &first,
            MarketSyncRequest {
                source: MarketSource::CbrGold,
                from: price_day,
                to: price_day,
            },
        )
        .await
        .expect("gold sync");
        assert_eq!(published.status(), "succeeded");

        // The window after it has no price of its own. The file is read with a
        // lookback, so the price in effect at its start is in the answer — and
        // that is the evidence the window rests on.
        let weekend = FixtureTransport {
            body: format!(
                r#"<Metall><Record Date="{}" Code="1"><Buy>5000,00</Buy><Sell>5000,00</Sell></Record></Metall>"#,
                dotted(price_day)
            )
            .into_bytes(),
            status: 200,
        };
        let settled = sync_market(
            &disk.adapter,
            &weekend,
            MarketSyncRequest {
                source: MarketSource::CbrGold,
                from: price_day.next_day().expect("a next day"),
                to: today,
            },
        )
        .await
        .expect("gold sync");
        assert_eq!(settled.status(), "succeeded");
        assert_eq!(
            settled.rows, 1,
            "the price in effect is the answer, and it keeps its own date"
        );
        let quiet_rows: i64 = disk
            .reader()
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM fx_observations WHERE trade_date > ?1",
                [price_day.to_string()],
                |row| row.get(0),
            )
            .expect("quiet rows");
        assert_eq!(
            quiet_rows, 0,
            "no price is published under a day the file has none for"
        );
        assert_eq!(
            settled.covered,
            Some(Coverage {
                from: price_day.next_day().expect("a next day"),
                to: today,
            }),
            "the file answered the whole requested span"
        );
        assert!(
            disk.reader()
                .cbr_carry_evidenced(
                    ("XAU", "RUB"),
                    (iaam_market::cbr::fx::XAU_RUB_SERIES, None),
                    price_day,
                    today,
                    "9999-12-31T23:59:59Z"
                )
                .expect("gold evidence"),
            "the price the file declared in effect is carried onto the days without one"
        );
    }

    /// A metals answer that holds no price at all covers nothing: the lookback
    /// is what makes a quiet window meaningful, and without a price in effect
    /// at its start the source has not answered for those days.
    #[tokio::test]
    async fn a_gold_window_without_a_price_in_effect_is_refused() {
        let disk = Disk::new();
        let today = OffsetDateTime::now_utc()
            .to_offset(crate::jobs::market_offset())
            .date();
        let empty = FixtureTransport {
            body: br#"<Metall></Metall>"#.to_vec(),
            status: 200,
        };
        let result = sync_market(
            &disk.adapter,
            &empty,
            MarketSyncRequest {
                source: MarketSource::CbrGold,
                from: today - time::Duration::days(1),
                to: today,
            },
        )
        .await
        .expect("a refusal is an answer");
        assert_eq!(result.status(), "partial", "{result:?}");
        assert_eq!(result.reason_code, Some(PARTIAL_SHEET_ABSENT));
        assert_eq!(result.covered, None, "nothing is claimed without a price");
    }

    /// History older than the queue's window arrives through a dynamic read,
    /// which writes the pair's own series. Its coverage must carry the pair onto
    /// the days it has no sheet for — otherwise every weekend in that history
    /// would lose the carried rate, which is the defect ALX-2967 fixes for the
    /// daily sheet.
    #[tokio::test]
    async fn a_dynamic_series_carries_its_own_history() {
        let disk = Disk::new();
        let xml = br#"<ValCurs>
            <Record Date="21.08.2026" Id="R01235"><Nominal>1</Nominal><Value>80,5000</Value><VunitRate>80,5000</VunitRate></Record>
            <Record Date="24.08.2026" Id="R01235"><Nominal>1</Nominal><Value>81,0000</Value><VunitRate>81,0000</VunitRate></Record>
        </ValCurs>"#;
        let transport = FixtureTransport {
            body: xml.to_vec(),
            status: 200,
        };
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDynamic {
                    cbr_currency_id: "R01235".to_owned(),
                    to: iaam_core::money::CurrencyCode::Rub,
                },
                from: date!(2026 - 08 - 21),
                to: date!(2026 - 08 - 24),
            },
        )
        .await
        .expect("synchronisation");
        assert_eq!(result.status(), "succeeded");

        let series = iaam_market::cbr::fx::fx_series_key(
            iaam_core::money::CurrencyCode::Usd,
            iaam_core::money::CurrencyCode::Rub,
        );
        assert!(
            disk.reader()
                .cbr_carry_evidenced(
                    ("USD", "RUB"),
                    (
                        iaam_market::cbr::fx::CBR_DAILY_SERIES,
                        Some(series.as_str())
                    ),
                    date!(2026 - 08 - 21),
                    date!(2026 - 08 - 23),
                    "9999-12-31T23:59:59Z"
                )
                .expect("dynamic evidence"),
            "the pair's own series covers the days it published nothing for"
        );
    }

    /// A manual range that reaches past today stops at today: the CBR answers a
    /// future date with the sheet it holds now, and that is not an answer about
    /// a day whose own sheet is written when the day comes.
    #[tokio::test]
    async fn a_range_reaching_past_today_settles_only_through_today() {
        let today = OffsetDateTime::now_utc()
            .to_offset(crate::jobs::market_offset())
            .date();
        let tomorrow = today.next_day().expect("a next day");
        let disk = Disk::new();
        let transport = ScriptedTransport::new(move |request: &HttpRequest| {
            let day = requested_day(&request.url());
            let sheet = day.min(today);
            (200, daily_sheet_for(sheet))
        });
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDaily,
                from: today,
                to: tomorrow,
            },
        )
        .await
        .expect("synchronisation");

        assert_eq!(result.status(), "succeeded");
        assert_eq!(
            result.covered.map(|coverage| coverage.to),
            Some(today),
            "the day that has not come is not claimed"
        );
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            Some(today)
        );
        let future: i64 = disk
            .reader()
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM fx_observations WHERE trade_date > ?1",
                [format!("{today}")],
                |row| row.get(0),
            )
            .expect("future rows");
        assert_eq!(future, 0, "no rate is published under a future date");
    }

    /// The CBR dynamics answer may end before the requested day, and the published rows
    /// alone must not turn the whole request into a covered period (ALX-2683).
    #[tokio::test]
    async fn a_short_cbr_answer_does_not_claim_the_requested_period() {
        let disk = Disk::new();
        let transport = FixtureTransport {
            body: include_bytes!("../../../../tests/fixtures/market/cbr-xml-dynamic-usd.xml")
                .to_vec(),
            status: 200,
        };
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDynamic {
                    cbr_currency_id: "R01235".to_owned(),
                    to: iaam_core::money::CurrencyCode::Rub,
                },
                from: date!(2026 - 08 - 03),
                to: date!(2026 - 08 - 31),
            },
        )
        .await
        .expect("synchronisation");

        assert_eq!(result.status(), "succeeded");
        assert_eq!(
            result.covered,
            Some(Coverage {
                from: date!(2026 - 08 - 03),
                to: date!(2026 - 08 - 26),
            }),
            "the run covers the days its answer published, not the requested span"
        );
        assert_eq!(
            disk.reader()
                .fx_complete_through_at_or_before(
                    "cbr",
                    "fx",
                    ("USD", "RUB"),
                    date!(2026 - 08 - 03),
                    "2099-01-01T00:00:00Z",
                )
                .expect("pair boundary"),
            Some(date!(2026 - 08 - 26)),
            "the requested 31st is not claimed"
        );
        assert_eq!(
            disk.reader()
                .fx_complete_through_at_or_before(
                    "cbr",
                    "fx",
                    ("USD", "RUB"),
                    date!(2026 - 08 - 27),
                    "2099-01-01T00:00:00Z",
                )
                .expect("absence is stated, not invented"),
            None,
            "nothing is published for the days after the answer's own end"
        );
    }

    #[tokio::test]
    async fn a_dynamic_cbr_request_cannot_publish_a_non_ruble_quote() {
        let disk = Disk::new();
        let transport = FixtureTransport {
            body: include_bytes!("../../../../tests/fixtures/market/cbr-xml-dynamic-usd.xml")
                .to_vec(),
            status: 200,
        };
        let error = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDynamic {
                    cbr_currency_id: "R01235".to_owned(),
                    to: CurrencyCode::Eur,
                },
                from: date!(2026 - 08 - 03),
                to: date!(2026 - 08 - 26),
            },
        )
        .await
        .expect_err("CBR supplies rubles per dollar");
        assert!(matches!(error, AppError::Invalid { field, .. } if field == "source.to"));
        let runs: i64 = disk
            .reader()
            .connection()
            .query_row("SELECT COUNT(*) FROM sync_runs", [], |row| row.get(0))
            .expect("runs");
        assert_eq!(runs, 0);
    }

    /// The daily sheet answers one date, so a range is asked for a sheet at a
    /// time. A business day the source refuses is not covered by a claim: the
    /// run publishes nothing and the next run asks for that day again.
    #[tokio::test]
    async fn a_missed_business_day_is_fetched_by_the_next_run() {
        let disk = Disk::new();
        let failing = std::sync::Arc::new(Mutex::new(true));
        let flag = failing.clone();
        let transport = ScriptedTransport::new(move |request: &HttpRequest| {
            let day = requested_day(&request.url());
            if day == date!(2026 - 08 - 21) && *flag.lock().expect("flag") {
                return (500, Vec::new());
            }
            (200, daily_sheet_for(day))
        });
        let request = || MarketSyncRequest {
            source: MarketSource::CbrDaily,
            from: date!(2026 - 08 - 20),
            to: date!(2026 - 08 - 24),
        };

        let failed = sync_market(&disk.adapter, &transport, request())
            .await
            .expect("a partial read is an answer");
        assert_eq!(failed.status(), "partial");
        assert_eq!(failed.reason_code, Some("source_http_status"));
        assert!(failed.covered.is_none());
        assert_eq!(failed.rows, 0);
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            None,
            "a range with a missing sheet is not claimed as covered"
        );
        // Thursday is answered and Friday stops the read: nothing after a gap
        // is published, so the covered range stays contiguous.
        assert_eq!(transport.asked().len(), 2);

        *failing.lock().expect("flag") = false;
        let second = sync_market(&disk.adapter, &transport, request())
            .await
            .expect("synchronisation");
        assert_eq!(second.status(), "succeeded");
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            Some(date!(2026 - 08 - 24))
        );
        let asked: Vec<Date> = transport
            .asked()
            .iter()
            .skip(2)
            .map(|url| requested_day(url))
            .collect();
        assert_eq!(
            asked,
            vec![
                date!(2026 - 08 - 20),
                date!(2026 - 08 - 21),
                date!(2026 - 08 - 22),
                date!(2026 - 08 - 23),
                date!(2026 - 08 - 24)
            ],
            "the missed Friday is fetched again, and the range continues from it"
        );
    }

    /// The CBR answers a date it holds no sheet for with the sheet it holds in
    /// effect, never with a refusal. That answer settles the day — the source
    /// was asked which rates are in effect on it — while publishing the earlier
    /// rates only under their own date. The day is not skipped by the queue: a
    /// run that published no row of its own does not advance it, so the day is
    /// asked again and its own sheet replaces the carried rate as soon as the
    /// source writes one.
    #[tokio::test]
    async fn a_sheet_of_another_date_settles_the_day_without_republishing_it() {
        let disk = Disk::new();
        // Thursday answers Wednesday's sheet: the CBR has not published
        // Thursday's own sheet when the run asks for it.
        let transport = ScriptedTransport::new(|request: &HttpRequest| {
            let day = requested_day(&request.url());
            let sheet = if day == date!(2026 - 08 - 27) {
                date!(2026 - 08 - 26)
            } else {
                day
            };
            (200, daily_sheet_for(sheet))
        });

        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDaily,
                from: date!(2026 - 08 - 26),
                to: date!(2026 - 08 - 27),
            },
        )
        .await
        .expect("an answer");

        assert_eq!(result.status(), "succeeded");
        assert!(
            result.rows > 0,
            "Wednesday's sheet is published under its own date"
        );
        assert_eq!(
            result.own_through,
            Some(date!(2026 - 08 - 26)),
            "only Wednesday's own sheet was published, so the queue asks Thursday again"
        );
        assert_eq!(
            result.covered.map(|coverage| (coverage.from, coverage.to)),
            Some((date!(2026 - 08 - 26), date!(2026 - 08 - 27))),
            "the source answered both days"
        );
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            Some(date!(2026 - 08 - 27))
        );
        let days: Vec<String> = {
            let reader = disk.reader();
            let mut statement = reader
                .connection()
                .prepare("SELECT DISTINCT trade_date FROM fx_observations ORDER BY trade_date")
                .expect("query");
            statement
                .query_map([], |row| row.get(0))
                .expect("rows")
                .collect::<Result<Vec<String>, _>>()
                .expect("dates")
        };
        assert_eq!(
            days,
            vec!["2026-08-26".to_owned()],
            "the earlier sheet is not published under the later date"
        );
        let asked: Vec<Date> = transport
            .asked()
            .iter()
            .map(|url| requested_day(url))
            .collect();
        assert_eq!(
            asked,
            vec![date!(2026 - 08 - 26), date!(2026 - 08 - 27)],
            "the day is asked for, not assumed"
        );
    }

    /// A day without a sheet of its own is a non-trading day only once the
    /// source has published a later sheet: the archive then holds every sheet up
    /// to that later date and will not fill the day in afterwards.
    #[tokio::test]
    async fn a_later_sheet_settles_a_holiday_without_publishing_its_rates() {
        let disk = Disk::new();
        // Friday is a business day, Monday a public holiday answering Friday's
        // sheet, Tuesday a business day.
        let transport = ScriptedTransport::new(|request: &HttpRequest| {
            let day = requested_day(&request.url());
            let sheet = if day == date!(2026 - 02 - 23) {
                date!(2026 - 02 - 20)
            } else {
                day
            };
            (200, daily_sheet_for(sheet))
        });

        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDaily,
                from: date!(2026 - 02 - 20),
                to: date!(2026 - 02 - 24),
            },
        )
        .await
        .expect("synchronisation");

        assert_eq!(result.status(), "succeeded");
        assert!(result.rows > 0);
        assert_eq!(
            result.covered,
            Some(Coverage {
                from: date!(2026 - 02 - 20),
                to: date!(2026 - 02 - 24),
            }),
            "the later sheet settles the holiday"
        );
        let reader = disk.reader();
        let mut statement = reader
            .connection()
            .prepare("SELECT DISTINCT trade_date FROM fx_observations ORDER BY trade_date")
            .expect("statement");
        let days: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .expect("rows")
            .map(|row| row.expect("trade date"))
            .collect();
        assert_eq!(
            days,
            vec![
                "2026-02-20".to_owned(),
                "2026-02-21".to_owned(),
                "2026-02-22".to_owned(),
                "2026-02-24".to_owned()
            ],
            "the holiday's answer carries no rates of its own day"
        );
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            Some(date!(2026 - 02 - 24))
        );
    }

    /// A holiday at the end of the range is settled by the answer that speaks
    /// for it: the source answered the day with the sheet it holds in effect,
    /// so the run covers the day and lets the rate be carried onto it. A `404`
    /// still leaves the day open — see `a_not_found_is_not_a_holiday_of_its_own`.
    #[tokio::test]
    async fn a_holiday_at_the_end_of_the_range_is_settled_by_the_sources_answer() {
        let disk = Disk::new();
        let missing = std::sync::Arc::new(Mutex::new(true));
        let flag = missing.clone();
        let transport = ScriptedTransport::new(move |request: &HttpRequest| {
            let day = requested_day(&request.url());
            let sheet = if day == date!(2026 - 02 - 23) && *flag.lock().expect("flag") {
                date!(2026 - 02 - 20)
            } else {
                day
            };
            (200, daily_sheet_for(sheet))
        });
        let request = |to: Date| MarketSyncRequest {
            source: MarketSource::CbrDaily,
            from: date!(2026 - 02 - 20),
            to,
        };

        let first = sync_market(&disk.adapter, &transport, request(date!(2026 - 02 - 23)))
            .await
            .expect("a holiday is an answer");
        assert_eq!(first.status(), "succeeded");
        assert!(
            first.rows > 0,
            "the sheets of the days that have their own are published"
        );
        assert_eq!(
            first.covered.map(|coverage| (coverage.from, coverage.to)),
            Some((date!(2026 - 02 - 20), date!(2026 - 02 - 23))),
            "the answered range is the covered one"
        );
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            Some(date!(2026 - 02 - 23)),
            "the day the source answered is settled"
        );

        *missing.lock().expect("flag") = false;
        let second = sync_market(&disk.adapter, &transport, request(date!(2026 - 02 - 24)))
            .await
            .expect("synchronisation");
        assert_eq!(second.status(), "succeeded");
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            Some(date!(2026 - 02 - 24)),
            "the working day that follows is published and moves the boundary on"
        );
    }

    /// The live file never answered a holiday with `404` (`ALX-2619`), so a
    /// `404` is not read as one: it says the date has no sheet, and only a later
    /// sheet makes that a covered non-trading day.
    #[tokio::test]
    async fn a_not_found_is_not_a_holiday_of_its_own() {
        let disk = Disk::new();
        let missing = std::sync::Arc::new(Mutex::new(true));
        let flag = missing.clone();
        let transport = ScriptedTransport::new(move |request: &HttpRequest| {
            let day = requested_day(&request.url());
            if day == date!(2026 - 08 - 21) && *flag.lock().expect("flag") {
                return (404, Vec::new());
            }
            (200, daily_sheet_for(day))
        });
        let request = |to: Date| MarketSyncRequest {
            source: MarketSource::CbrDaily,
            from: date!(2026 - 08 - 20),
            to,
        };

        let first = sync_market(&disk.adapter, &transport, request(date!(2026 - 08 - 21)))
            .await
            .expect("a partial read is an answer");
        assert_eq!(first.status(), "partial");
        assert_eq!(first.reason_code, Some("source_sheet_absent"));
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            None,
            "a refusal of the day itself covers nothing"
        );

        *missing.lock().expect("flag") = false;
        let second = sync_market(&disk.adapter, &transport, request(date!(2026 - 08 - 24)))
            .await
            .expect("synchronisation");
        assert_eq!(second.status(), "succeeded");
        assert_eq!(
            disk.reader()
                .complete_through(&cbr_daily_series())
                .expect("boundary"),
            Some(date!(2026 - 08 - 24)),
            "the next published sheet settles the day that answered nothing"
        );
    }

    /// Weekend sheets are requested and retained by their effective date.
    #[tokio::test]
    async fn a_weekend_tail_requests_each_effective_date() {
        let disk = Disk::new();
        let transport = ScriptedTransport::new(|request: &HttpRequest| {
            (200, daily_sheet_for(requested_day(&request.url())))
        });
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrDaily,
                from: date!(2026 - 08 - 24),
                to: date!(2026 - 08 - 30),
            },
        )
        .await
        .expect("synchronisation");

        assert_eq!(result.status(), "succeeded");
        assert_eq!(
            result.covered,
            Some(Coverage {
                from: date!(2026 - 08 - 24),
                to: date!(2026 - 08 - 30),
            })
        );
        assert_eq!(transport.asked().len(), 7, "one request per calendar day");
    }

    /// The first page of a long history is a full page: taking it for the
    /// whole range records a gap nothing later can tell from a day the
    /// security did not trade.
    #[tokio::test]
    async fn a_short_page_publishes_nothing_and_claims_nothing() {
        let disk = Disk::new();
        let instrument = InstrumentId::new_random();
        disk.seed_instrument(instrument);
        let pages = Mutex::new(vec![
            (200, history_page(0, 240, 100)),
            (200, history_page(100, 240, 20)),
        ]);
        let transport = ScriptedTransport::new(move |_: &HttpRequest| {
            let mut pages = pages.lock().expect("pages");
            if pages.len() > 1 {
                pages.remove(0)
            } else {
                pages[0].clone()
            }
        });
        let source = MarketSource::Moex {
            instrument,
            engine: "stock".to_owned(),
            market: "shares".to_owned(),
            board: "TQBR".to_owned(),
            secid: "SBER".to_owned(),
        };
        let series = series_for(&source);

        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source,
                from: date!(2026 - 01 - 01),
                to: date!(2026 - 12 - 31),
            },
        )
        .await
        .expect("a partial read is an answer");

        assert_eq!(result.status(), "partial");
        assert_eq!(result.reason_code, Some("malformed_response"));
        assert_eq!(result.rows, 0, "nothing of the abandoned read is published");
        assert!(result.covered.is_none());
        let asked = transport.asked();
        assert_eq!(asked.len(), 2, "the second page is asked for: {asked:?}");
        assert!(asked[1].contains("start=100"), "{asked:?}");
        assert_eq!(
            disk.reader().complete_through(&series).expect("boundary"),
            None,
            "a short read does not move the completeness boundary"
        );
    }

    /// A history long enough to need two pages is published whole, and the
    /// boundary it claims is the range the source really answered.
    #[tokio::test]
    async fn both_pages_of_a_long_history_are_published_together() {
        let disk = Disk::new();
        let instrument = InstrumentId::new_random();
        disk.seed_instrument(instrument);
        let pages = Mutex::new(vec![
            (200, history_page(0, 102, 100)),
            (200, history_page(100, 102, 2)),
        ]);
        let transport = ScriptedTransport::new(move |_: &HttpRequest| {
            let mut pages = pages.lock().expect("pages");
            if pages.len() > 1 {
                pages.remove(0)
            } else {
                pages[0].clone()
            }
        });
        let source = MarketSource::Moex {
            instrument,
            engine: "stock".to_owned(),
            market: "shares".to_owned(),
            board: "TQBR".to_owned(),
            secid: "SBER".to_owned(),
        };
        let series = series_for(&source);

        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source,
                from: date!(2026 - 01 - 01),
                to: date!(2026 - 12 - 31),
            },
        )
        .await
        .expect("synchronisation");

        assert_eq!(result.status(), "succeeded");
        assert_eq!(result.rows, 102, "every row of both pages is published");
        assert_eq!(
            disk.reader().complete_through(&series).expect("boundary"),
            Some(date!(2026 - 12 - 31))
        );
        let asked = transport.asked();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[1].contains("start=100"), "{asked:?}");
    }

    /// The key rate travels its own dataset, and the run's coverage is what the
    /// boundary speaks for.
    #[tokio::test]
    async fn a_key_rate_response_publishes_the_rate_and_advances_the_boundary() {
        let disk = Disk::new();
        let transport = FixtureTransport {
            body: include_bytes!("../../../../tests/fixtures/market/cbr-keyrate-soap.xml").to_vec(),
            status: 200,
        };
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrKeyRate,
                from: date!(2026 - 04 - 01),
                to: date!(2026 - 04 - 30),
            },
        )
        .await
        .expect("synchronisation");

        assert_eq!(result.status(), "succeeded");
        assert!(result.rows > 0, "the invented response carries rates");
        let written: i64 = disk
            .reader()
            .connection()
            .query_row("SELECT COUNT(*) FROM key_rate_observations", [], |row| {
                row.get(0)
            })
            .expect("rates written");
        assert!(
            written > 0,
            "the response's rows are written, not only counted"
        );
        assert_eq!(
            disk.reader()
                .complete_through(&SeriesKey {
                    source_id: "cbr".to_owned(),
                    dataset: "key_rate".to_owned(),
                    series_key: "key_rate".to_owned(),
                })
                .expect("boundary"),
            Some(date!(2026 - 04 - 30))
        );
    }

    /// A page the source answered but this build cannot read is a partial run:
    /// the reason is recorded, nothing is published and the boundary stays put,
    /// so the next attempt fetches the same interval again.
    #[tokio::test]
    async fn an_unreadable_response_is_partial_and_records_why() {
        let disk = Disk::new();
        let transport = FixtureTransport {
            body: b"<KeyRate><KR><DT>not-a-moment</DT><Rate>14.50</Rate></KR></KeyRate>".to_vec(),
            status: 200,
        };
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrKeyRate,
                from: date!(2026 - 04 - 01),
                to: date!(2026 - 04 - 30),
            },
        )
        .await
        .expect("a partial run is an answer, not a failure");

        assert_eq!(result.status(), "partial");
        assert_eq!(result.rows, 0);
        assert!(result.covered.is_none(), "a partial run covers nothing");
        let (status, errors) = latest_run(&disk);
        assert_eq!(status, "partial");
        assert!(
            errors.contains("could not be parsed"),
            "the recorded reason names the unreadable page: {errors}"
        );
        assert_eq!(
            disk.reader()
                .complete_through(&SeriesKey {
                    source_id: "cbr".to_owned(),
                    dataset: "key_rate".to_owned(),
                    series_key: "key_rate".to_owned(),
                })
                .expect("boundary"),
            None
        );
    }

    /// A transport failure that is neither the source being down nor the source
    /// refusing is still a partial run: the failure is the caller's to read
    /// from the result, and the lease is released either way.
    #[tokio::test]
    async fn a_transport_failure_that_is_not_the_sources_answer_is_partial() {
        let disk = Disk::new();
        let transport = FailingTransport;
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrKeyRate,
                from: date!(2026 - 04 - 01),
                to: date!(2026 - 04 - 30),
            },
        )
        .await
        .expect("a partial run is an answer, not a failure");

        assert_eq!(result.status(), "partial");
        assert!(result.covered.is_none());
        let (status, errors) = latest_run(&disk);
        assert_eq!(status, "partial");
        assert!(
            errors.contains("market gateway is not configured"),
            "the recorded reason is the failure: {errors}"
        );
    }

    /// A publication the store refuses rolls its own transaction back, and the
    /// run is then closed in a second one: the error reaches the caller, the
    /// series' lease does not stay held, and a corrected retry publishes.
    #[tokio::test]
    async fn a_refused_publication_closes_the_run_and_the_lease_is_free_again() {
        let disk = Disk::new();
        // The low-level entry point rechecks the catalogue in the publication
        // transaction, even if the identity disappeared during the read.
        let instrument = InstrumentId::new_random();
        let transport = FixtureTransport {
            body: include_bytes!("../../../../tests/fixtures/market/moex-iss-history-sber.json")
                .to_vec(),
            status: 200,
        };
        let request = MarketSyncRequest {
            source: MarketSource::Moex {
                engine: "stock".to_owned(),
                market: "shares".to_owned(),
                board: "TQBR".to_owned(),
                secid: "SBER".to_owned(),
                instrument,
            },
            from: date!(2026 - 08 - 03),
            to: date!(2026 - 08 - 21),
        };
        let error = sync_market(&disk.adapter, &transport, request.clone())
            .await
            .expect_err("the store refuses a price naming an unknown instrument");
        assert!(
            matches!(
                &error,
                AppError::NotFound {
                    what: "instrument",
                    ..
                }
            ),
            "the missing instrument is identified: {error:?}"
        );

        let (status, errors) = latest_run(&disk);
        assert_eq!(status, "failed", "the run is closed as failed");
        assert!(
            errors.contains("not found: instrument"),
            "the run records why it failed: {errors}"
        );
        let prices: i64 = disk
            .reader()
            .connection()
            .query_row("SELECT COUNT(*) FROM price_observations", [], |row| {
                row.get(0)
            })
            .expect("no published prices");
        assert_eq!(prices, 0, "the refused publication wrote nothing");

        disk.seed_instrument(instrument);
        let retried = sync_market(&disk.adapter, &transport, request)
            .await
            .expect("the released lease lets the corrected attempt run");
        assert_eq!(retried.status(), "succeeded");
        assert!(retried.rows > 0);
    }

    /// A transport that fails with an error of its own, not the source's.
    struct FailingTransport;

    #[async_trait]
    impl OutboundHttp for FailingTransport {
        async fn send(&self, _request: HttpRequest) -> Result<OutboundResponse, AppError> {
            Err(AppError::NotConfigured {
                what: "market gateway",
            })
        }
    }

    /// The latest run's status and recorded reasons, as a reader sees them.
    fn latest_run(disk: &Disk) -> (String, String) {
        disk.reader()
            .connection()
            .query_row(
                "SELECT status, page_errors FROM sync_runs
                 ORDER BY started_at DESC, rowid DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the run")
    }

    #[tokio::test]
    async fn a_source_failure_is_partial_and_keeps_the_previous_boundary() {
        let disk = Disk::new();
        let transport = FixtureTransport {
            body: Vec::new(),
            status: 503,
        };
        let result = sync_market(
            &disk.adapter,
            &transport,
            MarketSyncRequest {
                source: MarketSource::CbrKeyRate,
                from: date!(2026 - 02 - 01),
                to: date!(2026 - 02 - 28),
            },
        )
        .await
        .expect("partial run");

        assert_eq!(result.status(), "partial");
        assert!(result.covered.is_none());
        assert_eq!(
            disk.reader()
                .complete_through(&SeriesKey {
                    source_id: "cbr".to_owned(),
                    dataset: "key_rate".to_owned(),
                    series_key: "key_rate".to_owned(),
                })
                .expect("boundary"),
            None
        );
    }

    #[test]
    fn resolve_trade_accrued_conflict_looks_up_only_for_none_to_zero_match() {
        use iaam_core::instrument::InstrumentKind;
        use iaam_core::money::{CurrencyCode, Money, PostedMinor};
        use iaam_ingest::dedup::DedupKey;
        use iaam_ingest::operation::{OperationDates, OperationKind, SubmittedOperation};

        let owner = OwnerId::new_random();
        let account = AccountId::new_random();
        let source = SourceId::new_random();
        let bond = InstrumentId::new_random();
        let share = InstrumentId::new_random();
        let day = date!(2026 - 03 - 15);
        let norm = NormalizationContext {
            owner,
            source,
            parser_version: ParserVersion("finam-api/1".to_owned()),
        };

        let trade = |instrument: InstrumentId, id: &str, accrued_interest_minor: Option<i64>| {
            normalize(
                &SubmittedOperation {
                    account,
                    kind: OperationKind::Buy {
                        instrument,
                        custody: None,
                        quantity: iaam_core::numeric::decimal::Dec::new(
                            rust_decimal::Decimal::from(1),
                        ),
                        gross_minor: 100_000,
                        fee_minor: None,
                        basis_fee: None,
                        accrued_interest_minor,
                        currency: CurrencyCode::Rub,
                    },
                    dates: OperationDates {
                        trade: Some(day),
                        ..Default::default()
                    },
                    source_time: None,
                    idempotency_key: Some(id.to_owned()),
                    source_operation_id: Some(id.to_owned()),
                    source_position_id: None,
                    source_category: None,
                    owner_category: None,
                    source_code: None,
                    source_kind: Some("BUY".to_owned()),
                    description: None,
                    counterparty: None,
                },
                &norm,
            )
            .expect("normalize trade")
            .event
        };
        let deposit = normalize(
            &SubmittedOperation {
                account,
                kind: OperationKind::Deposit {
                    amount_minor: 10_000,
                    currency: CurrencyCode::Rub,
                },
                dates: OperationDates {
                    cash_posted: Some(day),
                    ..Default::default()
                },
                source_time: None,
                idempotency_key: Some("dep-1".to_owned()),
                source_operation_id: Some("dep-1".to_owned()),
                source_position_id: None,
                source_category: None,
                owner_category: None,
                source_code: None,
                source_kind: Some("DEPOSIT".to_owned()),
                description: None,
                counterparty: None,
            },
            &norm,
        )
        .expect("normalize deposit")
        .event;

        let bond_none = trade(bond, "b-none", None);
        let bond_zero_existing = trade(bond, "b-zero", Some(0));
        let bond_zero_incoming = trade(bond, "b-none", Some(0));
        let share_none = trade(share, "s-none", None);
        let share_zero_incoming = trade(share, "s-none", Some(0));
        let seen = known_records(&[
            bond_none.clone(),
            bond_zero_existing.clone(),
            share_none.clone(),
            deposit.clone(),
        ]);

        let dup = |existing: EventId, id: &str| DedupDecision::Duplicate {
            key: DedupKey::SourceOperationId(id.to_owned()),
            existing,
        };

        let mut lookups = 0usize;
        let (decision, rule) = resolve_trade_accrued_conflict_with(
            &deposit,
            &seen,
            dup(deposit.id, "dep-1"),
            dedup::DedupRule::KeyMatchRecordedFact,
            |_| {
                lookups += 1;
                Ok(Some(InstrumentKind::Bond))
            },
        )
        .expect("deposit");
        assert_eq!(lookups, 0);
        assert!(matches!(decision, DedupDecision::Duplicate { .. }));
        assert_eq!(rule, dedup::DedupRule::KeyMatchRecordedFact);

        let (decision, rule) = resolve_trade_accrued_conflict_with(
            &bond_zero_incoming,
            &seen,
            dup(bond_zero_existing.id, "b-zero"),
            dedup::DedupRule::KeyMatchRecordedFact,
            |_| {
                lookups += 1;
                Ok(Some(InstrumentKind::Bond))
            },
        )
        .expect("some zero to some zero");
        assert_eq!(lookups, 0);
        assert!(matches!(decision, DedupDecision::Duplicate { .. }));
        assert_eq!(rule, dedup::DedupRule::KeyMatchRecordedFact);

        let (decision, rule) = resolve_trade_accrued_conflict_with(
            &bond_zero_incoming,
            &seen,
            dup(bond_none.id, "b-none"),
            dedup::DedupRule::KeyMatchRecordedFact,
            |id| {
                lookups += 1;
                assert_eq!(id, bond);
                Ok(Some(InstrumentKind::Bond))
            },
        )
        .expect("bond none to zero");
        assert_eq!(lookups, 1);
        assert_eq!(
            decision,
            DedupDecision::Conflict {
                key: DedupKey::SourceOperationId("b-none".to_owned()),
                existing: bond_none.id,
            }
        );
        assert_eq!(rule, dedup::DedupRule::SameIdentityChangedContent);

        let (decision, rule) = resolve_trade_accrued_conflict_with(
            &share_zero_incoming,
            &seen,
            dup(share_none.id, "s-none"),
            dedup::DedupRule::KeyMatchRecordedFact,
            |id| {
                lookups += 1;
                assert_eq!(id, share);
                Ok(Some(InstrumentKind::Share))
            },
        )
        .expect("share none to zero");
        assert_eq!(lookups, 2);
        assert!(matches!(decision, DedupDecision::Duplicate { .. }));
        assert_eq!(rule, dedup::DedupRule::KeyMatchRecordedFact);

        // Non-zero accrued interest never triggers a lookup.
        let mut nonzero = bond_zero_incoming;
        if let iaam_core::event::kind::EventKind::Trade {
            accrued_interest, ..
        } = &mut nonzero.kind
        {
            *accrued_interest = Some(Money::new(PostedMinor::new(500), CurrencyCode::Rub));
        }
        let (decision, _) = resolve_trade_accrued_conflict_with(
            &nonzero,
            &seen,
            dup(bond_none.id, "b-none"),
            dedup::DedupRule::KeyMatchRecordedFact,
            |_| {
                lookups += 1;
                Ok(Some(InstrumentKind::Bond))
            },
        )
        .expect("nonzero accrued");
        assert_eq!(lookups, 2);
        assert!(matches!(decision, DedupDecision::Duplicate { .. }));
    }
}
