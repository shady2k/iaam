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
    ParsedOperations, PortfolioAsOf, PortfolioSnapshot, Principal, Scope,
};
use iaam_app::scenarios::correction::{CorrectionRequest, correct_events};
use iaam_app::scenarios::reports::{HeldScope, ReturnsQuery, asset_snapshot, returns};
use iaam_app::sync::{BrokerSyncRequest, SyncOutcome, sync_broker};
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::dates::{CashPostedDate, TradeDate};
use iaam_core::event::corporate_action::{CorporateAction, MOEX_ISS_SPLIT_SOURCE, SplitRatio};
use iaam_core::event::kind::EventKind;
use iaam_core::event::provenance::ParserVersion;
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
            duplicates: Vec::new(),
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
            as_of: PortfolioAsOf::Current,
            claims: Vec::new(),
            refused: Vec::new(),
            observed_on: None,
            positions: Vec::new(),
            observed_at: self.observed_at,
            position_time: None,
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
    // The operation feed is deliberately newest first.
    case.broker.operations = vec![
        case.outgoing("withdrawal", case.before, time!(21:00), 5),
        case.buy("opening-buy", time!(20:59), 2),
    ];
    let first = case.sync().await;
    assert_eq!(first.set_aside, 0, "{:?}", first.recorded);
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
    assert_eq!(
        case.position(&case.project(&after_retraction, case.after)),
        units(2)
    );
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
