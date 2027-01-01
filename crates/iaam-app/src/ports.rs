//! Object-safe ports. The only place where they exist (§3.2).

use async_trait::async_trait;
pub use iaam_broker::BrokerAccountDescription;
use iaam_core::batch::ControlSection;
use iaam_core::category::{CategoryMatcher, CategorySplitLine};
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::event::provenance::{ParserVersion, RawHash};
use iaam_core::event::{Event, Relation};
use iaam_core::ids::{
    AccountId, CategoryGroupId, CategoryId, CategoryRuleId, ClassificationRuleId, CustodyId,
    EventId, ImportId, ImportQuestionId, ImportSessionId, InstrumentId, OwnerId, PrincipalId,
    SourceId,
};
use iaam_core::instrument::InstrumentKind;
use iaam_core::money::CurrencyCode;
use iaam_core::operation::OperationKey;
use iaam_core::projection::Snapshot;
use iaam_core::reconciliation::Dimension;
use iaam_core::reconciliation::claim::ControlClaim;
use iaam_core::reconciliation::claim::{AssertionPeriod, BalancePoint};
use iaam_core::reconciliation::evidence::SourceChannel;
use iaam_core::retirement::{AccountRetirement, RetirementRevision};
use iaam_core::rules::LotRuleVersion;
use iaam_http::{HttpRequest, RequestAllowance};
use iaam_ingest::SubmittedOperation;
use iaam_ingest::classification::{Classification, RuleMatcher};
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::profile::UnresolvedAccountName;
pub use iaam_store::documents::{BrokerCode, DocumentStored};
// Not retyped on this side, unlike [`Recorded`] beside it, and for the reason
// [`Store::list_import_control_figures`] gives for carrying a core type: a view
// exists where the store's shape and the port's differ, and here nothing does.
// The store mints `recorded_at` from its own clock, so a port copy of the pair
// would be the same two fields written twice — and the retyping is where the
// two could come to disagree about which moment the stamp names.
pub use iaam_store::journal::{BrokerJournalKeys, RecordedEvent, Removal};
// The grouping label deliberately does not live in `iaam-core`: the core is
// where rules live, and nothing may branch on it.
pub use iaam_core::report::balances::NegativeBalanceExpectation;
pub use iaam_store::broker_snapshot::{
    BlockedArrivalOutcome, BrokerBlockedArrivalRecord, BrokerPortfolioPositionRecord,
    BrokerPortfolioSnapshot, BrokerPortfolioSnapshotRecord, SnapshotAsOf,
};
/// The market publication a [`StoreTx`] performs, in the store's own
/// vocabulary: a run's handle, the page rows and the outcome the run ends in.
/// Retyped nowhere, for the reason [`RecordedEvent`] gives above.
pub use iaam_store::market::{
    AccruedInterestRow, Coverage, FxRow, KeyRateRow, PriceRow, RunHandle, RunOutcome, SeriesKey,
};
pub use iaam_store::reference::CashAssetClass;
pub use iaam_store::reference::{BrokerSyncTarget, BrokerSyncTargets};
/// The schedule and issue-term rows a market publication writes beside its
/// prices, and the outcome of writing them. Store vocabulary, as the market
/// rows above.
pub use iaam_store::schedule::{
    CouponPeriodRow, IssueTermsRow, OfferWindowRow, PrincipalRepaymentRow, ScheduleCompletenessRow,
    ScheduleSnapshotRow, SnapshotOutcome, StoredSnapshot,
};
pub use iaam_store::sync_refusals::{SyncRefusalFilter, SyncRefusalRecord};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use time::{Date, OffsetDateTime};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::error::AppError;

/// Result of writing an event. The type belongs to the port, not the store:
/// otherwise the transport would learn about SQLite through the return value.
///
/// Serializable because a commit's answer is kept with the session it closed and
/// given back to a repeat of the same request (ADR 0042 point 4): the answer
/// names the events it wrote, and a retry must name the same ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Recorded {
    Inserted { id: iaam_core::ids::EventId },
    Duplicate { existing: iaam_core::ids::EventId },
}

/// What transactional work returns, type-erased because [`Store`] is
/// object-safe: `AppServices` holds `Arc<dyn Store>` (ADR 0042 point 1).
pub type TxResult = Box<dyn std::any::Any + Send>;

/// One request's reads-for-validation and writes, run inside one store
/// transaction by [`Store::transact`].
///
/// Boxed and `'static` because the work crosses to the store's blocking
/// thread, and `Send` for the same reason. The work is synchronous on purpose:
/// an `await` inside it is impossible, so no network call can hold the write
/// lock. It does not stop a blocking call, so a closure is still read for one.
pub type TransactionalWork =
    Box<dyn FnOnce(&mut dyn StoreTx) -> Result<TxResult, AppError> + Send + 'static>;

/// The store as seen inside the caller's transaction.
///
/// One method per operation that must take part in [`Store::transact`].
/// Adding a document, category, import-session or account operation is one
/// more method here and one more implementation in the adapter, not another
/// transaction mechanism (ADR 0042 point 2). Every method is synchronous and
/// runs on the store's blocking thread.
pub trait StoreTx {
    /// Append a batch in order inside the caller's transaction.
    ///
    /// The same outcomes, order within the day and assigned sequences as
    /// [`Store::append_events`]; only the transaction boundary differs.
    fn append_events_in_order(
        &mut self,
        events: Vec<Event>,
        identity_scope: IdentityScope,
    ) -> Result<Vec<Recorded>, AppError>;

    /// Keep the raw source document inside the caller's transaction, or return
    /// the identifier already kept for `(owner, document_hash)`.
    ///
    /// Runs inside [`Store::transact`] so the document row, its parsed rows,
    /// its control assertions and its replay receipt commit or roll back
    /// together (ADR 0042 points 1 and 4).
    fn keep_document(&mut self, document: DocumentToKeep) -> Result<DocumentStored, AppError>;

    /// Create an account inside the caller's transaction, upserting by external
    /// identity (decision 0004).
    ///
    /// Runs inside [`Store::transact`] so the account, its `decision_history`
    /// entry and any `Idempotency-Key` receipt commit or roll back together.
    fn create_account(
        &mut self,
        owner: OwnerId,
        account: AccountDetailView,
    ) -> Result<AccountCreated, AppError>;

    /// Append one reversible-decision audit entry inside the caller's
    /// transaction.
    fn record_decision(&mut self, entry: DecisionEntry) -> Result<(), AppError>;

    /// Every retracted account of `owner`, read inside the caller's
    /// transaction.
    fn list_account_retractions(&mut self, owner: OwnerId) -> Result<Vec<AccountId>, AppError>;

    /// Read a stored HTTP retry receipt for `(owner, route, key)` inside the
    /// caller's transaction.
    fn request_receipt(
        &mut self,
        owner: OwnerId,
        route: &str,
        key: &str,
    ) -> Result<Option<RequestReceipt>, AppError>;

    /// Record an HTTP retry receipt inside the caller's transaction.
    fn record_request_receipt(
        &mut self,
        owner: OwnerId,
        route: &str,
        key: &str,
        receipt: &RequestReceipt,
    ) -> Result<(), AppError>;

    /// The owner's journal through `through`, read inside the caller's
    /// transaction and therefore seeing what the same work already wrote.
    fn load_events_through(
        &mut self,
        owner: OwnerId,
        through: Date,
    ) -> Result<Vec<Event>, AppError>;

    /// One event of `owner` by identifier, read inside the caller's
    /// transaction — what a duplicate candidate is compared with to tell a
    /// retry of the same command from another command holding its key.
    fn event(
        &mut self,
        owner: OwnerId,
        id: iaam_core::ids::EventId,
    ) -> Result<Option<Event>, AppError>;

    /// Database-local `recorded_at` RFC 3339 stamps for the named events of
    /// `owner`, read on the same transaction without hydrating event bodies.
    fn event_recorded_at(
        &mut self,
        owner: OwnerId,
        events: &[iaam_core::ids::EventId],
    ) -> Result<std::collections::BTreeMap<iaam_core::ids::EventId, String>, AppError>;

    /// A superset for both accounting dates and exchange quantity dates,
    /// including correction chains.
    fn load_events(&mut self, owner: OwnerId) -> Result<Vec<Event>, AppError>;

    /// A single sourced catalogue read for all candidate SECIDs and ISINs.
    fn list_sourced_aliases(&mut self) -> Result<Vec<AliasUpsert>, AppError>;

    fn record_alias(&mut self, alias: AliasUpsert) -> Result<(), AppError>;

    /// Stable broker identities dated after the journal read in this transaction.
    /// Order prefixes also find unseen fills within the given source and account.
    /// Each pair ends at the literal separator in the source and canonical keys.
    fn load_events_by_broker_keys_after(
        &mut self,
        owner: OwnerId,
        channel: (SourceId, Option<AccountId>),
        after: Date,
        keys: BrokerJournalKeys<'_>,
    ) -> Result<Vec<Event>, AppError>;

    /// How the owner's corrections left one recorded fact, inside the caller's
    /// transaction.
    ///
    /// `None` while the fact still stands. This is what a duplicate is judged
    /// against: a key held by a fact that was withdrawn or superseded is
    /// something the caller may replace, and one held by a standing fact is an
    /// ordinary duplicate. Answered by the relations that name the fact rather
    /// than by the journal, because the caller asks it once per duplicate row.
    fn removal_of(
        &mut self,
        owner: OwnerId,
        event: iaam_core::ids::EventId,
    ) -> Result<Option<Removal>, AppError>;

    /// The catalogue's own row for one instrument, or `None` while the
    /// catalogue holds none.
    ///
    /// A read of the same connection the transaction runs on: the sync's
    /// mapping asks the catalogue whether a blocked instrument is one, and
    /// answers from inside the transaction rather than from a copy taken
    /// before it.
    fn instrument(&mut self, id: InstrumentId) -> Result<Option<InstrumentView>, AppError>;

    /// The broker handles that block one instrument in the catalogue.
    fn blocked_instrument_handles(&mut self, id: InstrumentId) -> Result<Vec<String>, AppError>;

    /// Every alias the catalogue holds, for the one diagnostic that names an
    /// instrument's ISIN beside a refusal.
    fn list_aliases(&mut self) -> Result<Vec<AliasView>, AppError>;

    /// The owner's custody places, read inside the caller's transaction so a
    /// report parsed against a directory snapshot can recheck it before write
    /// (ADR 0042 point 2).
    fn list_custody_places(&mut self, owner: OwnerId) -> Result<Vec<CustodyView>, AppError>;

    /// Bind one of the owner's accounts to the broker's own account number
    /// for it, inside the caller's transaction.
    ///
    /// The same upsert as [`Store::record_broker_account_binding`], except
    /// that a broker sync writes the binding with the facts that confirmed it,
    /// so a kill leaves neither (ADR 0042 point 1).
    fn record_broker_account_binding(
        &mut self,
        owner: OwnerId,
        account: AccountId,
        broker: &BrokerCode,
        broker_account: String,
    ) -> Result<(), AppError>;

    /// The broker's own account number one of the owner's accounts is bound to,
    /// read inside the caller's transaction.
    ///
    /// A sync rechecks the binding here before it writes: a binding another
    /// request recorded while this one was on the network makes the facts it
    /// fetched someone else's, and the reading taken before the fetch cannot
    /// see that (ADR 0042 point 2).
    fn broker_account_binding(
        &mut self,
        owner: OwnerId,
        account: AccountId,
        broker: &BrokerCode,
    ) -> Result<Option<String>, AppError>;

    /// Record or refresh one refused row of a broker sync, inside the caller's
    /// transaction, so the owner can act on it with the row and the reason in
    /// hand (`iaam-vg8te.1.2`). A re-sync of the same owner row updates the
    /// record and reopens it; only a later sync that no longer lists the row
    /// settles it.
    fn upsert_sync_refusal(&mut self, record: SyncRefusalRecord) -> Result<(), AppError>;

    /// Settle every open refusal of the channel that this sync no longer
    /// lists, among those whose interval it demonstrably covers (the filter's
    /// `from`..`to` is the sync's own). A row that the sync refused again
    /// stays open, however `row_keys` is ordered.
    fn settle_sync_refusals_besides(
        &mut self,
        filter: SyncRefusalFilter,
        row_keys: &[String],
    ) -> Result<(), AppError>;

    /// Keep the broker's portfolio answer beside the journal, with the blocked
    /// arrivals the same sync derived or withheld, inside the caller's
    /// transaction (`iaam-xzz5.8`, `iaam-xzz5.11`).
    ///
    /// The answer belongs to the transaction that writes the facts it
    /// describes: a kill leaves the snapshot, its arrival history and the
    /// journal together or leaves none of them (ADR 0042 point 1). A portfolio
    /// answer older than the one already kept does not replace it.
    fn record_broker_portfolio_snapshot(
        &mut self,
        snapshot: BrokerPortfolioSnapshotRecord,
        positions: Vec<BrokerPortfolioPositionRecord>,
        arrivals: Vec<BrokerBlockedArrivalRecord>,
    ) -> Result<(), AppError>;

    /// Everything one session's plan is computed from, read inside the caller's
    /// transaction.
    ///
    /// `None` when the session is not the owner's or not there, which are one
    /// answer (§14). The commit computes its plan from this reading and writes
    /// from the same one, so no writer can change the session or the journal
    /// between the reading and the write (ADR 0042 point 2).
    fn import_plan_reads(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<ImportPlanReads>, AppError>;

    /// The answer the commit that closed this session gave, read inside the
    /// caller's transaction.
    ///
    /// `None` for a session this store's commit did not close, which includes
    /// one closed before the answer was kept. A caller that finds nothing has
    /// no first answer to give and says so.
    fn import_commit_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<ImportCommitReceipt>, AppError>;

    /// Close the session as committed, recording what the commit answered.
    ///
    /// The answer and the close are one write and take part in the caller's
    /// transaction, so a kill leaves neither a closed session whose commit
    /// wrote nothing nor a commit whose answer was lost (ADR 0042 points 1
    /// and 4). The rows, the assertions and the gaps go in before it, through
    /// [`StoreTx::append_events_in_order`].
    ///
    /// Refused for a session that is not open: a commit closes an open session
    /// and nothing else.
    fn commit_import_session(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        revision: &str,
        answer: &str,
    ) -> Result<(), AppError>;

    /// The session as it stands, read inside the caller's transaction.
    ///
    /// `None` when the session is not the owner's or not there, which are one
    /// answer (§14). An answer's request reads the session it answers here
    /// rather than before the transaction, so the state the write depends on —
    /// open, and holding the question the caller named — is the state the write
    /// runs under (ADR 0042 point 2).
    fn load_import_session(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<ImportSessionView>, AppError>;

    /// The rows a session holds, in submission order, read inside the caller's
    /// transaction.
    fn list_import_observations(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Vec<ImportObservationView>, AppError>;

    /// The questions a session holds, in row order, read inside the caller's
    /// transaction.
    fn list_import_questions(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Vec<ImportQuestionView>, AppError>;

    /// The owner's accounts with everything they declare, read inside the
    /// caller's transaction: what a submitted row or an answer is resolved
    /// against.
    fn list_account_details(&mut self, owner: OwnerId) -> Result<Vec<AccountDetailView>, AppError>;

    /// What the owner has said about which of his accounts money moves
    /// between, read inside the caller's transaction.
    fn list_account_transfer_statements(
        &mut self,
        owner: OwnerId,
    ) -> Result<Vec<AccountTransferStatementView>, AppError>;

    /// Create or amend a category rule inside the caller's transaction
    /// (ADR 0042 point 1).
    ///
    /// When `replaces` is `Some(previous)`, retiring `previous` and inserting
    /// the replacement run on the caller's transaction; paired with
    /// [`Self::rebuild_category_index`] inside [`Store::transact`], a kill
    /// leaves either both the rule change and the rebuilt projection or
    /// neither.
    fn create_category_rule(
        &mut self,
        owner: OwnerId,
        rule: CategoryRuleUpsert,
        replaces: Option<CategoryRuleId>,
    ) -> Result<CategoryRuleView, AppError>;

    /// Retire a category rule inside the caller's transaction (ADR 0042 point 1).
    fn retire_category_rule(&mut self, owner: OwnerId, id: CategoryRuleId) -> Result<(), AppError>;

    /// Recompute the owner's `event_category_assignments` projection inside
    /// the caller's transaction (ADR 0042 point 1).
    fn rebuild_category_index(&mut self, owner: OwnerId) -> Result<u32, AppError>;

    /// The owner's classification rules, retired ones included, read inside the
    /// caller's transaction.
    ///
    /// All of them rather than the active ones, so that a rule retired between a
    /// caller's reading and the write is seen as the change it is; the caller
    /// drops the retired ones itself (`Resolver::from_views`).
    fn list_classification_rules(
        &mut self,
        owner: OwnerId,
    ) -> Result<Vec<ClassificationRuleView>, AppError>;

    /// Hold one submitted line inside the caller's transaction, and say what
    /// answer the request that wrote it gave.
    ///
    /// The row's key is what a repeat of an intake request is recognised by
    /// (ADR 0042 point 4): a key this session already holds returns the row it
    /// occupies — with the payload it was written from, which the caller checks
    /// its own command against — and `receipt` is the answer the first call
    /// gave, where a request of this build gave one. Nothing is written for a
    /// key already held.
    fn hold_import_row(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row_key: Option<String>,
        concluded: bool,
        payload: String,
    ) -> Result<HeldImportRow, AppError>;

    /// Read a held row and its receipt by key, including in a closed session.
    fn find_import_row(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        key: &str,
    ) -> Result<Option<HeldImportRow>, AppError>;

    fn import_document_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        document_hash: &RawHash,
    ) -> Result<Option<String>, AppError>;

    fn record_import_document_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        document_hash: &RawHash,
        receipt: &str,
        unresolved: &[UnresolvedAccountName],
    ) -> Result<(), AppError>;

    /// Record the question one held row raises, or return the one it already
    /// raised, inside the caller's transaction.
    fn record_import_question(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row: u32,
        asking: NewImportQuestion,
    ) -> Result<ImportQuestionView, AppError>;

    /// Keep the answer one intake request gave for one row.
    ///
    /// Written after the row it answers, in the same transaction, so a kill
    /// leaves neither a row whose request never answered it nor an answer to a
    /// row that is not there (ADR 0042 points 1 and 4).
    fn record_intake_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row: u32,
        receipt: &str,
    ) -> Result<(), AppError>;

    /// Record the owner's answer on one question and on the row it is about,
    /// inside the caller's transaction.
    fn answer_import_question(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        answer: String,
    ) -> Result<ImportQuestionView, AppError>;

    /// Name the standing rule an answered question was generalised into,
    /// inside the caller's transaction.
    /// Withdraw an unruled answer (and every sibling question settled by its
    /// receipt) inside the caller's transaction, clearing answers and receipt
    /// together.
    fn withdraw_unruled_import_answer(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        settled: &[ImportQuestionId],
    ) -> Result<ImportQuestionView, AppError>;

    fn attach_import_question_rule(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        rule: String,
    ) -> Result<ImportQuestionView, AppError>;

    /// Stamp a minted rule onto every row one answer settled, inside the
    /// caller's transaction.
    fn attach_import_answer_rule(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        rows: &[u32],
        rule: ClassificationRuleId,
        version: u32,
    ) -> Result<(), AppError>;

    /// Create a classification rule inside the caller's transaction.
    ///
    /// The rule an answer mints is written with the answer, so a kill cannot
    /// leave a standing rule for an answer no session shows (`iaam-77hk`,
    /// ADR 0042 point 1). A rule is a different port's fact; this is that
    /// port's write, made to take part in the one transaction the request is.
    ///
    /// **This write only creates.** Amending an existing rule is a different
    /// act with its own transaction (`ClassificationRuleStore::amend_rule`),
    /// and a branch here that reached for it opened a second `BEGIN` inside
    /// the caller's — which SQLite refuses, or accepts as a nested unit whose
    /// rollback no longer covers the outer write. The one caller mints a new
    /// rule and passes no predecessor, so the branch was dead code that could
    /// only break the transaction it was added to.
    fn create_classification_rule(
        &mut self,
        owner: OwnerId,
        matcher: iaam_ingest::classification::RuleMatcher,
        outcome: iaam_ingest::classification::Classification,
    ) -> Result<ClassificationRuleView, AppError>;

    /// What the answer request that answered this question answered, as it
    /// answered it, read inside the caller's transaction.
    ///
    /// `None` for a question no answer request of this build has answered: a
    /// question still open, one answered before the answer was kept, and one in
    /// a session that is not the owner's. A caller that finds nothing has no
    /// first answer to give and says so.
    fn import_answer_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
    ) -> Result<Option<String>, AppError>;

    /// Keep the answer one answer request gave, with the question it addressed.
    ///
    /// Written after the answers it describes, in the same transaction, so a
    /// kill leaves neither an answered question whose request recorded no answer
    /// nor an answer to a question nothing answered (ADR 0042 points 1 and 4).
    fn record_answer_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        receipt: &str,
    ) -> Result<(), AppError>;

    /// One area of the source's own code dictionary, read inside the caller's
    /// transaction.
    ///
    /// A publication translates the codes of the schedule it writes through
    /// this dictionary, and it does so in the same transaction: a schedule
    /// whose codes were checked against a reading taken before the write could
    /// be stored with a code the dictionary no longer knows.
    fn market_source_codes(
        &mut self,
        source_id: &str,
        domain: &str,
    ) -> Result<std::collections::BTreeMap<String, String>, AppError>;

    /// The last complete payment schedule no later than `knowledge_as_of`,
    /// read inside the caller's transaction.
    fn schedule_at_or_before(
        &mut self,
        instrument_id: &str,
        source_id: &str,
        knowledge_as_of: &str,
    ) -> Result<Option<StoredSnapshot>, AppError>;

    /// The saved completeness verdict for a schedule snapshot, read inside
    /// the caller's transaction.
    fn schedule_completeness(
        &mut self,
        snapshot_id: &str,
    ) -> Result<Option<ScheduleCompletenessRow>, AppError>;

    /// The latest issue terms no later than `knowledge_as_of`, read inside
    /// the caller's transaction.
    fn issue_terms_at_or_before(
        &mut self,
        instrument_id: &str,
        source_id: &str,
        knowledge_as_of: &str,
    ) -> Result<Option<IssueTermsRow>, AppError>;

    /// The latest non-null face value type no later than `knowledge_as_of`,
    /// read inside the caller's transaction.
    fn issue_terms_latest_face_value_type(
        &mut self,
        instrument_id: &str,
        source_id: &str,
        knowledge_as_of: &str,
    ) -> Result<Option<String>, AppError>;

    /// The latest issue terms carrying a current face value effective on or
    /// before `as_of` and known no later than `knowledge_as_of`, read inside
    /// the caller's transaction.
    fn issue_terms_at_or_before_as_of(
        &mut self,
        instrument_id: &str,
        source_id: &str,
        as_of: Option<&str>,
        knowledge_as_of: &str,
    ) -> Result<Option<IssueTermsRow>, AppError>;

    /// Write the payment schedule snapshot inside the caller's transaction.
    fn record_schedule_snapshot(
        &mut self,
        header: &ScheduleSnapshotRow,
        coupon_periods: &[CouponPeriodRow],
        principal_repayments: &[PrincipalRepaymentRow],
        offer_windows: &[OfferWindowRow],
    ) -> Result<SnapshotOutcome, AppError>;

    /// Record the snapshot's completeness verdict inside the caller's
    /// transaction.
    fn record_schedule_completeness(
        &mut self,
        snapshot_id: &str,
        fetch_exhausted: bool,
        structurally_validated: bool,
        incomplete_reason: Option<&str>,
        pages_seen: &[u32],
    ) -> Result<(), AppError>;

    /// Record an observation of the issue terms inside the caller's
    /// transaction.
    fn record_issue_terms(&mut self, row: &IssueTermsRow) -> Result<(), AppError>;

    /// Refresh an existing instrument's obligation currency from exchange
    /// issue terms inside the caller's transaction.
    fn update_instrument_denomination_currency(
        &mut self,
        id: InstrumentId,
        currency: iaam_core::money::CurrencyCode,
    ) -> Result<(), AppError>;

    /// Write one page of price observations to an unfinished run.
    ///
    /// The methods from here to [`StoreTx::finish_run`] are the steps of
    /// one market publication, and they are separate steps rather than one
    /// call because a response carries prices and accrued interest in the same
    /// rows, FX and key rates in others, and a bond's prices come with the
    /// schedule and issue terms they are quoted against. A caller puts the
    /// steps its response produced in one [`Store::transact`], which is what
    /// makes the publication whole: before that change each step committed on
    /// its own, so a kill between two of them left observations no reader can
    /// see and no completed run that names them (ADR 0042 point 1).
    ///
    /// The store's own page methods open no transaction either; they are
    /// reachable only through this handle, so this is not a second way in.
    fn record_prices(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        rows: &[PriceRow],
    ) -> Result<usize, AppError>;

    /// Write one page of accrued coupon interest to an unfinished run.
    fn record_accrued_interest(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        rows: &[AccruedInterestRow],
    ) -> Result<usize, AppError>;

    /// Write one page of exchange-rate observations to an unfinished run.
    fn record_fx(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        rows: &[FxRow],
    ) -> Result<usize, AppError>;

    /// Write one page of key-rate observations to an unfinished run.
    fn record_key_rate(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        rows: &[KeyRateRow],
    ) -> Result<usize, AppError>;

    /// Complete the run, advancing the series' completeness boundary when the
    /// outcome is success.
    ///
    /// Last step of the publication or, after a source that failed, the only
    /// one: a run that is not closed keeps its series' lease until it expires.
    fn finish_run(
        &mut self,
        run: &RunHandle,
        outcome: RunOutcome,
        coverage: Option<Coverage>,
    ) -> Result<(), AppError>;
}

/// Token permissions at the application level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Owner,
    Agent,
    ReadOnly,
}

impl Scope {
    #[must_use]
    pub const fn may_submit(self) -> bool {
        match self {
            Self::Owner | Self::Agent => true,
            Self::ReadOnly => false,
        }
    }

    #[must_use]
    pub const fn may_administer(self) -> bool {
        match self {
            Self::Owner => true,
            Self::Agent | Self::ReadOnly => false,
        }
    }

    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Agent => "agent",
            Self::ReadOnly => "read_only",
        }
    }

    /// Whether a token of this scope reaches a call whose floor is `required`.
    ///
    /// Derived from the two predicates above rather than from an ordering of
    /// its own. A third statement of «owner is wider than agent» is a third
    /// place the ordering can be got wrong, and the two predicates already say
    /// it: everything an agent may submit an owner may submit too.
    #[must_use]
    pub const fn admits(self, required: Self) -> bool {
        match required {
            Self::Owner => self.may_administer(),
            Self::Agent => self.may_submit(),
            // Nothing demands read-only, and the arm is not dead: it says that
            // a call demanding nothing is reachable by every token, which is
            // what makes `admits` total over the enum rather than over a
            // subset a caller has to know about.
            Self::ReadOnly => true,
        }
    }
}

/// The floor a call keeps: the narrowest scope the transport lets through to it.
///
/// **One statement, and the route enforces from it.** The authority a call
/// demands used to be written twice — once in the handler, as `require_admin`
/// or a `may_submit` test, and once by hand beside every queue item that
/// offered the call. Two statements of one fact are a fact that eventually
/// disagrees with itself, which is the defect `iaam-3nqt` recorded for
/// `closed_by`: the queue told an agent it could not make a call the server
/// would have accepted. So this is the only statement. `iaam_server::routes`
/// gates every one of these routes by asking this function, and
/// `iaam_app::actions` publishes what it answers; there is nothing left for the
/// two to disagree about.
///
/// **Not resolved from the contract, and the reason is that the contract does
/// not state it.** `ActionCatalog::from_openapi` resolves a key's method, path
/// and request schema from the completed OpenAPI document because the document
/// carries them. It carries no authority: every route declares the same
/// `security(("bearer" = []))`, and the prose beside a 403 is not a typed
/// authority field. OpenAPI 3.1 permits role names in a non-OAuth security
/// requirement, but `utoipa::openapi::security::SecurityRequirement` keeps its
/// map private, so a role written into the document could not be read back out
/// in the typed form the catalogue resolves everything else in. A fact written
/// into the contract that nothing reads back is a second hand-maintained
/// statement, which is the thing being removed here. See ADR-0021.
///
/// **A floor, not a promise.** `docs/api/conventions.md` §4.7 is explicit that
/// the transport keeps only the scope that cannot be right under any journal,
/// and §4.4 that one route may perform two acts of different consequence and
/// gate them separately inside. `answer_import_question` is the standing
/// example: its floor is [`Scope::Agent`], and an agent's answer settles the
/// row and writes no standing rule. A caller that this function admits is a
/// caller the route will not refuse *for its scope*; it may still refuse for
/// what the request says or for what the journal holds.
///
/// Exhaustive on purpose, like [`crate::actions::ActionKind::goals`]: a
/// twenty-first [`OperationKey`] cannot compile until someone has said what
/// authority its call demands.
#[must_use]
pub const fn required_scope(operation: OperationKey) -> Scope {
    match operation {
        // CreateAccount is withdrawn by retiring an account; if it carries no
        // facts afterwards, it is inert.
        OperationKey::CreateAccount => Scope::Agent,
        // CreateContour and AddContourVersion are undone by their versioned
        // contour history: the next version replaces the current composition.
        OperationKey::CreateContour | OperationKey::AddContourVersion => Scope::Agent,
        // RecordOwnerBalance is restated under the same account and period.
        // It is unlike the other ten: it is the owner's assertion about the
        // world outside this system, and reconciliation is computed against it.
        // Nothing here can detect that it is wrong, because it is the thing
        // everything else is checked by. The test still admits it because the
        // record itself has an undo.
        OperationKey::RecordOwnerBalance => Scope::Agent,
        // Category groups and categories are retired rather than destroyed,
        // so both reversible writes are reachable by an agent.
        OperationKey::CreateCategoryGroup | OperationKey::CreateCategory => Scope::Agent,
        // A category rule is retired, preserving the history it reached.
        OperationKey::CreateCategoryRule => Scope::Agent,
        // A classification rule is retired, and retirement reports what it
        // reached.
        OperationKey::CreateClassificationRule => Scope::Agent,
        // Transfer partners and account scope are PUT-style statements:
        // restating them replaces the current answer.
        OperationKey::RecordAccountTransferPartners | OperationKey::RecordAccountScope => {
            Scope::Agent
        }
        // Account retirement is withdrawn under the same account key.
        OperationKey::RecordAccountRetirement => Scope::Agent,
        // A retraction is withdrawn under the same account key, the same
        // shape a retirement's undo has. The floor is the general one every
        // agent reaches; which particular account an agent may retract —
        // only one it declared itself, never the owner's or another agent's —
        // is narrower than any scope and is decided against the account's own
        // `declared_by`, the way `docs/api/conventions.md` §4.5-§4.7 decide an
        // import retraction against the journal rather than at this floor.
        OperationKey::RetractAccount => Scope::Agent,
        // A name disposition is undone by stating `undecided`, the settled
        // item's own target.
        OperationKey::RecordAccountNameDisposition => Scope::Agent,
        // A broker account binding is restated by the same call: binding the
        // account to another number replaces the one standing, which is the
        // owner correcting his own word.
        OperationKey::RecordBrokerAccountBinding => Scope::Agent,
        // A correction is itself two facts in the append-only journal, so the
        // correction can be undone by another correction.
        OperationKey::SubmitCorrections => Scope::Agent,
        // These caller-submitted mechanics are undone by withdrawing or
        // abandoning the caller's own submission.
        OperationKey::SubmitOperations
        | OperationKey::OpenImportSession
        | OperationKey::SyncBroker
        | OperationKey::ReadImportDocument
        | OperationKey::AddImportRows
        | OperationKey::AnswerImportQuestion
        | OperationKey::WithdrawImportAnswer
        | OperationKey::CommitImportSession
        | OperationKey::AbandonImportSession => Scope::Agent,
    }
}

/// Identified token bearer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub token_id: Uuid,
    pub owner: OwnerId,
    pub scope: Scope,
}

/// An account as everything that reasons about one sees it: who it is, what it
/// is called, and where it is held.
///
/// **The summary, and deliberately not the whole account.** [`AccountDetailView`]
/// beside it carries these same three fields plus the identity its source
/// prints, its aliases, its cash class and the owner's negative-balance
/// expectation. Two views of one noun look like duplication to be merged, and
/// merging them is the one change this pair exists to prevent, so the reason is
/// written on both of them rather than on one.
///
/// The reason is `cash_class`. Decision 0004 §3 makes it a grouping label that
/// **no rule, no classification, no validation, no invariant and no refusal may
/// branch on**, with exactly one consumer: a report heading. This view is what
/// the action policy (`actions.rs`) and the reports (`scenarios/reports.rs`)
/// read, and it is built at more than a dozen sites. Keeping the label off it
/// means a rule written here cannot reach the label by accident — the
/// prohibition is enforced by what is in scope rather than by a comment somebody
/// has to remember to obey, which is precisely the condition decision 0004 asks
/// a later reviewer to check against the code rather than against anyone's
/// memory of intent.
///
/// So: a caller that reasons takes this one. A caller that renders or maintains
/// an account's declarations — the account routes, the import session's
/// resolution — takes the detail view. Unifying them is not a tidy-up; it is a
/// decision to give every future rule reach over a label that must have none,
/// and it needs an amendment to decision 0004, not a refactor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountView {
    pub id: AccountId,
    pub title: String,
    pub institution: Option<String>,
}

/// An account together with the identity its source prints, the further
/// identifiers that reach it, the class of cash the owner says it holds, and
/// what he expects a negative balance on it to mean (decision 0004).
///
/// **A view of its own rather than four more fields on [`AccountView`], and the
/// separation is the decision rather than a convenience.** `AccountView` is the
/// summary the action policy and the reports read; this is the full account,
/// read only by the account routes and by the import session's resolution — the
/// two places that render an account's declarations or match a printed
/// identifier against them.
///
/// `cash_class` is why. It is a grouping label that **nothing may branch on**
/// (decision 0004 §3), so keeping it out of the summary means a rule cannot
/// reach it by accident: the prohibition holds structurally rather than by a
/// comment somebody must obey. `AccountView` carries the same reasoning from the
/// other side, and neither comment stands without the other — a reader who finds
/// two account views and merges them as duplication is undoing the guard, not
/// the duplication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountDetailView {
    pub id: AccountId,
    pub title: String,
    pub institution: Option<String>,
    /// The client's own label for the source. Present exactly when
    /// `provider_account_id` is: one half alone is not an identity.
    pub provider: Option<String>,
    /// What the source prints for this account. **Opaque to iaam**: not parsed,
    /// not shape-checked, not validated against a register, and never rendered
    /// where a title belongs. Equality and uniqueness are the whole contract.
    pub provider_account_id: Option<String>,
    /// The owner's grouping label. See [`CashAssetClass`]: report grouping reads
    /// it and nothing else may.
    pub cash_class: Option<CashAssetClass>,
    /// What the owner says a negative balance on this account would mean
    /// (`iaam-d41s`). `None` is «he has not said», and it is never inferred.
    ///
    /// A **second, independent** declaration beside `cash_class`. Decision 0004
    /// §3 forbids deriving one from the other by name — «a savings account
    /// cannot be overdrawn, therefore warn» is wrong on the first ordinary
    /// technical overdraft — so the two travel as two fields with two
    /// consumers: the class reaches a report heading, and this reaches the
    /// warning on a negative-cash entry.
    pub negative_balance_expectation: Option<NegativeBalanceExpectation>,
    /// Further identifiers for this same account, each with a validity
    /// interval. Two cards over one underlying account are one account with two
    /// aliases, so the balance is counted once.
    pub aliases: Vec<AccountAliasView>,
    /// The credential this account was created under, in
    /// [`iaam_core::event::provenance::Provenance::declared_by`]'s own
    /// vocabulary — not a new word for the same idea. Written once, by
    /// [`StoreTx::create_account`], from the principal that called it; nothing
    /// else ever changes it, the same way nothing but a fact's own creation
    /// sets its provenance.
    ///
    /// `None` is «not recorded», never «created by the owner». It is the state
    /// of every account written before this field existed, and of one written
    /// by a path that appends without a caller behind it — reading it as «the
    /// owner's own» would hand an unattributed account to whoever asks first.
    pub declared_by: Option<PrincipalId>,
}

/// One alias of an account, valid over a half-open interval.
///
/// `valid_to` is `None` for an open-ended interval. A card that stopped working
/// is an alias whose `valid_to` is set, and there is no binding lifecycle
/// beyond that: decision 0004 records what is lost by refusing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountAliasView {
    pub value: String,
    pub valid_from: Date,
    pub valid_to: Option<Date>,
}

/// What [`StoreTx::create_account`] did.
///
/// `Existing` is the upsert by external identity working, not a failure: a
/// create carrying an identity already known returns the account created last
/// time. It is a separate variant so the transport can say which happened
/// instead of announcing a creation that did not occur.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountCreated {
    Created(AccountDetailView),
    Existing(AccountDetailView),
}

/// Both halves of the identity a source prints, travelling together.
///
/// [`AccountDetailView`] keeps them as two flat `Option`s because that is the
/// shape its readers were built around and an account may legitimately carry
/// neither. A *statement* about an identity is different: half of one is not an
/// identity, and the pair is where the compiler can say so once rather than
/// every caller checking it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountIdentityView {
    pub provider: String,
    pub provider_account_id: String,
}

/// One declaration in a replacement: the owner's word, his withdrawal of it, or
/// his silence.
///
/// Three states, not two. A replacement that spelled «leave this alone» and «he
/// states none» the same way would clear, on every call, every declaration the
/// caller did not happen to mention — and one of them decides which account a
/// later import lands on.
///
/// [`AccountTransferStatementView`] draws the same line one noun away: an empty
/// partner list is «money moves between this account and none of my others»,
/// and having said nothing at all is a different fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Declared<T> {
    /// Not mentioned. The stored value stands exactly as it stood.
    Untouched,
    /// Stated as none. The stored value is cleared, back to «he has not said».
    Cleared,
    /// Stated as this.
    Stated(T),
}

impl<T> Declared<T> {
    /// Map the stated value, leaving the other two states as they are.
    ///
    /// The two silences are not values and must not become one: a transport that
    /// mapped them by hand at each of three call sites would have three chances
    /// to turn a withdrawal into «he said nothing», which reads as harmless and
    /// keeps a statement the owner withdrew.
    pub fn map_stated<U>(self, value: impl FnOnce(T) -> U) -> Declared<U> {
        match self {
            Self::Untouched => Declared::Untouched,
            Self::Cleared => Declared::Cleared,
            Self::Stated(stated) => Declared::Stated(value(stated)),
        }
    }
}

/// The declarations an account carries beside its title, as the owner now states
/// them.
///
/// Three independent statements rather than one set, so each carries its own
/// [`Declared`]. Aliases are not among them: they are a set the owner replaces
/// whole, and they have a route of their own for that reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountDeclarations {
    pub identity: Declared<AccountIdentityView>,
    pub cash_class: Declared<CashAssetClass>,
    pub negative_balance_expectation: Declared<NegativeBalanceExpectation>,
}

/// What [`Store::replace_account_declarations`] recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountDeclarationsRecorded {
    pub account: AccountDetailView,
    /// The identity the account carried until this call, when the call replaced
    /// it with a different one or withdrew it.
    ///
    /// `None` in the three cases that need no announcement: the account carried
    /// none, the call did not mention the identity, or the identity stated is
    /// the one already recorded. Giving an identity to an account that had none
    /// is an ordinary first statement; re-pointing one is not, and this is how
    /// the caller is told which of the two happened.
    pub previous_identity: Option<AccountIdentityView>,
}

impl AccountCreated {
    #[must_use]
    pub const fn account(&self) -> &AccountDetailView {
        match self {
            Self::Created(account) | Self::Existing(account) => account,
        }
    }
}

/// The current version of an owner's contour, with the accounts it covers.
///
/// The composition travels with the identity rather than behind a second call:
/// every question the policy asks about a contour is a question about which
/// accounts it covers, and a view that answers only «it exists» is the shape
/// that let an account belong to no contour unnoticed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContourView {
    pub id: ContourId,
    pub version: ContourVersion,
    /// The title recorded with this version. It travels with the composition
    /// because a caller adding an account to a contour must not have to retype
    /// the name the contour already carries.
    pub title: String,
    /// The accounts in this version. Empty is a real composition: a contour
    /// version can be stored with no members, and it covers nothing.
    pub accounts: Vec<AccountId>,
}

/// The owner's statement that an account sits outside every contour on purpose.
///
/// Membership is not mirrored here — it is read from [`ContourView::accounts`].
/// An account named by neither is awaiting the owner's decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountScopeExclusionView {
    pub account: AccountId,
    pub reason: String,
}

/// The owner's retirements in force, and the revision they stand at.
///
/// The two are one view because they are read in one call: a caller that
/// fetched the statements and then the coordinate would publish a number that
/// does not name the state it published, and the number exists precisely so
/// that two reports are comparable.
///
/// **Two axes, not one.** [`AccountScopeExclusionView`] one type up says an
/// account's money does not belong in any report; this says the product no
/// longer exists. A closed term deposit is retired and stays *inside* the
/// contour, because that is what keeps the interest it paid an earning and the
/// movement that returned its balance internal — so reaching for the scope
/// exclusion instead is the mistake this type exists to make impossible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRetirementsView {
    pub revision: RetirementRevision,
    /// Only the retirements in force. An account whose latest statement
    /// withdraws its retirement is absent, exactly as one never retired is;
    /// what tells the two apart is the revision and the history behind it.
    pub statements: Vec<AccountRetirement>,
}

impl AccountRetirementsView {
    /// The date the owner said one product ceased, if he has said.
    ///
    /// A lookup rather than a map field: the set is one entry per closed
    /// product and is read once per report, and a map would make the caller
    /// choose a key ordering that the report does not need.
    #[must_use]
    pub fn effective_on(&self, account: AccountId) -> Option<Date> {
        self.statements
            .iter()
            .find(|statement| statement.account == account)
            .map(|statement| statement.effective_on)
    }
}

/// The owner's statement about which of his accounts money moves between.
///
/// Three states, and only two of them are records. `partners` naming accounts
/// is «money moves between this one and those»; `partners` empty is «and none
/// of my others», which is an answer and not a silence; the absence of a view
/// for an account altogether is the third state — he has not said — and it is
/// the state a newly created account starts in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountTransferStatementView {
    pub account: AccountId,
    pub partners: Vec<AccountId>,
}

/// Per-account business activity projected by the journal store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountActivityView {
    pub account: AccountId,
    pub has_business_fact: bool,
    pub first_effective_date: Option<Date>,
    pub last_effective_date: Option<Date>,
}

/// One completed resolution relevant to a control assertion action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlAssertionView {
    pub account: AccountId,
    pub period: AssertionPeriod,
    pub point: Option<BalancePoint>,
    pub dimension: Dimension,
    /// `true` for a reconstructed `opening_cash` resolution, which closes an
    /// opening assertion action regardless of the event's own date.
    pub reconstructed_opening: bool,
}

/// Instrument as seen by the transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentView {
    pub id: InstrumentId,
    /// `None` — the kind is not set. The valuation of such an instrument is incomplete,
    /// and defaulting it to a share is forbidden (§4.9).
    pub kind: Option<String>,
    pub symbol: String,
    pub title: String,
    pub denomination_currency: String,
    pub settlement_currency: String,
    pub quote_currency: String,
    pub metadata: Option<iaam_core::instrument::InstrumentMetadata>,
    /// Broker-reported trading block, read-only to the owner API.
    pub blocked_tca_flag: bool,
}

/// Active instrument alias.
///
/// The `source` field is intentionally absent here: the reference data is global and read
/// by everyone, while `SourceId` points to a specific owner's document.
/// Exposing it would reveal the existence of someone else's
/// upload (§14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasView {
    pub namespace: String,
    pub value: String,
    pub instrument: InstrumentId,
    pub valid_from: Date,
    pub valid_to: Option<Date>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustodyView {
    pub id: CustodyId,
    pub title: String,
    pub institution: Option<String>,
    pub origin: iaam_core::custody::CustodyOrigin,
}

/// Instrument data from an authorised write source.
///
/// The caller assigns the identifier: synchronisation first resolves
/// an existing external code, but creates an identifier for a new security and
/// then associates it with aliases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentUpsert {
    pub id: InstrumentId,
    pub kind: Option<iaam_core::instrument::InstrumentKind>,
    pub symbol: String,
    pub title: String,
    pub currencies: iaam_core::instrument::CurrencyRoles,
    pub lineage: Option<iaam_core::instrument::Lineage>,
    pub metadata: Option<iaam_core::instrument::InstrumentMetadata>,
}

/// A place of custody from an authorised writer.
///
/// The caller assigns the identifier, as it does for an instrument: a broker
/// channel already holds the handle it must register, and inventing a second
/// identifier for it would defeat the registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustodyUpsert {
    pub id: CustodyId,
    pub title: String,
    pub institution: Option<String>,
    pub origin: iaam_core::custody::CustodyOrigin,
}

/// Instrument alias from an authorised write source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasUpsert {
    pub namespace: iaam_core::instrument::AliasNamespace,
    pub value: String,
    pub instrument: InstrumentId,
    pub interval: iaam_core::instrument::AliasInterval,
    pub source: iaam_core::ids::SourceId,
}

/// Instrument reference data (§4.5, §4.7).
#[async_trait]
pub trait InstrumentDirectory: Send + Sync {
    /// Instrument by external code as of a date.
    ///
    /// The date is required and does not default to «today»: an ISIN changes
    /// through a corporate action, so there is no «current» answer to the question
    /// «which instrument is behind this code» (§4.7).
    async fn resolve(
        &self,
        namespace: &str,
        value: &str,
        on: Date,
    ) -> Result<InstrumentId, AppError>;

    async fn instrument(&self, id: InstrumentId) -> Result<Option<InstrumentView>, AppError>;

    async fn list_instruments(&self) -> Result<Vec<InstrumentView>, AppError>;

    /// All aliases with their validity intervals.
    ///
    /// They are returned in full in a single query: otherwise parsing a document would access
    /// the database for every row.
    async fn list_aliases(&self) -> Result<Vec<AliasView>, AppError>;

    /// Create or update an instrument and return its identifier.
    ///
    /// Writing is needed by source synchronisation and the administrator; an agent
    /// token is not given access to this method through an HTTP route (§7, §14).
    async fn record_instrument(&self, record: InstrumentUpsert) -> Result<InstrumentId, AppError>;

    /// Broker-namespaced handles currently reporting a block, sorted by handle.
    async fn blocked_instrument_handles(&self, id: InstrumentId) -> Result<Vec<String>, AppError>;

    /// Refresh one broker-namespaced handle; the catalogue flag is true if any handle is blocked.
    async fn update_blocked_tca_flag(
        &self,
        id: InstrumentId,
        handle: &str,
        blocked_tca_flag: bool,
    ) -> Result<(), AppError>;

    /// Resolve an ISIN or atomically record the instrument and its ISIN alias.
    async fn register_instrument_with_isin(
        &self,
        record: InstrumentUpsert,
        isin: String,
        source: iaam_core::ids::SourceId,
        on: Date,
    ) -> Result<InstrumentId, AppError>;

    /// Record an instrument's external code with its validity interval.
    async fn record_alias(&self, alias: AliasUpsert) -> Result<(), AppError>;

    async fn list_custody_places(&self, owner: OwnerId) -> Result<Vec<CustodyView>, AppError>;

    /// Create or rename a place of custody.
    ///
    /// Upsert by identifier and owner-scoped exactly as an account write is: a
    /// request carrying someone else's identifier changes nothing (§14).
    ///
    /// This is the fallback path. The ordinary one is an account's institution
    /// deriving a place, and a broker channel registering the handle it mints.
    async fn record_custody_place(
        &self,
        owner: OwnerId,
        place: CustodyUpsert,
    ) -> Result<CustodyId, AppError>;
}

/// Position in the journal's total order.
///
/// `(effective_date, sequence)` is unique per owner by database index, so a
/// page resumes from the last row it returned instead of counting rows it has
/// already seen. An offset would shift under a concurrent append and silently
/// skip or repeat a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalCursor {
    pub effective_date: Date,
    pub sequence: u32,
}

/// What narrows one read of the journal.
///
/// Every handle is optional and they combine: a caller that holds an
/// idempotency key uses it, one that remembers only which account it imported
/// into narrows by that and a date range, and one that holds neither reads the
/// journal from the start a page at a time. The port carries the query as a
/// struct rather than as eight arguments so that adding a handle does not
/// silently reorder the ones already there (§15.1).
#[derive(Debug, Clone, Default)]
pub struct JournalQuery {
    pub event: Option<iaam_core::ids::EventId>,
    pub idempotency_key: Option<String>,
    pub account: Option<AccountId>,
    /// Only facts whose event account or one of their legs is this account.
    /// This is the set of events that touched an account, which is distinct
    /// from the event-account filter exposed by the journal route.
    pub touching: Option<AccountId>,
    /// Only facts of one of these event-family discriminants.
    pub kinds: Vec<String>,
    /// Only facts with at least one leg whose money has one of these currencies.
    /// The whole event remains selected, including legs in other currencies.
    pub currencies: Vec<CurrencyCode>,
    /// Only facts whose recorded source is exactly this identity — the same
    /// value rows publish as `source`. This is the direct source filter; a
    /// declaration's derived identity arrives in [`Self::declared_source`].
    pub source: Option<iaam_core::ids::SourceId>,
    /// Only facts whose source was derived from a caller's declaration. Applied
    /// beside [`Self::source`], so naming both requires both to match.
    pub declared_source: Option<iaam_core::ids::SourceId>,
    /// Only facts whose reader (`parser_version`) is exactly this string.
    pub reader: Option<String>,
    /// Only facts carrying this declared import, the identity a retraction
    /// takes. This is distinct from the import session that committed them.
    pub import: Option<iaam_core::ids::ImportId>,
    /// Only facts committed out of this import session. The session is stamped
    /// on the event's provenance at commit, so this narrows to what one act of
    /// importing put in — which the declared source cannot, since a source
    /// covers every import that ever came through the same channel.
    pub import_session: Option<iaam_core::ids::ImportSessionId>,
    /// Only facts one of the owner's standing classification rules filed. The
    /// rule is stamped on the event's provenance where a reading settled the row
    /// by one, so this narrows to the group a single decision of his reached —
    /// which no other handle here can assemble.
    pub settled_by_rule: Option<ClassificationRuleId>,
    /// Only facts `event_category_assignments` assigns to this category
    /// (spec §4.7, §6.1). Mutually exclusive with [`Self::uncategorised`].
    pub category: Option<CategoryId>,
    /// Only facts with no row in `event_category_assignments` at all —
    /// `NotDecomposed`, never a sentinel category. Mutually exclusive with
    /// [`Self::category`].
    pub uncategorised: bool,
    /// Only facts that are a movement whose **far** endpoint is this
    /// account — a transfer read from one of its own two ends, naming the
    /// other (spec §6.1). Deliberately narrower than [`Self::touching`],
    /// which also matches this account as the near side.
    pub counterparty: Option<AccountId>,
    /// Inclusive lower bound on the effective date.
    pub from: Option<Date>,
    /// Inclusive upper bound on the effective date.
    pub to: Option<Date>,
    /// Resume strictly after this position.
    pub after: Option<JournalCursor>,
    /// Maximum rows the store may return.
    pub limit: u32,
}
/// Filters for the distinct source-category vocabulary recorded in the journal.
///
/// This is deliberately separate from [`JournalQuery`]: it asks for the set
/// rather than a page of rows, so a caller can learn the values without
/// materialising the journal.
#[derive(Debug, Clone, Default)]
pub struct JournalSourceCategoryQuery {
    /// Only facts recorded against this account.
    pub account: Option<AccountId>,
    /// Inclusive lower bound on the effective date.
    pub from: Option<Date>,
    /// Inclusive upper bound on the effective date.
    pub to: Option<Date>,
}

/// One decision the owner can review, including its actor and undo.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionRecord {
    pub operation: String,
    /// `None` means the record predates attribution; never «by nobody».
    pub declared_by: Option<PrincipalId>,
    /// Read from the token record, not inferred from the token identifier.
    pub actor_scope: Option<Scope>,
    pub subject: String,
    pub decision: serde_json::Value,
    pub undo: String,
    pub recorded_at: String,
}

/// Inclusive calendar bounds for a decision review.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecisionQuery {
    pub from: Option<Date>,
    pub to: Option<Date>,
}

/// A document to keep: the bytes the facts were parsed from.
///
/// The type belongs to the port rather than the store, for the reason
/// [`Recorded`] does: the scenario that hands a document over must not learn
/// about SQLite through the argument it passes. The broker and the format are
/// plain strings here because that is what the parser registry calls itself;
/// turning them into storage codes is the adapter's work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentToKeep {
    /// The identifier this upload would give the document. The store returns
    /// the one already on record instead when the same file is sent twice, so
    /// this is a proposal, not a decision.
    pub id: SourceId,
    pub owner: OwnerId,
    pub broker: String,
    pub format: String,
    pub parser_version: ParserVersion,
    pub document_hash: RawHash,
    pub body: Vec<u8>,
}

/// One account name a kept document printed, as this instance recorded it.
///
/// Three facts and no verdict. The document printed `printed` in the column its
/// profile names as the account; `records` of that document's records printed
/// it; and the reading that found this was into `session`, of the document
/// named by `document_hash`.
///
/// **It does not say the account is missing.** It said so once, at the moment of
/// the reading, and that is why the row exists — but the owner's directory moves
/// and this row does not, so the question is asked again wherever the row is
/// read, against the directory as it then stands. A row that carried the verdict
/// would go stale in exactly the direction that hurts: publishing work the owner
/// has already done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedAccountView {
    pub session: ImportSessionId,
    /// SHA-256 of the document, in hexadecimal — the name a re-reading is
    /// addressed by.
    pub document_hash: String,
    /// The cell as the document printed it.
    pub printed: String,
    /// Records of that document that printed it. Arithmetic over one reading:
    /// not a count of movements, since every one of those records was refused.
    pub records: u32,
}

/// The institution whose document printed a name this instance could not place.
///
/// **A join, not a fact anybody had to record twice** (`iaam-9i83`). The reading
/// already wrote which document it was reading, and the kept document already
/// carries who printed it, because the scenario that keeps a document read
/// through a source profile writes that profile's own `issuer` beside the bytes.
/// What was missing was that nothing asked the two questions together.
///
/// It is here so that the queue can **mint** the label that scopes a printed
/// identifier instead of asking the owner to invent one. `provider`'s only
/// property is that it differs between sources; a person cannot get such a value
/// right in an interesting way, gains nothing by choosing it, and must then
/// remember it forever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedAccountSourceView {
    /// SHA-256 of the document, in hexadecimal — the same name
    /// [`UnresolvedAccountView::document_hash`] carries, and what joins the two.
    pub document_hash: String,
    /// The institution the profile that read the document declares it is from.
    pub issuer: String,
}

/// One name the owner has said is not an account of his, with his reason.
///
/// **A decision and never a verdict about his directory** (`iaam-mk1n`).
/// Whether the string still names no account of his is asked wherever this is
/// read, against the accounts as they then stand; this says only that he was
/// asked and answered. An account he creates afterwards that answers to the
/// string beats it outright, and nothing here is consulted while it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclinedAccountNameView {
    /// The cell as a document printed it.
    pub printed: String,
    /// His own sentence saying what the name is, since it is not an account.
    ///
    /// Required, for the reason [`AccountScopeExclusionView`]'s is: a name ruled
    /// out without one is indistinguishable, a year later, from a name nobody
    /// ever got round to — and here the records printed under it stay refused on
    /// the strength of it.
    pub reason: String,
}

/// One reversible-decision audit entry written inside [`Store::transact`].
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionEntry {
    pub owner: OwnerId,
    pub declared_by: Option<PrincipalId>,
    pub operation: String,
    pub subject: String,
    pub decision: serde_json::Value,
    pub undo: String,
}

/// Stored response for one `(owner, route, Idempotency-Key)` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestReceipt {
    pub request_hash: String,
    pub response_status: u16,
    pub response_body: String,
}

/// Store for facts and reference data.
#[async_trait]
pub trait Store: Send + Sync {
    /// Run `work` inside one `BEGIN IMMEDIATE … COMMIT` transaction on the
    /// store's blocking thread.
    ///
    /// The work performs a request's reads-for-validation and writes together,
    /// so the request is whole or leaves nothing (ADR 0042 point 1). A returned
    /// error and a panic inside the work both roll the transaction back. The
    /// work is synchronous, which is what keeps a network call out of the
    /// transaction by construction; reads inside it see what it already wrote,
    /// because they run on the same connection inside the same transaction.
    ///
    /// Type-erased because `AppServices` holds `Arc<dyn Store>`: the closure
    /// and its result are boxed, so nothing here knows the transaction's
    /// concrete type.
    async fn transact(&self, work: TransactionalWork) -> Result<TxResult, AppError>;

    /// Take a series' market lease and open its run, in a transaction of its
    /// own and before any network call.
    ///
    /// The lease is the one market write outside [`Store::transact`]: it is an
    /// availability limit rather than data safety (ADR 0042, «what stays as
    /// decided before»), and holding a transaction across the fetch would keep
    /// the write lock for the length of a broker call. It gets a transaction of
    /// its own so that clearing an interrupted run's expired lease and opening
    /// the new run are one step: a caller that finds the series held is
    /// refused, not queued.
    ///
    /// Publication takes [`StoreTx`] afterwards, on the same connection, so one
    /// transaction carries the whole of what the fetch produced.
    async fn begin_market_run(
        &self,
        series: SeriesKey,
        from: Date,
        to: Date,
        lease_expires_at: OffsetDateTime,
    ) -> Result<RunHandle, AppError>;

    /// Write events, assigning their order within the day.
    ///
    /// The store assigns the order in the same transaction as the insertion:
    /// separate «get the next number» and «insert» operations create a race (§4.8).
    async fn append_events(
        &self,
        events: Vec<Event>,
        identity_scope: IdentityScope,
    ) -> Result<Vec<Recorded>, AppError>;
    async fn load_events_through(
        &self,
        owner: OwnerId,
        through: Date,
    ) -> Result<Vec<Event>, AppError>;

    /// Loads a single event belonging to `owner`, if it exists.
    async fn load_event(&self, owner: OwnerId, event: EventId) -> Result<Option<Event>, AppError>;

    /// The same targeted read as [`StoreTx::removal_of`], outside a
    /// transaction: one request writing a single duplicate asks the same
    /// question and gets the same answer.
    async fn removal_of(
        &self,
        owner: OwnerId,
        event: iaam_core::ids::EventId,
    ) -> Result<Option<Removal>, AppError>;

    /// One page of the owner's journal, narrowed by whatever handles the caller
    /// holds and bounded by `limit`.
    ///
    /// Separate from [`Store::load_events_through`], which loads the whole slice
    /// a projection replays: that one exists to compute a report and would hand
    /// a transport the entire journal at once.
    async fn list_journal_events(
        &self,
        owner: OwnerId,
        query: JournalQuery,
    ) -> Result<Vec<Event>, AppError>;

    /// The owner's event identifiers and correction relations, without payloads.
    ///
    /// This is separate from [`Store::list_journal_events`]: journal rows need
    /// their payloads, but supersession resolution needs only this projection
    /// for facts outside the requested page.
    async fn list_journal_event_relations(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<(iaam_core::ids::EventId, Relation)>, AppError>;

    /// The owner's event identifiers and correction relations through and
    /// including `through`, without payloads.
    ///
    /// Matches [`Store::load_events_through`]'s temporal slice so
    /// `undecomposed=true` with `to` resolves supersession identically to
    /// `/v1/reports/flow`.
    async fn list_journal_event_relations_through(
        &self,
        owner: OwnerId,
        through: Date,
    ) -> Result<Vec<(iaam_core::ids::EventId, Relation)>, AppError>;
    /// Distinct source-category values recorded for the owner's journal scope.
    ///
    /// The store performs the distinct projection so this does not become a
    /// row-by-row read hidden behind the application port.
    async fn list_journal_source_categories(
        &self,
        owner: OwnerId,
        query: JournalSourceCategoryQuery,
    ) -> Result<Vec<String>, AppError>;

    /// All journal facts and standing decisions attributable to the owner,
    /// bounded by the moment this instance recorded them.
    async fn list_decisions(
        &self,
        owner: OwnerId,
        query: DecisionQuery,
    ) -> Result<Vec<DecisionRecord>, AppError>;

    /// Record the actor of a standing decision. The typed record remains the
    /// source of truth; this row is the cross-family review index.
    #[allow(clippy::too_many_arguments)]
    async fn record_decision(
        &self,
        owner: OwnerId,
        declared_by: PrincipalId,
        operation: String,
        subject: String,
        decision: serde_json::Value,
        undo: String,
    ) -> Result<(), AppError>;
    /// Every fact of one operation's correction chain, oldest first.
    ///
    /// Separate from [`Store::list_journal_events`], which answers "show me the
    /// rows matching this": a chain is not a filter on the journal, because
    /// nothing a row carries says what became of it. It is assembled by
    /// following the corrections in both directions, and **any** identifier in
    /// it answers with the same chain — the original, the replacement standing
    /// now, or a reversal written along the way.
    ///
    /// Empty where the owner has no such event. That is the same answer for an
    /// identifier of nothing and for an identifier of somebody else's fact, and
    /// deliberately so: an answer that told those apart would confirm that a
    /// stranger's event exists.
    async fn event_chain(
        &self,
        owner: OwnerId,
        event: iaam_core::ids::EventId,
    ) -> Result<Vec<RecordedEvent>, AppError>;

    /// The owner is included in every reference-data and scope query.
    /// A scope identifier is a UUID, but a UUID does not confer
    /// access rights: without the owner in the query, anyone who knows the identifier
    /// can read someone else's portfolio (§14).
    async fn load_contour(
        &self,
        owner: OwnerId,
        contour: ContourId,
        version: ContourVersion,
    ) -> Result<Option<ContourDefinition>, AppError>;
    async fn latest_contour_version(
        &self,
        owner: OwnerId,
        contour: ContourId,
    ) -> Result<Option<ContourVersion>, AppError>;
    async fn insert_contour_version(
        &self,
        owner: OwnerId,
        definition: ContourDefinition,
        title: String,
        accounts: Vec<AccountId>,
    ) -> Result<(), AppError>;

    async fn upsert_account(&self, owner: OwnerId, account: AccountView) -> Result<(), AppError>;

    /// Every account of the owner, with its identity, aliases and class.
    async fn list_account_details(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<AccountDetailView>, AppError>;

    /// Replace one account's aliases with the set the owner now states.
    async fn replace_account_aliases(
        &self,
        owner: OwnerId,
        account: AccountId,
        aliases: Vec<AccountAliasView>,
    ) -> Result<(), AppError>;

    /// Replace the declarations one account carries: its external identity, its
    /// cash class, and what the owner expects a negative balance on it to mean.
    ///
    /// The three could previously be stated only at creation, and
    /// [`StoreTx::create_account`] ignores them once the identity is known,
    /// because it is an upsert rather than an update. Without this, every
    /// account the owner already had could never acquire any of the three.
    ///
    /// Per field, so a declaration the owner does not mention is left alone:
    /// see [`Declared`]. Re-pointing an identity is recorded rather than
    /// refused, and the previous one comes back in
    /// [`AccountDeclarationsRecorded::previous_identity`].
    async fn replace_account_declarations(
        &self,
        owner: OwnerId,
        account: AccountId,
        declarations: AccountDeclarations,
    ) -> Result<AccountDeclarationsRecorded, AppError>;
    async fn list_contours(&self, owner: OwnerId) -> Result<Vec<ContourView>, AppError>;

    /// The contour the owner's reports are about, or `None` when he has
    /// declared none (`iaam-14is`).
    ///
    /// A stated fact and not an inference: nothing here scores, orders or
    /// derives a contour from its version or its size, and «he has not said» is
    /// its own answer. A caller reads it and then names that contour in its
    /// report request; no report reads it, and `contour` stays required on the
    /// reports that take one.
    async fn report_default_contour(&self, owner: OwnerId) -> Result<Option<ContourId>, AppError>;

    /// Declare, or replace, which contour the owner's reports are about.
    ///
    /// Returns whether the declaration changed. Declaring the contour already
    /// declared writes nothing and is not a failure: the caller asked for a
    /// state, and it is the state that stands.
    ///
    /// **Whether the contour may be declared at all is not decided here.** The
    /// contour must be one this owner holds and must have a composition rather
    /// than an empty version; the first is refused by the store's own trigger
    /// and the second by the transport, because an empty composition can reach
    /// the store below the HTTP boundary and a declaration a caller would name
    /// in a report is useless over a perimeter that covers no account.
    async fn record_report_default_contour(
        &self,
        owner: OwnerId,
        contour: ContourId,
    ) -> Result<bool, AppError>;

    /// Withdraw it, leaving the owner's reports with nothing declared.
    ///
    /// Withdrawal deletes the declaration; it is not a third state, and nothing
    /// is put in its place. The answer is the contour the withdrawal reached, or
    /// `None` when none was standing — the subject the owner's review joins the
    /// act by, and the reason this is not a bare flag.
    async fn withdraw_report_default_contour(
        &self,
        owner: OwnerId,
    ) -> Result<Option<ContourId>, AppError>;

    /// Every broker account binding the owner holds, keyed by account, read
    /// in one query.
    async fn broker_account_bindings(
        &self,
        owner: OwnerId,
    ) -> Result<std::collections::BTreeMap<AccountId, BrokerCode>, AppError>;

    /// The broker's own account number one of the owner's accounts is bound
    /// to, or `None` while he has bound none (`iaam-xzz5.3.2`).
    async fn broker_account_binding(
        &self,
        owner: OwnerId,
        account: AccountId,
        broker: &BrokerCode,
    ) -> Result<Option<String>, AppError>;

    /// Bind one of the owner's accounts to the broker's own account number
    /// for it, replacing whatever number stood before. Refused when another
    /// of the owner's accounts already holds the number: one broker account
    /// is bound to at most one iaam account, and the refusal names the
    /// account that holds it.
    async fn record_broker_account_binding(
        &self,
        owner: OwnerId,
        account: AccountId,
        broker: &BrokerCode,
        broker_account: String,
    ) -> Result<(), AppError>;

    /// The open refusals of one owner account and channel whose interval
    /// overlaps `[from, to]`, ordered by the row's key.
    async fn list_open_sync_refusals(
        &self,
        owner: OwnerId,
        account: AccountId,
        source: &str,
        from: Date,
        to: Date,
    ) -> Result<Vec<SyncRefusalRecord>, AppError>;

    /// Settle every open refusal of the channel that a later sync no longer
    /// lists, among those whose interval the later sync demonstrably covers
    /// (the filter's `from`..`to` is the sync's own). A row that the sync
    /// refused again stays open, however `row_keys` is ordered.
    async fn settle_sync_refusals_besides(
        &self,
        filter: SyncRefusalFilter,
        row_keys: &[String],
    ) -> Result<(), AppError>;

    /// The latest answer of one owner's account at one broker, with its
    /// positions, or `None` when no sync has stored one.
    async fn latest_broker_portfolio_snapshot(
        &self,
        owner: OwnerId,
        account: AccountId,
        broker: &str,
    ) -> Result<Option<BrokerPortfolioSnapshot>, AppError>;

    /// The retained blocked-arrival outcomes for one instrument at a broker.
    async fn broker_blocked_arrivals(
        &self,
        owner: OwnerId,
        account: AccountId,
        broker: &str,
        instrument: InstrumentId,
    ) -> Result<Vec<BrokerBlockedArrivalRecord>, AppError>;

    /// The owner's bound accounts whose broker access is still active: the
    /// daily queue's broker targets. No broker number and no secret is part of
    /// the answer.
    async fn broker_sync_targets(&self, owner: OwnerId) -> Result<BrokerSyncTargets, AppError>;

    async fn list_accounts(&self, owner: OwnerId) -> Result<Vec<AccountView>, AppError>;
    async fn list_account_activity(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<AccountActivityView>, AppError>;
    async fn list_control_assertions(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<Vec<ControlAssertionView>, AppError>;

    /// Every account the owner has ruled outside every contour, with his reason.
    async fn list_account_scope_exclusions(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<AccountScopeExclusionView>, AppError>;

    /// Record, or replace, that statement for one account.
    async fn record_account_scope_exclusion(
        &self,
        owner: OwnerId,
        exclusion: AccountScopeExclusionView,
    ) -> Result<(), AppError>;

    /// Withdraw it, returning the account to awaiting the owner's decision.
    async fn clear_account_scope_exclusion(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<(), AppError>;

    /// Every printed name the owner has said is no account of his, with his
    /// reason (`iaam-mk1n`).
    ///
    /// Read beside the names his documents printed and never instead of them:
    /// this says what he decided, and the directory says what is true now. The
    /// second beats the first, so a name an account answers to raises nothing
    /// whether or not a statement stands against it.
    async fn list_declined_account_names(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<DeclinedAccountNameView>, AppError>;

    /// Record, or replace, that statement for one printed name.
    ///
    /// Per owner and per string, not per document: the same counterparty is
    /// printed again in next month's statement, and a statement keyed on the
    /// reading would ask him about it every month.
    async fn decline_account_name(
        &self,
        owner: OwnerId,
        declined: DeclinedAccountNameView,
    ) -> Result<(), AppError>;

    /// Withdraw it, returning the name to being asked about.
    async fn withdraw_declined_account_name(
        &self,
        owner: OwnerId,
        printed: String,
    ) -> Result<(), AppError>;

    /// The products the owner has said ceased to exist, and the revision his
    /// declarations stand at (`iaam-gua5`).
    ///
    /// Read by the reports beside [`Self::list_account_scope_exclusions`] and
    /// never instead of it: the two answer different questions about the same
    /// account, and a retired account is normally still a contour member.
    async fn list_account_retirements(
        &self,
        owner: OwnerId,
    ) -> Result<AccountRetirementsView, AppError>;

    /// Record that one product ceased to exist on a date.
    ///
    /// Returns the revision the declaration minted. The caller publishes it;
    /// deriving it from a second read would be a second answer to what this
    /// call did.
    ///
    /// **Whether it may be recorded at all is not decided here.** A second
    /// statement over a standing one is refused by
    /// [`iaam_core::retirement::accept_retirement`], because the rule is about
    /// what the owner has already said and about the clock, and both belong
    /// where they can be tested without a database.
    async fn record_account_retirement(
        &self,
        owner: OwnerId,
        retirement: AccountRetirement,
    ) -> Result<RetirementRevision, AppError>;

    /// Withdraw that statement, returning the account to «he has not said».
    ///
    /// A further revision and not an erasure: a report published at an earlier
    /// revision still names the state that was in force when it was computed.
    async fn withdraw_account_retirement(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<RetirementRevision, AppError>;

    /// Every account the owner or an agent has retracted — declared should
    /// never have existed (`iaam-o0oj`).
    async fn list_account_retractions(&self, owner: OwnerId) -> Result<Vec<AccountId>, AppError>;

    /// Record, or restate, that statement for one account.
    ///
    /// **Whether it may be recorded at all is not decided here.** A second
    /// statement over a standing one, or one over an account carrying a
    /// business fact, is refused by
    /// [`iaam_core::retraction::accept_retraction`], the same split
    /// [`Self::record_account_retirement`]'s own doc comment describes.
    async fn record_account_retraction(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<(), AppError>;

    /// Withdraw that statement, returning the account to standing.
    ///
    /// Not an erasure: the account is recoverable, but nothing here restates
    /// what the account looked like in a report published while the
    /// retraction stood — there was nothing to publish about it, because it
    /// was not in the population at all.
    async fn withdraw_account_retraction(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<(), AppError>;

    /// Every account the owner has stated the transfer partners of.
    async fn list_account_transfer_statements(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<AccountTransferStatementView>, AppError>;

    /// Record, or replace, that statement for one account.
    async fn record_account_transfer_statement(
        &self,
        owner: OwnerId,
        statement: AccountTransferStatementView,
    ) -> Result<(), AppError>;

    /// Record, or replace, several of those statements at once.
    ///
    /// Not a loop over [`Self::record_account_transfer_statement`], and it must
    /// not be implemented as one: that method commits per call, so a failure
    /// part-way through would leave some statements replaced and the rest
    /// standing as they were. Each entry still means exactly what the single
    /// form means — one account's complete enumeration of its partners — and
    /// naming one account inside another's list says nothing about that
    /// account's own. Only the transport is shared.
    async fn record_account_transfer_statements(
        &self,
        owner: OwnerId,
        statements: Vec<AccountTransferStatementView>,
    ) -> Result<(), AppError>;

    /// Withdraw it, returning the account to awaiting the owner's decision.
    async fn clear_account_transfer_statement(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<(), AppError>;

    /// Recorded closure for `(owner, contour, period)`, if any (ALX-5813).
    async fn get_period_close(
        &self,
        owner: OwnerId,
        contour: ContourId,
        period: iaam_core::period_close::Period,
    ) -> Result<Option<iaam_core::period_close::ClosedPeriod>, AppError>;

    /// Closed periods for `(owner, contour)`, newest period first (ALX-5813).
    async fn list_period_closes(
        &self,
        owner: OwnerId,
        contour: ContourId,
    ) -> Result<Vec<iaam_core::period_close::ClosedPeriod>, AppError>;

    /// Records the closure of `(owner, contour, period)` (ALX-5813).
    async fn record_period_close(
        &self,
        owner: OwnerId,
        close: iaam_core::period_close::ClosedPeriod,
    ) -> Result<(), AppError>;

    /// No-activity confirmations for `(owner, contour, period)` (ALX-5813).
    async fn list_no_activity_confirmations(
        &self,
        owner: OwnerId,
        contour: ContourId,
        period: iaam_core::period_close::Period,
    ) -> Result<Vec<iaam_core::period_close::NoActivityConfirmation>, AppError>;

    /// Records or updates a no-activity confirmation for an account and month (ALX-5813).
    async fn record_no_activity_confirmation(
        &self,
        owner: OwnerId,
        confirmation: iaam_core::period_close::NoActivityConfirmation,
    ) -> Result<(), AppError>;

    /// Revokes a no-activity confirmation, returning whether one existed (ALX-5813).
    async fn delete_no_activity_confirmation(
        &self,
        owner: OwnerId,
        contour: ContourId,
        account: AccountId,
        period: iaam_core::period_close::Period,
    ) -> Result<bool, AppError>;

    /// Atomically evaluates all three period-close gates and records the
    /// closure inside one serialized transaction (ALX-5813).
    async fn close_period_atomically(
        &self,
        owner: OwnerId,
        contour: ContourId,
        period: iaam_core::period_close::Period,
        note: Option<String>,
    ) -> Result<crate::scenarios::period_close::ClosePeriodOutcome, AppError>;

    async fn save_snapshot(&self, owner: OwnerId, snapshot: Snapshot) -> Result<(), AppError>;
    async fn load_snapshot(
        &self,
        owner: OwnerId,
        contour: ContourId,
        version: ContourVersion,
        lot_rule: LotRuleVersion,
    ) -> Result<Option<Snapshot>, AppError>;

    /// Read a stored HTTP retry receipt for `(owner, route, key)` without
    /// opening a write transaction.
    async fn request_receipt(
        &self,
        owner: OwnerId,
        route: &str,
        key: &str,
    ) -> Result<Option<RequestReceipt>, AppError>;

    /// Keep the document the facts were parsed from, and name it.
    ///
    /// The returned identifier is the document's, not the caller's proposal:
    /// the same file uploaded twice is one document, and a response that
    /// invented a second identifier would name something that is not on record.
    async fn keep_document(&self, document: DocumentToKeep) -> Result<SourceId, AppError>;

    /// The bytes of the owner's document, by the hash that names it.
    ///
    /// Only the body crosses the port: nothing else about a stored document is
    /// needed to parse it again, and the body is the most sensitive thing this
    /// system holds — a port that returned more of it than a caller needs would
    /// be a wider opening than it has to be.
    ///
    /// `None` means the document was never stored, which the reparse path must
    /// tell apart from a failed read: the first has an answer for the caller.
    async fn load_document_body(
        &self,
        owner: OwnerId,
        document_hash: RawHash,
    ) -> Result<Option<Vec<u8>>, AppError>;

    /// Record the account names one reading of one document could not place.
    ///
    /// **An instance fact, written where the reading happens and nowhere else.**
    /// Nothing was appended to the journal when these names were read — every
    /// record that printed one was refused — so there is no provenance to carry
    /// them and no event to hang them on. They survive here or they survive in
    /// the document's bytes, and recovering them from the bytes means reading
    /// every kept document again, which is a fold this system will not put on
    /// the queue's path.
    ///
    /// The document's whole set is replaced. A later reading of the same
    /// document answers the same question against a directory that has moved,
    /// and two answers side by side with nothing saying which is current is the
    /// staleness this record exists to avoid. An empty list is that statement
    /// too: this reading placed every account the document named.
    async fn record_unresolved_accounts(
        &self,
        owner: OwnerId,
        document_hash: RawHash,
        session: ImportSessionId,
        names: Vec<UnresolvedAccountName>,
    ) -> Result<(), AppError>;

    /// Every account name this instance holds for the owner, in the order each
    /// document first printed it.
    ///
    /// **Whether a name is still unresolved is not stored and is not asked
    /// here.** What comes back is what the documents printed; the caller decides
    /// what is still outstanding by resolving each against the owner's directory
    /// as it now stands, through the one implementation of that tiering. A
    /// stored verdict would say «missing» about an account created an hour
    /// later, and a queue built on it would publish work already done.
    async fn list_unresolved_accounts(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<UnresolvedAccountView>, AppError>;

    /// Who printed each of those names, by the document that printed it.
    ///
    /// The join the reading did not have to do and the queue does
    /// (`iaam-9i83`). It is asked separately from the names themselves because
    /// they answer different questions and a caller wanting one should not pay
    /// for the other: the assessment of an import session wants the names, and
    /// only the queue — which mints the label that scopes a printed identifier —
    /// wants the institution.
    ///
    /// A name whose document this instance no longer keeps is simply absent
    /// here, and the caller learns that as an absence rather than as a guess.
    async fn list_unresolved_account_sources(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<UnresolvedAccountSourceView>, AppError>;

    async fn find_principal(&self, token_hash: String) -> Result<Option<Principal>, AppError>;
    async fn record_token_use(
        &self,
        token_hash: String,
        route: String,
        outcome: String,
    ) -> Result<(), AppError>;

    // --- Import sessions -------------------------------------------------
    //
    // Pre-journal state, and on this port rather than a port of its own. Two
    // reasons, and the first is the architectural one: committing a session
    // writes its events and closes the session, and two ports cannot do that
    // against one connection — the store this port is implemented over
    // serialises every read and write behind one mutex, and splitting the pair
    // across two of them would put a window between them in which the facts are
    // written and the session still looks open.
    //
    // The second is that a new field on `AppServices` has to be written into
    // every struct literal that builds one, including test harnesses this change
    // is not allowed to touch. A design that cannot be installed is the wrong
    // design.

    /// Open a session, or return the open one this import already has.
    ///
    /// `account` is what the declaration resolved to, and it is passed and
    /// stored rather than recovered later: `source` and `import` are one-way
    /// derivations of it, so a session that kept only those could not say
    /// afterwards which account it was declared for. `None` is a session opened
    /// without a declaration, which legitimately holds rows for several
    /// accounts.
    async fn open_import_session(
        &self,
        owner: OwnerId,
        account: Option<AccountId>,
        source: Option<SourceId>,
        import: Option<ImportId>,
    ) -> Result<ImportSessionView, AppError>;

    /// One session of the owner's. `None` means it is not theirs or not there,
    /// and the two are deliberately one answer (§14).
    async fn load_import_session(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<ImportSessionView>, AppError>;

    /// The first answer to a document intake, read before parsing account names.
    async fn import_document_receipt(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        document_hash: RawHash,
    ) -> Result<Option<String>, AppError>;

    /// Everything one session's plan is computed from, as one read.
    ///
    /// The assessment route's door to the same reading the commit takes inside
    /// its transaction, so the plan a caller approves and the plan a commit
    /// writes are computed from one list of reads (see [`ImportPlanReads`]).
    /// `None` when the session is not theirs or not there (§14).
    async fn import_plan_reads(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<ImportPlanReads>, AppError>;

    /// Every session of the owner's, newest first, with how much each holds.
    ///
    /// This is what makes a question outlive the response that carried it.
    ///
    /// The counts come back with the headers rather than through a second call
    /// per session, and that is the difference between a reader that has them
    /// and a reader that does not. Both readers exist: the action queue asks
    /// this to find the imports still under way, and `GET /v1/import-sessions`
    /// publishes the same two numbers so that a caller need not fetch each
    /// session to find out which one is waiting on it.
    async fn list_import_sessions(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<ImportSessionSummaryView>, AppError>;

    /// Add one submitted line, or return the row it already occupies.
    ///
    /// **The row number is the session's own counter, and it is not a line of
    /// any file** (`iaam-f6y4`). It is one more than the highest this session
    /// has issued, so it is the row's position among what the session was
    /// handed, in submission order. Two properties follow and both are relied
    /// on: it is stable across a re-reading, because a line already taken under
    /// the same key returns the row it took rather than being given a second
    /// one; and it counts nothing the session did not take, so a record the
    /// reader refused advances the document's line and not this number.
    ///
    /// A caller wanting the line of the owner's file wants the `locator`
    /// published beside this row when a document is read, not this value. See
    /// decision 0035 §4.
    async fn add_import_observation(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        row_key: Option<String>,
        concluded: bool,
        payload: String,
    ) -> Result<ImportObservationView, AppError>;

    async fn list_import_observations(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Vec<ImportObservationView>, AppError>;

    /// Record the question one row raises, or return the one it already raised.
    async fn record_import_question(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        row: u32,
        asking: NewImportQuestion,
    ) -> Result<ImportQuestionView, AppError>;

    async fn list_import_questions(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Vec<ImportQuestionView>, AppError>;

    /// Record the owner's answer on the question and on the row it is about.
    ///
    /// It takes no rule. The standing rule an answer generalises into is written
    /// through a different port, and naming it here obliged the caller to create
    /// it first — which is how a failure of this call came to leave the owner
    /// holding a rule for an answer no session shows (`iaam-77hk`). What the
    /// answer generalised into is named afterwards, by
    /// [`Self::attach_import_question_rule`].
    async fn answer_import_question(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        answer: String,
    ) -> Result<ImportQuestionView, AppError>;
    /// Withdraw an answer whose standing rule has already been retired.
    ///
    /// The question, its addressed observation, and every observation in this
    /// open session stamped with the same minted rule are reopened in one store
    /// transaction. The rule remains retired and any journal facts from an
    /// earlier commit remain untouched; this operation is only for the
    /// pre-commit session state.
    async fn withdraw_import_answer(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
    ) -> Result<ImportQuestionView, AppError>;

    /// Name the standing rule an already-recorded answer was generalised into.
    ///
    /// Separate from the answer because the rule is a different port's fact; an
    /// answer writes it through [`StoreTx::create_classification_rule`] and names
    /// it here inside the same transaction, so no kill can leave the rule
    /// standing unnamed (ADR 0042 point 1). Refused for a question that is still
    /// open or already names a rule: this may not invent a generalisation for an
    /// unanswered question, and it may not overwrite one.
    async fn attach_import_question_rule(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        rule: String,
    ) -> Result<ImportQuestionView, AppError>;

    /// Stamp the rule one answer minted onto every row that answer settled.
    ///
    /// The observation and not the question, and the two are not alternatives:
    /// commit reads the answer off the **observation**, so the rule has to be
    /// recorded where the answer already is. The question keeps naming the rule
    /// exactly as it did — that is what the assessment shows the owner — and
    /// this is what the fact is written from.
    ///
    /// **`rows` is the row the caller addressed and every row the answer's reach
    /// settled, in one call.** They are one decision of his, and stamping them
    /// one at a time would let a failure split the group between the rows that
    /// name the rule and the rows that do not — leaving «show me everything this
    /// decision did» answering with part of it.
    ///
    /// `version` is the version the rule was **minted** at, and it is passed in
    /// rather than read back at commit. Not because the number could have moved
    /// since: a rule's version is the owner's decision number in sequence, and
    /// an edit retires the rule and writes a new one under a new identifier
    /// rather than raising this one's, so the pair is fixed the moment the rule
    /// is written. It is passed in because the pair is what the answer already
    /// established, and recording it here means the rules port is not consulted
    /// at commit for it at all — so a rule the owner retires between his answer
    /// and the commit cannot take the commit down with it.
    ///
    /// Refused for a row nobody answered and for a row already naming a minted
    /// rule, exactly as [`Self::attach_import_question_rule`] is, and the
    /// refusal takes the whole call with it.
    async fn attach_import_answer_rule(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        rows: &[u32],
        rule: ClassificationRuleId,
        version: u32,
    ) -> Result<(), AppError>;

    /// Record the control figures the session's source printed about itself,
    /// replacing any it printed before for the same account and currency.
    ///
    /// All of a call's sections are written together: a statement's control
    /// section is one thing, and half of it stored would be compared against the
    /// rows as though the source had printed only half.
    async fn state_import_control_figures(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        figures: Vec<ControlSection>,
    ) -> Result<Vec<ControlSection>, AppError>;

    /// The control sections a session holds, in account and currency order.
    ///
    /// The core's own [`ControlSection`] crosses the port rather than a view of
    /// its own, and this is the exception that proves the rule the other views
    /// follow. A view exists where the store's shape and the domain's differ —
    /// a session has a state the transport must not read as the adapter spells
    /// it. Here nothing differs: the store mints nothing, derives nothing and
    /// names nothing of its own, so a view would be `ControlSection` retyped,
    /// and the retyping is where the two could come to disagree about which
    /// figure is the debit side.
    async fn list_import_control_figures(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Vec<ControlSection>, AppError>;

    /// Close a session, committed or abandoned.
    async fn close_import_session(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        state: ImportSessionState,
    ) -> Result<ImportSessionView, AppError>;
}

/// The journal-facing subset of [`Store`].
///
/// Keeping the read scenario on this narrow port makes its two data costs
/// explicit: page payloads and the relation-only correction projection.
#[async_trait]
pub trait JournalStore: Send + Sync {
    async fn list_journal_events(
        &self,
        owner: OwnerId,
        query: JournalQuery,
    ) -> Result<Vec<Event>, AppError>;

    async fn list_journal_event_relations(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<(iaam_core::ids::EventId, Relation)>, AppError>;
}

#[async_trait]
impl<T: Store + ?Sized> JournalStore for T {
    async fn list_journal_events(
        &self,
        owner: OwnerId,
        query: JournalQuery,
    ) -> Result<Vec<Event>, AppError> {
        Store::list_journal_events(self, owner, query).await
    }

    async fn list_journal_event_relations(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<(iaam_core::ids::EventId, Relation)>, AppError> {
        Store::list_journal_event_relations(self, owner).await
    }
}

/// Where a session is in its life, in the port's vocabulary.
///
/// A separate enum rather than the store's, for the reason `Scope` is separate
/// from `TokenScope`: the transport calls the port and must not know about the
/// adapter. Conversion in both directions is an exhaustive `match`, so a fourth
/// state breaks the build rather than silently reading as `Open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSessionState {
    Open,
    Committed,
    Abandoned,
}

impl ImportSessionState {
    /// Wire code. One place, so two routes cannot spell it differently.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Committed => "committed",
            Self::Abandoned => "abandoned",
        }
    }
}

/// A session in a form the transport can return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSessionView {
    pub id: ImportSessionId,
    pub state: ImportSessionState,
    /// The account the declaration named, when it named one.
    ///
    /// `None` on two kinds of session, and the two are not distinguished here
    /// because nothing may treat them differently: a session opened without a
    /// declaration, which holds rows for as many accounts as its export covers,
    /// and one opened before the account was recorded at all. Neither has an
    /// account to check a row against, and neither may be given one after the
    /// fact.
    pub account: Option<AccountId>,
    pub source: Option<SourceId>,
    pub import: Option<ImportId>,
    pub opened_at: String,
    pub closed_at: Option<String>,
}

/// A session in a listing, with how much it holds.
///
/// The header and two counts, and not the rows. The rows are published per row,
/// with what each would become, by the assessment route, which computes them by
/// planning the commit; a second rendering built from the stored observations
/// would be two readings of one session that can disagree. A count cannot
/// disagree with a row about what that row would become.
///
/// Both counts are read in the same store statement as the headers. That is
/// what makes them affordable to every reader of the list — the action queue
/// asks for every session the owner has ever opened — and it is why the queue
/// can tell «this session holds rows and is still open» without a request per
/// session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSessionSummaryView {
    pub session: ImportSessionView,
    /// How many rows the session holds, conclusive and observed together.
    ///
    /// `row_count` and not `rows`, and the suffix carries the same reason it
    /// carries on the wire: a plural noun reads as the list of rows, and an
    /// external client wrote `len(rows)` against such a name twice.
    pub row_count: usize,
    /// How many of its questions are still waiting on the owner.
    pub unanswered: usize,
}

/// What the commit that closed a session answered, as the store keeps it.
///
/// Both halves are opaque here: `revision` is the stamp the commit was planned
/// from and `answer` is the answer it gave, in the application's own
/// vocabulary. The port carries strings rather than the commit's outcome
/// because a receipt is stored and read back unchanged — the store neither
/// mints nor interprets it, exactly as it neither mints nor interprets an
/// observation's payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCommitReceipt {
    /// The revision the commit was planned from, which names the commit a
    /// repeat of it is.
    pub revision: String,
    /// What the commit answered.
    pub answer: String,
}

/// One row a session holds, with the answer the request that wrote it gave.
///
/// The pair is what a repeat of an intake request finds (ADR 0042 point 4): the
/// row carries the command — the payload it was written from — and `receipt` is
/// what the first call answered, in the application's own vocabulary. The port
/// carries it as a string because a receipt is stored and read back unchanged;
/// the store neither mints nor interprets it, exactly as it neither mints nor
/// interprets an observation's payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldImportRow {
    pub row: ImportObservationView,
    /// `None` for a row no request of this build has answered yet.
    pub receipt: Option<String>,
}

/// Everything one session's plan is computed from, read as one thing.
///
/// **One list, because a plan has one reading.** The assessment route
/// publishes a plan and the commit writes one, and the two must be the same
/// function of the same state or the caller approves a plan the commit does not
/// carry out (`iaam-k1xa`). A plan read added to that function is one field
/// here, and both callers see it — the alternative, a second list of reads
/// beside the plan's own, is how the assessment and the commit come to disagree
/// about which journal the rows were judged against.
///
/// It is also what makes the reads happen **inside the commit's transaction**
/// (ADR 0042 point 2): the journal this reads shows what the same work already
/// wrote, and a session changed since the caller read its plan is refused rather
/// than written on a stale reading.
///
/// The owner's accounts appear once, in [`ImportPlanReads::accounts`]. The
/// narrower [`AccountView`] a refusal offers as an answer's candidates is a
/// projection of that same reading rather than a second query: two reads of one
/// table can see two different states, and the candidate list would then offer
/// an account the resolution did not know about.
#[derive(Debug, Clone)]
pub struct ImportPlanReads {
    /// The session as it stands, state included: the commit's refusal for a
    /// closed session and its recognition of a retry both read it here.
    pub session: ImportSessionView,
    pub observations: Vec<ImportObservationView>,
    pub questions: Vec<ImportQuestionView>,
    /// The control figures the source printed about itself, as it printed them.
    pub control_figures: Vec<ControlSection>,
    /// The owner's contours, which decide which of his accounts are in scope.
    pub contours: Vec<ContourView>,
    /// The accounts he has said are outside the scope, with his reason.
    pub exclusions: Vec<AccountScopeExclusionView>,
    /// Names a reading of one of his documents could not place.
    pub unresolved: Vec<UnresolvedAccountView>,
    /// His accounts, with what they declare: what every row is resolved against.
    pub accounts: Vec<AccountDetailView>,
    /// What he has said about which of his accounts money moves between.
    pub transfer_statements: Vec<AccountTransferStatementView>,
    /// His classification rules, retired ones included: the plan reads the
    /// standing ones, and reading them all is what lets a rule retired since
    /// the caller's reading be seen as the change it is.
    pub classification_rules: Vec<ClassificationRuleView>,
    /// The owner's journal through every day, in effective order.
    pub journal: Vec<Event>,
    /// Known instrument kinds from the directory snapshot read beside the journal.
    pub instrument_kinds: std::collections::BTreeMap<InstrumentId, InstrumentKind>,
}

/// One submitted line held in a session.
///
/// `payload` is JSON the store keeps and this layer reads, exactly as a
/// classification rule's matcher is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportObservationView {
    pub row: u32,
    pub row_key: Option<String>,
    /// Whether the caller submitted a conclusion rather than an observation.
    pub concluded: bool,
    pub payload: String,
    pub answer: Option<String>,
    /// The standing rule this row's own answer minted, where it minted one.
    ///
    /// What tells the commit that a row settled by his answer belongs to the
    /// group that answer's rule files, rather than to no rule at all. `None`
    /// covers three different rows and claims nothing about which: one nobody
    /// answered, one whose answer generalised into nothing, and one recorded
    /// before the columns existed. Nothing is back-filled, so silence here is
    /// silence.
    pub answer_rule: Option<AnswerRule>,
}

/// The standing rule an answer minted, and the version it was minted at.
///
/// **One value, never two independent `Option`s.** `iaam-r0qk` is the
/// precedent: a rule held as something a caller can get half-right — an
/// identifier with no version, a version naming no rule — is a state with no
/// truthful answer to give about it. The pair makes it unrepresentable.
///
/// The version is the one that stood when the rule was minted, which is what
/// the fact records — and it is the only version that rule will ever carry. A
/// version is the owner's decision number in sequence, and an edit retires the
/// rule and writes a new one under a new identifier and the next number, so the
/// pair cannot drift from what the answer established. Carrying it is therefore
/// not a guard against drift: it is what lets a reader say which decision of his
/// filed the row without going to the rules at all, including after that rule
/// has been retired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnswerRule {
    pub rule: ClassificationRuleId,
    pub version: u32,
}

/// A question about to be written: its typed form, its alternatives, its wording.
///
/// The three travel together because they are one question. Passed separately
/// they are three strings whose order a caller can get wrong, and two of them
/// are JSON while the third is prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewImportQuestion {
    pub question: String,
    pub alternatives: String,
    pub prompt: String,
}

/// One question put to the owner about one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportQuestionView {
    pub id: ImportQuestionId,
    pub session: ImportSessionId,
    pub row: u32,
    pub question: String,
    pub alternatives: String,
    pub prompt: String,
    pub asked_at: String,
    pub answered_at: Option<String>,
    pub answer: Option<String>,
    pub rule: Option<String>,
}

impl ImportQuestionView {
    /// Whether the owner has answered it.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.answered_at.is_none()
    }
}
/// Source response after applying the transport policy.
///
/// The transport returns the body without parsing it: the character encoding and format are known by
/// `iaam-market`, while the hash links observation rows to the original response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub raw_hash: String,
}

/// Outgoing HTTP.
///
/// The port is generic, not «market-specific»: `HttpRequest` itself specifies the request host
/// through its `Destination`, and the market was merely the first to use this port.
/// Naming it after its first user would force every
/// the next one either to lie in the failure message, or to introduce another identical
/// port.
///
/// The port allows scenarios to be tested against frozen responses without network access.
/// `HttpRequest` describes a request, rather than an action; only the
/// `iaam-app` adapter sends it.
#[async_trait]
pub trait OutboundHttp: Send + Sync {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError>;
}
/// Explicit failure on manual invocation without a configured HTTP adapter.
pub struct UnavailableOutboundHttp;

#[async_trait]
impl OutboundHttp for UnavailableOutboundHttp {
    async fn send(&self, _request: HttpRequest) -> Result<OutboundResponse, AppError> {
        Err(AppError::NotConfigured {
            what: "outbound HTTP transport",
        })
    }
}

/// Dictionary of channel operation types.
///
/// A separate port, rather than a `Store` method: the dictionary is read and populated
/// by entirely different scenarios from those that use the event log, and putting them
/// in one trait would mean granting access to the log together with access
/// to the reference data.
#[async_trait]
pub trait BrokerDictionary: Send + Sync {
    /// The complete channel dictionary: source code -> type name.
    async fn operation_kinds(
        &self,
        broker: &BrokerCode,
    ) -> Result<std::collections::BTreeMap<String, String>, AppError>;
}

/// Failure when the dictionary is not wired in.
pub struct UnavailableBrokerDictionary;

#[async_trait]
impl BrokerDictionary for UnavailableBrokerDictionary {
    async fn operation_kinds(
        &self,
        _broker: &BrokerCode,
    ) -> Result<std::collections::BTreeMap<String, String>, AppError> {
        Err(AppError::NotConfigured {
            what: "channel operation type dictionary",
        })
    }
}

/// A clock. A port, rather than `OffsetDateTime::now_utc()` inside a scenario:
/// otherwise a report «for today» cannot be reproduced in a test.
pub trait Clock: Send + Sync {
    fn today(&self) -> Date;
}

/// Provisioned access as shown to its owner.
///
/// There is no token or ciphertext here, nor can there be: what the port
/// does not return, the transport cannot expose externally through either a response or a log (§14).
/// The creation and revocation times are storage strings: there is one clock for
/// the whole storage crate, and reconstructing them as a type at the boundary would mean
/// introducing a second clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerAccessView {
    pub id: Uuid,
    pub broker: String,
    /// Broker environment: production or sandbox. It is deliberately part of the response —
    /// the access list should make clear where the system connects.
    pub environment: String,
    pub scope: String,
    pub created_at: String,
    pub revoked_at: Option<String>,
}

/// A category group shown to its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryGroupView {
    pub id: CategoryGroupId,
    pub title: String,
    pub retired_at: Option<String>,
    /// Whether the group holds income categories rather than spending ones.
    pub is_income: bool,
}

/// A category shown to its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryView {
    pub id: CategoryId,
    pub group: CategoryGroupId,
    pub title: String,
    pub retired_at: Option<String>,
}

/// A stored category rule shown to its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryRuleView {
    pub id: CategoryRuleId,
    pub version: u32,
    pub matcher: CategoryMatcher,
    pub category: CategoryId,
    pub valid_from: Option<Date>,
    pub valid_to: Option<Date>,
    pub created_at: String,
    pub retired_at: Option<String>,
    pub replaces: Option<CategoryRuleId>,
}
/// A category rule to create or amend through the category port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryRuleUpsert {
    pub matcher: CategoryMatcher,
    pub category: CategoryId,
    pub valid_from: Option<Date>,
    pub valid_to: Option<Date>,
}

/// Port for the owner's living category reference and rules.
#[async_trait]
pub trait CategoryStore: Send + Sync {
    async fn create_group(
        &self,
        owner: OwnerId,
        title: String,
        is_income: bool,
    ) -> Result<CategoryGroupView, AppError>;
    async fn list_groups(&self, owner: OwnerId) -> Result<Vec<CategoryGroupView>, AppError>;
    async fn retire_group(&self, owner: OwnerId, id: CategoryGroupId) -> Result<(), AppError>;
    async fn list_categories(&self, owner: OwnerId) -> Result<Vec<CategoryView>, AppError>;
    async fn create_category(
        &self,
        owner: OwnerId,
        group: CategoryGroupId,
        title: String,
    ) -> Result<CategoryView, AppError>;
    async fn retire_category(&self, owner: OwnerId, id: CategoryId) -> Result<(), AppError>;
    async fn list_category_rules(&self, owner: OwnerId) -> Result<Vec<CategoryRuleView>, AppError>;
    async fn create_category_rule(
        &self,
        owner: OwnerId,
        rule: CategoryRuleUpsert,
        replaces: Option<CategoryRuleId>,
    ) -> Result<CategoryRuleView, AppError>;
    async fn retire_category_rule(
        &self,
        owner: OwnerId,
        id: CategoryRuleId,
    ) -> Result<(), AppError>;

    /// Recomputes the owner's `event_category_assignments` projection from
    /// the journal and the currently active rules, and returns how many
    /// events came out decomposed.
    ///
    /// A rule create, edit or retirement can change what any past event in
    /// the journal decomposes to, not only a newly appended one, so the
    /// scenario that changed the rule set calls this once the change is
    /// stored (spec §4.7). This is the only rebuild trigger the application
    /// layer owns: an appended event gets its own row without a rebuild,
    /// through the store's write path.
    async fn rebuild_category_index(&self, owner: OwnerId) -> Result<u32, AppError>;

    async fn put_event_category_split(
        &self,
        owner: OwnerId,
        event: EventId,
        currency: CurrencyCode,
        lines: Vec<CategorySplitLine>,
    ) -> Result<(), AppError>;

    async fn get_event_category_split(
        &self,
        owner: OwnerId,
        event: EventId,
    ) -> Result<Option<EventCategorySplitView>, AppError>;

    async fn delete_event_category_split(
        &self,
        owner: OwnerId,
        event: EventId,
    ) -> Result<bool, AppError>;

    async fn list_event_category_splits(
        &self,
        owner: OwnerId,
    ) -> Result<std::collections::BTreeMap<EventId, Vec<CategorySplitLine>>, AppError>;
}

/// Persisted analytical category split for one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventCategorySplitView {
    pub event: EventId,
    pub currency: CurrencyCode,
    pub lines: Vec<CategorySplitLine>,
}

/// A stored rule in a form the transport can return.
///
/// `matcher` and `outcome` are the classifier's own domain values, not their
/// serialisation: the store holds `RuleMatcher`'s seven conditions and
/// `Classification`'s tagged outcome as typed columns (spec §4.6), and
/// nothing about them is opaque any more. A caller that needs a wire form —
/// the server's DTO layer — converts at that boundary; this port stops one
/// layer short of it on purpose, so the domain vocabulary is not pushed into
/// the wire contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassificationRuleView {
    pub id: uuid::Uuid,
    pub version: u32,
    pub matcher: RuleMatcher,
    pub outcome: Classification,
    pub created_at: String,
    pub retired_at: Option<String>,
    pub replaces: Option<uuid::Uuid>,
}

/// Port for historical classification rules.
#[async_trait]
pub trait ClassificationRuleStore: Send + Sync {
    async fn list_rules(&self, owner: OwnerId) -> Result<Vec<ClassificationRuleView>, AppError>;
    async fn create_rule(
        &self,
        owner: OwnerId,
        matcher: RuleMatcher,
        outcome: Classification,
        replaces: Option<uuid::Uuid>,
    ) -> Result<ClassificationRuleView, AppError>;
    async fn retire_rule(&self, owner: OwnerId, id: uuid::Uuid) -> Result<(), AppError>;
}

/// Broker environment in the port's vocabulary.
///
/// A separate enum, rather than an `iaam-broker` type: the transport calls the port
/// and must not know about the adapter — as already done for scopes
/// (`Scope` in the port versus `BrokerScope` in the broker). The gateway address
/// is not included here: it is a property of the adapter that connects to this environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerEnvironment {
    Prod,
    Sandbox,
}

impl BrokerEnvironment {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Prod => "prod",
            Self::Sandbox => "sandbox",
        }
    }
}

/// Broker access store.
///
/// A separate port, rather than a `Store` method: provisioning access requires an encryption key
/// that the fact store does not and must not have.
///
/// The token is accepted as a `Zeroizing<String>`, rather than a `String`: in plaintext
/// it exists only until encryption and is zeroed on drop. An ordinary
/// string would leave it in freed process memory.
#[async_trait]
pub trait BrokerVault: Send + Sync {
    /// Provision access. Returns the record identifier — the access is
    /// revoked using it. The token itself is not returned: what the caller has not
    /// received, they cannot expose externally.
    async fn add_access(
        &self,
        owner: OwnerId,
        broker: String,
        environment: BrokerEnvironment,
        token: Zeroizing<String>,
    ) -> Result<BrokerAccessView, AppError>;

    /// All access records belonging to the owner, including revoked ones: «when the system
    /// stopped contacting the broker» is a question that
    /// needs an answer.
    async fn list_access(&self, owner: OwnerId) -> Result<Vec<BrokerAccessView>, AppError>;

    /// Revoke access. Not deletion: a revoked token remains part of the history.
    async fn revoke_access(&self, owner: OwnerId, id: Uuid) -> Result<(), AppError>;
}

/// Who to treat as the owner when none was named explicitly.
///
/// The owner identifier is never printed — when a token is issued,
/// only the token itself is sent out, — and the user has nowhere to obtain it from.
/// Therefore the system identifies the sole owner itself. The type belongs to
/// the port, not the store: otherwise the transport would learn about SQLite through
/// the return value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoleOwner {
    /// No token has been issued yet: the instance is unassigned.
    None,
    Single(OwnerId),
    /// There are multiple owners. For a single-user system, these are
    /// signs of corruption, not a state: the system must not choose for the user.
    Several,
}

/// A freshly issued token.
///
/// The token itself is an **ordinary** `String` here, not `Zeroizing`: it is issued
/// to be placed in the response body, and the path to the socket still
/// passes through serialisation buffers that cannot be zeroed.
/// A zeroing wrapper would promise a guarantee that this path cannot provide;
/// the broker token is different, as it is never returned externally.
/// Shown **once**: only the hash remains in the database.
#[derive(Clone)]
pub struct IssuedToken {
    pub id: Uuid,
    pub token: String,
    pub label: String,
    pub scope: Scope,
}

/// Manual `Debug`: a derived implementation would expose the token in the very first log,
/// and the log is what outlives the process.
impl std::fmt::Debug for IssuedToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedToken")
            .field("id", &self.id)
            .field("token", &"<hidden>")
            .field("label", &self.label)
            .field("scope", &self.scope)
            .finish()
    }
}

/// An issued token in the form shown to its owner.
///
/// Neither the token nor its hash is present here or can be: the hash is all that
/// needs to be inserted into a lookup query for the system to recognise
/// the bearer as its own. What the port did not return, the transport cannot
/// expose externally in either a response or a log (§14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenView {
    pub id: Uuid,
    pub label: String,
    pub scope: Scope,
    pub created_at: String,
    /// Time of revocation. `None` — the token is active.
    pub revoked_at: Option<String>,
}

/// Token management.
///
/// A separate port, not methods on `Store`: `Store` reads and writes portfolio facts,
/// while this port grants and revokes rights to them. Combining them
/// would mean that anyone allowed to read the ledger would also gain
/// the ability to issue themselves a second token.
///
/// **Token issuance exists only here.** It used to live in the composition root,
/// but the route would need its own; two implementations of «random
/// bytes, hash into the database, token out» silently diverge and produce tokens
/// of different strengths, while the weak one looks exactly like the strong one.
#[async_trait]
pub trait TokenAdmin: Send + Sync {
    /// The owner, if there is only one in the system.
    ///
    /// Needed both for assigning the instance (an owner already exists — there is
    /// nothing to assign) and for issuing a token from the console (a token must not
    /// be issued to a second owner).
    async fn sole_owner(&self) -> Result<SoleOwner, AppError>;

    /// Claim an unclaimed instance: create its owner and issue that owner's
    /// first token, in the clear **once**, exactly as `issue_token` does.
    ///
    /// **Deciding that the instance is unclaimed and creating the token are one
    /// operation, not two.** A caller that asked `sole_owner` and then issued
    /// would leave a window in which a second console process sees the same
    /// empty instance and creates a second owner with an unrelated portfolio —
    /// a race that has happened before (ADR-0003). Nothing in the schema
    /// prevents it, so the implementation must, under a write transaction it
    /// holds across both steps.
    ///
    /// An already-claimed instance is refused with `AppError::Conflict`. That
    /// is not a storage failure and retrying will not fix it: a second owner
    /// token comes from `issue_token`.
    async fn claim_owner(&self, label: String) -> Result<IssuedToken, AppError>;

    /// Issue a token. Returns it in the clear **once**: the database
    /// retains the hash, and there is nowhere to retrieve the token from a second time.
    async fn issue_token(
        &self,
        owner: OwnerId,
        label: String,
        scope: Scope,
    ) -> Result<IssuedToken, AppError>;

    /// All of the owner's tokens, including revoked ones: «when the token stopped
    /// granting access» is a question that needs an answer.
    async fn list_tokens(&self, owner: OwnerId) -> Result<Vec<TokenView>, AppError>;

    /// Revoke a token. Not deletion: a revoked token remains part of the history.
    /// Someone else's and a non-existent one deliberately produce the same denial (§14).
    async fn revoke_token(&self, owner: OwnerId, id: Uuid) -> Result<(), AppError>;
}

/// Why the broker request failed.
///
/// The type belongs to the port, not the adapter: otherwise the use case would learn about
/// HTTP and the specific broker through the return value.
///
/// No variant contains a token: the error message is what will
/// definitely be written to the log (§14).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrokerError {
    #[error("access to broker {broker} has not been configured")]
    NoAccess { broker: String },
    #[error("access to broker {broker} has been configured with permissions other than read-only")]
    ScopeNotReadOnly { broker: String },
    #[error("broker {broker} rejected the request: {detail}")]
    Refused { broker: String, detail: String },
    /// The broker failed transiently and went on failing: worth asking again,
    /// after `retry_after` when the gateway knows how long that is.
    ///
    /// Typed rather than left in `detail`, because the caller that has to wait
    /// is a machine reading a header, not a person reading a sentence.
    #[error("broker {broker} is unavailable: {detail}")]
    Unreachable {
        broker: String,
        detail: String,
        retry_after: Option<std::time::Duration>,
    },
    /// This sync spent every broker transport attempt it is allowed.
    #[error(
        "broker {broker} request ceiling of {ceiling} attempts reached; the range is too long for one sync; narrow it and sync again"
    )]
    RequestCeiling { broker: String, ceiling: u32 },
    #[error("response from broker {broker} could not be parsed: {detail}")]
    Unparsable { broker: String, detail: String },
    #[error("the {broker} adapter reached a state it excludes: {detail}")]
    Adapter { broker: String, detail: String },
}

impl BrokerError {
    /// The stable code a log line prints instead of the whole error.
    ///
    /// `Refused` and `Unparsable` carry a detail the broker wrote — its refusal
    /// body, its answer — and a daily pass that printed it would put a
    /// destination's words in the log. The code names the kind of failure; the
    /// detail stays where the caller needs it: in the refusal a row is set
    /// aside with.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoAccess { .. } => "no_access",
            Self::ScopeNotReadOnly { .. } => "scope_not_read_only",
            Self::Refused { .. } => "refused",
            Self::Unreachable { .. } => "unreachable",
            Self::RequestCeiling { .. } => "request_ceiling",
            Self::Unparsable { .. } => "unparsable",
            Self::Adapter { .. } => "adapter",
        }
    }
}

/// A channel operation that cannot be accepted into the journal.
///
/// The original JSON is preserved without conversion to another domain type:
/// the caller must be able to explain the discrepancy using the fields
/// in the broker's response.
#[derive(Debug, Clone, PartialEq)]
pub struct Quarantined {
    pub raw: Value,
    pub reason: String,
    pub dimensions: std::collections::BTreeSet<Dimension>,
}

/// A full repayment whose source reports zero units, not a position size.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingFullRedemption {
    /// Own-handle evidence for diagnostics; the catalogue flag governs derivation.
    pub blocked_tca_flag: bool,
    /// Exact units named by a paired withdrawal, not an inferred arrival.
    pub withdrawn_quantity: Option<iaam_core::money::Quantity>,
    pub withdrawal_operation_id: Option<String>,
    /// Date of the paired withdrawal, a bound rather than an acquisition date.
    pub withdrawal_date: Option<Date>,
    pub account: AccountId,
    pub instrument: InstrumentId,
    pub compensation: iaam_core::money::Money,
    pub effective_date: Date,
    /// Cash posting date supplied by the broker adapter when supported.
    pub cash_posted: Option<Date>,
    pub idempotency_key: String,
    pub source_operation_id: String,
    pub raw: String,
}

/// Result of retrieving a page of broker-channel operations.
///
/// Rejected rows are not lost: they are separated from accepted operations, but
/// reach the caller together with the reason and original JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedOperations {
    /// A trade requiring settlement evidence falls outside the requested interval.
    pub has_out_of_interval_trade: bool,
    /// Idempotency keys of executions whose payment was confirmed by the report.
    pub report_backed_fills: std::collections::BTreeSet<String>,
    /// T-Invest orders with a stated total and a complete set of executions.
    pub fill_commission_orders: Vec<FillCommissionOrder>,
    pub accepted: Vec<SubmittedOperation>,
    pub journal: Vec<iaam_ingest::SubmittedJournalEvent>,
    pub pending_redemptions: Vec<PendingFullRedemption>,
    pub quarantined: Vec<Quarantined>,
}

/// Transient evidence from a single T-Invest sync. The journal does not
/// encode where each execution's commission came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillCommissionOrder {
    pub broker_account: String,
    pub source_prefix: String,
    pub idempotency_prefix: String,
    pub total: iaam_core::money::Money,
    pub fills: Vec<FillCommissionEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillCommissionEvidence {
    /// The escaped execution ID following either key prefix.
    pub key_suffix: String,
    pub price: iaam_core::money::CalcMoney,
    pub quantity: iaam_core::money::Quantity,
    /// An explicit report commission, including zero. Absent means allocated.
    pub reported_commission: Option<iaam_core::money::CalcMoney>,
}

/// What a channel's portfolio answer describes.
///
/// A channel that can only report its present holdings must say so rather
/// than accept a date it will ignore: the caller records the answer as a
/// fact, and a fact dated by the question rather than by the answer is
/// false.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortfolioAsOf {
    /// The channel answered for the date that was requested.
    Requested,
    /// The channel reports its current portfolio, whatever was requested.
    Current,
    /// A present-tense observation, never a claim about a daily close.
    Observation,
}

/// Portfolio claims together with the date semantics of the answer.
///
/// `refused` carries the rows a channel reported that could not become a
/// claim at all — two portfolio rows naming one instrument, refused as a
/// pair rather than summed (`iaam-xep0`, T4) — exactly as `quarantined`
/// carries an operation `parse_operations` could not accept. `claims` still
/// carries every other instrument's answer: a refused pair withholds an
/// opinion about the instruments it names, not about the rest of the
/// snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct PortfolioSnapshot {
    pub as_of: PortfolioAsOf,
    pub claims: Vec<ControlClaim>,
    pub refused: Vec<Quarantined>,
    /// The positions the channel stated, with the fields a claim cannot carry:
    /// the broker's current price, its accrued coupon, its blocked flag and
    /// its blocked lots (`iaam-xzz5.8`, `iaam-xzz5.11`). A row refused as a
    /// duplicate appears in `refused` and not here: publishing it would be
    /// the opinion the refusal withholds.
    pub positions: Vec<PortfolioPositionObservation>,
    /// The instant the transport first saw this answer, live or from the
    /// response cache. Where `observed_on` keeps the day, this keeps the
    /// moment a reader needs to say how old the snapshot is; `None` when the
    /// transport gave no moment.
    pub observed_at: Option<std::time::SystemTime>,
    /// The UTC date of the answer's own observation moment: the day the
    /// transport first saw this answer, live or from the response cache.
    /// A `Current` portfolio dated by it rather than by the sync's clock
    /// keeps the date the answer truly carries, so a snapshot fetched
    /// yesterday and served from the cache today is still dated yesterday
    /// (`iaam-vg8te.1.1`). `None` when the transport gave no moment. This
    /// is gateway receipt, not a position-effective date.
    pub observed_on: Option<Date>,
    /// Broker-certified quantity coordinate. Gateway receipts and cache hits
    /// do not supply this proof. The channel also attests settlement and units
    /// are comparable to the journal's trade-date quantity dimension.
    pub position_time: Option<PortfolioPositionTime>,
}

/// The broker-effective cut or original certified observation window.
pub use iaam_core::reconciliation::position_observation::PositionTime as PortfolioPositionTime;

/// One portfolio position as the broker stated it, before this system has an
/// opinion about its value.
///
/// A `ControlClaim::PositionQuantity` carries one number because the
/// reconciliation compares one; a reader of what the broker reported needs
/// more than that number and must not have it folded into the claim. This is
/// the shape the sync stores beside the journal (`iaam-xzz5.8`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortfolioPositionObservation {
    pub instrument: iaam_core::ids::InstrumentId,
    /// `instrumentType` from the answer, uninterpreted.
    pub instrument_type: Option<String>,
    pub quantity: iaam_core::money::Quantity,
    pub quantity_lots: Option<iaam_core::money::Quantity>,
    /// The broker's blocked flag; `None` when the answer did not state one.
    pub blocked: Option<bool>,
    pub blocked_lots: Option<iaam_core::money::Quantity>,
    /// The broker's price for one instrument and its accrued coupon, in the
    /// precision and currency the answer stated.
    pub current_price: Option<iaam_core::money::PerUnitAmount>,
    pub accrued_coupon: Option<iaam_core::money::PerUnitAmount>,
}

/// Leave the last second of a sync to its result, not optional diagnostics.
pub(crate) const BROKER_DIAGNOSTIC_RESERVE: std::time::Duration = std::time::Duration::from_secs(1);

/// Limits shared by every broker request made for one synchronization.
///
/// A sync constructs this once: discovery, retries, operation pages and the
/// portfolio all see the same deadline and transport-attempt allowance.
#[derive(Debug, Clone, Copy)]
pub struct BrokerRequestContext<'a> {
    pub deadline: Option<std::time::Instant>,
    pub allowance: &'a RequestAllowance,
    /// Recorded facts available to skip redundant broker enrichment.
    pub known: &'a [iaam_ingest::dedup::KnownRecord],
}

/// Broker channel: a second way to obtain the same data.
///
/// It exists to ensure independence (§10.3): a match between the parsed
/// report and the API response is basis 3, and only this gives
/// `accepted_independent` for real data. Therefore, **the implementation
/// of this port does not share parsing code with report parsers**: a shared
/// normalisation function would distort both sides with the same error, and
/// the reconciliation would not detect it.
///
/// Only read access is requested from the broker. There is no method here
/// that sends anything to the broker, nor will there ever be one (§14).
#[async_trait]
pub trait BrokerChannel: Send + Sync {
    /// This operation stream needs MOEX's exchange-day quantity processing.
    fn uses_moex_splits(&self) -> bool {
        false
    }

    /// The accounts this access sees at the broker, with metadata supplied by the
    /// broker's own account listing (`iaam-xzz5.3.2`).
    ///
    /// What a sync without a stored binding asks before it can name an
    /// account to the broker at all: exactly one number means the binding can
    /// be recorded, several mean the owner must bind one, none mean the
    /// access sees nothing. The channel reads them, and never chooses
    /// between them.
    async fn fetch_accounts(
        &self,
        context: BrokerRequestContext<'_>,
    ) -> Result<Vec<BrokerAccountDescription>, BrokerError>;

    /// Include optional metadata that requires additional account-only reads.
    /// Sync uses discovery alone so metadata availability cannot change its refusal.
    async fn fetch_account_descriptions(
        &self,
        context: BrokerRequestContext<'_>,
    ) -> Result<Vec<BrokerAccountDescription>, BrokerError> {
        self.fetch_accounts(context).await
    }

    /// Account operations for an interval: accepted and sent to quarantine.
    ///
    /// `account` names the owner's account in *this* system — it is what the
    /// returned submissions carry. `broker_account` is the broker's own
    /// number for it, resolved from a stored binding or the access's single
    /// account, and it is what the broker is asked for: no live broker
    /// recognises our identifier (`iaam-xzz5.3.2`). `context` carries the
    /// whole sync's deadline and allowance: no request starts, and no wait for
    /// one runs, past the deadline, while every transport attempt spends the
    /// same allowance. A channel that reaches either limit answers with its
    /// typed refusal.
    async fn fetch_operations(
        &self,
        account: AccountId,
        broker_account: &str,
        from: Date,
        to: Date,
        context: BrokerRequestContext<'_>,
    ) -> Result<ParsedOperations, BrokerError>;

    /// Best-effort diagnostics after a position refusal. No journal or parsing
    /// decision may depend on this hook; adapters without diagnostics do nothing.
    async fn diagnose_instruments(
        &self,
        _instruments: &[InstrumentId],
        _broker_account: &str,
        _period: (Date, Date),
        _context: BrokerRequestContext<'_>,
    ) {
    }

    /// Best-effort diagnostics for paired fund redemptions whose units never
    /// arrived. No journal or parsing decision may depend on this hook.
    async fn diagnose_missing_fund_units(
        &self,
        _instruments: &[InstrumentId],
        _account: &str,
        _period: (Date, Date),
        _context: BrokerRequestContext<'_>,
    ) {
    }

    /// Portfolio claims for the requested account and their date semantics.
    ///
    /// Returns the source's assertions, not a calculation: the values calculated
    /// from the journal are subsequently reconciled against them. The two
    /// account halves are [`Self::fetch_operations`]'s, and so is the
    /// reasoning. `context` is the whole sync's, as for `fetch_operations`.
    async fn fetch_portfolio(
        &self,
        account: AccountId,
        broker_account: &str,
        at: Date,
        context: BrokerRequestContext<'_>,
    ) -> Result<PortfolioSnapshot, BrokerError>;

    /// Exactly how the data was obtained. The parser version and absence
    /// of a document are what the channel's independence is derived from.
    /// Scope guaranteed for source operation identifiers from this channel.
    fn identity_scope(&self) -> IdentityScope;
    fn channel(&self) -> SourceChannel;

    /// Whether the identical rows of one calendar day come back in one order,
    /// whatever window contains that day, so the n-th such row of a day is the
    /// same row in every answer (ADR 0042 point 4).
    ///
    /// A row that names neither a source identifier nor a key of its own has no
    /// identity to be recognised by, and a repeat of the answer that carried it
    /// would record it again. The one identity ADR 0042 allows such a row is
    /// derived from its content and its occurrence inside a statement boundary,
    /// and only a channel that states that the order holds may have one
    /// (`iaam_ingest::dedup::stamp_statement_row_keys`). The answer is `false`
    /// by default, and a channel that cannot promise the order must leave the
    /// default: its keyless rows then stay §10.6's hint for the owner to settle
    /// instead of a key this system guessed.
    ///
    /// Both channels this repository ships name every row, so both keep the
    /// default; a channel whose access prints a statement without identifiers
    /// answers `true` only when its order is a fact about its own statement.
    fn same_day_rows_keep_their_order(&self) -> bool {
        false
    }
}
/// Broker channel creation: the factory opens one channel per call, so one
/// channel instance is one synchronisation's scope (the sync routes open
/// it, run `sync_broker` against it, and drop it).
///
/// `open` takes the factory by its `Arc` because a channel is handed the
/// factory's own ports — the Finam channel resolves symbols against the
/// instrument directory the adapter also serves — and an `Arc<dyn ...>`
/// of the same value is the only way to share it.
#[async_trait]
pub trait BrokerChannelFactory: Send + Sync {
    async fn open(
        self: Arc<Self>,
        owner: OwnerId,
        broker: &str,
    ) -> Result<Arc<dyn BrokerChannel>, AppError>;
}

/// Explicit stub for the composition point when no adapter is configured.
pub struct UnavailableBrokerChannelFactory;

#[async_trait]
impl BrokerChannelFactory for UnavailableBrokerChannelFactory {
    async fn open(
        self: Arc<Self>,
        _owner: OwnerId,
        _broker: &str,
    ) -> Result<Arc<dyn BrokerChannel>, AppError> {
        Err(AppError::NotConfigured {
            what: "broker channel",
        })
    }
}

/// Explicit rules-port stub for test builds without a rules store.
pub struct UnavailableClassificationRuleStore;

#[async_trait]
impl ClassificationRuleStore for UnavailableClassificationRuleStore {
    async fn list_rules(&self, _owner: OwnerId) -> Result<Vec<ClassificationRuleView>, AppError> {
        Err(AppError::NotConfigured {
            what: "classification rules",
        })
    }

    async fn create_rule(
        &self,
        _owner: OwnerId,
        _matcher: RuleMatcher,
        _outcome: Classification,
        _replaces: Option<uuid::Uuid>,
    ) -> Result<ClassificationRuleView, AppError> {
        Err(AppError::NotConfigured {
            what: "classification rules",
        })
    }

    async fn retire_rule(&self, _owner: OwnerId, _id: uuid::Uuid) -> Result<(), AppError> {
        Err(AppError::NotConfigured {
            what: "classification rules",
        })
    }
}

/// Explicit category-port stub for builds without a category store.
pub struct UnavailableCategoryStore;

#[async_trait]
impl CategoryStore for UnavailableCategoryStore {
    async fn create_group(
        &self,
        _owner: OwnerId,
        _title: String,
        _is_income: bool,
    ) -> Result<CategoryGroupView, AppError> {
        Err(AppError::NotConfigured { what: "categories" })
    }
    async fn list_groups(&self, _owner: OwnerId) -> Result<Vec<CategoryGroupView>, AppError> {
        Err(AppError::NotConfigured { what: "categories" })
    }

    async fn retire_group(&self, _owner: OwnerId, _id: CategoryGroupId) -> Result<(), AppError> {
        Err(AppError::NotConfigured { what: "categories" })
    }

    async fn list_categories(&self, _owner: OwnerId) -> Result<Vec<CategoryView>, AppError> {
        Err(AppError::NotConfigured { what: "categories" })
    }

    async fn create_category(
        &self,
        _owner: OwnerId,
        _group: CategoryGroupId,
        _title: String,
    ) -> Result<CategoryView, AppError> {
        Err(AppError::NotConfigured { what: "categories" })
    }

    async fn retire_category(&self, _owner: OwnerId, _id: CategoryId) -> Result<(), AppError> {
        Err(AppError::NotConfigured { what: "categories" })
    }

    async fn list_category_rules(
        &self,
        _owner: OwnerId,
    ) -> Result<Vec<CategoryRuleView>, AppError> {
        Ok(Vec::new())
    }

    async fn create_category_rule(
        &self,
        _owner: OwnerId,
        _rule: CategoryRuleUpsert,
        _replaces: Option<CategoryRuleId>,
    ) -> Result<CategoryRuleView, AppError> {
        Err(AppError::NotConfigured {
            what: "category rules",
        })
    }

    async fn retire_category_rule(
        &self,
        _owner: OwnerId,
        _id: CategoryRuleId,
    ) -> Result<(), AppError> {
        Err(AppError::NotConfigured {
            what: "category rules",
        })
    }

    async fn rebuild_category_index(&self, _owner: OwnerId) -> Result<u32, AppError> {
        Err(AppError::NotConfigured {
            what: "category rules",
        })
    }

    async fn put_event_category_split(
        &self,
        _owner: OwnerId,
        _event: EventId,
        _currency: CurrencyCode,
        _lines: Vec<CategorySplitLine>,
    ) -> Result<(), AppError> {
        Err(AppError::NotConfigured {
            what: "category splits",
        })
    }

    async fn get_event_category_split(
        &self,
        _owner: OwnerId,
        _event: EventId,
    ) -> Result<Option<EventCategorySplitView>, AppError> {
        Err(AppError::NotConfigured {
            what: "category splits",
        })
    }

    async fn delete_event_category_split(
        &self,
        _owner: OwnerId,
        _event: EventId,
    ) -> Result<bool, AppError> {
        Err(AppError::NotConfigured {
            what: "category splits",
        })
    }

    async fn list_event_category_splits(
        &self,
        _owner: OwnerId,
    ) -> Result<std::collections::BTreeMap<EventId, Vec<CategorySplitLine>>, AppError> {
        Err(AppError::NotConfigured {
            what: "category splits",
        })
    }
}

/// System clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn today(&self) -> Date {
        time::OffsetDateTime::now_utc().date()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_only_scope_may_neither_submit_nor_administer() {
        // The token scope is a safety barrier, not a hint.
        // Conflated values produce either a reader that writes to the journal,
        // or the owner, who cannot do anything.
        assert!(Scope::Owner.may_submit());
        assert!(Scope::Agent.may_submit());
        assert!(!Scope::ReadOnly.may_submit());

        assert!(Scope::Owner.may_administer());
        assert!(
            !Scope::Agent.may_administer(),
            "the agent submits operations, but does not manage tokens (§14)"
        );
        assert!(!Scope::ReadOnly.may_administer());
    }

    #[test]
    fn every_scope_has_a_distinct_machine_readable_code() {
        assert_eq!(Scope::Owner.code(), "owner");
        assert_eq!(Scope::Agent.code(), "agent");
        assert_eq!(Scope::ReadOnly.code(), "read_only");
    }

    /// The queue logs a broker error by this code instead of its sentence: a
    /// refusal carries the destination's own words, and those must not reach
    /// the operator's log. Every variant therefore answers, with a code of its
    /// own, and none of them with the detail it may store.
    #[test]
    fn every_broker_error_names_its_kind_and_never_its_detail() {
        let secret = "invented-refusal-body";
        let cases = [
            (
                BrokerError::NoAccess {
                    broker: "tinkoff".to_owned(),
                },
                "no_access",
            ),
            (
                BrokerError::ScopeNotReadOnly {
                    broker: "tinkoff".to_owned(),
                },
                "scope_not_read_only",
            ),
            (
                BrokerError::Refused {
                    broker: "tinkoff".to_owned(),
                    detail: secret.to_owned(),
                },
                "refused",
            ),
            (
                BrokerError::Unreachable {
                    broker: "tinkoff".to_owned(),
                    detail: secret.to_owned(),
                    retry_after: None,
                },
                "unreachable",
            ),
            (
                BrokerError::RequestCeiling {
                    broker: "tinkoff".to_owned(),
                    ceiling: 3,
                },
                "request_ceiling",
            ),
            (
                BrokerError::Unparsable {
                    broker: "tinkoff".to_owned(),
                    detail: secret.to_owned(),
                },
                "unparsable",
            ),
            (
                BrokerError::Adapter {
                    broker: "tinkoff".to_owned(),
                    detail: secret.to_owned(),
                },
                "adapter",
            ),
        ];
        for (error, code) in cases {
            assert_eq!(error.code(), code);
            assert!(
                !error.code().contains(secret),
                "the code carries the detail: {}",
                error.code()
            );
        }
    }

    /// `admits` is the reading side of the two predicates above, and it must
    /// agree with them in every combination rather than in the ones a caller
    /// happened to try.
    #[test]
    fn a_scope_admits_exactly_the_floors_its_predicates_reach() {
        for scope in [Scope::Owner, Scope::Agent, Scope::ReadOnly] {
            assert_eq!(scope.admits(Scope::Owner), scope.may_administer());
            assert_eq!(scope.admits(Scope::Agent), scope.may_submit());
            assert!(
                scope.admits(Scope::ReadOnly),
                "a call demanding nothing is reachable by every token"
            );
        }
        // The ordering the two predicates imply, spelled once so that a change
        // to either of them shows up as a failure here and not as a queue that
        // quietly offers an agent a call it cannot make.
        assert!(Scope::Owner.admits(Scope::Agent));
        assert!(!Scope::Agent.admits(Scope::Owner));
    }

    /// Every operation names a floor, and none of them names read-only.
    ///
    /// A call that demanded read-only would be a write reachable by a token
    /// that may not write, and the exhaustive match is what makes the sweep
    /// meaningful: it runs over `OperationKey::ALL`, which is the same list the
    /// transport resolves against the contract.
    #[test]
    fn every_operation_states_a_floor_and_none_of_them_is_read_only() {
        for operation in OperationKey::ALL {
            let floor = required_scope(operation);
            assert_ne!(
                floor,
                Scope::ReadOnly,
                "{} is a write and must not be reachable by a read-only token",
                operation.as_str()
            );
            assert!(
                Scope::Owner.admits(floor),
                "{} must be reachable by the owner",
                operation.as_str()
            );
        }
    }

    /// The split the queue publishes, named operation by operation.
    ///
    /// Every operation that changes state is reversible under ADR 0040. The
    /// agent reaches each one; credentials remain outside this vocabulary and
    /// remain owner-only.
    #[test]
    fn the_floor_of_each_operation_is_the_one_conventions_states() {
        for operation in OperationKey::ALL {
            assert_eq!(
                required_scope(operation),
                Scope::Agent,
                "{} has an undo and is admitted to the agent",
                operation.as_str()
            );
        }
    }

    /// Each operation ADR 0040 newly admits is reachable by an agent token.
    ///
    /// Keep the thirteen named calls explicit: this test is the acceptance
    /// proof for the authority change, not only a count over the vocabulary.
    #[test]
    fn an_agent_token_reaches_each_newly_admitted_operation() {
        for operation in [
            OperationKey::CreateAccount,
            OperationKey::CreateContour,
            OperationKey::AddContourVersion,
            OperationKey::RecordOwnerBalance,
            OperationKey::CreateCategoryGroup,
            OperationKey::CreateCategory,
            OperationKey::CreateCategoryRule,
            OperationKey::CreateClassificationRule,
            OperationKey::RecordAccountTransferPartners,
            OperationKey::RecordAccountScope,
            OperationKey::RecordAccountRetirement,
            OperationKey::RecordAccountNameDisposition,
            OperationKey::SubmitCorrections,
        ] {
            assert!(
                Scope::Agent.admits(required_scope(operation)),
                "{} must be reachable by an agent token",
                operation.as_str()
            );
        }
    }

    /// The vocabulary is exhaustive, so the test above cannot silently omit a
    /// newly admitted operation.
    #[test]
    fn the_newly_admitted_operation_list_covers_the_authority_change() {
        let newly_admitted = [
            OperationKey::CreateAccount,
            OperationKey::CreateContour,
            OperationKey::AddContourVersion,
            OperationKey::RecordOwnerBalance,
            OperationKey::CreateCategoryGroup,
            OperationKey::CreateCategory,
            OperationKey::CreateCategoryRule,
            OperationKey::CreateClassificationRule,
            OperationKey::RecordAccountTransferPartners,
            OperationKey::RecordAccountScope,
            OperationKey::RecordAccountRetirement,
            OperationKey::RecordAccountNameDisposition,
            OperationKey::SubmitCorrections,
        ];
        assert_eq!(newly_admitted.len(), 13);
        assert!(
            newly_admitted
                .iter()
                .all(|operation| required_scope(*operation) == Scope::Agent)
        );
    }

    /// The table above covers every operation.
    #[test]
    fn the_table_above_covers_every_operation() {
        let owner = OperationKey::ALL
            .iter()
            .filter(|operation| required_scope(**operation) == Scope::Owner)
            .count();
        let agent = OperationKey::ALL
            .iter()
            .filter(|operation| required_scope(**operation) == Scope::Agent)
            .count();
        assert_eq!(owner, 0, "credentials, not operations, remain owner-only");
        assert_eq!(agent, OperationKey::ALL.len());
    }

    /// The port must be object-safe: the composition root holds
    /// adapters behind `Arc<dyn ...>`, and adapter selection must not be
    /// reflected in types at compile time (§3.2).
    #[test]
    fn the_instrument_directory_port_is_object_safe() {
        fn accepts(_: &dyn InstrumentDirectory) {}
        let _: fn(&dyn InstrumentDirectory) = accepts;
    }
}
