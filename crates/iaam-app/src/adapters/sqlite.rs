//! Storage port over `iaam-store`.
//!
//! The async/blocking boundary is crossed here and only here (§3.2).
//! `rusqlite` blocks the thread; calling it directly from an `axum` handler
//! stalls the executor, so every operation is sent to
//! `spawn_blocking`.

use std::sync::{Arc, Mutex};

use crate::error::AppError;
use crate::ports::{
    AccountActivityView, AccountAliasView, AccountCreated, AccountDeclarations,
    AccountDeclarationsRecorded, AccountDetailView, AccountIdentityView, AccountRetirementsView,
    AccountScopeExclusionView, AccountTransferStatementView, AccountView, AliasUpsert, AliasView,
    AnswerRule, BrokerAccessView, BrokerBlockedArrivalRecord, BrokerChannel, BrokerChannelFactory,
    BrokerEnvironment, BrokerPortfolioPositionRecord, BrokerPortfolioSnapshot,
    BrokerPortfolioSnapshotRecord, BrokerSyncTargets, BrokerVault, CategoryGroupView,
    CategoryRuleUpsert, CategoryRuleView, CategoryStore, CategoryView, ClassificationRuleStore,
    ClassificationRuleView, ContourView, ControlAssertionView, CustodyUpsert, CustodyView,
    DecisionEntry, DecisionQuery, DecisionRecord, Declared, DeclinedAccountNameView,
    DocumentToKeep, HeldImportRow, ImportCommitReceipt, ImportObservationView, ImportPlanReads,
    ImportQuestionView, ImportSessionState, ImportSessionSummaryView, ImportSessionView,
    InstrumentDirectory, InstrumentUpsert, InstrumentView, IssuedToken, JournalQuery,
    JournalSourceCategoryQuery, NewImportQuestion, Principal, Recorded, RecordedEvent, Removal,
    RequestReceipt, Scope, SoleOwner, Store, StoreTx, SyncRefusalFilter, SyncRefusalRecord,
    TokenAdmin, TokenView, TransactionalWork, TxResult, UnresolvedAccountSourceView,
    UnresolvedAccountView,
};
use crate::ports::{
    AccruedInterestRow, CouponPeriodRow, Coverage, FxRow, IssueTermsRow, KeyRateRow,
    OfferWindowRow, PriceRow, PrincipalRepaymentRow, RunHandle, RunOutcome,
    ScheduleCompletenessRow, ScheduleSnapshotRow, SeriesKey, SnapshotOutcome, StoredSnapshot,
};
use crate::tokens::{hash_token, secret_hex};
use async_trait::async_trait;
use iaam_broker::credentials::{BrokerScope, BrokerToken, Key, SealedToken, open, seal};
use iaam_broker::environment::Environment;
use iaam_broker::finam::FinamClient;
use iaam_broker::operation_kind::OperationKindDictionary;
use iaam_broker::tinkoff::TinkoffClient;
use iaam_core::batch::ControlSection;
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::event::Event;
use iaam_core::event::provenance::RawHash;
use iaam_core::ids::{
    AccountId, CategoryGroupId, CategoryId, CategoryRuleId, ClassificationRuleId, CustodyId,
    ImportId, ImportQuestionId, ImportSessionId, InstrumentId, OwnerId, SourceId,
};
use iaam_core::instrument::{AliasInterval, AliasNamespace};
use iaam_core::money::{CurrencyCode, PostedMinor};
use iaam_core::projection::Snapshot;
use iaam_core::reconciliation::claim::AssertionPeriod;
use iaam_core::retirement::{AccountRetirement, RetirementRevision};
use iaam_core::rules::LotRuleVersion;
use iaam_http::Outbound;
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::profile::UnresolvedAccountName;
use iaam_store::SqliteStore;
use iaam_store::broker_access::{NewBrokerAccess, SoleOwner as StoredSoleOwner};
use iaam_store::broker_operation_kinds::BrokerOperationKind;
use iaam_store::categories::NewCategoryRule;
use iaam_store::decisions::NewDecision;
use iaam_store::documents::{
    BrokerCode, DocumentStored, NewDocument as StoredNewDocument,
    ReportFormat as StoredReportFormat,
};
use iaam_store::import_session::{
    NewQuestion as StoredNewQuestion, SessionState as StoredSessionState, StoredCommitReceipt,
    StoredControlFigures, StoredObservation, StoredQuestion, StoredSession, StoredSessionSummary,
};
use iaam_store::journal::{
    AccountActivityRecord, Appended, ControlAssertionRecord, JournalCursor as StoredJournalCursor,
    JournalQuery as StoredJournalQuery, SourceCategoryQuery as StoredSourceCategoryQuery,
};
use iaam_store::reference::{
    AccountAliasRecord, AccountCreation, AccountDeclarations as StoredAccountDeclarations,
    AccountDetailRecord, AccountIdentity, AccountIdentity as StoredAccountIdentity, AccountRecord,
    AccountScopeExclusionRecord, AccountTransferStatementRecord, AliasRecord, ContourRecord,
    Declared as StoredDeclared, InstrumentRecord,
};
use iaam_store::request_receipts::RequestReceipt as StoredRequestReceipt;
use iaam_store::tokens::{TokenRecord, TokenScope};
use time::Date;
use uuid::Uuid;
use zeroize::Zeroizing;

/// Refresh embedded contract knowledge after opening a database.
///
/// Runs independently of broker credentials and network access. Owner-origin
/// entries are preserved by the store, including overrides of embedded codes.
pub fn refresh_broker_operation_dictionaries(
    store: &mut SqliteStore,
) -> Result<(), iaam_store::StoreError> {
    for broker in ["tinkoff", "finam"] {
        let code =
            BrokerCode::parse(broker).ok_or_else(|| iaam_store::StoreError::InvalidValue {
                field: "broker",
                value: broker.to_owned(),
            })?;
        refresh_broker_operation_dictionary(store, &code)?;
    }
    Ok(())
}

/// Seed the exchange's code dictionary from this build's knowledge.
///
/// The schedule is translated through these codes: `SUR` and `RUB` are one
/// rouble, `maturity` returns principal, and an unknown wording is refused by
/// name. Without the seed a fresh instance has no rouble in the dictionary and
/// every bond schedule is refused, so no bond is ever valued.
///
/// `INSERT OR IGNORE`: the table is written once and then edited in the
/// database, and seeding never overwrites the owner's decision.
pub fn refresh_market_source_codes(store: &mut SqliteStore) -> Result<(), iaam_store::StoreError> {
    use iaam_market::moex::dictionary_seed::MOEX_SOURCE_CODES;
    use iaam_store::market_source_codes::SourceCodeEntry;
    let entries: Vec<_> = MOEX_SOURCE_CODES
        .iter()
        .map(|(domain, source_code, meaning)| SourceCodeEntry {
            domain: (*domain).to_owned(),
            source_code: (*source_code).to_owned(),
            meaning: (*meaning).to_owned(),
        })
        .collect();
    let outcome =
        store.extend_market_source_codes("moex-iss", "embedded MOEX ISS dictionary", &entries)?;
    tracing::info!(
        phase = "refresh_market_dictionary",
        added = outcome.added,
        already_known = outcome.already_known,
        "MOEX ISS code dictionary refreshed"
    );
    Ok(())
}

fn refresh_broker_operation_dictionary(
    store: &mut SqliteStore,
    broker: &BrokerCode,
) -> Result<(), iaam_store::StoreError> {
    let Some((dictionary, entries)) = iaam_broker::operation_kind::seed_for(broker.as_str()) else {
        return Ok(());
    };
    let entries: Vec<_> = entries
        .iter()
        .map(|(source_kind, kind)| BrokerOperationKind {
            source_kind: (*source_kind).to_owned(),
            kind: (*kind).to_owned(),
        })
        .collect();
    let outcome = store.extend_broker_operation_kinds(broker, dictionary, &entries)?;
    tracing::info!(
        phase = "refresh_operation_dictionary",
        broker = broker.as_str(),
        dictionary,
        added = outcome.added,
        changed = outcome.changed,
        already_known = outcome.already_known,
        "broker operation dictionary refreshed"
    );
    Ok(())
}

/// Connection behind a mutex: `rusqlite::Connection` is not `Sync`, and a
/// single-user database has only one writer. A pool will be added when there is
/// a second writer, not before.
pub struct SqliteAdapter {
    store: Arc<Mutex<SqliteStore>>,
    /// The encryption key for broker credentials. It lives outside the database and therefore
    /// is supplied externally, not by the database. `None` — no key is configured,
    /// so broker credentials are neither created nor read: creating
    /// them «without encryption for now» would mean storing someone else's token
    /// in plaintext and discovering this through a database leak (§14).
    broker_key: Option<Key>,
    /// The process's one outbound gateway, shared by every broker channel
    /// this adapter opens: a gateway per channel would be a budget per
    /// channel, and two channels would spend twice the broker's allowance.
    /// `None` only for an adapter built without broker access at all.
    gateway: Option<Arc<dyn Outbound>>,
}

impl SqliteAdapter {
    #[must_use]
    pub fn new(store: SqliteStore) -> Self {
        Self {
            store: Arc::new(Mutex::new(store)),
            broker_key: None,
            gateway: None,
        }
    }

    /// The same adapter with an encryption key for broker credentials and
    /// the gateway broker channels send through.
    #[must_use]
    pub fn with_broker_key(
        store: SqliteStore,
        key: Option<Key>,
        gateway: Arc<dyn Outbound>,
    ) -> Self {
        Self {
            store: Arc::new(Mutex::new(store)),
            broker_key: key,
            gateway: Some(gateway),
        }
    }

    /// The key or an error.
    ///
    /// A separate error variant, not `Store`: a missing key is
    /// incomplete server configuration, not a storage failure, and
    /// retrying the request will not fix it.
    fn key(&self) -> Result<&Key, AppError> {
        self.broker_key.as_ref().ok_or(AppError::NotConfigured {
            what: "broker access encryption",
        })
    }

    /// Runs a blocking operation.
    ///
    /// Mutex poisoning is recovered from rather than causing a panic:
    /// a panic in one request must not bring down the entire service,
    /// and the state of `SqliteStore` — a connection that a panic
    /// in the previous call does not corrupt.
    async fn blocking<T, F>(&self, work: F) -> Result<T, AppError>
    where
        T: Send + 'static,
        F: FnOnce(&mut SqliteStore) -> Result<T, AppError> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        let span = tracing::Span::current();
        tokio::task::spawn_blocking(move || {
            let _entered = span.enter();
            let mut guard = match store.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            work(&mut guard)
        })
        .await
        .map_err(|error| AppError::Store(format!("blocking task failed: {error}")))?
    }
}

/// The store inside a caller's transaction, handed to [`Store::transact`]
/// work.
///
/// A thin holder rather than a second store: every method delegates to a
/// [`SqliteStore`] call that neither opens nor commits a transaction of its
/// own, so the transaction stays the caller's and adding an operation is one
/// more method on [`StoreTx`] and one more delegation here.
struct TransactionHandle<'a> {
    store: &'a mut SqliteStore,
}

impl StoreTx for TransactionHandle<'_> {
    fn append_events_in_order(
        &mut self,
        events: Vec<Event>,
        identity_scope: IdentityScope,
    ) -> Result<Vec<Recorded>, AppError> {
        self.store
            .append_events_in_order_within(&events, identity_scope)
            .map(|outcomes| {
                outcomes
                    .into_iter()
                    .map(|outcome| match outcome {
                        Appended::Inserted { id } => Recorded::Inserted { id },
                        Appended::Duplicate { existing } => Recorded::Duplicate { existing },
                    })
                    .collect()
            })
            .map_err(store_error)
    }

    fn keep_document(&mut self, document: DocumentToKeep) -> Result<DocumentStored, AppError> {
        let stored = stored_new_document(document)?;
        self.store
            .insert_document_within(&stored)
            .map_err(store_error)
    }

    fn create_account(
        &mut self,
        owner: OwnerId,
        account: AccountDetailView,
    ) -> Result<AccountCreated, AppError> {
        let record = account_detail_record(owner, account);
        match self
            .store
            .create_account_within(&record)
            .map_err(store_error)?
        {
            AccountCreation::Created(stored) => {
                Ok(AccountCreated::Created(account_detail_view(stored)))
            }
            AccountCreation::Existing(stored) => {
                Ok(AccountCreated::Existing(account_detail_view(stored)))
            }
        }
    }

    fn record_decision(&mut self, entry: DecisionEntry) -> Result<(), AppError> {
        self.store
            .record_decision_within(&NewDecision {
                owner: entry.owner,
                declared_by: entry.declared_by,
                operation: &entry.operation,
                subject: &entry.subject,
                decision: &entry.decision,
                undo: &entry.undo,
            })
            .map_err(store_error)
    }

    fn list_account_retractions(&mut self, owner: OwnerId) -> Result<Vec<AccountId>, AppError> {
        self.store
            .list_account_retractions(owner)
            .map_err(store_error)
    }

    fn request_receipt(
        &mut self,
        owner: OwnerId,
        route: &str,
        key: &str,
    ) -> Result<Option<RequestReceipt>, AppError> {
        self.store
            .request_receipt(owner, route, key)
            .map(|found| {
                found.map(|receipt| RequestReceipt {
                    request_hash: receipt.request_hash,
                    response_status: receipt.response_status,
                    response_body: receipt.response_body,
                })
            })
            .map_err(store_error)
    }

    fn record_request_receipt(
        &mut self,
        owner: OwnerId,
        route: &str,
        key: &str,
        receipt: &RequestReceipt,
    ) -> Result<(), AppError> {
        self.store
            .record_request_receipt_within(
                owner,
                route,
                key,
                &StoredRequestReceipt {
                    request_hash: receipt.request_hash.clone(),
                    response_status: receipt.response_status,
                    response_body: receipt.response_body.clone(),
                },
            )
            .map_err(store_error)
    }

    fn load_events_through(
        &mut self,
        owner: OwnerId,
        through: Date,
    ) -> Result<Vec<Event>, AppError> {
        // One line per load, because this is the expensive read a caller's
        // write holds the lock for: the broker sync answers every position
        // question from one of these, and the tests count them
        // (`iaam-mkbfh.9`, ALX-2712 finding 3).
        tracing::debug!(
            phase = "journal_read",
            through = %through,
            "the owner's journal read inside the transaction"
        );
        self.store
            .load_events_through(owner, through)
            .map_err(store_error)
    }

    fn event_recorded_at(
        &mut self,
        owner: OwnerId,
        events: &[iaam_core::ids::EventId],
    ) -> Result<std::collections::BTreeMap<iaam_core::ids::EventId, String>, AppError> {
        self.store
            .event_recorded_at(owner, events)
            .map_err(store_error)
    }

    fn event(
        &mut self,
        owner: OwnerId,
        id: iaam_core::ids::EventId,
    ) -> Result<Option<Event>, AppError> {
        self.store.event_by_id(owner, id).map_err(store_error)
    }

    fn load_events(&mut self, owner: OwnerId) -> Result<Vec<Event>, AppError> {
        self.store
            .load_events_for_append_within(owner)
            .map_err(store_error)
    }

    fn list_sourced_aliases(&mut self) -> Result<Vec<AliasUpsert>, AppError> {
        self.store
            .list_aliases_for_append_within()
            .map(|aliases| {
                aliases
                    .into_iter()
                    .map(|alias| AliasUpsert {
                        namespace: alias.namespace,
                        value: alias.value,
                        instrument: alias.instrument,
                        interval: alias.interval,
                        source: alias.source,
                    })
                    .collect()
            })
            .map_err(store_error)
    }

    fn record_alias(&mut self, alias: AliasUpsert) -> Result<(), AppError> {
        self.store
            .record_alias(&AliasRecord {
                namespace: alias.namespace,
                value: alias.value,
                instrument: alias.instrument,
                interval: alias.interval,
                source: alias.source,
            })
            .map_err(store_error)
    }

    fn load_events_by_broker_keys_after(
        &mut self,
        owner: OwnerId,
        channel: (SourceId, Option<AccountId>),
        after: Date,
        keys: crate::ports::BrokerJournalKeys<'_>,
    ) -> Result<Vec<Event>, AppError> {
        self.store
            .load_events_by_broker_keys_after(owner, channel, after, keys)
            .map_err(store_error)
    }

    fn removal_of(
        &mut self,
        owner: OwnerId,
        event: iaam_core::ids::EventId,
    ) -> Result<Option<Removal>, AppError> {
        self.store.removal_of(owner, event).map_err(store_error)
    }

    fn instrument(&mut self, id: InstrumentId) -> Result<Option<InstrumentView>, AppError> {
        self.store
            .instrument(id)
            .map(|found| found.map(instrument_view))
            .map_err(store_error)
    }

    fn blocked_instrument_handles(&mut self, id: InstrumentId) -> Result<Vec<String>, AppError> {
        self.store
            .blocked_instrument_handles(id)
            .map_err(store_error)
    }

    fn list_aliases(&mut self) -> Result<Vec<AliasView>, AppError> {
        self.store
            .list_aliases()
            .map(|rows| rows.into_iter().map(alias_view).collect())
            .map_err(store_error)
    }

    fn list_custody_places(
        &mut self,
        owner: OwnerId,
    ) -> Result<Vec<crate::ports::CustodyView>, AppError> {
        self.store
            .list_custody_places(owner)
            .map(|rows| rows.into_iter().map(custody_view).collect())
            .map_err(store_error)
    }

    fn record_broker_account_binding(
        &mut self,
        owner: OwnerId,
        account: AccountId,
        broker: &BrokerCode,
        broker_account: String,
    ) -> Result<(), AppError> {
        self.store
            .record_broker_account_binding_within(owner, account, broker, &broker_account)
            .map_err(binding_error)
    }

    fn broker_account_binding(
        &mut self,
        owner: OwnerId,
        account: AccountId,
        broker: &BrokerCode,
    ) -> Result<Option<String>, AppError> {
        self.store
            .broker_account_binding(owner, account, broker)
            .map_err(binding_error)
    }

    fn upsert_sync_refusal(&mut self, record: SyncRefusalRecord) -> Result<(), AppError> {
        self.store
            .upsert_sync_refusal_within(&record)
            .map_err(store_error)
    }

    fn settle_sync_refusals_besides(
        &mut self,
        filter: SyncRefusalFilter,
        row_keys: &[String],
    ) -> Result<(), AppError> {
        self.store
            .settle_sync_refusals_within(&filter, row_keys)
            .map(|_settled| ())
            .map_err(store_error)
    }

    fn record_broker_portfolio_snapshot(
        &mut self,
        snapshot: BrokerPortfolioSnapshotRecord,
        positions: Vec<BrokerPortfolioPositionRecord>,
        arrivals: Vec<BrokerBlockedArrivalRecord>,
    ) -> Result<(), AppError> {
        self.store
            .record_broker_portfolio_snapshot_within(&snapshot, &positions, &arrivals)
            .map_err(store_error)
    }

    fn import_plan_reads(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<ImportPlanReads>, AppError> {
        import_plan_reads_of(self.store, owner, session)
    }

    fn import_commit_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<ImportCommitReceipt>, AppError> {
        self.store
            .import_commit_receipt(owner, session)
            .map(|found| {
                found.map(
                    |StoredCommitReceipt { revision, receipt }| ImportCommitReceipt {
                        revision,
                        answer: receipt,
                    },
                )
            })
            .map_err(store_error)
    }

    fn commit_import_session(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        revision: &str,
        answer: &str,
    ) -> Result<(), AppError> {
        self.store
            .commit_import_session_within(owner, session, revision, answer)
            .map(|_closed| ())
            .map_err(import_session_error)
    }

    fn load_import_session(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<ImportSessionView>, AppError> {
        self.store
            .load_import_session(owner, session)
            .map(|found| found.map(import_session_view))
            .map_err(store_error)
    }

    fn list_import_observations(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Vec<ImportObservationView>, AppError> {
        self.store
            .load_import_session(owner, session)
            .map_err(store_error)?
            .ok_or(AppError::NotFound {
                what: "an import session",
                id: session.inner().to_string(),
            })?;
        self.store
            .list_import_observations(session)
            .map(|rows| rows.into_iter().map(import_observation_view).collect())
            .map_err(store_error)
    }

    fn list_import_questions(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Vec<ImportQuestionView>, AppError> {
        self.store
            .load_import_session(owner, session)
            .map_err(store_error)?
            .ok_or(AppError::NotFound {
                what: "an import session",
                id: session.inner().to_string(),
            })?;
        self.store
            .list_import_questions(session)
            .map(|rows| rows.into_iter().map(import_question_view).collect())
            .map_err(store_error)
    }

    fn list_account_details(&mut self, owner: OwnerId) -> Result<Vec<AccountDetailView>, AppError> {
        self.store
            .list_account_details(owner)
            .map(|accounts| accounts.into_iter().map(account_detail_view).collect())
            .map_err(store_error)
    }

    fn list_account_transfer_statements(
        &mut self,
        owner: OwnerId,
    ) -> Result<Vec<AccountTransferStatementView>, AppError> {
        self.store
            .list_account_transfer_statements(owner)
            .map(|statements| {
                statements
                    .into_iter()
                    .map(
                        |record: AccountTransferStatementRecord| AccountTransferStatementView {
                            account: record.account,
                            partners: record.partners,
                        },
                    )
                    .collect()
            })
            .map_err(store_error)
    }

    fn create_category_rule(
        &mut self,
        owner: OwnerId,
        rule: CategoryRuleUpsert,
        replaces: Option<CategoryRuleId>,
    ) -> Result<CategoryRuleView, AppError> {
        let store_rule = NewCategoryRule {
            matcher: rule.matcher,
            category: rule.category.inner(),
            valid_from: rule.valid_from,
            valid_to: rule.valid_to,
        };
        let row = match replaces {
            Some(previous) => self
                .store
                .amend_category_rule_within(owner, previous, store_rule),
            None => self
                .store
                .insert_category_rule_within(owner, store_rule, None),
        }
        .map_err(category_store_error)?;
        Ok(category_rule_view(row))
    }

    fn retire_category_rule(&mut self, owner: OwnerId, id: CategoryRuleId) -> Result<(), AppError> {
        self.store
            .retire_category_rule_within(owner, id)
            .map_err(category_store_error)
    }

    fn rebuild_category_index(&mut self, owner: OwnerId) -> Result<u32, AppError> {
        self.store
            .rebuild_category_index_within(owner)
            .map_err(category_store_error)
    }

    fn list_classification_rules(
        &mut self,
        owner: OwnerId,
    ) -> Result<Vec<ClassificationRuleView>, AppError> {
        let rules = self.store.rule_history(owner).map_err(store_error)?;
        rules.into_iter().map(classification_rule_view).collect()
    }

    fn hold_import_row(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row_key: Option<String>,
        concluded: bool,
        payload: String,
    ) -> Result<HeldImportRow, AppError> {
        self.store
            .hold_import_row_within(owner, session, row_key.as_deref(), concluded, &payload)
            .map(|held| HeldImportRow {
                row: import_observation_view(held.observation),
                receipt: held.receipt,
            })
            .map_err(import_session_error)
    }

    fn find_import_row(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        key: &str,
    ) -> Result<Option<HeldImportRow>, AppError> {
        self.store
            .find_import_row(owner, session, key)
            .map(|found| {
                found.map(|held| HeldImportRow {
                    row: import_observation_view(held.observation),
                    receipt: held.receipt,
                })
            })
            .map_err(import_session_error)
    }

    fn import_document_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        document_hash: &RawHash,
    ) -> Result<Option<String>, AppError> {
        self.store
            .import_document_receipt(owner, session, document_hash)
            .map_err(import_session_error)
    }

    fn record_import_document_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        document_hash: &RawHash,
        receipt: &str,
        unresolved: &[UnresolvedAccountName],
    ) -> Result<(), AppError> {
        let names = unresolved
            .iter()
            .map(|name| {
                (
                    name.printed.clone(),
                    u32::try_from(name.records).unwrap_or(u32::MAX),
                )
            })
            .collect::<Vec<_>>();
        self.store
            .record_import_document_receipt_within(owner, session, document_hash, receipt, &names)
            .map_err(import_session_error)
    }

    fn record_import_question(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row: u32,
        asking: NewImportQuestion,
    ) -> Result<ImportQuestionView, AppError> {
        let asking = StoredNewQuestion {
            question: asking.question,
            alternatives: asking.alternatives,
            prompt: asking.prompt,
        };
        self.store
            .record_import_question_within(owner, session, row, &asking)
            .map(import_question_view)
            .map_err(import_session_error)
    }

    fn record_intake_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        row: u32,
        receipt: &str,
    ) -> Result<(), AppError> {
        self.store
            .record_intake_receipt_within(owner, session, row, receipt)
            .map_err(import_session_error)
    }

    fn answer_import_question(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        answer: String,
    ) -> Result<ImportQuestionView, AppError> {
        self.store
            .answer_import_question_within(owner, session, question, &answer)
            .map(import_question_view)
            .map_err(import_session_error)
    }

    fn withdraw_unruled_import_answer(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        settled: &[ImportQuestionId],
    ) -> Result<ImportQuestionView, AppError> {
        self.store
            .withdraw_unruled_import_answer_within(owner, session, question, settled)
            .map(import_question_view)
            .map_err(|error| match error {
                iaam_store::StoreError::AlreadyExists { what } => AppError::Conflict {
                    what: what.to_owned(),
                },
                other => import_session_error(other),
            })
    }

    fn attach_import_question_rule(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        rule: String,
    ) -> Result<ImportQuestionView, AppError> {
        self.store
            .attach_import_question_rule_within(owner, session, question, &rule)
            .map(import_question_view)
            .map_err(import_session_error)
    }

    fn attach_import_answer_rule(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        rows: &[u32],
        rule: ClassificationRuleId,
        version: u32,
    ) -> Result<(), AppError> {
        self.store
            .attach_import_answer_rule_within(owner, session, rows, rule, version)
            .map_err(import_session_error)
    }

    fn create_classification_rule(
        &mut self,
        owner: OwnerId,
        matcher: iaam_ingest::classification::RuleMatcher,
        outcome: iaam_ingest::classification::Classification,
    ) -> Result<ClassificationRuleView, AppError> {
        let rule = new_rule_from_domain(&matcher, outcome);
        let stored = self
            .store
            .insert_rule_within(owner, rule)
            .map_err(rule_error(None))?;
        classification_rule_view(stored)
    }

    fn import_answer_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
    ) -> Result<Option<String>, AppError> {
        self.store
            .import_answer_receipt(owner, session, question)
            .map_err(store_error)
    }

    fn record_answer_receipt(
        &mut self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        receipt: &str,
    ) -> Result<(), AppError> {
        self.store
            .record_answer_receipt_within(owner, session, question, receipt)
            .map_err(import_session_error)
    }

    fn market_source_codes(
        &mut self,
        source_id: &str,
        domain: &str,
    ) -> Result<std::collections::BTreeMap<String, String>, AppError> {
        self.store
            .market_source_codes(source_id, domain)
            .map_err(store_error)
    }

    fn schedule_at_or_before(
        &mut self,
        instrument_id: &str,
        source_id: &str,
        knowledge_as_of: &str,
    ) -> Result<Option<StoredSnapshot>, AppError> {
        self.store
            .schedule_at_or_before(instrument_id, source_id, knowledge_as_of)
            .map_err(store_error)
    }

    fn schedule_completeness(
        &mut self,
        snapshot_id: &str,
    ) -> Result<Option<ScheduleCompletenessRow>, AppError> {
        self.store
            .schedule_completeness(snapshot_id)
            .map_err(store_error)
    }

    fn issue_terms_at_or_before(
        &mut self,
        instrument_id: &str,
        source_id: &str,
        knowledge_as_of: &str,
    ) -> Result<Option<IssueTermsRow>, AppError> {
        self.store
            .issue_terms_at_or_before(instrument_id, source_id, knowledge_as_of)
            .map_err(store_error)
    }

    fn issue_terms_latest_face_value_type(
        &mut self,
        instrument_id: &str,
        source_id: &str,
        knowledge_as_of: &str,
    ) -> Result<Option<String>, AppError> {
        self.store
            .issue_terms_latest_face_value_type(instrument_id, source_id, knowledge_as_of)
            .map_err(store_error)
    }

    fn issue_terms_at_or_before_as_of(
        &mut self,
        instrument_id: &str,
        source_id: &str,
        as_of: Option<&str>,
        knowledge_as_of: &str,
    ) -> Result<Option<IssueTermsRow>, AppError> {
        self.store
            .issue_terms_at_or_before_as_of(instrument_id, source_id, as_of, knowledge_as_of)
            .map_err(store_error)
    }

    fn record_schedule_snapshot(
        &mut self,
        header: &ScheduleSnapshotRow,
        coupon_periods: &[CouponPeriodRow],
        principal_repayments: &[PrincipalRepaymentRow],
        offer_windows: &[OfferWindowRow],
    ) -> Result<SnapshotOutcome, AppError> {
        self.store
            .record_schedule_snapshot_within(
                header,
                coupon_periods,
                principal_repayments,
                offer_windows,
            )
            .map_err(store_error)
    }

    fn record_schedule_completeness(
        &mut self,
        snapshot_id: &str,
        fetch_exhausted: bool,
        structurally_validated: bool,
        incomplete_reason: Option<&str>,
        pages_seen: &[u32],
    ) -> Result<(), AppError> {
        self.store
            .record_schedule_completeness_within(
                snapshot_id,
                fetch_exhausted,
                structurally_validated,
                incomplete_reason,
                pages_seen,
            )
            .map_err(store_error)
    }

    fn record_issue_terms(&mut self, row: &IssueTermsRow) -> Result<(), AppError> {
        self.store
            .record_issue_terms_within(row)
            .map_err(store_error)
    }

    fn update_instrument_denomination_currency(
        &mut self,
        id: InstrumentId,
        currency: iaam_core::money::CurrencyCode,
    ) -> Result<(), AppError> {
        self.store
            .update_instrument_denomination_currency_within(id, currency)
            .map_err(store_error)
    }

    fn record_prices(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        rows: &[PriceRow],
    ) -> Result<usize, AppError> {
        self.store
            .record_prices_within(run, raw_hash, rows)
            .map_err(store_error)
    }

    fn record_accrued_interest(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        rows: &[AccruedInterestRow],
    ) -> Result<usize, AppError> {
        self.store
            .record_accrued_interest_within(run, raw_hash, rows)
            .map_err(store_error)
    }

    fn record_fx(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        rows: &[FxRow],
    ) -> Result<usize, AppError> {
        self.store
            .record_fx_within(run, raw_hash, rows)
            .map_err(store_error)
    }

    fn record_key_rate(
        &mut self,
        run: &RunHandle,
        raw_hash: &str,
        rows: &[KeyRateRow],
    ) -> Result<usize, AppError> {
        self.store
            .record_key_rate_within(run, raw_hash, rows)
            .map_err(store_error)
    }

    fn finish_run(
        &mut self,
        run: &RunHandle,
        outcome: RunOutcome,
        coverage: Option<Coverage>,
    ) -> Result<(), AppError> {
        self.store
            .finish_run_within(run, outcome, coverage)
            .map_err(store_error)
    }
}

/// Session state: from the port to the store, and back.
///
/// Exhaustive in both directions, for the reason `scope_from_store` is: a fourth
/// state must break the build rather than silently read as `Open`, which would
/// let a committed session accept more observations.
const fn session_state_to_store(state: ImportSessionState) -> StoredSessionState {
    match state {
        ImportSessionState::Open => StoredSessionState::Open,
        ImportSessionState::Committed => StoredSessionState::Committed,
        ImportSessionState::Abandoned => StoredSessionState::Abandoned,
    }
}

const fn session_state_from_store(state: StoredSessionState) -> ImportSessionState {
    match state {
        StoredSessionState::Open => ImportSessionState::Open,
        StoredSessionState::Committed => ImportSessionState::Committed,
        StoredSessionState::Abandoned => ImportSessionState::Abandoned,
    }
}

fn import_session_view(session: StoredSession) -> ImportSessionView {
    ImportSessionView {
        id: session.id,
        state: session_state_from_store(session.state),
        account: session.account,
        source: session.source,
        import: session.import,
        opened_at: session.opened_at,
        closed_at: session.closed_at,
    }
}

fn import_session_summary_view(summary: StoredSessionSummary) -> ImportSessionSummaryView {
    ImportSessionSummaryView {
        session: import_session_view(summary.session),
        row_count: summary.row_count,
        unanswered: summary.unanswered,
    }
}

fn import_observation_view(observation: StoredObservation) -> ImportObservationView {
    ImportObservationView {
        row: observation.row,
        row_key: observation.row_key,
        concluded: observation.concluded,
        payload: observation.payload,
        answer: observation.answer,
        answer_rule: observation.answer_rule.map(|minted| AnswerRule {
            rule: minted.rule,
            version: minted.version,
        }),
    }
}

fn import_question_view(question: StoredQuestion) -> ImportQuestionView {
    ImportQuestionView {
        id: question.id,
        session: question.session,
        row: question.row,
        question: question.question,
        alternatives: question.alternatives,
        prompt: question.prompt,
        asked_at: question.asked_at,
        answered_at: question.answered_at,
        answer: question.answer,
        rule: question.rule,
    }
}

/// The control section on its way into the store.
///
/// Amounts go down as raw minor units and the currency as its ISO code: the
/// store keeps figures, and giving it a `PostedMinor` would make the storage
/// adapter hold a monetary type it has no arithmetic for. The interval is
/// rendered the way every other date column is.
fn control_figures_record(figures: ControlSection) -> StoredControlFigures {
    StoredControlFigures {
        account: figures.account.inner().to_string(),
        currency: figures.currency.code().to_owned(),
        period_from: figures.period.from.to_string(),
        period_to: figures.period.to.to_string(),
        opening: figures.opening.map(PostedMinor::raw),
        closing: figures.closing.map(PostedMinor::raw),
        debit_turnover: figures.debit_turnover.map(PostedMinor::raw),
        credit_turnover: figures.credit_turnover.map(PostedMinor::raw),
    }
}

/// The control section on its way back out.
///
/// Every stored value is parsed rather than defaulted, and a row that does not
/// parse fails the read. A section silently read with an unrecognised currency
/// as roubles, or with an inverted interval repaired into a valid one, would be
/// compared against the batch and would agree or disagree for a reason nobody
/// stated.
fn control_figures_view(record: StoredControlFigures) -> Result<ControlSection, AppError> {
    let invalid = |field: &str, value: &str| {
        AppError::Store(format!(
            "stored import control figures could not be read: {field} is «{value}»"
        ))
    };
    let account =
        uuid::Uuid::parse_str(&record.account).map_err(|_| invalid("account", &record.account))?;
    let currency = CurrencyCode::from_code(&record.currency)
        .ok_or_else(|| invalid("currency", &record.currency))?;
    let parse_date = |value: &str| {
        Date::parse(
            value,
            &time::format_description::well_known::Iso8601::DEFAULT,
        )
        .map_err(|_| invalid("period", value))
    };
    let period = AssertionPeriod::between(
        parse_date(&record.period_from)?,
        parse_date(&record.period_to)?,
    )
    .ok_or_else(|| {
        invalid(
            "period",
            &format!("{}..{}", record.period_from, record.period_to),
        )
    })?;
    Ok(ControlSection {
        account: AccountId(account),
        currency,
        period,
        opening: record.opening.map(PostedMinor::new),
        closing: record.closing.map(PostedMinor::new),
        debit_turnover: record.debit_turnover.map(PostedMinor::new),
        credit_turnover: record.credit_turnover.map(PostedMinor::new),
    })
}

/// A session failure the caller can act on, kept apart from a store failure.
///
/// A closed session and a missing one are one `NotFound` here as they are in the
/// store: distinguishing them would tell a caller holding a stranger's
/// identifier that the session exists.
/// One session's plan reads, on whichever connection the caller holds
/// (ADR 0042 point 2).
///
/// The one list of reads a plan is computed from ([`ImportPlanReads`]). The
/// assessment route reaches it through the port's `blocking`, the commit through
/// the transaction handle, and both go through here so that the plan a caller
/// approves and the plan a commit writes cannot be computed from different
/// readings — a second list would be a second answer to «what does this plan
/// depend on».
///
/// The owner is checked by the first read: a session identifier is not an access
/// right (§14), and the rows, questions and figures carry no owner of their own.
fn import_plan_reads_of(
    store: &mut SqliteStore,
    owner: OwnerId,
    session: ImportSessionId,
) -> Result<Option<ImportPlanReads>, AppError> {
    let Some(found) = store
        .load_import_session(owner, session)
        .map_err(store_error)?
    else {
        return Ok(None);
    };
    Ok(Some(ImportPlanReads {
        session: import_session_view(found),
        observations: store
            .list_import_observations(session)
            .map_err(store_error)?
            .into_iter()
            .map(import_observation_view)
            .collect(),
        questions: store
            .list_import_questions(session)
            .map_err(store_error)?
            .into_iter()
            .map(import_question_view)
            .collect(),
        control_figures: store
            .list_import_control_figures(session)
            .map_err(store_error)?
            .into_iter()
            .map(control_figures_view)
            .collect::<Result<Vec<_>, _>>()?,
        contours: contour_views(store, owner)?,
        exclusions: store
            .list_account_scope_exclusions(owner)
            .map_err(store_error)?
            .into_iter()
            .map(
                |record: AccountScopeExclusionRecord| AccountScopeExclusionView {
                    account: record.account,
                    reason: record.reason,
                },
            )
            .collect(),
        unresolved: store
            .list_unresolved_accounts(owner)
            .map_err(store_error)?
            .into_iter()
            .map(|record| UnresolvedAccountView {
                session: ImportSessionId(record.import_session),
                document_hash: record.document_hash.as_str().to_owned(),
                printed: record.printed,
                records: record.records,
            })
            .collect(),
        accounts: store
            .list_account_details(owner)
            .map_err(store_error)?
            .into_iter()
            .map(account_detail_view)
            .collect(),
        transfer_statements: store
            .list_account_transfer_statements(owner)
            .map_err(store_error)?
            .into_iter()
            .map(
                |record: AccountTransferStatementRecord| AccountTransferStatementView {
                    account: record.account,
                    partners: record.partners,
                },
            )
            .collect(),
        classification_rules: store
            .rule_history(owner)
            .map_err(store_error)?
            .into_iter()
            .map(classification_rule_view)
            .collect::<Result<Vec<_>, _>>()?,
        journal: store
            .load_events_through(owner, time::Date::MAX)
            .map_err(store_error)?,
        instrument_kinds: store
            .list_instruments()
            .map_err(store_error)?
            .into_iter()
            .filter_map(|record| record.kind.map(|kind| (record.id, kind)))
            .collect(),
    }))
}

/// The owner's contours, each with the accounts of its current version.
///
/// One function because the assessment route and the plan's own read list both
/// need it, and two loops over the same listing would be two answers to «which
/// accounts does this contour hold».
fn contour_views(store: &SqliteStore, owner: OwnerId) -> Result<Vec<ContourView>, AppError> {
    let contours = store.list_contours(owner).map_err(store_error)?;
    let mut views = Vec::with_capacity(contours.len());
    for record in contours {
        let record: ContourRecord = record;
        // `load_contour` returns `None` for a version with no members
        // and for a version that does not exist; the identity came from
        // the listing, so here only the first reading is possible and an
        // empty composition is the honest answer.
        let accounts = store
            .load_contour(owner, record.id, record.version)
            .map_err(store_error)?
            .map(|definition| definition.accounts().collect())
            .unwrap_or_default();
        views.push(ContourView {
            id: record.id,
            version: record.version,
            title: record.title,
            accounts,
        });
    }
    Ok(views)
}

fn import_session_error(error: iaam_store::StoreError) -> AppError {
    match error {
        iaam_store::StoreError::NotFound { what, id } => AppError::NotFound { what, id },
        iaam_store::StoreError::InvalidValue { field, value } => AppError::Invalid {
            field: field.to_owned(),
            expected: "a value the import session accepts".to_owned(),
            actual: value,
        },
        other => store_error(other),
    }
}

/// One date in the ISO form the refusals table keeps its intervals in.
fn iso(date: Date) -> String {
    // `time::Date` prints exactly the `YYYY-MM-DD` the store and the store
    // tests compare; formatting it here rather than at the call site keeps the
    // two ports (the refused-row write and the report read) from ever
    // disagreeing about the shape of an interval endpoint.
    date.to_string()
}

fn stored_new_document(document: DocumentToKeep) -> Result<StoredNewDocument, AppError> {
    let broker = BrokerCode::parse(&document.broker).ok_or_else(|| AppError::Invalid {
        field: "broker".to_owned(),
        expected: "the code the parser registry identifies the broker by".to_owned(),
        actual: document.broker.clone(),
    })?;
    let format = StoredReportFormat::parse(&document.format).ok_or_else(|| AppError::Invalid {
        field: "format".to_owned(),
        expected: "the code the parser registry identifies the format by".to_owned(),
        actual: document.format.clone(),
    })?;
    Ok(StoredNewDocument {
        id: document.id,
        owner: document.owner,
        broker,
        format,
        parser_version: document.parser_version,
        document_hash: document.document_hash,
        body: document.body,
    })
}

fn store_error(error: iaam_store::StoreError) -> AppError {
    match error {
        // A broker number another of the owner's accounts already holds is
        // his answer, not a fault: a `500` would send him looking for a
        // failure instead of at the account that holds the number
        // (`iaam-xzz5.3.2`). This is the one place every port method's
        // refusal passes through, so the arm here covers both the route that
        // sets a binding and the sync that records one.
        iaam_store::StoreError::BrokerAccountBindingHeld { account } => AppError::Conflict {
            what: format!("broker account is already bound to account {account}"),
        },
        // A series another sync is running on is not a store failure: the
        // store is fine, the journal holds nothing of the second attempt, and
        // the same call is worth making again once the lease it names has run
        // out. Answering `Store` here would send the caller to investigate the
        // database for a limit that is only about when (ADR 0042, decision
        // 0042's «the market sync lease is an availability limit»).
        iaam_store::StoreError::LeaseHeld {
            source_id,
            dataset,
            series_key,
            lease_expires_at,
        } => AppError::SyncInProgress {
            series: format!("{source_id}/{dataset}/{series_key}"),
            retry_after: std::time::Duration::try_from(
                lease_expires_at - time::OffsetDateTime::now_utc(),
            )
            .unwrap_or_default(),
        },
        iaam_store::StoreError::SplitConflict { detail } => AppError::Conflict {
            what: format!("split conflict: {detail}"),
        },
        iaam_store::StoreError::AlreadyExists { what } => AppError::Conflict {
            what: format!("{what} already exists"),
        },
        other => AppError::Store(other.to_string()),
    }
}

/// The binding's one typed refusal beyond [`store_error`]'s arms: the account
/// it names is not this owner's.
///
/// Unreachable behind a route that checks ownership first, but the sync
/// resolves the account straight from the request, so the not-found refusal
/// reaches the caller typed rather than as a fault.
fn binding_error(error: iaam_store::StoreError) -> AppError {
    match error {
        iaam_store::StoreError::NotFound { what, id } => AppError::NotFound { what, id },
        other => store_error(other),
    }
}

/// The three resolution cases must remain distinguishable on this side
/// of the port too: merged into one `NotFound`, they no longer answer the question
/// «is this a new security or an incorrect date» (E3.1, §5.1 of the task specification).
fn resolve_error(error: iaam_store::ResolveError) -> AppError {
    match error {
        iaam_store::ResolveError::Unknown { namespace, value } => AppError::NotFound {
            what: "instrument by code",
            id: format!("{namespace}:{value}"),
        },
        iaam_store::ResolveError::NotOnDate {
            namespace,
            value,
            on,
            known_from,
            known_to,
        } => AppError::Invalid {
            field: "on".to_owned(),
            expected: format!("date within code validity interval {known_from}..{known_to}"),
            actual: format!("{namespace}:{value} on {on}"),
        },
        iaam_store::ResolveError::Ambiguous {
            namespace,
            value,
            on,
            candidates,
        } => AppError::DirectoryInvariant {
            correlation: Uuid::new_v4(),
            detail: format!(
                "code {namespace}:{value} on {on} resolves to {candidates} instruments: \
                 the instrument_aliases_do_not_overlap trigger has been breached"
            ),
        },
        iaam_store::ResolveError::Store(error) => store_error(error),
    }
}

fn instrument_view(record: iaam_store::reference::InstrumentRecord) -> InstrumentView {
    InstrumentView {
        id: record.id,
        kind: record.kind.map(|kind| kind.code().to_owned()),
        symbol: record.symbol,
        title: record.title,
        denomination_currency: record.currencies.denomination.code().to_owned(),
        settlement_currency: record.currencies.settlement.code().to_owned(),
        quote_currency: record.currencies.quote.code().to_owned(),
        metadata: record.metadata,
        blocked_tca_flag: record.blocked_tca_flag,
    }
}

fn alias_view(record: iaam_store::reference::AliasRecord) -> AliasView {
    AliasView {
        namespace: record.namespace.code().to_owned(),
        value: record.value,
        instrument: record.instrument,
        valid_from: record.interval.valid_from,
        valid_to: record.interval.valid_to,
    }
}

fn custody_view(record: iaam_store::reference::CustodyRecord) -> CustodyView {
    CustodyView {
        id: record.id,
        title: record.title,
        institution: record.institution,
        origin: record.origin,
    }
}

/// Token permissions: from the store to the port.
///
/// Conversion in both directions uses an exhaustive `match`, not a code string:
/// a new permission must break the build here, rather than silently turn
/// into a «reader» when an unknown code is parsed (§15.1).
const fn scope_from_store(scope: TokenScope) -> Scope {
    match scope {
        TokenScope::Owner => Scope::Owner,
        TokenScope::Agent => Scope::Agent,
        TokenScope::ReadOnly => Scope::ReadOnly,
    }
}

const fn scope_to_store(scope: Scope) -> TokenScope {
    match scope {
        Scope::Owner => TokenScope::Owner,
        Scope::Agent => TokenScope::Agent,
        Scope::ReadOnly => TokenScope::ReadOnly,
    }
}

#[async_trait]
impl Store for SqliteAdapter {
    async fn begin_market_run(
        &self,
        series: SeriesKey,
        from: Date,
        to: Date,
        lease_expires_at: time::OffsetDateTime,
    ) -> Result<RunHandle, AppError> {
        self.blocking(move |store| {
            store
                .begin_run(series, from, to, lease_expires_at)
                .map_err(store_error)
        })
        .await
    }

    async fn transact(&self, work: TransactionalWork) -> Result<TxResult, AppError> {
        self.blocking(move |store| {
            store.with_immediate_transaction(store_error, |store| {
                let mut handle = TransactionHandle { store };
                work(&mut handle)
            })
        })
        .await
    }

    async fn append_events(
        &self,
        events: Vec<Event>,
        identity_scope: IdentityScope,
    ) -> Result<Vec<Recorded>, AppError> {
        let result = self
            .transact(Box::new(move |tx: &mut dyn StoreTx| {
                let recorded = tx.append_events_in_order(events, identity_scope)?;
                Ok(Box::new(recorded) as TxResult)
            }))
            .await?;
        result
            .downcast::<Vec<Recorded>>()
            .map(|recorded| *recorded)
            .map_err(|_| AppError::Store("journal append returned an unexpected result".to_owned()))
    }

    async fn load_events_through(
        &self,
        owner: OwnerId,
        through: Date,
    ) -> Result<Vec<Event>, AppError> {
        self.blocking(move |store| {
            store
                .load_events_through(owner, through)
                .map_err(store_error)
        })
        .await
    }

    async fn load_event(
        &self,
        owner: OwnerId,
        event: iaam_core::ids::EventId,
    ) -> Result<Option<Event>, AppError> {
        self.blocking(move |store| store.event_by_id(owner, event).map_err(store_error))
            .await
    }

    async fn removal_of(
        &self,
        owner: OwnerId,
        event: iaam_core::ids::EventId,
    ) -> Result<Option<Removal>, AppError> {
        self.blocking(move |store| store.removal_of(owner, event).map_err(store_error))
            .await
    }

    async fn list_journal_events(
        &self,
        owner: OwnerId,
        query: JournalQuery,
    ) -> Result<Vec<Event>, AppError> {
        let query = StoredJournalQuery {
            event: query.event,
            idempotency_key: query.idempotency_key,
            account: query.account,
            touching: query.touching,
            kinds: query.kinds,
            currencies: query.currencies,
            source: query.source,
            declared_source: query.declared_source,
            reader: query.reader,
            import: query.import,
            import_session: query.import_session,
            settled_by_rule: query.settled_by_rule,
            category: query.category,
            uncategorised: query.uncategorised,
            counterparty: query.counterparty,
            from: query.from,
            to: query.to,
            after: query.after.map(|cursor| StoredJournalCursor {
                effective_date: cursor.effective_date,
                sequence: cursor.sequence,
            }),
            limit: query.limit,
        };
        self.blocking(move |store| {
            store
                .list_journal_events(owner, &query)
                .map_err(store_error)
        })
        .await
    }

    async fn list_journal_event_relations(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<(iaam_core::ids::EventId, iaam_core::event::Relation)>, AppError> {
        self.blocking(move |store| {
            store
                .list_journal_event_relations(owner)
                .map_err(store_error)
        })
        .await
    }

    async fn list_journal_event_relations_through(
        &self,
        owner: OwnerId,
        through: Date,
    ) -> Result<Vec<(iaam_core::ids::EventId, iaam_core::event::Relation)>, AppError> {
        self.blocking(move |store| {
            store
                .list_journal_event_relations_through(owner, through)
                .map_err(store_error)
        })
        .await
    }

    async fn list_journal_source_categories(
        &self,
        owner: OwnerId,
        query: JournalSourceCategoryQuery,
    ) -> Result<Vec<String>, AppError> {
        let query = StoredSourceCategoryQuery {
            account: query.account,
            from: query.from,
            to: query.to,
        };
        self.blocking(move |store| {
            store
                .list_journal_source_categories(owner, &query)
                .map_err(store_error)
        })
        .await
    }

    async fn list_decisions(
        &self,
        owner: OwnerId,
        query: DecisionQuery,
    ) -> Result<Vec<DecisionRecord>, AppError> {
        let from = query.from.map(|date| date.to_string());
        let to = query.to.map(|date| date.to_string());
        self.blocking(move |store| {
            store
                .list_decisions(owner, from.as_deref(), to.as_deref())
                .map(|rows| {
                    rows.into_iter()
                        .map(|row| DecisionRecord {
                            operation: row.operation,
                            declared_by: row.declared_by,
                            actor_scope: row.actor_scope.and_then(|scope| match scope.as_str() {
                                "owner" => Some(Scope::Owner),
                                "agent" => Some(Scope::Agent),
                                "read_only" => Some(Scope::ReadOnly),
                                _ => None,
                            }),
                            subject: row.subject,
                            decision: row.decision,
                            undo: row.undo,
                            recorded_at: row.recorded_at,
                        })
                        .collect()
                })
                .map_err(store_error)
        })
        .await
    }

    async fn record_decision(
        &self,
        owner: OwnerId,
        declared_by: iaam_core::ids::PrincipalId,
        operation: String,
        subject: String,
        decision: serde_json::Value,
        undo: String,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .record_decision(
                    owner,
                    Some(declared_by),
                    &operation,
                    &subject,
                    &decision,
                    &undo,
                )
                .map_err(store_error)
        })
        .await
    }

    async fn event_chain(
        &self,
        owner: OwnerId,
        event: iaam_core::ids::EventId,
    ) -> Result<Vec<RecordedEvent>, AppError> {
        self.blocking(move |store| store.event_chain(owner, event).map_err(store_error))
            .await
    }

    async fn load_contour(
        &self,
        owner: OwnerId,
        contour: ContourId,
        version: ContourVersion,
    ) -> Result<Option<ContourDefinition>, AppError> {
        self.blocking(move |store| {
            store
                .load_contour(owner, contour, version)
                .map_err(store_error)
        })
        .await
    }

    async fn latest_contour_version(
        &self,
        owner: OwnerId,
        contour: ContourId,
    ) -> Result<Option<ContourVersion>, AppError> {
        self.blocking(move |store| {
            store
                .latest_contour_version(owner, contour)
                .map_err(store_error)
        })
        .await
    }

    async fn insert_contour_version(
        &self,
        owner: OwnerId,
        definition: ContourDefinition,
        title: String,
        accounts: Vec<AccountId>,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .insert_contour_version(owner, &definition, &title, &accounts)
                .map_err(store_error)
        })
        .await
    }

    async fn upsert_account(&self, owner: OwnerId, account: AccountView) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .upsert_account(&AccountRecord {
                    id: account.id,
                    owner,
                    title: account.title,
                    institution: account.institution,
                })
                .map_err(store_error)
        })
        .await
    }

    async fn list_account_details(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<AccountDetailView>, AppError> {
        self.blocking(move |store| {
            let accounts = store.list_account_details(owner).map_err(store_error)?;
            Ok(accounts.into_iter().map(account_detail_view).collect())
        })
        .await
    }

    async fn replace_account_aliases(
        &self,
        owner: OwnerId,
        account: AccountId,
        aliases: Vec<AccountAliasView>,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            let aliases: Vec<AccountAliasRecord> = aliases
                .into_iter()
                .map(|alias| AccountAliasRecord {
                    value: alias.value,
                    interval: AliasInterval {
                        valid_from: alias.valid_from,
                        valid_to: alias.valid_to,
                    },
                })
                .collect();
            store
                .replace_account_aliases(owner, account, &aliases)
                .map_err(store_error)
        })
        .await
    }

    async fn replace_account_declarations(
        &self,
        owner: OwnerId,
        account: AccountId,
        declarations: AccountDeclarations,
    ) -> Result<AccountDeclarationsRecorded, AppError> {
        self.blocking(move |store| {
            let declarations = StoredAccountDeclarations {
                identity: declared(declarations.identity, |identity| StoredAccountIdentity {
                    provider: identity.provider,
                    provider_account_id: identity.provider_account_id,
                }),
                cash_class: declared(declarations.cash_class, |class| class),
                negative_balance_expectation: declared(
                    declarations.negative_balance_expectation,
                    |expectation| expectation,
                ),
            };
            let recorded = store
                .replace_account_declarations(owner, account, &declarations)
                .map_err(|error| match error {
                    // Another of the owner's accounts already answers to this
                    // identity. A `500` would send him looking for a fault
                    // instead of at the account that holds it.
                    iaam_store::StoreError::AlreadyExists { what } => AppError::Conflict {
                        what: format!("{what}: withdraw it there first"),
                    },
                    iaam_store::StoreError::NotFound { what, id } => {
                        AppError::NotFound { what, id }
                    }
                    other => store_error(other),
                })?;
            Ok(AccountDeclarationsRecorded {
                account: account_detail_view(recorded.account),
                previous_identity: recorded
                    .previous_identity
                    .map(|identity| AccountIdentityView {
                        provider: identity.provider,
                        provider_account_id: identity.provider_account_id,
                    }),
            })
        })
        .await
    }

    async fn list_contours(&self, owner: OwnerId) -> Result<Vec<ContourView>, AppError> {
        self.blocking(move |store| contour_views(store, owner))
            .await
    }

    async fn report_default_contour(&self, owner: OwnerId) -> Result<Option<ContourId>, AppError> {
        self.blocking(move |store| store.report_default_contour(owner).map_err(store_error))
            .await
    }

    async fn record_report_default_contour(
        &self,
        owner: OwnerId,
        contour: ContourId,
    ) -> Result<bool, AppError> {
        self.blocking(move |store| {
            store
                .record_report_default_contour(owner, contour)
                .map_err(store_error)
        })
        .await
    }

    async fn withdraw_report_default_contour(
        &self,
        owner: OwnerId,
    ) -> Result<Option<ContourId>, AppError> {
        self.blocking(move |store| {
            store
                .withdraw_report_default_contour(owner)
                .map_err(store_error)
        })
        .await
    }

    async fn broker_account_binding(
        &self,
        owner: OwnerId,
        account: AccountId,
        broker: &BrokerCode,
    ) -> Result<Option<String>, AppError> {
        let broker = broker.clone();
        self.blocking(move |store| {
            store
                .broker_account_binding(owner, account, &broker)
                .map_err(store_error)
        })
        .await
    }

    async fn broker_account_bindings(
        &self,
        owner: OwnerId,
    ) -> Result<std::collections::BTreeMap<AccountId, BrokerCode>, AppError> {
        self.blocking(move |store| store.broker_account_bindings(owner).map_err(store_error))
            .await
    }

    async fn record_broker_account_binding(
        &self,
        owner: OwnerId,
        account: AccountId,
        broker: &BrokerCode,
        broker_account: String,
    ) -> Result<(), AppError> {
        let broker = broker.clone();
        self.blocking(move |store| {
            store
                .record_broker_account_binding(owner, account, &broker, &broker_account)
                .map_err(binding_error)
        })
        .await
    }

    async fn list_open_sync_refusals(
        &self,
        owner: OwnerId,
        account: AccountId,
        source: &str,
        from: Date,
        to: Date,
    ) -> Result<Vec<SyncRefusalRecord>, AppError> {
        let source = source.to_owned();
        self.blocking(move |store| {
            store
                .list_open_sync_refusals(owner, account, &source, &iso(from), &iso(to))
                .map_err(store_error)
        })
        .await
    }

    async fn settle_sync_refusals_besides(
        &self,
        filter: SyncRefusalFilter,
        row_keys: &[String],
    ) -> Result<(), AppError> {
        let row_keys = row_keys.to_vec();
        self.blocking(move |store| {
            store
                .settle_sync_refusals_besides(&filter, &row_keys)
                .map_err(store_error)
        })
        .await
    }

    async fn latest_broker_portfolio_snapshot(
        &self,
        owner: OwnerId,
        account: AccountId,
        broker: &str,
    ) -> Result<Option<BrokerPortfolioSnapshot>, AppError> {
        let broker = broker.to_owned();
        self.blocking(move |store| {
            store
                .latest_broker_portfolio_snapshot(owner, account, &broker)
                .map_err(store_error)
        })
        .await
    }

    async fn broker_blocked_arrivals(
        &self,
        owner: OwnerId,
        account: AccountId,
        broker: &str,
        instrument: InstrumentId,
    ) -> Result<Vec<BrokerBlockedArrivalRecord>, AppError> {
        let broker = broker.to_owned();
        self.blocking(move |store| {
            store
                .broker_blocked_arrivals(owner, account, &broker, instrument)
                .map_err(store_error)
        })
        .await
    }

    async fn broker_sync_targets(&self, owner: OwnerId) -> Result<BrokerSyncTargets, AppError> {
        self.blocking(move |store| store.broker_sync_targets(owner).map_err(store_error))
            .await
    }

    async fn list_accounts(&self, owner: OwnerId) -> Result<Vec<AccountView>, AppError> {
        self.blocking(move |store| {
            let accounts = store.list_accounts(owner).map_err(store_error)?;
            Ok(accounts
                .into_iter()
                .map(|record| AccountView {
                    id: record.id,
                    title: record.title,
                    institution: record.institution,
                })
                .collect())
        })
        .await
    }

    async fn list_account_activity(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<AccountActivityView>, AppError> {
        self.blocking(move |store| {
            let activity = store.list_account_activity(owner).map_err(store_error)?;
            Ok(activity
                .into_iter()
                .map(|record: AccountActivityRecord| AccountActivityView {
                    account: record.account,
                    has_business_fact: record.has_business_fact,
                    first_effective_date: record.first_effective_date,
                    last_effective_date: record.last_effective_date,
                })
                .collect())
        })
        .await
    }

    async fn list_control_assertions(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<Vec<ControlAssertionView>, AppError> {
        self.blocking(move |store| {
            let assertions = store
                .list_control_assertions(owner, account)
                .map_err(store_error)?;
            Ok(assertions
                .into_iter()
                .map(|record: ControlAssertionRecord| ControlAssertionView {
                    account: record.account,
                    period: record.period,
                    point: record.point,
                    dimension: record.dimension,
                    reconstructed_opening: record.reconstructed_opening,
                })
                .collect())
        })
        .await
    }

    async fn list_account_scope_exclusions(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<AccountScopeExclusionView>, AppError> {
        self.blocking(move |store| {
            let exclusions = store
                .list_account_scope_exclusions(owner)
                .map_err(store_error)?;
            Ok(exclusions
                .into_iter()
                .map(
                    |record: AccountScopeExclusionRecord| AccountScopeExclusionView {
                        account: record.account,
                        reason: record.reason,
                    },
                )
                .collect())
        })
        .await
    }

    async fn record_account_scope_exclusion(
        &self,
        owner: OwnerId,
        exclusion: AccountScopeExclusionView,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .record_account_scope_exclusion(
                    owner,
                    &AccountScopeExclusionRecord {
                        account: exclusion.account,
                        reason: exclusion.reason,
                    },
                )
                .map_err(store_error)
        })
        .await
    }

    async fn clear_account_scope_exclusion(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .clear_account_scope_exclusion(owner, account)
                .map_err(store_error)
        })
        .await
    }

    async fn list_account_retirements(
        &self,
        owner: OwnerId,
    ) -> Result<AccountRetirementsView, AppError> {
        self.blocking(move |store| {
            let held = store.list_account_retirements(owner).map_err(store_error)?;
            Ok(AccountRetirementsView {
                revision: held.revision,
                statements: held.statements,
            })
        })
        .await
    }

    async fn record_account_retirement(
        &self,
        owner: OwnerId,
        retirement: AccountRetirement,
    ) -> Result<RetirementRevision, AppError> {
        self.blocking(move |store| {
            store
                .record_account_retirement(owner, &retirement)
                .map_err(store_error)
        })
        .await
    }

    async fn withdraw_account_retirement(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<RetirementRevision, AppError> {
        self.blocking(move |store| {
            store
                .withdraw_account_retirement(owner, account)
                .map_err(store_error)
        })
        .await
    }

    async fn list_account_retractions(&self, owner: OwnerId) -> Result<Vec<AccountId>, AppError> {
        self.blocking(move |store| store.list_account_retractions(owner).map_err(store_error))
            .await
    }

    async fn record_account_retraction(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .record_account_retraction(owner, account)
                .map_err(store_error)
        })
        .await
    }

    async fn withdraw_account_retraction(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .withdraw_account_retraction(owner, account)
                .map_err(store_error)
        })
        .await
    }

    async fn list_account_transfer_statements(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<AccountTransferStatementView>, AppError> {
        self.blocking(move |store| {
            let statements = store
                .list_account_transfer_statements(owner)
                .map_err(store_error)?;
            Ok(statements
                .into_iter()
                .map(
                    |record: AccountTransferStatementRecord| AccountTransferStatementView {
                        account: record.account,
                        partners: record.partners,
                    },
                )
                .collect())
        })
        .await
    }

    async fn record_account_transfer_statement(
        &self,
        owner: OwnerId,
        statement: AccountTransferStatementView,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .record_account_transfer_statement(owner, statement.account, &statement.partners)
                .map_err(store_error)
        })
        .await
    }

    async fn record_account_transfer_statements(
        &self,
        owner: OwnerId,
        statements: Vec<AccountTransferStatementView>,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            let records: Vec<AccountTransferStatementRecord> = statements
                .into_iter()
                .map(|statement| AccountTransferStatementRecord {
                    account: statement.account,
                    partners: statement.partners,
                })
                .collect();
            store
                .record_account_transfer_statements(owner, &records)
                .map_err(store_error)
        })
        .await
    }

    async fn clear_account_transfer_statement(
        &self,
        owner: OwnerId,
        account: AccountId,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .clear_account_transfer_statement(owner, account)
                .map_err(store_error)
        })
        .await
    }

    async fn get_period_close(
        &self,
        owner: OwnerId,
        contour: ContourId,
        period: iaam_core::period_close::Period,
    ) -> Result<Option<iaam_core::period_close::ClosedPeriod>, AppError> {
        self.blocking(move |store| {
            store
                .get_period_close(owner, contour, period)
                .map_err(store_error)
        })
        .await
    }

    async fn list_period_closes(
        &self,
        owner: OwnerId,
        contour: ContourId,
    ) -> Result<Vec<iaam_core::period_close::ClosedPeriod>, AppError> {
        self.blocking(move |store| {
            store
                .list_period_closes(owner, contour)
                .map_err(store_error)
        })
        .await
    }

    async fn record_period_close(
        &self,
        owner: OwnerId,
        close: iaam_core::period_close::ClosedPeriod,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .record_period_close(owner, &close)
                .map_err(store_error)
        })
        .await
    }

    async fn list_no_activity_confirmations(
        &self,
        owner: OwnerId,
        contour: ContourId,
        period: iaam_core::period_close::Period,
    ) -> Result<Vec<iaam_core::period_close::NoActivityConfirmation>, AppError> {
        self.blocking(move |store| {
            store
                .list_no_activity_confirmations(owner, contour, period)
                .map_err(store_error)
        })
        .await
    }

    async fn record_no_activity_confirmation(
        &self,
        owner: OwnerId,
        confirmation: iaam_core::period_close::NoActivityConfirmation,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .record_no_activity_confirmation_if_open(owner, &confirmation)
                .map_err(store_error)
        })
        .await
    }

    async fn delete_no_activity_confirmation(
        &self,
        owner: OwnerId,
        contour: ContourId,
        account: AccountId,
        period: iaam_core::period_close::Period,
    ) -> Result<bool, AppError> {
        self.blocking(move |store| {
            store
                .delete_no_activity_confirmation_if_open(owner, contour, account, period)
                .map_err(store_error)
        })
        .await
    }

    async fn close_period_atomically(
        &self,
        owner: OwnerId,
        contour: ContourId,
        period: iaam_core::period_close::Period,
        note: Option<String>,
    ) -> Result<crate::scenarios::period_close::ClosePeriodOutcome, AppError> {
        use crate::scenarios::categories::index_from_stored;
        use crate::scenarios::period_close::{
            ClosePeriodOutcome, PeriodCloseSnapshot, compute_period_close_status,
        };
        use iaam_core::period_close::ClosedPeriod;
        use time::OffsetDateTime;

        self.blocking(move |store| {
            store.with_immediate_transaction(store_error, |tx| {
                let contour_version = tx
                    .latest_contour_version(owner, contour)
                    .map_err(store_error)?
                    .ok_or_else(|| AppError::NotFound {
                        what: "contour",
                        id: contour.0.to_string(),
                    })?;
                let definition = tx
                    .load_contour(owner, contour, contour_version)
                    .map_err(store_error)?
                    .ok_or_else(|| AppError::NotFound {
                        what: "contour",
                        id: contour.0.to_string(),
                    })?;
                let categories = tx
                    .list_categories(owner)
                    .map_err(store_error)?
                    .into_iter()
                    .map(category_view)
                    .collect();
                let rules = tx
                    .list_category_rules(owner)
                    .map_err(store_error)?
                    .into_iter()
                    .map(category_rule_view)
                    .collect();
                let splits = tx.list_event_category_splits(owner).map_err(store_error)?;
                let categories = index_from_stored(categories, rules, splits)?;
                use time::Date;
                let events = tx
                    .load_events_through(owner, Date::MAX)
                    .map_err(store_error)?;
                let retractions = tx.list_account_retractions(owner).map_err(store_error)?;
                let held_retirements = tx
                    .list_account_retirements_in_transaction(owner)
                    .map_err(store_error)?;
                let retirements = AccountRetirementsView {
                    revision: held_retirements.revision,
                    statements: held_retirements.statements,
                };
                let no_activity_confirmations = tx
                    .list_no_activity_confirmations(owner, contour, period)
                    .map_err(store_error)?;
                let closed = tx
                    .get_period_close(owner, contour, period)
                    .map_err(store_error)?;

                let mut status = compute_period_close_status(PeriodCloseSnapshot {
                    contour,
                    contour_version,
                    definition,
                    period,
                    categories,
                    events,
                    retractions,
                    retirements,
                    no_activity_confirmations,
                    closed,
                })?;

                if status.closed.is_some() {
                    return Ok(ClosePeriodOutcome::AlreadyClosed(status));
                }
                if !status.blockers.is_empty() {
                    return Ok(ClosePeriodOutcome::Blocked(status));
                }
                let record = ClosedPeriod {
                    contour,
                    contour_version: status.contour_version,
                    period,
                    closed_at: OffsetDateTime::now_utc(),
                    note,
                };
                tx.record_period_close(owner, &record)
                    .map_err(store_error)?;
                status.closed = Some(record);
                status.can_close = false;
                Ok(ClosePeriodOutcome::Closed(status))
            })
        })
        .await
    }

    async fn save_snapshot(&self, owner: OwnerId, snapshot: Snapshot) -> Result<(), AppError> {
        self.blocking(move |store| store.save_snapshot(owner, &snapshot).map_err(store_error))
            .await
    }

    async fn load_snapshot(
        &self,
        owner: OwnerId,
        contour: ContourId,
        version: ContourVersion,
        lot_rule: LotRuleVersion,
    ) -> Result<Option<Snapshot>, AppError> {
        self.blocking(move |store| {
            store
                .load_snapshot(owner, contour, version, lot_rule)
                .map_err(store_error)
        })
        .await
    }

    async fn request_receipt(
        &self,
        owner: OwnerId,
        route: &str,
        key: &str,
    ) -> Result<Option<RequestReceipt>, AppError> {
        let route = route.to_owned();
        let key = key.to_owned();
        self.blocking(move |store| {
            store
                .request_receipt(owner, &route, &key)
                .map(|found| {
                    found.map(|receipt| RequestReceipt {
                        request_hash: receipt.request_hash,
                        response_status: receipt.response_status,
                        response_body: receipt.response_body,
                    })
                })
                .map_err(store_error)
        })
        .await
    }

    async fn keep_document(&self, document: DocumentToKeep) -> Result<SourceId, AppError> {
        let stored = stored_new_document(document)?;
        self.blocking(move |store| {
            store
                .insert_document(&stored)
                .map(|outcome| match outcome {
                    DocumentStored::Inserted { id }
                    | DocumentStored::AlreadyPresent { existing: id } => id,
                })
                .map_err(store_error)
        })
        .await
    }

    async fn load_document_body(
        &self,
        owner: OwnerId,
        document_hash: RawHash,
    ) -> Result<Option<Vec<u8>>, AppError> {
        self.blocking(move |store| {
            store
                .load_document_by_hash(owner, &document_hash)
                .map(|found| found.map(|document| document.body))
                .map_err(store_error)
        })
        .await
    }

    async fn record_unresolved_accounts(
        &self,
        owner: OwnerId,
        document_hash: RawHash,
        session: ImportSessionId,
        names: Vec<UnresolvedAccountName>,
    ) -> Result<(), AppError> {
        // Flattened to the pair the store writes, here rather than in the store:
        // the reading's own type belongs to the engine that produced it, and a
        // store that took it would be a second crate depending on the shape of
        // a parse result.
        let rows: Vec<(String, u32)> = names
            .into_iter()
            .map(|name| {
                (
                    name.printed,
                    u32::try_from(name.records).unwrap_or(u32::MAX),
                )
            })
            .collect();
        self.blocking(move |store| {
            store
                .record_unresolved_accounts(owner, &document_hash, session.inner(), &rows)
                .map_err(store_error)
        })
        .await
    }

    async fn list_unresolved_accounts(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<UnresolvedAccountView>, AppError> {
        self.blocking(move |store| {
            let records = store.list_unresolved_accounts(owner).map_err(store_error)?;
            Ok(records
                .into_iter()
                .map(|record| UnresolvedAccountView {
                    session: ImportSessionId(record.import_session),
                    document_hash: record.document_hash.as_str().to_owned(),
                    printed: record.printed,
                    records: record.records,
                })
                .collect())
        })
        .await
    }

    async fn list_unresolved_account_sources(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<UnresolvedAccountSourceView>, AppError> {
        self.blocking(move |store| {
            let sources = store
                .list_unresolved_account_sources(owner)
                .map_err(store_error)?;
            Ok(sources
                .into_iter()
                .map(|source| UnresolvedAccountSourceView {
                    document_hash: source.document_hash.as_str().to_owned(),
                    issuer: source.issuer,
                })
                .collect())
        })
        .await
    }

    async fn list_declined_account_names(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<DeclinedAccountNameView>, AppError> {
        self.blocking(move |store| {
            let declined = store
                .list_declined_account_names(owner)
                .map_err(store_error)?;
            Ok(declined
                .into_iter()
                .map(|record| DeclinedAccountNameView {
                    printed: record.printed,
                    reason: record.reason,
                })
                .collect())
        })
        .await
    }

    async fn decline_account_name(
        &self,
        owner: OwnerId,
        declined: DeclinedAccountNameView,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .decline_account_name(owner, &declined.printed, &declined.reason)
                .map_err(store_error)
        })
        .await
    }

    async fn withdraw_declined_account_name(
        &self,
        owner: OwnerId,
        printed: String,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .withdraw_declined_account_name(owner, &printed)
                .map_err(store_error)
        })
        .await
    }

    async fn find_principal(&self, token_hash: String) -> Result<Option<Principal>, AppError> {
        self.blocking(move |store| {
            let found = store.find_token(&token_hash).map_err(store_error)?;
            Ok(found.map(|record| Principal {
                token_id: record.id,
                owner: record.owner,
                scope: scope_from_store(record.scope),
            }))
        })
        .await
    }

    async fn record_token_use(
        &self,
        token_hash: String,
        route: String,
        outcome: String,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .record_token_use(&token_hash, &route, &outcome)
                .map_err(store_error)
        })
        .await
    }

    async fn open_import_session(
        &self,
        owner: OwnerId,
        account: Option<AccountId>,
        source: Option<SourceId>,
        import: Option<ImportId>,
    ) -> Result<ImportSessionView, AppError> {
        self.blocking(move |store| {
            store
                .open_import_session(owner, account, source, import)
                .map(import_session_view)
                .map_err(store_error)
        })
        .await
    }

    async fn import_document_receipt(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        document_hash: RawHash,
    ) -> Result<Option<String>, AppError> {
        self.blocking(move |store| {
            store
                .import_document_receipt(owner, session, &document_hash)
                .map_err(import_session_error)
        })
        .await
    }

    async fn load_import_session(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<ImportSessionView>, AppError> {
        self.blocking(move |store| {
            store
                .load_import_session(owner, session)
                .map(|found| found.map(import_session_view))
                .map_err(store_error)
        })
        .await
    }

    async fn import_plan_reads(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Option<ImportPlanReads>, AppError> {
        self.blocking(move |store| import_plan_reads_of(store, owner, session))
            .await
    }

    async fn list_import_sessions(
        &self,
        owner: OwnerId,
    ) -> Result<Vec<ImportSessionSummaryView>, AppError> {
        self.blocking(move |store| {
            store
                .list_import_sessions(owner)
                .map(|sessions| {
                    sessions
                        .into_iter()
                        .map(import_session_summary_view)
                        .collect()
                })
                .map_err(store_error)
        })
        .await
    }

    async fn add_import_observation(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        row_key: Option<String>,
        concluded: bool,
        payload: String,
    ) -> Result<ImportObservationView, AppError> {
        self.blocking(move |store| {
            store
                .add_import_observation(owner, session, row_key.as_deref(), concluded, &payload)
                .map(import_observation_view)
                .map_err(import_session_error)
        })
        .await
    }

    async fn list_import_observations(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Vec<ImportObservationView>, AppError> {
        self.blocking(move |store| {
            // The owner is checked before the rows are read: a session
            // identifier is not an access right (§14), and the rows themselves
            // carry no owner to filter on.
            store
                .load_import_session(owner, session)
                .map_err(store_error)?
                .ok_or(AppError::NotFound {
                    what: "an import session",
                    id: session.inner().to_string(),
                })?;
            store
                .list_import_observations(session)
                .map(|rows| rows.into_iter().map(import_observation_view).collect())
                .map_err(store_error)
        })
        .await
    }

    async fn record_import_question(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        row: u32,
        asking: NewImportQuestion,
    ) -> Result<ImportQuestionView, AppError> {
        self.blocking(move |store| {
            let asking = StoredNewQuestion {
                question: asking.question,
                alternatives: asking.alternatives,
                prompt: asking.prompt,
            };
            store
                .record_import_question(owner, session, row, &asking)
                .map(import_question_view)
                .map_err(import_session_error)
        })
        .await
    }

    async fn list_import_questions(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Vec<ImportQuestionView>, AppError> {
        self.blocking(move |store| {
            store
                .load_import_session(owner, session)
                .map_err(store_error)?
                .ok_or(AppError::NotFound {
                    what: "an import session",
                    id: session.inner().to_string(),
                })?;
            store
                .list_import_questions(session)
                .map(|rows| rows.into_iter().map(import_question_view).collect())
                .map_err(store_error)
        })
        .await
    }

    async fn answer_import_question(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        answer: String,
    ) -> Result<ImportQuestionView, AppError> {
        self.blocking(move |store| {
            store
                .answer_import_question(owner, session, question, &answer)
                .map(import_question_view)
                .map_err(import_session_error)
        })
        .await
    }
    async fn withdraw_import_answer(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
    ) -> Result<ImportQuestionView, AppError> {
        self.blocking(move |store| {
            store
                .withdraw_import_answer(owner, session, question)
                .map(import_question_view)
                .map_err(import_session_error)
        })
        .await
    }

    async fn attach_import_question_rule(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        question: ImportQuestionId,
        rule: String,
    ) -> Result<ImportQuestionView, AppError> {
        self.blocking(move |store| {
            store
                .attach_import_question_rule(owner, session, question, &rule)
                .map(import_question_view)
                .map_err(import_session_error)
        })
        .await
    }

    async fn attach_import_answer_rule(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        rows: &[u32],
        rule: ClassificationRuleId,
        version: u32,
    ) -> Result<(), AppError> {
        // Owned before the closure, because the closure outlives the borrow the
        // caller lent: `blocking` hands the work to another thread.
        let rows = rows.to_vec();
        self.blocking(move |store| {
            store
                .attach_import_answer_rule(owner, session, &rows, rule, version)
                .map_err(import_session_error)
        })
        .await
    }

    async fn state_import_control_figures(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        figures: Vec<ControlSection>,
    ) -> Result<Vec<ControlSection>, AppError> {
        self.blocking(move |store| {
            let records: Vec<StoredControlFigures> =
                figures.into_iter().map(control_figures_record).collect();
            store
                .state_import_control_figures(owner, session, &records)
                .map_err(import_session_error)?
                .into_iter()
                .map(control_figures_view)
                .collect()
        })
        .await
    }

    async fn list_import_control_figures(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
    ) -> Result<Vec<ControlSection>, AppError> {
        self.blocking(move |store| {
            // The owner is checked before the figures are read, as the rows are:
            // a session identifier is not an access right (§14), and the
            // figures themselves carry no owner to filter on.
            store
                .load_import_session(owner, session)
                .map_err(store_error)?
                .ok_or(AppError::NotFound {
                    what: "an import session",
                    id: session.inner().to_string(),
                })?;
            store
                .list_import_control_figures(session)
                .map_err(store_error)?
                .into_iter()
                .map(control_figures_view)
                .collect()
        })
        .await
    }

    async fn close_import_session(
        &self,
        owner: OwnerId,
        session: ImportSessionId,
        state: ImportSessionState,
    ) -> Result<ImportSessionView, AppError> {
        self.blocking(move |store| {
            store
                .close_import_session(owner, session, session_state_to_store(state))
                .map(import_session_view)
                .map_err(import_session_error)
        })
        .await
    }
}

#[async_trait]
impl InstrumentDirectory for SqliteAdapter {
    async fn record_instrument(&self, record: InstrumentUpsert) -> Result<InstrumentId, AppError> {
        let InstrumentUpsert {
            id,
            kind,
            symbol,
            title,
            currencies,
            lineage,
            metadata,
        } = record;
        self.blocking(move |store| {
            store
                .upsert_instrument(&InstrumentRecord {
                    id,
                    kind,
                    symbol,
                    title,
                    currencies,
                    lineage,
                    metadata,
                    blocked_tca_flag: false,
                })
                .map_err(store_error)?;
            Ok(id)
        })
        .await
    }

    async fn blocked_instrument_handles(&self, id: InstrumentId) -> Result<Vec<String>, AppError> {
        self.blocking(move |store| store.blocked_instrument_handles(id).map_err(store_error))
            .await
    }

    async fn update_blocked_tca_flag(
        &self,
        id: InstrumentId,
        handle: &str,
        blocked_tca_flag: bool,
    ) -> Result<(), AppError> {
        let handle = handle.to_owned();
        self.blocking(move |store| {
            store
                .update_blocked_tca_flag(id, &handle, blocked_tca_flag)
                .map_err(store_error)
        })
        .await
    }

    async fn register_instrument_with_isin(
        &self,
        record: InstrumentUpsert,
        isin: String,
        source: iaam_core::ids::SourceId,
        on: Date,
    ) -> Result<InstrumentId, AppError> {
        self.blocking(move |store| {
            store
                .register_instrument_with_isin(
                    &InstrumentRecord {
                        id: record.id,
                        kind: record.kind,
                        symbol: record.symbol,
                        title: record.title,
                        currencies: record.currencies,
                        lineage: record.lineage,
                        metadata: record.metadata,
                        blocked_tca_flag: false,
                    },
                    &isin,
                    source,
                    on,
                )
                .map_err(resolve_error)
        })
        .await
    }

    async fn record_alias(&self, alias: AliasUpsert) -> Result<(), AppError> {
        let AliasUpsert {
            namespace,
            value,
            instrument,
            interval,
            source,
        } = alias;
        self.blocking(move |store| {
            store
                .record_alias(&AliasRecord {
                    namespace,
                    value,
                    instrument,
                    interval,
                    source,
                })
                .map_err(store_error)
        })
        .await
    }
    async fn resolve(
        &self,
        namespace: &str,
        value: &str,
        on: Date,
    ) -> Result<InstrumentId, AppError> {
        let Some(namespace) = AliasNamespace::from_code(namespace) else {
            return Err(AppError::Invalid {
                field: "namespace".to_owned(),
                expected: "isin, moex_secid, ticker, figi or broker_code".to_owned(),
                actual: namespace.to_owned(),
            });
        };
        let value = value.to_owned();
        self.blocking(move |store| {
            store
                .resolve_instrument(namespace, &value, on)
                .map_err(resolve_error)
        })
        .await
    }

    async fn instrument(&self, id: InstrumentId) -> Result<Option<InstrumentView>, AppError> {
        self.blocking(move |store| {
            store
                .instrument(id)
                .map(|found| found.map(instrument_view))
                .map_err(store_error)
        })
        .await
    }

    async fn list_instruments(&self) -> Result<Vec<InstrumentView>, AppError> {
        self.blocking(|store| {
            store
                .list_instruments()
                .map(|rows| rows.into_iter().map(instrument_view).collect())
                .map_err(store_error)
        })
        .await
    }

    async fn list_aliases(&self) -> Result<Vec<AliasView>, AppError> {
        self.blocking(|store| {
            store
                .list_aliases()
                .map(|rows| rows.into_iter().map(alias_view).collect())
                .map_err(store_error)
        })
        .await
    }

    async fn list_custody_places(&self, owner: OwnerId) -> Result<Vec<CustodyView>, AppError> {
        self.blocking(move |store| {
            store
                .list_custody_places(owner)
                .map(|rows| rows.into_iter().map(custody_view).collect())
                .map_err(store_error)
        })
        .await
    }

    async fn record_custody_place(
        &self,
        owner: OwnerId,
        place: CustodyUpsert,
    ) -> Result<CustodyId, AppError> {
        let CustodyUpsert {
            id,
            title,
            institution,
            origin,
        } = place;
        self.blocking(move |store| {
            store
                .upsert_custody_place(&iaam_store::reference::CustodyRecord {
                    id,
                    owner,
                    title,
                    institution,
                    origin,
                })
                .map_err(store_error)?;
            Ok(id)
        })
        .await
    }
}

#[async_trait]
impl BrokerVault for SqliteAdapter {
    async fn add_access(
        &self,
        owner: OwnerId,
        broker: String,
        environment: BrokerEnvironment,
        token: Zeroizing<String>,
    ) -> Result<BrokerAccessView, AppError> {
        let key = self.key()?;
        let code = BrokerCode::parse(&broker).ok_or_else(|| AppError::Invalid {
            field: "broker".to_owned(),
            expected: "non-empty broker code".to_owned(),
            actual: broker.clone(),
        })?;
        // Leading or trailing whitespace is not part of the token: the broker will reject a header with an extra
        // space, and give a vague reason.
        let token = Zeroizing::new(token.trim().to_owned());
        if token.is_empty() {
            return Err(AppError::Invalid {
                field: "token".to_owned(),
                expected: "non-empty token".to_owned(),
                // The value is not named even here: the error text —
                // exactly what is certain to end up in the log (§14).
                actual: "empty string".to_owned(),
            });
        }

        // This step requires no network access: the contract lists the codes, but
        // does not say what they map to in our system — the dictionary must be populated
        // from our own knowledge (`dictionary_seed`).
        // The contract cross-check is separate and invoked explicitly.
        let Some((dictionary, entries)) = iaam_broker::operation_kind::seed_for(code.as_str())
        else {
            return Err(AppError::Invalid {
                field: "broker".to_owned(),
                expected: "a broker with a known operation-type dictionary".to_owned(),
                actual: code.as_str().to_owned(),
            });
        };
        let entries: Vec<BrokerOperationKind> = entries
            .iter()
            .map(|(source_kind, kind)| BrokerOperationKind {
                source_kind: (*source_kind).to_owned(),
                kind: (*kind).to_owned(),
            })
            .collect();

        // Encrypt before handing off to the blocking task: the plaintext token
        // does not cross a thread boundary and is not copied into the closure.
        let sealed = seal(key, &token);
        let access = NewBrokerAccess {
            id: Uuid::new_v4(),
            owner,
            broker: code,
            // The environment is supplied externally, and this is the only place where it is
            // specified: thereafter it is taken from the record. During setup,
            // the person knows which token they hold. The mapping
            // from the port's vocabulary to the broker's happens here: the adapter is
            // the only component that knows both.
            environment: broker_environment(environment).code().to_owned(),
            // The permission scope is set here rather than supplied externally:
            // trading permissions are never requested under any circumstances (§14).
            scope: BrokerScope::ReadOnly.code().to_owned(),
            nonce: sealed.nonce().to_vec(),
            ciphertext: sealed.ciphertext().to_vec(),
        };
        // Writing and reading back are done in a single blocking task. The
        // setup time is assigned by the store, and constructing the representation here
        // would mean showing the owner a fabricated time; nor can it be read in a second
        // call — the access could be revoked between the two calls.
        let owner_of_access = access.owner;
        let broker_of_access = access.broker.clone();
        let environment_of_access = access.environment.clone();
        self.blocking(move |store| {
            store
                .insert_broker_access_with_operation_kinds(&access, dictionary, &entries)
                .map_err(|error| match error {
                    iaam_store::StoreError::AlreadyExists { what } => AppError::Conflict {
                        what: format!("{what} is already set up: revoke the active one first"),
                    },
                    other => store_error(other),
                })?;

            let stored = store
                .find_broker_access(owner_of_access, &broker_of_access, &environment_of_access)
                .map_err(store_error)?
                .ok_or(AppError::Store(
                    "access was set up but not read back".to_owned(),
                ))?;
            Ok(BrokerAccessView {
                id: stored.id,
                broker: stored.broker.as_str().to_owned(),
                environment: stored.environment,
                scope: stored.scope,
                created_at: stored.created_at,
                revoked_at: stored.revoked_at,
            })
        })
        .await
    }

    async fn list_access(&self, owner: OwnerId) -> Result<Vec<BrokerAccessView>, AppError> {
        // The key is also required when listing: without it, the listed access
        // would promise something unusable, and the issue would have to be diagnosed
        // from an empty broker response rather than the configuration.
        self.key()?;
        self.blocking(move |store| {
            let history = store.broker_access_history(owner).map_err(store_error)?;
            Ok(history
                .into_iter()
                .map(|access| BrokerAccessView {
                    id: access.id,
                    broker: access.broker.as_str().to_owned(),
                    environment: access.environment,
                    scope: access.scope,
                    created_at: access.created_at,
                    revoked_at: access.revoked_at,
                })
                .collect())
        })
        .await
    }

    async fn revoke_access(&self, owner: OwnerId, id: Uuid) -> Result<(), AppError> {
        self.key()?;
        self.blocking(move |store| {
            store.revoke_broker_access(owner, id).map_err(|error| {
                // Missing access is a request error, not a failure of the
                // store: retrying will not fix it, and a `500` would send
                // the owner looking for a fault where none exists. Someone else's access
                // deliberately returns the same response — otherwise it would reveal
                // to an outsider that such a record exists (§14).
                match error {
                    iaam_store::StoreError::NotFound { .. } => AppError::NotFound {
                        what: "broker access",
                        id: id.to_string(),
                    },
                    other => store_error(other),
                }
            })
        })
        .await
    }
}

struct ChannelAccess {
    id: Uuid,
    environment: String,
    scope: String,
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
}

#[async_trait]
impl crate::ports::BrokerDictionary for SqliteAdapter {
    async fn operation_kinds(
        &self,
        broker: &BrokerCode,
    ) -> Result<std::collections::BTreeMap<String, String>, AppError> {
        let broker = broker.clone();
        self.blocking(move |store| store.broker_operation_kinds(&broker).map_err(store_error))
            .await
    }
}
/// The pieces the shared path gathered for one channel: the client's
/// transport inputs plus the port data every channel carries. `instruments`
/// is the adapter itself behind its own port — the one instrument directory
/// this build serves — handed to the channels that resolve external codes
/// against it.
struct ChannelParts {
    environment: Environment,
    token: BrokerToken,
    gateway: Arc<dyn Outbound>,
    source: SourceId,
    dictionary: OperationKindDictionary,
    instruments: Arc<dyn InstrumentDirectory>,
}

fn build_tinkoff_channel(parts: ChannelParts) -> Arc<dyn BrokerChannel> {
    Arc::new(crate::adapters::tinkoff::TinkoffChannel::new(
        TinkoffClient::new(parts.environment, parts.token, parts.gateway),
        parts.source,
        parts.dictionary,
        parts.instruments,
    ))
}

fn build_finam_channel(parts: ChannelParts) -> Arc<dyn BrokerChannel> {
    Arc::new(crate::adapters::finam::FinamChannel::new(
        FinamClient::new(parts.token, parts.gateway),
        parts.source,
        parts.dictionary,
        parts.instruments,
    ))
}

/// How a registry row builds its channel from the shared parts.
type ChannelBuilder = fn(ChannelParts) -> Arc<dyn BrokerChannel>;

/// The broker registry: one row per broker this build opens a channel for —
/// the broker code, then how its channel is built from the access the shared
/// path gathered. The factory's `open` is shared by every row: access
/// lookup, scope and environment checks, token opening and dictionary
/// loading happen once for all. Adding a broker is one builder and one row
/// here, not a branch in the factory.
const CHANNEL_REGISTRY: &[(&str, ChannelBuilder)] = &[
    ("finam", build_finam_channel),
    ("tinkoff", build_tinkoff_channel),
];

/// The broker codes this build opens a channel for, read straight off
/// [`CHANNEL_REGISTRY`] so the two cannot disagree. The sync's factory and
/// the binding route check the same vocabulary with it: a binding kept for a
/// broker no channel can open would stand silently while every sync of it
/// failed.
pub fn supported_brokers() -> impl Iterator<Item = &'static str> {
    CHANNEL_REGISTRY.iter().map(|(name, _)| *name)
}

#[async_trait]
impl BrokerChannelFactory for SqliteAdapter {
    async fn open(
        self: Arc<Self>,
        owner: OwnerId,
        broker: &str,
    ) -> Result<Arc<dyn BrokerChannel>, AppError> {
        let code = BrokerCode::parse(broker).ok_or_else(|| AppError::Invalid {
            field: "broker".to_owned(),
            expected: "a supported broker code".to_owned(),
            actual: broker.to_owned(),
        })?;
        let Some(build) = CHANNEL_REGISTRY
            .iter()
            .find(|entry| entry.0 == code.as_str())
            .map(|(_, build)| build)
        else {
            return Err(AppError::Invalid {
                field: "broker".to_owned(),
                expected: format!(
                    "a broker this build opens a channel for: {}",
                    supported_brokers().collect::<Vec<_>>().join(", ")
                ),
                actual: broker.to_owned(),
            });
        };

        let key = self.key()?.clone();
        let broker = broker.to_owned();
        let access = self
            .blocking(move |store| {
                let mut active = store
                    .broker_access_history(owner)
                    .map_err(store_error)?
                    .into_iter()
                    .filter(|access| {
                        access.broker.as_str() == broker && access.revoked_at.is_none()
                    });
                let Some(first) = active.next() else {
                    return Err(AppError::NotConfigured {
                        what: "broker access",
                    });
                };
                if active.next().is_some() {
                    return Err(AppError::Invalid {
                        field: "broker".to_owned(),
                        expected: "exactly one active access".to_owned(),
                        actual: broker,
                    });
                }
                Ok(ChannelAccess {
                    id: first.id,
                    environment: first.environment,
                    scope: first.scope,
                    nonce: first.nonce,
                    ciphertext: first.ciphertext,
                })
            })
            .await?;

        if BrokerScope::parse(&access.scope) != Some(BrokerScope::ReadOnly) {
            return Err(AppError::Invalid {
                field: "scope".to_owned(),
                expected: BrokerScope::ReadOnly.code().to_owned(),
                actual: access.scope,
            });
        }
        let environment =
            Environment::parse(&access.environment).ok_or_else(|| AppError::Invalid {
                field: "environment".to_owned(),
                expected: "prod or sandbox".to_owned(),
                actual: access.environment.clone(),
            })?;
        let token =
            open(&key, &SealedToken::of(access.nonce, access.ciphertext)).map_err(|_| {
                AppError::NotConfigured {
                    what: "broker access",
                }
            })?;
        let gateway = self.gateway.clone().ok_or(AppError::NotConfigured {
            what: "outbound gateway",
        })?;
        // The dictionary is read here, not during parsing: `iaam-broker` intentionally
        // knows nothing about storage (see its `lib.rs`), and the adapter links
        // them — using the same approach already used for SQLite.
        let code = code.clone();
        let rows = self
            .blocking(move |store| {
                refresh_broker_operation_dictionary(store, &code).map_err(store_error)?;
                store.broker_operation_kinds(&code).map_err(store_error)
            })
            .await?;
        let (dictionary, unreadable) = OperationKindDictionary::build(rows);
        // A dictionary row not understood by this build means that the
        // database is newer than the code. Silently discarding it would turn
        // a known broker code into an unknown one — that is, it would reject
        // the import without its message indicating the mismatch.
        if let Some(first) = unreadable.first() {
            return Err(AppError::Invalid {
                field: "broker_operation_kinds".to_owned(),
                expected: "an operation type known to this build".to_owned(),
                actual: format!("{} -> {}", first.source_kind, first.kind),
            });
        }
        // The same value behind its own port: the channel resolves external
        // codes through the one directory this build serves.
        let instruments: Arc<dyn InstrumentDirectory> = self;
        Ok(build(ChannelParts {
            environment,
            token,
            gateway,
            source: SourceId(access.id),
            dictionary,
            instruments,
        }))
    }
}

/// The stored rule's typed columns, read back into the classifier's own
/// `Movement`.
///
/// The database's `CHECK` already limits the column to `"in"`, `"out"` or
/// `NULL` (spec §4.6): a third value here means a row this store did not
/// write, and it is reported rather than guessed at.
fn movement_from_store(
    value: Option<&str>,
) -> Result<Option<iaam_ingest::classification::Movement>, AppError> {
    match value {
        None => Ok(None),
        Some("in") => Ok(Some(iaam_ingest::classification::Movement::In)),
        Some("out") => Ok(Some(iaam_ingest::classification::Movement::Out)),
        Some(other) => Err(AppError::Store(format!(
            "stored classification rule has an unreadable movement: {other}"
        ))),
    }
}

/// `iaam-store`'s typed columns, read back into the classifier's own
/// [`RuleMatcher`](iaam_ingest::classification::RuleMatcher) and
/// [`Classification`](iaam_ingest::classification::Classification). The port
/// carries these domain values directly — nothing here is opaque text any
/// more, so there is no encoding step, only a mapping from columns to fields.
fn classification_rule_view(
    rule: iaam_store::rules::StoredRule,
) -> Result<ClassificationRuleView, AppError> {
    let matcher = iaam_ingest::classification::RuleMatcher {
        counterparty_account: rule.counterparty_account,
        description_contains: rule.description_contains,
        kind: rule.source_kind,
        source_category: rule.source_category,
        owner_category: rule.owner_category,
        source_code: rule.source_code,
        movement: movement_from_store(rule.movement.as_deref())?,
    };
    let outcome = crate::scenarios::classification::outcome_from(
        &rule.outcome_kind,
        rule.to_account
            .map(|account| account.inner().to_string())
            .as_deref(),
        rule.fee_origin.as_deref(),
        rule.income_kind.as_deref(),
    )?;
    Ok(ClassificationRuleView {
        id: rule.id.inner(),
        version: rule.version,
        matcher,
        outcome,
        created_at: rule.created_at,
        retired_at: rule.retired_at,
        replaces: rule.replaces.map(|id| id.inner()),
    })
}

/// The classifier's own [`RuleMatcher`](iaam_ingest::classification::RuleMatcher)
/// and [`Classification`](iaam_ingest::classification::Classification), spelled
/// as `iaam-store`'s typed columns.
/// The store's answers when a rule write is refused, in this layer's words.
///
/// One mapping for the route's write and the one an answer makes inside its
/// transaction: two would eventually word one refusal two ways.
fn rule_error(replaces: Option<Uuid>) -> impl FnOnce(iaam_store::StoreError) -> AppError {
    move |error| match error {
        iaam_store::StoreError::NotFound { .. } => AppError::NotFound {
            what: "an active classification rule",
            id: replaces.map_or_else(String::new, |id| id.to_string()),
        },
        iaam_store::StoreError::AlreadyExists { what } => AppError::Conflict {
            what: what.to_owned(),
        },
        other => store_error(other),
    }
}

fn new_rule_from_domain(
    matcher: &iaam_ingest::classification::RuleMatcher,
    outcome: iaam_ingest::classification::Classification,
) -> iaam_store::rules::NewRule {
    let named = crate::scenarios::classification::classified_as(outcome);
    iaam_store::rules::NewRule {
        counterparty_account: matcher.counterparty_account.clone(),
        description_contains: matcher.description_contains.clone(),
        source_kind: matcher.kind.clone(),
        source_category: matcher.source_category.clone(),
        owner_category: matcher.owner_category.clone(),
        source_code: matcher.source_code.clone(),
        movement: matcher.movement.map(|movement| {
            match movement {
                iaam_ingest::classification::Movement::In => "in",
                iaam_ingest::classification::Movement::Out => "out",
            }
            .to_owned()
        }),
        outcome_kind: named.kind.to_owned(),
        to_account: named.to,
        fee_origin: named.origin.map(str::to_owned),
        income_kind: named.income_kind.map(str::to_owned),
    }
}

#[async_trait]
impl ClassificationRuleStore for SqliteAdapter {
    async fn list_rules(&self, owner: OwnerId) -> Result<Vec<ClassificationRuleView>, AppError> {
        self.blocking(move |store| {
            let rules = store.rule_history(owner).map_err(store_error)?;
            rules.into_iter().map(classification_rule_view).collect()
        })
        .await
    }

    async fn create_rule(
        &self,
        owner: OwnerId,
        matcher: iaam_ingest::classification::RuleMatcher,
        outcome: iaam_ingest::classification::Classification,
        replaces: Option<Uuid>,
    ) -> Result<ClassificationRuleView, AppError> {
        self.blocking(move |store| {
            let rule = new_rule_from_domain(&matcher, outcome);
            let stored = match replaces {
                Some(previous) => store.amend_rule(owner, ClassificationRuleId(previous), rule),
                None => store.insert_rule(owner, rule),
            }
            .map_err(rule_error(replaces))?;
            classification_rule_view(stored)
        })
        .await
    }

    async fn retire_rule(&self, owner: OwnerId, id: Uuid) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .retire_rule(owner, ClassificationRuleId(id))
                .map_err(|error| match error {
                    iaam_store::StoreError::NotFound { .. } => AppError::NotFound {
                        what: "an active classification rule",
                        id: id.to_string(),
                    },
                    other => store_error(other),
                })
        })
        .await
    }
}

fn category_store_error(error: iaam_store::StoreError) -> AppError {
    match error {
        iaam_store::StoreError::CategoryGroupRetired { id } => {
            AppError::CategoryGroupRetired { id }
        }
        iaam_store::StoreError::NotFound { what, id } => AppError::NotFound { what, id },
        iaam_store::StoreError::AlreadyExists { what } => AppError::Conflict {
            what: what.to_owned(),
        },
        other => store_error(other),
    }
}

fn category_group_view(
    id: Uuid,
    title: String,
    retired_at: Option<String>,
    is_income: bool,
) -> CategoryGroupView {
    CategoryGroupView {
        id: CategoryGroupId(id),
        title,
        retired_at,
        is_income,
    }
}

fn category_view(row: iaam_store::categories::CategoryRow) -> CategoryView {
    CategoryView {
        id: CategoryId(row.id),
        group: CategoryGroupId(row.group_id),
        title: row.title,
        retired_at: row.retired_at,
    }
}

/// `iaam-store`'s typed `matcher` is the port's `CategoryMatcher` directly:
/// nothing here is opaque text, so there is no encoding step, only a field
/// move.
fn category_rule_view(row: iaam_store::categories::CategoryRuleRow) -> CategoryRuleView {
    CategoryRuleView {
        id: row.id,
        version: row.version,
        matcher: row.matcher,
        category: row.category,
        valid_from: row.valid_from,
        valid_to: row.valid_to,
        created_at: row.created_at,
        retired_at: row.retired_at,
        replaces: row.replaces,
    }
}

#[async_trait]
impl CategoryStore for SqliteAdapter {
    async fn create_group(
        &self,
        owner: OwnerId,
        title: String,
        is_income: bool,
    ) -> Result<CategoryGroupView, AppError> {
        self.blocking(move |store| {
            let id = store
                .insert_category_group_of_kind(owner, &title, is_income)
                .map_err(category_store_error)?;
            Ok(category_group_view(id, title, None, is_income))
        })
        .await
    }
    async fn list_groups(&self, owner: OwnerId) -> Result<Vec<CategoryGroupView>, AppError> {
        self.blocking(move |store| {
            store
                .list_groups(owner)
                .map(|rows| {
                    rows.into_iter()
                        .map(|row| {
                            category_group_view(row.id, row.title, row.retired_at, row.is_income)
                        })
                        .collect()
                })
                .map_err(category_store_error)
        })
        .await
    }

    async fn retire_group(&self, owner: OwnerId, id: CategoryGroupId) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .retire_category_group(owner, id.inner())
                .map_err(category_store_error)
        })
        .await
    }

    async fn list_categories(&self, owner: OwnerId) -> Result<Vec<CategoryView>, AppError> {
        self.blocking(move |store| {
            store
                .list_categories(owner)
                .map(|rows| rows.into_iter().map(category_view).collect())
                .map_err(category_store_error)
        })
        .await
    }

    async fn create_category(
        &self,
        owner: OwnerId,
        group: CategoryGroupId,
        title: String,
    ) -> Result<CategoryView, AppError> {
        self.blocking(move |store| {
            let id = store
                .insert_category(owner, group.inner(), &title)
                .map_err(category_store_error)?;
            Ok(CategoryView {
                id: CategoryId(id),
                group,
                title,
                retired_at: None,
            })
        })
        .await
    }

    async fn retire_category(&self, owner: OwnerId, id: CategoryId) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .retire_category(owner, id.inner())
                .map_err(category_store_error)
        })
        .await
    }

    async fn list_category_rules(&self, owner: OwnerId) -> Result<Vec<CategoryRuleView>, AppError> {
        self.blocking(move |store| {
            store
                .list_category_rules(owner)
                .map(|rows| rows.into_iter().map(category_rule_view).collect())
                .map_err(category_store_error)
        })
        .await
    }

    async fn create_category_rule(
        &self,
        owner: OwnerId,
        rule: CategoryRuleUpsert,
        replaces: Option<CategoryRuleId>,
    ) -> Result<CategoryRuleView, AppError> {
        self.blocking(move |store| {
            let store_rule = NewCategoryRule {
                matcher: rule.matcher,
                category: rule.category.inner(),
                valid_from: rule.valid_from,
                valid_to: rule.valid_to,
            };
            let row = match replaces {
                Some(previous) => store.amend_category_rule(owner, previous, store_rule),
                None => store.insert_category_rule(owner, store_rule, None),
            }
            .map_err(category_store_error)?;
            Ok(category_rule_view(row))
        })
        .await
    }

    async fn retire_category_rule(
        &self,
        owner: OwnerId,
        id: CategoryRuleId,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .retire_category_rule(owner, id)
                .map_err(category_store_error)
        })
        .await
    }

    async fn rebuild_category_index(&self, owner: OwnerId) -> Result<u32, AppError> {
        self.blocking(move |store| {
            store
                .rebuild_category_index(owner)
                .map_err(category_store_error)
        })
        .await
    }

    async fn put_event_category_split(
        &self,
        owner: OwnerId,
        event: iaam_core::ids::EventId,
        currency: CurrencyCode,
        lines: Vec<iaam_core::category::CategorySplitLine>,
    ) -> Result<(), AppError> {
        self.blocking(move |store| {
            store
                .put_event_category_split(owner, event, currency, &lines)
                .map_err(category_store_error)
        })
        .await
    }

    async fn get_event_category_split(
        &self,
        owner: OwnerId,
        event: iaam_core::ids::EventId,
    ) -> Result<Option<crate::ports::EventCategorySplitView>, AppError> {
        self.blocking(move |store| {
            let rows = store
                .get_event_category_split(owner, event)
                .map_err(category_store_error)?;
            let Some(first) = rows.first() else {
                return Ok(None);
            };
            let currency = first.currency;
            let lines = rows
                .into_iter()
                .map(|row| iaam_core::category::CategorySplitLine {
                    category: row.category,
                    amount: row.amount,
                })
                .collect();
            Ok(Some(crate::ports::EventCategorySplitView {
                event,
                currency,
                lines,
            }))
        })
        .await
    }

    async fn delete_event_category_split(
        &self,
        owner: OwnerId,
        event: iaam_core::ids::EventId,
    ) -> Result<bool, AppError> {
        self.blocking(move |store| {
            store
                .delete_event_category_split(owner, event)
                .map_err(category_store_error)
        })
        .await
    }

    async fn list_event_category_splits(
        &self,
        owner: OwnerId,
    ) -> Result<
        std::collections::BTreeMap<
            iaam_core::ids::EventId,
            Vec<iaam_core::category::CategorySplitLine>,
        >,
        AppError,
    > {
        self.blocking(move |store| {
            store
                .list_event_category_splits(owner)
                .map_err(category_store_error)
        })
        .await
    }
}

/// Convert the port environment to the broker environment.
///
/// A conversion, not a shared type: the transport invokes the port and knows nothing about `iaam-broker`
/// — the architecture guard checks this.
const fn broker_environment(environment: BrokerEnvironment) -> Environment {
    match environment {
        BrokerEnvironment::Prod => Environment::Prod,
        BrokerEnvironment::Sandbox => Environment::Sandbox,
    }
}

/// A credential the moment it is minted: the record the database keeps, the
/// hash stored beside it, and the secret handed out exactly once.
///
/// **This is the only place that builds a token record.** Issuance used to be
/// written twice — once in `issue_token` and once in the CLI's claim path,
/// which needed its decision and its insert inside one transaction and so
/// assembled a record of its own. The second copy was the one that minted the
/// **owner's** token, and a change here — a longer secret, a different hash,
/// another field worth recording — would have left it silently on the old
/// behaviour with nothing failing to say so.
struct MintedToken {
    record: TokenRecord,
    hash: String,
    /// The token in the clear. Never logged, never stored: only `issued`
    /// lets it out, and only once (§14).
    secret: String,
}

impl MintedToken {
    /// 32 bytes from the system source, not a «long enough» string: a token is
    /// the key to someone else's money, and its strength is set here once for
    /// the whole system.
    ///
    /// Minting happens before any database work: a failure of the randomness
    /// source must not look like a store failure, and a secret obtained by
    /// unknown means must never be issued at all.
    fn mint(owner: OwnerId, label: String, scope: Scope) -> Result<Self, AppError> {
        let secret = secret_hex(32)?;
        let hash = hash_token(&secret);
        Ok(Self {
            record: TokenRecord {
                id: Uuid::new_v4(),
                owner,
                label,
                scope: scope_to_store(scope),
                revoked: false,
            },
            hash,
            secret,
        })
    }

    /// Writes the record and the hash. The secret is not among them, so a leak
    /// of the database file does not grant access to the API (§14).
    fn store(&self, store: &SqliteStore) -> Result<(), AppError> {
        store
            .insert_token(&self.record, &self.hash)
            .map_err(store_error)
    }

    /// The token in the clear, released once. Consumes the mint: there is no
    /// second call, and nowhere to read the secret from afterwards.
    fn issued(self) -> IssuedToken {
        IssuedToken {
            id: self.record.id,
            token: self.secret,
            label: self.record.label,
            scope: scope_from_store(self.record.scope),
        }
    }
}

/// The driver's own error, reported as a store failure. Generic over `Into`
/// so that the driver type is not named here: `iaam-app` depends on
/// `iaam-store`, not on `rusqlite`.
fn sqlite_error(error: impl Into<iaam_store::StoreError>) -> AppError {
    store_error(error.into())
}

#[async_trait]
impl TokenAdmin for SqliteAdapter {
    async fn sole_owner(&self) -> Result<SoleOwner, AppError> {
        self.blocking(move |store| {
            let found = store.sole_token_owner().map_err(store_error)?;
            Ok(match found {
                StoredSoleOwner::None => SoleOwner::None,
                StoredSoleOwner::Single(owner) => SoleOwner::Single(owner),
                StoredSoleOwner::Several => SoleOwner::Several,
            })
        })
        .await
    }

    /// Claiming: the instance is checked to be unclaimed and its owner token is
    /// created under one `BEGIN IMMEDIATE` write transaction, held for the whole
    /// blocking call.
    ///
    /// Two console processes starting at the same instant used to be able to
    /// both observe an empty token table and create owners with unrelated
    /// portfolios. Nothing in the schema forbids a second owner, so the
    /// transaction is the only thing that does (ADR-0003).
    ///
    /// The mint happens outside the transaction on purpose — see
    /// `MintedToken::mint`. A secret minted for a claim that is then refused is
    /// simply dropped: it was never written, printed, or logged.
    async fn claim_owner(&self, label: String) -> Result<IssuedToken, AppError> {
        let minted = MintedToken::mint(OwnerId::new_random(), label, Scope::Owner)?;
        self.blocking(move |store| {
            // The loser of the race must wait for the winner's transaction
            // rather than fail at once as «database is locked».
            store
                .set_busy_timeout(std::time::Duration::from_secs(5))
                .map_err(sqlite_error)?;
            store.with_immediate_transaction(sqlite_error, |store| {
                if !matches!(
                    store.sole_token_owner().map_err(store_error)?,
                    StoredSoleOwner::None
                ) {
                    // Not a store failure: a second owner token is issued by
                    // `issue_token`, and retrying the claim will never work.
                    return Err(AppError::Conflict {
                        what: "instance is already claimed".to_owned(),
                    });
                }
                minted.store(store)
            })?;
            Ok(minted.issued())
        })
        .await
    }

    /// Token issuance: 32 random bytes, the hash goes into the database, the token itself goes out.
    ///
    /// The token is returned in plaintext exactly once — only the hash remains
    /// in the database, so a leak of the database file does not grant access to
    /// the API (§14). The record, the secret and the hash all come from
    /// `MintedToken`, which is what `claim_owner` mints too.
    async fn issue_token(
        &self,
        owner: OwnerId,
        label: String,
        scope: Scope,
    ) -> Result<IssuedToken, AppError> {
        let minted = MintedToken::mint(owner, label, scope)?;
        self.blocking(move |store| {
            minted.store(store)?;
            Ok(minted.issued())
        })
        .await
    }

    async fn list_tokens(&self, owner: OwnerId) -> Result<Vec<TokenView>, AppError> {
        self.blocking(move |store| {
            let tokens = store.list_tokens(owner).map_err(store_error)?;
            Ok(tokens
                .into_iter()
                .map(|token| TokenView {
                    id: token.id,
                    label: token.label,
                    scope: scope_from_store(token.scope),
                    created_at: token.created_at,
                    revoked_at: token.revoked_at,
                })
                .collect())
        })
        .await
    }

    async fn revoke_token(&self, owner: OwnerId, id: Uuid) -> Result<(), AppError> {
        self.blocking(move |store| {
            store.revoke_token(owner, id).map_err(|error| {
                // A missing token is a request error, not a storage
                // failure: retrying will not fix it. A token belonging to someone else deliberately produces
                // the same response — otherwise it would tell
                // an outsider that such a record exists (§14).
                match error {
                    iaam_store::StoreError::NotFound { .. } => AppError::NotFound {
                        what: "token",
                        id: id.to_string(),
                    },
                    other => store_error(other),
                }
            })
        })
        .await
    }
}

/// The port's account, as the store's row.
///
/// Both halves of the identity or neither: one half alone would be stored as no
/// identity at all, and the transport refuses that shape before it reaches here.
fn account_detail_record(owner: OwnerId, account: AccountDetailView) -> AccountDetailRecord {
    AccountDetailRecord {
        id: account.id,
        owner,
        title: account.title,
        institution: account.institution,
        identity: account.provider.zip(account.provider_account_id).map(
            |(provider, provider_account_id)| AccountIdentity {
                provider,
                provider_account_id,
            },
        ),
        cash_class: account.cash_class,
        negative_balance_expectation: account.negative_balance_expectation,
        declared_by: account.declared_by,
        aliases: account
            .aliases
            .into_iter()
            .map(|alias| AccountAliasRecord {
                value: alias.value,
                interval: AliasInterval {
                    valid_from: alias.valid_from,
                    valid_to: alias.valid_to,
                },
            })
            .collect(),
    }
}

/// The store's row, as the port's account.
/// One declaration across the port boundary, value mapped and the three states
/// kept.
///
/// Written once rather than three times: a hand-written `match` per field is
/// three chances to map [`Declared::Cleared`] onto `Untouched`, and that mistake
/// reads as «the owner withdrew nothing» while silently keeping a statement he
/// withdrew.
fn declared<T, U>(declared: Declared<T>, value: impl FnOnce(T) -> U) -> StoredDeclared<U> {
    match declared {
        Declared::Untouched => StoredDeclared::Untouched,
        Declared::Cleared => StoredDeclared::Cleared,
        Declared::Stated(stated) => StoredDeclared::Stated(value(stated)),
    }
}

fn account_detail_view(record: AccountDetailRecord) -> AccountDetailView {
    let (provider, provider_account_id) = match record.identity {
        Some(identity) => (Some(identity.provider), Some(identity.provider_account_id)),
        None => (None, None),
    };
    AccountDetailView {
        id: record.id,
        title: record.title,
        institution: record.institution,
        provider,
        provider_account_id,
        cash_class: record.cash_class,
        negative_balance_expectation: record.negative_balance_expectation,
        declared_by: record.declared_by,
        aliases: record
            .aliases
            .into_iter()
            .map(|alias| AccountAliasView {
                value: alias.value,
                valid_from: alias.interval.valid_from,
                valid_to: alias.interval.valid_to,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn broker_context(
        deadline: Option<std::time::Instant>,
    ) -> crate::ports::BrokerRequestContext<'static> {
        static ALLOWANCE: std::sync::LazyLock<iaam_http::RequestAllowance> =
            std::sync::LazyLock::new(|| iaam_http::RequestAllowance::new(u32::MAX));
        crate::ports::BrokerRequestContext {
            deadline,
            allowance: &ALLOWANCE,
            known: &[],
        }
    }

    #[tokio::test]
    async fn opening_existing_tinkoff_access_refreshes_principal_returns_without_overwriting_decisions()
     {
        use crate::adapters::tinkoff::fake;
        use crate::ports::BrokerDictionary;
        use crate::ports::{BrokerEnvironment, BrokerVault};
        for (source_kind, expected_kind) in [
            ("OPERATION_TYPE_BOND_REPAYMENT_FULL", "bond_redemption"),
            ("OPERATION_TYPE_BOND_REPAYMENT", "bond_amortisation"),
        ] {
            let (gateway, _, _) = fake::gateway(Vec::new(), None);
            let adapter = Arc::new(SqliteAdapter::with_broker_key(
                SqliteStore::open_in_memory().unwrap(),
                Some(Key::from_bytes([7; 32])),
                gateway,
            ));
            let owner = OwnerId::new_random();
            adapter
                .add_access(
                    owner,
                    "tinkoff".to_owned(),
                    BrokerEnvironment::Prod,
                    zeroize::Zeroizing::new("invented-token".to_owned()),
                )
                .await
                .unwrap();
            adapter
                .blocking(move |store| {
                    store
                        .connection()
                        .execute(
                            "DELETE FROM broker_operation_kinds WHERE source_kind = ?1",
                            [source_kind],
                        )
                        .map_err(|error| store_error(error.into()))?;
                    Ok(())
                })
                .await
                .unwrap();
            adapter.clone().open(owner, "tinkoff").await.unwrap();
            let broker = BrokerCode::parse("tinkoff").unwrap();
            assert_eq!(
                adapter
                    .operation_kinds(&broker)
                    .await
                    .unwrap()
                    .get(source_kind)
                    .map(String::as_str),
                Some(expected_kind)
            );
            adapter
                .blocking(move |store| {
                    store
                        .set_broker_operation_kind(
                            &BrokerCode::parse("tinkoff").unwrap(),
                            &BrokerOperationKind {
                                source_kind: source_kind.to_owned(),
                                kind: "coupon".to_owned(),
                            },
                        )
                        .map_err(store_error)
                })
                .await
                .unwrap();
            adapter.clone().open(owner, "tinkoff").await.unwrap();
            assert_eq!(
                adapter
                    .operation_kinds(&broker)
                    .await
                    .unwrap()
                    .get(source_kind)
                    .map(String::as_str),
                Some("coupon")
            );
        }
    }

    #[test]
    fn resolve_error_preserves_unknown_date_and_ambiguous_distinctions() {
        let unknown = resolve_error(iaam_store::ResolveError::Unknown {
            namespace: "isin",
            value: "RU000A".to_owned(),
        });
        let not_on_date = resolve_error(iaam_store::ResolveError::NotOnDate {
            namespace: "isin",
            value: "RU000A".to_owned(),
            on: "2026-08-25".to_owned(),
            known_from: "2020-01-01".to_owned(),
            known_to: "2025-12-31".to_owned(),
        });
        let ambiguous = resolve_error(iaam_store::ResolveError::Ambiguous {
            namespace: "ticker",
            value: "ABC".to_owned(),
            on: "2026-08-25".to_owned(),
            candidates: 2,
        });

        assert_eq!(unknown.code(), "not_found");
        assert_eq!(not_on_date.code(), "invalid_request");
        assert_eq!(ambiguous.code(), "directory_invariant_violated");
        assert!(matches!(
            &unknown,
            AppError::NotFound {
                what: "instrument by code",
                id,
            } if id == "isin:RU000A"
        ));
        assert!(matches!(
            &not_on_date,
            AppError::Invalid {
                field,
                expected,
                actual,
            } if field == "on"
                && expected == "date within code validity interval 2020-01-01..2025-12-31"
                && actual == "isin:RU000A on 2026-08-25"
        ));
        assert!(matches!(
            &ambiguous,
            AppError::DirectoryInvariant { detail, .. }
                if detail
                    == "code ticker:ABC on 2026-08-25 resolves to 2 instruments: \
                       the instrument_aliases_do_not_overlap trigger has been breached"
        ));
        let message = ambiguous.to_string();
        assert!(message.contains("reference data invariant"));
        assert!(message.contains("ticker:ABC"));
        assert!(message.contains("2026-08-25"));
        assert!(message.contains("2"));
    }

    /// Two channels the factory opens in one process draw on one budget:
    /// OperationsService allows this process 50 calls a minute, so the 51st
    /// waits for the minute whichever channel makes it.
    #[tokio::test]
    async fn channels_opened_by_the_factory_share_one_budget() {
        use std::time::Duration;

        use crate::adapters::tinkoff::fake::{self, Answer};
        use crate::ports::{BrokerEnvironment, BrokerVault};

        let (gateway, log, time) = fake::gateway(
            Vec::new(),
            Some(Answer::status(200, r#"{"hasNext":false,"items":[]}"#)),
        );
        let adapter = SqliteAdapter::with_broker_key(
            SqliteStore::open_in_memory().expect("memory store"),
            Some(Key::from_bytes([7; 32])),
            gateway,
        );
        let owner = OwnerId::new_random();
        adapter
            .add_access(
                owner,
                "tinkoff".to_owned(),
                BrokerEnvironment::Prod,
                zeroize::Zeroizing::new("invented-token".to_owned()),
            )
            .await
            .expect("access is set up");
        let adapter = Arc::new(adapter);
        let first = adapter
            .clone()
            .open(owner, "tinkoff")
            .await
            .expect("first channel");
        let second = adapter
            .open(owner, "tinkoff")
            .await
            .expect("second channel");
        let fetch = |channel: &Arc<dyn BrokerChannel>| {
            let channel = Arc::clone(channel);
            async move {
                channel
                    .fetch_operations(
                        iaam_core::ids::AccountId::new_random(),
                        "invented-one",
                        time::macros::date!(2026 - 08 - 01),
                        time::macros::date!(2026 - 08 - 31),
                        broker_context(None),
                    )
                    .await
                    .expect("one page")
            }
        };

        for _ in 0..25 {
            fetch(&first).await;
            fetch(&second).await;
        }
        assert_eq!(
            time.slept(),
            std::iter::once(Duration::from_secs(60))
                .chain(std::iter::repeat_n(Duration::from_secs(1), 49))
                .collect::<Vec<_>>(),
            "the first fifty calls wait once after boot, then use host spacing"
        );
        fetch(&second).await;

        let slept = time.slept();
        assert_eq!(slept.len(), 51);
        assert_eq!(slept.last(), Some(&Duration::from_secs(11)));
        assert_eq!(log.lock().expect("log").len(), 51);
    }

    /// The factory finds a broker by its code in the registry: an access for
    /// Finam opens Finam's channel, whose answer flows through the same port.
    #[tokio::test]
    async fn the_registry_opens_the_finam_channel_for_its_code() {
        use crate::adapters::tinkoff::fake::{self, Answer};
        use crate::ports::BrokerEnvironment;
        use serde_json::json;

        let page = json!({
            "hasMore": false,
            "transactions": [
                {
                    "id": "3f2b8c5e-1a4d-4f6b-9c2e-5a7d8e1f4a3b",
                    "timestamp": "2025-06-10T10:00:00Z",
                    "category": "DEPOSIT",
                    "change": { "units": "5000", "nanos": 0, "currencyCode": "rub" },
                },
            ],
        })
        .to_string();
        // The channel's first request is the session exchange: the secret
        // becomes a session token before the transactions page is asked
        // for, so the double answers that exchange too.
        let exchange = Answer::status(200, r#"{"token":"invented-finam-session-token"}"#);
        // The operations path reads the trades endpoint beside the
        // transactions page; the invented answer carries no execution.
        let (gateway, log, _time) = fake::gateway(
            vec![
                exchange,
                Answer::status(200, &page),
                Answer::status(200, r#"{"trades":[]}"#),
            ],
            None,
        );
        let adapter = SqliteAdapter::with_broker_key(
            SqliteStore::open_in_memory().expect("memory store"),
            Some(Key::from_bytes([7; 32])),
            gateway,
        );
        let owner = OwnerId::new_random();
        adapter
            .add_access(
                owner,
                "finam".to_owned(),
                BrokerEnvironment::Prod,
                zeroize::Zeroizing::new("invented-finam-token".to_owned()),
            )
            .await
            .expect("access is set up");

        let channel = Arc::new(adapter)
            .open(owner, "finam")
            .await
            .expect("the registry opens finam");

        let parsed = channel
            .fetch_operations(
                iaam_core::ids::AccountId::new_random(),
                "invented-one",
                time::macros::date!(2025 - 06 - 01),
                time::macros::date!(2025 - 06 - 30),
                broker_context(None),
            )
            .await
            .expect("the scripted page is parsed");
        assert_eq!(parsed.accepted.len(), 1, "{:?}", parsed.accepted);
        assert_eq!(
            channel.channel().parser_version.0,
            iaam_broker::finam::FINAM_PARSER_VERSION
        );
        assert_eq!(
            log.lock().expect("log").len(),
            3,
            "the exchange, the transactions page and the trades page: three requests answered"
        );
    }

    /// A broker the registry has no row for is refused by name, with the
    /// registry's own codes named as the expectation.
    #[tokio::test]
    async fn an_unregistered_broker_is_refused_with_the_registry_names() {
        use crate::adapters::tinkoff::fake;

        let (gateway, _log, _time) = fake::gateway(Vec::new(), None);
        let adapter = SqliteAdapter::with_broker_key(
            SqliteStore::open_in_memory().expect("memory store"),
            Some(Key::from_bytes([7; 32])),
            gateway,
        );

        let Err(error) = Arc::new(adapter).open(OwnerId::new_random(), "bcs").await else {
            panic!("bcs has no registry row");
        };

        assert!(
            matches!(
                &error,
                AppError::Invalid {
                    field,
                    expected,
                    actual
                } if field == "broker"
                    && expected.contains("finam")
                    && expected.contains("tinkoff")
                    && actual == "bcs"
            ),
            "{error}"
        );
    }
}
