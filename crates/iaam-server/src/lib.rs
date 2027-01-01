//! REST transport (§13).
//!
//! The API returns **fully prepared reports**, not raw data: the core calculates the figures,
//! and the transport serialises them. The agent must not perform its own arithmetic,
//! and the requirement is testable — any number in the agent's response that is absent
//! from the API responses is an error.

pub mod action_catalog;
pub mod api_catalog;
pub mod auth;
pub use action_catalog::{ActionCatalog, ActionCatalogError, ActionOperation};
pub use api_catalog::{ApiCatalog, ApiCatalogError};
pub mod dto;
pub mod error;
pub mod extract;
pub mod openapi;
pub mod rate_limit;
pub mod routes;
pub mod vocabulary;

use std::sync::Arc;

use axum::routing::get;
use axum::{Extension, Json, Router, middleware};
use iaam_app::AppServices;
use iaam_app::jobs::{MarketPlan, MarketScheduler};
use thiserror::Error;
use utoipa::Modify;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::openapi::{
    ApiDoc, FrequencyRefusal, add_queue_discriminators, hoist_optional_reference_descriptions,
};
use crate::rate_limit::RateLimiter;

/// Server state.
#[derive(Clone)]
pub struct ServerState {
    pub services: Arc<AppServices>,
    pub limiter: Arc<RateLimiter>,
    /// The market-series scheduler. No other task types reach it.
    pub market_scheduler: Arc<MarketScheduler>,
}

impl ServerState {
    #[must_use]
    pub fn new(services: Arc<AppServices>, limiter: Arc<RateLimiter>) -> Self {
        Self {
            market_scheduler: Arc::new(MarketScheduler::new(services.clone())),
            services,
            limiter,
        }
    }

    /// Install the deployment's daily market plan, before the server starts.
    ///
    /// The queue's targets are derived from this plan on every pass; a plan
    /// naming no series is the default and keeps the queue off.
    pub fn schedule_market_sync(&self, plan: MarketPlan) {
        self.market_scheduler.set_plan(plan);
    }
}

/// A failure while assembling the server and its action catalog.
#[derive(Debug, Error)]
pub enum BuildError {
    #[error(transparent)]
    ActionCatalog(#[from] ActionCatalogError),
    #[error(transparent)]
    ApiCatalog(#[from] ApiCatalogError),
}

/// Builds the axum application together with the generated specification.
///
/// The public endpoints are `/v1/health` and the specification; all other
/// endpoints require authentication from the first request (§14).
pub fn build(state: ServerState) -> Result<(Router, utoipa::openapi::OpenApi), BuildError> {
    let protected = OpenApiRouter::new()
        .routes(routes!(routes::list_actions))
        .routes(routes!(routes::list_accounts, routes::create_account))
        .routes(routes!(routes::create_accounts_batch))
        .routes(routes!(routes::replace_account_aliases_batch))
        .routes(routes!(routes::rename_accounts_batch))
        .routes(routes!(routes::replace_account_declarations_batch))
        .routes(routes!(
            routes::get_account_scope,
            routes::record_account_scope
        ))
        .routes(routes!(
            routes::get_account_retirement,
            routes::record_account_retirement
        ))
        .routes(routes!(
            routes::get_account_retraction,
            routes::record_account_retraction
        ))
        .routes(routes!(routes::record_account_name_disposition))
        .routes(routes!(routes::replace_account_aliases))
        .routes(routes!(routes::rename_account))
        .routes(routes!(routes::replace_account_declarations))
        .routes(routes!(
            routes::get_account_transfer_partners,
            routes::record_account_transfer_partners,
            routes::clear_account_transfer_partners
        ))
        .routes(routes!(routes::record_account_transfer_partners_batch))
        .routes(routes!(routes::list_instruments, routes::create_instrument))
        .routes(routes!(routes::get_instrument))
        .routes(routes!(routes::resolve_instrument))
        .routes(routes!(routes::list_broker_access))
        .routes(routes!(routes::revoke_broker_access))
        .routes(routes!(routes::list_tokens, routes::create_token))
        .routes(routes!(routes::revoke_token))
        .routes(routes!(
            routes::list_contours,
            routes::create_contour_version
        ))
        .routes(routes!(routes::get_contour))
        .routes(routes!(
            routes::declare_report_default_contour,
            routes::withdraw_report_default_contour
        ))
        .routes(routes!(routes::add_contour_version))
        .routes(routes!(routes::list_closed_periods))
        .routes(routes!(
            routes::get_period_close_status,
            routes::close_period
        ))
        .routes(routes!(routes::list_no_activity_confirmations))
        .routes(routes!(
            routes::record_no_activity_confirmation,
            routes::revoke_no_activity_confirmation
        ))
        .routes(routes!(routes::ingest_operations))
        .routes(routes!(
            routes::open_import_session,
            routes::list_import_sessions
        ))
        .routes(routes!(routes::get_import_session))
        .routes(routes!(routes::add_import_rows))
        .routes(routes!(routes::read_import_document))
        .routes(routes!(routes::list_source_profiles))
        .routes(routes!(
            routes::answer_import_question,
            routes::withdraw_import_answer
        ))
        .routes(routes!(routes::answer_import_questions))
        .routes(routes!(routes::state_import_control_figures))
        .routes(routes!(routes::preview_import_answer))
        .routes(routes!(routes::assess_import_session))
        .routes(routes!(routes::commit_import_session))
        .routes(routes!(routes::abandon_import_session))
        .routes(routes!(
            routes::list_transfer_pairings,
            routes::confirm_transfer_pairing
        ))
        .routes(routes!(routes::ingest_journal_events))
        .routes(routes!(routes::ingest_csv))
        .routes(routes!(routes::list_journal_events))
        .routes(routes!(routes::aggregate_journal_route))
        .routes(routes!(routes::list_journal_source_categories_route))
        .routes(routes!(routes::list_decisions))
        .routes(routes!(routes::read_journal_event_history))
        .routes(routes!(routes::upload_document))
        .routes(routes!(routes::reparse_document))
        .routes(routes!(routes::submit_corrections))
        .routes(routes!(routes::correct_import))
        .routes(routes!(routes::reconciliation))
        .routes(routes!(routes::reconciliation_balance))
        .routes(routes!(
            routes::list_classification_rules,
            routes::create_classification_rule
        ))
        .routes(routes!(routes::delete_classification_rule))
        .routes(routes!(routes::classification_rules_plan))
        .routes(routes!(routes::create_classification_rules_batch_route))
        .routes(routes!(
            routes::list_category_groups,
            routes::create_category_group_route
        ))
        .routes(routes!(
            routes::list_category_reference,
            routes::create_category_route
        ))
        .routes(routes!(routes::delete_category))
        .routes(routes!(
            routes::get_event_category_split_route,
            routes::put_event_category_split_route,
            routes::delete_event_category_split_route
        ))
        .routes(routes!(routes::list_category_rules_route))
        .routes(routes!(routes::create_category_rule_route))
        .routes(routes!(routes::preview_category_rule_route))
        .routes(routes!(routes::create_category_rules_batch_route))
        .routes(routes!(routes::preview_category_rules_batch_route))
        .routes(routes!(routes::sync_broker))
        .routes(routes!(routes::list_broker_accounts))
        .routes(routes!(
            routes::get_broker_account_binding,
            routes::record_broker_account_binding
        ))
        .routes(routes!(routes::broker_portfolio_snapshot))
        .routes(routes!(routes::blocked_instrument_snapshot))
        .routes(routes!(routes::sync_market))
        .routes(routes!(routes::sync_portfolio_market))
        .routes(routes!(routes::list_market_key_rate))
        .routes(routes!(routes::list_market_fx))
        .routes(routes!(routes::list_market_prices))
        .routes(routes!(
            routes::returns_report,
            routes::returns_report_with_rates
        ))
        .routes(routes!(routes::flow_report))
        .routes(routes!(routes::contributions_report))
        .routes(routes!(routes::balances_report))
        .routes(routes!(routes::balances_report_series))
        .routes(routes!(routes::asset_snapshot_report))
        .routes(routes!(routes::asset_snapshot_report_series))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::authenticate,
        ));

    let (router, mut api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(routes::api_catalog))
        .routes(routes!(routes::health))
        .merge(protected)
        .split_for_parts();
    // Applied here rather than declared in `modifiers(...)` beside the security
    // scheme: the derive runs its modifiers over the document it generates from
    // types, and that document has no paths in it. Every path arrives when the
    // routers merge, on the lines above, so a modifier that walks operations
    // has to run after this point or walk nothing.
    FrequencyRefusal.modify(&mut api);
    hoist_optional_reference_descriptions(&mut api);
    add_queue_discriminators(&mut api);
    let catalog = ActionCatalog::from_openapi(&api)?;
    // The discovery document is resolved against the same completed document,
    // so an entry point advertising a route that no longer exists refuses the
    // build instead of reaching a client that has nothing else to go on.
    let discovery = ApiCatalog::from_openapi(&api)?;

    let spec = api.clone();
    let router = router
        .layer(Extension(Arc::new(catalog)))
        .layer(Extension(Arc::new(discovery)))
        // Mounted from the constant the catalog links, because the generated
        // document does not describe itself and so cannot be the shared source
        // of this one address.
        .route(
            api_catalog::OPENAPI_PATH,
            get(move || {
                let spec = spec.clone();
                async move { Json(spec) }
            }),
        )
        .with_state(state);
    Ok((router, api))
}
