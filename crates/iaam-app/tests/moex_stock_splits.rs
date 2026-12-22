//! MOEX-backed syncs with invented account history and no network access.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use iaam_app::AppServices;
use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::error::AppError;
use iaam_app::ports::{
    AccountView, AliasUpsert, BrokerAccountDescription, BrokerChannel, BrokerError,
    BrokerRequestContext, Clock, InstrumentUpsert, OutboundHttp, OutboundResponse,
    ParsedOperations, PortfolioAsOf, PortfolioPositionObservation, PortfolioPositionTime,
    PortfolioSnapshot, Principal, Scope,
};
use iaam_app::scenarios::broker_snapshot::broker_portfolio_snapshot;
use iaam_app::scenarios::correction::{CorrectionRequest, correct_events};
use iaam_app::scenarios::reports::{HeldScope, ReturnsQuery, asset_snapshot, returns};
use iaam_app::sync::{BrokerSyncRequest, SyncOutcome, sync_broker};
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::dates::{CashPostedDate, TradeDate};
use iaam_core::event::corporate_action::{CorporateAction, MOEX_ISS_SPLIT_SOURCE, SplitRatio};
use iaam_core::event::kind::EventKind;
use iaam_core::event::provenance::ParserVersion;
use iaam_core::event::source_row::{SplitRefusal, SplitRefusalReason};
use iaam_core::event::{Event, Relation};
use iaam_core::ids::{AccountId, InstrumentId, OwnerId, SourceId};
use iaam_core::instrument::{AliasInterval, AliasNamespace, CurrencyRoles};
use iaam_core::money::{CurrencyCode, Quantity};
use iaam_core::numeric::decimal::Dec;
use iaam_core::projection::{
    Projection, ProjectionContext, balances::PositionKey, lots::LotKey, project_through,
};
use iaam_core::reconciliation::Dimension;
use iaam_core::reconciliation::evidence::SourceChannel;
use iaam_core::rules::{LotRuleVersion, RuleRegistry};
use iaam_core::valuation::{FxSource, FxTable};
use iaam_http::HttpRequest;
use iaam_ingest::dedup::IdentityScope;
use iaam_ingest::operation::{OperationDates, OperationKind};
use iaam_ingest::{SubmittedOperation, Verdict};
use iaam_store::SqliteStore;
use iaam_store::documents::BrokerCode;
use iaam_store::reference::{AccountRecord, AliasRecord, InstrumentRecord};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use time::{
    Date, Time,
    macros::{date, time},
};

struct FixedClock(Date);

impl Clock for FixedClock {
    fn today(&self) -> Date {
        self.0
    }
}

struct FakeBroker {
    channel: SourceChannel,
    operations: Vec<SubmittedOperation>,
    observed_at: Option<SystemTime>,
    position_time: Option<PortfolioPositionTime>,
    positions: Vec<PortfolioPositionObservation>,
}

#[async_trait]
impl BrokerChannel for FakeBroker {
    fn uses_moex_splits(&self) -> bool {
        true
    }

    fn identity_scope(&self) -> IdentityScope {
        IdentityScope::Account
    }

    fn channel(&self) -> SourceChannel {
        self.channel.clone()
    }

    async fn fetch_accounts(
        &self,
        _context: BrokerRequestContext<'_>,
    ) -> Result<Vec<BrokerAccountDescription>, BrokerError> {
        Ok(vec![BrokerAccountDescription {
            broker_account: "invented-account".to_owned(),
            ..Default::default()
        }])
    }

    async fn fetch_operations(
        &self,
        account: AccountId,
        broker_account: &str,
        from: Date,
        to: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<ParsedOperations, BrokerError> {
        assert_eq!(broker_account, "invented-account");
        Ok(ParsedOperations {
            report_backed_fills: Default::default(),
            fill_commission_orders: Vec::new(),
            has_out_of_interval_trade: false,
            accepted: self
                .operations
                .iter()
                .filter(|op| {
                    assert_eq!(op.account, account);
                    op.dates.trade.is_some_and(|day| (from..=to).contains(&day))
                })
                .cloned()
                .collect(),
            journal: Vec::new(),
            pending_redemptions: Vec::new(),
            quarantined: Vec::new(),
        })
    }

    async fn fetch_portfolio(
        &self,
        _account: AccountId,
        _broker_account: &str,
        _at: Date,
        _context: BrokerRequestContext<'_>,
    ) -> Result<PortfolioSnapshot, BrokerError> {
        Ok(PortfolioSnapshot {
            as_of: PortfolioAsOf::Observation,
            claims: Vec::new(),
            refused: Vec::new(),
            observed_on: None,
            positions: self.positions.clone(),
            observed_at: self.observed_at,
            position_time: self.position_time,
        })
    }
}

struct FakeIss {
    body: Mutex<Vec<u8>>,
    requests: AtomicUsize,
}

impl FakeIss {
    fn set_rows(&self, rows: serde_json::Value) {
        *self.body.lock().unwrap() = serde_json::to_vec(&serde_json::json!({"splits": {
            "columns": ["tradedate", "secid", "before", "after"], "data": rows,
        }}))
        .unwrap();
    }
}

#[async_trait]
impl OutboundHttp for FakeIss {
    async fn send(&self, request: HttpRequest) -> Result<OutboundResponse, AppError> {
        assert_eq!(request.destination(), iaam_http::Destination::MoexIss);
        assert_eq!(request.path(), "/iss/statistics/engines/stock/splits.json");
        self.requests.fetch_add(1, Ordering::SeqCst);
        let body = self.body.lock().unwrap().clone();
        Ok(OutboundResponse {
            status: 200,
            raw_hash: Sha256::digest(&body)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            body,
        })
    }
}

struct Case {
    services: AppServices,
    principal: Principal,
    account: AccountId,
    instrument: InstrumentId,
    broker: FakeBroker,
    iss: Arc<FakeIss>,
    before: Date,
    day: Date,
    after: Date,
}

impl Case {
    fn new(secid: &str, isin: &str, day: Date, rows: serde_json::Value) -> Self {
        Self::with_store(
            SqliteStore::open_in_memory().unwrap(),
            secid,
            isin,
            day,
            rows,
        )
    }

    fn with_store(
        store: SqliteStore,
        secid: &str,
        isin: &str,
        day: Date,
        rows: serde_json::Value,
    ) -> Self {
        let owner = OwnerId::new_random();
        let account = AccountId::new_random();
        let instrument = InstrumentId::new_random();
        let before = day.previous_day().unwrap();
        let after = day.next_day().unwrap();
        store
            .upsert_account(&AccountRecord {
                id: account,
                owner,
                title: "Invented holdings".to_owned(),
                institution: None,
            })
            .unwrap();
        store
            .upsert_instrument(&InstrumentRecord {
                id: instrument,
                kind: None,
                symbol: secid.to_owned(),
                title: "Test equity".to_owned(),
                blocked_tca_flag: false,
                currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                lineage: None,
                metadata: None,
            })
            .unwrap();
        store
            .record_alias(&AliasRecord {
                namespace: AliasNamespace::Isin,
                value: isin.to_owned(),
                instrument,
                interval: AliasInterval {
                    valid_from: before,
                    valid_to: None,
                },
                source: SourceId::new_random(),
            })
            .unwrap();
        let iss = Arc::new(FakeIss {
            body: Mutex::new(Vec::new()),
            requests: AtomicUsize::new(0),
        });
        iss.set_rows(rows);
        let adapter = Arc::new(SqliteAdapter::new(store));
        let mut services = AppServices::new(
            adapter.clone(),
            adapter.clone(),
            adapter.clone(),
            adapter,
            Arc::new(FixedClock(after)),
        );
        services.http = iss.clone();
        Self {
            services,
            account,
            instrument,
            iss,
            before,
            day,
            after,
            principal: Principal {
                token_id: uuid::Uuid::new_v4(),
                owner,
                scope: Scope::Owner,
            },
            broker: FakeBroker {
                channel: SourceChannel {
                    source: SourceId::new_random(),
                    parser_version: ParserVersion("tinkoff-api/14".to_owned()),
                    document: None,
                },
                operations: Vec::new(),
                observed_at: None,
                position_time: None,
                positions: Vec::new(),
            },
        }
    }

    fn operation(
        &self,
        id: &str,
        trade: Date,
        at: Time,
        kind: OperationKind,
    ) -> SubmittedOperation {
        SubmittedOperation {
            account: self.account,
            kind,
            dates: OperationDates {
                trade: Some(trade),
                settled: None,
                cash_posted: None,
                paid: None,
            },
            source_time: Some(at),
            idempotency_key: None,
            source_operation_id: Some(id.to_owned()),
            source_position_id: None,
            source_category: None,
            owner_category: None,
            source_code: None,
            source_kind: None,
            description: None,
            counterparty: None,
        }
    }

    fn buy(&self, id: &str, at: Time, quantity: i64) -> SubmittedOperation {
        let mut operation = self.operation(
            id,
            self.before,
            at,
            OperationKind::Buy {
                instrument: self.instrument,
                custody: None,
                quantity: units(quantity).0,
                gross_minor: 10_000,
                fee_minor: None,
                basis_fee: None,
                accrued_interest_minor: None,
                currency: CurrencyCode::Rub,
            },
        );
        operation.dates.settled = Some(self.after);
        operation.dates.cash_posted = Some(self.after);
        operation
    }

    fn outgoing(&self, id: &str, trade: Date, at: Time, quantity: i64) -> SubmittedOperation {
        self.operation(
            id,
            trade,
            at,
            OperationKind::SecuritiesTransferOut {
                instrument: self.instrument,
                quantity: units(quantity).0,
            },
        )
    }

    async fn sync(&self) -> SyncOutcome {
        self.try_sync().await.expect("broker sync")
    }

    async fn try_sync(&self) -> Result<SyncOutcome, AppError> {
        sync_broker(
            &self.services,
            &self.principal,
            &self.broker,
            BrokerSyncRequest {
                broker_code: BrokerCode::parse("tinkoff").unwrap(),
                account: self.account,
                from: self.before,
                to: self.after,
            },
        )
        .await
    }

    async fn events(&self) -> Vec<Event> {
        self.services
            .store
            .load_events_through(self.principal.owner, Date::MAX)
            .await
            .unwrap()
    }

    fn project(&self, events: &[Event], through: Date) -> Projection {
        let contour =
            ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [self.account]);
        let rules = RuleRegistry::with_defaults();
        let context = ProjectionContext {
            contour: &contour,
            rules: &rules,
            lot_rule: LotRuleVersion(1),
            instrument_kinds: &std::collections::BTreeMap::new(),
        };
        project_through(events, &context, through).expect("project committed history")
    }

    fn position(&self, projection: &Projection) -> Quantity {
        projection
            .state()
            .balances()
            .position(&PositionKey {
                account: self.account,
                instrument: self.instrument,
            })
            .unwrap_or_else(Quantity::zero)
    }

    fn assert_split(&self, events: &[Event], terms: (u32, u32), secid: &str, isin: &str) -> String {
        let mut splits = events
            .iter()
            .filter(|event| !matches!(event.relation, Relation::Reversal { .. }))
            .filter_map(|event| match event.kind {
                EventKind::CorporateAction {
                    action:
                        CorporateAction::Split {
                            instrument,
                            effective_date,
                            ratio,
                            identity: Some(ref identity),
                        },
                } => Some((event, instrument, effective_date, ratio, identity)),
                _ => None,
            });
        let (event, instrument, effective_date, ratio, identity) =
            splits.next().expect("one dated split");
        assert!(splits.next().is_none(), "one split effect, even on retry");
        assert_eq!(
            (event.account, instrument, effective_date),
            (self.account, self.instrument, self.day)
        );
        assert_eq!(Some(ratio), SplitRatio::new(terms.0, terms.1));
        assert!(event.legs.is_empty(), "no fabricated posting");
        assert_eq!(
            (identity.secid.as_str(), identity.isin.as_str()),
            (secid, isin)
        );
        assert_eq!(event.provenance.source(), MOEX_ISS_SPLIT_SOURCE);
        assert_ne!(event.provenance.source(), self.broker.channel.source);
        assert_eq!(
            event.provenance.source_operation_id(),
            Some(identity.row_key(self.day).as_str())
        );
        identity.reference.clone()
    }
}

fn units(quantity: i64) -> Quantity {
    Quantity(Dec::new(Decimal::from(quantity)))
}

#[tokio::test]
async fn first_sync_validates_transfer_in_post_split_units_and_retry_is_idempotent() {
    let isin = "RU000A0JNAA8";
    let mut case = Case::new(
        "PLZL",
        isin,
        date!(2025 - 03 - 27),
        serde_json::json!([["2025-03-27", "PLZL", 1, 10], ["2025-03-27", "PLZL", 2, 20]]),
    );
    // The timestamps use the same UTC date but straddle midnight in Moscow.
    // The operation feed is deliberately newest first and repeats the withdrawal.
    let withdrawal = case.outgoing("withdrawal", case.before, time!(21:00), 5);
    case.broker.operations = vec![
        withdrawal.clone(),
        withdrawal,
        case.buy("opening-buy", time!(20:59), 2),
    ];
    let first = case.sync().await;
    assert_eq!(first.set_aside, 0, "{:?}", first.recorded);
    assert_eq!(first.duplicates, 1, "{:?}", first.recorded);
    let events = case.events().await;
    assert_eq!(
        case.assert_split(&events, (1, 10), "PLZL", isin),
        "https://www.moex.com/n88888"
    );
    let pre_split = case.project(&events, case.before);
    assert_eq!(case.position(&pre_split), units(2));
    let split_day = case.project(&events, case.day);
    assert_eq!(case.position(&split_day), units(15));
    let postings = |projection: &Projection| {
        projection
            .state()
            .balances()
            .cash(case.account, CurrencyCode::Rub)
            .map_or(0, |cash| cash.amount().raw())
    };
    assert_eq!(postings(&split_day), 0);
    assert_eq!(postings(&case.project(&events, case.after)), -10_000);
    let buy = events
        .iter()
        .find(|event| event.provenance.source_operation_id() == Some("opening-buy"))
        .unwrap();
    assert_eq!(buy.dates.cash_posted, Some(CashPostedDate(case.after)));
    let secid_aliases: Vec<_> = case
        .services
        .directory
        .list_aliases()
        .await
        .unwrap()
        .into_iter()
        .filter(|alias| alias.namespace == AliasNamespace::MoexSecid.code())
        .collect();
    assert_eq!(secid_aliases.len(), 1);
    let alias = &secid_aliases[0];
    assert_eq!(
        (
            alias.value.as_str(),
            alias.instrument,
            alias.valid_from,
            alias.valid_to
        ),
        ("PLZL", case.instrument, case.day, Some(case.after))
    );

    let retry = case.sync().await;
    assert_eq!(retry.set_aside, 0, "{:?}", retry.recorded);
    let replayed = case.events().await;
    case.assert_split(&replayed, (1, 10), "PLZL", isin);
    assert_eq!(case.position(&case.project(&replayed, case.day)), units(15));
    assert_eq!(
        replayed
            .iter()
            .filter(|event| matches!(event.kind, EventKind::SecuritiesTransferOut { .. }))
            .count(),
        1
    );
    assert_eq!(case.iss.requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn public_notice_can_join_a_position_already_closed_by_the_snapshot() {
    let isin = "RU000A107UL4";
    let mut case = Case::new(
        "T",
        isin,
        date!(2026 - 04 - 17),
        serde_json::json!([["2026-04-17", "T", 1, 10]]),
    );
    case.broker.operations = vec![
        case.buy("purchase", time!(16:00), 2),
        case.outgoing("full-withdrawal", case.after, time!(12:00), 20),
    ];
    let sync = case.sync().await;
    assert_eq!(sync.set_aside, 0, "{:?}", sync.recorded);
    let events = case.events().await;
    assert_eq!(
        case.assert_split(&events, (1, 10), "T", isin),
        "https://www.moex.com/n99355"
    );
    assert_eq!(case.position(&case.project(&events, case.day)), units(20));
    assert_eq!(case.position(&case.project(&events, case.after)), units(0));
}

#[tokio::test]
async fn consolidation_refuses_outgoing_transfer_in_stale_units() {
    let isin = "XX0000000001";
    let mut case = Case::new(
        "VTBR",
        isin,
        date!(2024 - 07 - 15),
        serde_json::json!([["2024-07-15", "VTBR", 5000, 1]]),
    );
    case.services
        .directory
        .record_alias(AliasUpsert {
            namespace: AliasNamespace::MoexSecid,
            value: "VTBR".to_owned(),
            instrument: case.instrument,
            interval: AliasInterval {
                valid_from: case.day,
                valid_to: Some(case.after),
            },
            source: MOEX_ISS_SPLIT_SOURCE,
        })
        .await
        .unwrap();
    // Two supported fractional lots become 0.5 + 0.5. In old units the
    // withdrawal of five fits, but in the proposed new units it does not.
    case.broker.operations = vec![
        case.outgoing("overdrawn", case.day, time!(12:00), 5),
        case.buy("buy-one", time!(17:00), 2500),
        case.buy("buy-two", time!(20:00), 2500),
    ];
    for _ in 0..2 {
        let sync = case.sync().await;
        assert_eq!(sync.set_aside, 1, "{:?}", sync.recorded);
        assert!(
            sync.recorded.iter().any(|verdict| matches!(verdict,
                Verdict::Quarantined { reason } if reason.contains("below zero")
            )),
            "{:?}",
            sync.recorded
        );
        let events = case.events().await;
        case.assert_split(&events, (5000, 1), "VTBR", isin);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.kind, EventKind::SecuritiesTransferOut { .. }))
        );
        assert!(events.iter().any(|event| matches!(&event.kind,
            EventKind::ImportCoverageGap { dimensions, .. } if dimensions.contains(&Dimension::Positions)
        )));
        let projection = case.project(&events, case.after);
        assert_eq!(case.position(&projection), units(1));
        let lots = projection
            .state()
            .book()
            .entry(&LotKey {
                account: case.account,
                instrument: case.instrument,
            })
            .unwrap()
            .lots();
        assert_eq!(lots.len(), 2);
        for lot in lots {
            assert_eq!(lot.quantity, Quantity(Dec::new(Decimal::new(5, 1))));
            assert_eq!(lot.cost_basis.amount().raw(), 10_000);
            assert_eq!(lot.acquired, Some(TradeDate(case.before)));
        }
    }
}

#[tokio::test]
async fn a_code_without_dated_identity_or_reused_by_another_issue_does_not_write_a_split() {
    for (secid, day, isin, expected) in [
        (
            "VTBR",
            date!(2024 - 07 - 15),
            "XX0000000001",
            "missing dated proof",
        ),
        (
            "T",
            date!(2026 - 04 - 17),
            "XX0000000002",
            "ambiguous/conflicting alias or ISIN",
        ),
    ] {
        let mut case = Case::new(
            secid,
            isin,
            day,
            serde_json::json!([[day.to_string(), secid, 1, 10]]),
        );
        let directory = &case.services.directory;
        if secid == "T" {
            // The dated public notice names the old issue, not the issue to which
            // an uninterrupted catalogue listing now (incorrectly) points.
            let old_issue = InstrumentId::new_random();
            directory
                .record_instrument(InstrumentUpsert {
                    id: old_issue,
                    kind: None,
                    symbol: secid.to_owned(),
                    title: "Other test equity".to_owned(),
                    currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                    lineage: None,
                    metadata: None,
                })
                .await
                .unwrap();
            directory
                .record_alias(AliasUpsert {
                    namespace: AliasNamespace::Isin,
                    value: "RU000A107UL4".to_owned(),
                    instrument: old_issue,
                    interval: AliasInterval {
                        valid_from: case.before,
                        valid_to: None,
                    },
                    source: SourceId::new_random(),
                })
                .await
                .unwrap();
        }
        directory
            .record_alias(AliasUpsert {
                namespace: AliasNamespace::MoexSecid,
                value: secid.to_owned(),
                instrument: case.instrument,
                interval: AliasInterval {
                    valid_from: case.before,
                    valid_to: None,
                },
                source: MOEX_ISS_SPLIT_SOURCE,
            })
            .await
            .unwrap();
        case.broker.operations = vec![case.buy("buy", time!(18:00), 2)];
        let sync = case.sync().await;
        assert_eq!(sync.set_aside, 1, "{:?}", sync.recorded);
        assert!(
            sync.recorded.iter().any(|verdict| matches!(verdict,
                Verdict::Quarantined { reason } if reason.contains(expected)
            )),
            "{:?}",
            sync.recorded
        );
        let events = case.events().await;
        assert!(!events.iter().any(|event| matches!(
            event.kind,
            EventKind::CorporateAction {
                action: CorporateAction::Split { .. }
            }
        )));
    }
}

#[tokio::test]
async fn omission_does_not_retract_and_a_retry_cannot_resurrect_an_explicit_retraction() {
    let isin = "RU000A0JNAA8";
    let rows = serde_json::json!([["2025-03-27", "PLZL", 1, 10]]);
    let mut case = Case::new("PLZL", isin, date!(2025 - 03 - 27), rows.clone());
    case.broker.operations = vec![case.buy("buy", time!(18:00), 2)];
    assert_eq!(case.sync().await.set_aside, 0);
    let original = case.events().await;
    let split = original
        .iter()
        .find(|event| event.provenance.source() == MOEX_ISS_SPLIT_SOURCE)
        .unwrap()
        .id;

    case.iss.set_rows(serde_json::json!([]));
    case.sync().await;
    let after_omission = case.events().await;
    case.assert_split(&after_omission, (1, 10), "PLZL", isin);
    assert_eq!(
        case.position(&case.project(&after_omission, case.after)),
        units(20)
    );

    correct_events(
        &case.services,
        &case.principal,
        true,
        &[CorrectionRequest::Reversal { target: split }],
    )
    .await
    .expect("explicit reversal commits");
    case.iss.set_rows(rows);
    let retry = case.sync().await;
    assert!(
        retry.recorded.iter().any(|verdict| matches!(verdict,
            Verdict::Quarantined { reason } if reason.contains("explicit correction required")
        )),
        "{:?}",
        retry.recorded
    );
    let after_retraction = case.events().await;
    case.assert_split(&after_retraction, (1, 10), "PLZL", isin);
    assert_eq!(
        after_retraction
            .iter()
            .filter(|event| matches!(event.relation,
                Relation::Reversal { target } if target == split
            ))
            .count(),
        1
    );
    assert!(
        !iaam_core::event::correction::resolve(&after_retraction)
            .unwrap()
            .iter()
            .any(|event| event.id == split)
    );
    let projection = case.project(&after_retraction, case.after);
    assert!(
        projection
            .state()
            .balances()
            .position(&PositionKey {
                account: case.account,
                instrument: case.instrument,
            })
            .is_none(),
        "a confirmed split still happened upstream; a retraction does not prove the old units are current"
    );
    assert!(projection.state().book().is_unprojected(&LotKey {
        account: case.account,
        instrument: case.instrument,
    }));
}

#[tokio::test]
async fn late_history_keeps_public_reports_usable_with_a_typed_partial_position() {
    let mut case = Case::new(
        "THIRDS",
        "XX0000000003",
        date!(2025 - 05 - 15),
        serde_json::json!([["2025-05-15", "THIRDS", 3, 1]]),
    );
    case.services
        .directory
        .record_alias(AliasUpsert {
            namespace: AliasNamespace::MoexSecid,
            value: "THIRDS".to_owned(),
            instrument: case.instrument,
            interval: AliasInterval {
                valid_from: case.day,
                valid_to: Some(case.after),
            },
            source: MOEX_ISS_SPLIT_SOURCE,
        })
        .await
        .unwrap();
    let contour =
        ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [case.account]);
    let contour_id = contour.id();
    case.services
        .store
        .insert_contour_version(
            case.principal.owner,
            contour,
            "Invented portfolio".to_owned(),
            vec![case.account],
        )
        .await
        .unwrap();
    case.broker.operations = vec![case.buy("original-three", time!(18:00), 3)];
    assert_eq!(case.sync().await.set_aside, 0);
    let first = case.events().await;
    case.assert_split(&first, (3, 1), "THIRDS", "XX0000000003");
    assert_eq!(case.position(&case.project(&first, case.after)), units(1));

    case.broker
        .operations
        .push(case.buy("backfilled-one", time!(17:00), 1));
    case.sync().await;
    let backfilled = case.events().await;
    case.assert_split(&backfilled, (3, 1), "THIRDS", "XX0000000003");
    let assets = asset_snapshot(
        &case.services,
        &case.principal,
        contour_id,
        None,
        case.after,
        &HeldScope::None,
    )
    .await
    .expect("assets report remains usable")
    .snapshot;
    assert!(assets.positions.holdings.is_empty());
    assert!(assets.positions.totals.is_empty());
    assert_eq!(assets.positions.split_refusals.len(), 1);
    let refusal = &assets.positions.split_refusals[0];
    assert_eq!(
        refusal.key,
        LotKey {
            account: case.account,
            instrument: case.instrument
        }
    );
    assert_eq!(refusal.reason.code(), "split_quantity_not_representable");
    assert_eq!(
        refusal.reason.split_boundary(),
        Some((MOEX_ISS_SPLIT_SOURCE, case.day))
    );

    let returns = returns(
        &case.services,
        &case.principal,
        &ReturnsQuery {
            contour: contour_id,
            contour_version: None,
            as_of: Some(case.after),
            report_currency: CurrencyCode::Rub,
            fx: FxTable::new(FxSource::OwnerSupplied),
            lot_rule: LotRuleVersion(1),
            held: HeldScope::None,
        },
    )
    .await
    .expect("returns report remains usable")
    .report;
    assert_eq!(
        &returns.unprojected_positions,
        &assets.positions.split_refusals
    );
    assert!(returns.data_quality.position_coverage.selected.is_empty());
}

#[tokio::test]
async fn public_assets_and_returns_value_only_prices_in_the_current_units() {
    use iaam_core::money::CalcMoney;
    use iaam_core::returns::{Computed, UncoveredReason};
    use iaam_core::valuation::PriceQuality;

    let mut case = Case::new(
        "PLZL",
        "RU000A0JNAA8",
        date!(2025 - 03 - 27),
        serde_json::json!([["2025-03-27", "PLZL", 1, 10]]),
    );
    let contour =
        ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [case.account]);
    let contour_id = contour.id();
    case.services
        .store
        .insert_contour_version(
            case.principal.owner,
            contour,
            "Invented price history".to_owned(),
            vec![case.account],
        )
        .await
        .unwrap();
    case.broker.operations = vec![case.operation(
        "opening-price-test",
        case.before,
        time!(10:00),
        OperationKind::OpeningPosition {
            instrument: case.instrument,
            custody: None,
            quantity: units(2).0,
            cost_basis_minor: None,
            currency: CurrencyCode::Rub,
            assertions: None,
        },
    )];
    assert_eq!(case.sync().await.set_aside, 0);
    case.assert_split(&case.events().await, (1, 10), "PLZL", "RU000A0JNAA8");

    let record_price = |id, day, price| {
        let price = case.operation(
            id,
            day,
            time!(17:00),
            OperationKind::Valuation {
                instrument: case.instrument,
                price: units(price).0,
                currency: CurrencyCode::Rub,
                quality: PriceQuality::Executable,
            },
        );
        let normalized = iaam_ingest::normalize(
            &price,
            &iaam_ingest::operation::NormalizationContext {
                owner: case.principal.owner,
                source: SourceId::new_random(),
                parser_version: ParserVersion("manual/1".to_owned()),
            },
        )
        .unwrap();
        case.services
            .store
            .append_events(vec![normalized.event], IdentityScope::Account)
    };
    let case_ref = &case;
    let read_reports = move |as_of| async move {
        let case = case_ref;
        let assets = asset_snapshot(
            &case.services,
            &case.principal,
            contour_id,
            None,
            as_of,
            &HeldScope::None,
        )
        .await
        .unwrap()
        .snapshot;
        let returns = returns(
            &case.services,
            &case.principal,
            &ReturnsQuery {
                contour: contour_id,
                contour_version: None,
                as_of: Some(as_of),
                report_currency: CurrencyCode::Rub,
                fx: FxTable::new(FxSource::OwnerSupplied),
                lot_rule: LotRuleVersion(1),
                held: HeldScope::None,
            },
        )
        .await
        .unwrap()
        .report;
        (assets, returns)
    };
    let total = CalcMoney::new(units(200).0, CurrencyCode::Rub);
    record_price("old-units", case.before, 100).await.unwrap();
    let (assets, returns) = read_reports(case.before).await;
    assert_eq!(assets.positions.holdings[0].quantity, units(2));
    assert_eq!(assets.positions.totals, [total]);
    assert_eq!(returns.terminal_value, Computed::Value(total.value()));

    let (assets, returns) = read_reports(case.after).await;
    assert_eq!(assets.positions.holdings[0].quantity, units(20));
    assert_eq!(assets.positions.holdings[0].value, None);
    assert!(assets.positions.totals.is_empty());
    assert!(matches!(
        returns.terminal_value,
        Computed::NotComputable { .. }
    ));
    assert_eq!(
        returns.data_quality.position_coverage.uncovered[0].reason,
        UncoveredReason::IncompatibleUnits
    );

    record_price("new-units", case.after, 10).await.unwrap();
    let (assets, returns) = read_reports(case.after).await;
    assert_eq!(assets.positions.holdings[0].quantity, units(20));
    assert_eq!(assets.positions.holdings[0].value, Some(total));
    assert_eq!(assets.positions.totals, [total]);
    assert_eq!(returns.terminal_value, Computed::Value(total.value()));
}

#[tokio::test]
async fn an_assets_read_never_aggregates_proved_new_units_and_unproved_units() {
    let rows = serde_json::json!([["2025-03-27", "PLZL", 1, 10]]);
    let mut case = Case::new(
        "PLZL",
        "RU000A0JNAA8",
        date!(2025 - 03 - 27),
        serde_json::json!([]),
    );
    let other_account = AccountId::new_random();
    case.services
        .store
        .upsert_account(
            case.principal.owner,
            AccountView {
                id: other_account,
                title: "Invented second account".to_owned(),
                institution: None,
            },
        )
        .await
        .unwrap();
    let mut other_buy = case.buy("other-account-buy", time!(18:00), 3);
    other_buy.account = other_account;
    let other_event = iaam_ingest::normalize(
        &other_buy,
        &iaam_ingest::operation::NormalizationContext {
            owner: case.principal.owner,
            source: SourceId::new_random(),
            parser_version: ParserVersion("manual/1".to_owned()),
        },
    )
    .unwrap()
    .event;
    case.services
        .store
        .append_events(vec![other_event], IdentityScope::Account)
        .await
        .unwrap();
    case.broker.operations = vec![case.buy("first-account-buy", time!(20:59), 2)];
    assert_eq!(case.sync().await.set_aside, 0);

    let contour = ContourDefinition::new(
        ContourId::new_random(),
        ContourVersion(1),
        [case.account, other_account],
    );
    let contour_id = contour.id();
    case.services
        .store
        .insert_contour_version(
            case.principal.owner,
            contour,
            "Invented accounts".to_owned(),
            vec![case.account, other_account],
        )
        .await
        .unwrap();
    let assets_at = |as_of| {
        asset_snapshot(
            &case.services,
            &case.principal,
            contour_id,
            None,
            as_of,
            &HeldScope::None,
        )
    };
    // Warm the read before ISS first publishes this boundary. Repeating an
    // adjacent date must agree with the original slice after the backfill.
    let pre_split = assets_at(case.before).await.unwrap().snapshot;
    assert_eq!(
        pre_split
            .accounts
            .iter()
            .find(|row| row.account == case.account)
            .unwrap()
            .positions[0]
            .1,
        units(2)
    );
    let old_units = assets_at(case.after).await.unwrap().snapshot;
    assert_eq!(old_units.positions.holdings[0].quantity, units(5));

    case.iss.set_rows(rows);
    assert_eq!(case.sync().await.set_aside, 0);
    let reread = assets_at(case.before).await.unwrap().snapshot;
    assert_eq!(reread.accounts, pre_split.accounts);
    let mixed = assets_at(case.after).await.unwrap().snapshot;
    let holding = |account| {
        mixed
            .accounts
            .iter()
            .find(|row| row.account == account)
            .unwrap()
            .positions[0]
            .1
    };
    assert_eq!(holding(case.account), units(20));
    assert_eq!(holding(other_account), units(3));
    assert_eq!(mixed.positions.incomparable_instruments, [case.instrument]);
    assert!(mixed.positions.holdings.is_empty());
    assert!(mixed.positions.totals.is_empty());
    let warm_mixed = assets_at(case.after).await.unwrap().snapshot;
    assert_eq!(mixed.accounts, warm_mixed.accounts);
    assert_eq!(mixed.positions, warm_mixed.positions);
}

struct FaultDirectory(PathBuf);

impl FaultDirectory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("iaam-split-fault-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for FaultDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn a_failed_split_batch_rolls_back_movements_and_alias_without_publishing_the_snapshot() {
    let directory = FaultDirectory::new();
    let path = directory.0.join("journal.sqlite");
    let isin = "RU000A0JNAA8";
    let mut case = Case::with_store(
        SqliteStore::open(&path).unwrap(),
        "PLZL",
        isin,
        date!(2025 - 03 - 27),
        serde_json::json!([["2025-03-27", "PLZL", 1, 10]]),
    );
    let old_receipt = SystemTime::UNIX_EPOCH + Duration::from_secs(1_743_148_800);
    case.broker.observed_at = Some(old_receipt);
    assert_eq!(case.sync().await.set_aside, 0);
    let events_before = case.events().await;
    let aliases_before = case.services.directory.list_aliases().await.unwrap();
    // At first the dated action has no historical holdings to apply to.
    assert!(
        events_before
            .iter()
            .all(|event| event.provenance.source() != MOEX_ISS_SPLIT_SOURCE)
    );
    assert!(
        aliases_before
            .iter()
            .all(|alias| alias.namespace != AliasNamespace::MoexSecid.code())
    );
    let snapshots = case.services.store.clone();
    let latest = || {
        snapshots.latest_broker_portfolio_snapshot(case.principal.owner, case.account, "tinkoff")
    };
    let old_snapshot = latest()
        .await
        .unwrap()
        .expect("the initial observation was stored");

    let control = SqliteStore::open_existing(&path).unwrap();
    // Abort the last movement only once the earlier buy, alias and split are
    // visible on the writer's connection. None of them may survive the error.
    control
        .connection()
        .execute_batch(
            "CREATE TRIGGER test_abort_after_split BEFORE INSERT ON events
         WHEN NEW.source_operation_id = 'fault-withdrawal'
           AND EXISTS (SELECT 1 FROM events WHERE source_operation_id = 'fault-buy')
           AND EXISTS (SELECT 1 FROM events WHERE source_operation_id = 'PLZL:2025-03-27')
           AND EXISTS (SELECT 1 FROM instrument_aliases WHERE value = 'PLZL')
         BEGIN SELECT RAISE(ABORT, 'injected split batch interruption'); END;",
        )
        .unwrap();
    case.broker.operations = vec![
        case.outgoing("fault-withdrawal", case.before, time!(21:00), 5),
        case.buy("fault-buy", time!(20:59), 2),
    ];
    let new_receipt = old_receipt + Duration::from_secs(1);
    case.broker.observed_at = Some(new_receipt);
    let error = case
        .try_sync()
        .await
        .expect_err("the open transaction was interrupted");
    assert!(
        matches!(error, AppError::Store(ref detail) if detail.contains("injected split batch interruption")),
        "{error:?}"
    );
    assert_eq!(case.events().await, events_before);
    assert_eq!(
        case.services.directory.list_aliases().await.unwrap(),
        aliases_before
    );
    assert_eq!(latest().await.unwrap().as_ref(), Some(&old_snapshot));

    control
        .connection()
        .execute_batch("DROP TRIGGER test_abort_after_split")
        .unwrap();
    for _ in 0..2 {
        let outcome = case.sync().await;
        assert_eq!(outcome.set_aside, 0, "{:?}", outcome.recorded);
        let events = case.events().await;
        case.assert_split(&events, (1, 10), "PLZL", isin);
        assert_eq!(case.position(&case.project(&events, case.after)), units(15));
        for id in ["fault-buy", "fault-withdrawal"] {
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.provenance.source_operation_id() == Some(id))
                    .count(),
                1
            );
        }
    }
    let fresh = latest()
        .await
        .unwrap()
        .expect("the clean retry stored the observation");
    assert!(fresh.snapshot.receipt_proven);
    assert_eq!(
        fresh.snapshot.observed_at_ns,
        old_snapshot.snapshot.observed_at_ns + 1_000_000_000
    );
    let aliases_after = case.services.directory.list_aliases().await.unwrap();
    assert_eq!(
        aliases_after
            .iter()
            .filter(|alias| alias.namespace == AliasNamespace::MoexSecid.code()
                && alias.instrument == case.instrument
                && alias.value == "PLZL")
            .count(),
        1
    );
}

#[tokio::test]
async fn snapshot_compares_at_the_brokers_original_cut_not_the_later_sale() {
    for (secid, isin, day, opening_units, terms, observed) in [
        (
            "PLZL",
            "RU000A0JNAA8",
            date!(2025 - 03 - 27),
            2,
            (1, 10),
            units(20),
        ),
        (
            "VTBR",
            "XX0000000001",
            date!(2024 - 07 - 15),
            5001,
            (5000, 1),
            Quantity(Dec::new(Decimal::new(10002, 4))),
        ),
    ] {
        let mut case = Case::new(
            secid,
            isin,
            day,
            serde_json::json!([[day.to_string(), secid, terms.0, terms.1]]),
        );
        if secid == "VTBR" {
            case.services
                .directory
                .record_alias(AliasUpsert {
                    namespace: AliasNamespace::MoexSecid,
                    value: secid.to_owned(),
                    instrument: case.instrument,
                    interval: AliasInterval {
                        valid_from: day,
                        valid_to: Some(case.after),
                    },
                    source: MOEX_ISS_SPLIT_SOURCE,
                })
                .await
                .unwrap();
        }
        let opening = case.operation(
            "opening",
            case.before,
            time!(17:00),
            OperationKind::OpeningPosition {
                instrument: case.instrument,
                custody: None,
                quantity: units(opening_units).0,
                cost_basis_minor: Some(10_000),
                currency: CurrencyCode::Rub,
                assertions: None,
            },
        );
        let mut sale = case.operation(
            "later-sale",
            day,
            time!(12:00),
            OperationKind::Sell {
                instrument: case.instrument,
                custody: None,
                quantity: units(1).0,
                gross_minor: 500,
                fee_minor: None,
                basis_fee: None,
                accrued_interest_minor: None,
                currency: CurrencyCode::Rub,
            },
        );
        sale.dates.settled = Some(day);
        sale.dates.cash_posted = Some(day);
        case.broker.operations = vec![sale, opening];
        let cut = day.with_time(time!(09:00)).assume_utc(); // 12:00 Moscow; the sale is at 15:00.
        let receipt = SystemTime::UNIX_EPOCH
            + Duration::from_secs(u64::try_from(cut.unix_timestamp()).unwrap() + 4 * 3600);
        let row = PortfolioPositionObservation {
            instrument: case.instrument,
            instrument_type: Some("share".to_owned()),
            quantity: observed,
            quantity_lots: None,
            blocked: None,
            blocked_lots: None,
            current_price: None,
            accrued_coupon: None,
        };
        case.broker.position_time = Some(PortfolioPositionTime::At(cut));
        case.broker.observed_at = Some(receipt);
        case.broker.positions = vec![row.clone()];
        let sync = case.sync().await;
        assert_eq!(sync.set_aside, 0, "{:?}", sync.recorded);
        assert_eq!(sync.assertions, 0, "an observation is not a closing claim");
        let journal = case.events().await;
        case.assert_split(&journal, terms, secid, isin);
        assert_eq!(
            case.position(&case.project(&journal, day)),
            Quantity(observed.0.checked_sub(units(1).0).unwrap())
        );
        let snapshot = read_broker_snapshot(&case).await;
        assert_eq!(
            snapshot.source,
            case.broker.channel.source.inner().to_string()
        );
        assert_eq!(snapshot.position_time, Some(PortfolioPositionTime::At(cut)));
        assert_eq!(
            snapshot.observed_at.unwrap().unix_timestamp(),
            cut.unix_timestamp() + 4 * 3600
        );
        assert_eq!(snapshot.journal_as_of, Some(day));
        let comparison = &snapshot.comparisons[&case.instrument];
        assert_eq!(
            (comparison.expected, comparison.observed),
            (Some(observed), Some(observed))
        );
        if secid == "VTBR" {
            assert_eq!(comparison.status.code(), "discrepancy");
            assert_eq!(comparison.status.reason(), Some("fractional_remainder"));
        } else {
            assert_eq!(comparison.status.code(), "matched");
            let original = *comparison;
            // A repeat retains the broker's proof of the original cut.
            case.sync().await;
            assert_eq!(
                read_broker_snapshot(&case).await.comparisons[&case.instrument],
                original
            );

            case.broker.positions.clear();
            case.broker.observed_at = Some(receipt + Duration::from_secs(1));
            case.sync().await;
            let no_row = read_broker_snapshot(&case).await;
            assert!(no_row.report.positions.is_empty());
            let missing = &no_row.comparisons[&case.instrument];
            assert_eq!((missing.expected, missing.observed), (None, None));
            assert_eq!(missing.status.code(), "incomparable");
            assert_eq!(missing.status.reason(), Some("missing_broker_position"));

            case.broker.positions = vec![row];
            case.broker.position_time = None;
            case.broker.observed_at = Some(receipt + Duration::from_secs(2));
            case.sync().await;
            let no_cut = read_broker_snapshot(&case).await;
            assert_eq!(no_cut.position_time, None);
            let missing = &no_cut.comparisons[&case.instrument];
            assert_eq!((missing.expected, missing.observed), (None, Some(observed)));
            assert_eq!(missing.status.code(), "incomparable");
            assert_eq!(missing.status.reason(), Some("missing_broker_time_proof"));
        }
    }
}

async fn read_broker_snapshot(
    case: &Case,
) -> iaam_app::scenarios::broker_snapshot::BrokerSnapshotOutcome {
    broker_portfolio_snapshot(&case.services, &case.principal, case.account, "tinkoff")
        .await
        .expect("read the retained broker observation")
}

#[tokio::test]
async fn rejected_lot_split_stays_partial_until_the_history_is_corrected_and_iss_returns() {
    let day = date!(2025 - 05 - 15);
    let rows = serde_json::json!([["2025-05-15", "THIRDS", 3, 1]]);
    let mut case = Case::new("THIRDS", "XX0000000003", day, rows.clone());
    case.services
        .directory
        .record_alias(AliasUpsert {
            namespace: AliasNamespace::MoexSecid,
            value: "THIRDS".to_owned(),
            instrument: case.instrument,
            interval: AliasInterval {
                valid_from: day,
                valid_to: Some(case.after),
            },
            source: MOEX_ISS_SPLIT_SOURCE,
        })
        .await
        .unwrap();
    let contour =
        ContourDefinition::new(ContourId::new_random(), ContourVersion(1), [case.account]);
    let contour_id = contour.id();
    case.services
        .store
        .insert_contour_version(
            case.principal.owner,
            contour,
            "Invented portfolio".to_owned(),
            vec![case.account],
        )
        .await
        .unwrap();
    case.broker.operations = vec![
        case.buy("lot-one", time!(17:00), 1),
        case.buy("lot-two", time!(18:00), 2),
    ];
    let refused = case.sync().await;
    assert_eq!(refused.set_aside, 1, "{:?}", refused.recorded);
    let journal = case.events().await;
    assert!(!journal.iter().any(|event| matches!(
        event.kind,
        EventKind::CorporateAction {
            action: CorporateAction::Split { .. }
        }
    )));
    let marker = journal
        .iter()
        .find(|event| match &event.kind {
            EventKind::ImportCoverageGap { rows, .. } => rows.iter().any(|row| {
                row.key.source == MOEX_ISS_SPLIT_SOURCE
                    && row.dimensions.contains(&Dimension::Positions)
                    && row.split
                        == Some(SplitRefusal {
                            instrument: case.instrument,
                            effective_date: day,
                            reason: SplitRefusalReason::LotNotRepresentable,
                        })
            }),
            _ => false,
        })
        .expect("the journal keeps the typed lot refusal");
    assert_eq!(marker.account, case.account);
    let marker_id = marker.id;
    for omit in [false, true] {
        if omit {
            case.iss.set_rows(serde_json::json!([]));
            case.sync().await;
        }
        let partial = asset_snapshot(
            &case.services,
            &case.principal,
            contour_id,
            None,
            case.after,
            &HeldScope::None,
        )
        .await
        .expect("the report remains usable")
        .snapshot;
        assert!(partial.positions.holdings.is_empty());
        assert!(partial.positions.totals.is_empty());
        let [refusal] = partial.positions.split_refusals.as_slice() else {
            panic!(
                "expected exactly one partial position: {:?}",
                partial.positions.split_refusals
            );
        };
        assert_eq!(refusal.event, marker_id);
        assert_eq!(refusal.reason.code(), "split_lot_not_representable");
        assert_eq!(
            refusal.reason.split_boundary(),
            Some((MOEX_ISS_SPLIT_SOURCE, day))
        );
    }

    let source_event = |name| {
        journal
            .iter()
            .find(|event| event.provenance.source_operation_id() == Some(name))
            .unwrap()
            .id
    };
    // Correct the actual recorded lots, not the marker. The register has to
    // return and the ratio has to be valid for the corrected lot on replay.
    let corrections = correct_events(
        &case.services,
        &case.principal,
        true,
        &[
            CorrectionRequest::Reversal {
                target: source_event("lot-two"),
            },
            CorrectionRequest::Reversal {
                target: source_event("lot-one"),
            },
        ],
    )
    .await
    .expect("correct the lot history");
    assert_eq!(corrections.len(), 2);
    case.broker.operations = vec![case.buy("corrected-single-lot", time!(17:00), 3)];
    case.iss.set_rows(rows);
    let clean = case.sync().await;
    assert_eq!(clean.set_aside, 0, "{:?}", clean.recorded);
    let resolved = case.events().await;
    case.assert_split(&resolved, (3, 1), "THIRDS", "XX0000000003");
    assert!(resolved.iter().any(
        |event| matches!(event.relation, Relation::Reversal { target } if target == marker_id)
    ));
    let assets = asset_snapshot(
        &case.services,
        &case.principal,
        contour_id,
        None,
        case.after,
        &HeldScope::None,
    )
    .await
    .expect("the corrected assets report")
    .snapshot;
    assert!(assets.positions.split_refusals.is_empty());
    assert_eq!(assets.positions.holdings[0].quantity, units(1));
}

/// A sale this sync could not read leaves the quantity before the split
/// unproven. The planner's fold holds the purchase and no sale at all, so a
/// split published on it would scale a balance the account no longer had, and
/// the position confirmation built on top of that number would be wrong too.
/// The dependent conclusion is withheld — no split fact, no assertion — and the
/// correction that makes the sale readable lets the same register row apply.
#[tokio::test]
async fn a_sale_the_sync_could_not_read_holds_the_split_until_the_history_is_corrected() {
    let rows = serde_json::json!([["2025-03-27", "PLZL", 1, 10]]);
    let mut case = Case::new("PLZL", "RU000A0JNAA8", date!(2025 - 03 - 27), rows.clone());
    let sale = |case: &Case, id: &str, quantity: i64| {
        case.operation(
            id,
            case.before,
            time!(19:00),
            OperationKind::Sell {
                instrument: case.instrument,
                custody: None,
                quantity: units(quantity).0,
                gross_minor: 8_000,
                fee_minor: None,
                basis_fee: None,
                accrued_interest_minor: None,
                currency: CurrencyCode::Rub,
            },
        )
    };
    // Zero units is structurally unreadable: the row is set aside before it can
    // become a fact, exactly like a sale the source could not be parsed for.
    case.broker.operations = vec![
        case.buy("purchase", time!(18:00), 10),
        sale(&case, "sale", 0),
    ];
    let held = case.sync().await;
    // Two questions: the unreadable sale and the ISS row the journal will not
    // apply until the sale is readable.
    assert_eq!(held.set_aside, 2, "{:?}", held.recorded);
    assert_eq!(held.assertions, 0, "{:?}", held.recorded);
    assert!(
        held.recorded.iter().any(|verdict| matches!(verdict,
            Verdict::Quarantined { reason }
                if reason.contains("position coverage before the split boundary"))),
        "{:?}",
        held.recorded
    );
    let journal = case.events().await;
    assert!(
        !journal.iter().any(|event| matches!(
            event.kind,
            EventKind::CorporateAction {
                action: CorporateAction::Split { .. }
            }
        )),
        "a split must not be posted on a quantity this sync could not prove"
    );
    assert!(
        journal.iter().any(|event| matches!(&event.kind,
        EventKind::ImportCoverageGap { rows, .. }
            if rows.iter().any(|row| row.key.source == MOEX_ISS_SPLIT_SOURCE
                && row.split
                    == Some(SplitRefusal {
                        instrument: case.instrument,
                        effective_date: case.day,
                        reason: SplitRefusalReason::Unknown,
                    })))),
        "the refusal keeps the ISS row and its boundary"
    );
    // The refusal withholds the quantity it could not prove, so the account's
    // ten units are not published as a holding either.
    assert!(
        case.project(&journal, case.after)
            .state()
            .balances()
            .position(&PositionKey {
                account: case.account,
                instrument: case.instrument,
            })
            .is_none(),
        "the unproven quantity is not published"
    );

    // The same sale, now readable: eight of ten units are sold before the
    // split, so the register applies to two and the boundary refusal is
    // resolved rather than repeating.
    case.broker.operations = vec![
        case.buy("purchase", time!(18:00), 10),
        sale(&case, "sale", 8),
    ];
    let corrected = case.sync().await;
    assert_eq!(corrected.set_aside, 0, "{:?}", corrected.recorded);
    let resolved = case.events().await;
    case.assert_split(&resolved, (1, 10), "PLZL", "RU000A0JNAA8");
    let resolved_projection = case.project(&resolved, case.after);
    assert_eq!(case.position(&resolved_projection), units(20));
    // The refused-sale question is answered by the readable row, and the split
    // marker the first attempt wrote is reversed rather than left to repeat.
    assert!(
        iaam_core::event::correction::resolve(&resolved)
            .expect("effective history")
            .iter()
            .all(|event| !matches!(&event.kind,
                EventKind::ImportCoverageGap { rows, .. }
                    if rows.iter().any(|row| row.split.is_some()))),
        "no split boundary refusal stays effective once the row applies"
    );
}

/// A retraction of the ISS fact that a proven, same-instrument conversion
/// replaces must not hide the position: the replacement already establishes the
/// new units, so the next sync recognises the row as answered instead of
/// writing a gap over a correct holding. A retraction with nothing effective in
/// its slot is the opposite case and stays withheld.
#[tokio::test]
async fn a_retracted_iss_split_with_a_proven_equivalent_keeps_the_position_on_a_retry() {
    use iaam_core::dates::{CashPostedDate, EffectiveOrder, EventDates};
    use iaam_core::event::Confidence;
    use iaam_core::event::corporate_action::{BasisTransferRule, FractionalTreatment};
    use iaam_core::event::leg::Leg;
    use iaam_core::event::provenance::{Provenance, RawHash};
    use iaam_core::ids::{CustodyId, EventId};

    let rows = serde_json::json!([["2025-03-27", "PLZL", 1, 10]]);
    let mut case = Case::new("PLZL", "RU000A0JNAA8", date!(2025 - 03 - 27), rows.clone());
    case.broker.operations = vec![case.buy("purchase", time!(18:00), 2)];
    assert_eq!(case.sync().await.set_aside, 0);
    let journal = case.events().await;
    let split = journal
        .iter()
        .find(|event| {
            matches!(
                event.kind,
                EventKind::CorporateAction {
                    action: CorporateAction::Split { .. }
                }
            )
        })
        .expect("the ISS split")
        .id;

    // The proven equivalent: two old units became twenty, basis carried over,
    // no cash and no fraction. Same instrument, so it explains the whole
    // position without declaring a successor.
    let custody = CustodyId::new_random();
    case.services
        .directory
        .record_custody_place(
            case.principal.owner,
            iaam_app::ports::CustodyUpsert {
                id: custody,
                title: "Invented depositary".to_owned(),
                institution: None,
                origin: iaam_core::custody::CustodyOrigin::Declared,
            },
        )
        .await
        .expect("the custody place the equivalent names");
    let equivalent = Event {
        id: EventId::new_random(),
        owner: case.principal.owner,
        account: case.account,
        kind: EventKind::CorporateAction {
            action: CorporateAction::Conversion {
                predecessor: case.instrument,
                successor: case.instrument,
                custody,
                ratio: Dec::new(Decimal::from(10)),
                quantity_in: units(2),
                quantity_out: units(20),
                fractional: FractionalTreatment::NotApplicable,
                compensation: None,
                effective_date: case.day,
                record_date: None,
                grounds: Some("verified depositary statement".to_owned()),
                basis_transfer: BasisTransferRule::CarryOver,
            },
        },
        dates: EventDates::for_cash(CashPostedDate(case.day)),
        order: EffectiveOrder::new(case.day, 7),
        legs: vec![
            Leg::security(case.account, custody, case.instrument, units(-2)),
            Leg::security(case.account, custody, case.instrument, units(20)),
        ],
        provenance: Provenance::new(
            SourceId::new_random(),
            RawHash::parse(&"7".repeat(64)).unwrap(),
            ParserVersion("manual/1".to_owned()),
        ),
        relation: Relation::None,
        confidence: Confidence::Known,
        idempotency_key: None,
    };
    let equivalent_id = equivalent.id;
    correct_events(
        &case.services,
        &case.principal,
        true,
        &[CorrectionRequest::Reversal { target: split }],
    )
    .await
    .expect("the retraction commits");
    case.services
        .store
        .append_events(vec![equivalent], IdentityScope::Account)
        .await
        .expect("the proven equivalent is accepted in the retracted slot");

    // The same register row again: the row's historical ISS fact is retracted,
    // but the slot has an effective, proven replacement, so nothing is hidden.
    let retry = case.sync().await;
    let answered = case.events().await;
    assert!(
        !answered.iter().any(|event| matches!(&event.kind,
            EventKind::ImportCoverageGap { rows, .. }
                if rows.iter().any(|row| row.key.source == MOEX_ISS_SPLIT_SOURCE))),
        "a proven replacement must not be answered with a gap: {:?}",
        retry.recorded
    );
    let projection = case.project(&answered, case.after);
    assert_eq!(case.position(&projection), units(20));
    assert!(
        iaam_core::event::correction::resolve(&answered)
            .expect("effective history")
            .iter()
            .any(|event| event.id == equivalent_id),
        "the replacement stays the one effective action"
    );

    // Clean retraction: no replacement in the slot, so the row is held and the
    // position is not published from units the journal cannot prove.
    let mut reversal = answered
        .iter()
        .find(|event| event.id == equivalent_id)
        .expect("the equivalent")
        .clone();
    reversal.id = EventId::new_random();
    reversal.relation = Relation::Reversal {
        target: equivalent_id,
    };
    reversal.legs = Vec::new();
    correct_events(
        &case.services,
        &case.principal,
        true,
        &[CorrectionRequest::Reversal {
            target: equivalent_id,
        }],
    )
    .await
    .expect("the replacement is retracted too");
    let held = case.sync().await;
    assert!(
        held.recorded.iter().any(|verdict| matches!(verdict,
            Verdict::Quarantined { reason } if reason.contains("explicit correction required"))),
        "{:?}",
        held.recorded
    );
    let withheld = case.project(&case.events().await, case.after);
    assert!(
        withheld
            .state()
            .balances()
            .position(&PositionKey {
                account: case.account,
                instrument: case.instrument,
            })
            .is_none(),
        "a clean retraction does not prove the old units are current"
    );
}
