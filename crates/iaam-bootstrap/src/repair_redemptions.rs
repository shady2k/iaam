//! One-shot CLI command for repairing historical redemption `cash_posted` dates.
//!
//! Dry-run by default: reads the SQLite file with `SQLITE_OPEN_READ_ONLY` +
//! `PRAGMA query_only=ON` and computes the preview without opening a write
//! transaction (`BEGIN IMMEDIATE`). Prints only anonymized counters
//! (candidates, skips by reason, order conflicts). Pass `--apply` to execute
//! the repair `Replacement` batch inside a single `Store::transact`.
//!
//! All T-Invest network reads happen strictly *before* `Store::transact` is
//! opened. `diagnose-tinvest`, HTTP API, schema, and the broker sync path
//! (`PRA-001`) are untouched.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::scenarios::redemption_repair::{
    ConfirmedKind, ConfirmedRedemption, RedemptionRepairReport, preview_redemption_repair,
    run_redemption_repair,
};
use iaam_broker::credentials::{BrokerToken, SealedToken, open};
use iaam_broker::environment::Environment;
use iaam_broker::operation_kind::{ChannelOperationKind, OperationKindDictionary};
use iaam_broker::tinkoff::dictionary_seed::TINKOFF_OPERATION_KINDS;
use iaam_broker::tinkoff::parse::{ChannelOperation, ChannelOrderState, parse_operations};
use iaam_broker::tinkoff::{GetOperationsByCursorRequest, TinkoffClient};
use iaam_core::event::corporate_action::CorporateAction;
use iaam_core::event::correction::resolve_with_supersession;
use iaam_core::event::kind::EventKind;
use iaam_core::ids::{AccountId, InstrumentId, OwnerId};
use iaam_core::instrument::AliasNamespace;
use iaam_core::money::Money;
use iaam_http::{BrokerEgress, Gateway, RequestAllowance};
use iaam_store::SqliteStore;
use iaam_store::broker_access::SoleOwner;
use iaam_store::documents::BrokerCode;
use time::format_description::well_known::Iso8601;
use time::{Date, Duration};

use crate::config::Places;
use crate::read_broker_key;

/// Page size requested from `GetOperationsByCursor`.
const OPERATIONS_PAGE_LIMIT: i32 = 1000;

/// Maximum cursor pages fetched per account to bound one-shot execution.
const MAX_PAGES_PER_ACCOUNT: usize = 50;

/// Arguments for `iaam broker repair-redemptions`.
#[derive(Debug, clap::Args)]
pub(super) struct Args {
    /// Path to a SQLite database file (defaults to the configured instance DB).
    #[arg(long)]
    database: Option<PathBuf>,
    /// Explicitly write the repair `Replacement` batch. Without this flag the
    /// command runs in read-only dry-run mode.
    #[arg(long)]
    apply: bool,
    /// Optional first UTC date to query from T-Invest (YYYY-MM-DD, inclusive).
    #[arg(long)]
    from: Option<String>,
    /// Optional last UTC date to query from T-Invest (YYYY-MM-DD, inclusive).
    #[arg(long)]
    to: Option<String>,
}

/// Errors emitted with fixed text so no identifier, date, or payload leaks.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum RepairError {
    #[error("use valid UTC dates in YYYY-MM-DD format with from <= to")]
    Range,
    #[error("the instance paths could not be resolved")]
    Places,
    #[error("could not open or read the database")]
    Database,
    #[error("the database must contain one owner with an active T-Invest production credential")]
    Access,
    #[error("could not read the broker key or decrypt the T-Invest credential")]
    Key,
    #[error("T-Invest egress is disabled or its switch is invalid")]
    Egress,
    #[error("could not open the instance's outbound gateway")]
    Gateway,
    #[error("failed to fetch or parse T-Invest operations")]
    Fetch,
    #[error("T-Invest operations pagination exceeded the page limit before completion")]
    PageLimit,
    #[error("redemption repair transaction failed")]
    Repair,
}

fn parse_optional_date(raw: Option<&str>) -> Result<Option<Date>, RepairError> {
    raw.map(|text| Date::parse(text, &Iso8601::DATE).map_err(|_| RepairError::Range))
        .transpose()
}

fn is_candidate_redemption(event: &iaam_core::event::Event) -> bool {
    matches!(
        event.kind,
        EventKind::CorporateAction {
            action: CorporateAction::PartialRedemption { .. }
                | CorporateAction::Redemption { .. }
                | CorporateAction::UnitRedemption { .. },
        }
    ) && event.dates.cash_posted.is_none()
        && event.dates.paid.is_none()
}

fn credentials(
    store: &SqliteStore,
    owner: OwnerId,
    key: &iaam_broker::credentials::Key,
) -> Result<BrokerToken, RepairError> {
    let broker = BrokerCode::parse("tinkoff").expect("fixed broker code");
    let access = store
        .find_broker_access(owner, &broker, Environment::Prod.code())
        .map_err(|_| RepairError::Database)?
        .ok_or(RepairError::Access)?;
    open(key, &SealedToken::of(access.nonce, access.ciphertext)).map_err(|_| RepairError::Key)
}

fn confirmed_kind(
    dictionary: &OperationKindDictionary,
    source_kind: &str,
) -> Option<ConfirmedKind> {
    match dictionary.kind_of(source_kind) {
        ChannelOperationKind::BondAmortisation => Some(ConfirmedKind::PartialRedemption),
        ChannelOperationKind::BondRedemption => Some(ConfirmedKind::Redemption),
        _ => None,
    }
}

fn broker_handle(kind: &str, raw: &str) -> String {
    let normalized =
        uuid::Uuid::parse_str(raw).map_or_else(|_| raw.to_owned(), |id| id.to_string());
    format!("tinkoff:{kind}:{normalized}")
}

fn resolve_operation_instrument(
    store: &SqliteStore,
    op: &ChannelOperation,
    on: Date,
) -> Option<InstrumentId> {
    if let Some(uid) = op.instrument_uid.as_deref().filter(|s| !s.is_empty())
        && let Ok(Some(id)) = store.find_instrument_by_broker_handle(&broker_handle("uid", uid))
    {
        return Some(id);
    }
    if let Some(figi) = op.figi.as_deref().filter(|s| !s.is_empty())
        && let Ok(Some(id)) = store.find_instrument_by_broker_handle(&broker_handle("figi", figi))
    {
        return Some(id);
    }
    if let Some(pos) = op.position_uid.as_deref().filter(|s| !s.is_empty())
        && let Ok(Some(id)) =
            store.find_instrument_by_broker_handle(&broker_handle("position_uid", pos))
    {
        return Some(id);
    }
    if let Some(uid) = op.instrument_uid.as_deref().filter(|s| !s.is_empty())
        && let Ok(id) = store.resolve_instrument(AliasNamespace::BrokerCode, uid, on)
    {
        return Some(id);
    }
    if let Some(figi) = op.figi.as_deref().filter(|s| !s.is_empty())
        && let Ok(id) = store.resolve_instrument(AliasNamespace::Figi, figi, on)
    {
        return Some(id);
    }
    None
}

fn build_confirmed_row(
    account: AccountId,
    op: ChannelOperation,
    date: Date,
    dictionary: &OperationKindDictionary,
    resolve_instrument: &impl Fn(&ChannelOperation, Date) -> Option<InstrumentId>,
) -> ConfirmedRedemption {
    let kind = confirmed_kind(dictionary, &op.source_kind);
    let instrument = resolve_instrument(&op, date);
    let amount = op
        .payment
        .as_ref()
        .map(|payment| Money::new(payment.amount, payment.currency));
    ConfirmedRedemption {
        account,
        source_operation_id: op.operation_id,
        cash_posted: date,
        kind,
        instrument,
        amount,
    }
}

struct FetchWindow<'a> {
    account: AccountId,
    broker_account: &'a str,
    from: Date,
    to: Date,
    max_pages: usize,
}

async fn fetch_confirmed_with<F, Fut>(
    window: FetchWindow<'_>,
    dictionary: &OperationKindDictionary,
    resolve_instrument: impl Fn(&ChannelOperation, Date) -> Option<InstrumentId>,
    mut fetch_page: F,
) -> Result<Vec<ConfirmedRedemption>, RepairError>
where
    F: FnMut(GetOperationsByCursorRequest) -> Fut,
    Fut: Future<Output = Result<String, RepairError>>,
{
    let start = window.from.saturating_sub(Duration::days(1));
    let end = window.to.saturating_add(Duration::days(1));
    let from_ts = format!("{start}T00:00:00Z");
    let to_ts = format!("{end}T23:59:59.999999999Z");

    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    let mut confirmed = Vec::new();
    let mut completed = false;

    for _ in 0..window.max_pages {
        let mut request = GetOperationsByCursorRequest::new(window.broker_account.to_owned());
        request.from = Some(from_ts.clone());
        request.to = Some(to_ts.clone());
        request.limit = Some(OPERATIONS_PAGE_LIMIT);
        request.state = Some("OPERATION_STATE_EXECUTED".to_owned());
        request.without_commissions = true;
        request.without_trades = true;
        request.without_overnights = true;
        request.cursor = cursor.clone();

        let body = fetch_page(request).await?;
        let page = parse_operations(&body).map_err(|_| RepairError::Fetch)?;

        for op in page.operations {
            if op.broker_account_id != window.broker_account {
                continue;
            }
            if op.rejection.is_some() || op.state != ChannelOrderState::Executed {
                continue;
            }
            if let Some(date) = op.date {
                confirmed.push(build_confirmed_row(
                    window.account,
                    op,
                    date,
                    dictionary,
                    &resolve_instrument,
                ));
            }
        }

        if !page.has_next {
            completed = true;
            break;
        }
        let Some(next) = page.next_cursor.filter(|c| !c.is_empty()) else {
            return Err(RepairError::Fetch);
        };
        if !seen_cursors.insert(next.clone()) {
            return Err(RepairError::Fetch);
        }
        cursor = Some(next);
    }

    if !completed {
        return Err(RepairError::PageLimit);
    }

    Ok(confirmed)
}

fn tinkoff_dictionary() -> Result<OperationKindDictionary, RepairError> {
    let (dictionary, unreadable) =
        OperationKindDictionary::build(TINKOFF_OPERATION_KINDS.iter().copied());
    if !unreadable.is_empty() {
        return Err(RepairError::Fetch);
    }
    Ok(dictionary)
}

/// Run read-only dry-run repair over `db_path` using `SQLITE_OPEN_READ_ONLY` +
/// `PRAGMA query_only=ON`, without issuing `BEGIN IMMEDIATE`.
fn run_dry_run_read_only(
    db_path: &Path,
    owner: OwnerId,
    confirmed: &[ConfirmedRedemption],
) -> Result<RedemptionRepairReport, RepairError> {
    let store = SqliteStore::open_read_only(db_path).map_err(|_| RepairError::Database)?;
    let events = store
        .load_events(owner)
        .map_err(|_| RepairError::Database)?;
    preview_redemption_repair(&events, confirmed).map_err(|_| RepairError::Repair)
}

pub(super) async fn run(
    args: Args,
    get: &impl Fn(&str) -> Option<OsString>,
) -> Result<RedemptionRepairReport, RepairError> {
    let from_override = parse_optional_date(args.from.as_deref())?;
    let to_override = parse_optional_date(args.to.as_deref())?;
    if let (Some(from), Some(to)) = (from_override, to_override)
        && from > to
    {
        return Err(RepairError::Range);
    }

    let places = Places::from_lookup(get).map_err(|_| RepairError::Places)?;
    let db_path = args
        .database
        .as_deref()
        .unwrap_or(&places.database.path)
        .to_path_buf();

    // Step 1: Read-only snapshot before any network call.
    let read_store = SqliteStore::open_read_only(&db_path).map_err(|_| RepairError::Database)?;
    let SoleOwner::Single(owner) = read_store
        .sole_token_owner()
        .map_err(|_| RepairError::Database)?
    else {
        return Err(RepairError::Access);
    };

    let events = read_store
        .load_events(owner)
        .map_err(|_| RepairError::Database)?;
    let resolution = resolve_with_supersession(&events).map_err(|_| RepairError::Database)?;

    let mut account_ranges: BTreeMap<AccountId, (Date, Date)> = BTreeMap::new();
    for event in resolution.effective() {
        if !is_candidate_redemption(event) || event.provenance.source_operation_id().is_none() {
            continue;
        }
        let day = event.order.date();
        account_ranges
            .entry(event.account)
            .and_modify(|(min_d, max_d)| {
                if day < *min_d {
                    *min_d = day;
                }
                if day > *max_d {
                    *max_d = day;
                }
            })
            .or_insert((day, day));
    }

    // Step 2: Fetch T-Invest OperationItem facts strictly before Store::transact.
    let mut confirmed = Vec::new();
    if !account_ranges.is_empty() {
        let bindings: BTreeMap<AccountId, String> = read_store
            .diagnostic_tinvest_bindings(owner)
            .map_err(|_| RepairError::Database)?
            .into_iter()
            .map(|binding| (binding.account, binding.broker_account))
            .collect();

        let to_fetch: Vec<(AccountId, String, Date, Date)> = account_ranges
            .into_iter()
            .filter_map(|(account, (min_d, max_d))| {
                let broker_account = bindings.get(&account)?.clone();
                let from = from_override.unwrap_or(min_d);
                let to = to_override.unwrap_or(max_d);
                (from <= to).then_some((account, broker_account, from, to))
            })
            .collect();

        if !to_fetch.is_empty() {
            let dictionary = tinkoff_dictionary()?;
            let stored = read_store
                .broker_egress()
                .map_err(|_| RepairError::Database)?;
            let egress =
                BrokerEgress::resolve(get, stored.enabled).map_err(|_| RepairError::Egress)?;
            if egress == BrokerEgress::Off {
                return Err(RepairError::Egress);
            }
            let key_place = places
                .broker_key
                .as_ref()
                .map_err(|_| RepairError::Places)?;
            let key = read_broker_key(&key_place.path).map_err(|_| RepairError::Key)?;
            let token = credentials(&read_store, owner, &key)?;
            let gateway = Gateway::production_uncached(egress, &places.database.path)
                .map_err(|_| RepairError::Gateway)?;
            let client = TinkoffClient::new(Environment::Prod, token, Arc::new(gateway));
            let allowance = RequestAllowance::new(
                u32::try_from(to_fetch.len().saturating_mul(MAX_PAGES_PER_ACCOUNT))
                    .unwrap_or(u32::MAX),
            );

            for (account, broker_account, from, to) in to_fetch {
                let mut rows = fetch_confirmed_with(
                    FetchWindow {
                        account,
                        broker_account: &broker_account,
                        from,
                        to,
                        max_pages: MAX_PAGES_PER_ACCOUNT,
                    },
                    &dictionary,
                    |op, date| resolve_operation_instrument(&read_store, op, date),
                    |request| {
                        let client = &client;
                        let allowance = &allowance;
                        async move {
                            client
                                .get_operations_by_cursor(&request, None, allowance)
                                .await
                                .map_err(|_| RepairError::Fetch)
                        }
                    },
                )
                .await?;
                confirmed.append(&mut rows);
            }
        }
    }
    drop(read_store);

    // Step 3: Dry-run reads directly via SQLITE_OPEN_READ_ONLY (never calls
    // BEGIN IMMEDIATE); `--apply` executes inside a single Store::transact.
    if !args.apply {
        return run_dry_run_read_only(&db_path, owner, &confirmed);
    }

    let store = SqliteStore::open(&db_path).map_err(|_| RepairError::Database)?;
    let adapter = SqliteAdapter::new(store);
    run_redemption_repair(&adapter, owner, confirmed, true)
        .await
        .map_err(|_| RepairError::Repair)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use iaam_core::ids::OwnerId;
    use iaam_store::tokens::{TokenRecord, TokenScope};
    use time::macros::date;
    use uuid::Uuid;

    #[derive(Debug, Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: Args,
    }

    fn temp_db(label: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("iaam-repair-cli-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("iaam.sqlite");
        (dir, path)
    }

    #[tokio::test]
    async fn default_dry_run_succeeds_read_only_in_delete_and_wal_modes() {
        for mode in ["DELETE", "WAL"] {
            let (dir, db_path) = temp_db(mode);
            let owner = OwnerId::new_random();
            {
                let store = SqliteStore::open(&db_path).expect("create db");
                store
                    .insert_token(
                        &TokenRecord {
                            id: Uuid::new_v4(),
                            owner,
                            label: "owner".to_owned(),
                            scope: TokenScope::Owner,
                            revoked: false,
                        },
                        "hash",
                    )
                    .expect("seed owner");
                drop(store);
                // Switch journal mode explicitly to test both DELETE and WAL.
                let conn = rusqlite::Connection::open(&db_path).expect("open conn");
                conn.pragma_update(None, "journal_mode", mode)
                    .expect("set journal_mode");
            }

            let parsed = Wrapper::parse_from([
                "repair-redemptions",
                "--database",
                db_path.to_str().expect("utf8 path"),
            ]);
            assert!(!parsed.args.apply, "dry-run must be the default");

            let env = |name: &str| match name {
                "IAAM_DATABASE" => Some(db_path.as_os_str().to_owned()),
                _ => None,
            };
            let report = run(parsed.args, &env).await.expect("dry-run must succeed");
            assert_eq!(report.mode, "dry_run");
            assert_eq!(report.written, 0);
            assert_eq!(report.redemptions_total, 0);

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn pagination_fails_with_page_limit_when_has_next_is_still_true() {
        let dictionary = tinkoff_dictionary().expect("dictionary");
        let account = AccountId::new_random();
        let mut calls = 0usize;

        let result = fetch_confirmed_with(
            FetchWindow {
                account,
                broker_account: "acc-1",
                from: date!(2026 - 05 - 01),
                to: date!(2026 - 05 - 02),
                max_pages: MAX_PAGES_PER_ACCOUNT,
            },
            &dictionary,
            |_, _| None,
            |_request| {
                calls += 1;
                let cursor = format!("cursor-{calls}");
                async move {
                    Ok(serde_json::json!({
                        "hasNext": true,
                        "nextCursor": cursor,
                        "items": []
                    })
                    .to_string())
                }
            },
        )
        .await;

        assert_eq!(result, Err(RepairError::PageLimit));
        assert_eq!(calls, MAX_PAGES_PER_ACCOUNT);
    }

    #[tokio::test]
    async fn pagination_fails_when_has_next_is_true_without_cursor() {
        let dictionary = tinkoff_dictionary().expect("dictionary");
        let account = AccountId::new_random();

        let result = fetch_confirmed_with(
            FetchWindow {
                account,
                broker_account: "acc-1",
                from: date!(2026 - 05 - 01),
                to: date!(2026 - 05 - 02),
                max_pages: MAX_PAGES_PER_ACCOUNT,
            },
            &dictionary,
            |_, _| None,
            |_request| async move {
                Ok(serde_json::json!({
                    "hasNext": true,
                    "nextCursor": "",
                    "items": []
                })
                .to_string())
            },
        )
        .await;

        assert_eq!(result, Err(RepairError::Fetch));
    }

    #[tokio::test]
    async fn resolves_tinvest_json_through_isin_only_catalogue_and_matches_unit_redemption() {
        use iaam_core::dates::{EffectiveOrder, EventDates, SettledDate};
        use iaam_core::event::leg::Leg;
        use iaam_core::event::provenance::{ParserVersion, Provenance, RawHash};
        use iaam_core::event::{Confidence, Event, Relation};
        use iaam_core::ids::{CustodyId, EventId, SourceId};
        use iaam_core::instrument::{CurrencyRoles, InstrumentKind};
        use iaam_core::money::{CurrencyCode, PostedMinor, Quantity};
        use iaam_store::reference::InstrumentRecord;

        let (dir, db_path) = temp_db("isin-only");
        let owner = OwnerId::new_random();
        let account = AccountId::new_random();
        let source = SourceId::new_random();
        let custody = CustodyId::new_random();
        let instrument_id = InstrumentId::new_random();
        let uid = Uuid::new_v4().to_string();
        let day = date!(2026 - 08 - 10);

        let mut store = SqliteStore::open(&db_path).expect("open db");
        // Register instrument through the standard ISIN-only catalogue path
        // plus `instrument_broker_blocks`, with NO BrokerCode or Figi alias.
        store
            .register_instrument_with_isin(
                &InstrumentRecord {
                    id: instrument_id,
                    kind: Some(InstrumentKind::Bond),
                    symbol: "RU000A10TEST".to_owned(),
                    title: "Invented Fund".to_owned(),
                    currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                    lineage: None,
                    metadata: None,
                    blocked_tca_flag: false,
                },
                "RU000A10TEST",
                source,
                day,
            )
            .expect("register instrument with isin");
        store
            .update_blocked_tca_flag(instrument_id, &broker_handle("uid", &uid), false)
            .expect("record broker handle");

        let dictionary = tinkoff_dictionary().expect("dictionary");
        let page_json = serde_json::json!({
            "hasNext": false,
            "nextCursor": "",
            "items": [{
                "cursor": "c-1",
                "brokerAccountId": "acc-1",
                "id": "op-unit-json",
                "parentOperationId": "",
                "currency": "rub",
                "payment": { "currency": "rub", "units": "1000", "nano": 0 },
                "price": { "currency": "rub", "units": "1000", "nano": 0 },
                "state": "OPERATION_STATE_EXECUTED",
                "quantity": "1",
                "quantityRest": "0",
                "figi": "BBG000TEST01",
                "instrumentUid": uid,
                "positionUid": "",
                "date": "2026-08-11T09:00:00Z",
                "type": "OPERATION_TYPE_BOND_REPAYMENT_FULL",
                "tradesInfo": { "trades": [] }
            }]
        })
        .to_string();

        let confirmed = fetch_confirmed_with(
            FetchWindow {
                account,
                broker_account: "acc-1",
                from: day,
                to: date!(2026 - 08 - 11),
                max_pages: MAX_PAGES_PER_ACCOUNT,
            },
            &dictionary,
            |op, on| resolve_operation_instrument(&store, op, on),
            |_request| {
                let body = page_json.clone();
                async move { Ok(body) }
            },
        )
        .await
        .expect("fetch confirmed from json");

        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].instrument, Some(instrument_id));
        assert_eq!(confirmed[0].kind, Some(ConfirmedKind::Redemption));

        let compensation = Money::new(PostedMinor::new(100_000), CurrencyCode::Rub);
        let event = Event {
            id: EventId::new_random(),
            owner,
            account,
            kind: EventKind::CorporateAction {
                action: CorporateAction::UnitRedemption {
                    instrument: instrument_id,
                    custody: Some(custody),
                    quantity: Quantity(iaam_core::numeric::decimal::Dec::new(1.into())),
                    principal_returned_per_unit: iaam_core::money::ReturnedPrincipal::PerUnit(
                        iaam_core::money::PerUnitAmount::new(
                            iaam_core::numeric::decimal::Dec::new(1000.into()),
                            CurrencyCode::Rub,
                        ),
                    ),
                    compensation,
                    effective_date: day,
                    record_date: None,
                    grounds: None,
                },
            },
            dates: EventDates {
                settled: Some(SettledDate(day)),
                ..EventDates::empty()
            },
            order: EffectiveOrder::new(day, 1),
            legs: vec![
                Leg::security(
                    account,
                    custody,
                    instrument_id,
                    Quantity(iaam_core::numeric::decimal::Dec::new((-1).into())),
                ),
                Leg::cash(account, compensation),
            ],
            provenance: Provenance::new(
                source,
                RawHash::parse(&"a".repeat(64)).expect("hash"),
                ParserVersion("tinkoff-api/7".to_owned()),
            )
            .with_source_operation_id("op-unit-json"),
            relation: Relation::None,
            confidence: Confidence::Known,
            idempotency_key: Some("tinkoff/op-unit-json".to_owned()),
        };

        let report = preview_redemption_repair(&[event], &confirmed).expect("preview");
        assert_eq!(report.candidates, 1);
        assert_eq!(report.matched, 1);
        assert_eq!(report.planned, 1);
        assert_eq!(report.skipped.payload_mismatch, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn covers_instrument_fallbacks_filters_and_run_error_paths() {
        use iaam_core::ids::SourceId;
        use iaam_core::instrument::{AliasInterval, CurrencyRoles, InstrumentKind};
        use iaam_core::money::CurrencyCode;
        use iaam_store::reference::{AliasRecord, InstrumentRecord};

        let (dir, db_path) = temp_db("fallbacks");
        let source = SourceId::new_random();
        let owner = OwnerId::new_random();
        let account = AccountId::new_random();
        let on = date!(2026 - 08 - 10);

        let i_figi_handle = InstrumentId::new_random();
        let i_pos_handle = InstrumentId::new_random();
        let i_broker_alias = InstrumentId::new_random();
        let i_figi_alias = InstrumentId::new_random();

        let store = SqliteStore::open(&db_path).expect("open db");
        for (id, sym) in [
            (i_figi_handle, "F1"),
            (i_pos_handle, "P1"),
            (i_broker_alias, "B1"),
            (i_figi_alias, "A1"),
        ] {
            store
                .upsert_instrument(&InstrumentRecord {
                    id,
                    kind: Some(InstrumentKind::Bond),
                    symbol: sym.to_owned(),
                    title: sym.to_owned(),
                    currencies: CurrencyRoles::uniform(CurrencyCode::Rub),
                    lineage: None,
                    metadata: None,
                    blocked_tca_flag: false,
                })
                .expect("upsert");
        }
        store
            .update_blocked_tca_flag(i_figi_handle, "tinkoff:figi:FIGI_HANDLE", false)
            .expect("figi handle");
        store
            .update_blocked_tca_flag(i_pos_handle, "tinkoff:position_uid:pos-1", false)
            .expect("pos handle");
        store
            .record_alias(&AliasRecord {
                namespace: AliasNamespace::BrokerCode,
                value: "uid-alias".to_owned(),
                instrument: i_broker_alias,
                interval: AliasInterval {
                    valid_from: date!(2020 - 01 - 01),
                    valid_to: None,
                },
                source,
            })
            .expect("broker alias");
        store
            .record_alias(&AliasRecord {
                namespace: AliasNamespace::Figi,
                value: "FIGI_ALIAS".to_owned(),
                instrument: i_figi_alias,
                interval: AliasInterval {
                    valid_from: date!(2020 - 01 - 01),
                    valid_to: None,
                },
                source,
            })
            .expect("figi alias");

        let mk_op = |uid: &str, figi: &str, pos: &str| {
            let body = serde_json::json!({
                "hasNext": false,
                "nextCursor": "",
                "items": [{
                    "cursor": "c-1",
                    "brokerAccountId": "acc-1",
                    "id": "op-1",
                    "parentOperationId": "",
                    "currency": "rub",
                    "payment": { "currency": "rub", "units": "100", "nano": 0 },
                    "price": { "currency": "rub", "units": "100", "nano": 0 },
                    "state": "OPERATION_STATE_EXECUTED",
                    "quantity": "1",
                    "quantityRest": "0",
                    "figi": figi,
                    "instrumentUid": uid,
                    "positionUid": pos,
                    "date": "2026-08-10T09:00:00Z",
                    "type": "OPERATION_TYPE_BOND_REPAYMENT",
                    "tradesInfo": { "trades": [] }
                }]
            })
            .to_string();
            parse_operations(&body).expect("parse").operations.remove(0)
        };

        assert_eq!(
            resolve_operation_instrument(&store, &mk_op("", "FIGI_HANDLE", ""), on),
            Some(i_figi_handle)
        );
        assert_eq!(
            resolve_operation_instrument(&store, &mk_op("", "", "pos-1"), on),
            Some(i_pos_handle)
        );
        assert_eq!(
            resolve_operation_instrument(&store, &mk_op("uid-alias", "", ""), on),
            Some(i_broker_alias)
        );
        assert_eq!(
            resolve_operation_instrument(&store, &mk_op("", "FIGI_ALIAS", ""), on),
            Some(i_figi_alias)
        );
        assert_eq!(
            resolve_operation_instrument(&store, &mk_op("missing", "missing", "missing"), on),
            None
        );

        let dictionary = tinkoff_dictionary().expect("dictionary");
        assert_eq!(
            confirmed_kind(&dictionary, "OPERATION_TYPE_BOND_REPAYMENT"),
            Some(ConfirmedKind::PartialRedemption)
        );
        assert_eq!(confirmed_kind(&dictionary, "OPERATION_TYPE_COUPON"), None);

        // Filter out foreign brokerAccountId and non-executed state; reject duplicate cursor.
        let filtered_json = serde_json::json!({
            "hasNext": false,
            "nextCursor": "",
            "items": [
                {
                    "cursor": "c-1",
                    "brokerAccountId": "other-account",
                    "id": "op-foreign",
                    "currency": "rub",
                    "payment": { "currency": "rub", "units": "10", "nano": 0 },
                    "state": "OPERATION_STATE_EXECUTED",
                    "date": "2026-08-10T09:00:00Z",
                    "type": "OPERATION_TYPE_BOND_REPAYMENT"
                },
                {
                    "cursor": "c-2",
                    "brokerAccountId": "acc-1",
                    "id": "op-canceled",
                    "currency": "rub",
                    "payment": { "currency": "rub", "units": "10", "nano": 0 },
                    "state": "OPERATION_STATE_CANCELED",
                    "date": "2026-08-10T09:00:00Z",
                    "type": "OPERATION_TYPE_BOND_REPAYMENT"
                }
            ]
        })
        .to_string();
        let rows = fetch_confirmed_with(
            FetchWindow {
                account,
                broker_account: "acc-1",
                from: on,
                to: on,
                max_pages: 5,
            },
            &dictionary,
            |_, _| None,
            |_| {
                let body = filtered_json.clone();
                async move { Ok(body) }
            },
        )
        .await
        .expect("filtered");
        assert!(rows.is_empty());

        let dup_cursor_err = fetch_confirmed_with(
            FetchWindow {
                account,
                broker_account: "acc-1",
                from: on,
                to: on,
                max_pages: 5,
            },
            &dictionary,
            |_, _| None,
            |_| async move {
                Ok(serde_json::json!({
                    "hasNext": true,
                    "nextCursor": "same-cursor",
                    "items": []
                })
                .to_string())
            },
        )
        .await;
        assert_eq!(dup_cursor_err, Err(RepairError::Fetch));

        // run() range / no-owner / unbound-candidate error and empty paths
        let env = |name: &str| match name {
            "IAAM_DATABASE" => Some(db_path.as_os_str().to_owned()),
            _ => None,
        };
        let bad_range = Wrapper::parse_from([
            "repair-redemptions",
            "--database",
            db_path.to_str().expect("utf8"),
            "--from",
            "2026-09-02",
            "--to",
            "2026-09-01",
        ]);
        assert_eq!(run(bad_range.args, &env).await, Err(RepairError::Range));

        let no_owner = Wrapper::parse_from([
            "repair-redemptions",
            "--database",
            db_path.to_str().expect("utf8"),
        ]);
        assert_eq!(run(no_owner.args, &env).await, Err(RepairError::Access));

        // Seed owner + undated redemption without T-Invest binding -> dry-run succeeds with 1 unmatched candidate.
        store
            .insert_token(
                &TokenRecord {
                    id: Uuid::new_v4(),
                    owner,
                    label: "owner".to_owned(),
                    scope: TokenScope::Owner,
                    revoked: false,
                },
                "hash",
            )
            .expect("seed owner");
        let custody = iaam_core::ids::CustodyId::new_random();
        store
            .upsert_account(&iaam_store::reference::AccountRecord {
                id: account,
                owner,
                title: "Main".to_owned(),
                institution: None,
            })
            .expect("account");
        store
            .upsert_custody_place(&iaam_store::reference::CustodyRecord {
                id: custody,
                owner,
                title: "Main".to_owned(),
                institution: None,
                origin: iaam_core::custody::CustodyOrigin::Declared,
            })
            .expect("custody");
        let comp = Money::new(
            iaam_core::money::PostedMinor::new(100_000),
            CurrencyCode::Rub,
        );
        let candidate_event = iaam_core::event::Event {
            id: iaam_core::ids::EventId::new_random(),
            owner,
            account,
            kind: EventKind::CorporateAction {
                action: CorporateAction::PartialRedemption {
                    instrument: i_figi_handle,
                    custody: Some(custody),
                    quantity: iaam_core::money::Quantity(iaam_core::numeric::decimal::Dec::new(
                        10.into(),
                    )),
                    principal_returned_per_unit: iaam_core::money::PerUnitAmount::new(
                        iaam_core::numeric::decimal::Dec::new(100.into()),
                        CurrencyCode::Rub,
                    ),
                    compensation: comp,
                    effective_date: on,
                    record_date: None,
                    grounds: None,
                    basis_allocation: iaam_core::event::allocation::BasisAllocation::default(),
                },
            },
            dates: iaam_core::dates::EventDates {
                settled: Some(iaam_core::dates::SettledDate(on)),
                ..iaam_core::dates::EventDates::empty()
            },
            order: iaam_core::dates::EffectiveOrder::new(on, 1),
            legs: vec![iaam_core::event::leg::Leg::principal(
                account,
                i_figi_handle,
                comp,
            )],
            provenance: iaam_core::event::provenance::Provenance::new(
                source,
                iaam_core::event::provenance::RawHash::parse(&"b".repeat(64)).expect("hash"),
                iaam_core::event::provenance::ParserVersion("tinkoff-api/7".to_owned()),
            )
            .with_source_operation_id("op-unbound"),
            relation: iaam_core::event::Relation::None,
            confidence: iaam_core::event::Confidence::Known,
            idempotency_key: Some("tinkoff/op-unbound".to_owned()),
        };
        let mut rw_store = SqliteStore::open(&db_path).expect("rw");
        rw_store
            .append_event(
                &candidate_event,
                iaam_core::reconciliation::evidence::IdentityScope::Account,
            )
            .expect("seed event");
        drop(rw_store);
        drop(store);

        let unbound_dry = Wrapper::parse_from([
            "repair-redemptions",
            "--database",
            db_path.to_str().expect("utf8"),
        ]);
        let report = run(unbound_dry.args, &env).await.expect("unbound dry-run");
        assert_eq!(report.candidates, 1);
        assert_eq!(report.skipped.unmatched, 1);

        let key = iaam_broker::credentials::Key::from_bytes([7u8; 32]);
        let cred_store = SqliteStore::open_read_only(&db_path).expect("ro");
        assert!(matches!(
            credentials(&cred_store, owner, &key),
            Err(RepairError::Access)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
