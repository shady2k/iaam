//! One-shot CLI command for repairing historical redemption `cash_posted` dates.
//!
//! Dry-run by default: prints only anonymized counters (candidates, skips by
//! reason, order conflicts) without writing to the database. Pass `--apply` to
//! execute the repair `Replacement` batch inside a single `Store::transact`.
//!
//! All T-Invest network reads happen strictly *before* `Store::transact` is
//! opened. `diagnose-tinvest`, HTTP API, schema, and the broker sync path
//! (`PRA-001`) are untouched.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use iaam_app::adapters::sqlite::SqliteAdapter;
use iaam_app::scenarios::redemption_repair::{
    ConfirmedRedemption, RedemptionRepairReport, run_redemption_repair,
};
use iaam_broker::credentials::{BrokerToken, SealedToken, open};
use iaam_broker::environment::Environment;
use iaam_broker::tinkoff::parse::{ChannelOrderState, parse_operations};
use iaam_broker::tinkoff::{GetOperationsByCursorRequest, TinkoffClient};
use iaam_core::event::corporate_action::CorporateAction;
use iaam_core::event::correction::resolve_with_supersession;
use iaam_core::event::kind::EventKind;
use iaam_core::ids::{AccountId, OwnerId};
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
#[derive(Debug, thiserror::Error)]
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

async fn fetch_confirmed_for_account(
    client: &TinkoffClient,
    account: AccountId,
    broker_account: &str,
    from: Date,
    to: Date,
    allowance: &RequestAllowance,
) -> Result<Vec<ConfirmedRedemption>, RepairError> {
    let start = from.saturating_sub(Duration::days(1));
    let end = to.saturating_add(Duration::days(1));
    let from_ts = format!("{start}T00:00:00Z");
    let to_ts = format!("{end}T23:59:59.999999999Z");

    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    let mut confirmed = Vec::new();

    for _ in 0..MAX_PAGES_PER_ACCOUNT {
        let mut request = GetOperationsByCursorRequest::new(broker_account.to_owned());
        request.from = Some(from_ts.clone());
        request.to = Some(to_ts.clone());
        request.limit = Some(OPERATIONS_PAGE_LIMIT);
        request.state = Some("OPERATION_STATE_EXECUTED".to_owned());
        request.without_commissions = true;
        request.without_trades = true;
        request.without_overnights = true;
        request.cursor = cursor.clone();

        let body = client
            .get_operations_by_cursor(&request, None, allowance)
            .await
            .map_err(|_| RepairError::Fetch)?;
        let page = parse_operations(&body).map_err(|_| RepairError::Fetch)?;

        for op in page.operations {
            if op.broker_account_id != broker_account {
                continue;
            }
            if op.rejection.is_some() || op.state != ChannelOrderState::Executed {
                continue;
            }
            if let Some(date) = op.date {
                confirmed.push(ConfirmedRedemption {
                    account,
                    source_operation_id: op.operation_id,
                    cash_posted: date,
                });
            }
        }

        if !page.has_next {
            break;
        }
        let Some(next) = page.next_cursor.filter(|c| !c.is_empty()) else {
            break;
        };
        if !seen_cursors.insert(next.clone()) {
            return Err(RepairError::Fetch);
        }
        cursor = Some(next);
    }

    Ok(confirmed)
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

    // Step 2: Fetch T-Invest OperationItem.date strictly before Store::transact.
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
                let mut rows =
                    fetch_confirmed_for_account(&client, account, &broker_account, from, to, &allowance)
                        .await?;
                confirmed.append(&mut rows);
            }
        }
    }
    drop(read_store);

    // Step 3: Execute repair inside a single Store::transact.
    // Dry-run opens the store read-only so no write is possible even by accident.
    let store = if args.apply {
        SqliteStore::open(&db_path).map_err(|_| RepairError::Database)?
    } else {
        SqliteStore::open_read_only(&db_path).map_err(|_| RepairError::Database)?
    };
    let adapter = SqliteAdapter::new(store);
    run_redemption_repair(&adapter, owner, confirmed, args.apply)
        .await
        .map_err(|_| RepairError::Repair)
}
