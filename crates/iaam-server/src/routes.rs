//! Routes.
//!
//! The handler does three things: parses the DTO, calls the use case, and serialises
//! the result. There are no arithmetic operations on money here —
//! this is enforced by the architecture guard (§3.1, §13).

use crate::dto::{BrokerAccountDto, BrokerAccountsDto};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use iaam_app::AppServices;
use iaam_app::actions::{
    AccountCandidate, AccountScope, Action, ActionCategory, ActionState, ActionSubject,
    ActionTarget, InputAlternative, MissingInput, OperationKey, OwnerPrompt, Proposal, RequestPlan,
    account_scope,
};
use iaam_app::ingest::csv_source::{Directory, ParsedRow, parse};
use iaam_app::ingest::observation::Intake;
use iaam_app::ingest::{Rejection, SubmittedJournalEvent, SubmittedOperation, Verdict};
use iaam_app::ports::{
    AccountAliasView, AccountCreated, AccountDeclarations, AccountDetailView, AccountIdentityView,
    AccountScopeExclusionView, AccountTransferStatementView, AccountView, ContourView,
    DecisionQuery, Declared, DeclinedAccountNameView, Principal, Scope, required_scope,
};
use iaam_app::scenarios::accounts::{
    BatchAccountInput, BatchAccountOutcome, CreatedAccountOutcome, IdempotencyRequest,
    IdempotentResponse, create_account as create_account_scenario,
    create_accounts_batch as create_accounts_batch_scenario,
};
use iaam_app::scenarios::categories::{
    CategoryRuleInput, create_category, create_category_rule, create_group,
    delete_event_category_split, get_event_category_split, list_categories, list_category_rules,
    list_groups, preview_category_rule, preview_category_rules, put_event_category_split,
    retire_category,
};
use iaam_app::scenarios::classification::{
    RuleBatchRow, create_rule, create_rules_batch, list_rules, recompute_history, retire_rule,
};
use iaam_app::scenarios::correction::{
    ImportCorrectionOutcome, ImportCorrectionRequest, ImportCorrectionTarget, correct_events,
};
use iaam_app::scenarios::documents::{reparse_report, upload_report};
use iaam_app::scenarios::import_session::{IntakeOutcome, SessionContents, submit_intake};
use iaam_app::scenarios::ingest::RowOrigin;
use iaam_app::scenarios::ingest::{SubmissionRoute, submit_journal_events, submit_operations};
use iaam_app::scenarios::journal::{
    DeclaredSource, JournalAggregateGroupBy, JournalAggregateQuery, JournalReadQuery,
    aggregate_journal, list_journal_source_categories, read_journal_with_services,
    read_operation_history,
};
use iaam_app::scenarios::market_batch::{
    MarketTarget, PortfolioMarketSyncRequest, sync_portfolio_market as run_portfolio_market_sync,
};
use iaam_app::scenarios::market_reference::{
    MarketFxQuery, MarketKeyRateQuery, MarketPricesQuery, list_market_fx as read_market_fx,
    list_market_key_rate as read_market_key_rate, list_market_prices as read_market_prices,
};
use iaam_app::scenarios::reconciliation::{OwnerBalance, record_owner_balance, report, statuses};
use iaam_app::scenarios::reports::{
    ContributionQuery, HeldScope, MoneyFlowQuery, ReturnsQuery, account_balances, asset_snapshot,
    contributions, money_flow, returns,
};
use iaam_app::storage::BrokerCode;
use iaam_app::sync::{
    MarketSource, MarketSyncRequest as AppMarketSyncRequest, sync_broker as run_sync_broker,
    sync_market_with_services as run_market_sync,
};
use iaam_core::category::{
    CategoryInterval, CategoryMatcher, CategoryRuleProposal, DescriptionMatchMode,
};
use iaam_core::contour::{ContourDefinition, ContourId, ContourVersion};
use iaam_core::event::kind::EventKind;
use iaam_core::event::provenance::ParserVersion;
use iaam_core::ids::{
    AccountId, CategoryId, CategoryRuleId, ClassificationRuleId, EventId, ImportId,
    ImportQuestionId, ImportSessionId, InstrumentId, PrincipalId, SourceId,
};
use iaam_core::instrument::{CurrencyRoles, InstrumentKind};
use iaam_core::money::{CurrencyCode, PostedMinor, Quantity};
use iaam_core::numeric::decimal::Dec;
use iaam_core::projection::PROJECTION_VERSION;
use iaam_core::reconciliation::ReconciliationStatus;
use iaam_core::reconciliation::claim::AssertionPeriod;
use iaam_core::rules::LotRuleVersion;
use iaam_core::valuation::{FxSource, FxTable};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use time::{Date, OffsetDateTime};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::ServerState;
use crate::action_catalog::ActionCatalog;
use crate::api_catalog::ApiCatalog;
use crate::dto::{
    AccountAliasDto, AccountBatchResultDto, AccountCandidateDto, AccountCashClassStatementDto,
    AccountDeclarationsDto, AccountDto, AccountIdentityNotDoneDto, AccountIdentityRepointedDto,
    AccountIdentityStatedDto, AccountIdentityStatementDto, AccountNameDispositionDto,
    AccountNegativeBalanceExpectationStatementDto, AccountScopeDispositionDto, AccountScopeDto,
    AccountTransferPartnersBatchDto, AccountTransferPartnersDto, ActionDto, ActionSubjectDto,
    ActionTargetDto, AddContourVersionRequest, AssetSnapshotDto, AssetSnapshotSeriesDto,
    AssetSnapshotSeriesEntryDto, BalancesReportDto, BalancesReportSeriesDto,
    BalancesReportSeriesEntryDto, BlockedInstrumentDto, BrokerAccessDto, BrokerAccountBindingDto,
    BrokerAccountBindingRequest, BrokerSnapshotDto, BrokerSyncRequest, CashAssetClassDto,
    CategoryDto, CategoryGroupDto, CategoryGroupRequest, CategoryMatcherDto, CategoryRequest,
    CategoryRuleBatchRequest, CategoryRuleDto, CategoryRuleImpactDto, CategoryRuleRequest,
    ClassificationRuleBatchRequest, ClassificationRuleChangeDto, ClassificationRuleDto,
    ClassificationRuleRequest, ContourDto, ContourVersionDto, ContributionsReportDto,
    CorrectImportRequest, CorrectionVerdictDto, CreateAccountRequest, CreateAccountsBatchRequest,
    CreateContourVersionRequest, CreateInstrumentRequest, CreateTokenRequest, CurrencyDto,
    DecisionDto, DeclaredAccountDto, DeclaredSourceDto, DocumentDto, DocumentParams, FxRateDto,
    HealthDto, ImportCorrectionDto, InputAlternativeDto, InstrumentDto, InstrumentListDto,
    IssuedTokenDto, JournalAggregateDto, JournalEventReadDto, JournalPageDto, MarketFxDto,
    MarketFxSeriesDto, MarketKeyRateDto, MarketKeyRateSeriesDto, MarketPriceDto,
    MarketPriceSeriesDto, MarketSourceDto, MarketSyncRequest, MissingInputDto, MoneyFlowReportDto,
    NegativeBalanceExpectationDto, OperationHistoryDto, OwnerBalanceRequest, OwnerQuestionDto,
    PrintedAccountNameDto, ProposedAnswerDto, QuotationBasisDto, QuotationBasisStatusDto,
    RecomputePlanDto, ReconciliationParams, ReconciliationResponseDto, ReconciliationStatusDto,
    RecordAccountNameDispositionRequest, RecordAccountScopeRequest,
    RecordAccountTransferPartnersBatchRequest, RecordAccountTransferPartnersRequest,
    RenameAccountRequest, RenameAccountsBatchRequest, ReplaceAccountAliasesBatchRequest,
    ReplaceAccountAliasesRequest, ReplaceAccountDeclarationsBatchRequest,
    ReplaceAccountDeclarationsRequest, RequestPlanDto, RequiredInputDto, ResolutionOptionDto,
    ResolveInstrumentRequest, ResolvedInstrumentDto, ReturnsAnswerDto, SubmitCorrectionsRequest,
    SubmitJournalEventsRequest, SubmitOperationsRequest, SyncOutcomeDto, TokenDto, TokenScopeDto,
    VerdictDto,
};
use crate::dto::{
    AddImportRowsRequest, AnswerAlternativeDto, AnswerImportQuestionRequest,
    AnswerImportQuestionsBatchRequest, CommitImportSessionRequest, ConfirmTransferPairingRequest,
    ConfirmedPairingDto, ControlSectionDto, CrossSourceMatchingDto, ImportAnswerVerdictDto,
    ImportCommitDto, ImportPlanDto, ImportQuestionDto, ImportRowDto, ImportSessionContentsDto,
    ImportSessionDto, ImportSessionSummaryDto, OpenImportSessionRequest, RecordedEventDto,
    StateImportControlFiguresRequest,
};
// What one answer's standing decision would settle before it stands
// (`iaam-uibl`), in a block of its own for the reason the block above gives.
use crate::dto::{AnswerRuleForecastDto, PreviewAnswerRequest};
// Types added by wave K, in a block of their own for the reason the block above
// states: this file is edited by several changes at once, and merging one name
// into a wrapped list reflows lines nothing else touched.
use crate::dto::OwnerBalanceOutcomeDto;
// Analytical category splits (ALX-5815), in a block of their own.
use crate::dto::{EventCategorySplitRequestDto, EventCategorySplitResponseDto};
// Types added by wave O, in a block of their own for the same reason.
use crate::dto::{AccountRetirementDto, AccountRetirementStateDto, RecordAccountRetirementRequest};
// The third axis (iaam-o0oj), in a block of its own for the same reason.
use crate::dto::{AccountRetractionDto, RecordAccountRetractionRequest};
// Types added by wave T, in a block of their own for the same reason.
use crate::dto::{
    SourceDocumentDto, SourceDocumentParams, SourceProfileCatalogueDto,
    source_profile_catalogue_dto,
};
// Types added by wave AB, in a block of their own for the same reason.
use crate::dto::{ActionsResponseDto, ReportStandingDto};
// The reporting default (iaam-14is), in a block of its own for the same
// reason.
use crate::dto::{ContourListDto, DeclareReportDefaultContourRequest};
// Month-end period close (ALX-5813).
use crate::dto::{
    ClosePeriodRequest, ClosedPeriodDto, NoActivityConfirmationDto, PeriodCloseStatusDto,
    RecordNoActivityRequest,
};
use crate::error::{ApiError, ApiFailure};
use crate::extract::{ApiBytes, ApiJson, ApiJsonOrDefault, ApiPath, ApiQuery};
use crate::vocabulary::ProvidedByDto;
use iaam_app::scenarios::documents::UploadedDocument;
use iaam_app::scenarios::import_session::{AccountDirectory, AnswerableQuestion, SessionRevision};
use iaam_app::scenarios::retirement::{
    AccountRetirementOutcome, account_retirement,
    record_account_retirement as record_account_retirement_statement, withdraw_account_retirement,
};
use iaam_app::scenarios::retraction::{
    AccountRetractionOutcome, account_retraction,
    record_account_retraction as record_account_retraction_statement, withdraw_account_retraction,
};
use iaam_core::batch::ControlSection;

pub const CREATE_ACCOUNT_OPERATION_ID: &str = "create_account";
pub const CREATE_CONTOUR_VERSION_OPERATION_ID: &str = "create_contour_version";
pub const ADD_CONTOUR_VERSION_OPERATION_ID: &str = "add_contour_version";
/// Which contour the owner's reports are about (`iaam-14is`).
///
/// Deliberately not an [`OperationKey`]. The queue speaks in work the owner
/// owes, and this is guidance a caller reads rather than work: an item that
/// could not close without forcing a declaration the owner may not want is the
/// failure `iaam_app::actions` is written against. The act is reversible all the
/// same — withdrawn by the route beside this one — so it is gated by the same
/// scope predicate an agent-floor key publishes, through [`require_submit`], and
/// declared in [`WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY`] with that reason.
pub const DECLARE_REPORT_DEFAULT_CONTOUR_OPERATION_ID: &str = "declare_report_default_contour";
/// Withdraw that declaration, leaving nothing declared.
pub const WITHDRAW_REPORT_DEFAULT_CONTOUR_OPERATION_ID: &str = "withdraw_report_default_contour";
pub const RECORD_ACCOUNT_SCOPE_OPERATION_ID: &str = "record_account_scope";
pub const RECORD_BROKER_ACCOUNT_BINDING_OPERATION_ID: &str = "record_broker_account_binding";
/// The second axis. Named apart from the scope operation because the two decide
/// different things about one account, and the report that motivated both needs
/// a closed product to stay *inside* the perimeter.
pub const RECORD_ACCOUNT_RETIREMENT_OPERATION_ID: &str = "record_account_retirement";
/// The third axis (`iaam-o0oj`): not a product that existed and ended, and not
/// a product the owner's reports leave out — a row that should never have
/// existed at all. Named apart from every route above for the same reason
/// [`RECORD_ACCOUNT_RETIREMENT_OPERATION_ID`] is: it decides a different
/// question about one account, with a different consequence — it removes the
/// account from a report's population outright, rather than annotating it
/// there.
pub const RECORD_ACCOUNT_RETRACTION_OPERATION_ID: &str = "record_account_retraction";
/// What a name a document printed turned out to be, where it is not an account
/// of the owner's at all (`iaam-mk1n`). Named apart from every account route
/// above because there is no account: the subject is a string a statement
/// printed, and the whole point of the call is that no account will answer to
/// it.
pub const RECORD_ACCOUNT_NAME_DISPOSITION_OPERATION_ID: &str = "record_account_name_disposition";
pub const REPLACE_ACCOUNT_ALIASES_OPERATION_ID: &str = "replace_account_aliases";
pub const RENAME_ACCOUNT_OPERATION_ID: &str = "rename_account";
pub const REPLACE_ACCOUNT_DECLARATIONS_OPERATION_ID: &str = "replace_account_declarations";
/// Batch forms are transport conveniences, not additional queue decisions:
/// each row keeps the single-account operation's authority and outcome.
pub const CREATE_ACCOUNTS_BATCH_OPERATION_ID: &str = "create_accounts_batch";
pub const REPLACE_ACCOUNT_ALIASES_BATCH_OPERATION_ID: &str = "replace_account_aliases_batch";
pub const RENAME_ACCOUNTS_BATCH_OPERATION_ID: &str = "rename_accounts_batch";
pub const REPLACE_ACCOUNT_DECLARATIONS_BATCH_OPERATION_ID: &str =
    "replace_account_declarations_batch";
pub const RECORD_ACCOUNT_TRANSFER_PARTNERS_OPERATION_ID: &str = "record_account_transfer_partners";
/// The batch form. Deliberately absent from [`OperationKey`]: the action queue
/// names the per-account operation, one item per account, and this is the
/// transport a caller holding several of those items may use instead.
pub const RECORD_ACCOUNT_TRANSFER_PARTNERS_BATCH_OPERATION_ID: &str =
    "record_account_transfer_partners_batch";
pub const RECORD_OWNER_BALANCE_OPERATION_ID: &str = "record_owner_balance";
pub const CREATE_CATEGORY_GROUP_OPERATION_ID: &str = "create_category_group";
pub const CREATE_CATEGORY_OPERATION_ID: &str = "create_category";
pub const CREATE_CATEGORY_RULE_OPERATION_ID: &str = "create_category_rule";
pub const ANSWER_IMPORT_QUESTIONS_BATCH_OPERATION_ID: &str = "answer_import_questions_batch";
pub const CREATE_CATEGORY_RULE_BATCH_OPERATION_ID: &str = "create_category_rule_batch";
/// The batch form. Deliberately absent from [`OperationKey`], for the same
/// reason `create_category_rule_batch` beside it is: a bulk write of standing
/// decisions is a caller convenience and no queue item can know the particular
/// set of rules to write, so each row is graded under
/// `OperationKey::CreateClassificationRule` instead.
pub const CREATE_CLASSIFICATION_RULE_BATCH_OPERATION_ID: &str = "create_classification_rule_batch";

/// The computed actions currently blocking or advancing owner setup, and which
/// of the four reports they stand between the owner and.
///
/// The second half is folded from the first and is published only here. Three
/// other responses carry these same items bound to what was asked of them — one
/// account and a range, one synchronisation's own verdicts, one report's own
/// diagnostics — and "nothing stands in the way of this report" read off a slice
/// of the queue would be a reassurance nothing in that slice could support.
/// The queue takes no query parameters, and says so rather than ignoring them.
///
/// An empty type rather than no extractor at all: a route with no parameter type
/// accepts every key silently, and a caller that believed it had filtered the
/// queue proceeded on a list it had not filtered (`iaam-0vvm`). Naming the empty
/// set is what makes an unknown key a refusal.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionsParams {}

#[utoipa::path(
    get,
    path = "/v1/actions",
    responses((
        status = 200,
        description = "Computed owner actions, and where each report stands",
        body = ActionsResponseDto
    )),
    security(("bearer" = []))
)]
pub async fn list_actions(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiQuery(_params): ApiQuery<ActionsParams>,
) -> Result<Json<ActionsResponseDto>, ApiFailure> {
    // The caller's authority, asked once of the principal this route already
    // holds and handed down (`iaam-sh6m`). The queue says what an answer to a
    // held classification question will keep, and that differs between the owner
    // and an agent relaying his answers; the predicate is the scenario's, so the
    // route names it rather than reading `scope` itself.
    let actions = iaam_app::actions::frontier(
        principal.owner,
        iaam_app::scenarios::import_session::may_generalise(&principal),
        state.services.store.as_ref(),
        state.services.rules.as_ref(),
    )
    .await?;
    // Folded from the items that are about to be published and not from a
    // second reading, so the two halves of one response cannot describe two
    // states of this instance.
    let reports = iaam_app::actions::report_standings(&actions)
        .iter()
        .map(|standing| ReportStandingDto::from_domain(standing, &catalog))
        .collect();
    Ok(Json(ActionsResponseDto {
        items: actions
            .iter()
            .map(|action| action_dto(action, &catalog))
            .collect(),
        reports,
    }))
}

fn action_dto(action: &Action, catalog: &ActionCatalog) -> ActionDto {
    let target = match action.target() {
        ActionTarget::Operation { operation, request } => {
            let resolved = resolution_option_dto(*operation, request, catalog);
            ActionTargetDto::Operation {
                operation_id: resolved.operation_id,
                method: resolved.method,
                path: resolved.path,
                request_schema: resolved.request_schema,
                required_scope: resolved.required_scope,
                request: resolved.request,
            }
        }
        // Every option is resolved through the same catalogue as a sole target,
        // so an alternative way out is addressed exactly as well as the first.
        ActionTarget::Options(options) => ActionTargetDto::Options {
            options: options
                .iter()
                .map(|option| resolution_option_dto(option.operation, &option.request, catalog))
                .collect(),
        },
        ActionTarget::None => ActionTargetDto::None,
    };
    ActionDto {
        id: action.id().to_owned(),
        kind: action.kind().id().to_owned(),
        category: match action.category() {
            ActionCategory::Blocking => "blocking",
            ActionCategory::RequiredForGoal(_) => "required_for_goal",
            ActionCategory::Recommended => "recommended",
            ActionCategory::Informational => "informational",
        }
        .to_owned(),
        // Empty for every category but the required one, which is where
        // `ActionCategory::goals` puts the emptiness rather than this mapping
        // repeating the case analysis one line below the one above.
        goals: action
            .category()
            .goals()
            .iter()
            .map(|goal| goal.code().to_owned())
            .collect(),
        // `settled` is the fourth word, and it is the one a caller must not read
        // as a quieter «needs_owner_input»: nothing is wanted of anybody, and
        // the only call published is the withdrawal of the owner's own decision
        // (`iaam-c143`).
        state: match action.state() {
            ActionState::Ready => "ready",
            ActionState::NeedsOwnerInput => "needs_owner_input",
            ActionState::Blocked => "blocked",
            ActionState::Settled => "settled",
        }
        .to_owned(),
        reason: action.reason().to_owned(),
        required_scope: action.required_scope().map(|scope| scope.code().to_owned()),
        // Copied, not looked up: the pairing of an account with what the owner
        // calls it is made where the item is made, so the name here and the name
        // inside `reason` are one reading of the store rather than two.
        subject: action.subject().map(|subject| match subject {
            ActionSubject::Account(account) => ActionSubjectDto::Account {
                id: account.id.inner(),
                title: account.title.clone(),
                institution: account.institution.clone(),
            },
            ActionSubject::Event(event) => ActionSubjectDto::Event { id: event.inner() },
        }),
        target,
    }
}

/// One way to close an action, addressed against the completed contract.
///
/// Visible to the crate because a rejection publishes the same shape: a refusal
/// whose remedy is another call names it exactly as an action does, and a second
/// construction of the address would eventually offer a route the queue does not.
pub(crate) fn resolution_option_dto(
    operation: OperationKey,
    request: &RequestPlan,
    catalog: &ActionCatalog,
) -> ResolutionOptionDto {
    let resolved = catalog.operation(operation);
    ResolutionOptionDto {
        operation_id: resolved.operation_id.clone(),
        method: resolved.method.clone(),
        path: resolved.path.clone(),
        request_schema: resolved.request_schema.clone(),
        // The floor the route keeps, taken from the same statement the route
        // is gated by. One resolution among several may want a different one
        // from its neighbours, which is the whole of `iaam-woeh`.
        required_scope: resolved.required_scope.code().to_owned(),
        request: RequestPlanDto {
            preset: request.preset.clone(),
            missing: request.missing.iter().map(missing_input_dto).collect(),
        },
    }
}

/// One missing field, the alternatives it admits, and what each of them needs.
fn missing_input_dto(missing: &MissingInput) -> MissingInputDto {
    MissingInputDto {
        pointer: missing.pointer.clone(),
        provided_by: ProvidedByDto::from_domain(&missing.provided_by),
        // Rendered from the same value `pointer` was derived from, so the field
        // and the question cannot name two different things.
        prompt: missing.prompt.as_ref().map(owner_question_dto),
        candidates: missing.candidates.as_deref().map(account_candidate_dtos),
        alternatives: missing
            .alternatives
            .iter()
            .map(input_alternative_dto)
            .collect(),
        // Whether the route takes the request without this field, so a client
        // can offer him a way past a question no figure depends on instead of
        // stopping him at it (`iaam-4fsw`).
        optional: missing.optional,
        proposal: missing.proposal.as_ref().map(proposed_answer_dto),
    }
}

/// One answer the owner may give once for a set of items.
///
/// The question is rendered from the same value the set was built with, exactly
/// as a field's question is rendered from the value its pointer came from: an
/// item hands over a value and the items it reaches, and the words are the
/// domain's (`iaam-hdr7`).
fn proposed_answer_dto(proposal: &Proposal) -> ProposedAnswerDto {
    ProposedAnswerDto {
        value: proposal.value().to_owned(),
        question: OwnerQuestionDto::from_domain(&proposal.question()),
        covers: proposal.covers.clone(),
    }
}

/// The question put to the owner about one field, in the two parts he is owed.
///
/// Rendered from the same value the pointer was derived from, so the field and
/// the question cannot name two different things.
fn owner_question_dto(prompt: &OwnerPrompt) -> OwnerQuestionDto {
    OwnerQuestionDto::from_domain(&prompt.question())
}

/// One admissible value, and the fields choosing it then needs.
///
/// Lifted out of [`missing_input_dto`] because a rejection publishes the same
/// list without a missing input around it: the values a field admits are the
/// values it admits whether the caller has yet to supply one or supplied a wrong
/// one.
pub(crate) fn input_alternative_dto(alternative: &InputAlternative) -> InputAlternativeDto {
    InputAlternativeDto {
        value: alternative.value.clone(),
        requires: alternative
            .requires
            .iter()
            .map(|required| RequiredInputDto {
                pointer: required.pointer.clone(),
                provided_by: ProvidedByDto::from_domain(&required.provided_by),
                prompt: required.prompt.as_ref().map(owner_question_dto),
                candidates: required.candidates.as_deref().map(account_candidate_dtos),
            })
            .collect(),
        consequence: alternative.consequence.clone(),
    }
}

fn account_candidate_dtos(candidates: &[AccountCandidate]) -> Vec<AccountCandidateDto> {
    candidates
        .iter()
        .map(|candidate| AccountCandidateDto {
            id: candidate.id.inner(),
            title: candidate.title.clone(),
            institution: candidate.institution.clone(),
        })
        .collect()
}

/// Set filter for the global instrument catalogue.
///
/// `ids` is a comma-separated set of UUIDs. The response always carries both
/// the instruments found and the identifiers missing from the catalogue, so a
/// page of holdings can continue with the rows that resolved instead of
/// treating one unknown identifier as a failure of the whole request.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct InstrumentListParams {
    /// Comma-separated instrument identifiers. Omit it to list the catalogue.
    #[serde(default)]
    pub ids: Option<String>,
}
impl crate::extract::QueryRequirements for InstrumentListParams {
    const REQUIRED: &'static [&'static str] = &[];
}

/// List the global instrument catalogue, optionally by a set of identifiers.
#[utoipa::path(
    get,
    path = "/v1/instruments",
    params(InstrumentListParams),
    responses(
        (status = 200, description = "Requested reference catalogue instruments and identifiers not found", body = InstrumentListDto),
        (status = 422, description = "An instrument identifier could not be parsed", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_instruments(
    State(state): State<ServerState>,
    Extension(_principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<InstrumentListParams>,
) -> Result<Json<InstrumentListDto>, ApiFailure> {
    let requested = parse_instrument_ids(params.ids.as_deref())?;
    let instruments = state.services.directory.list_instruments().await?;
    let mut found = BTreeSet::new();
    let selected = instruments
        .into_iter()
        .filter(|instrument| {
            requested
                .as_ref()
                .is_none_or(|ids| ids.contains(&instrument.id.inner()))
        })
        .map(|instrument| {
            found.insert(instrument.id.inner());
            instrument_dto(instrument)
        })
        .collect();
    let missing = requested
        .map(|ids| ids.into_iter().filter(|id| !found.contains(id)).collect())
        .unwrap_or_default();
    Ok(Json(InstrumentListDto {
        instruments: selected,
        missing,
    }))
}

fn parse_instrument_ids(value: Option<&str>) -> Result<Option<BTreeSet<Uuid>>, ApiFailure> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.trim().is_empty() {
        return Err(unprocessable(
            "ids",
            "a comma-separated set of instrument UUIDs",
            value,
            "an empty identifier set is not a catalogue filter",
        ));
    }
    value
        .split(',')
        .map(|part| {
            Uuid::parse_str(part.trim()).map_err(|_| {
                unprocessable(
                    "ids",
                    "a comma-separated set of instrument UUIDs",
                    value,
                    "every requested instrument identifier must be a UUID",
                )
            })
        })
        .collect::<Result<BTreeSet<_>, _>>()
        .map(Some)
}

/// One instrument from the global reference catalogue.
#[utoipa::path(
    get,
    path = "/v1/instruments/{id}",
    params(("id" = Uuid, Path, description = "Instrument identifier")),
    responses(
        (status = 200, description = "Reference catalogue instrument", body = InstrumentDto),
        (status = 404, description = "Instrument unknown", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn get_instrument(
    State(state): State<ServerState>,
    Extension(_principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<InstrumentDto>, ApiFailure> {
    let instrument = state
        .services
        .directory
        .instrument(InstrumentId(id))
        .await?
        .ok_or_else(|| iaam_app::error::AppError::NotFound {
            what: "instrument",
            id: id.to_string(),
        })?;
    Ok(Json(instrument_dto(instrument)))
}

/// Resolve an external instrument code as at the document date.
#[utoipa::path(
    post,
    path = "/v1/instruments/resolve",
    request_body = ResolveInstrumentRequest,
    responses(
        (status = 200, description = "Instrument by code as at date", body = ResolvedInstrumentDto),
        (status = 404, description = "Code unknown", body = ApiError),
        (status = 422, description = "Code known, but not on this date, or namespace invalid", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn resolve_instrument(
    State(state): State<ServerState>,
    Extension(_principal): Extension<Principal>,
    ApiJson(request): ApiJson<ResolveInstrumentRequest>,
) -> Result<Json<ResolvedInstrumentDto>, ApiFailure> {
    let instrument = state
        .services
        .directory
        .resolve(
            request.namespace.to_domain().code(),
            &request.value,
            request.on,
        )
        .await?;
    Ok(Json(ResolvedInstrumentDto {
        instrument: instrument.inner().to_string(),
    }))
}

/// Add an instrument to the global reference catalogue.
///
/// Permission is checked before parsing the body: an agent token must receive 403
/// even for a body that is itself invalid (§7, §14).
#[utoipa::path(
    post,
    path = "/v1/instruments",
    request_body = CreateInstrumentRequest,
    responses(
        (status = 201, description = "Instrument recorded", body = InstrumentDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 422, description = "Invalid instrument data", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_instrument(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiBytes(body): ApiBytes,
) -> Result<(StatusCode, Json<InstrumentDto>), ApiFailure> {
    require_admin(&principal)?;
    let request: CreateInstrumentRequest = serde_json::from_slice(&body)
        .map_err(|error| invalid_field("body", "instrument JSON object", error.to_string()))?;
    let id = InstrumentId(request.id.unwrap_or_else(Uuid::new_v4));
    let kind = request
        .kind
        .as_deref()
        .map(|kind| {
            InstrumentKind::from_code(kind).ok_or_else(|| {
                invalid_field(
                    "kind",
                    "share, depositary_receipt, bond, etf, mutual_fund, currency, crypto, \
                     real_estate, private_share or loan",
                    kind.to_owned(),
                )
            })
        })
        .transpose()?;
    let currencies = CurrencyRoles {
        denomination: parse_currency("denomination_currency", &request.denomination_currency)?,
        settlement: parse_currency("settlement_currency", &request.settlement_currency)?,
        quote: parse_currency("quote_currency", &request.quote_currency)?,
    };
    let id = state
        .services
        .directory
        .record_instrument(iaam_app::ports::InstrumentUpsert {
            id,
            kind,
            symbol: request.symbol,
            title: request.title,
            currencies,
            lineage: None,
            metadata: request
                .metadata
                .map(|metadata| iaam_core::instrument::InstrumentMetadata {
                    mic: metadata.mic,
                    board: metadata.board,
                    lot: metadata.lot,
                    price_decimals: metadata.price_decimals,
                }),
        })
        .await?;
    let instrument = state
        .services
        .directory
        .instrument(id)
        .await?
        .ok_or_else(|| iaam_app::error::AppError::NotFound {
            what: "recorded instrument",
            id: id.inner().to_string(),
        })?;
    Ok((StatusCode::CREATED, Json(instrument_dto(instrument))))
}

/// Upload a report with per-row outcomes.
///
/// Use this when the source is a broker's XLSX/XLS report and the server's
/// reviewed report reader should record it as it reads. It is not the route for
/// an institution's own export; hand that document to
/// `POST /v1/import-sessions/{session}/document` instead.
#[utoipa::path(
    post,
    path = "/v1/documents",
    params(DocumentParams),
    request_body(content = String, description = "Binary XLSX/XLS workbook"),
    responses(
        (status = 200, description = "Outcome for each row; an identical retry returns the first answer", body = DocumentDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 409, description = "Document already recorded under another account or parser version, or directory changed while parsing", body = ApiError),
        (status = 422, description = "Document unrecognised or invalid", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn upload_document(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<DocumentParams>,
    ApiBytes(body): ApiBytes,
) -> Result<Json<DocumentDto>, ApiFailure> {
    let result = upload_report(
        &state.services,
        &principal,
        &body,
        params.account.map(AccountId),
    )
    .await?;
    Ok(Json(document_dto(result)))
}

/// Re-parse a source the system already keeps.
#[utoipa::path(
    post,
    path = "/v1/documents/{id}/reparse",
    params(
        ("id" = String, Path, description = "SHA-256 of the source document"),
        DocumentParams
    ),
    request_body(
        content = String,
        description = "Empty: the document stored under this hash is parsed again, so a \
                       caller holding only the hash needs nothing else. A binary XLSX/XLS \
                       workbook is still accepted, and its hash still checked, for a \
                       document uploaded before the system began storing sources — one \
                       recorded facts but kept no body. Sending it stores it, and the next \
                       reparse of that document needs no body."
    ),
    responses(
        (status = 200, description = "Outcome for each row from re-parsing with the current directory and parser; existing rows and control assertions are deduplicated so repeating it writes no duplicates", body = DocumentDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 409, description = "Directory changed while parsing, or a row/control assertion key conflicts with an existing event", body = ApiError),
        (status = 422, description = "Hash invalid, document invalid, or no stored document and no body", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn reparse_document(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(document_hash): ApiPath<String>,
    ApiQuery(params): ApiQuery<DocumentParams>,
    ApiBytes(body): ApiBytes,
) -> Result<Json<DocumentDto>, ApiFailure> {
    // An empty body means «parse what you kept», not «parse an empty workbook»:
    // the second is never a valid report, so nothing legitimate is lost by
    // reading the absence this way, and the founding constraint is served — the
    // caller names the document and holds none of it.
    let supplied = (!body.is_empty()).then(|| body.as_ref());
    let result = reparse_report(
        &state.services,
        &principal,
        &document_hash,
        supplied,
        params.account.map(AccountId),
    )
    .await?;
    Ok(Json(document_dto(result)))
}

/// Correct events the owner names: retract one, or supersede one with another.
///
/// A separate route rather than a relation field on the ingest DTOs, and this is
/// a security decision rather than a stylistic one. `Scope::may_submit` admits
/// an agent token, so an ingest row able to carry a relation would make every
/// ingest handler — operations, CSV, journal facts, broker synchronisation — a
/// surface on which an agent could retract the owner's history, guarded only by
/// a per-row check that any one of those inputs could forget to make. Here the
/// authority is a property of the route and is checked once, against the floor
/// `iaam_app::ports::required_scope` states for the operation, exactly as every
/// other route the queue can offer is.
///
/// Permission is checked before the body is parsed: an agent token receives 403
/// even for a body that is itself invalid (§7, §14).
#[utoipa::path(
    post,
    path = "/v1/corrections",
    request_body = SubmitCorrectionsRequest,
    responses(
        (status = 200, description = "Verdict for each correction, with the standing rule behind the row it corrected", body = Vec<CorrectionVerdictDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 409, description = "A correction key is held by an unrelated event", body = ApiError),
        (status = 422, description = "The correction would not resolve, or the acknowledgement is missing", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn submit_corrections(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiBytes(body): ApiBytes,
) -> Result<Json<Vec<CorrectionVerdictDto>>, ApiFailure> {
    require(&principal, OperationKey::SubmitCorrections)?;
    let request: SubmitCorrectionsRequest = serde_json::from_slice(&body)
        .map_err(|error| invalid_field("body", "correction JSON object", error.to_string()))?;

    // The batch is converted whole before anything is written: a correction is
    // one deliberate act, and half of one applied is worse than none.
    let directory = AccountDirectory::load(&state.services, principal.owner).await?;
    let mut corrections = Vec::with_capacity(request.corrections.len());
    for (index, correction) in request.corrections.iter().enumerate() {
        let domain = correction.to_domain(&directory).map_err(|rejection| {
            invalid_field(
                format!("corrections[{index}].{}", rejection.field),
                &rejection.expected,
                rejection.actual,
            )
        })?;
        corrections.push(domain);
    }

    let outcomes = correct_events(
        &state.services,
        &principal,
        request.acknowledge_retraction,
        &corrections,
    )
    .await?;
    Ok(Json(
        outcomes
            .iter()
            .enumerate()
            .map(|(index, outcome)| CorrectionVerdictDto::from_domain(index + 1, outcome))
            .collect(),
    ))
}

/// Retract one import, keyed on the declaration that was made for it.
///
/// The remedy for a month imported against the wrong account map: one request,
/// and one reversal fact per event that import left effective. Nothing is
/// deleted and nothing is mutated — the originals stay in the journal and stop
/// counting, which is what §4.8 means by a correction.
///
/// What it retracts, exactly: the rows of the account, channel **and label**
/// named in the request. Other imports through the same account and channel,
/// under other labels, are left in force. A request that names no label
/// retracts instead every row of that account and channel which named no
/// import — the rows recorded before an import could be named, and the only
/// way to reach them.
///
/// **Who may call it (`iaam-rond`).** The owner, for any import. An agent, for
/// an import it declared itself and has not yet built anything on — the exact
/// bound, and the reasoning for it, are on
/// `iaam_app::scenarios::correction::correct_import`. The route no longer
/// refuses the agent outright: committing an import is open to it and rewrites
/// every downstream report, so refusing it the retraction closed only the safer
/// of the two directions and left an agent that discovers its own mistake by
/// control total with nothing to do but wake the owner.
#[utoipa::path(
    post,
    path = "/v1/corrections/imports",
    params(
        ("Idempotency-Key" = Option<String>, Header, description = "Optional client-chosen key making retries safe: repeating the same key with the same body returns the first response without writing again; reusing it with a different body is refused with 409 idempotency_key_reused")
    ),
    description = "Retract one import: the rows submitted under the account, \
                   channel and label named here. Other imports through the same \
                   account and channel, under other labels, keep counting. A \
                   request without a label retracts every row of that account \
                   and channel that named no import. One reversal fact per \
                   retracted event; nothing is deleted and nothing is mutated. \
                   Set `dry_run` to return the affected facts, accounts, dates \
                   and before/after cash figures without writing. The owner may \
                   retract any import. An agent may retract only one it declared \
                   itself, under the label it submitted under, and only while \
                   every row of it is still effective and no control assertion \
                   outside the target covers a row's effective date on an account \
                   that row moves unless recorded strictly before that row; \
                   anything else is refused and the refusal says \
                   which of those it was.",
    request_body = CorrectImportRequest,
    responses(
        (status = 200, description = "What the correction retracted", body = ImportCorrectionDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 409, description = "A correction key is held by an unrelated event, or the Idempotency-Key was already used on this route with a different request body (code `idempotency_key_reused`)", body = ApiError),
        (status = 422, description = "Invalid source, invalid Idempotency-Key header, the acknowledgement is missing, or this import is not the caller's to retract", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn correct_import(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    ApiBytes(body): ApiBytes,
) -> Result<Response, ApiFailure> {
    // Only the floor is checked here. What an agent may retract depends on what
    // the journal says it declared, and the transport has no journal: the
    // scenario decides it against the same read the reversal is computed from.
    if !principal.scope.may_submit() {
        return Err(ApiFailure::forbidden(principal.scope.code()));
    }
    let request: CorrectImportRequest = serde_json::from_slice(&body).map_err(|error| {
        invalid_field("body", "import correction JSON object", error.to_string())
    })?;
    let idempotency = idempotency_request(&headers, &request)?;
    let response = iaam_app::scenarios::correction::correct_import(
        &state.services,
        &principal,
        ImportCorrectionRequest {
            acknowledge_retraction: request.acknowledge_retraction,
            dry_run: request.dry_run,
            target: ImportCorrectionTarget::Declared {
                account: request.source.account,
                channel: request.source.channel,
                label: request.source.label,
            },
        },
        idempotency,
        encode_import_correction,
    )
    .await?;
    let (status, body) = match response {
        IdempotentResponse::Executed(outcome) => encode_import_correction(&outcome)?,
        IdempotentResponse::Replayed { status, body } => (status, body),
    };
    let status = StatusCode::from_u16(status).map_err(|_| {
        ApiFailure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ApiError::simple("store_unavailable", "stored receipt status is invalid"),
        )
    })?;
    Ok(json_response(status, body))
}

fn encode_import_correction(
    outcome: &ImportCorrectionOutcome,
) -> Result<(u16, String), iaam_app::error::AppError> {
    let body = serde_json::to_string(&ImportCorrectionDto::from_domain(outcome.clone()))
        .map_err(|error| iaam_app::error::AppError::Store(error.to_string()))?;
    Ok((StatusCode::OK.as_u16(), body))
}

/// Reconciliation statuses with grounds and assertion outcomes.
#[utoipa::path(
    get,
    path = "/v1/reconciliation",
    params(ReconciliationParams),
    responses(
        (status = 200, description = "Reconciliation statuses and coverage gaps", body = ReconciliationResponseDto),
        (status = 422, description = "Invalid date range", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn reconciliation(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiQuery(params): ApiQuery<ReconciliationParams>,
) -> Result<Json<ReconciliationResponseDto>, ApiFailure> {
    let from = parse_query_date("from", &params.from)?;
    let to = parse_query_date("to", &params.to)?;
    let reconciliation = report(
        &state.services,
        &principal,
        AccountId(params.account),
        from,
        to,
    )
    .await?;
    Ok(Json(ReconciliationResponseDto {
        statuses: reconciliation
            .statuses
            .iter()
            .map(reconciliation_status_dto)
            .collect(),
        gaps: reconciliation
            .gaps
            .iter()
            .map(crate::dto::TaintDto::from_domain)
            .collect(),
        // The scenario computed these while the ledger was in hand; this handler
        // renders them through the one conversion `/v1/actions` also uses.
        actions: reconciliation
            .actions
            .iter()
            .map(|action| action_dto(action, &catalog))
            .collect(),
    }))
}

/// Record a balance declared by the owner.
#[utoipa::path(
    post,
    path = "/v1/reconciliation/balance",
    operation_id = RECORD_OWNER_BALANCE_OPERATION_ID,
    request_body = OwnerBalanceRequest,
    responses(
        (status = 200, description = "What the claim wrote, and the updated statuses", body = OwnerBalanceOutcomeDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 422, description = "Invalid balance", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn reconciliation_balance(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<OwnerBalanceRequest>,
) -> Result<Json<OwnerBalanceOutcomeDto>, ApiFailure> {
    require(&principal, OperationKey::RecordOwnerBalance)?;
    let period = AssertionPeriod::between(request.from, request.to).ok_or_else(|| {
        invalid_field(
            "period",
            "from no later than to",
            format!("{}..{}", request.from, request.to),
        )
    })?;
    // The point is no longer parsed here: `BalancePointDto` is the enumeration,
    // so a value outside it is refused by the body extractor with both codes
    // named, and this handler cannot be reached holding a third one.
    let at = request.at.to_domain();
    let cash = request
        .cash
        .map(|cash| {
            let amount = cash
                .amount
                .parse::<Decimal>()
                .map_err(|_| invalid_field("cash.amount", "decimal string", cash.amount.clone()))?;
            let amount = iaam_app::ingest::operation::to_minor_units(
                amount,
                cash.currency.to_domain(),
                "cash.amount",
            )
            .map_err(invalid_rejection)?;
            Ok::<_, ApiFailure>((cash.currency.to_domain(), PostedMinor::new(amount)))
        })
        .transpose()?;
    let mut positions = Vec::with_capacity(request.positions.len());
    for position in request.positions {
        let quantity = position.quantity.parse::<Decimal>().map_err(|_| {
            invalid_field(
                "positions.quantity",
                "decimal string",
                position.quantity.clone(),
            )
        })?;
        positions.push((
            iaam_core::ids::InstrumentId(position.instrument),
            Quantity(Dec::new(quantity)),
        ));
    }
    let raw_hash = request.source_hash.unwrap_or_else(|| "0".repeat(64));
    let raw_hash = iaam_core::event::provenance::RawHash::parse(&raw_hash)
        .ok_or_else(|| invalid_field("source_hash", "64 hex-characters", raw_hash))?;
    // The verdicts are the answer's own half. Discarding them is how a claim
    // that deduplicated against another one looked exactly like a claim that
    // was written: the statuses below are computed from the journal either way.
    let recorded = record_owner_balance(
        &state.services,
        &principal,
        OwnerBalance {
            account: AccountId(request.account),
            period,
            at,
            cash,
            positions,
            raw_hash,
        },
    )
    .await?;
    let statuses = statuses(
        &state.services,
        &principal,
        AccountId(request.account),
        period.from,
        period.to,
    )
    .await?;
    record_decision(
        &state,
        &principal,
        OperationKey::RecordOwnerBalance,
        request.account.to_string(),
        serde_json::json!({"account": request.account, "from": period.from, "to": period.to}),
        "restated by another owner balance for the same account and period",
    )
    .await?;
    Ok(Json(OwnerBalanceOutcomeDto {
        control_assertions: recorded.iter().map(RecordedEventDto::from_domain).collect(),
        statuses: statuses.iter().map(reconciliation_status_dto).collect(),
    }))
}

/// Active and retired classification rules.
#[utoipa::path(
    get,
    path = "/v1/classification-rules",
    responses(
        (status = 200, description = "Classification rule history", body = Vec<ClassificationRuleDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_classification_rules(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Vec<ClassificationRuleDto>>, ApiFailure> {
    let rules = list_rules(&state.services, &principal).await?;
    Ok(Json(
        rules
            .into_iter()
            .map(ClassificationRuleDto::from_port)
            .collect::<Result<Vec<_>, _>>()?,
    ))
}

/// Store a rule and answer with what it would correct.
///
/// The plan is returned rather than applied. Correcting the journal writes
/// reversal and replacement facts that stop counting in every report the owner
/// has already read, and this codebase demands an explicit acknowledgement for
/// exactly that — see `POST /v1/corrections`, which is the operation that
/// applies the plan. A rule creation carries no such acknowledgement, so it
/// says what it would do and does not pretend to have done it.
#[utoipa::path(
    post,
    path = "/v1/classification-rules",
    request_body = ClassificationRuleRequest,
    responses(
        (status = 201, description = "Rule added, with the history it would correct", body = ClassificationRuleChangeDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 422, description = "Invalid rule", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_classification_rule(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<ClassificationRuleRequest>,
) -> Result<(StatusCode, Json<ClassificationRuleChangeDto>), ApiFailure> {
    require(&principal, OperationKey::CreateClassificationRule)?;
    let change = create_rule(
        &state.services,
        &principal,
        &request.matcher.to_domain(),
        request.outcome.to_domain()?,
        request.replaces,
    )
    .await?;
    record_decision(
        &state,
        &principal,
        OperationKey::CreateClassificationRule,
        change.rule.id.to_string(),
        serde_json::json!({"rule": change.rule.id}),
        "retire the classification rule; its recomputation plan names the affected facts",
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(ClassificationRuleChangeDto::from_domain(change)?),
    ))
}

/// Retire a rule and answer with what its absence would correct.
///
/// `200` with the plan, not `204`: retirement recomputes exactly what creation
/// does, and a body-less response would discard it — which is the defect this
/// route had. Symmetry with [`create_classification_rule`] is the point.
#[utoipa::path(
    delete,
    path = "/v1/classification-rules/{id}",
    params(("id" = Uuid, Path, description = "Rule identifier")),
    responses(
        (status = 200, description = "Rule retired, with the history its absence would correct", body = RecomputePlanDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Rule not found", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn delete_classification_rule(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<RecomputePlanDto>, ApiFailure> {
    require(&principal, OperationKey::CreateClassificationRule)?;
    let plan = retire_rule(&state.services, &principal, id).await?;
    record_decision(
        &state,
        &principal,
        OperationKey::CreateClassificationRule,
        id.to_string(),
        serde_json::json!({"rule": id}),
        "restore the classification rule with the same identifier",
    )
    .await?;
    Ok(Json(RecomputePlanDto::from_domain(plan)))
}

/// What the active rule set implies over the recorded journal, asked for on
/// its own.
///
/// **Reading what would change is not the same act as changing it.** The two
/// existing producers of this plan shape — [`create_classification_rule`] and
/// [`delete_classification_rule`] — both write first and answer with the plan
/// their own write provoked; this route writes nothing and answers with the
/// plan the rule set as it stands, and the journal as it stands, already
/// imply. So its floor is not [`OperationKey::CreateClassificationRule`]'s: it
/// carries no `OperationKey` at all and is gated the way
/// [`list_classification_rules`] beside it is — open to every scope,
/// including read-only. Conventions §4.3 admits a read-only token to "read
/// any report", and this is exactly that: a report over decisions already on
/// record — the standing rule set, the journal already committed — with no
/// proposal in the request for it to simulate. That is the line that keeps it
/// apart from [`preview_category_rule_route`], which takes a hypothetical
/// rule as its body and is gated at [`require_submit`] because previewing a
/// decision not yet made sits beside the decision itself, not beside a report
/// on ones already taken.
///
/// The shape is [`RecomputePlanDto`], identical to the one
/// [`create_classification_rule`] and [`delete_classification_rule`] return,
/// so a client needs one reader for all three: `applied` is always `false`,
/// and applying the plan is still `POST /v1/corrections`, with the
/// acknowledgement it already requires. This route applies nothing.
///
/// Closes iaam-k3gh.14: an instance restored through
/// [`create_classification_rules_batch_route`] had no way to ask this
/// question without writing a rule merely to provoke the answer it wanted.
#[utoipa::path(
    get,
    path = "/v1/classification-rules/plan",
    responses(
        (status = 200, description = "The plan the active rule set implies over the recorded journal", body = RecomputePlanDto),
        (status = 403, description = "Insufficient permissions", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn classification_rules_plan(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<RecomputePlanDto>, ApiFailure> {
    let plan = recompute_history(&state.services, principal.owner).await?;
    Ok(Json(RecomputePlanDto::from_domain(plan)))
}

/// Create classification rules independently and answer with one verdict per
/// rule, in request order.
///
/// Restoring a rule set through `POST /v1/classification-rules` one call at a
/// time takes as long as the rate limiter allows and gives up as many chances
/// to be interrupted halfway (iaam-k3gh.3): 2 708 rules at 120 requests a
/// minute is 85 minutes, and any one of them failing partway leaves the caller
/// uncertain which rules landed and which did not.
///
/// **No plan here, per row or as a whole.** [`create_classification_rule`]
/// recomputes the plan after its one write because that write is the caller's
/// only chance to see it; this route writes many rules, and computing the
/// plan after every one of them would recompute the same rule set against the
/// same journal 2 708 times for a number that means nothing until the whole
/// batch has landed — see [`create_rules_batch`]'s own doc comment for why
/// that cost is paid nowhere at all. Each row is written directly, with no
/// plan attached to its verdict, and the caller asks for the plan the
/// resulting rule set implies with [`classification_rules_plan`]
/// (`GET /v1/classification-rules/plan`, iaam-k3gh.14), once, after this route
/// answers. That is the two routes' intended pairing: this one restores the
/// rule set fast and reports what happened to each rule; that one reports
/// what the restored rule set, taken as a whole, now implies about the
/// journal — the same information a single `POST /v1/classification-rules`
/// would have carried, asked for once instead of 2 708 times.
///
/// Not an [`OperationKey`]: a bulk write of standing decisions is a caller
/// convenience and no queue item can know the particular set of rules to
/// write, so each row is graded under the reversible
/// `OperationKey::CreateClassificationRule` floor instead — see
/// [`WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY`].
///
/// A row's failure is readable from its own verdict — `rejected`, with the
/// field the store refused — without re-listing the whole rule set: the
/// caller learns what happened to each of 2 708 rules from one response the
/// size of the request, not from a second call.
#[utoipa::path(
    post,
    path = "/v1/classification-rules/batch",
    operation_id = CREATE_CLASSIFICATION_RULE_BATCH_OPERATION_ID,
    request_body = ClassificationRuleBatchRequest,
    responses(
        (status = 200, description = "One verdict per classification rule", body = Vec<VerdictDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_classification_rules_batch_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiJson(request): ApiJson<ClassificationRuleBatchRequest>,
) -> Result<Json<Vec<VerdictDto>>, ApiFailure> {
    require(&principal, OperationKey::CreateClassificationRule)?;
    let rows: Vec<RuleBatchRow> = request
        .rules
        .into_iter()
        .map(|item| RuleBatchRow {
            matcher: item.matcher.to_domain(),
            outcome: item.outcome.to_domain(),
            replaces: item.replaces,
        })
        .collect();
    let results = create_rules_batch(&state.services, &principal, rows).await?;
    let mut verdicts = Vec::with_capacity(results.len());
    for (index, outcome) in results.into_iter().enumerate() {
        match outcome {
            Ok(rule) => {
                record_decision(
                    &state,
                    &principal,
                    OperationKey::CreateClassificationRule,
                    rule.id.to_string(),
                    serde_json::json!({"rule": rule.id}),
                    "retire the classification rule; its recomputation plan names the affected facts",
                )
                .await?;
                verdicts.push(VerdictDto::accepted_classification_rule(index + 1, rule.id));
            }
            Err(error) => verdicts.push(VerdictDto::rejected_classification_rule(
                index + 1,
                ApiFailure::body_from_app(error, &catalog),
            )),
        }
    }
    Ok(Json(verdicts))
}

/// Active and retired owner category groups.
#[utoipa::path(
    get,
    path = "/v1/category-groups",
    responses(
        (status = 200, description = "Owner category groups", body = Vec<CategoryGroupDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_category_groups(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Vec<CategoryGroupDto>>, ApiFailure> {
    let groups = list_groups(&state.services, &principal).await?;
    Ok(Json(
        groups
            .into_iter()
            .map(|group| CategoryGroupDto {
                id: group.id.inner(),
                title: group.title,
                retired_at: group.retired_at,
                is_income: group.is_income,
            })
            .collect(),
    ))
}

#[utoipa::path(
    post,
    path = "/v1/category-groups",
    operation_id = CREATE_CATEGORY_GROUP_OPERATION_ID,
    request_body = CategoryGroupRequest,
    responses(
        (status = 201, description = "Category group added", body = CategoryGroupDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 422, description = "Invalid category group", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_category_group_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<CategoryGroupRequest>,
) -> Result<(StatusCode, Json<CategoryGroupDto>), ApiFailure> {
    require(&principal, OperationKey::CreateCategoryGroup)?;
    let title = request.title.trim();
    if title.is_empty() {
        return Err(invalid_field("title", "a non-empty title", request.title));
    }
    let id = create_group(&state.services, &principal, title, request.is_income).await?;
    Ok((
        StatusCode::CREATED,
        Json(CategoryGroupDto {
            id: id.inner(),
            title: title.to_owned(),
            retired_at: None,
            is_income: request.is_income,
        }),
    ))
}

/// Active and retired owner categories.
#[utoipa::path(
    get,
    path = "/v1/categories",
    responses(
        (status = 200, description = "Owner category history", body = Vec<CategoryDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_category_reference(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Vec<CategoryDto>>, ApiFailure> {
    let categories = list_categories(&state.services, &principal).await?;
    Ok(Json(
        categories.into_iter().map(CategoryDto::from_port).collect(),
    ))
}

#[utoipa::path(
    post,
    path = "/v1/categories",
    operation_id = CREATE_CATEGORY_OPERATION_ID,
    request_body = CategoryRequest,
    responses(
        (status = 201, description = "Category added", body = CategoryDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Category group not found", body = ApiError),
        (status = 422, description = "Invalid category", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_category_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<CategoryRequest>,
) -> Result<(StatusCode, Json<CategoryDto>), ApiFailure> {
    require(&principal, OperationKey::CreateCategory)?;
    let category = create_category(
        &state.services,
        &principal,
        iaam_core::ids::CategoryGroupId(request.group),
        &request.title,
    )
    .await?;
    let categories = list_categories(&state.services, &principal).await?;
    let category = categories
        .into_iter()
        .find(|item| item.id == category)
        .ok_or_else(|| {
            ApiFailure::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                ApiError::simple("category_missing", "created category could not be loaded"),
            )
        })?;
    Ok((StatusCode::CREATED, Json(CategoryDto::from_port(category))))
}

#[utoipa::path(
    delete,
    path = "/v1/categories/{id}",
    params(("id" = Uuid, Path, description = "Category identifier")),
    responses(
        (status = 204, description = "Category retired"),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Category not found", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn delete_category(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<StatusCode, ApiFailure> {
    require_admin(&principal)?;
    retire_category(&state.services, &principal, CategoryId(id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Read an event's analytical category split.
#[utoipa::path(
    get,
    path = "/v1/events/{event_id}/category-split",
    params(("event_id" = Uuid, Path, description = "Journal event identifier")),
    responses(
        (status = 200, description = "Analytical category split", body = EventCategorySplitResponseDto),
        (status = 404, description = "Split not found", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn get_event_category_split_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(event_id): ApiPath<Uuid>,
) -> Result<Json<EventCategorySplitResponseDto>, ApiFailure> {
    let view = get_event_category_split(
        &state.services,
        &principal,
        iaam_core::ids::EventId(event_id),
    )
    .await?;
    Ok(Json(EventCategorySplitResponseDto::from_port(view)))
}

/// Define or replace an event's analytical category split.
///
/// The underlying journal event is never modified; the split applies in
/// `/v1/reports/flow` for `CashOut`, `Refund`, and `Income` events and
/// overrides single-category rule assignment when covering 100% of the cash leg.
#[utoipa::path(
    put,
    path = "/v1/events/{event_id}/category-split",
    params(("event_id" = Uuid, Path, description = "Journal event identifier")),
    request_body = EventCategorySplitRequestDto,
    responses(
        (status = 200, description = "Analytical category split saved", body = EventCategorySplitResponseDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Event or category not found", body = ApiError),
        (status = 422, description = "Invalid split or unsupported event kind", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn put_event_category_split_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(event_id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<EventCategorySplitRequestDto>,
) -> Result<Json<EventCategorySplitResponseDto>, ApiFailure> {
    require_submit(&principal)?;
    let input = match (body.lines, body.shares) {
        (Some(lines), None) => iaam_core::category::CategorySplitInput::Amounts(
            lines
                .into_iter()
                .map(|line| iaam_core::category::CategorySplitLine {
                    category: CategoryId(line.category),
                    amount: iaam_core::money::PostedMinor::new(line.amount_minor),
                })
                .collect(),
        ),
        (None, Some(shares)) => iaam_core::category::CategorySplitInput::Shares(
            shares
                .into_iter()
                .map(|share| iaam_core::category::CategorySplitShare {
                    category: CategoryId(share.category),
                    share_bps: share.share_bps,
                })
                .collect(),
        ),
        (Some(_), Some(_)) => {
            return Err(iaam_app::error::AppError::Invalid {
                field: "split".to_owned(),
                expected: "either lines or shares, not both".to_owned(),
                actual: "both lines and shares provided".to_owned(),
            }
            .into());
        }
        (None, None) => {
            return Err(iaam_app::error::AppError::Invalid {
                field: "split".to_owned(),
                expected: "either lines or shares".to_owned(),
                actual: "neither provided".to_owned(),
            }
            .into());
        }
    };
    let view = put_event_category_split(
        &state.services,
        &principal,
        iaam_core::ids::EventId(event_id),
        input,
    )
    .await?;
    Ok(Json(EventCategorySplitResponseDto::from_port(view)))
}

/// Remove an event's analytical category split.
#[utoipa::path(
    delete,
    path = "/v1/events/{event_id}/category-split",
    params(("event_id" = Uuid, Path, description = "Journal event identifier")),
    responses(
        (status = 204, description = "Analytical category split removed"),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Split not found", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn delete_event_category_split_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(event_id): ApiPath<Uuid>,
) -> Result<StatusCode, ApiFailure> {
    require_submit(&principal)?;
    delete_event_category_split(
        &state.services,
        &principal,
        iaam_core::ids::EventId(event_id),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Active and retired owner category rules.
#[utoipa::path(
    get,
    path = "/v1/category-rules",
    responses(
        (status = 200, description = "Category rule history", body = Vec<CategoryRuleDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_category_rules_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Vec<CategoryRuleDto>>, ApiFailure> {
    let rules = list_category_rules(&state.services, &principal).await?;
    Ok(Json(
        rules.into_iter().map(CategoryRuleDto::from_port).collect(),
    ))
}

#[utoipa::path(
    post,
    path = "/v1/category-rules",
    operation_id = CREATE_CATEGORY_RULE_OPERATION_ID,
    request_body = CategoryRuleRequest,
    responses(
        (status = 201, description = "Category rule added", body = CategoryRuleDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 422, description = "Invalid category rule", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_category_rule_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<CategoryRuleRequest>,
) -> Result<(StatusCode, Json<CategoryRuleDto>), ApiFailure> {
    require(&principal, OperationKey::CreateCategoryRule)?;
    let matcher = parse_category_matcher(request.matcher);
    let rule = create_category_rule(
        &state.services,
        &principal,
        CategoryRuleInput {
            matcher,
            category: CategoryId(request.category),
            interval: CategoryInterval {
                from: request.valid_from,
                to: request.valid_to,
            },
            replaces: request.replaces.map(CategoryRuleId),
        },
    )
    .await?;
    record_decision(
        &state,
        &principal,
        OperationKey::CreateCategoryRule,
        rule.id.inner().to_string(),
        serde_json::json!({"rule": rule.id.inner()}),
        "retire the category rule; its history remains available",
    )
    .await?;
    Ok((StatusCode::CREATED, Json(CategoryRuleDto::from_port(rule))))
}

#[utoipa::path(
    post,
    path = "/v1/category-rules/preview",
    request_body = CategoryRuleRequest,
    responses(
        (status = 200, description = "Category rule impact", body = CategoryRuleImpactDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 422, description = "Invalid category rule", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn preview_category_rule_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<CategoryRuleRequest>,
) -> Result<Json<CategoryRuleImpactDto>, ApiFailure> {
    require_submit(&principal)?;
    let matcher = parse_category_matcher(request.matcher);
    let impact = preview_category_rule(
        &state.services,
        &principal,
        &CategoryRuleProposal {
            id: CategoryRuleId::new_random(),
            interval: CategoryInterval {
                from: request.valid_from,
                to: request.valid_to,
            },
            matcher,
            category: CategoryId(request.category),
        },
    )
    .await?;
    Ok(Json(CategoryRuleImpactDto::from_domain(impact)))
}

/// Create category rules independently and return one verdict per request row.
#[utoipa::path(
    post,
    path = "/v1/category-rules/batch",
    operation_id = CREATE_CATEGORY_RULE_BATCH_OPERATION_ID,
    request_body = CategoryRuleBatchRequest,
    responses(
        (status = 200, description = "One verdict per category rule", body = Vec<VerdictDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_category_rules_batch_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiJson(request): ApiJson<CategoryRuleBatchRequest>,
) -> Result<Json<Vec<VerdictDto>>, ApiFailure> {
    require(&principal, OperationKey::CreateCategoryRule)?;
    let mut verdicts = Vec::with_capacity(request.rules.len());
    for (index, request) in request.rules.into_iter().enumerate() {
        let matcher = parse_category_matcher(request.matcher);
        match create_category_rule(
            &state.services,
            &principal,
            CategoryRuleInput {
                matcher,
                category: CategoryId(request.category),
                interval: CategoryInterval {
                    from: request.valid_from,
                    to: request.valid_to,
                },
                replaces: request.replaces.map(CategoryRuleId),
            },
        )
        .await
        {
            Ok(rule) => {
                record_decision(
                    &state,
                    &principal,
                    OperationKey::CreateCategoryRule,
                    rule.id.inner().to_string(),
                    serde_json::json!({"rule": rule.id.inner()}),
                    "retire the category rule; its history remains available",
                )
                .await?;
                verdicts.push(VerdictDto::accepted_category_rule(
                    index + 1,
                    rule.id.inner(),
                ));
            }
            Err(error) => verdicts.push(VerdictDto::rejected_category_rule(
                index + 1,
                ApiFailure::body_from_app(error, &catalog),
            )),
        }
    }
    Ok(Json(verdicts))
}

/// Preview several category rules against the same current journal and rule set.
#[utoipa::path(
    post,
    path = "/v1/category-rules/preview/batch",
    request_body = CategoryRuleBatchRequest,
    responses(
        (status = 200, description = "One impact per category rule", body = Vec<CategoryRuleImpactDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 422, description = "Invalid category rule", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn preview_category_rules_batch_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<CategoryRuleBatchRequest>,
) -> Result<Json<Vec<CategoryRuleImpactDto>>, ApiFailure> {
    require_submit(&principal)?;
    let proposals = request
        .rules
        .into_iter()
        .map(|request| CategoryRuleProposal {
            id: CategoryRuleId::new_random(),
            interval: CategoryInterval {
                from: request.valid_from,
                to: request.valid_to,
            },
            matcher: parse_category_matcher(request.matcher),
            category: CategoryId(request.category),
        })
        .collect::<Vec<_>>();
    let impacts = preview_category_rules(&state.services, &principal, &proposals).await?;
    Ok(Json(
        impacts
            .into_iter()
            .map(CategoryRuleImpactDto::from_domain)
            .collect(),
    ))
}

/// Synchronise one broker channel over an interval.
///
/// Use this when the instance has a configured broker channel for the account:
/// the server fetches the broker's report and records its reviewed reading.
/// It is not a route for handing over an institution's own export; use
/// `POST /v1/import-sessions/{session}/document` for that document instead.
#[utoipa::path(
    post,
    path = "/v1/brokers/{broker}/sync",
    params(("broker" = String, Path, description = "Broker code")),
    request_body = BrokerSyncRequest,
    responses(
        (status = 200, description = "Synchronisation result", body = SyncOutcomeDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 409, description = "A sync of this account is already running; nothing was sent to the broker", body = ApiError),
        (status = 502, description = "The broker refused the request (code `source_refused`): a retry gets the same answer; check the broker access configured for this owner. The broker's answer could also not be read as the documents this system exchanges with it (code `source_unreadable`): the same answer comes back until the broker's changes", body = ApiError),
        (
            status = 503,
            description = "Either the broker channel or access is not configured (code `not_configured`), or the broker stayed unreachable through every retry or the sync ran out of its deadline (code `source_unavailable`); nothing was written: call again after the seconds in Retry-After, which is sent when the wait is known",
            body = ApiError,
            headers(("Retry-After" = u64, description = "Whole seconds to wait before calling again; only with `source_unavailable`, and only when the wait is known"))
        ),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "The request could not be read, or the sync reached its 300 transport-attempt ceiling (code `sync_request_ceiling`): the range is too long for one sync; narrow it and sync again; nothing was written", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn sync_broker(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiPath(broker): ApiPath<String>,
    ApiJson(request): ApiJson<BrokerSyncRequest>,
) -> Result<Json<SyncOutcomeDto>, ApiFailure> {
    require(&principal, OperationKey::SyncBroker)?;
    let code = broker_code(&broker)?;
    // `open` takes the factory by its Arc: the channel shares the adapter's
    // own instrument directory, so the handle is consumed by the call.
    let channel = state
        .services
        .channels
        .clone()
        .open(principal.owner, &broker)
        .await?;
    let outcome = run_sync_broker(
        &state.services,
        &principal,
        channel.as_ref(),
        iaam_app::sync::BrokerSyncRequest {
            broker_code: code,
            account: AccountId(request.account),
            from: request.from,
            to: request.to,
        },
    )
    .await?;
    let actions = iaam_app::actions::verdicts_diagnostics(&outcome.recorded)
        .iter()
        .map(|action| action_dto(action, &catalog))
        .collect();
    Ok(Json(SyncOutcomeDto::from_domain(outcome, actions)))
}

/// The broker code a path named, as the store and the sync spell it.
///
/// The code must name a broker this build opens a channel for -- the same
/// vocabulary the sync's factory checks -- because a binding kept for a
/// broker no channel can open would stand silently while every sync of it
/// failed at the factory.
fn broker_code(broker: &str) -> Result<BrokerCode, ApiFailure> {
    let code = BrokerCode::parse(broker).ok_or_else(|| {
        unprocessable(
            "broker",
            "a non-empty broker code",
            broker,
            "the broker names the channel a binding is kept for",
        )
    })?;
    let supported = iaam_app::storage::supported_brokers()
        .collect::<Vec<_>>()
        .join(", ");
    if !supported.split(", ").any(|name| name == code.as_str()) {
        return Err(unprocessable(
            "broker",
            format!("a broker this build opens a channel for: {supported}").as_str(),
            broker,
            "a binding for another broker could never be read by a sync",
        ));
    }
    Ok(code)
}

/// Read the binding between one of the owner's accounts and the broker's own
/// account number for it (`iaam-xzz5.3.2`).
///
/// The absence of a binding is an answer, not an error of the request: the
/// sync that finds none asks the access what it sees, and a client reading
/// `404` here knows a first sync will bind the account by itself when the
/// access sees exactly one account.
#[utoipa::path(
    get,
    path = "/v1/accounts/{id}/broker-binding/{broker}",
    params(
        ("id" = Uuid, Path, description = "Account identifier"),
        ("broker" = String, Path, description = "Broker code")
    ),
    responses(
        (status = 200, description = "The binding", body = BrokerAccountBindingDto),
        (status = 404, description = "The account does not exist or belongs to someone else, or no binding stands for it at this broker (code `not_found`)", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn get_broker_account_binding(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((id, broker)): ApiPath<(Uuid, String)>,
) -> Result<Json<BrokerAccountBindingDto>, ApiFailure> {
    let account = owned_account(&state, &principal, AccountId(id)).await?;
    let code = broker_code(&broker)?;
    let number = state
        .services
        .store
        .broker_account_binding(principal.owner, account.id, &code)
        .await?
        .ok_or_else(|| {
            ApiFailure::new(
                StatusCode::NOT_FOUND,
                ApiError::simple(
                    "not_found",
                    format!(
                        "not found: a binding of account {} at broker {broker}",
                        account.id.inner()
                    ),
                ),
            )
        })?;
    Ok(Json(BrokerAccountBindingDto {
        account: id,
        broker,
        broker_account: number,
    }))
}

/// Bind one of the owner's accounts to the broker's own account number for
/// it (`iaam-xzz5.3.2`).
///
/// The number is what a sync asks the broker for; without a binding the sync
/// can only take an access that sees exactly one account, and refuses an
/// ambiguous one naming the candidates. Restating the binding replaces the
/// number; binding a number another of the owner's accounts already holds is
/// refused with the account that holds it named, because one broker account
/// is at most one iaam account.
#[utoipa::path(
    put,
    path = "/v1/accounts/{id}/broker-binding/{broker}",
    operation_id = RECORD_BROKER_ACCOUNT_BINDING_OPERATION_ID,
    params(
        ("id" = Uuid, Path, description = "Account identifier"),
        ("broker" = String, Path, description = "Broker code")
    ),
    request_body = BrokerAccountBindingRequest,
    responses(
        (status = 200, description = "Binding recorded", body = BrokerAccountBindingDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 409, description = "The broker account is already bound to another of the owner's accounts (code `already_exists`)", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn record_broker_account_binding(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((id, broker)): ApiPath<(Uuid, String)>,
    ApiJson(request): ApiJson<BrokerAccountBindingRequest>,
) -> Result<Json<BrokerAccountBindingDto>, ApiFailure> {
    // A binding is a reversible statement: restating it replaces the number,
    // so the floor is the agent's, like every other PUT-style word.
    require(&principal, OperationKey::RecordBrokerAccountBinding)?;
    let account = owned_account(&state, &principal, AccountId(id)).await?;
    let code = broker_code(&broker)?;
    let number = request.broker_account.trim();
    if number.is_empty() {
        return Err(unprocessable(
            "broker_account",
            "a non-empty account number",
            "nothing",
            "an empty number binds the account to nothing and is indistinguishable from no              binding at all",
        ));
    }
    state
        .services
        .store
        .record_broker_account_binding(principal.owner, account.id, &code, number.to_owned())
        .await?;
    Ok(Json(BrokerAccountBindingDto {
        account: id,
        broker,
        broker_account: number.to_owned(),
    }))
}

/// The broker's latest portfolio answer for one account, beside the journal.
///
/// Served from the answer the last sync stored (`iaam-xzz5.8`): the route
/// opens no broker channel, writes nothing, and does not value the journal's
/// positions with the broker's prices. `observed_at` is the moment the
/// transport first saw the answer, so a cached answer is visibly older.
#[utoipa::path(
    get,
    path = "/v1/accounts/{id}/broker-snapshot/{broker}",
    params(
        ("id" = Uuid, Path, description = "Account identifier"),
        ("broker" = String, Path, description = "Broker code")
    ),
    responses(
        (status = 200, description = "The last synced portfolio answer, its positions beside the journal's quantities, and the blocked/available split", body = BrokerSnapshotDto),
        (status = 404, description = "The account does not exist or belongs to someone else, or no sync has stored an answer for it at this broker (code `not_found`)", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn broker_portfolio_snapshot(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((id, broker)): ApiPath<(Uuid, String)>,
) -> Result<Json<BrokerSnapshotDto>, ApiFailure> {
    let account = owned_account(&state, &principal, AccountId(id)).await?;
    let code = broker_code(&broker)?;
    let outcome = iaam_app::scenarios::broker_snapshot::broker_portfolio_snapshot(
        &state.services,
        &principal,
        account.id,
        code.as_str(),
    )
    .await?;
    Ok(Json(BrokerSnapshotDto::from_domain(&outcome)))
}

/// Query for the blocked-asset diagnostic.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct BlockedInstrumentParams {
    /// Instrument identifier.
    pub instrument: Uuid,
}

/// What the last sync saw and did for one instrument under the blocked flag.
///
/// The flag is the last stored answer's, not a new question to the broker;
/// each paired withdrawal the sync looked at is listed with its outcome and
/// reason code, so an investigation does not need another broker sync
/// (`iaam-xzz5.11`).
#[utoipa::path(
    get,
    path = "/v1/accounts/{id}/broker-snapshot/{broker}/blocked",
    params(
        ("id" = Uuid, Path, description = "Account identifier"),
        ("broker" = String, Path, description = "Broker code"),
        BlockedInstrumentParams
    ),
    responses(
        (status = 200, description = "The blocked flag as the last snapshot stated it, the catalogue's flag with its handles, and each derived arrival's outcome and code", body = BlockedInstrumentDto),
        (status = 404, description = "The account does not exist or belongs to someone else, or no sync has stored an answer for it at this broker (code `not_found`)", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn blocked_instrument_snapshot(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((id, broker)): ApiPath<(Uuid, String)>,
    ApiQuery(params): ApiQuery<BlockedInstrumentParams>,
) -> Result<Json<BlockedInstrumentDto>, ApiFailure> {
    let account = owned_account(&state, &principal, AccountId(id)).await?;
    let code = broker_code(&broker)?;
    let outcome = iaam_app::scenarios::broker_snapshot::blocked_instrument(
        &state.services,
        &principal,
        account.id,
        code.as_str(),
        InstrumentId(params.instrument),
    )
    .await?;
    Ok(Json(BlockedInstrumentDto::from_domain(&outcome)))
}

/// Manually synchronise one market series.
#[utoipa::path(
    post,
    path = "/v1/market/sync",
    request_body = MarketSyncRequest,
    responses(
        (status = 200, description = "Market synchronisation result", body = MarketSyncOutcomeDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 422, description = "Invalid range", body = ApiError),
        (
            status = 409,
            description = "Another sync of this series is running and holds its lease (code `sync_in_progress`); nothing of this request was written, and `Retry-After` says when the same call is worth sending again",
            body = ApiError,
            headers(("Retry-After" = u64, description = "Whole seconds until the running sync's lease runs out"))
        ),
        (status = 502, description = "The market source refused the request (code `source_refused`): a retry gets the same answer", body = ApiError),
        (
            status = 503,
            description = "Either the market transport is not configured (code `not_configured`), or the market source stayed unreachable through every retry (code `source_unavailable`); no observation was recorded: call again after the seconds in Retry-After, which is sent when the wait is known",
            body = ApiError,
            headers(("Retry-After" = u64, description = "Whole seconds to wait before calling again; only with `source_unavailable`, and only when the wait is known"))
        ),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn sync_market(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<MarketSyncRequest>,
) -> Result<Json<MarketSyncOutcomeDto>, ApiFailure> {
    if !principal.scope.may_submit() {
        return Err(ApiFailure::forbidden(principal.scope.code()));
    }
    let from = parse_query_date("from", &request.from)?;
    let to = parse_query_date("to", &request.to)?;
    let source = market_source(request.source);
    let request = AppMarketSyncRequest { source, from, to };
    let outcome = run_market_sync(state.services.as_ref(), request).await?;
    Ok(Json(MarketSyncOutcomeDto::from_domain(outcome)))
}

/// Portfolio-wide market synchronisation parameters.
///
/// No instrument, board or source is named: the run reads the owner's open
/// positions from the journal and asks the exchange where each one is listed.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PortfolioMarketSyncRequestDto {
    /// Inclusive start of the interval, YYYY-MM-DD.
    pub from: String,
    /// Inclusive end of the interval, YYYY-MM-DD.
    pub to: String,
}

/// What one source of a portfolio-wide run did.
///
/// `source` names what was read. `moex` carries the instrument and the resolved
/// venue, and a `moex` target that failed names the venue it was asked about
/// with no board: the exchange's board list is what could not be read. `cbr_daily`
/// and `cbr_gold` carry no instrument, because one answer covers every currency
/// or the metals sheet. `skipped` is a holding no series could be named for, and
/// `reason_code` says which rule refused it — a holding left unvalued is the fact
/// a caller needs, and a run that listed only its successes would look complete.
#[derive(Debug, Serialize, ToSchema)]
pub struct MarketTargetOutcomeDto {
    /// `moex`, `cbr_daily`, `cbr_gold` or `skipped`.
    pub source: String,
    /// The instrument this source prices, when it prices one.
    pub instrument: Option<String>,
    /// Trading engine, for a `moex` source.
    pub engine: Option<String>,
    /// Market within the engine, for a `moex` source.
    pub market: Option<String>,
    /// Trading board the exchange named, for a `moex` source.
    pub board: Option<String>,
    /// Exchange security code, for a `moex` source and for a holding that could
    /// not be given one.
    pub secid: Option<String>,
    /// `succeeded`, `partial`, `failed` or `skipped`.
    pub status: String,
    /// Rows this target published, counted as the single-source sync counts
    /// them.
    pub row_count: usize,
    /// Stable code of a partial or failed answer, and the refusal that named no
    /// series for a skipped one.
    pub reason_code: Option<String>,
}

impl MarketTargetOutcomeDto {
    fn from_domain(outcome: &iaam_app::scenarios::market_batch::MarketTargetOutcome) -> Self {
        let (source, instrument, engine, market, board, secid) = match &outcome.target {
            MarketTarget::Moex {
                instrument,
                engine,
                market,
                board,
                secid,
                ..
            } => (
                "moex",
                Some(instrument.inner().to_string()),
                Some(engine.clone()),
                Some(market.clone()),
                // A failed board lookup names no board: the list that names one
                // is what could not be read.
                Some(board.clone()).filter(|board| !board.is_empty()),
                Some(secid.clone()),
            ),
            MarketTarget::CbrDaily => ("cbr_daily", None, None, None, None, None),
            MarketTarget::CbrGold => ("cbr_gold", None, None, None, None, None),
            MarketTarget::Unresolved {
                instrument, secid, ..
            } => (
                "skipped",
                Some(instrument.inner().to_string()),
                None,
                None,
                None,
                secid.clone(),
            ),
        };
        Self {
            source: source.to_owned(),
            instrument,
            engine,
            market,
            board,
            secid,
            status: outcome.status.to_owned(),
            row_count: outcome.row_count,
            reason_code: outcome.reason_code.clone(),
        }
    }
}

/// One market sync covering every open position and the currencies and metals
/// they are valued with.
#[derive(Debug, Serialize, ToSchema)]
pub struct PortfolioMarketSyncOutcomeDto {
    /// `succeeded` when every source the run had to read published, `failed` when
    /// none did, `partial` otherwise. A holding of a kind the exchange does not
    /// price does not lower the status: nothing was owed for it.
    pub status: String,
    /// One answer per source the run named, in the order it read them.
    pub targets: Vec<MarketTargetOutcomeDto>,
}

/// Synchronise the market for every open position of the portfolio.
///
/// The run derives the series from the journal and the catalogue and asks MOEX
/// ISS which board carries each security over the interval, because the board a
/// broker prints is not necessarily one the exchange publishes history for and
/// a security can move between boards (`iaam-84p7w`). Currencies and metals are
/// part of the same answer: a position is only worth roubles with an official
/// rate.
///
/// **One target's failure is its own answer.** A source that is down for one
/// instrument does not take the ones that answered with it, so the run answers
/// `200` with one outcome per source and folds them into its own `status`.
/// Nothing of a failed target is written: each source's rows are published as
/// the single-source route publishes them.
#[utoipa::path(
    post,
    path = "/v1/market/sync/portfolio",
    request_body = PortfolioMarketSyncRequestDto,
    responses(
        (status = 200, description = "One outcome per source, and the run's own status folded from them", body = PortfolioMarketSyncOutcomeDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 422, description = "Invalid range", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn sync_portfolio_market(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<PortfolioMarketSyncRequestDto>,
) -> Result<Json<PortfolioMarketSyncOutcomeDto>, ApiFailure> {
    if !principal.scope.may_submit() {
        return Err(ApiFailure::forbidden(principal.scope.code()));
    }
    let from = parse_query_date("from", &request.from)?;
    let to = parse_query_date("to", &request.to)?;
    let outcome = run_portfolio_market_sync(
        state.services.as_ref(),
        &principal,
        PortfolioMarketSyncRequest { from, to },
    )
    .await?;
    Ok(Json(PortfolioMarketSyncOutcomeDto {
        status: outcome.status().to_owned(),
        targets: outcome
            .targets
            .iter()
            .map(MarketTargetOutcomeDto::from_domain)
            .collect(),
    }))
}

/// Price series parameters.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct MarketPricesParams {
    /// Instrument identifier.
    pub instrument: Uuid,
    /// Trading board — the MOEX `BOARDID` of the observation, stored verbatim
    /// from the source. The source owns the set of values; `TQBR` (shares) and
    /// `TQOB` (bonds) are the ones the parser's fixtures carry.
    pub board: String,
    /// Trading session — the MOEX ISS `TRADINGSESSION` of the observation.
    /// Together with the board it fixes the trading mode a price belongs to,
    /// which is what separates regular trading from the evening session. The
    /// source owns the set of values and this code does not enumerate them:
    /// `3` is the only one the parser's fixtures carry, and a response without
    /// the column is stored as `0`.
    pub session: i64,
    /// Inclusive start of the interval, YYYY-MM-DD.
    #[param(value_type = String, format = Date)]
    pub from: String,
    /// Inclusive end of the interval, YYYY-MM-DD.
    #[param(value_type = String, format = Date)]
    pub to: String,
    /// Knowledge cut-off, RFC 3339: rows recorded after this moment are
    /// invisible to the answer. By default — now.
    #[serde(default)]
    pub knowledge_as_of: Option<String>,
}

/// Exchange-rate series parameters.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct MarketFxParams {
    /// Base currency of the pair: the currency being priced.
    pub base: CurrencyDto,
    /// Quote currency of the pair: the currency the rate is expressed in.
    pub quote: CurrencyDto,
    /// Inclusive start of the interval, YYYY-MM-DD.
    #[param(value_type = String, format = Date)]
    pub from: String,
    /// Inclusive end of the interval, YYYY-MM-DD.
    #[param(value_type = String, format = Date)]
    pub to: String,
    /// Knowledge cut-off, RFC 3339: rows recorded after this moment are
    /// invisible to the answer. By default — now.
    #[serde(default)]
    pub knowledge_as_of: Option<String>,
}

/// Key-rate series parameters.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct MarketKeyRateParams {
    /// Inclusive start of the interval, YYYY-MM-DD.
    #[param(value_type = String, format = Date)]
    pub from: String,
    /// Inclusive end of the interval, YYYY-MM-DD.
    #[param(value_type = String, format = Date)]
    pub to: String,
    /// Knowledge cut-off, RFC 3339: rows recorded after this moment are
    /// invisible to the answer. By default — now.
    #[serde(default)]
    pub knowledge_as_of: Option<String>,
}

/// Price series with provenance for each row.
#[utoipa::path(
    get,
    path = "/v1/market/prices",
    params(MarketPricesParams),
    responses(
        (status = 200, description = "Prices with provenance and the completeness boundary", body = MarketPriceSeriesDto),
        (status = 422, description = "Invalid range", body = ApiError),
        // Only the sentence this route adds: what the refusal is and how to
        // answer it is published on every operation that requires a token, from
        // one text in `openapi.rs`, and this is appended to it. A market series
        // is what a client fetches in a loop — a price per instrument per date —
        // so it is the one place where the remedy is not only to wait.
        (status = 429, description = "One call over a range of dates answers what a call per \
                                      date was asking.", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_market_prices(
    State(state): State<ServerState>,
    Extension(_principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<MarketPricesParams>,
) -> Result<Json<MarketPriceSeriesDto>, ApiFailure> {
    let from = parse_query_date("from", &params.from)?;
    let to = parse_query_date("to", &params.to)?;
    let knowledge_as_of = parse_knowledge_as_of(params.knowledge_as_of.as_deref())?;
    let series = read_market_prices(
        state.services.as_ref(),
        MarketPricesQuery {
            instrument: InstrumentId(params.instrument),
            board: params.board,
            session: params.session,
            from,
            to,
            knowledge_as_of,
        },
    )
    .await?;
    Ok(Json(MarketPriceSeriesDto {
        rows: series.rows.into_iter().map(market_price_dto).collect(),
        complete_through: series.complete_through,
    }))
}

/// Official exchange-rate series with provenance for each row.
#[utoipa::path(
    get,
    path = "/v1/market/fx",
    params(MarketFxParams),
    responses(
        (status = 200, description = "Exchange rates with provenance and the completeness boundary", body = MarketFxSeriesDto),
        (status = 422, description = "Invalid range", body = ApiError),
        // Only the sentence this route adds: what the refusal is and how to
        // answer it is published on every operation that requires a token, from
        // one text in `openapi.rs`, and this is appended to it. A market series
        // is what a client fetches in a loop — a price per instrument per date —
        // so it is the one place where the remedy is not only to wait.
        (status = 429, description = "One call over a range of dates answers what a call per \
                                      date was asking.", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_market_fx(
    State(state): State<ServerState>,
    Extension(_principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<MarketFxParams>,
) -> Result<Json<MarketFxSeriesDto>, ApiFailure> {
    let from = parse_query_date("from", &params.from)?;
    let to = parse_query_date("to", &params.to)?;
    let knowledge_as_of = parse_knowledge_as_of(params.knowledge_as_of.as_deref())?;
    let series = read_market_fx(
        state.services.as_ref(),
        MarketFxQuery {
            base: params.base.to_domain(),
            quote: params.quote.to_domain(),
            from,
            to,
            knowledge_as_of,
        },
    )
    .await?;
    Ok(Json(MarketFxSeriesDto {
        rows: series.rows.into_iter().map(market_fx_dto).collect(),
        complete_through: series.complete_through,
    }))
}

/// Official key-rate intervals with boundary provenance.
#[utoipa::path(
    get,
    path = "/v1/market/key-rate",
    params(MarketKeyRateParams),
    responses(
        (status = 200, description = "Key-rate intervals with provenance and the completeness boundary", body = MarketKeyRateSeriesDto),
        (status = 422, description = "Invalid range", body = ApiError),
        // Only the sentence this route adds: what the refusal is and how to
        // answer it is published on every operation that requires a token, from
        // one text in `openapi.rs`, and this is appended to it. A market series
        // is what a client fetches in a loop — a price per instrument per date —
        // so it is the one place where the remedy is not only to wait.
        (status = 429, description = "One call over a range of dates answers what a call per \
                                      date was asking.", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_market_key_rate(
    State(state): State<ServerState>,
    Extension(_principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<MarketKeyRateParams>,
) -> Result<Json<MarketKeyRateSeriesDto>, ApiFailure> {
    let from = parse_query_date("from", &params.from)?;
    let to = parse_query_date("to", &params.to)?;
    let knowledge_as_of = parse_knowledge_as_of(params.knowledge_as_of.as_deref())?;
    let series = read_market_key_rate(
        state.services.as_ref(),
        MarketKeyRateQuery {
            from,
            to,
            knowledge_as_of,
        },
    )
    .await?;
    Ok(Json(MarketKeyRateSeriesDto {
        rows: series.rows.into_iter().map(market_key_rate_dto).collect(),
        complete_through: series.complete_through,
    }))
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct MarketSyncOutcomeDto {
    pub status: String,
    /// How many rows this run wrote. A count, not a list — the rows
    /// themselves are not returned here; a caller reads them back through
    /// `GET /v1/market/prices` or its siblings, keyed by the series the run
    /// synchronised.
    ///
    /// `row_count` and not `rows`, for the reason `SourceInventoryDto::row_count`
    /// and `ImportSessionContentsDto::row_count` already give: a plural noun
    /// reads as the list itself, and an external client wrote `len(rows)`
    /// against exactly that shape before this convention had a name for the
    /// mistake.
    pub row_count: usize,
    pub covered_from: Option<String>,
    pub covered_to: Option<String>,
}

impl MarketSyncOutcomeDto {
    fn from_domain(outcome: iaam_app::sync::MarketSyncResult) -> Self {
        Self {
            status: outcome.status().to_owned(),
            row_count: outcome.rows,
            covered_from: outcome.covered.map(|coverage| coverage.from.to_string()),
            covered_to: outcome.covered.map(|coverage| coverage.to.to_string()),
        }
    }
}

fn market_source(source: MarketSourceDto) -> MarketSource {
    match source {
        MarketSourceDto::Moex {
            engine,
            market,
            board,
            secid,
            instrument,
        } => MarketSource::Moex {
            engine,
            market,
            board,
            secid,
            instrument: InstrumentId(instrument),
        },
        MarketSourceDto::CbrDaily => MarketSource::CbrDaily,
        MarketSourceDto::CbrGold => MarketSource::CbrGold,
        MarketSourceDto::CbrDynamic {
            cbr_currency_id,
            to,
        } => MarketSource::CbrDynamic {
            cbr_currency_id,
            to: to.to_domain(),
        },
        MarketSourceDto::CbrKeyRate => MarketSource::CbrKeyRate,
    }
}
/// The standards discovery document for this API.
///
/// Not a directory of the sixty-six routes — the contract behind `service-desc`
/// is that, and it is generated. This document is the ordering the contract has
/// no way to express: the four goals this API answers and the route that answers
/// each, the queue that says which of them this instance cannot answer yet, and
/// the scopes every goal route takes an id from. See [`crate::api_catalog`] for
/// why it is resolved from the router rather than written out.
#[utoipa::path(
    get,
    path = "/.well-known/api-catalog",
    responses((
        status = 200,
        description = "The contract, the health resource, the outstanding-work queue, the scopes, \
                       and the route answering each of the four report goals",
        content_type = "application/linkset+json"
    ))
)]
pub async fn api_catalog(Extension(catalog): Extension<Arc<ApiCatalog>>) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/linkset+json")
        .body(Body::from(catalog.body()))
        .expect("catalog response is valid")
}

/// Service status.
#[utoipa::path(
    get,
    path = "/v1/health",
    responses((status = 200, description = "Service is responding", body = HealthDto))
)]
pub async fn health() -> Json<HealthDto> {
    Json(HealthDto {
        status: "ok".into(),
        projection_version: PROJECTION_VERSION,
    })
}

/// `GET /v1/accounts` filter.
#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ListAccountsParams {
    /// Only accounts created under this credential — `accounts.declared_by`,
    /// read directly rather than through the decision trail: the trail
    /// carries every reversible decision an owner or an agent has ever made
    /// and would have to be pulled and filtered by subject to answer the same
    /// question this reads off the accounts themselves in one pass. Absent
    /// returns every account, exactly as this route answered before the
    /// field existed.
    #[serde(default)]
    pub declared_by: Option<Uuid>,
    /// Restrict to retracted accounts (`true`) or live ones (`false`). Absent
    /// returns both, exactly as this route answered before the field existed
    /// and before `AccountDto` carried `retracted` at all — the default this
    /// filter sits over is unchanged, and §2's row for this route says so in
    /// the words `GET /v1/tokens` and `GET /v1/broker-access` already use for
    /// their own withdrawn state.
    ///
    /// Present so that a caller wanting only one population asks for it in
    /// one request: `retracted=false` for the accounts the owner uses,
    /// `retracted=true` for the ones he has said should never have existed —
    /// rather than fetching the whole list and filtering client-side, or
    /// walking `GET /v1/accounts/{id}/retraction` once per account the way
    /// `iaam-op0o` found an agent reduced to.
    #[serde(default)]
    pub retracted: Option<bool>,
}

impl crate::extract::QueryRequirements for ListAccountsParams {
    const REQUIRED: &'static [&'static str] = &[];
}

/// Account list.
///
/// One read pays for the whole `retracted` column: `list_account_retractions`
/// already returns the owner's complete declared set in a single call, so
/// every row's flag is a set membership test rather than a second query per
/// account — the cost this route is not allowed to acquire per `iaam-op0o`.
#[utoipa::path(
    get,
    path = "/v1/accounts",
    params(ListAccountsParams),
    responses((status = 200, description = "Owner's accounts, retracted included", body = Vec<AccountDto>)),
    security(("bearer" = []))
)]
pub async fn list_accounts(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<ListAccountsParams>,
) -> Result<Json<Vec<AccountDto>>, ApiFailure> {
    let accounts = state
        .services
        .store
        .list_account_details(principal.owner)
        .await?;
    let retracted = retracted_accounts(&state, principal.owner).await?;
    let wanted = params.declared_by.map(PrincipalId);
    let accounts = accounts
        .into_iter()
        .filter(|account| wanted.is_none_or(|wanted| account.declared_by == Some(wanted)))
        .map(|account| {
            let is_retracted = retracted.contains(&account.id);
            (account, is_retracted)
        })
        .filter(|(_, is_retracted)| {
            params
                .retracted
                .is_none_or(|wanted| wanted == *is_retracted)
        })
        .map(|(account, is_retracted)| account_dto(account, is_retracted))
        .collect();
    Ok(Json(accounts))
}

/// The owner's whole declared set of retracted accounts, one store read for
/// however many `AccountDto` rows a caller ends up building from it.
///
/// Every route that publishes `AccountDto.retracted` reads this once, never
/// per account: a route touching one account still asks the store for the
/// owner's complete set and tests membership, the same shape `list_accounts`
/// uses for every row rather than one call per row.
async fn retracted_accounts(
    state: &ServerState,
    owner: iaam_core::ids::OwnerId,
) -> Result<BTreeSet<AccountId>, ApiFailure> {
    Ok(state
        .services
        .store
        .list_account_retractions(owner)
        .await?
        .into_iter()
        .collect())
}

const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";

fn idempotency_request<T: serde::Serialize>(
    headers: &HeaderMap,
    request: &T,
) -> Result<Option<IdempotencyRequest>, ApiFailure> {
    let mut values = headers.get_all(IDEMPOTENCY_KEY_HEADER).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(unprocessable(
            "Idempotency-Key",
            "at most one Idempotency-Key header",
            "multiple values",
            "a request may carry only one idempotency key",
        ));
    }
    let key = first.to_str().map_err(|_| {
        unprocessable(
            "Idempotency-Key",
            "a non-empty UTF-8 string",
            "non-UTF-8 header value",
            "the Idempotency-Key header must be valid UTF-8",
        )
    })?;
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(unprocessable(
            "Idempotency-Key",
            "a non-empty UTF-8 string",
            "blank header value",
            "an empty Idempotency-Key cannot distinguish one request from another",
        ));
    }
    let canonical = serde_json::to_vec(request).map_err(|error| {
        ApiFailure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ApiError::simple("store_unavailable", error.to_string()),
        )
    })?;
    Ok(Some(IdempotencyRequest::from_canonical_json(
        trimmed.to_owned(),
        &canonical,
    )))
}

fn json_response(status: StatusCode, body: String) -> Response {
    (status, [(CONTENT_TYPE, "application/json")], body).into_response()
}

fn encode_created_account(
    outcome: &CreatedAccountOutcome,
) -> Result<(u16, String), iaam_app::error::AppError> {
    let (status, account) = match outcome.created.clone() {
        AccountCreated::Created(account) => (StatusCode::CREATED, account),
        AccountCreated::Existing(account) => (StatusCode::OK, account),
    };
    let body = serde_json::to_string(&account_dto(account, outcome.retracted))
        .map_err(|error| iaam_app::error::AppError::Store(error.to_string()))?;
    Ok((status.as_u16(), body))
}

fn encode_account_batch(
    outcomes: &[BatchAccountOutcome<ApiError>],
) -> Result<(u16, String), iaam_app::error::AppError> {
    let rows: Vec<AccountBatchResultDto> = outcomes
        .iter()
        .map(|entry| match entry {
            BatchAccountOutcome::Rejected { row, rejection } => {
                AccountBatchResultDto::rejected(*row, rejection.clone())
            }
            BatchAccountOutcome::Accepted {
                row,
                created,
                retracted,
            } => {
                let (label, account) = match created.clone() {
                    AccountCreated::Created(account) => ("created", account),
                    AccountCreated::Existing(account) => ("existing", account),
                };
                AccountBatchResultDto::accepted(*row, label, account_dto(account, *retracted))
            }
        })
        .collect();
    let body = serde_json::to_string(&rows)
        .map_err(|error| iaam_app::error::AppError::Store(error.to_string()))?;
    Ok((StatusCode::OK.as_u16(), body))
}

/// Create an account.
#[utoipa::path(
    post,
    path = "/v1/accounts",
    operation_id = CREATE_ACCOUNT_OPERATION_ID,
    params(
        ("Idempotency-Key" = Option<String>, Header, description = "Optional client-chosen key making retries safe: repeating the same key with the same body returns the first response without writing again; reusing it with a different body is refused with 409 idempotency_key_reused")
    ),
    request_body = CreateAccountRequest,
    responses(
        (status = 201, description = "Account created", body = AccountDto),
        (status = 200, description = "The external identity was already known: this is the \
                                      account created last time, unchanged", body = AccountDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 409, description = "The Idempotency-Key was already used on this route with a different request body (code `idempotency_key_reused`)", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_account(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    ApiJson(request): ApiJson<CreateAccountRequest>,
) -> Result<Response, ApiFailure> {
    require(&principal, OperationKey::CreateAccount)?;
    let idempotency = idempotency_request(&headers, &request)?;
    let account = account_detail_from_request(request, principal.token_id)?;
    let response = create_account_scenario(
        &state.services,
        &principal,
        account,
        idempotency,
        encode_created_account,
    )
    .await?;
    let (status, body) = match response {
        IdempotentResponse::Executed(outcome) => encode_created_account(&outcome)?,
        IdempotentResponse::Replayed { status, body } => (status, body),
    };
    let status = StatusCode::from_u16(status).map_err(|_| {
        ApiFailure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ApiError::simple("store_unavailable", "stored receipt status is invalid"),
        )
    })?;
    Ok(json_response(status, body))
}

/// Validate the external identity pair used by account creation and declaration
/// replacement. The pair is opaque; only its two-halves shape is checked.
fn external_identity_pair(
    provider: Option<String>,
    provider_account_id: Option<String>,
) -> Result<(Option<String>, Option<String>), ApiFailure> {
    match (provider, provider_account_id) {
        (Some(provider), Some(provider_account_id)) => {
            Ok((Some(provider), Some(provider_account_id)))
        }
        (None, None) => Ok((None, None)),
        (Some(_), None) => Err(unprocessable(
            "provider_account_id",
            "both halves of the external identity, or neither",
            "provider alone",
            "an account identified at a source is identified by the pair: a \
             request naming only the source would be stored as naming no \
             identity, and the next import would mint a second account",
        )),
        (None, Some(_)) => Err(unprocessable(
            "provider",
            "both halves of the external identity, or neither",
            "provider_account_id alone",
            "an identifier without the source that printed it has no scope: \
             two sources printing short sequential identifiers would collide \
             on values neither of them controls",
        )),
    }
}

/// Create several accounts, returning one outcome per request row.
///
/// Account creation validation is per-element: a malformed identity or alias on
/// one row is reported as `rejected` without aborting the other rows. All
/// accepted rows, their `decision_history` entries, and any `Idempotency-Key`
/// receipt commit in one transaction, so a store failure rejects the whole
/// batch. The response keeps the distinction between `created` and `existing`
/// from the single route.
///
/// `/v1/accounts/batch` is deliberate rather than `/v1/accounts`: the latter
/// already names the single-account create operation, and changing its body
/// shape would make an existing caller's one account ambiguous.
#[utoipa::path(
    post,
    path = "/v1/accounts/batch",
    operation_id = CREATE_ACCOUNTS_BATCH_OPERATION_ID,
    params(
        ("Idempotency-Key" = Option<String>, Header, description = "Optional client-chosen key making retries safe: repeating the same key with the same body returns the first response without writing again; reusing it with a different body is refused with 409 idempotency_key_reused")
    ),
    request_body = CreateAccountsBatchRequest,
    responses(
        (status = 200, description = "One account outcome per request row", body = Vec<AccountBatchResultDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 409, description = "The Idempotency-Key was already used on this route with a different request body (code `idempotency_key_reused`)", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Idempotency-Key header could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_accounts_batch(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    ApiJson(request): ApiJson<CreateAccountsBatchRequest>,
) -> Result<Response, ApiFailure> {
    require(&principal, OperationKey::CreateAccount)?;
    let idempotency = idempotency_request(&headers, &request)?;
    let inputs = request
        .accounts
        .into_iter()
        .map(
            |row| match account_detail_from_request(row, principal.token_id) {
                Ok(account) => BatchAccountInput::Valid(account),
                Err(error) => BatchAccountInput::Rejected(error.into_error()),
            },
        )
        .collect();
    let response = create_accounts_batch_scenario(
        &state.services,
        &principal,
        inputs,
        idempotency,
        encode_account_batch,
    )
    .await?;
    let (status, body) = match response {
        IdempotentResponse::Executed(outcomes) => encode_account_batch(&outcomes)?,
        IdempotentResponse::Replayed { status, body } => (status, body),
    };
    let status = StatusCode::from_u16(status).map_err(|_| {
        ApiFailure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ApiError::simple("store_unavailable", "stored receipt status is invalid"),
        )
    })?;
    Ok(json_response(status, body))
}

fn account_detail_from_request(
    request: CreateAccountRequest,
    token_id: Uuid,
) -> Result<AccountDetailView, ApiFailure> {
    let (provider, provider_account_id) =
        external_identity_pair(request.provider, request.provider_account_id)?;
    let aliases = alias_views(request.aliases)?;
    Ok(AccountDetailView {
        id: AccountId::new_random(),
        title: request.title,
        institution: request.institution,
        provider,
        provider_account_id,
        cash_class: request.cash_class.map(CashAssetClassDto::to_domain),
        negative_balance_expectation: request
            .negative_balance_expectation
            .map(NegativeBalanceExpectationDto::to_domain),
        aliases,
        declared_by: Some(PrincipalId(token_id)),
    })
}

/// Replace several accounts' alias sets, returning one outcome per row.
///
/// Alias sets are independent statements about independent accounts. A bad
/// interval or unknown account therefore rejects only that row; applying the
/// other rows is a state the owner could have meant, unlike a batch that
/// pretended one account's source vocabulary completed another's.
#[utoipa::path(
    put,
    path = "/v1/accounts/aliases",
    operation_id = REPLACE_ACCOUNT_ALIASES_BATCH_OPERATION_ID,
    request_body = ReplaceAccountAliasesBatchRequest,
    responses(
        (status = 200, description = "One alias replacement outcome per request row", body = Vec<AccountBatchResultDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn replace_account_aliases_batch(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiJson(request): ApiJson<ReplaceAccountAliasesBatchRequest>,
) -> Result<Json<Vec<AccountBatchResultDto>>, ApiFailure> {
    require_admin(&principal)?;
    let mut outcomes = Vec::with_capacity(request.accounts.len());
    let mut seen = BTreeMap::new();
    let mut accounts: BTreeMap<_, _> = state
        .services
        .store
        .list_account_details(principal.owner)
        .await?
        .into_iter()
        .map(|account| (account.id, account))
        .collect();
    // One read for the whole batch — see [`retracted_accounts`].
    let retracted = retracted_accounts(&state, principal.owner).await?;
    for (index, item) in request.accounts.into_iter().enumerate() {
        let row = index + 1;
        if let Some(first) = seen.insert(AccountId(item.account), row) {
            outcomes.push(AccountBatchResultDto::rejected(
                row,
                duplicate_batch_account_error(row, first),
            ));
            continue;
        }
        if !accounts.contains_key(&AccountId(item.account)) {
            outcomes.push(AccountBatchResultDto::rejected(
                row,
                ApiError::simple("not_found", format!("not found: account {}", item.account)),
            ));
            continue;
        }
        let aliases = match alias_views(item.request.aliases) {
            Ok(aliases) => aliases,
            Err(error) => {
                outcomes.push(AccountBatchResultDto::rejected(row, error.into_error()));
                continue;
            }
        };
        let aliases_for_account = aliases.clone();
        if let Err(error) = state
            .services
            .store
            .replace_account_aliases(principal.owner, AccountId(item.account), aliases)
            .await
        {
            outcomes.push(AccountBatchResultDto::rejected(
                row,
                ApiFailure::body_from_app(error, &catalog),
            ));
            continue;
        }
        let account = match accounts.get_mut(&AccountId(item.account)) {
            Some(account) => {
                account.aliases = aliases_for_account;
                account.clone()
            }
            None => {
                outcomes.push(AccountBatchResultDto::rejected(
                    row,
                    ApiError::simple("not_found", format!("not found: account {}", item.account)),
                ));
                continue;
            }
        };
        let is_retracted = retracted.contains(&account.id);
        outcomes.push(AccountBatchResultDto::accepted(
            row,
            "applied",
            account_dto(account, is_retracted),
        ));
    }
    Ok(Json(outcomes))
}

/// Rename several accounts, returning one outcome per row.
///
/// A title is the owner's independent word for one account. A blank title is
/// refused for that row, while a valid rename for another account remains a
/// meaningful partial result rather than an accidental rollback.
#[utoipa::path(
    put,
    path = "/v1/accounts/title",
    operation_id = RENAME_ACCOUNTS_BATCH_OPERATION_ID,
    request_body = RenameAccountsBatchRequest,
    responses(
        (status = 200, description = "One account title outcome per request row", body = Vec<AccountBatchResultDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "A title is blank", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn rename_accounts_batch(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiJson(request): ApiJson<RenameAccountsBatchRequest>,
) -> Result<Json<Vec<AccountBatchResultDto>>, ApiFailure> {
    require_submit(&principal)?;
    let mut outcomes = Vec::with_capacity(request.accounts.len());
    let mut seen = BTreeMap::new();
    let mut accounts: BTreeMap<_, _> = state
        .services
        .store
        .list_account_details(principal.owner)
        .await?
        .into_iter()
        .map(|account| (account.id, account))
        .collect();
    // One read for the whole batch — see [`retracted_accounts`].
    let retracted = retracted_accounts(&state, principal.owner).await?;
    for (index, item) in request.accounts.into_iter().enumerate() {
        let row = index + 1;
        if let Some(first) = seen.insert(AccountId(item.account), row) {
            outcomes.push(AccountBatchResultDto::rejected(
                row,
                duplicate_batch_account_error(row, first),
            ));
            continue;
        }
        let institution = match accounts.get(&AccountId(item.account)) {
            Some(account) => account.institution.clone(),
            None => {
                outcomes.push(AccountBatchResultDto::rejected(
                    row,
                    ApiError::simple("not_found", format!("not found: account {}", item.account)),
                ));
                continue;
            }
        };
        let title = match validated_account_title(item.request.title) {
            Ok(title) => title,
            Err(error) => {
                outcomes.push(AccountBatchResultDto::rejected(row, error.into_error()));
                continue;
            }
        };
        if let Err(error) = state
            .services
            .store
            .upsert_account(
                principal.owner,
                AccountView {
                    id: AccountId(item.account),
                    title: title.to_owned(),
                    institution,
                },
            )
            .await
        {
            outcomes.push(AccountBatchResultDto::rejected(
                row,
                ApiFailure::body_from_app(error, &catalog),
            ));
            continue;
        }
        let account = match accounts.get_mut(&AccountId(item.account)) {
            Some(account) => {
                account.title = title;
                account.clone()
            }
            None => {
                outcomes.push(AccountBatchResultDto::rejected(
                    row,
                    ApiError::simple("not_found", format!("not found: account {}", item.account)),
                ));
                continue;
            }
        };
        let is_retracted = retracted.contains(&account.id);
        outcomes.push(AccountBatchResultDto::accepted(
            row,
            "applied",
            account_dto(account, is_retracted),
        ));
    }
    Ok(Json(outcomes))
}

/// Replace several accounts' declarations, returning one outcome per row.
///
/// Each row is the owner's statement about one account's identity and
/// declarations. The statements are independent, so a malformed declaration
/// or an identity conflict rejects only its row; other accounts remain exactly
/// as the owner stated them.
#[utoipa::path(
    put,
    path = "/v1/accounts/declarations",
    operation_id = REPLACE_ACCOUNT_DECLARATIONS_BATCH_OPERATION_ID,
    request_body = ReplaceAccountDeclarationsBatchRequest,
    responses(
        (status = 200, description = "One declaration replacement outcome per request row", body = Vec<AccountBatchResultDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
    ),
    security(("bearer" = []))
)]
pub async fn replace_account_declarations_batch(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiJson(request): ApiJson<ReplaceAccountDeclarationsBatchRequest>,
) -> Result<Json<Vec<AccountBatchResultDto>>, ApiFailure> {
    require_admin(&principal)?;
    let mut outcomes = Vec::with_capacity(request.accounts.len());
    let accounts: BTreeMap<_, _> = state
        .services
        .store
        .list_accounts(principal.owner)
        .await?
        .into_iter()
        .map(|account| (account.id, account))
        .collect();
    // One read for the whole batch — see [`retracted_accounts`].
    let retracted = retracted_accounts(&state, principal.owner).await?;
    let mut seen = BTreeMap::new();
    for (index, item) in request.accounts.into_iter().enumerate() {
        let row = index + 1;
        if let Some(first) = seen.insert(AccountId(item.account), row) {
            outcomes.push(AccountBatchResultDto::rejected(
                row,
                duplicate_batch_account_error(row, first),
            ));
            continue;
        }
        if !accounts.contains_key(&AccountId(item.account)) {
            outcomes.push(AccountBatchResultDto::rejected(
                row,
                ApiError::simple("not_found", format!("not found: account {}", item.account)),
            ));
            continue;
        }
        let request = item.request;
        let declarations = match (
            identity_statement(request.identity),
            statement(
                request.cash_class,
                |stated| stated.class,
                "cash_class.class",
            ),
            statement(
                request.negative_balance_expectation,
                |stated| stated.expectation,
                "negative_balance_expectation.expectation",
            ),
        ) {
            (Ok(identity), Ok(cash_class), Ok(negative_balance_expectation)) => {
                AccountDeclarations {
                    identity,
                    cash_class: cash_class.map_stated(CashAssetClassDto::to_domain),
                    negative_balance_expectation: negative_balance_expectation
                        .map_stated(NegativeBalanceExpectationDto::to_domain),
                }
            }
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
                outcomes.push(AccountBatchResultDto::rejected(row, error.into_error()));
                continue;
            }
        };
        let recorded = match state
            .services
            .store
            .replace_account_declarations(principal.owner, AccountId(item.account), declarations)
            .await
        {
            Ok(recorded) => recorded,
            Err(error) => {
                outcomes.push(AccountBatchResultDto::rejected(
                    row,
                    ApiFailure::body_from_app(error, &catalog),
                ));
                continue;
            }
        };
        let identity_repointed = match recorded.previous_identity {
            None => None,
            Some(previous) => Some(AccountIdentityRepointedDto {
                previous: AccountIdentityStatedDto {
                    provider: previous.provider,
                    provider_account_id: previous.provider_account_id,
                },
                facts_recorded: false,
                not_done: identity_repointed_not_done(),
            }),
        };
        let is_retracted = retracted.contains(&recorded.account.id);
        outcomes.push(AccountBatchResultDto::declarations(
            row,
            AccountDeclarationsDto {
                account: account_dto(recorded.account, is_retracted),
                identity_repointed,
            },
        ));
    }
    Ok(Json(outcomes))
}

/// State an account's aliases.
///
/// The route decision 0004 asks for by name: an account's further identifiers
/// must be addable, closable and readable after it exists, because the case the
/// decision was written about — a second card over one underlying account —
/// usually arrives after the account does.
///
/// The whole set is replaced, following the transfer statement: the owner says
/// what is true now, and a diff against what he said last time is a second thing
/// to get wrong. A card that stopped working is sent as an alias whose
/// `valid_to` is set, beside whichever alias replaced it.
#[utoipa::path(
    put,
    path = "/v1/accounts/{id}/aliases",
    operation_id = REPLACE_ACCOUNT_ALIASES_OPERATION_ID,
    params(("id" = Uuid, Path, description = "Account identifier")),
    request_body = ReplaceAccountAliasesRequest,
    responses(
        (status = 200, description = "Aliases recorded", body = AccountDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn replace_account_aliases(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(request): ApiJson<ReplaceAccountAliasesRequest>,
) -> Result<Json<AccountDto>, ApiFailure> {
    // Which printed identifier reaches which account decides which account a row
    // lands on. This declaration route remains instance administration; the
    // account-creation operation itself is reversible and agent-reachable.
    require_admin(&principal)?;
    let account = AccountId(id);
    owned_account(&state, &principal, account).await?;

    let aliases = alias_views(request.aliases)?;
    state
        .services
        .store
        .replace_account_aliases(principal.owner, account, aliases)
        .await?;

    let stored = state
        .services
        .store
        .list_account_details(principal.owner)
        .await?
        .into_iter()
        .find(|held| held.id == account)
        .ok_or_else(|| {
            ApiFailure::new(
                StatusCode::NOT_FOUND,
                ApiError::simple("not_found", format!("not found: account {id}")),
            )
        })?;
    let is_retracted = retracted_accounts(&state, principal.owner)
        .await?
        .contains(&stored.id);
    Ok(Json(account_dto(stored, is_retracted)))
}

/// Change what the owner calls an account.
///
/// **The one part of an account he reads, and the only part he could not
/// correct** (`iaam-j485`). The title is set at creation and appears in every
/// report heading, every question about a row and every relay; three accounts
/// were named after the cards they were first met through while in fact holding
/// a whole institution, and there was no call that changed a name.
///
/// `POST /v1/accounts` is not that call: it upserts by external identity, so a
/// create repeating a known identity returns the account made last time and
/// deliberately changes nothing. Retirement is not it either — the account is
/// wanted, correctly named.
///
/// **The old name stops resolving, and that is the point rather than a cost.**
/// A title is the last tier `iaam_ingest::csv_source::AccountNames::resolve`
/// tries, after the iaam identifier and the identifier the source prints
/// (decision 0010), so a row naming the old title is refused after a rename
/// rather than landing somewhere. The name is being changed because it was
/// wrong; keeping it silently resolving would keep the wrong answer available.
/// An owner who wants the old name to go on reaching the account states it as an
/// alias, deliberately — `PUT /v1/accounts/{id}/aliases` — and the two are not
/// merged here: an alias is an identifier a **source** prints, and folding a
/// name he chose into that set would put his own words among the bank's.
///
/// Reversible by restating, so it takes the floor every reversible call takes
/// (ADR 0040). It is not an [`OperationKey`]: the queue never offers a rename,
/// because nothing computes that a name is wrong.
#[utoipa::path(
    put,
    path = "/v1/accounts/{id}/title",
    operation_id = RENAME_ACCOUNT_OPERATION_ID,
    params(("id" = Uuid, Path, description = "Account identifier")),
    request_body = RenameAccountRequest,
    responses(
        (status = 200, description = "The account under its new name", body = AccountDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "The title is blank", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn rename_account(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(request): ApiJson<RenameAccountRequest>,
) -> Result<Json<AccountDto>, ApiFailure> {
    require_submit(&principal)?;
    let account = AccountId(id);
    let held = owned_account(&state, &principal, account).await?;

    // Trimmed and refused when nothing is left, exactly as a category group's
    // title is: a name of spaces is not a name, and storing one would leave a
    // heading the owner cannot tell from a missing one.
    let title = validated_account_title(request.title)?;

    state
        .services
        .store
        .upsert_account(
            principal.owner,
            AccountView {
                id: account,
                title: title.to_owned(),
                institution: held.institution.clone(),
            },
        )
        .await?;

    let stored = state
        .services
        .store
        .list_account_details(principal.owner)
        .await?
        .into_iter()
        .find(|account_held| account_held.id == account)
        .ok_or_else(|| {
            ApiFailure::new(
                StatusCode::NOT_FOUND,
                ApiError::simple("not_found", format!("not found: account {id}")),
            )
        })?;
    let is_retracted = retracted_accounts(&state, principal.owner)
        .await?
        .contains(&stored.id);
    Ok(Json(account_dto(stored, is_retracted)))
}

/// Trim and validate the owner's new account title.
fn validated_account_title(title: String) -> Result<String, ApiFailure> {
    let title = title.trim();
    if title.is_empty() {
        return Err(unprocessable(
            "title",
            "a title with something in it",
            "blank",
            "a name of spaces reads as a missing name in every report heading it \
             appears in, and the owner cannot tell the two apart",
        ));
    }
    Ok(title.to_owned())
}

/// Explain a repeated account entry without making the later row look like a
/// successful last-write-wins update.
fn duplicate_batch_account_error(row: usize, first: usize) -> ApiError {
    ApiError::simple(
        "invalid_request",
        format!("account is already named by batch row {first}"),
    )
    .about(format!("accounts[{}].account", row - 1))
    .expecting("an account named at most once in the batch")
    .receiving(format!("a second entry for the account from row {first}"))
}

/// State an account's declarations: its external identity, its cash class, and
/// what a negative balance on it would mean.
///
/// **The three could previously be stated only at creation.** `POST /v1/accounts`
/// is an upsert by external identity: a create repeating a known identity
/// returns the account made last time and deliberately changes nothing about it,
/// because it is idempotent rather than an update. `PUT
/// /v1/accounts/{id}/aliases` maintains the alias set and nothing else. So every
/// account the owner already had — which is every account created before
/// decision 0004 — could never acquire an identity, a class or an expectation.
///
/// Shaped like the alias route: a replacement, not a patch. What differs is that
/// these are three separate statements rather than one set, so the replacement
/// is per field and an **absent** field is left exactly as it stands. A present
/// field carries `stated`, and `stated: false` clears it — the distinction
/// `AccountTransferPartnersDto` already draws between «he says none» and «he has
/// not said».
///
/// **Two of the three change freely.** The cash class is a grouping label read
/// by one report heading, which decision 0004 §3 forbids any rule from branching
/// on; the negative-balance expectation is a warning that sets a flag beside a
/// figure the report states either way (`iaam-d41s`). Neither invalidates
/// anything recorded, so neither is guarded by anything beyond the owner's word.
///
/// **Re-pointing an identity is recorded and reported, not refused.** The
/// response's `identity_repointed` block says what the call did not do, and
/// [`AccountIdentityRepointedDto`] records why a refusal is not available here:
/// the journal does not know which identity a fact arrived under.
#[utoipa::path(
    put,
    path = "/v1/accounts/{id}/declarations",
    operation_id = REPLACE_ACCOUNT_DECLARATIONS_OPERATION_ID,
    params(("id" = Uuid, Path, description = "Account identifier")),
    request_body = ReplaceAccountDeclarationsRequest,
    responses(
        (status = 200, description = "Declarations recorded", body = AccountDeclarationsDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 409, description = "Another of the owner's accounts already answers to that identity", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn replace_account_declarations(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(request): ApiJson<ReplaceAccountDeclarationsRequest>,
) -> Result<Json<AccountDeclarationsDto>, ApiFailure> {
    // Which source an account answers to decides which account a row lands on,
    // by the same rule that keeps account creation and aliases out of the
    // agent's hands. The class and the expectation are the owner's word about
    // his own money, and there is nobody else to take it from.
    require_admin(&principal)?;
    let account = AccountId(id);
    owned_account(&state, &principal, account).await?;

    let declarations = AccountDeclarations {
        identity: identity_statement(request.identity)?,
        cash_class: statement(
            request.cash_class,
            |stated| stated.class,
            "cash_class.class",
        )?
        .map_stated(CashAssetClassDto::to_domain),
        negative_balance_expectation: statement(
            request.negative_balance_expectation,
            |stated| stated.expectation,
            "negative_balance_expectation.expectation",
        )?
        .map_stated(NegativeBalanceExpectationDto::to_domain),
    };

    let recorded = state
        .services
        .store
        .replace_account_declarations(principal.owner, account, declarations)
        .await?;

    let identity_repointed = match recorded.previous_identity {
        None => None,
        Some(previous) => {
            // Asked only when an identity was displaced: the answer is about the
            // account, not about the identity, and it is the most the journal
            // can say.
            let facts_recorded = state
                .services
                .store
                .list_account_activity(principal.owner)
                .await?
                .into_iter()
                .find(|activity| activity.account == account)
                .is_some_and(|activity| activity.has_business_fact);
            Some(AccountIdentityRepointedDto {
                previous: AccountIdentityStatedDto {
                    provider: previous.provider,
                    provider_account_id: previous.provider_account_id,
                },
                facts_recorded,
                not_done: identity_repointed_not_done(),
            })
        }
    };

    let is_retracted = retracted_accounts(&state, principal.owner)
        .await?
        .contains(&recorded.account.id);
    Ok(Json(AccountDeclarationsDto {
        account: account_dto(recorded.account, is_retracted),
        identity_repointed,
    }))
}

/// What re-pointing an identity did not do.
///
/// A constant register, in the shape `CaveatDto` uses and for its reason: each
/// entry names one thing, and its `detail` interpolates nothing, so this block
/// can never contradict the rest of the response by restating a value wrongly.
fn identity_repointed_not_done() -> Vec<AccountIdentityNotDoneDto> {
    [
        (
            "facts_not_moved",
            "The facts already recorded against this account stay on it. \
             Re-pointing the identity changes which account a later import \
             addresses; it moves nothing already journalled.",
        ),
        (
            "previous_identity_not_reserved",
            "The identity this account has stopped answering to is now free. A \
             create carrying it mints a new account, and this account's earlier \
             facts do not follow it there.",
        ),
        (
            "no_fact_records_the_identity_it_arrived_under",
            "The journal records a fact against an account, never against the \
             identity in force at the time. Neither you nor iaam can now tell \
             which of this account's facts arrived under the previous identity.",
        ),
    ]
    .into_iter()
    .map(|(kind, detail)| AccountIdentityNotDoneDto {
        kind: kind.to_owned(),
        detail: detail.to_owned(),
    })
    .collect()
}

/// One declaration from the wire, with the one check the `stated` flag carries.
///
/// A statement is refused when it disagrees with itself: `stated: true` with
/// nothing stated says two things, and so does `stated: false` beside a value.
/// Storing either would record a statement the owner did not make.
fn statement<S, T>(
    statement: Option<S>,
    value: impl FnOnce(S) -> Option<T>,
    field: &str,
) -> Result<Declared<T>, ApiFailure>
where
    S: HasStated,
{
    let Some(statement) = statement else {
        return Ok(Declared::Untouched);
    };
    let stated = statement.stated();
    match (stated, value(statement)) {
        (true, Some(value)) => Ok(Declared::Stated(value)),
        (false, None) => Ok(Declared::Cleared),
        (true, None) => Err(unprocessable(
            field,
            "a value, because stated is true",
            "nothing",
            "a declaration stated without a value says two things at once; omit \
             the whole field to leave it alone, or send stated: false to \
             withdraw it",
        )),
        (false, Some(_)) => Err(unprocessable(
            field,
            "nothing, because stated is false",
            "a value",
            "stated: false withdraws the declaration; sending a value beside it \
             says two things at once",
        )),
    }
}

/// The `stated` flag, so [`statement`] can read it off any of the three.
trait HasStated {
    fn stated(&self) -> bool;
}

impl HasStated for AccountCashClassStatementDto {
    fn stated(&self) -> bool {
        self.stated
    }
}

impl HasStated for AccountNegativeBalanceExpectationStatementDto {
    fn stated(&self) -> bool {
        self.stated
    }
}

/// The identity statement from the wire.
///
/// Not routed through [`statement`], because this value has two halves and the
/// pair is what makes it an identity. Half of one is refused in the words the
/// create route already uses: it is a check on the shape of the pair and never
/// on the value, and the refusal does not echo `provider_account_id` back.
fn identity_statement(
    statement: Option<AccountIdentityStatementDto>,
) -> Result<Declared<AccountIdentityView>, ApiFailure> {
    let Some(statement) = statement else {
        return Ok(Declared::Untouched);
    };
    match (
        statement.stated,
        statement.provider,
        statement.provider_account_id,
    ) {
        (true, Some(provider), Some(provider_account_id)) => {
            Ok(Declared::Stated(AccountIdentityView {
                provider,
                provider_account_id,
            }))
        }
        (false, None, None) => Ok(Declared::Cleared),
        (true, Some(_), None) => Err(unprocessable(
            "identity.provider_account_id",
            "both halves of the external identity",
            "provider alone",
            "an account identified at a source is identified by the pair: a \
             statement naming only the source would be stored as naming no \
             identity, and the next import would mint a second account",
        )),
        (true, None, _) => Err(unprocessable(
            "identity.provider",
            "both halves of the external identity",
            "provider_account_id alone, or neither",
            "an identifier without the source that printed it has no scope: two \
             sources printing short sequential identifiers would collide on \
             values neither of them controls",
        )),
        (false, _, _) => Err(unprocessable(
            "identity",
            "nothing beside stated: false",
            "a half of an identity",
            "stated: false withdraws the identity; sending a half of one beside \
             it says two things at once",
        )),
    }
}

/// Aliases from the wire, with the one check the dates carry.
///
/// The value is never inspected: it is opaque for the same reason
/// `provider_account_id` is. Only the interval around it is checked, and only
/// for being an interval at all.
fn alias_views(aliases: Vec<AccountAliasDto>) -> Result<Vec<AccountAliasView>, ApiFailure> {
    let mut views = Vec::with_capacity(aliases.len());
    for alias in aliases {
        // The interval is half-open, so an end on the start day covers nothing.
        if alias.valid_to.is_some_and(|end| end <= alias.valid_from) {
            return Err(unprocessable(
                "aliases.valid_to",
                "a date after valid_from, or nothing for an open interval",
                "a date on or before valid_from",
                "the interval is half-open, so an alias that ends on or before \
                 the day it begins is valid on no day at all",
            ));
        }
        views.push(AccountAliasView {
            value: alias.value,
            valid_from: alias.valid_from,
            valid_to: alias.valid_to,
        });
    }
    Ok(views)
}

/// One account on the wire. `retracted` is read by the caller, once per
/// request rather than once per account — see [`retracted_accounts`] — and
/// handed in here rather than looked up inside: this function builds a row
/// from what it is given and issues no store read of its own.
fn account_dto(account: AccountDetailView, retracted: bool) -> AccountDto {
    AccountDto {
        id: account.id.inner(),
        title: account.title,
        institution: account.institution,
        provider: account.provider,
        provider_account_id: account.provider_account_id,
        cash_class: account.cash_class.map(CashAssetClassDto::from_domain),
        negative_balance_expectation: account
            .negative_balance_expectation
            .map(NegativeBalanceExpectationDto::from_domain),
        aliases: account
            .aliases
            .into_iter()
            .map(|alias| AccountAliasDto {
                value: alias.value,
                valid_from: alias.valid_from,
                valid_to: alias.valid_to,
            })
            .collect(),
        declared_by: account.declared_by.map(|principal| principal.inner()),
        retracted,
    }
}

/// An account's scope disposition.
#[utoipa::path(
    get,
    path = "/v1/accounts/{id}/scope",
    params(("id" = Uuid, Path, description = "Account identifier")),
    responses(
        (status = 200, description = "The account's disposition", body = AccountScopeDto),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn get_account_scope(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<AccountScopeDto>, ApiFailure> {
    let account = owned_account(&state, &principal, AccountId(id)).await?;
    Ok(Json(account_scope_dto(&state, &principal, &account).await?))
}

/// Record the owner's decision about an account's place in the perimeter.
///
/// The route that makes the third state resolvable. Without it the queue could
/// name an account belonging to no contour and the owner had exactly one way to
/// silence it — put the account inside a contour — which is the answer he may
/// not have.
#[utoipa::path(
    post,
    path = "/v1/accounts/{id}/scope",
    operation_id = RECORD_ACCOUNT_SCOPE_OPERATION_ID,
    params(("id" = Uuid, Path, description = "Account identifier")),
    request_body = RecordAccountScopeRequest,
    responses(
        (status = 200, description = "Disposition recorded", body = AccountScopeDto),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn record_account_scope(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(request): ApiJson<RecordAccountScopeRequest>,
) -> Result<Json<AccountScopeDto>, ApiFailure> {
    // A scope statement is a reversible PUT: the agent may restate it or
    // withdraw it, and the owner can review the actor recorded with the call.
    require(&principal, OperationKey::RecordAccountScope)?;
    let account = AccountId(id);
    let named = owned_account(&state, &principal, account).await?;

    match request.disposition {
        AccountScopeDispositionDto::Inside => {
            return Err(unprocessable(
                "disposition",
                "outside or undecided",
                "inside",
                "membership is a contour's composition and is recorded by creating                  a contour version, not by a flag on the account",
            ));
        }
        AccountScopeDispositionDto::Outside => {
            let reason = request
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .ok_or_else(|| {
                    unprocessable(
                        "reason",
                        "a non-empty reason",
                        "nothing",
                        "an account ruled outside the perimeter without a reason is                          indistinguishable, a year later, from one that was overlooked",
                    )
                })?;
            state
                .services
                .store
                .record_account_scope_exclusion(
                    principal.owner,
                    AccountScopeExclusionView {
                        account,
                        reason: reason.to_owned(),
                    },
                )
                .await?;
        }
        AccountScopeDispositionDto::Undecided => {
            if request.reason.is_some() {
                return Err(unprocessable(
                    "reason",
                    "no reason",
                    "a reason",
                    "withdrawing a decision leaves nothing for a reason to explain",
                ));
            }
            state
                .services
                .store
                .clear_account_scope_exclusion(principal.owner, account)
                .await?;
        }
    }

    record_decision(
        &state,
        &principal,
        OperationKey::RecordAccountScope,
        account.inner().to_string(),
        serde_json::json!({"account": account.inner(), "disposition": format!("{:?}", request.disposition)}),
        "restated with PUT or withdrawn by the undecided disposition",
    )
    .await?;
    Ok(Json(account_scope_dto(&state, &principal, &named).await?))
}

/// Record what the owner says a name a document printed is (`iaam-mk1n`).
///
/// **The answer the queue could not represent.** A statement names accounts that
/// are not his at all — another party's account, somebody he pays — and the item
/// raised for each such name published exactly one resolution, `create_account`,
/// which is the act he has decided against. So «this name is not an account of
/// mine» was unrepresentable, each name stood as required work against every
/// report goal forever, and an agent working a real import reasoned its way to
/// the hole, found no way out, and left the items behind without saying so.
///
/// This is the second way out, and it is the shape `record_account_scope` has
/// one route above: the same three-valued disposition, the same required reason,
/// the same withdrawal spelled as `undecided`. What it is **not** is a scope
/// decision — there is no account here for a contour to hold or a report to
/// leave out, and there never will be.
///
/// **It is beaten by the directory and does not pretend otherwise.** The queue
/// asks whether a printed name resolves against the accounts as they then stand,
/// through the one implementation of decision 0004's tiering, and it goes on
/// asking that whether or not a statement stands here. An account the owner
/// creates afterwards that answers to the string removes the item outright, and
/// this row is not consulted while it does.
#[utoipa::path(
    post,
    path = "/v1/account-names/disposition",
    operation_id = RECORD_ACCOUNT_NAME_DISPOSITION_OPERATION_ID,
    request_body = RecordAccountNameDispositionRequest,
    responses(
        (status = 200, description = "Disposition recorded", body = PrintedAccountNameDto),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn record_account_name_disposition(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<RecordAccountNameDispositionRequest>,
) -> Result<Json<PrintedAccountNameDto>, ApiFailure> {
    // Saying that a name is nobody's account of his is a standing statement
    // about every statement that prints it from now on, and it is the only thing
    // keeping those records refused deliberately rather than provisionally.
    // Neither is a distinction an agent may draw for him.
    require(&principal, OperationKey::RecordAccountNameDisposition)?;

    // Trimmed on the way in for the reason the reading trims on the way out: the
    // string recorded against a document is the cell trimmed and otherwise
    // verbatim, and a statement carrying a stray space would be about a name no
    // item ever publishes.
    let printed = request.printed.trim();
    if printed.is_empty() {
        return Err(unprocessable(
            "printed",
            "the name as the document printed it",
            "nothing",
            "the name is the whole subject of this call: there is no account here \
             to identify it by",
        ));
    }
    let printed = printed.to_owned();

    let reason = match request.disposition {
        AccountNameDispositionDto::Mine => {
            return Err(unprocessable(
                "disposition",
                "not_mine or undecided",
                "mine",
                "that one of your accounts answers to this name is said by giving \
                 that account the identifier its source prints, which is what makes \
                 the statement lines resolve; a flag recorded here would resolve \
                 nothing",
            ));
        }
        AccountNameDispositionDto::NotMine => {
            let reason = request
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .ok_or_else(|| {
                    unprocessable(
                        "reason",
                        "a non-empty reason",
                        "nothing",
                        "a name ruled out without a reason is indistinguishable, a \
                         year later, from one nobody ever got round to — and the \
                         records printed under this one stay refused on the strength \
                         of it",
                    )
                })?
                .to_owned();
            state
                .services
                .store
                .decline_account_name(
                    principal.owner,
                    DeclinedAccountNameView {
                        printed: printed.clone(),
                        reason: reason.clone(),
                    },
                )
                .await?;
            Some(reason)
        }
        AccountNameDispositionDto::Undecided => {
            if request.reason.is_some() {
                return Err(unprocessable(
                    "reason",
                    "no reason",
                    "a reason",
                    "withdrawing a statement leaves nothing for a reason to explain",
                ));
            }
            state
                .services
                .store
                .withdraw_declined_account_name(principal.owner, printed.clone())
                .await?;
            None
        }
    };

    record_decision(
        &state,
        &principal,
        OperationKey::RecordAccountNameDisposition,
        printed.clone(),
        serde_json::json!({"printed": printed.clone(), "disposition": format!("{:?}", request.disposition)}),
        "set disposition to undecided for the same printed name",
    )
    .await?;
    Ok(Json(PrintedAccountNameDto {
        printed,
        disposition: request.disposition,
        reason,
    }))
}

/// Whether one of the owner's products still exists.
#[utoipa::path(
    get,
    path = "/v1/accounts/{id}/retirement",
    params(("id" = Uuid, Path, description = "Account identifier")),
    responses(
        (status = 200, description = "What the owner has said about this product", body = AccountRetirementDto),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn get_account_retirement(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<AccountRetirementDto>, ApiFailure> {
    let named = owned_account(&state, &principal, AccountId(id)).await?;
    let outcome = account_retirement(&state.services, &principal, named.id).await?;
    Ok(Json(account_retirement_dto(&named, &outcome)))
}

/// Record, or withdraw, the owner's statement that a product ceased to exist.
///
/// **The second axis, and the reason it is not the scope route.** A closed term
/// deposit must stay inside the contour: that is what keeps the interest it
/// paid counting as an earning and the movement that returned its balance
/// internal. Ruling it outside the perimeter instead — the call a client
/// reaches for first — removes the zero-balance row from the asset report by
/// destroying both of those answers. This route removes the row and changes no
/// figure: nothing here is ever read by contour classification.
///
/// Reversible under the same account key: an agent may record or withdraw it,
/// and the owner can review the actor recorded with the statement.
#[utoipa::path(
    post,
    path = "/v1/accounts/{id}/retirement",
    operation_id = RECORD_ACCOUNT_RETIREMENT_OPERATION_ID,
    params(("id" = Uuid, Path, description = "Account identifier")),
    request_body = RecordAccountRetirementRequest,
    responses(
        (status = 200, description = "Statement recorded or withdrawn", body = AccountRetirementDto),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 409, description = "A statement already stands, or none does to withdraw", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn record_account_retirement(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(request): ApiJson<RecordAccountRetirementRequest>,
) -> Result<Json<AccountRetirementDto>, ApiFailure> {
    require(&principal, OperationKey::RecordAccountRetirement)?;
    let named = owned_account(&state, &principal, AccountId(id)).await?;

    let outcome = match request.state {
        AccountRetirementStateDto::Retired => {
            let effective_on = request.effective_on.ok_or_else(|| {
                unprocessable(
                    "effective_on",
                    "the date the product ceased",
                    "nothing",
                    "a retirement without a date says nothing an asset snapshot can act on: \
                     the report it changes is taken as of a date, and the declaration has to \
                     answer at the same granularity",
                )
            })?;
            record_account_retirement_statement(&state.services, &principal, named.id, effective_on)
                .await?
        }
        AccountRetirementStateDto::InUse => {
            if request.effective_on.is_some() {
                return Err(unprocessable(
                    "effective_on",
                    "no date",
                    "a date",
                    "withdrawing the statement leaves nothing for a date to be the date of",
                ));
            }
            withdraw_account_retirement(&state.services, &principal, named.id).await?
        }
    };
    record_decision(
        &state,
        &principal,
        OperationKey::RecordAccountRetirement,
        named.id.inner().to_string(),
        serde_json::json!({"account": named.id.inner(), "state": format!("{:?}", request.state)}),
        "withdraw under the same account key",
    )
    .await?;
    Ok(Json(account_retirement_dto(&named, &outcome)))
}

/// The answer both routes above return.
///
/// Built here from the account the transport already resolved and the outcome
/// the scenario produced, so the title beside the identifier comes from the same
/// read that authorised the call rather than from a second one.
fn account_retirement_dto(
    account: &AccountView,
    outcome: &AccountRetirementOutcome,
) -> AccountRetirementDto {
    AccountRetirementDto {
        account: outcome.account.inner(),
        title: account.title.clone(),
        institution: account.institution.clone(),
        state: match outcome.effective_on {
            Some(_) => AccountRetirementStateDto::Retired,
            None => AccountRetirementStateDto::InUse,
        },
        effective_on: outcome.effective_on,
        revision: outcome.revision.0,
    }
}

/// Whether an account has been declared a mistake.
#[utoipa::path(
    get,
    path = "/v1/accounts/{id}/retraction",
    params(("id" = Uuid, Path, description = "Account identifier")),
    responses(
        (status = 200, description = "What has been said about this account", body = AccountRetractionDto),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn get_account_retraction(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<AccountRetractionDto>, ApiFailure> {
    let named = owned_account(&state, &principal, AccountId(id)).await?;
    let outcome = account_retraction(&state.services, &principal, named.id).await?;
    Ok(Json(account_retraction_dto(&named, &outcome)))
}

/// Record, or withdraw, the statement that an account should never have
/// existed (`iaam-o0oj`).
///
/// **The third axis, and the reason it is neither route above it.** A
/// retirement says a product existed and ended, and stays inside a contour on
/// purpose. A scope disposition says a product exists and the owner's reports
/// leave it out, on purpose, with a reason. This says there was no product: the
/// row is an artefact, not a fact about his money, and its consequence is the
/// one neither neighbour has — it clears the account from every report's
/// population outright, so there is nothing left there for either axis to say
/// about it.
///
/// **Refused while the account carries a business fact.** You cannot un-exist
/// a thing money moved through; see [`iaam_core::retraction::accept_retraction`].
///
/// **Authority is attribution, not a flat scope.** The owner may always
/// retract. An agent may retract only an account it declared itself —
/// `accounts.declared_by` (`iaam-7ffl`) is what makes that checkable, the same
/// doctrine `docs/api/conventions.md` §4.5-§4.7 apply to retracting a declared
/// import. The floor this route publishes is the general one every agent
/// reaches; the narrower, per-account rule is decided against the journal
/// inside the call, exactly as an import retraction's is.
#[utoipa::path(
    post,
    path = "/v1/accounts/{id}/retraction",
    operation_id = RECORD_ACCOUNT_RETRACTION_OPERATION_ID,
    params(("id" = Uuid, Path, description = "Account identifier")),
    request_body = RecordAccountRetractionRequest,
    responses(
        (status = 200, description = "Statement recorded or withdrawn", body = AccountRetractionDto),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 409, description = "A statement already stands, none does to withdraw, or the account carries a business fact", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read, or the caller did not declare this account", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn record_account_retraction(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(request): ApiJson<RecordAccountRetractionRequest>,
) -> Result<Json<AccountRetractionDto>, ApiFailure> {
    require(&principal, OperationKey::RetractAccount)?;
    let named = owned_account(&state, &principal, AccountId(id)).await?;

    let outcome = if request.retracted {
        record_account_retraction_statement(&state.services, &principal, named.id).await?
    } else {
        withdraw_account_retraction(&state.services, &principal, named.id).await?
    };
    record_decision(
        &state,
        &principal,
        OperationKey::RetractAccount,
        named.id.inner().to_string(),
        serde_json::json!({"account": named.id.inner(), "retracted": request.retracted}),
        "withdraw under the same account key",
    )
    .await?;
    Ok(Json(account_retraction_dto(&named, &outcome)))
}

/// The answer both routes above return.
///
/// Built here from the account the transport already resolved, for
/// [`account_retirement_dto`]'s own reason: the title beside the identifier
/// comes from the read that authorised the call rather than from a second one.
fn account_retraction_dto(
    account: &AccountView,
    outcome: &AccountRetractionOutcome,
) -> AccountRetractionDto {
    AccountRetractionDto {
        account: outcome.account.inner(),
        title: account.title.clone(),
        institution: account.institution.clone(),
        retracted: outcome.retracted,
    }
}

/// An account's stated transfer partners.
#[utoipa::path(
    get,
    path = "/v1/accounts/{id}/transfer-partners",
    params(("id" = Uuid, Path, description = "Account identifier")),
    responses(
        (status = 200, description = "The accounts money moves between this one and", body = AccountTransferPartnersDto),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn get_account_transfer_partners(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<AccountTransferPartnersDto>, ApiFailure> {
    let account = AccountId(id);
    owned_account(&state, &principal, account).await?;
    Ok(Json(
        account_transfer_partners_dto(&state, &principal, account).await?,
    ))
}

/// Record which of the owner's accounts money moves between this one and.
///
/// The route that makes the discovery item answerable. One transfer between two
/// institutions is printed twice, once by each side, and nothing in the rows
/// relates the two legs; the system may not decide the relationship for him,
/// because a relationship inferred from two amounts that happen to match is a
/// fabricated fact about his money. So he states it, and he states it before
/// the import rather than after, which is the order the queue now asks in.
#[utoipa::path(
    put,
    path = "/v1/accounts/{id}/transfer-partners",
    operation_id = RECORD_ACCOUNT_TRANSFER_PARTNERS_OPERATION_ID,
    params(("id" = Uuid, Path, description = "Account identifier")),
    request_body = RecordAccountTransferPartnersRequest,
    responses(
        (status = 200, description = "Statement recorded", body = AccountTransferPartnersDto),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn record_account_transfer_partners(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(request): ApiJson<RecordAccountTransferPartnersRequest>,
) -> Result<Json<AccountTransferPartnersDto>, ApiFailure> {
    // Transfer partners are a reversible statement: replacing the list is its
    // undo, so the same operation is available to an agent token.
    require(&principal, OperationKey::RecordAccountTransferPartners)?;
    let account = AccountId(id);
    let statement =
        validated_transfer_statement(&state, &principal, account, request.partners, "partners")
            .await?;

    state
        .services
        .store
        .record_account_transfer_statement(principal.owner, statement)
        .await?;

    record_decision(
        &state,
        &principal,
        OperationKey::RecordAccountTransferPartners,
        account.inner().to_string(),
        serde_json::json!({"account": account.inner()}),
        "replace the complete transfer-partner enumeration",
    )
    .await?;
    Ok(Json(
        account_transfer_partners_dto(&state, &principal, account).await?,
    ))
}

/// Record those statements for several accounts in one call.
///
/// Transport only, and the shape says so. The batch is one entry per account,
/// each carrying that account's whole enumeration, because the relation is not
/// what is being recorded — the closure is. Naming `B` inside `A`'s list
/// establishes that money moves between them and says nothing about whether `B`
/// also moves money with `C`; closing `B`'s question from `A`'s answer would
/// assert that `B` has no partners beyond those already named, which is a
/// fabricated fact about the owner's money. The completeness statement is
/// irreducible per account, so the count of statements cannot shrink. The count
/// of round trips can, and this is that.
///
/// Every check the single-account route makes is made here, by calling the same
/// function it calls, once per entry. A partial failure refuses everything: the
/// route the owner would otherwise have called twelve times refuses one bad call
/// outright, and a batch that wrote eleven and refused the twelfth would leave
/// him having said something he was saying all at once.
#[utoipa::path(
    put,
    path = "/v1/accounts/transfer-partners",
    operation_id = RECORD_ACCOUNT_TRANSFER_PARTNERS_BATCH_OPERATION_ID,
    request_body = RecordAccountTransferPartnersBatchRequest,
    responses(
        (status = 200, description = "Every statement recorded", body = AccountTransferPartnersBatchDto),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 404, description = "An account named in the batch does not exist or belongs to someone else; nothing was recorded", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn record_account_transfer_partners_batch(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<RecordAccountTransferPartnersBatchRequest>,
) -> Result<Json<AccountTransferPartnersBatchDto>, ApiFailure> {
    require(&principal, OperationKey::RecordAccountTransferPartners)?;

    let mut accounts: Vec<AccountId> = Vec::with_capacity(request.statements.len());
    let mut statements = Vec::with_capacity(request.statements.len());
    for (index, entry) in request.statements.into_iter().enumerate() {
        let account = AccountId(entry.account);
        // Two enumerations for one account cannot both be the complete one, and
        // last-write-wins would discard a statement the owner made without
        // telling him which.
        if accounts.contains(&account) {
            return Err(unprocessable(
                &format!("/statements/{index}/account"),
                "an account named at most once in the batch",
                &format!("a second statement for account {}", account.inner()),
                "an account's transfer partners are one complete enumeration, and a batch naming \
                 the same account twice does not say which of the two is it",
            ));
        }
        accounts.push(account);
        statements.push(
            validated_transfer_statement(
                &state,
                &principal,
                account,
                entry.partners,
                &format!("/statements/{index}/partners"),
            )
            .await?,
        );
    }

    // Nothing is written until every entry has passed, and then all of it is
    // written in one transaction: validation refuses a bad batch before the
    // first row, and the store's batch method keeps a failure below this layer
    // from leaving half the statements behind.
    state
        .services
        .store
        .record_account_transfer_statements(principal.owner, statements)
        .await?;

    for account in &accounts {
        record_decision(
            &state,
            &principal,
            OperationKey::RecordAccountTransferPartners,
            account.inner().to_string(),
            serde_json::json!({"account": account.inner()}),
            "replace the complete transfer-partner enumeration",
        )
        .await?;
    }
    let mut recorded = Vec::with_capacity(accounts.len());
    for account in accounts {
        recorded.push(account_transfer_partners_dto(&state, &principal, account).await?);
    }
    Ok(Json(AccountTransferPartnersBatchDto {
        statements: recorded,
    }))
}

/// The checks that stand between a request and a recorded transfer statement.
///
/// One function, called by the single-account route and once per entry by the
/// batch, so that the two cannot drift into accepting different things. The
/// `field` is the only thing that varies: it names `partners` for the single
/// form and the JSON pointer of the offending entry for the batch, and it
/// changes what the refusal points at, never what is refused.
///
/// An account the owner does not hold — in either position — leaves through
/// [`owned_account`]'s `404`, unchanged by the batching. A batch is a cheaper
/// way to make the same twelve calls, and a caller must be able to read the
/// answer the same way whichever way it made them.
async fn validated_transfer_statement(
    state: &ServerState,
    principal: &Principal,
    account: AccountId,
    named: Vec<Uuid>,
    field: &str,
) -> Result<AccountTransferStatementView, ApiFailure> {
    owned_account(state, principal, account).await?;

    let mut partners = Vec::with_capacity(named.len());
    for partner in named {
        let partner = AccountId(partner);
        if partner == account {
            return Err(unprocessable(
                field,
                "the owner's other accounts",
                "the account itself",
                "a transfer has two sides, and an account is not the other side of itself",
            ));
        }
        // Refused rather than ignored: a named account that does not exist is a
        // mistake in the statement, and silently dropping it would record a
        // statement the owner did not make.
        owned_account(state, principal, partner).await?;
        if !partners.contains(&partner) {
            partners.push(partner);
        }
    }

    Ok(AccountTransferStatementView { account, partners })
}

/// Withdraw the statement, returning the account to awaiting a decision.
#[utoipa::path(
    delete,
    path = "/v1/accounts/{id}/transfer-partners",
    params(("id" = Uuid, Path, description = "Account identifier")),
    responses(
        (status = 200, description = "Statement withdrawn", body = AccountTransferPartnersDto),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 404, description = "Account does not exist or belongs to someone else", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn clear_account_transfer_partners(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<AccountTransferPartnersDto>, ApiFailure> {
    require(&principal, OperationKey::RecordAccountTransferPartners)?;
    let account = AccountId(id);
    owned_account(&state, &principal, account).await?;
    state
        .services
        .store
        .clear_account_transfer_statement(principal.owner, account)
        .await?;
    record_decision(
        &state,
        &principal,
        OperationKey::RecordAccountTransferPartners,
        account.inner().to_string(),
        serde_json::json!({"account": account.inner(), "disposition": "undecided"}),
        "record the complete transfer-partner enumeration again",
    )
    .await?;
    Ok(Json(
        account_transfer_partners_dto(&state, &principal, account).await?,
    ))
}

/// Read the statement back, distinguishing «none» from «not said».
async fn account_transfer_partners_dto(
    state: &ServerState,
    principal: &Principal,
    account: AccountId,
) -> Result<AccountTransferPartnersDto, ApiFailure> {
    let statements = state
        .services
        .store
        .list_account_transfer_statements(principal.owner)
        .await?;
    let stated = statements
        .iter()
        .find(|statement| statement.account == account);
    Ok(AccountTransferPartnersDto {
        account: account.inner(),
        stated: stated.is_some(),
        partners: stated
            .map(|statement| {
                statement
                    .partners
                    .iter()
                    .map(|partner| partner.inner())
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Refuse an account identifier the owner does not hold.
///
/// A missing account and someone else's return the same `404` for the reason
/// token revocation does: a different answer would tell an outsider that such a
/// record exists (§14).
async fn owned_account(
    state: &ServerState,
    principal: &Principal,
    account: AccountId,
) -> Result<AccountView, ApiFailure> {
    let accounts = state.services.store.list_accounts(principal.owner).await?;
    accounts
        .into_iter()
        .find(|held| held.id == account)
        .ok_or_else(|| {
            ApiFailure::new(
                StatusCode::NOT_FOUND,
                ApiError::simple(
                    "not_found",
                    format!("not found: account {}", account.inner()),
                ),
            )
        })
}

/// Read the disposition back from the two places that hold one.
async fn account_scope_dto(
    state: &ServerState,
    principal: &Principal,
    account: &AccountView,
) -> Result<AccountScopeDto, ApiFailure> {
    let id = account.id;
    let contours = state.services.store.list_contours(principal.owner).await?;
    let exclusions = state
        .services
        .store
        .list_account_scope_exclusions(principal.owner)
        .await?;
    let naming: Vec<Uuid> = contours
        .iter()
        .filter(|contour| contour.accounts.contains(&id))
        .map(|contour| contour.id.0)
        .collect();
    let (disposition, reason) = match account_scope(id, &contours, &exclusions) {
        AccountScope::Inside => (AccountScopeDispositionDto::Inside, None),
        AccountScope::Outside => (
            AccountScopeDispositionDto::Outside,
            exclusions
                .iter()
                .find(|exclusion| exclusion.account == id)
                .map(|exclusion| exclusion.reason.clone()),
        ),
        AccountScope::Undecided => (AccountScopeDispositionDto::Undecided, None),
    };
    Ok(AccountScopeDto {
        account: id.inner(),
        title: account.title.clone(),
        institution: account.institution.clone(),
        disposition,
        reason,
        contours: naming,
    })
}

fn unprocessable(field: &str, expected: &str, actual: &str, message: &str) -> ApiFailure {
    ApiFailure::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        ApiError::simple("invalid_request", message)
            .about(field)
            .expecting(expected)
            .receiving(actual),
    )
}

/// List of broker access entries.
///
/// Revoked entries are also shown: «when the system stopped contacting
/// the broker» is a question that needs answering. An active entry
/// differs from a revoked one by the `revoked_at` field.
#[utoipa::path(
    get,
    path = "/v1/broker-access",
    responses(
        (status = 200, description = "Owner's broker access entries", body = Vec<BrokerAccessDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 503, description = "Broker access encryption is not configured", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_broker_access(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Vec<BrokerAccessDto>>, ApiFailure> {
    require_admin(&principal)?;
    let access = state.services.broker.list_access(principal.owner).await?;
    Ok(Json(
        access
            .into_iter()
            .map(BrokerAccessDto::from_domain)
            .collect(),
    ))
}

/// Revoking broker access.
#[utoipa::path(
    delete,
    path = "/v1/broker-access/{id}",
    params(("id" = Uuid, Path, description = "Identifier of the created access entry")),
    responses(
        (status = 204, description = "Access revoked"),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 503, description = "Broker access encryption is not configured", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn revoke_broker_access(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<StatusCode, ApiFailure> {
    require_admin(&principal)?;
    state
        .services
        .broker
        .revoke_access(principal.owner, id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Token issuance.
///
/// The token is shown **once only**: only its hash remains in the database,
/// so it cannot be shown again (§14).
#[utoipa::path(
    post,
    path = "/v1/tokens",
    request_body = CreateTokenRequest,
    responses(
        (status = 201, description = "Token issued and shown once only", body = IssuedTokenDto),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 422, description = "The owner scope cannot be issued via the API", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_token(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<CreateTokenRequest>,
) -> Result<(StatusCode, Json<IssuedTokenDto>), ApiFailure> {
    require_admin(&principal)?;
    let scope = match request.scope {
        // Full-access tokens cannot be issued via the API: the owner is created
        // with `iaam claim --label <label>`. Otherwise, a stolen owner token
        // could immediately be replicated into indistinguishable copies,
        // and revoking the original would change nothing.
        TokenScopeDto::Owner => {
            return Err(ApiFailure::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                ApiError::simple(
                    "invalid_request",
                    "an owner token cannot be issued via the API: the owner is created with \
                     `iaam claim --label <label>`",
                )
                .about("scope")
                .expecting("agent or read_only")
                .receiving("owner")
                // The two scopes a token may be issued with, as values: the
                // sentence beside them says the same thing, and a caller
                // retrying should not have to split it on the word "or".
                .admitting(vec![
                    InputAlternativeDto {
                        value: "agent".to_owned(),
                        requires: Vec::new(),
                        consequence: None,
                    },
                    InputAlternativeDto {
                        value: "read_only".to_owned(),
                        requires: Vec::new(),
                        consequence: None,
                    },
                ]),
            ));
        }
        TokenScopeDto::Agent => Scope::Agent,
        TokenScopeDto::ReadOnly => Scope::ReadOnly,
    };
    let issued = state
        .services
        .tokens
        .issue_token(principal.owner, request.label, scope)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(IssuedTokenDto::from_domain(issued)),
    ))
}

/// List of issued tokens.
///
/// Neither tokens nor their hashes are, or can be, included in the response: the hash is all
/// that needs to be supplied in a lookup request for the system to accept
/// the bearer as authenticated. Revoked tokens are shown: «when the token stopped
/// granting access» is a question that needs an answer.
#[utoipa::path(
    get,
    path = "/v1/tokens",
    responses(
        (status = 200, description = "Owner's tokens", body = Vec<TokenDto>),
        (status = 403, description = "Insufficient privileges", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_tokens(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Vec<TokenDto>>, ApiFailure> {
    require_admin(&principal)?;
    let tokens = state.services.tokens.list_tokens(principal.owner).await?;
    Ok(Json(
        tokens.into_iter().map(TokenDto::from_domain).collect(),
    ))
}

/// Token revocation.
///
/// A missing token and one belonging to another owner deliberately return the same `404`: different
/// responses would reveal to an outsider that such a record exists (§14).
#[utoipa::path(
    delete,
    path = "/v1/tokens/{id}",
    params(("id" = Uuid, Path, description = "Identifier of the issued token")),
    responses(
        (status = 204, description = "Token revoked"),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 404, description = "Token does not exist or belongs to someone else", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn revoke_token(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<StatusCode, ApiFailure> {
    require_admin(&principal)?;
    state
        .services
        .tokens
        .revoke_token(principal.owner, id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Create a contour.
///
/// This route creates a contour and nothing else. It used to do two jobs — create
/// one, and add a version to one — chosen by whether the body carried a `contour`
/// field, so the destructive reading was the one an omission gave you. An agent
/// that had drawn a perimeter for one bank called it again for the second and was
/// given a second perimeter holding that bank alone: every operation recorded,
/// every verdict positive, and the report over the newer contour showing one
/// bank. Adding a version is now `POST /v1/contours/{contour}/versions`, which
/// cannot create anything because it has nothing to create from.
///
/// Repeating the call with the same intent — the same title and the same
/// composition — is a replay of that intent and not a second perimeter: it
/// answers `200` with `created: false` and the contour that already says it. An
/// agent retrying a call it is not sure landed is the ordinary case, and a
/// perimeter is not a thing to acquire twice by accident.
#[utoipa::path(
    post,
    path = "/v1/contours",
    operation_id = CREATE_CONTOUR_VERSION_OPERATION_ID,
    request_body = CreateContourVersionRequest,
    responses(
        (status = 201, description = "Contour created", body = ContourVersionDto),
        (status = 200, description = "The same intent was already recorded; nothing was written", body = ContourVersionDto),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read, or it named a contour", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn create_contour_version(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<CreateContourVersionRequest>,
) -> Result<(StatusCode, Json<ContourVersionDto>), ApiFailure> {
    require(&principal, OperationKey::CreateContour)?;
    // Refused rather than ignored. Ignoring it would leave every client still
    // sending the field creating perimeters it did not ask for, and saying
    // nothing — which is the defect, only quieter.
    if request.contour.is_some() {
        return Err(unprocessable(
            "contour",
            "no contour identifier",
            "a contour identifier",
            "this route creates a contour; to add a version to one that exists, \
             call POST /v1/contours/{contour}/versions",
        ));
    }
    let accounts = bounded_composition(&request.accounts)?;

    // A replay of the same intent, not a second perimeter.
    let existing = state.services.store.list_contours(principal.owner).await?;
    if let Some(already) = existing
        .iter()
        .find(|contour| contour.title == request.title && same_composition(contour, &accounts))
    {
        return Ok((StatusCode::OK, Json(contour_version_dto(already, false))));
    }

    let contour = ContourId(Uuid::new_v4());
    let version = ContourVersion(1);
    state
        .services
        .store
        .insert_contour_version(
            principal.owner,
            ContourDefinition::new(contour, version, accounts.clone()),
            request.title.clone(),
            accounts.clone(),
        )
        .await?;

    record_decision(
        &state,
        &principal,
        OperationKey::CreateContour,
        contour.0.to_string(),
        serde_json::json!({"contour": contour.0, "version": version.0}),
        "add a later version to replace the contour's composition",
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(ContourVersionDto {
            contour: contour.0,
            version: version.0,
            title: request.title,
            accounts: accounts.iter().map(|id| id.inner()).collect(),
            created: true,
        }),
    ))
}

/// Add a version to a contour that exists.
///
/// The contour is named by the path, so there is no field whose absence could be
/// read as «make me a new one» — which is the whole point of the split. This is
/// the act an owner wants when a second bank's account has to come inside the
/// perimeter he already has, and until it existed the only route the API offered
/// him created a second one.
///
/// The composition is written whole. Sending only the account being added would
/// drop every existing member, so the request carries the membership the contour
/// is to have from this version onwards.
#[utoipa::path(
    post,
    path = "/v1/contours/{contour}/versions",
    operation_id = ADD_CONTOUR_VERSION_OPERATION_ID,
    params(("contour" = Uuid, Path, description = "Contour identifier")),
    request_body = AddContourVersionRequest,
    responses(
        (status = 201, description = "Version created", body = ContourVersionDto),
        (status = 200, description = "The contour already holds this composition; nothing was written", body = ContourVersionDto),
        (status = 403, description = "Insufficient privileges", body = ApiError),
        (status = 404, description = "Contour does not exist or belongs to someone else", body = ApiError),
        (status = 409, description = "The contour moved past the version the caller named", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn add_contour_version(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(request): ApiJson<AddContourVersionRequest>,
) -> Result<(StatusCode, Json<ContourVersionDto>), ApiFailure> {
    require(&principal, OperationKey::AddContourVersion)?;
    let (current, _) = owned_contour(&state, &principal, ContourId(id)).await?;

    // The precondition, checked before anything is read out of the body: a
    // caller that reasoned from a version someone has since replaced would not
    // merge with that writer, it would discard them, and it cannot tell from the
    // result which happened.
    if let Some(expected) = request.expected_version
        && expected != current.version.0
    {
        return Err(ApiFailure::new(
            StatusCode::CONFLICT,
            ApiError::simple(
                "version_conflict",
                "the contour has moved on since the version this request names; read it back \
                 and decide the composition again",
            )
            .about("expected_version")
            .expecting(current.version.0.to_string())
            .receiving(expected.to_string()),
        ));
    }

    let accounts = bounded_composition(&request.accounts)?;
    // The title the contour already carries, unless the caller renames it. The
    // owner is asked for the judgement, never for a name he has already given.
    let title = request.title.unwrap_or_else(|| current.title.clone());

    // Nothing to record. An identical version is not history, it is noise, and a
    // retried call must not push the version the owner's reports cite forward.
    if title == current.title && same_composition(&current, &accounts) {
        return Ok((StatusCode::OK, Json(contour_version_dto(&current, false))));
    }

    let version = ContourVersion(current.version.0.saturating_add(1));
    state
        .services
        .store
        .insert_contour_version(
            principal.owner,
            ContourDefinition::new(current.id, version, accounts.clone()),
            title.clone(),
            accounts.clone(),
        )
        .await?;

    record_decision(
        &state,
        &principal,
        OperationKey::AddContourVersion,
        format!("{}:{}", current.id.0, version.0),
        serde_json::json!({"contour": current.id.0, "version": version.0}),
        "add another version to replace this composition",
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(ContourVersionDto {
            contour: current.id.0,
            version: version.0,
            title,
            accounts: accounts.iter().map(|id| id.inner()).collect(),
            // Versioning creates no contour. The field is not decoration here:
            // it is what tells a caller which of the two acts it performed.
            created: false,
        }),
    ))
}

/// The owner's contours, each at its current version, and which of them his
/// reports are about.
///
/// The composition was write-only over HTTP, so an import skill had to be handed
/// the perimeter as run-time input and had no way to check it against what the
/// system believes. This is a view of the same composition the write routes
/// build — derived from it, never a second copy.
///
/// **The declaration is published beside the list and not in it.** Which contour
/// the reports are about is a fact about the whole list: no contour row can
/// carry it, and an owner who has declared none has to be told exactly that
/// rather than left to infer it from rows that say nothing about it (§1.4a). So
/// the answer is an object, and `default_contour` is present and `null` when
/// nothing is declared.
///
/// **What a caller does with it is name it.** This is the response a caller
/// reads to decide which contour its report request should carry; the request
/// still carries one, and no report reads the declaration.
#[utoipa::path(
    get,
    path = "/v1/contours",
    operation_id = "list_contours",
    responses(
        (status = 200, description = "Owner's contours, and the reporting default", body = ContourListDto),
        (status = 401, description = "Authentication required", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_contours(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<ContourListDto>, ApiFailure> {
    let contours = state.services.store.list_contours(principal.owner).await?;
    let default_contour = state
        .services
        .store
        .report_default_contour(principal.owner)
        .await?;
    Ok(Json(contour_list_dto(default_contour, &contours)))
}

/// Declare which contour the owner's reports are about (`iaam-14is`).
///
/// **The answer the collision had no way to give.** `GET /v1/contours` can hold
/// two contours with one title and different compositions, and every report is
/// taken by contour identifier, so a caller that asked about the wrong one got a
/// different figure over a different perimeter and nothing in the answer said
/// so. The field report's agent picked the higher-versioned, wider one, which is
/// exactly the guess this route replaces with the owner's statement.
///
/// **A statement a caller reads, not a substitution the server performs.** No
/// report route changed and none of them reads this declaration: `contour` is
/// still required on the reports that take one, and a request that omits it is
/// refused exactly as before. What a caller does with the declaration is read it
/// from the contour list and then name that contour in its report request, which
/// is what it always had to do — with the difference that it now has something
/// to decide with.
///
/// **Not an exclusive perimeter.** A report request naming another contour keeps
/// taking that contour and computes exactly what it computed before; this says
/// nothing about the reports that take an account instead, reconciliation among
/// them.
///
/// **It follows the contour and not a version of it.** An omitted version
/// already means the latest, and a later version replaces the composition, so
/// pinning a designation to a version would leave a caller that names it
/// computing over a perimeter the owner had deliberately widened. Nothing here
/// promises frozen membership, a date-dependent one, coverage of every account,
/// or that a report is ready — a caller that needs two reports to be comparable
/// keeps the `(contour, version)` pair each answer publishes.
///
/// **Declaring the contour already declared is not a failure and writes
/// nothing.** A caller may restate it, and may replace it with another contour;
/// withdrawal is the route beside this one.
///
/// **Authority is attribution, not prohibition.** The owner's answer is relayed
/// by whoever he told, and the same floor reaches this call as reaches creating
/// a contour or restating a scope decision. What keeps it honest is
/// `decision_history`: it names who declared it, so a declaration an agent got
/// wrong is findable and withdrawable rather than prevented.
#[utoipa::path(
    put,
    path = "/v1/report-default-contour",
    operation_id = DECLARE_REPORT_DEFAULT_CONTOUR_OPERATION_ID,
    request_body = DeclareReportDefaultContourRequest,
    responses(
        (status = 200, description = "The contours, and the default now standing", body = ContourListDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Contour does not exist or belongs to someone else", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "The contour covers no account", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn declare_report_default_contour(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<DeclareReportDefaultContourRequest>,
) -> Result<Json<ContourListDto>, ApiFailure> {
    // Not an `OperationKey` — see `WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY` above:
    // an optional default is not work the queue may raise, and this route is
    // the other half of that entry's reason. So the floor is read here rather
    // than resolved from a key, exactly as `require_submit` exists for, and by
    // the predicate an agent-floor key publishes — `Scope::Agent` admits
    // `may_submit` and nothing else — so the two cannot answer «may an agent do
    // this» differently.
    require_submit(&principal)?;
    let (declared, contours) =
        owned_contour(&state, &principal, ContourId(request.contour)).await?;

    // A contour standing at a version with no members is not one a report may
    // be computed over: an answer over no accounts is a confident answer about
    // nothing. `bounded_composition` refuses an empty composition on the way in,
    // but a version can reach the store empty below the HTTP boundary and
    // through a bundle restore, so the composition is read here rather than
    // assumed.
    if declared.accounts.is_empty() {
        return Err(unprocessable(
            "contour",
            "a contour whose current version names at least one account",
            &format!("contour {} covers no account", declared.id.0),
            "a declaration is read by a caller and then named in a report request, \
             so declaring a contour that covers nothing publishes a name that leads \
             to no answer: give it a composition, or declare one that has",
        ));
    }

    // The act is recorded only when it happened. Declaring the contour already
    // declared changes nothing, and an owner's review that carried an entry for
    // every repeat would describe acts that never took place.
    if state
        .services
        .store
        .record_report_default_contour(principal.owner, declared.id)
        .await?
    {
        record_decision_named(
            &state,
            &principal,
            DECLARE_REPORT_DEFAULT_CONTOUR_OPERATION_ID,
            declared.id.0.to_string(),
            serde_json::json!({"report_default": declared.id.0}),
            "withdrawn by DELETE /v1/report-default-contour",
        )
        .await?;
    }

    Ok(Json(contour_list_dto(Some(declared.id), &contours)))
}

/// Withdraw the declaration, leaving the owner's reports with nothing declared.
///
/// **The other half of the act above, and the whole of its undo.** A declaration
/// the owner has changed his mind about, or one an agent got wrong, is reversed
/// here rather than overwritten: after it, a caller reading the contour list is
/// told that nothing is declared, which is the state an instance nobody has
/// declared one in is in. Withdrawing when nothing stands is not a failure and
/// writes nothing.
///
/// **An unusable declaration is not an undeclared one.** If the declared contour
/// later stands at a version covering no account, this route is not the answer
/// it produces: the declaration stands, and a caller that reads it and names
/// that contour gets whatever a report over an empty perimeter gives — this
/// route does not clear it, another contour is not substituted for it, and an
/// older version of it is not resurrected. The owner replaces it or withdraws
/// it, deliberately.
#[utoipa::path(
    delete,
    path = "/v1/report-default-contour",
    operation_id = WITHDRAW_REPORT_DEFAULT_CONTOUR_OPERATION_ID,
    responses(
        (status = 200, description = "The contours, and the default now standing", body = ContourListDto),
        (status = 403, description = "Insufficient permissions", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn withdraw_report_default_contour(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<ContourListDto>, ApiFailure> {
    require_submit(&principal)?;
    if let Some(withdrawn) = state
        .services
        .store
        .withdraw_report_default_contour(principal.owner)
        .await?
    {
        record_decision_named(
            &state,
            &principal,
            WITHDRAW_REPORT_DEFAULT_CONTOUR_OPERATION_ID,
            withdrawn.0.to_string(),
            serde_json::json!({"report_default": null}),
            "restated by PUT /v1/report-default-contour",
        )
        .await?;
    }
    let contours = state.services.store.list_contours(principal.owner).await?;
    Ok(Json(contour_list_dto(None, &contours)))
}

fn parse_period_param(raw: &str) -> Result<iaam_core::period_close::Period, ApiFailure> {
    iaam_core::period_close::Period::parse(raw).map_err(|err| {
        iaam_app::error::AppError::Invalid {
            field: "period".into(),
            expected: "YYYY-MM".into(),
            actual: err.to_string(),
        }
        .into()
    })
}

/// Lists closed calendar months for a contour, newest first (ALX-5813).
#[utoipa::path(
    get,
    path = "/v1/contours/{contour}/periods",
    operation_id = "list_closed_periods",
    params(("contour" = Uuid, Path, description = "Contour identifier")),
    responses(
        (status = 200, description = "Closed periods for this contour", body = Vec<ClosedPeriodDto>),
        (status = 404, description = "Contour does not exist or belongs to someone else", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_closed_periods(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(contour): ApiPath<Uuid>,
) -> Result<Json<Vec<ClosedPeriodDto>>, ApiFailure> {
    let closed = iaam_app::scenarios::period_close::list_closed_periods(
        &state.services,
        &principal,
        ContourId(contour),
    )
    .await?;
    Ok(Json(
        closed
            .iter()
            .map(crate::dto::ClosedPeriodDto::from_domain)
            .collect(),
    ))
}

/// Checks period-close readiness and returns blockers for all three gates (ALX-5813).
#[utoipa::path(
    get,
    path = "/v1/contours/{contour}/periods/{period}/close",
    operation_id = "get_period_close_status",
    params(
        ("contour" = Uuid, Path, description = "Contour identifier"),
        ("period" = String, Path, description = "Calendar month as YYYY-MM")
    ),
    responses(
        (status = 200, description = "Period-close readiness and structured blockers", body = PeriodCloseStatusDto),
        (status = 404, description = "Contour does not exist or belongs to someone else", body = ApiError),
        (status = 422, description = "Invalid period format", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn get_period_close_status(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((contour, period_raw)): ApiPath<(Uuid, String)>,
) -> Result<Json<PeriodCloseStatusDto>, ApiFailure> {
    let period = parse_period_param(&period_raw)?;
    let status = iaam_app::scenarios::period_close::period_close_status(
        &state.services,
        &principal,
        ContourId(contour),
        period,
    )
    .await?;
    Ok(Json(crate::dto::PeriodCloseStatusDto::from_domain(&status)))
}

/// Closes a contour's calendar month if all three hard gates pass (ALX-5813).
#[utoipa::path(
    post,
    path = "/v1/contours/{contour}/periods/{period}/close",
    operation_id = "close_period",
    params(
        ("contour" = Uuid, Path, description = "Contour identifier"),
        ("period" = String, Path, description = "Calendar month as YYYY-MM")
    ),
    request_body = ClosePeriodRequest,
    responses(
        (status = 200, description = "Period closed", body = PeriodCloseStatusDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Contour does not exist or belongs to someone else", body = ApiError),
        (status = 409, description = "Period is blocked by open gates or already closed", body = PeriodCloseStatusDto),
        (status = 422, description = "Invalid period format or request body", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn close_period(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((contour, period_raw)): ApiPath<(Uuid, String)>,
    ApiJson(body): ApiJson<crate::dto::ClosePeriodRequest>,
) -> Result<(StatusCode, Json<PeriodCloseStatusDto>), ApiFailure> {
    require_submit(&principal)?;
    let period = parse_period_param(&period_raw)?;
    let outcome = iaam_app::scenarios::period_close::close_period(
        &state.services,
        &principal,
        ContourId(contour),
        period,
        body.note,
    )
    .await?;
    match outcome {
        iaam_app::scenarios::period_close::ClosePeriodOutcome::Closed(status) => Ok((
            StatusCode::OK,
            Json(crate::dto::PeriodCloseStatusDto::from_domain(&status)),
        )),
        iaam_app::scenarios::period_close::ClosePeriodOutcome::Blocked(status)
        | iaam_app::scenarios::period_close::ClosePeriodOutcome::AlreadyClosed(status) => Ok((
            StatusCode::CONFLICT,
            Json(crate::dto::PeriodCloseStatusDto::from_domain(&status)),
        )),
    }
}

/// Lists no-activity confirmations for a contour and calendar month (ALX-5813).
#[utoipa::path(
    get,
    path = "/v1/contours/{contour}/periods/{period}/no-activity",
    operation_id = "list_no_activity_confirmations",
    params(
        ("contour" = Uuid, Path, description = "Contour identifier"),
        ("period" = String, Path, description = "Calendar month as YYYY-MM")
    ),
    responses(
        (status = 200, description = "Recorded no-activity confirmations", body = Vec<NoActivityConfirmationDto>),
        (status = 404, description = "Contour does not exist or belongs to someone else", body = ApiError),
        (status = 422, description = "Invalid period format", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_no_activity_confirmations(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((contour, period_raw)): ApiPath<(Uuid, String)>,
) -> Result<Json<Vec<NoActivityConfirmationDto>>, ApiFailure> {
    let period = parse_period_param(&period_raw)?;
    let items = iaam_app::scenarios::period_close::list_no_activity_confirmations(
        &state.services,
        &principal,
        ContourId(contour),
        period,
    )
    .await?;
    Ok(Json(
        items
            .iter()
            .map(crate::dto::NoActivityConfirmationDto::from_domain)
            .collect(),
    ))
}

/// Confirms an account had no operations for the remainder of the month (ALX-5813).
#[utoipa::path(
    put,
    path = "/v1/contours/{contour}/periods/{period}/no-activity/{account}",
    operation_id = "record_no_activity_confirmation",
    params(
        ("contour" = Uuid, Path, description = "Contour identifier"),
        ("period" = String, Path, description = "Calendar month as YYYY-MM"),
        ("account" = Uuid, Path, description = "Account identifier")
    ),
    request_body = RecordNoActivityRequest,
    responses(
        (status = 200, description = "Confirmation recorded", body = NoActivityConfirmationDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Contour does not exist or belongs to someone else", body = ApiError),
        (status = 409, description = "Period is already closed", body = ApiError),
        (status = 422, description = "Invalid period or account not in contour", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn record_no_activity_confirmation(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((contour, period_raw, account)): ApiPath<(Uuid, String, Uuid)>,
    ApiJson(body): ApiJson<crate::dto::RecordNoActivityRequest>,
) -> Result<Json<NoActivityConfirmationDto>, ApiFailure> {
    require_submit(&principal)?;
    let period = parse_period_param(&period_raw)?;
    let confirmation = iaam_app::scenarios::period_close::record_no_activity_confirmation(
        &state.services,
        &principal,
        ContourId(contour),
        AccountId(account),
        period,
        body.note,
    )
    .await?;
    Ok(Json(crate::dto::NoActivityConfirmationDto::from_domain(
        &confirmation,
    )))
}

/// Revokes a no-activity confirmation for an account and calendar month (ALX-5813).
#[utoipa::path(
    delete,
    path = "/v1/contours/{contour}/periods/{period}/no-activity/{account}",
    operation_id = "revoke_no_activity_confirmation",
    params(
        ("contour" = Uuid, Path, description = "Contour identifier"),
        ("period" = String, Path, description = "Calendar month as YYYY-MM"),
        ("account" = Uuid, Path, description = "Account identifier")
    ),
    responses(
        (status = 204, description = "Confirmation revoked or absent"),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "Contour does not exist or belongs to someone else", body = ApiError),
        (status = 409, description = "Period is already closed", body = ApiError),
        (status = 422, description = "Invalid period format", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn revoke_no_activity_confirmation(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((contour, period_raw, account)): ApiPath<(Uuid, String, Uuid)>,
) -> Result<StatusCode, ApiFailure> {
    require_submit(&principal)?;
    let period = parse_period_param(&period_raw)?;
    iaam_app::scenarios::period_close::revoke_no_activity_confirmation(
        &state.services,
        &principal,
        ContourId(contour),
        AccountId(account),
        period,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// One contour, with the composition its current version names.
#[utoipa::path(
    get,
    path = "/v1/contours/{contour}",
    operation_id = "get_contour",
    params(("contour" = Uuid, Path, description = "Contour identifier")),
    responses(
        (status = 200, description = "The contour and its composition", body = ContourDto),
        (status = 404, description = "Contour does not exist or belongs to someone else", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn get_contour(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ContourDto>, ApiFailure> {
    let (contour, all_contours) = owned_contour(&state, &principal, ContourId(id)).await?;
    Ok(Json(contour_dto(&contour, &all_contours)))
}

/// Refuse a contour identifier the owner does not hold.
///
/// A missing contour and someone else's return the same `404`, for the reason
/// `owned_account` does: a different answer would tell an outsider that such a
/// record exists (§14).
async fn owned_contour(
    state: &ServerState,
    principal: &Principal,
    contour: ContourId,
) -> Result<(ContourView, Vec<ContourView>), ApiFailure> {
    let contours = state.services.store.list_contours(principal.owner).await?;
    let contour = contours
        .iter()
        .find(|held| held.id == contour)
        .cloned()
        .ok_or_else(|| {
            ApiFailure::new(
                StatusCode::NOT_FOUND,
                ApiError::simple("not_found", format!("not found: contour {}", contour.0)),
            )
        })?;
    Ok((contour, contours))
}

/// The membership a contour version may be given.
///
/// A contour with no accounts has no boundary, and a report over one would be a
/// confident answer about nothing.
fn bounded_composition(accounts: &[Uuid]) -> Result<Vec<AccountId>, ApiFailure> {
    if accounts.is_empty() {
        return Err(ApiFailure::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::simple(
                "invalid_request",
                "a contour with no accounts has no boundary",
            )
            .about("accounts")
            .expecting("at least one account")
            .receiving("empty list"),
        ));
    }
    Ok(accounts.iter().copied().map(AccountId).collect())
}

/// Whether a contour already covers exactly this set of accounts.
///
/// Compared as a set: a composition is which accounts are inside, and neither
/// the order they were listed in nor a repetition changes that.
fn same_composition(contour: &ContourView, accounts: &[AccountId]) -> bool {
    let held: BTreeSet<AccountId> = contour.accounts.iter().copied().collect();
    let asked: BTreeSet<AccountId> = accounts.iter().copied().collect();
    held == asked
}

fn contour_dto(contour: &ContourView, all_contours: &[ContourView]) -> ContourDto {
    ContourDto {
        contour: contour.id.0,
        title: contour.title.clone(),
        version: contour.version.0,
        accounts: contour.accounts.iter().map(|id| id.inner()).collect(),
        same_title_contours: all_contours
            .iter()
            .filter(|other| other.id != contour.id && other.title == contour.title)
            .map(|other| other.id.0)
            .collect(),
    }
}

/// The answer both contour-list routes give: the contours, and the declaration.
///
/// Built in one place so that reading the list, declaring a default and
/// withdrawing one cannot answer with three shapes. `default_contour` is the
/// declaration the call leaves standing — the contour it declared, or `None`
/// after a withdrawal — beside the list the call itself read, which is one
/// statement of that list within one response rather than a second read that
/// could come to disagree with the first.
fn contour_list_dto(
    default_contour: Option<ContourId>,
    contours: &[ContourView],
) -> ContourListDto {
    ContourListDto {
        contours: contours
            .iter()
            .map(|contour| contour_dto(contour, contours))
            .collect(),
        default_contour: default_contour.map(|contour| contour.0),
    }
}

/// The answer for a call that wrote nothing: the contour as it already stands.
fn contour_version_dto(contour: &ContourView, created: bool) -> ContourVersionDto {
    ContourVersionDto {
        contour: contour.id.0,
        version: contour.version.0,
        title: contour.title.clone(),
        accounts: contour.accounts.iter().map(|id| id.inner()).collect(),
        created,
    }
}

/// Operation ingestion.
///
/// Use this conclusive route when the caller already holds rows in iaam's own
/// operation vocabulary. Accepted rows are written immediately. It does not
/// read an institution's export; use
/// `POST /v1/import-sessions/{session}/document` for that, or the session's
/// rows route when the caller already has iaam-shaped rows but wants to review
/// them before committing.
#[utoipa::path(
    post,
    path = "/v1/ingest/operations",
    request_body = SubmitOperationsRequest,
    responses(
        (status = 200, description = "Verdict for each operation", body = Vec<VerdictDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 409, description = "The Idempotency-Key is already held by a different command (code `idempotency_key_reused`)", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn ingest_operations(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<SubmitOperationsRequest>,
) -> Result<Json<Vec<VerdictDto>>, ApiFailure> {
    require(&principal, OperationKey::SubmitOperations)?;
    // One reading of the owner's accounts for the whole request. The
    // declaration and every row are resolved against it, because they ask the
    // same question and a second reading could answer it differently.
    let directory = AccountDirectory::load(&state.services, principal.owner).await?;
    let declared = match &request.source {
        Some(declared) => Some((declared, directory.resolve_declared(&declared.account)?.id)),
        None => None,
    };
    let (source, import) = match declared {
        Some((declared, account)) => (
            declared_source(principal.owner, account, declared)?,
            declared_import(principal.owner, account, declared)?,
        ),
        // No declaration: today's behaviour, so existing callers keep working.
        None => (SourceId::new_random(), None),
    };

    // The declaration says whose rows these are, and the rows must say the
    // same. This is checked before anything is written and refuses the whole
    // batch rather than the row, unlike an unreadable operation: an
    // unreadable row is one row the caller got wrong, while a row for another
    // account contradicts the declaration the caller made over all of them,
    // and writing the agreeing half would leave a half-import recorded under
    // an identity that names the wrong account.
    //
    // The comparison is against the account the declaration **resolved** to,
    // not against the text it was written as: a caller may declare the batch by
    // the number its bank prints, and the rows still name the account by its
    // iaam identifier, which is the one thing both sides can agree on.
    // The row's own identifier goes through the same tiering, so a caller may
    // now write the number its bank prints on the rows as well as on the
    // declaration. A row naming nothing is not compared here: that is one
    // unreadable row, and the loop below rejects it on its own.
    if let Some((_, account)) = declared {
        for (index, operation) in request.operations.iter().enumerate() {
            let Ok(named) = directory.resolve_row(&operation.account) else {
                continue;
            };
            if named != account {
                return Err(invalid_field(
                    format!("operations[{index}].account"),
                    &account.inner().to_string(),
                    operation.account.clone(),
                ));
            }
        }
    }

    // Parsing the DTO yields a verdict for each row: one unrecognised operation
    // does not invalidate the others (§10.1).
    //
    // `to_intake` rather than `to_domain`, and that is the whole change on this
    // route: a caller that concluded still sends a conclusion and still gets the
    // verdict it always got, while a caller that did not is no longer forced to
    // invent one.
    let mut verdicts: Vec<VerdictDto> = Vec::with_capacity(request.operations.len());
    let mut accepted: Vec<(usize, Intake)> = Vec::new();
    for (index, operation) in request.operations.iter().enumerate() {
        match operation.to_intake(&directory) {
            Ok(intake) => accepted.push((index + 1, intake)),
            Err(rejection) => verdicts.push(VerdictDto::from_domain(
                index + 1,
                &Verdict::Rejected { rejection },
            )),
        }
    }

    let domain: Vec<Intake> = accepted.iter().map(|(_, intake)| intake.clone()).collect();
    let source_declared = declared.is_some();
    let outcomes = submit_intake(
        &state.services,
        &principal,
        declared.map(|(_, account)| account),
        RowOrigin { source, import },
        &domain,
        SubmissionRoute::new("POST /v1/ingest/operations", source_declared),
    )
    .await?;
    for ((row, _), outcome) in accepted.iter().zip(outcomes.iter()) {
        verdicts.push(intake_verdict_dto(*row, outcome));
    }
    verdicts.sort_by_key(|verdict| verdict.row);
    Ok(Json(verdicts))
}

/// A verdict, plus the identifiers of the question when the row raised one.
///
/// The sentence lives in the published verdict; the identifiers do not, and
/// without them the caller has a question it cannot answer. This is where the
/// two are put back together.
fn intake_verdict_dto(row: usize, outcome: &IntakeOutcome) -> VerdictDto {
    let base = VerdictDto::from_domain(row, &outcome.verdict);
    let Some(asked) = &outcome.asked else {
        return base;
    };
    VerdictDto {
        session_id: Some(asked.session.inner()),
        question_id: Some(asked.question.inner()),
        alternatives: Some(
            asked
                .alternatives
                .iter()
                .copied()
                .map(AnswerAlternativeDto::from_domain)
                .collect(),
        ),
        ..base
    }
}

// ---------------------------------------------------------------------------
// Import sessions (iaam-3kru)
// ---------------------------------------------------------------------------

/// Open an import session.
///
///
/// This is the review-before-write channel for rows already in iaam's own
/// shape. Open a session, add those rows, answer any questions, and commit it;
/// when the caller has an institution's export instead, the primary route is
/// `POST /v1/import-sessions/{session}/document`.
/// The declared account may be named by its iaam identifier or by the identifier
/// its source prints for it — its `provider_account_id`, or one of its aliases,
/// a card among them. An identifier two accounts answer to is refused rather
/// than guessed at, and the refusal names both. The response carries the account
/// the declaration resolved to, and that identifier is the one the rows of this
/// session must name.
///
/// Refused when the declared import already has a session open **and that
/// session holds rows**: it is a statement half imported, and only the caller
/// knows whether the file in its hand is that statement or another one. The
/// refusal names the session, says how long it has been open and what it holds,
/// and publishes the two calls that end it. A session found holding nothing is
/// handed back as before — that is a caller retrying the open call, and there is
/// nothing in an empty session to mix a second statement into.
#[utoipa::path(
    post,
    path = "/v1/import-sessions",
    request_body = OpenImportSessionRequest,
    responses(
        (status = 201, description = "Session opened, or the empty one this import already had", body = ImportSessionDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read, or this import already has a session holding rows", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn open_import_session(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiJson(request): ApiJson<OpenImportSessionRequest>,
) -> Result<(StatusCode, Json<ImportSessionDto>), ApiFailure> {
    require(&principal, OperationKey::OpenImportSession)?;
    let (account, source, import) = match &request.source {
        Some(declared) => {
            let account = declared_account(&state, &principal, declared).await?;
            (
                Some(account.clone()),
                Some(declared_source(principal.owner, account.id, declared)?),
                declared_import(principal.owner, account.id, declared)?,
            )
        }
        None => (None, None, None),
    };
    // Converted through the catalogue rather than with `?`: the refusal below
    // offers calls rather than values — no label written into this request ends
    // a session that is already open — and their addresses resolve only against
    // the completed document. `ApiFailure::from(AppError)` has no catalogue to
    // reach and would drop them.
    let session = iaam_app::scenarios::import_session::open_session(
        &state.services,
        &principal,
        account.as_ref().map(|account| account.id),
        source,
        import,
    )
    .await
    .map_err(|error| ApiFailure::from_app(error, &catalog))?;
    Ok((
        StatusCode::CREATED,
        Json(ImportSessionDto {
            // The account goes back with the session, and only here: this is the
            // one response that holds it, and the rows the caller is about to
            // send have to name it. Without it a caller that declared the batch
            // by the number its statement prints would have to go and read the
            // directory anyway — the very read this declaration removed.
            account: account.map(|account| DeclaredAccountDto {
                id: account.id.inner(),
                title: account.title,
                institution: account.institution,
            }),
            ..ImportSessionDto::from_domain(&session)
        }),
    ))
}

/// Every import session of the owner's, newest first, with how much each holds.
///
/// This is what makes a question survive the response that carried it: a caller
/// that lost the response finds the session here and the question in it.
///
/// Each entry carries `row_count` and `unanswered` beside the header, so that
/// «which of my imports is still waiting on me» is answered by this one request
/// rather than by one more per session. The list used to answer only «which
/// sessions exist», and a caller reading it had nothing to tell an import that
/// had never been committed from one that had.
#[utoipa::path(
    get,
    path = "/v1/import-sessions",
    responses(
        (status = 200, description = "The owner's import sessions, each with how much it holds", body = Vec<ImportSessionSummaryDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_import_sessions(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Vec<ImportSessionSummaryDto>>, ApiFailure> {
    let sessions =
        iaam_app::scenarios::import_session::list_sessions(&state.services, &principal).await?;
    Ok(Json(
        sessions
            .iter()
            .map(ImportSessionSummaryDto::from_domain)
            .collect(),
    ))
}

/// What one session holds, and what it is waiting on.
#[utoipa::path(
    get,
    path = "/v1/import-sessions/{session}",
    params(("session" = Uuid, Path, description = "Import session identifier")),
    responses(
        (status = 200, description = "The session, its rows and its questions", body = ImportSessionContentsDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "No such session, or it belongs to someone else", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn get_import_session(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ImportSessionContentsDto>, ApiFailure> {
    let contents = iaam_app::scenarios::import_session::read_session(
        &state.services,
        &principal,
        ImportSessionId(id),
    )
    .await?;
    // The candidates are read here and handed to the renderer rather than looked
    // up inside it: the transport copies a name that came with its identifier
    // and never joins one on (§3.4).
    let questions = iaam_app::scenarios::import_session::answerable_questions(
        &state.services,
        &principal,
        &contents,
        &contents.questions,
    )
    .await?;
    Ok(Json(session_contents_dto(&contents, &questions)))
}

/// Feed rows into a session, in iaam's own shape.
///
/// Nothing reaches the journal here, whatever the rows say — including a row the
/// caller concluded. That is what a session is for: both legs of one transfer
/// can sit in it before either is recorded.
///
/// Use this observation fallback only when the primary document route cannot
/// read the export, or when the caller already has rows in iaam's shape. When
/// transcribing an unreadable export, preserve the source's sign, direction
/// word, and named party; do not turn the observation into a conclusion.
///
/// The sibling of `POST /v1/import-sessions/{session}/document`, and the choice
/// between them is which vocabulary the caller holds the rows in: an
/// institution's own file goes to that one, where a reviewed profile says which
/// column carried which cell, and rows already written in this API's words come
/// here. The session is the same session afterwards.
///
/// The floor is the one `iaam_app::ports::required_scope` states for
/// [`OperationKey::AddImportRows`], which is the same floor its sibling keeps:
/// the rows are held out of the journal either way, so which shape they arrived
/// in must not decide what the caller is allowed to say.
#[utoipa::path(
    post,
    path = "/v1/import-sessions/{session}/rows",
    params(("session" = Uuid, Path, description = "Import session identifier")),
    request_body = AddImportRowsRequest,
    responses(
        (status = 200, description = "Outcome for each row; nothing was recorded", body = Vec<ImportRowDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "No such open session", body = ApiError),
        (status = 409, description = "The session already holds a row under this key with another payload", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn add_import_rows(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(request): ApiJson<AddImportRowsRequest>,
) -> Result<Json<Vec<ImportRowDto>>, ApiFailure> {
    require(&principal, OperationKey::AddImportRows)?;
    use iaam_app::scenarios::import_session::{NamedIntake, add_named_rows};
    let rows = request
        .operations
        .into_iter()
        .map(|operation| NamedIntake {
            account: operation.account.clone(),
            key: operation.intake_key(),
            convert: move |account| operation.intake_for_account(account),
        })
        .collect();
    let held = add_named_rows(&state.services, &principal, ImportSessionId(id), rows).await?;
    Ok(Json(held.iter().map(ImportRowDto::from_domain).collect()))
}

/// Read an institution's own export into this session, through a source profile.
///
/// This is the primary document route: use it whenever the caller has the
/// institution's readable export. The server, not the caller, applies the
/// reviewed profile; if no installed profile recognises it, use the observation
/// fallback through the session's rows route rather than treating the refusal
/// as proof that the institution cannot be imported.
///
/// **The body is the document's bytes and the output is a session, not facts.**
/// That is the whole difference from `POST /v1/documents`: a broker report is a
/// table of trades that need no classification, so that route records as it
/// reads, while a cash statement is rows whose meaning is still open — was this
/// outflow a fee, is this counterparty an account of his elsewhere, did this
/// positive row bring money in or give it back. Both legs of one transfer have
/// to be able to sit here before either is recorded, and the questions such a
/// document raises are what this channel is for rather than a cost of it.
///
/// The format knowledge is a **source profile** — a reviewed JSON file naming
/// which column carries which cell and translating the source's own words into
/// iaam's own words. It computes nothing and concludes nothing, and it could
/// not: what the reader emits is the row as its source stated it, which has no
/// operation kind to write a conclusion into. `GET /v1/source-profiles` is the
/// catalogue this instance reads with.
///
/// The floor is the one `iaam_app::ports::required_scope` states for
/// [`OperationKey::ReadImportDocument`], and an agent token reaches it: what
/// the caller does here is convey a document, not interpret one (decision
/// 0022). Nothing reaches the journal until the session is committed, and that
/// call keeps the same floor.
///
/// Two things the reader deliberately leaves open, because no export contains
/// them: which printed counterparty is an account of the owner's somewhere
/// else, and whether a positive row is money somebody sent or a merchant giving
/// it back. The first is his directory's answer, the second is a question this
/// session asks him — and either way the answer becomes a standing rule rather
/// than a line in a file passed on every run.
///
/// The document is kept before its rows reach the session, so a corrected
/// profile has something to read again: send the bytes, or — with an empty body
/// — name a document this instance already kept in the `document` parameter, and
/// it is read under whatever profile now reads it. Reading the same document a
/// second time derives the same row keys and appends nothing until the first
/// import is retracted, which is why the remedy for a wrong profile is retract
/// and re-read rather than import again.
#[utoipa::path(
    post,
    path = "/v1/import-sessions/{session}/document",
    params(
        ("session" = Uuid, Path, description = "Import session identifier"),
        SourceDocumentParams
    ),
    request_body(content = String, description = "The institution's own export, as it prints it"),
    responses(
        (status = 200, description = "The profile that read it and the outcome for each record; nothing was recorded", body = SourceDocumentDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "No such open session or kept document", body = ApiError),
        (status = 409, description = "The session already holds a different request for this document or row key", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 422, description = "No profile recognises the document, two do, or the named one does not", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn read_import_document(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(params): ApiQuery<SourceDocumentParams>,
    ApiBytes(body): ApiBytes,
) -> Result<Json<SourceDocumentDto>, ApiFailure> {
    // Before the body is looked at and before the store is touched. A caller
    // who may not submit must not learn from the refusal whether a document
    // with this hash exists, which is why the check is here and not inside the
    // scenario the `document` parameter reaches.
    require(&principal, OperationKey::ReadImportDocument)?;
    // An empty body means «read the one you kept», exactly as the report
    // channel's reparse does. Both at once is refused rather than resolved by
    // precedence: two documents in one request name two readings, and picking
    // either silently would import a month the caller did not send.
    let import = match (body.is_empty(), params.document.as_deref()) {
        (false, None) => {
            iaam_app::scenarios::source_profile::read_into_session(
                &state.services,
                &principal,
                ImportSessionId(id),
                &body,
                params.profile.as_deref(),
                params.account.map(AccountId),
            )
            .await?
        }
        (true, Some(document)) => {
            iaam_app::scenarios::source_profile::reread_into_session(
                &state.services,
                &principal,
                ImportSessionId(id),
                document,
                params.profile.as_deref(),
                params.account.map(AccountId),
            )
            .await?
        }
        (false, Some(_)) => {
            return Err(ApiFailure::from(iaam_app::error::AppError::Invalid {
                field: "document".into(),
                expected: "either the document's bytes in the body, or the hash of one \
                           this instance kept, and not both"
                    .into(),
                actual: "a body and a document hash".into(),
            }));
        }
        (true, None) => {
            return Err(ApiFailure::from(iaam_app::error::AppError::Invalid {
                field: "document".into(),
                expected: "the document's bytes in the body, or the hash of one this \
                           instance kept in the `document` parameter"
                    .into(),
                actual: "an empty body and no document named".into(),
            }));
        }
    };
    Ok(Json(SourceDocumentDto::from_domain(&import)))
}

/// The source profiles this instance reads institutions' exports with.
///
/// A property of the **deployment**, not of the journal: two instances of one
/// image must read one institution's export the same way, which is why nothing
/// installs a profile through this API. Bundled profiles ship in the build;
/// local ones come from a directory the operator names.
///
/// The refused list is not an error report to be skimmed. A profile that is
/// merely absent looks exactly like one that was never written, so a file this
/// instance would not load is named here with the reason — otherwise an
/// operator's own profile fails to load and his export is simply "not
/// recognised" a month later.
///
/// **This is deliberately not an [`OperationKey`].** A key is a call an item or
/// a caveat can point at as the way out, and this one changes nothing: a client
/// that followed it to the end would find the journal exactly as it was. The
/// call that wants a profile is `read_import_document`, which is a key, and the
/// list a caller chooses from is a read it makes on the way there — so the
/// catalogue belongs in the contract every client already resolves, not in the
/// vocabulary of acts. Adding it would put an entry in the outstanding-work
/// queue that can never be outstanding.
#[utoipa::path(
    get,
    path = "/v1/source-profiles",
    operation_id = "list_source_profiles",
    responses(
        (status = 200, description = "What this instance reads, and what it refused", body = SourceProfileCatalogueDto),
        (status = 401, description = "Authentication required", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_source_profiles(
    State(state): State<ServerState>,
    Extension(_principal): Extension<Principal>,
) -> Result<Json<SourceProfileCatalogueDto>, ApiFailure> {
    Ok(Json(source_profile_catalogue_dto(
        iaam_app::scenarios::source_profile::catalogue(&state.services),
    )))
}

/// Answer one of the session's questions.
///
/// The answer is written onto the row. An owner answer may also mint the
/// durable classification rule beside it, so the next import of a matching row
/// settles without asking. The rule itself is reversible and the separate
/// `POST /v1/classification-rules` operation is available to an agent as well.
/// Nothing is recorded in the journal: the answer settles what the row is, and
/// commit is what records it.
///
/// **The split is `iaam-hnod`.** Settling one row is import mechanics, while
/// the standing rule is a second act. Under an agent token the row settles and
/// no rule is written by this answer route — the response says so and hands
/// back the rule that could be written by a separate call. Under an owner token
/// the route may perform both acts as a convenience.
///
/// The separate-call proposal is posted under the agent's own token, unedited
/// (`iaam-ngwn`). The rule's reversible contract is why that call is admitted.
///
/// The two answers that name one of the owner's accounts take an identifier, and
/// the question published only that an account was needed — so answering one
/// meant fetching the account list and joining, the last such join on the import
/// path (`iaam-boj4`). The question now carries its own candidates, with the
/// owner's title and institution beside each id, so the answer is a copy of
/// something the caller was handed. It is still an id and never a title:
/// `docs/api/conventions.md` §3.2, because a request resolved by name addresses
/// the wrong account and succeeds.
///
/// An answer carrying a field its own word does not take — an `account` beside
/// `received`, an `origin` beside anything but `fee` — is refused rather than
/// applied with the extra field dropped. Sending one is the signature of a
/// caller that meant a different answer, and settling the row as the word it
/// typed would record a decision nobody made.
#[utoipa::path(
    post,
    path = "/v1/import-sessions/{session}/questions/{question}/answer",
    params(
        ("session" = Uuid, Path, description = "Import session identifier"),
        ("question" = Uuid, Path, description = "Question identifier")
    ),
    request_body = AnswerImportQuestionRequest,
    responses(
        (status = 200, description = "The answered question", body = ImportQuestionDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "No such open session or unanswered question", body = ApiError),
        (status = 409, description = "The question was answered by another request", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "The answer is not one this question admits, or it carries a field its own word does not take", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn answer_import_question(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((session, question)): ApiPath<(Uuid, Uuid)>,
    ApiJson(request): ApiJson<AnswerImportQuestionRequest>,
) -> Result<Json<ImportQuestionDto>, ApiFailure> {
    require(&principal, OperationKey::AnswerImportQuestion)?;
    let answer = request.to_domain().map_err(|rejection| {
        invalid_field(rejection.field, &rejection.expected, rejection.actual)
    })?;
    let reach = request.to_reach().map_err(|rejection| {
        invalid_field(rejection.field, &rejection.expected, rejection.actual)
    })?;
    let answered = iaam_app::scenarios::import_session::answer_question(
        &state.services,
        &principal,
        ImportSessionId(session),
        ImportQuestionId(question),
        answer,
        reach,
    )
    .await?;
    Ok(Json(ImportQuestionDto::from_answered(&answered)))
}

/// Answer several questions in one import session.
///
/// Every element produces its own outcome, in the order the caller supplied it.
/// Answers are applied sequentially, and each one sees the session state left by
/// the preceding element; an element whose question was already closed by an
/// earlier element is a normal refusal for that element and does not stop the
/// rest of the batch. Nothing is rolled back after a later refusal, so this
/// route is not atomic despite its batch shape.
#[utoipa::path(
    post,
    path = "/v1/import-sessions/{session}/answers",
    operation_id = ANSWER_IMPORT_QUESTIONS_BATCH_OPERATION_ID,
    params(("session" = Uuid, Path, description = "Import session identifier")),
    request_body = AnswerImportQuestionsBatchRequest,
    responses(
        (status = 200, description = "One outcome per answer, in request order", body = Vec<ImportAnswerVerdictDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn answer_import_questions(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiPath(session): ApiPath<Uuid>,
    ApiJson(request): ApiJson<AnswerImportQuestionsBatchRequest>,
) -> Result<Json<Vec<ImportAnswerVerdictDto>>, ApiFailure> {
    require(&principal, OperationKey::AnswerImportQuestion)?;
    let mut outcomes = Vec::with_capacity(request.answers.len());
    for (index, item) in request.answers.into_iter().enumerate() {
        let row = index + 1;
        let answer = match item.answer.to_domain() {
            Ok(answer) => answer,
            Err(rejection) => {
                outcomes.push(ImportAnswerVerdictDto::rejected(
                    row,
                    invalid_rejection_body(rejection),
                ));
                continue;
            }
        };
        let reach = match item.answer.to_reach() {
            Ok(reach) => reach,
            Err(rejection) => {
                outcomes.push(ImportAnswerVerdictDto::rejected(
                    row,
                    invalid_rejection_body(rejection),
                ));
                continue;
            }
        };
        let outcome = iaam_app::scenarios::import_session::answer_question(
            &state.services,
            &principal,
            ImportSessionId(session),
            ImportQuestionId(item.question),
            answer,
            reach,
        )
        .await;
        match outcome {
            Ok(answered) => outcomes.push(ImportAnswerVerdictDto::accepted(
                row,
                ImportQuestionDto::from_answered(&answered),
            )),
            Err(error) => outcomes.push(ImportAnswerVerdictDto::rejected(
                row,
                ApiFailure::body_from_app(error, &catalog),
            )),
        }
    }
    Ok(Json(outcomes))
}

/// Withdraw an unruled answer, or an answer whose standing rule has been retired.
///
/// This is the reversible pre-commit half of correcting a mistaken answer.
/// When the answer minted no standing rule (`rule IS NULL`), it is withdrawn
/// directly together with any sibling questions settled by the same receipt
/// (`every_like_row_in_this_session`); address the question that owns that
/// receipt. When the answer minted a standing rule, retire the rule first.
/// The question(s), their receipt, and uncommitted observation answers are
/// cleared while retired rules and committed journal facts stay unchanged, so
/// the caller can answer the reopened question(s) again in the same session.
#[utoipa::path(
    delete,
    path = "/v1/import-sessions/{session}/questions/{question}/answer",
    params(
        ("session" = Uuid, Path, description = "Import session identifier"),
        ("question" = Uuid, Path, description = "Question identifier")
    ),
    responses(
        (status = 200, description = "The reopened question", body = ImportQuestionDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "No such open session, question, or minted classification rule", body = ApiError),
        (status = 409, description = "The question is already open, was settled as a non-owner member of a grouped answer (withdraw the owning question instead), or its standing rule is still active", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn withdraw_import_answer(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((session, question)): ApiPath<(Uuid, Uuid)>,
) -> Result<Json<ImportQuestionDto>, ApiFailure> {
    require(&principal, OperationKey::WithdrawImportAnswer)?;
    let withdrawn = iaam_app::scenarios::import_session::withdraw_answer(
        &state.services,
        &principal,
        ImportSessionId(session),
        ImportQuestionId(question),
    )
    .await?;
    Ok(Json(ImportQuestionDto::from_domain(&withdrawn)))
}

/// What the standing decision one answer would keep would settle, before it
/// stands.
///
/// The owner asked it in his own words: what if every one of the operations is
/// right except one? He answers a line, a standing decision appears, and it
/// files a group of lines he never sees one by one. What that decision reaches
/// was published nowhere until after it stood.
///
/// This answers it before. The condition is the one the answering call would
/// write, and beside it come the lines of this import it would cover and the
/// movements already recorded that it would cover — each of the second naming
/// the fact a correction is addressed to, so the one that was something else can
/// be found before the decision stands rather than a month after.
///
/// **It writes nothing.** No standing decision is made, nothing already recorded
/// is changed, the question stays exactly as open as it was, and the answering
/// call is unaffected by this one. Correcting a movement and changing the
/// standing decision behind it stay two acts; this performs neither.
///
/// **Covered is not the same as settled.** His own answer and his own account
/// directory are both read before any standing decision of his, so a line
/// either of them has already settled stays exactly as it is whatever he
/// answers here. Such a line is still listed, because dropping it would read as
/// one the condition does not cover; it carries what settles it today, and it
/// is not counted among what answering would settle.
///
/// What could not be decided either way is listed with its reason rather than
/// left out, because an omission here would read as «nothing else is affected».
///
/// The body is the answering call's body without `settles`: what that word
/// reaches is a fact about the answer, not about the standing decision.
#[utoipa::path(
    post,
    path = "/v1/import-sessions/{session}/questions/{question}/answer/preview",
    params(
        ("session" = Uuid, Path, description = "Import session identifier"),
        ("question" = Uuid, Path, description = "Question identifier")
    ),
    request_body = PreviewAnswerRequest,
    responses(
        (status = 200, description = "What the answer's standing decision would settle", body = AnswerRuleForecastDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "No such session or question", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "The answer is not one this question admits, or it carries a field its own word does not take", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn preview_import_answer(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath((session, question)): ApiPath<(Uuid, Uuid)>,
    ApiJson(request): ApiJson<PreviewAnswerRequest>,
) -> Result<Json<AnswerRuleForecastDto>, ApiFailure> {
    // The authority the **answering** call demands, and no operation key: this
    // is the call it describes, asked in advance, so an answerer that could not
    // answer must not be handed the forecast either. Nothing is written, so
    // there is nothing to make idempotent (decision 0025).
    require(&principal, OperationKey::AnswerImportQuestion)?;
    let answer = request.to_domain().map_err(|rejection| {
        invalid_field(rejection.field, &rejection.expected, rejection.actual)
    })?;
    let forecast = iaam_app::scenarios::import_session::preview_answer_rule(
        &state.services,
        &principal,
        ImportSessionId(session),
        ImportQuestionId(question),
        answer,
    )
    .await?;
    Ok(Json(AnswerRuleForecastDto::from_domain(&forecast)))
}

/// What committing this session would do, before it does it (iaam-k1xa).
///
/// Computed by the code that commits, not beside it. That is the whole property:
/// a preview written as a second implementation of the import describes a
/// different import from the one that runs, and drifts from it silently — which
/// is how rows came back with positive verdicts and were absent from the report
/// the owner was shown.
///
/// The answer carries a `revision`. Send it back to the commit route and a
/// session that changed in between refuses rather than writing something else.
#[utoipa::path(
    get,
    path = "/v1/import-sessions/{session}/assessment",
    params(("session" = Uuid, Path, description = "Import session identifier")),
    responses(
        (status = 200, description = "What committing would record, and what it would not", body = ImportPlanDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "No such session, or it belongs to someone else", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn assess_import_session(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ImportPlanDto>, ApiFailure> {
    let planned = iaam_app::scenarios::import_session::plan_session(
        &state.services,
        &principal,
        ImportSessionId(id),
    )
    .await?;
    Ok(Json(ImportPlanDto::from_domain(&planned.plan)))
}

/// Commit the session: write everything it holds, once.
///
/// Refused while any question is unanswered. That refusal is the point of the
/// session — committing with a question open records the guess the question
/// exists to prevent.
///
/// Refused, too, when the caller names a `revision` the session no longer
/// answers to: what would be written is not what the caller read.
///
/// Refused before control reconciliation and before any write when an explicit
/// `sent_to_own_account` or `received_from_own_account` answer would append a
/// `CashTransfer` whose target account already holds a matching effective leg
/// (`CashIn`/`CashOut`, or a matching-sign `OwnAccountMovement`) with the same
/// currency and amount within 3 calendar days; the session stays open and the
/// refusal names the conflicting `question_id` and
/// `DELETE /v1/import-sessions/{session}/questions/{question}/answer` (or the
/// owning question for a grouped answer, and retiring the standing rule first
/// if one was minted) so the caller can withdraw and re-answer with
/// `between_own_accounts` (`accept_control_mismatch` does not bypass this
/// check).
#[utoipa::path(
    post,
    path = "/v1/import-sessions/{session}/commit",
    params(("session" = Uuid, Path, description = "Import session identifier")),
    request_body = CommitImportSessionRequest,
    responses(
        (status = 200, description = "The session, closed, and a verdict per row", body = ImportCommitDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "No such open session", body = ApiError),
        (status = 422, description = "Unanswered questions remain, the revision no longer describes what would happen, control figures disagree without accept_control_mismatch, or an explicit sent_to_own_account/received_from_own_account answer duplicates a recorded cash leg on the target account (field: answers, pointer: /answers; names question_id and DELETE /v1/import-sessions/{session}/questions/{question}/answer to withdraw and re-answer with between_own_accounts)", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn commit_import_session(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJsonOrDefault(request): ApiJsonOrDefault<CommitImportSessionRequest>,
) -> Result<Json<ImportCommitDto>, ApiFailure> {
    require(&principal, OperationKey::CommitImportSession)?;
    // The body is optional, and so is the revision inside it: a caller that
    // never read an assessment still commits, and is told in the answer which
    // revision it committed under. Making the body mandatory would break every
    // caller that already commits with nothing to say.
    let revision = request.revision.map(SessionRevision);
    // Converted through the catalog rather than with `?`: this is the one
    // refusal in the API whose remedy is a call — an unanswered question is not
    // settled by writing anything into the request — and the address of that
    // call is only resolvable against the completed document.
    let outcome = iaam_app::scenarios::import_session::commit_session(
        &state.services,
        &principal,
        ImportSessionId(id),
        revision.as_ref(),
        request.accept_control_mismatch,
    )
    .await
    .map_err(|error| ApiFailure::from_app(error, &catalog))?;
    let contents = iaam_app::scenarios::import_session::read_session(
        &state.services,
        &principal,
        ImportSessionId(id),
    )
    .await?;
    Ok(Json(ImportCommitDto {
        session: ImportSessionDto::from_domain(&contents.session),
        revision: outcome.revision.0,
        rows: outcome
            .verdicts
            .iter()
            .enumerate()
            .map(|(index, verdict)| VerdictDto::from_domain(index + 1, verdict))
            .collect(),
        control_assertions: outcome
            .control_assertions
            .iter()
            .map(RecordedEventDto::from_domain)
            .collect(),
        coverage_gaps: outcome
            .coverage_gaps
            .iter()
            .map(RecordedEventDto::from_domain)
            .collect(),
    }))
}

/// State the control figures this session's source printed for itself.
///
/// A bank statement prints its own arithmetic — opening balance, closing
/// balance, and how much crossed the account each way — and until now a session
/// could not take it. The figures went in afterwards, through the
/// reconciliation route, against a journal that already held whatever the
/// import got wrong. So the one moment a mismatch was cheap was the one moment
/// nothing compared anything, while the source had printed the answer on the
/// same page as the rows.
///
/// Stating them makes the assessment compare: `control_reconciliation` puts both
/// numbers beside each other per account and currency, and a disagreement takes
/// the readiness to `does_not_reconcile`. Committing over one stays possible —
/// a statement can itself be wrong — but takes `accept_control_mismatch`.
///
/// One interval per call, because a control section belongs to the document it
/// is printed on. Restating a section replaces it: a transcription corrected is
/// a correction.
///
/// **This is not the owner stating his balance.** That is
/// `POST /v1/reconciliation/balance`, which records the owner's assertion under
/// the owner-stated parser version, capped at `accepted_internal` by §10.4.
/// What is stated here is what a document says, by whoever fed the document in —
/// an agent may do it, exactly as an agent may feed in the rows — and it is written
/// under its own parser version and its own key namespace, so neither claim can
/// supersede or deduplicate the other.
#[utoipa::path(
    post,
    path = "/v1/import-sessions/{session}/control-figures",
    params(("session" = Uuid, Path, description = "Import session identifier")),
    request_body = StateImportControlFiguresRequest,
    responses(
        (status = 200, description = "Every control section the session now holds", body = Vec<ControlSectionDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "No such open session", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "A section states nothing, names an account and currency twice, gives a signed turnover, or names an inverted interval", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn state_import_control_figures(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(request): ApiJson<StateImportControlFiguresRequest>,
) -> Result<Json<Vec<ControlSectionDto>>, ApiFailure> {
    if !principal.scope.may_submit() {
        return Err(ApiFailure::forbidden(principal.scope.code()));
    }
    let period = AssertionPeriod::between(request.from, request.to).ok_or_else(|| {
        invalid_field(
            "period",
            "from no later than to",
            format!("{}..{}", request.from, request.to),
        )
    })?;
    let mut stated = Vec::with_capacity(request.figures.len());
    for (index, figures) in request.figures.iter().enumerate() {
        let currency = figures.currency.to_domain();
        // Each figure is parsed under its own pointer. A batch of four rejected
        // as «one of them is not a decimal» would send the caller to read all
        // four.
        let amount = |value: &Option<String>, field: &str| {
            value
                .as_ref()
                .map(|amount| {
                    let pointer = format!("figures[{index}].{field}");
                    let decimal = amount.parse::<Decimal>().map_err(|_| {
                        invalid_field(pointer.clone(), "decimal string", amount.clone())
                    })?;
                    iaam_app::ingest::operation::to_minor_units(decimal, currency, "amount")
                        .map(PostedMinor::new)
                        .map_err(|rejection| {
                            invalid_field(pointer, &rejection.expected, rejection.actual)
                        })
                })
                .transpose()
        };
        stated.push(ControlSection {
            account: AccountId(figures.account),
            currency,
            period,
            opening: amount(&figures.opening, "opening")?,
            closing: amount(&figures.closing, "closing")?,
            debit_turnover: amount(&figures.debit_turnover, "debit_turnover")?,
            credit_turnover: amount(&figures.credit_turnover, "credit_turnover")?,
        });
    }
    let held = iaam_app::scenarios::import_session::state_control_figures(
        &state.services,
        &principal,
        ImportSessionId(id),
        stated,
    )
    .await?;
    Ok(Json(
        held.iter().map(ControlSectionDto::from_domain).collect(),
    ))
}

// ---------------------------------------------------------------------------
// Transfer pairing (iaam-3ul2)
// ---------------------------------------------------------------------------

/// Transfers the journal's one-sided movements may be halves of.
///
/// One movement between two of the owner's banks is printed twice, once by each
/// side, and nothing in either row says the two are one thing. Recorded
/// independently they make a contour spanning both banks report an external
/// outflow and an external inflow that never happened.
///
/// **Nothing is decided here.** Each candidate is published with the evidence it
/// rests on — amount, currency, both dates, what each source printed — and the
/// owner confirms. Legs nothing paired with are published too: a leg dropped
/// from the answer is a leg read as external flow by default.
///
/// `without_counterpart` is therefore most of the journal, permanently, and is
/// not work waiting to be done: every cash movement with a posting date is
/// offered to the matcher, and a payment in a shop has no counterpart to propose
/// and never will. An empty `candidates` beside a long `without_counterpart` is
/// this route's ordinary answer, not an error.
#[utoipa::path(
    get,
    path = "/v1/transfer-pairings",
    responses(
        (status = 200, description = "Candidate pairs, and the cash movements nothing was proposed against", body = CrossSourceMatchingDto),
        (status = 403, description = "Insufficient permissions", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_transfer_pairings(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<CrossSourceMatchingDto>, ApiFailure> {
    let proposals = iaam_app::scenarios::transfer_pairing::propose_journal_pairings(
        &state.services,
        &principal,
    )
    .await?;
    Ok(Json(CrossSourceMatchingDto::from_domain(&proposals)))
}

/// Relate two recorded legs, on the owner's word.
///
/// Two correction facts, and no new kind of state: the outgoing leg is superseded
/// by one transfer carrying a leg on each account, and the incoming leg is
/// retracted because that transfer already states it. A relation kept outside the
/// journal would be a second notion of what is effective.
///
/// Refused unless the two are a pair this build proposes. Without that check the
/// route would relate any outflow to any inflow — the fabrication the proposal
/// exists to prevent, with the owner's name on it.
#[utoipa::path(
    post,
    path = "/v1/transfer-pairings",
    request_body = ConfirmTransferPairingRequest,
    responses(
        (status = 200, description = "The pairing, recorded as corrections", body = ConfirmedPairingDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "These two events are not a proposed pair", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "The retraction was not acknowledged", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn confirm_transfer_pairing(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<ConfirmTransferPairingRequest>,
) -> Result<Json<ConfirmedPairingDto>, ApiFailure> {
    // Not an `OperationKey` (see `WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY` above:
    // the write is two corrections, gated where every correction is), so the
    // floor is read here rather than resolved from one, exactly as
    // `require_submit` exists for. A read-only token must be refused at the
    // transport the same way `POST /v1/corrections` refuses one — 403, not
    // the 422 `may_correct` would produce from inside the scenario once the
    // request has already been accepted as well-formed.
    require_submit(&principal)?;
    let confirmed = iaam_app::scenarios::transfer_pairing::confirm_journal_pairing(
        &state.services,
        &principal,
        EventId(request.outgoing),
        EventId(request.incoming),
        request.acknowledge_retraction,
    )
    .await?;
    Ok(Json(ConfirmedPairingDto::from_domain(&confirmed)))
}

/// Abandon the session.
///
/// The journal is neither read nor written: what the session held was never a
/// fact, so there is nothing to retract.
#[utoipa::path(
    post,
    path = "/v1/import-sessions/{session}/abandon",
    params(("session" = Uuid, Path, description = "Import session identifier")),
    responses(
        (status = 200, description = "The abandoned session; the journal is untouched", body = ImportSessionDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 404, description = "No such open session", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn abandon_import_session(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ImportSessionDto>, ApiFailure> {
    require(&principal, OperationKey::AbandonImportSession)?;
    let session = iaam_app::scenarios::import_session::abandon_session(
        &state.services,
        &principal,
        ImportSessionId(id),
    )
    .await?;
    Ok(Json(ImportSessionDto::from_domain(&session)))
}

fn session_contents_dto(
    contents: &SessionContents,
    questions: &[AnswerableQuestion],
) -> ImportSessionContentsDto {
    ImportSessionContentsDto {
        session: ImportSessionDto::from_domain(&contents.session),
        row_count: contents.observations.len(),
        questions: questions
            .iter()
            .map(ImportQuestionDto::from_domain)
            .collect(),
        // Folded over the questions **as this response publishes them**, and not
        // over the stored views a second time (`iaam-m2oi`). `is_open` reads
        // one column of the questions table and answers «he never answered
        // it», which stopped being the same thing as «it is still waiting on
        // him» the moment a standing rule of his could settle the row: the
        // count named a wall that was no longer there, in the same response
        // whose questions said the rows were settled. One reading, so the
        // figure and the list it summarises cannot disagree.
        unanswered: questions
            .iter()
            .filter(|question| question.awaits_answer())
            .count(),
        control_figures: contents
            .control_figures
            .iter()
            .map(ControlSectionDto::from_domain)
            .collect(),
    }
}

/// Journal fact ingestion: corporate actions and offers.
///
/// Use this only when the caller holds corporate-action or offer facts already
/// expressed in the journal-event shape. It is an owner route for facts that
/// are not a statement's ordinary operations, not a reader for an institution's
/// export, and not the observation fallback for an unresolved statement row.
///
/// **Every fact is retractable, once the caller says under what.** The source
/// was `SourceId::new_random()`, minted per request, and the pair of
/// consequences was `POST /v1/ingest/csv`'s exactly (iaam-ewcl, iaam-0f8f):
/// `POST /v1/corrections/imports` is keyed on a declaration a caller can
/// re-derive, and a source nobody was ever told the name of is one no caller
/// can re-derive — so an amortisation recorded here was reachable one event at
/// a time and never as the batch it arrived in; and deduplication is scoped by
/// the source (§10.6), so two calls carrying the same facts were two sources
/// and the second could not see the first's rows as its own.
///
/// The declaration is the neighbouring conclusive route's, unchanged, and so is
/// the fallback: an undeclared call still mints a random source, because that is
/// what every caller written before this had and none of them should break on an
/// upgrade. Choosing differently here from `POST /v1/ingest/operations` would
/// mean two routes that take one declaration object answering the same omission
/// two ways.
///
/// What differs from that route is only where the account comes from. There a
/// row names its account by whatever identifier its source prints and the
/// declaration is compared against what that resolved to; a journal fact names
/// its account by iaam's own identifier and nothing else, so the comparison is
/// direct.
#[utoipa::path(
    post,
    path = "/v1/ingest/journal-events",
    request_body = SubmitJournalEventsRequest,
    responses(
        (status = 200, description = "Verdict for each fact", body = Vec<VerdictDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 409, description = "The Idempotency-Key is already held by a different command (code `idempotency_key_reused`)", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError),
        (status = 422, description = "Request could not be read, or a fact names an account the declaration does not", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn ingest_journal_events(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiJson(request): ApiJson<SubmitJournalEventsRequest>,
) -> Result<Json<Vec<VerdictDto>>, ApiFailure> {
    if !principal.scope.may_submit() {
        return Err(ApiFailure::forbidden(principal.scope.code()));
    }
    // Resolved once for the whole request, for the reason `declared_account`
    // gives: the source and the import are both keyed on the account, and
    // resolving it twice is how two keys for one import get written.
    let declared = match &request.source {
        Some(declared) => Some((
            declared,
            declared_account(&state, &principal, declared).await?.id,
        )),
        None => None,
    };
    let (source, import) = match declared {
        Some((declared, account)) => (
            declared_source(principal.owner, account, declared)?,
            declared_import(principal.owner, account, declared)?,
        ),
        // No declaration: today's behaviour, so existing callers keep working.
        None => (SourceId::new_random(), None),
    };

    // The declaration says whose facts these are, and the facts must say the
    // same. Checked before anything is written, and refusing the whole batch
    // rather than the fact, for the reason `SubmitJournalEventsRequest::source`
    // states: a fact for another account contradicts a statement the caller made
    // over all of them.
    if let Some((_, account)) = declared {
        for (index, event) in request.events.iter().enumerate() {
            if AccountId(event.account) != account {
                return Err(invalid_field(
                    format!("events[{index}].account"),
                    &account.inner().to_string(),
                    event.account.to_string(),
                ));
            }
        }
    }

    // Parsing the DTO yields a verdict for each element: one unrecognised fact
    // does not invalidate the others (§10.1). Response order — batch order,
    // so the line number accompanies the candidate.
    let mut verdicts: Vec<VerdictDto> = Vec::with_capacity(request.events.len());
    let mut accepted: Vec<(usize, SubmittedJournalEvent)> = Vec::new();
    for (index, event) in request.events.iter().enumerate() {
        match event.to_domain() {
            Ok(domain) => accepted.push((index + 1, domain)),
            Err(rejection) => verdicts.push(VerdictDto::from_domain(
                index + 1,
                &Verdict::Rejected { rejection },
            )),
        }
    }

    let domain: Vec<SubmittedJournalEvent> =
        accepted.iter().map(|(_, event)| event.clone()).collect();
    let source_declared = declared.is_some();
    let outcomes = submit_journal_events(
        &state.services,
        &principal,
        source,
        import,
        &domain,
        source_declared,
    )
    .await?;
    for ((row, _), verdict) in accepted.iter().zip(outcomes.iter()) {
        verdicts.push(VerdictDto::from_domain(*row, verdict));
    }
    verdicts.sort_by_key(|verdict| verdict.row);
    Ok(Json(verdicts))
}

/// The channel every row submitted through `POST /v1/ingest/csv` arrives under.
///
/// Fixed by the route rather than chosen by the caller, and that is the whole
/// difference from `POST /v1/ingest/operations`, where the channel is
/// declaration text. A channel separates two ways the same account's rows
/// reached the journal so that a paste does not deduplicate against an export;
/// here the way *is* this route and its one format, so there is nothing for the
/// caller to tell us. A caller that wants to say `file` or `paste` about rows it
/// converted itself has the conclusive route, which takes a declaration.
///
/// The value is also the name a retraction must use: rows submitted here are
/// reached by `POST /v1/corrections/imports` with this channel.
const CSV_CHANNEL: &str = "csv";

/// What a CSV submission may declare about itself.
///
/// The account is deliberately **not** here, unlike every other declaration.
/// This format names an account per row, by name, through the directory — one
/// file may legitimately carry two of the owner's accounts — so a batch-level
/// account would either be a lie about half the rows or a capability removed
/// from the format. Each row is therefore stamped with the identity derived from
/// its own account, and one file spanning two accounts writes two sources and,
/// under a label, two imports. That is the same granularity every other channel
/// has; it just takes two retraction calls to undo instead of one.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct IngestCsvParams {
    /// What names this import within the account and the `csv` channel — a
    /// statement period, an export file name, a run identifier.
    ///
    /// Two submissions carrying the same label are one import, and
    /// `POST /v1/corrections/imports` retracts exactly the one it names.
    /// Omitting it has a meaning rather than being a default: the rows belong to
    /// no named import and are retracted together with every other unlabelled
    /// row of the same account and channel.
    #[serde(default)]
    pub label: Option<String>,
}

/// CSV ingestion, in iaam's **own** row format.
///
/// **This route does not accept a bank's export**, and the path is the reason
/// the mistake keeps being made: `csv` is the file extension of every statement
/// any institution emits, while the columns here are `date`, `type`, `account`,
/// `currency` and the optional rest. A bank export sent here does not half-work;
/// it rejects every row on the header.
///
/// **An account is named here exactly as it is named on the conclusive route.**
/// The `account` cell used to be resolved against the owner's title and nothing
/// else, and was refused with `directory name` — a sentence that names no
/// vocabulary — while `POST /v1/ingest/operations` read the same string through
/// the tiering of decision 0004 and refused it in a sentence naming two. One
/// flow answered one question in two vocabularies, and an agent that had learned
/// the printed identifier works here read back a refusal that sounds like the
/// account does not exist. Both now go through one function,
/// `iaam_ingest::csv_source::AccountNames::resolve` — see decision 0010, and
/// [`build_directory`] for where its table comes from. Converting an institution's format is the
/// owner's converter's job and lives outside this repository — see
/// `docs/import-boundary.md`, which says which channel writes what.
///
/// Renaming the path was considered and rejected for now: it would break every
/// caller to fix a name, while the two changes that actually cost the owner
/// something — rows that could never be retracted, and a re-import that wrote
/// everything twice — are fixed here without touching it. What the name earns is
/// documentation, in the description this route publishes and in the boundary
/// document; if a bank export is still sent here after that, the answer is
/// deleting the route rather than renaming it.
///
/// **Every row is retractable.** The source used to be
/// `SourceId::new_random()`, minted per request, so `POST /v1/corrections/imports`
/// — which is keyed on a declaration a caller can re-derive — could never reach
/// these rows, and this was the only channel whose rows could not be taken back
/// as a group. They are now derived from the owner, the row's own account and
/// [`CSV_CHANNEL`], exactly as the conclusive route derives its own.
#[utoipa::path(
    post,
    path = "/v1/ingest/csv",
    description = "Submit rows in iaam's own CSV format: `date`, `type`, \
                   `account`, `currency` and the optional rest. The `account` \
                   and `counterparty_account` cells are read the way \
                   `POST /v1/ingest/operations` reads a row's account: iaam's \
                   own identifier for the account, then the identifier its \
                   source prints for it, then the owner's title — which \
                   resolves for documents written before the other two \
                   existed, and is refused when two accounts share it. \
                   The `custody` cell is **not** read that way: a place of \
                   custody is matched against the owner's own title for it and \
                   against nothing else, because no source prints an identity \
                   for a depository and there is no second vocabulary to \
                   prefer. A cell left empty falls back to the account's \
                   default place of custody, and a title naming two places is \
                   refused rather than chosen between. \
                   It is **not** a bank export endpoint — an institution's own \
                   file rejects every row here. Rows arrive under the `csv` \
                   channel of the account each row names, so \
                   `POST /v1/corrections/imports` retracts them by that account \
                   and channel, under the label given here when one was. \
                   Re-sending the identical document writes nothing the second \
                   time: a row that named no `idempotency_key` is identified by \
                   the document's digest and its own line number.",
    params(IngestCsvParams),
    request_body(content = String, description = "CSV document", content_type = "text/csv"),
    responses(
        (status = 200, description = "Verdict for each row", body = Vec<VerdictDto>),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 409, description = "The Idempotency-Key is already held by a different command (code `idempotency_key_reused`)", body = ApiError),
        (status = 422, description = "The label names an import it cannot mean", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn ingest_csv(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<IngestCsvParams>,
    body: String,
) -> Result<Json<Vec<VerdictDto>>, ApiFailure> {
    if !principal.scope.may_submit() {
        return Err(ApiFailure::forbidden(principal.scope.code()));
    }
    // Bounded before the document is parsed: a label the derivation would refuse
    // is a mistake about this request, and parsing first would report it after a
    // hundred row verdicts the caller cannot use.
    let label = declared_label("label", params.label.as_deref())?;
    let directory = build_directory(&state.services, &principal).await?;
    let rows = parse(&body, &directory);

    let mut verdicts = Vec::with_capacity(rows.len());
    let mut accepted: Vec<(usize, RowOrigin, SubmittedOperation)> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        match row {
            ParsedRow::Operation(operation) => {
                // Per row, from the account that row names: see
                // `IngestCsvParams` for why the account is not declared once
                // for the batch.
                let origin = RowOrigin {
                    source: SourceId::declared(principal.owner, operation.account, CSV_CHANNEL),
                    import: label.map(|label| {
                        ImportId::declared(principal.owner, operation.account, CSV_CHANNEL, label)
                    }),
                };
                accepted.push((index + 1, origin, (**operation).clone()));
            }
            ParsedRow::Rejected(rejection) => verdicts.push(VerdictDto::from_domain(
                index + 1,
                &Verdict::Rejected {
                    rejection: rejection.clone(),
                },
            )),
        }
    }

    let domain: Vec<(RowOrigin, SubmittedOperation)> = accepted
        .iter()
        .map(|(_, origin, operation)| (*origin, operation.clone()))
        .collect();
    // What read these rows: `iaam_ingest::csv_source::parse`, named by its own
    // version. Not `ingest/manual/1` — a row this parser produced and a row a
    // caller typed used to be indistinguishable in provenance (`iaam-h69n`).
    let outcomes = submit_operations(
        &state.services,
        &principal,
        &ParserVersion(iaam_app::ingest::csv_source::PARSER_VERSION.to_owned()),
        &domain,
        SubmissionRoute::new("POST /v1/ingest/csv", true),
    )
    .await?;
    for ((row, _, _), verdict) in accepted.iter().zip(outcomes.iter()) {
        verdicts.push(VerdictDto::from_domain(*row, verdict));
    }
    verdicts.sort_by_key(|verdict| verdict.row);
    Ok(Json(verdicts))
}

/// Money flow report parameters.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct MoneyFlowParams {
    /// Scope identifier.
    pub contour: Uuid,
    /// Scope composition version. By default — the latest.
    #[serde(default)]
    pub contour_version: Option<u32>,
    /// Inclusive start, ISO-8601.
    pub from: String,
    /// Inclusive end, ISO-8601.
    pub to: String,
    /// Which held rows, beside the journal, these figures are folded over.
    ///
    /// Absent — the journal alone, which is the default and stays it. `all` —
    /// the journal, plus every import session of the owner's that is still
    /// open. Otherwise a comma-separated list of import session identifiers,
    /// each taken from a response that handed it out.
    ///
    /// The answer echoes what it folded in `held_rows`, session by session,
    /// with the count of rows that produced no fact and are therefore missing
    /// from every figure here.
    #[serde(default)]
    pub held: Option<String>,
}

/// The flow of money over an interval.
#[utoipa::path(
    get,
    path = "/v1/reports/flow",
    params(MoneyFlowParams),
    responses(
        (status = 200, description = "Flow of money over the interval", body = MoneyFlowReportDto),
        (status = 404, description = "Scope or import session not found", body = ApiError),
        (status = 422, description = "Invalid interval, or an unreadable held-row scope", body = ApiError),
        (status = 500, description = "Money flow could not be built", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn flow_report(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiQuery(params): ApiQuery<MoneyFlowParams>,
) -> Result<Json<MoneyFlowReportDto>, ApiFailure> {
    let query = MoneyFlowQuery {
        contour: ContourId(params.contour),
        contour_version: params.contour_version.map(ContourVersion),
        from: parse_query_date("from", &params.from)?,
        to: parse_query_date("to", &params.to)?,
        held: parse_held_scope(params.held.as_deref())?,
    };
    let outcome = money_flow(&state.services, &principal, &query).await?;
    // No scoping: the projection admits no leg from outside the contour, so the
    // report cannot name an account it does not cover. The accounts are read for
    // the names the items carry, not to narrow them.
    let accounts = state.services.store.list_accounts(principal.owner).await?;
    let actions = iaam_app::actions::flow_diagnostics(
        &outcome.report,
        &accounts,
        outcome.categories_exist(),
    )?
    .iter()
    .map(|action| action_dto(action, &catalog))
    .collect();
    let dto = MoneyFlowReportDto::from_domain(&outcome, actions, &catalog)
        .map_err(iaam_app::error::AppError::from)?;
    Ok(Json(dto))
}

/// Investment contribution report parameters.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ContributionsParams {
    /// Scope identifier.
    pub contour: Uuid,
    /// Scope composition version. By default — the latest.
    #[serde(default)]
    pub contour_version: Option<u32>,
    /// Inclusive start, ISO-8601. By default the first day of the current year.
    #[serde(default)]
    pub from: Option<String>,
    /// Inclusive end, ISO-8601. By default today.
    #[serde(default)]
    pub to: Option<String>,
    /// Which held rows, beside the journal, these figures are folded over.
    ///
    /// Absent — the journal alone, which is the default and stays it. `all` —
    /// the journal, plus every import session of the owner's that is still
    /// open. Otherwise a comma-separated list of import session identifiers,
    /// each taken from a response that handed it out.
    #[serde(default)]
    pub held: Option<String>,
}

/// Investment contributions and withdrawals per month and per broker.
#[utoipa::path(
    get,
    path = "/v1/reports/contributions",
    params(ContributionsParams),
    responses(
        (status = 200, description = "Contributions and withdrawals per month and per broker", body = ContributionsReportDto),
        (status = 404, description = "Scope or import session not found", body = ApiError),
        (status = 422, description = "Invalid interval, or an unreadable held-row scope", body = ApiError),
        (status = 500, description = "Contribution report could not be built", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn contributions_report(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiQuery(params): ApiQuery<ContributionsParams>,
) -> Result<Json<ContributionsReportDto>, ApiFailure> {
    let query = ContributionQuery {
        contour: ContourId(params.contour),
        contour_version: params.contour_version.map(ContourVersion),
        from: params
            .from
            .as_deref()
            .map(|value| parse_query_date("from", value))
            .transpose()?,
        to: params
            .to
            .as_deref()
            .map(|value| parse_query_date("to", value))
            .transpose()?,
        held: parse_held_scope(params.held.as_deref())?,
    };
    let outcome = contributions(&state.services, &principal, &query).await?;
    let dto = ContributionsReportDto::from_domain(&outcome, &catalog)
        .map_err(iaam_app::error::AppError::Contribution)?;
    Ok(Json(dto))
}

#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct BalancesParams {
    /// Scope identifier.
    pub contour: Uuid,
    /// Scope composition version. By default — the latest.
    #[serde(default)]
    pub contour_version: Option<u32>,
    /// Report date in YYYY-MM-DD format.
    pub as_of: String,
    /// Which held rows, beside the journal, these figures are folded over.
    ///
    /// Absent — the journal alone, which is the default and stays it. `all` —
    /// the journal, plus every import session of the owner's that is still
    /// open. Otherwise a comma-separated list of import session identifiers,
    /// each taken from a response that handed it out.
    ///
    /// The answer echoes what it folded in `held_rows`, session by session,
    /// with the count of rows that produced no fact and are therefore missing
    /// from every figure here.
    #[serde(default)]
    pub held: Option<String>,
}

/// Account balances at a date.
///
/// Cash and positions by contour account.
///
/// This answer has one figure per account and currency, not a total. For the
/// same fold regrouped with the totals a caller can read, follow
/// `/v1/reports/assets`.
#[utoipa::path(
    get,
    path = "/v1/reports/balances",
    params(BalancesParams),
    responses(
        (status = 200, description = "Cash and positions by account, and the scope's negative cash", body = BalancesReportDto),
        (status = 404, description = "Scope or import session not found", body = ApiError),
        (status = 422, description = "Invalid report date, or an unreadable held-row scope", body = ApiError),
        (status = 500, description = "Balances could not be built", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn balances_report(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiQuery(params): ApiQuery<BalancesParams>,
) -> Result<Json<BalancesReportDto>, ApiFailure> {
    let as_of = parse_query_date("as_of", &params.as_of)?;
    let outcome = account_balances(
        &state.services,
        &principal,
        ContourId(params.contour),
        params.contour_version.map(ContourVersion),
        as_of,
        &parse_held_scope(params.held.as_deref())?,
    )
    .await?;
    Ok(Json(BalancesReportDto::from_domain(
        &outcome.report,
        &outcome.held_rows,
        &catalog,
    )))
}

/// What the owner holds at a date.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct AssetSnapshotParams {
    /// Scope identifier.
    pub contour: Uuid,
    /// Scope composition version. By default — the latest.
    #[serde(default)]
    pub contour_version: Option<u32>,
    /// Report date in YYYY-MM-DD format.
    pub as_of: String,
    /// Which held rows, beside the journal, these figures are folded over.
    ///
    /// Absent — the journal alone, which is the default and stays it. `all` —
    /// the journal, plus every import session of the owner's that is still
    /// open. Otherwise a comma-separated list of import session identifiers,
    /// each taken from a response that handed it out.
    ///
    /// The answer echoes what it folded in `held_rows`, session by session,
    /// with the count of rows that produced no fact and are therefore missing
    /// from every figure here.
    #[serde(default)]
    pub held: Option<String>,
}

/// Maximum number of report dates one series request may contain.
///
/// Report bodies include confidence, population, held rows and one row per
/// account, so a series is bounded before any per-date report is built.
pub const MAX_REPORT_SERIES_DATES: usize = 31;

/// Shared query parameters for the balances and assets report series.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ReportSeriesParams {
    /// Scope identifier.
    pub contour: Uuid,
    /// Scope composition version. By default — the latest.
    #[serde(default)]
    pub contour_version: Option<u32>,
    /// Report dates in YYYY-MM-DD format, comma-separated and in response order.
    pub as_of: String,
    /// Held-row selection, as on the single-date report routes.
    #[serde(default)]
    pub held: Option<String>,
}

/// What the owner holds at a date, grouped by the class of cash he declared.
///
/// The same fold as `/v1/reports/balances`, regrouped: the rows in `accounts`
/// are that report's rows, and every total is folded from them in the core.
/// A second path to a total could disagree with the rows it summarises.
#[utoipa::path(
    get,
    path = "/v1/reports/assets",
    params(AssetSnapshotParams),
    responses(
        (status = 200, description = "Cash by class, positions at the prices the journal holds, \
                                      and the whole", body = AssetSnapshotDto),
        (status = 404, description = "Scope or import session not found", body = ApiError),
        (status = 422, description = "Invalid report date, or an unreadable held-row scope", body = ApiError),
        (status = 500, description = "Snapshot could not be built", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn asset_snapshot_report(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiQuery(params): ApiQuery<AssetSnapshotParams>,
) -> Result<Json<AssetSnapshotDto>, ApiFailure> {
    let as_of = parse_query_date("as_of", &params.as_of)?;
    let outcome = asset_snapshot(
        &state.services,
        &principal,
        ContourId(params.contour),
        params.contour_version.map(ContourVersion),
        as_of,
        &parse_held_scope(params.held.as_deref())?,
    )
    .await?;
    Ok(Json(AssetSnapshotDto::from_domain(
        &outcome.snapshot,
        &outcome.held_rows,
        &catalog,
    )))
}

/// Account balances for several dates in the order requested.
///
/// The route is all-or-nothing: a failed date aborts the request because a
/// partial perimeter history is not actionable as the comparison the caller
/// asked for, while each successful entry is the complete single-date answer.
#[utoipa::path(
    get,
    path = "/v1/reports/balances/series",
    params(ReportSeriesParams),
    responses(
        (status = 200, description = "Complete balances report for each requested date, in request order", body = BalancesReportSeriesDto),
        (status = 404, description = "Scope or import session not found", body = ApiError),
        (status = 422, description = "Invalid report date, duplicate date, too many dates, or an unreadable held-row scope", body = ApiError),
        (status = 500, description = "Balances could not be built", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn balances_report_series(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiQuery(params): ApiQuery<ReportSeriesParams>,
) -> Result<Json<BalancesReportSeriesDto>, ApiFailure> {
    let dates = parse_report_series_dates(&params.as_of)?;
    let held = parse_held_scope(params.held.as_deref())?;
    let mut reports = Vec::with_capacity(dates.len());
    for as_of in dates {
        let outcome = account_balances(
            &state.services,
            &principal,
            ContourId(params.contour),
            params.contour_version.map(ContourVersion),
            as_of,
            &held,
        )
        .await?;
        reports.push(BalancesReportSeriesEntryDto {
            as_of,
            report: BalancesReportDto::from_domain(&outcome.report, &outcome.held_rows, &catalog),
        });
    }
    Ok(Json(BalancesReportSeriesDto { reports }))
}

/// Asset snapshots for several dates in the order requested.
///
/// The route is all-or-nothing: a failed date aborts the request because a
/// partial perimeter history is not actionable as the comparison the caller
/// asked for, while each successful entry is the complete single-date answer.
#[utoipa::path(
    get,
    path = "/v1/reports/assets/series",
    params(ReportSeriesParams),
    responses(
        (status = 200, description = "Complete asset snapshot for each requested date, in request order", body = AssetSnapshotSeriesDto),
        (status = 404, description = "Scope or import session not found", body = ApiError),
        (status = 422, description = "Invalid report date, duplicate date, too many dates, or an unreadable held-row scope", body = ApiError),
        (status = 500, description = "Snapshot could not be built", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn asset_snapshot_report_series(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiQuery(params): ApiQuery<ReportSeriesParams>,
) -> Result<Json<AssetSnapshotSeriesDto>, ApiFailure> {
    let dates = parse_report_series_dates(&params.as_of)?;
    let held = parse_held_scope(params.held.as_deref())?;
    let mut reports = Vec::with_capacity(dates.len());
    for as_of in dates {
        let outcome = asset_snapshot(
            &state.services,
            &principal,
            ContourId(params.contour),
            params.contour_version.map(ContourVersion),
            as_of,
            &held,
        )
        .await?;
        reports.push(AssetSnapshotSeriesEntryDto {
            as_of,
            report: AssetSnapshotDto::from_domain(&outcome.snapshot, &outcome.held_rows, &catalog),
        });
    }
    Ok(Json(AssetSnapshotSeriesDto { reports }))
}

/// Returns report parameters.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ReturnsParams {
    /// Scope identifier.
    pub contour: Uuid,
    /// Scope composition version. By default — the latest.
    #[serde(default)]
    pub contour_version: Option<u32>,
    /// Report date in YYYY-MM-DD format. By default — today.
    #[serde(default)]
    #[param(value_type = Option<String>, format = Date, example = "2026-01-01")]
    pub as_of: Option<String>,
    /// Report currency.
    pub currency: CurrencyDto,
    /// Which held rows, beside the journal, these figures are folded over.
    ///
    /// Absent — the journal alone, which is the default and stays it. `all` —
    /// the journal, plus every import session of the owner's that is still
    /// open. Otherwise a comma-separated list of import session identifiers,
    /// each taken from a response that handed it out.
    ///
    /// The answer echoes what it folded in `held_rows`, session by session,
    /// with the count of rows that produced no fact and are therefore missing
    /// from every figure here.
    #[serde(default)]
    pub held: Option<String>,
}

/// Returns report **before tax**.
#[utoipa::path(
    get,
    path = "/v1/reports/returns",
    params(ReturnsParams),
    responses(
        (status = 200, description = "Report", body = ReturnsAnswerDto),
        (status = 404, description = "Scope or import session not found", body = ApiError),
        (status = 500, description = "Invariant violated", body = ApiError),
        (status = 422, description = "Request could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn returns_report(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiQuery(params): ApiQuery<ReturnsParams>,
) -> Result<Json<ReturnsAnswerDto>, ApiFailure> {
    let query = ReturnsQuery {
        contour: ContourId(params.contour),
        contour_version: params.contour_version.map(ContourVersion),
        as_of: parse_as_of(params.as_of.as_deref())?,
        report_currency: params.currency.to_domain(),
        // The use case reads official exchange rates from MarketStore: the server
        // knows neither the adapter nor the source format.
        fx: FxTable::new(FxSource::CbrOfficial),
        lot_rule: LotRuleVersion(1),
        held: parse_held_scope(params.held.as_deref())?,
    };
    let outcome = returns(&state.services, &principal, &query).await?;
    Ok(Json(ReturnsAnswerDto::from_domain(&outcome, &catalog)))
}

/// Exchange rates supplied with the report request.
///
/// This is an explicit path for an owner-supplied source: the response is marked
/// `owner_supplied` and is not mixed with the official route above.
#[utoipa::path(
    post,
    path = "/v1/reports/returns",
    params(ReturnsParams),
    request_body = Vec<FxRateDto>,
    responses(
        (status = 200, description = "Report using the specified exchange rates", body = ReturnsAnswerDto),
        (status = 404, description = "Scope or import session not found", body = ApiError),
        (status = 422, description = "Invalid exchange rate", body = ApiError),
        (status = 400, description = "Request body could not be read", body = ApiError),
        (status = 413, description = "Request body exceeds the limit", body = ApiError),
        (status = 415, description = "Body sent without Content-Type: application/json", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn returns_report_with_rates(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Extension(catalog): Extension<Arc<ActionCatalog>>,
    ApiQuery(params): ApiQuery<ReturnsParams>,
    ApiJson(rates): ApiJson<Vec<FxRateDto>>,
) -> Result<Json<ReturnsAnswerDto>, ApiFailure> {
    let mut fx = FxTable::new(FxSource::OwnerSupplied);
    for rate in &rates {
        let parsed = rate.rate.parse::<Decimal>().map_err(|_| {
            ApiFailure::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                ApiError::simple("invalid_request", "exchange rate must be a decimal number")
                    .about("rate")
                    .expecting("decimal number represented as a string")
                    .receiving(rate.rate.clone()),
            )
        })?;
        fx = fx.with_rate(
            rate.base.to_domain(),
            rate.quote.to_domain(),
            rate.date,
            Dec::new(parsed),
        );
    }

    let query = ReturnsQuery {
        contour: ContourId(params.contour),
        contour_version: params.contour_version.map(ContourVersion),
        as_of: parse_as_of(params.as_of.as_deref())?,
        report_currency: params.currency.to_domain(),
        fx,
        lot_rule: LotRuleVersion(1),
        held: parse_held_scope(params.held.as_deref())?,
    };
    let outcome = returns(&state.services, &principal, &query).await?;
    Ok(Json(ReturnsAnswerDto::from_domain(&outcome, &catalog)))
}

fn instrument_dto(instrument: iaam_app::ports::InstrumentView) -> InstrumentDto {
    InstrumentDto {
        id: instrument.id.inner().to_string(),
        kind: instrument.kind,
        symbol: instrument.symbol,
        title: instrument.title,
        denomination_currency: instrument.denomination_currency,
        settlement_currency: instrument.settlement_currency,
        quote_currency: instrument.quote_currency,
        blocked_tca_flag: instrument.blocked_tca_flag,
        metadata: instrument
            .metadata
            .map(|metadata| crate::dto::InstrumentMetadataDto {
                mic: metadata.mic,
                board: metadata.board,
                lot: metadata.lot,
                price_decimals: metadata.price_decimals,
            }),
    }
}

fn document_dto(document: UploadedDocument) -> DocumentDto {
    let (period_from, period_to) = document
        .period
        .map_or((None, None), |period| (Some(period.from), Some(period.to)));
    DocumentDto {
        document_hash: document.document_hash,
        source: document.source.inner(),
        broker: document.broker.code().to_owned(),
        format: document.format.code().to_owned(),
        parser_version: document.parser_version.0,
        period_from,
        period_to,
        rows: document
            .rows
            .into_iter()
            .map(|row| VerdictDto::from_domain(row.row as usize, &row.verdict))
            .collect(),
    }
}

fn reconciliation_status_dto(status: &ReconciliationStatus) -> ReconciliationStatusDto {
    ReconciliationStatusDto::from_domain(status)
}

fn parse_knowledge_as_of(value: Option<&str>) -> Result<OffsetDateTime, ApiFailure> {
    let Some(value) = value else {
        return Ok(OffsetDateTime::now_utc());
    };
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map_err(|_| invalid_field("knowledge_as_of", "RFC 3339", value.to_owned()))
}

fn market_price_dto(
    view: iaam_app::scenarios::market_reference::MarketPriceView,
) -> MarketPriceDto {
    MarketPriceDto {
        instrument: view.instrument.inner(),
        board: view.board,
        session: view.session,
        kind: view.kind,
        value: view.value,
        currency: view.currency,
        recorded_quotation_basis: view.recorded_quotation_basis,
        quotation_basis_status: QuotationBasisStatusDto::from_domain(view.quotation_basis_status),
        quotation_basis: QuotationBasisDto::from_domain(view.quotation_basis),
        basis_evidence: (!view.basis_evidence.is_empty()).then_some(view.basis_evidence),
        date: view.date,
        source: view.source,
        observed_at: view.observed_at,
        quality: view.quality,
    }
}

fn market_fx_dto(view: iaam_app::scenarios::market_reference::MarketFxView) -> MarketFxDto {
    MarketFxDto {
        base: CurrencyDto::from_domain(view.base),
        quote: CurrencyDto::from_domain(view.quote),
        nominal: view.nominal,
        value: view.value,
        unit_rate: view.unit_rate,
        date: view.date,
        source: view.source,
        observed_at: view.observed_at,
        quality: view.quality,
    }
}

fn market_key_rate_dto(
    view: iaam_app::scenarios::market_reference::MarketKeyRateView,
) -> MarketKeyRateDto {
    MarketKeyRateDto {
        value: view.value,
        from: view.from,
        until: view.until,
        source: view.source,
        observed_at: view.observed_at,
        quality: view.quality,
        boundary: view.boundary,
    }
}

fn parse_category_matcher(value: CategoryMatcherDto) -> CategoryMatcher {
    match value {
        CategoryMatcherDto::Row(key) => CategoryMatcher::Row { key },
        CategoryMatcherDto::SourceCategory(value) => CategoryMatcher::SourceCategory { value },
        CategoryMatcherDto::DescriptionEquals(text) => CategoryMatcher::Description {
            text,
            mode: DescriptionMatchMode::Equals,
        },
        CategoryMatcherDto::DescriptionStartsWith(text) => CategoryMatcher::Description {
            text,
            mode: DescriptionMatchMode::StartsWith,
        },
        CategoryMatcherDto::DescriptionContains(text) => {
            CategoryMatcher::DescriptionContains { text }
        }
    }
}
/// The event-selecting fields shared by the row and aggregate journal routes.
macro_rules! journal_params {
    ($(#[$attrs:meta])* ; $name:ident { $($extra:tt)* }) => {
        $(#[$attrs])*
        pub struct $name {
            /// Only events whose own `account` column is this account. It does not
            /// include an event recorded against another account whose leg posts here;
            /// use `touching` for that question.
            #[serde(default)]
            pub account: Option<Uuid>,
            /// Only events that touched this account: the event's own account or any
            /// account carried by one of its legs. This is the event set a report fold
            /// uses for an account, while `account` asks only where the event is filed.
            #[serde(default)]
            pub touching: Option<Uuid>,
            /// Comma-separated closed vocabulary of event kinds. It selects an
            /// event when its own kind matches any value; it does not narrow the
            /// event's legs.
            #[serde(default)]
            pub kind: Option<String>,
            /// Comma-separated ISO currency codes. It selects an event when any
            /// leg carries a matching money currency; the whole event returns,
            /// including legs in other currencies.
            #[serde(default)]
            pub currency: Option<String>,
            /// Only events whose recorded source is exactly this identifier, the
            /// same value published as `source` on a row. Distinct from
            /// `source_account` + `source_channel`, which derive a declared
            /// source; when both a direct `source` and a declaration are supplied,
            /// both conditions apply and a mismatch selects nothing.
            #[serde(default)]
            pub source: Option<Uuid>,
            /// Only events whose recorded reader (parser version) is exactly this
            /// value, the same value published as `reader` on a row — for example
            /// `tinkoff-xlsx/1`, `finam-xls/2`, `profile/<id>/<version>`,
            /// `ingest/manual/1` or `correction/1`.
            #[serde(default)]
            pub reader: Option<String>,
            /// Account of the source the caller declared when it submitted. Supplied
            /// together with `source_channel`; the pair is how a caller asks what one
            /// import put in.
            #[serde(default)]
            pub source_account: Option<Uuid>,
            /// Channel of the declared source: `file`, `paste`, `manual`.
            #[serde(default)]
            pub source_channel: Option<String>,
            /// Label of the declared import. Supplied together with `source_account`
            /// and `source_channel`; this is the declaration a caller that submitted
            /// the import already holds, and the route derives the same import identity
            /// that retraction takes. The UUID form in `import` remains available.
            #[serde(default)]
            pub source_label: Option<String>,
            /// The declared import that carried the rows. This is the identity a
            /// retraction takes; it is not the session that happened to commit them.
            #[serde(default)]
            pub import: Option<Uuid>,
            /// The import session whose commit wrote the rows. Narrower than the
            /// declared source, which covers every import that came through one
            /// channel: this names one act of importing, and it is the identifier
            /// `POST /v1/import-sessions` returned; every journal row carries it back.
            #[serde(default)]
            pub import_session: Option<Uuid>,
            /// The standing classification rule that filed the rows.
            ///
            /// One decision of yours becomes a rule, and the rule then files rows
            /// automatically — rows you never see one by one. This returns that group,
            /// so a row that turns out wrong can be found among the others the same
            /// decision reached instead of by reading a whole import.
            ///
            /// It narrows alongside the other filters rather than replacing them: an
            /// account, a date interval and a rule together ask what that rule did on
            /// that account in that month.
            ///
            /// Rows the rule did not file are outside every value of it, including rows
            /// nothing recorded a settlement for at all.
            #[serde(default)]
            pub settled_by_rule: Option<Uuid>,
            /// Only events the owner's category rules assign to this
            /// category. The store rebuilds the projection first if it is
            /// stale against his current rules, so this never quietly
            /// answers from a rule set he has since changed. Mutually
            /// exclusive with `uncategorised`.
            #[serde(default)]
            pub category: Option<Uuid>,
            /// Only events with no category assignment at all — the honest
            /// absence, never a sentinel category. Mutually exclusive with
            /// `category`.
            #[serde(default)]
            pub uncategorised: Option<bool>,
            /// Only events that are a movement whose far endpoint is this
            /// account: a transfer read from one of its own two ends, naming
            /// the other. Deliberately narrower than `touching`, which is
            /// symmetric and also matches this account as the near side — a
            /// transfer Main to Savings read from Main is matched by
            /// `counterparty=Savings` and not by `counterparty=Main`.
            #[serde(default)]
            pub counterparty: Option<Uuid>,
            /// Inclusive start of the effective-date interval, YYYY-MM-DD.
            #[serde(default)]
            #[param(value_type = Option<String>, format = Date)]
            pub from: Option<String>,
            /// Inclusive end of the effective-date interval, YYYY-MM-DD.
            #[serde(default)]
            #[param(value_type = Option<String>, format = Date)]
            pub to: Option<String>,
            $($extra)*
        }
    };
}
journal_params!(
/// Journal read parameters. Every filter is optional and they combine.
    #[derive(Debug, Clone, Deserialize, IntoParams)]
    #[serde(deny_unknown_fields)]
    #[into_params(parameter_in = Query)]
    ; JournalParams {
        /// Only events relevant to this contour (where contour classification is
        /// not `Irrelevant`). Defaults to the contour's latest version when
        /// `contour_version` is omitted. Filtering happens after reading one
        /// bounded store page (`limit` rows), so a filtered page may be short
        /// or empty while `next` is present; callers must follow `next` until
        /// it is absent.
        #[serde(default)]
        pub contour: Option<Uuid>,
        /// Version of `contour` to classify against. Refused without `contour`.
        #[serde(default)]
        pub contour_version: Option<u32>,
        /// Only standing events that contribute to `MoneyFlow::not_decomposed`
        /// in `/v1/reports/flow` for `contour`: `CashOut`/`Refund` with no
        /// matched category rule (`NoRuleMatched`), or `CashTransfer` leaving
        /// the contour (`ExternalTransfer`), with a cash leg inside the contour.
        ///
        /// Distinct from `uncategorised=true`, which checks only the absence of
        /// a row in `event_category_assignments` regardless of contour,
        /// direction, event kind, or supersession. When `to` is supplied,
        /// supersession is resolved through `to` to match `/v1/reports/flow`.
        /// Filtering happens after reading one bounded store page (`limit`
        /// rows), so a filtered page may be short or empty while `next` is
        /// present; follow `next` until absent. Requires `contour`; mutually
        /// exclusive with `category`, `uncategorised`, and `stands=false`.
        #[serde(default)]
        pub undecomposed: Option<bool>,
        /// Whether to include only rows in the effective set (`true`) or only
        /// withdrawn rows and correction markers (`false`). Omitted returns every
        /// row. Filtering happens after resolution, so a filtered page may contain
        /// fewer rows or none while `next` is present; callers must follow `next`
        /// until it is absent.
        #[serde(default)]
        pub stands: Option<bool>,
        /// The client key supplied at ingest. It addresses at most one event, so a
        /// key that matches nothing is reported as a missing resource rather than
        /// as an empty page.
        #[serde(default)]
        pub idempotency_key: Option<String>,
        /// Position returned as `next` by an earlier page. Absent reads from the
        /// start of the journal.
        #[serde(default)]
        pub after: Option<String>,
        /// Rows per page, 1 to 1000. Absent means 50.
        #[serde(default)]
        #[param(minimum = 1, maximum = 1000)]
        pub limit: Option<u32>,
    }
);

journal_params!(
    #[derive(Debug, Clone, Deserialize, IntoParams)]
    #[serde(deny_unknown_fields)]
    #[into_params(parameter_in = Query)]
    ; JournalAggregateParams {
        /// Comma-separated closed vocabulary: account, currency, kind, month,
        /// source, reader.
        #[serde(default)]
        #[param(value_type = Option<String>, example = "account,currency")]
        pub group_by: Option<String>,
        /// Whether to include only rows in the effective set (`true`) or only
        /// withdrawn rows and correction markers (`false`). Omitted includes every
        /// event in the selected set. Filtering happens after resolution, before
        /// the aggregate fold; aggregate answers are never paginated.
        #[serde(default)]
        pub stands: Option<bool>,
        /// Position returned as `next` by an earlier page. Aggregate answers are
        /// never paginated; this exists only so a caller that sends it receives a
        /// named refusal rather than a generic unknown-field error.
        #[serde(default)]
        #[param(ignore = true)]
        pub after: Option<String>,
        /// Rows per page. Aggregate answers are never paginated; this exists only
        /// so a caller that sends it receives a named refusal rather than a generic
        /// unknown-field error.
        #[serde(default)]
        #[param(ignore = true)]
        pub limit: Option<u32>,
        /// The client key supplied at ingest. Aggregate answers do not resolve an
        /// idempotency key; this exists only so a caller that sends it receives a
        /// named refusal rather than a generic unknown-field error.
        #[serde(default)]
        #[param(ignore = true)]
        pub idempotency_key: Option<String>,
    }
);

/// Filters for the exact source-category vocabulary in the journal.
#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct JournalSourceCategoryParams {
    /// Only facts recorded against this account.
    #[serde(default)]
    pub account: Option<Uuid>,
    /// Inclusive start of the effective-date interval, YYYY-MM-DD.
    #[serde(default)]
    #[param(value_type = Option<String>, format = Date)]
    pub from: Option<String>,
    /// Inclusive end of the effective-date interval, YYYY-MM-DD.
    #[serde(default)]
    #[param(value_type = Option<String>, format = Date)]
    pub to: Option<String>,
}

/// The owner's journal events, a page at a time.
///
/// **These are journal events, not the operations that were submitted.** Ingest
/// normalises an operation into an event and keeps the event; the operation as
/// posted is not stored and cannot be handed back. A deposit submitted as an
/// operation comes back here as a `cash_in` event carrying one cash leg, and an
/// agent that reports it as "the operation" will misdescribe what the system
/// holds.
///
/// Every filter is optional. Without any, the whole journal is readable a page
/// at a time, oldest first, ordered by effective date and then by the order
/// within that date — the pair the journal's own uniqueness is built on, so a
/// page can neither skip nor repeat a row.
///
/// Rows the rule did not file are outside every value of it, including rows
/// nothing recorded a settlement for at all. Each row returned by this route
/// carries `rule_settlement`, which says which of those it is.
///
/// No number here is computed: legs are returned exactly as recorded and
/// nothing is summed.
#[utoipa::path(
    get,
    path = "/v1/journal/events",
    params(JournalParams),
    responses(
        (status = 200, description = "One page of journal events", body = JournalPageDto),
        (status = 404, description = "An idempotency key that addresses no event", body = ApiError),
        (status = 422, description = "A parameter could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_journal_events(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<JournalParams>,
) -> Result<Json<JournalPageDto>, ApiFailure> {
    let from = params
        .from
        .as_deref()
        .map(|value| parse_query_date("from", value))
        .transpose()?;
    let to = params
        .to
        .as_deref()
        .map(|value| parse_query_date("to", value))
        .transpose()?;
    let kinds = params
        .kind
        .as_deref()
        .map(parse_journal_kinds)
        .transpose()?;
    let currencies = params
        .currency
        .as_deref()
        .map(parse_journal_currencies)
        .transpose()?
        .unwrap_or_default();
    let source = declared_source_filter(params.source_account, params.source_channel)?;
    let declared_import =
        declared_import_filter(principal.owner, source.as_ref(), params.source_label)?;
    let page = read_journal_with_services(
        &state.services,
        &principal,
        JournalReadQuery {
            idempotency_key: params.idempotency_key,
            account: params.account.map(AccountId),
            touching: params.touching.map(AccountId),
            kinds: kinds.unwrap_or_default(),
            currencies,
            source,
            source_id: params.source.map(SourceId),
            reader: params.reader,
            import: params.import.map(ImportId).or(declared_import),
            import_session: params.import_session.map(ImportSessionId),
            settled_by_rule: params.settled_by_rule.map(ClassificationRuleId),
            category: params.category.map(CategoryId),
            uncategorised: params.uncategorised.unwrap_or(false),
            contour: params.contour.map(ContourId),
            contour_version: params.contour_version.map(ContourVersion),
            undecomposed: params.undecomposed.unwrap_or(false),
            counterparty: params.counterparty.map(AccountId),
            stands: params.stands,
            from,
            to,
            after: params.after,
            limit: params.limit,
        },
    )
    .await?;
    Ok(Json(JournalPageDto {
        rows: page
            .rows
            .iter()
            .map(JournalEventReadDto::from_domain)
            .collect(),
        next: page.next,
    }))
}

/// Aggregate journal movement over the selected event set.
///
/// Filters select events first. The fold then runs over every cash-bearing leg
/// of those events, and `group_by=account` or `currency` uses each leg's own
/// account or currency, not the event's filing account. `group_by=source` and
/// `group_by=reader` use the event's provenance. This is the same
/// event-then-leg basis used by the reports.
///
/// The answer is movement over the filtered window, not a balance. It does not
/// read opening assertions; the balances report is the route that answers what
/// is held at a date. Group results are never paginated. More than
/// [`iaam_app::scenarios::journal::MAX_AGGREGATE_GROUPS`] groups is refused with
/// the count and the narrowing filters needed to make the answer bounded.
#[utoipa::path(
    get,
    path = "/v1/journal/aggregate",
    params(JournalAggregateParams),
    responses(
        (status = 200, description = "Journal movement aggregates", body = JournalAggregateDto),
        (status = 422, description = "A parameter or aggregate group ceiling was refused", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn aggregate_journal_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<JournalAggregateParams>,
) -> Result<Json<JournalAggregateDto>, ApiFailure> {
    if params.after.is_some() || params.limit.is_some() || params.idempotency_key.is_some() {
        return Err(invalid_field(
            "paging",
            "aggregate requests do not accept after, limit, or idempotency_key",
            "present".to_owned(),
        ));
    }
    let from = params
        .from
        .as_deref()
        .map(|value| parse_query_date("from", value))
        .transpose()?;
    let to = params
        .to
        .as_deref()
        .map(|value| parse_query_date("to", value))
        .transpose()?;
    let kinds = params
        .kind
        .as_deref()
        .map(parse_journal_kinds)
        .transpose()?;
    let currencies = params
        .currency
        .as_deref()
        .map(parse_journal_currencies)
        .transpose()?
        .unwrap_or_default();
    let source = declared_source_filter(params.source_account, params.source_channel)?;
    let declared_import =
        declared_import_filter(principal.owner, source.as_ref(), params.source_label)?;
    let group_by = parse_aggregate_group_by(params.group_by.as_deref())?;
    let aggregate = aggregate_journal(
        state.services.store.as_ref(),
        principal.owner,
        JournalAggregateQuery {
            account: params.account.map(AccountId),
            touching: params.touching.map(AccountId),
            kinds: kinds.unwrap_or_default(),
            currencies,
            source,
            source_id: params.source.map(SourceId),
            reader: params.reader,
            import: params.import.map(ImportId).or(declared_import),
            import_session: params.import_session.map(ImportSessionId),
            settled_by_rule: params.settled_by_rule.map(ClassificationRuleId),
            category: params.category.map(CategoryId),
            uncategorised: params.uncategorised.unwrap_or(false),
            counterparty: params.counterparty.map(AccountId),
            stands: params.stands,
            from,
            to,
            group_by,
        },
    )
    .await?;
    Ok(Json(JournalAggregateDto::from_domain(&aggregate)))
}

fn parse_aggregate_group_by(
    value: Option<&str>,
) -> Result<Vec<JournalAggregateGroupBy>, ApiFailure> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_empty() {
        return Err(invalid_field(
            "group_by",
            "a comma-separated list of account, currency, kind, month, source, or reader",
            value.to_owned(),
        ));
    }
    value
        .split(',')
        .map(|part| match part {
            "account" => Ok(JournalAggregateGroupBy::Account),
            "currency" => Ok(JournalAggregateGroupBy::Currency),
            "kind" => Ok(JournalAggregateGroupBy::Kind),
            "month" => Ok(JournalAggregateGroupBy::Month),
            "source" => Ok(JournalAggregateGroupBy::Source),
            "reader" => Ok(JournalAggregateGroupBy::Reader),
            _ => Err(invalid_field(
                "group_by",
                "a comma-separated list of account, currency, kind, month, source, or reader",
                value.to_owned(),
            )),
        })
        .collect()
}

/// The exact source-category words recorded in the owner's journal.
///
/// Values are returned verbatim and sorted by the store. The optional scope is
/// the same account and inclusive effective-date interval a journal reader can
/// use; no source value is normalised because category matchers are exact.
#[utoipa::path(
    get,
    path = "/v1/journal/source-categories",
    params(JournalSourceCategoryParams),
    responses(
        (status = 200, description = "Distinct source-category values", body = Vec<String>),
        (status = 422, description = "A parameter could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_journal_source_categories_route(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<JournalSourceCategoryParams>,
) -> Result<Json<Vec<String>>, ApiFailure> {
    let from = params
        .from
        .as_deref()
        .map(|value| parse_query_date("from", value))
        .transpose()?;
    let to = params
        .to
        .as_deref()
        .map(|value| parse_query_date("to", value))
        .transpose()?;
    let values = list_journal_source_categories(
        state.services.store.as_ref(),
        principal.owner,
        params.account.map(AccountId),
        from,
        to,
    )
    .await?;
    Ok(Json(values))
}

/// The owner's decision record: who acted, what was settled, and what undoes it.
///
/// This view is deliberately not a scope-filtered queue. It is the owner's
/// after-the-fact audit, and an agent cannot use it to turn a call's acceptance
/// into permission to read the owner's history.
#[derive(Debug, Clone, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct DecisionParams {
    /// Inclusive lower bound on the recording date, YYYY-MM-DD.
    #[serde(default)]
    #[param(value_type = Option<String>, format = Date)]
    pub from: Option<String>,
    /// Inclusive upper bound on the recording date, YYYY-MM-DD.
    #[serde(default)]
    #[param(value_type = Option<String>, format = Date)]
    pub to: Option<String>,
}

impl crate::extract::QueryRequirements for ActionsParams {
    const REQUIRED: &'static [&'static str] = &[];
}

impl crate::extract::QueryRequirements for MarketPricesParams {
    const REQUIRED: &'static [&'static str] = &["instrument", "board", "session", "from", "to"];
}

impl crate::extract::QueryRequirements for MarketFxParams {
    const REQUIRED: &'static [&'static str] = &["base", "quote", "from", "to"];
}

impl crate::extract::QueryRequirements for MarketKeyRateParams {
    const REQUIRED: &'static [&'static str] = &["from", "to"];
}

impl crate::extract::QueryRequirements for IngestCsvParams {
    const REQUIRED: &'static [&'static str] = &[];
}

impl crate::extract::QueryRequirements for MoneyFlowParams {
    const REQUIRED: &'static [&'static str] = &["contour", "from", "to"];
}

impl crate::extract::QueryRequirements for ContributionsParams {
    const REQUIRED: &'static [&'static str] = &["contour"];
}

impl crate::extract::QueryRequirements for ReportSeriesParams {
    const REQUIRED: &'static [&'static str] = &["contour", "as_of"];
}
impl crate::extract::QueryRequirements for BalancesParams {
    const REQUIRED: &'static [&'static str] = &["contour", "as_of"];
}

impl crate::extract::QueryRequirements for AssetSnapshotParams {
    const REQUIRED: &'static [&'static str] = &["contour", "as_of"];
}

impl crate::extract::QueryRequirements for BlockedInstrumentParams {
    const REQUIRED: &'static [&'static str] = &["instrument"];
}

impl crate::extract::QueryRequirements for ReturnsParams {
    const REQUIRED: &'static [&'static str] = &["contour", "currency"];
}

impl crate::extract::QueryRequirements for JournalParams {
    const REQUIRED: &'static [&'static str] = &[];
}

impl crate::extract::QueryRequirements for JournalAggregateParams {
    const REQUIRED: &'static [&'static str] = &[];
}

impl crate::extract::QueryRequirements for JournalSourceCategoryParams {
    const REQUIRED: &'static [&'static str] = &[];
}

impl crate::extract::QueryRequirements for DecisionParams {
    const REQUIRED: &'static [&'static str] = &[];
}

#[utoipa::path(
    get,
    path = "/v1/decisions",
    params(DecisionParams),
    responses(
        (status = 200, description = "The owner's recorded decisions", body = Vec<DecisionDto>),
        (status = 403, description = "Owner scope required", body = ApiError),
        (status = 422, description = "A date parameter could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_decisions(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiQuery(params): ApiQuery<DecisionParams>,
) -> Result<Json<Vec<DecisionDto>>, ApiFailure> {
    if principal.scope != Scope::Owner {
        return Err(ApiFailure::forbidden(principal.scope.code()));
    }
    let from = params
        .from
        .as_deref()
        .map(|value| parse_query_date("from", value))
        .transpose()?;
    let to = params
        .to
        .as_deref()
        .map(|value| parse_query_date("to", value))
        .transpose()?;
    let records = state
        .services
        .store
        .list_decisions(principal.owner, DecisionQuery { from, to })
        .await?;
    Ok(Json(records.iter().map(DecisionDto::from_domain).collect()))
}

/// One operation's life: what it was when it arrived, and every act since.
///
/// The sibling of `GET /v1/journal/events`, and a different question rather than
/// a filter on it: the listing answers «which rows are there», this answers
/// «what happened to this one». Each step publishes the fact as it stood after
/// the act, in exactly the shape the listing returns, so the two routes can
/// never describe one fact differently.
///
/// **Any identifier of the operation opens the same history.** The original, the
/// replacement standing now and every reversal written along the way all name
/// one operation, so all of them answer alike: which handle the caller happens
/// to hold — the one an import returned, or the one a correction just handed
/// back — must not decide which question it may ask.
///
/// **Steps are oldest first**, because a history is read forwards: he wants to
/// see what the operation was before he sees what it became.
///
/// **There is no pagination, and none is coming.** The chain is one operation's
/// corrections; its length is the number of times the owner changed his mind
/// about one row, and a page boundary falling in the middle of a history would
/// hide the very thing the history exists to show. There is no `limit` and no
/// `after` here, and a caller written against the listing must not expect one.
///
/// This is a correction-chain view, not a transfer-pairing view. If the requested
/// event is a leg that was paired with another event, the counterpart is not
/// included here; its absence does not mean there is no counterpart. Joining the
/// paired legs requires a separate contract and is not performed by this route.
///
/// What this does not show is a category. A category is not recorded on the fact
/// — it is decided by the owner's category rules when a report is computed — so
/// «I filed this under the wrong category» is not a correction of an operation
/// and will never appear here.
#[utoipa::path(
    get,
    path = "/v1/journal/events/{event}/history",
    params(("event" = Uuid, Path, description = "Any event identifier of the operation: the original, the fact standing now, or a reversal written along the way")),
    responses(
        (status = 200, description = "The operation's correction history, oldest first, and the fact that counts now. This is not a transfer pairing view: if the event is a paired leg, its counterpart is not included, and its absence does not mean there is no counterpart", body = OperationHistoryDto),
        (status = 404, description = "An identifier that addresses no event of yours. An event of another owner reads the same way, deliberately: telling the two apart would confirm that a stranger's event exists", body = ApiError),
        (status = 422, description = "An identifier that could not be read", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn read_journal_event_history(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(event): ApiPath<Uuid>,
) -> Result<Json<OperationHistoryDto>, ApiFailure> {
    let history = read_operation_history(
        state.services.store.as_ref(),
        principal.owner,
        EventId(event),
    )
    .await?;
    Ok(Json(OperationHistoryDto::from_domain(&history)))
}

/// The two halves of a declared source travel together.
///
/// Half a source is not a narrower filter, it is a different question the
/// caller did not mean to ask: an account alone would silently widen the answer
/// to every channel, and a channel alone to every account.
fn declared_source_filter(
    account: Option<Uuid>,
    channel: Option<String>,
) -> Result<Option<DeclaredSource>, ApiFailure> {
    match (account, channel) {
        (None, None) => Ok(None),
        (Some(account), Some(channel)) => Ok(Some(DeclaredSource {
            account: AccountId(account),
            channel,
        })),
        (Some(_), None) => Err(missing_companion(
            "source_channel",
            "a channel, supplied together with source_account",
        )),
        (None, Some(_)) => Err(missing_companion(
            "source_account",
            "an account, supplied together with source_channel",
        )),
    }
}

/// Derive the import filter from the declaration a submitting caller already
/// holds. The UUID query parameter remains a second, published handle; this
/// path exists so a caller need not discover that UUID by scanning the journal.
fn declared_import_filter(
    owner: iaam_core::ids::OwnerId,
    source: Option<&DeclaredSource>,
    label: Option<String>,
) -> Result<Option<ImportId>, ApiFailure> {
    match (source, label) {
        (None, None) => Ok(None),
        (Some(source), Some(label)) => {
            let label =
                declared_label("source_label", Some(&label))?.expect("a supplied label is present");
            Ok(Some(ImportId::declared(
                owner,
                source.account,
                source.channel.trim(),
                label,
            )))
        }
        (None, Some(_)) => Err(missing_companion(
            "source_account",
            "an account, supplied with source_channel and source_label",
        )),
        (Some(_), None) => Ok(None),
    }
}

/// A parameter that is required because another one was supplied.
///
/// There is no `actual` to report — the field is absent, and echoing the
/// companion's value instead would name one field and quote another.
fn missing_companion(field: &'static str, expected: &'static str) -> ApiFailure {
    ApiFailure::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        // No `receiving`: the field is absent, and quoting the companion's
        // value instead would name one field and echo another.
        ApiError::simple(
            "invalid_request",
            format!("required query parameter {field} is missing"),
        )
        .about(field)
        .expecting(expected),
    )
}

/// Read the population a report is asked to answer over.
///
/// **One parameter, and no combination that has to be refused.** The rejected
/// shape was a pair — a word naming the population beside a list of sessions —
/// and it has a state a caller composes by accident: the list filled in and the
/// word left at its default, which reads as «include these» and answers over
/// the journal alone. A request whose plain reading differs from what it does
/// is the defect this whole feature exists to remove, so the shape that cannot
/// express it wins.
///
/// `all` is a quantifier over a set, not a name of a thing the owner named, so
/// §3.2 is untouched: no title is resolved here, and every identifier a caller
/// sends was copied out of an earlier response. It cannot collide with an
/// identifier either — a session is a UUID, and `all` is not one.
///
/// An empty value is refused rather than read as the default. A caller that
/// wrote the parameter meant something by it, and «you asked for nothing» is
/// not a reading of `held=`.
fn parse_held_scope(value: Option<&str>) -> Result<HeldScope, ApiFailure> {
    let Some(raw) = value else {
        return Ok(HeldScope::None);
    };
    if raw == "all" {
        return Ok(HeldScope::All);
    }
    let expected = "\"all\", or a comma-separated list of import session identifiers";
    if raw.is_empty() {
        return Err(invalid_field("held", expected, raw.to_owned()));
    }
    let mut sessions = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        let parsed =
            Uuid::parse_str(part).map_err(|_| invalid_field("held", expected, part.to_owned()))?;
        sessions.push(ImportSessionId(parsed));
    }
    Ok(HeldScope::Named(sessions))
}

fn parse_journal_kinds(value: &str) -> Result<Vec<String>, ApiFailure> {
    let expected = format!(
        "a comma-separated list of one or more of: {}",
        EventKind::discriminants().join(", ")
    );
    if value.is_empty() {
        return Err(invalid_field("kind", &expected, value.to_owned()));
    }
    value
        .split(',')
        .map(|part| {
            let part = part.trim();
            EventKind::discriminants()
                .contains(&part)
                .then(|| part.to_owned())
                .ok_or_else(|| invalid_field("kind", &expected, part.to_owned()))
        })
        .collect()
}

fn parse_journal_currencies(value: &str) -> Result<Vec<CurrencyCode>, ApiFailure> {
    value
        .split(',')
        .map(|part| parse_currency("currency", part.trim()))
        .collect()
}

fn parse_query_date(field: &'static str, value: &str) -> Result<Date, ApiFailure> {
    Date::parse(
        value,
        time::macros::format_description!("[year]-[month]-[day]"),
    )
    .map_err(|_| invalid_field(field, "YYYY-MM-DD", value.to_owned()))
}

fn parse_report_series_dates(value: &str) -> Result<Vec<Date>, ApiFailure> {
    let requested = value.split(',').count();
    if requested > MAX_REPORT_SERIES_DATES {
        return Err(invalid_field(
            "as_of",
            &format!("at most {MAX_REPORT_SERIES_DATES} dates; request asked for {requested}"),
            value.to_owned(),
        ));
    }

    let mut dates = Vec::with_capacity(requested);
    let mut seen = BTreeSet::new();
    for part in value.split(',') {
        let date = parse_query_date("as_of", part.trim())?;
        if !seen.insert(date) {
            return Err(invalid_field(
                "as_of",
                "each date named at most once",
                date.to_string(),
            ));
        }
        dates.push(date);
    }
    Ok(dates)
}

/// The currency vocabulary is closed and short, so the refusal publishes it.
///
/// The codes come from [`CurrencyCode::ALL`] rather than from the sentence
/// beside them: a sixth currency would otherwise be accepted by `from_code` and
/// withheld from the caller told which five it may send.
fn parse_currency(field: &'static str, value: &str) -> Result<CurrencyCode, ApiFailure> {
    CurrencyCode::from_code(value).ok_or_else(|| {
        ApiFailure::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::simple("invalid_request", format!("invalid field {field}"))
                .about(field)
                .expecting("RUB, USD, EUR, CNY or XAU")
                .receiving(value)
                .admitting(
                    CurrencyCode::ALL
                        .iter()
                        .map(|currency| InputAlternativeDto {
                            value: currency.code().to_owned(),
                            requires: Vec::new(),
                            consequence: None,
                        })
                        .collect(),
                ),
        )
    })
}

fn invalid_field(field: impl Into<String>, expected: &str, actual: String) -> ApiFailure {
    let field = field.into();
    ApiFailure::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        ApiError::simple("invalid_request", format!("invalid field {field}"))
            .about(field)
            .expecting(expected)
            .receiving(actual),
    )
}

fn invalid_rejection_body(rejection: Rejection) -> ApiError {
    let field = rejection.field;
    ApiError::simple("invalid_request", format!("invalid field {field}"))
        .about(field)
        .expecting(rejection.expected)
        .receiving(rejection.actual)
}
fn invalid_rejection(rejection: Rejection) -> ApiFailure {
    invalid_field(rejection.field, &rejection.expected, rejection.actual)
}

///
/// Separate function with an explicit `422` rejection: `serde` for `time::Date`
/// does not accept a «YYYY-MM-DD» string without a specified format, and silently
/// defaulting to «today» for an unrecognised date would produce a report for the wrong date.
fn parse_as_of(value: Option<&str>) -> Result<Option<Date>, ApiFailure> {
    let Some(raw) = value else {
        return Ok(None);
    };
    Date::parse(
        raw,
        time::macros::format_description!("[year]-[month]-[day]"),
    )
    .map(Some)
    .map_err(|_| {
        ApiFailure::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::simple(
                "invalid_request",
                "report date must be in YYYY-MM-DD format",
            )
            .about("as_of")
            .expecting("YYYY-MM-DD")
            .receiving(raw),
        )
    })
}

/// The channel a declaration names, refused when it names none.
///
/// Shared by every derivation below on purpose: the source and the import are
/// both built from this text, and two copies of the bound would eventually
/// admit a channel one derivation accepted and the other refused.
fn declared_channel(declared: &DeclaredSourceDto) -> Result<&str, ApiFailure> {
    let channel = declared.channel.trim();
    if channel.is_empty() || channel.len() > 32 {
        return Err(ApiFailure::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::simple("invalid_request", "channel must be 1..=32 characters")
                .about("source.channel")
                .expecting("a short channel name such as file, paste or manual")
                .receiving(declared.channel.clone()),
        ));
    }
    Ok(channel)
}

/// The source identity a declared source names, refused when it names none.
///
/// Shared by ingestion and by the import correction on purpose: the correction
/// reports the very source the import was written under, and two copies of this
/// derivation would eventually disagree about it.
///
/// The label is deliberately **not** part of it. Deduplication is scoped by the
/// source — a source operation identifier is unique within a source (§10.6) —
/// so a source that narrowed to one submission would stop one bank's
/// identifiers being compared across two of its own exports. What a retraction
/// needs is [`declared_import`], beside this and not inside it.
fn declared_source(
    owner: iaam_core::ids::OwnerId,
    account: AccountId,
    declared: &DeclaredSourceDto,
) -> Result<SourceId, ApiFailure> {
    let channel = declared_channel(declared)?;
    Ok(SourceId::declared(owner, account, channel))
}

/// The account a declaration names, however it named it.
///
/// A thin wrapper over the scenario, and the wrapping is the point: the tiering
/// that turns a printed identifier into one of the owner's accounts lives beside
/// the one that does it for a row's counterparty, so a batch cannot be declared
/// against one account while its rows resolve against another. The route holds
/// no rule of its own about what a source's identifier means.
///
/// Every derivation below takes the resolved account rather than the
/// declaration, so that the resolution happens exactly once per request: the
/// source and the import are both keyed on it, and deriving it twice is how two
/// keys for one import get written.
async fn declared_account(
    state: &ServerState,
    principal: &Principal,
    declared: &DeclaredSourceDto,
) -> Result<AccountDetailView, ApiFailure> {
    Ok(
        iaam_app::scenarios::import_session::resolve_declared_account(
            &state.services,
            principal,
            &declared.account,
        )
        .await?,
    )
}

/// The import identity a declaration names, or `None` when it names no import.
///
/// The single place the import key is derived, used by ingestion to stamp rows
/// and by the correction to find them again. Two copies of it would eventually
/// disagree about which import a retraction takes, and a retraction that took
/// the wrong rows cannot be undone by re-sending them.
fn declared_import(
    owner: iaam_core::ids::OwnerId,
    account: AccountId,
    declared: &DeclaredSourceDto,
) -> Result<Option<ImportId>, ApiFailure> {
    let channel = declared_channel(declared)?;
    let Some(label) = declared_label("source.label", declared.label.as_deref())? else {
        return Ok(None);
    };
    Ok(Some(ImportId::declared(owner, account, channel, label)))
}

/// The label an import is named by, refused when it names one it cannot mean.
///
/// Split out of [`declared_import`] for the reason [`declared_channel`] is
/// shared: the CSV route carries its label as a query parameter rather than
/// inside a declaration object, and two copies of the bound would eventually
/// admit a label one derivation accepted and the other refused. The label is
/// half the key of a destructive operation.
///
/// The field name is a parameter because it is the one thing that differs: the
/// caller must be sent to the value it actually wrote, and `source.label` names
/// nothing in a request that has no `source` object.
fn declared_label<'a>(field: &str, label: Option<&'a str>) -> Result<Option<&'a str>, ApiFailure> {
    let Some(trimmed) = label.map(str::trim) else {
        return Ok(None);
    };
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(invalid_field(
            field,
            "a label of 1 to 128 characters naming this import, such as a \
             statement period or an export file name",
            label.unwrap_or_default().to_owned(),
        ));
    }
    Ok(Some(trimmed))
}

/// Refuse a call the caller's scope does not reach, by the operation's own floor.
///
/// **The gate reads the same statement the queue publishes.** Every route named
/// by an [`OperationKey`] is guarded through here, so the authority a call
/// demands is written once — in [`required_scope`] — and the handler enforces
/// that statement rather than restating it.
///
/// The refusal is the one [`require_admin`] gives and the one the `may_submit`
/// tests gave before it: 403 naming the scope the caller holds. Nothing about
/// what a client sees on a refusal changes.
fn require(principal: &Principal, operation: OperationKey) -> Result<(), ApiFailure> {
    if principal.scope.admits(required_scope(operation)) {
        Ok(())
    } else {
        Err(ApiFailure::forbidden(principal.scope.code()))
    }
}

async fn record_decision(
    state: &ServerState,
    principal: &Principal,
    operation: OperationKey,
    subject: String,
    decision: serde_json::Value,
    undo: &str,
) -> Result<(), ApiFailure> {
    record_decision_named(
        state,
        principal,
        operation.as_str(),
        subject,
        decision,
        undo,
    )
    .await
}

/// Record one standing decision under the operation the route that made it
/// declares, by name.
///
/// **[`record_decision`] is this function with a key.** Every operation the
/// queue offers is an [`OperationKey`], and for those the key's own identifier
/// is the name — but not every reversible act is one the queue may raise, and
/// two are not: a route that publishes no floor of its own reads
/// [`require_submit`] and is declared in
/// [`WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY`], and the operation it records is
/// the identifier next to it in this file. Naming that operation by its own
/// identifier rather than by a key borrowed from a neighbouring act is the
/// difference between a review that says what happened and one that says
/// something else did.
///
/// The name is not resolved against anything: `decision_history.operation` is a
/// string, kept so a later contract change cannot rewrite what an earlier
/// decision was recorded as, and the identifier is the one the route publishes.
async fn record_decision_named(
    state: &ServerState,
    principal: &Principal,
    operation: &str,
    subject: String,
    decision: serde_json::Value,
    undo: &str,
) -> Result<(), ApiFailure> {
    state
        .services
        .store
        .record_decision(
            principal.owner,
            iaam_core::ids::PrincipalId(principal.token_id),
            operation.to_owned(),
            subject,
            decision,
            undo.to_owned(),
        )
        .await?;
    Ok(())
}

/// A call an agent may make because its record can be put back.
///
/// The same predicate [`iaam_app::ports::required_scope`] gives every reversible
/// operation, for routes that are not [`OperationKey`]s and so have no floor to
/// read. Deliberately the same predicate and not a second one: a route gated
/// here and an operation graded there must not be able to answer «may an agent
/// do this» differently — which is exactly what happened
/// (`iaam-xiy5`). `POST /v1/category-rules` is an `OperationKey`, graded by ADR
/// 0040 and admitted; `POST /v1/category-rules/preview` is not one, stayed
/// behind [`require_admin`], and was refused. So an agent could install a
/// standing rule and could not see what it would do first, and the only way left
/// to learn a rule's effect was to write it.
///
/// A preview is the most reversible call in this API — there is nothing to put
/// back, because nothing was done. A read is the same argument one step further:
/// neither the reach test nor the reversibility test ever said anything about
/// it, because it decides nothing and does nothing.
fn require_submit(principal: &Principal) -> Result<(), ApiFailure> {
    if principal.scope.may_submit() {
        Ok(())
    } else {
        Err(ApiFailure::forbidden(principal.scope.code()))
    }
}

/// Refuse a call to an owner-only route that no [`OperationKey`] names.
///
/// **Credentials are why this gate still exists** (ADR 0040 §3). Issuing a token
/// is not a fact in a journal and no correction reverses it; a deleted broker
/// access is one the owner must obtain and enter again. Reading the credential
/// inventory is part of the same thing, so `GET /v1/tokens` and
/// `GET /v1/broker-access` stay here.
///
/// Beside them are the routes the queue and the caveat register never offer —
/// aliases and declarations, instruments — so there is no second reader of their
/// authority and nothing for a floor to disagree with. That is an argument about
/// where authority is stated, not about whether an act can be put back, and it
/// is the argument `iaam-801g.1` is open on. A route that becomes an
/// [`OperationKey`] moves to [`require`] in the same edit, which is what
/// `every_offered_route_is_gated_by_the_floor_it_publishes` checks.
fn require_admin(principal: &Principal) -> Result<(), ApiFailure> {
    if principal.scope.may_administer() {
        Ok(())
    } else {
        Err(ApiFailure::forbidden(principal.scope.code()))
    }
}

/// Every write route that is deliberately not an [`OperationKey`], and why.
///
/// **The defect this closes is not that these routes are unofferable; it is that
/// nothing recorded which of two things was meant** (`iaam-ripl`). A route
/// outside the vocabulary is one of «decided not to be a key» or «nobody has
/// asked for it yet», and the two want opposite things from the next reader: the
/// first is an argument to answer before adding one, the second is an invitation
/// to. Written nowhere, both looked identical — a route with no key beside it —
/// and `iaam-1tij` is what that cost. The document channel sat here for a wave
/// looking exactly like a decision, and it was an omission; an agent learned the
/// ordinary way to import a cash statement from a specification or not at all.
///
/// So: a write route is either a key, or it is named here with the reason. The
/// two sets together must cover every write this file declares, which is what
/// `every_write_route_is_a_key_or_says_why_it_is_not` refuses to let drift.
///
/// **A write is a POST, a PUT, a DELETE or a PATCH**, because that is what a
/// guard can see. Three of the entries below are that method carrying no write
/// at all — a lookup, a preview, a report given exchange rates — and saying so
/// here is the point: «this changes nothing» is a judgement, and a judgement
/// belongs in a table rather than in whoever last read the handler.
///
/// The reason is one sentence and it names the thing it turns on. «Nobody asked»
/// is a legitimate entry and the most likely to become wrong, which is why it
/// says *what would have to be true* for the key to be wanted rather than
/// merely that nothing wants it today.
///
/// Owner-only administration — accounts' aliases and declarations, instruments,
/// tokens and broker access — shares one reason and it is the reason
/// [`require_admin`] states: the queue and the caveat register are about the
/// owner's money and these are about the shape of the instance, so there is no
/// second reader of their authority for a floor to disagree with.
pub const WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY: [(&str, &str); 39] = [
    (
        "rename_account",
        "Nothing computes that a name is wrong, so nothing can offer this. A title is the owner's own word for an account, and only he knows that the one he chose says card where the account holds an institution. A key states the floor of a call some item or caveat points at; there is no state from which a rename follows, and inventing one would mean this system deciding what he should call his own money.",
    ),
    (
        "resolve_instrument",
        "A read that takes a body: it answers which instrument a namespace, a value and a date name, and records nothing. A target is a call that changes something — see list_source_profiles.",
    ),
    (
        "preview_category_rule_route",
        "A read that takes a body: it says what a rule would match and writes no rule.",
    ),
    (
        "preview_import_answer",
        "A read that takes a body: it says what the standing decision an answer would keep would settle, and it keeps none, answers nothing and corrects nothing. It publishes the floor of the call it describes — answer_import_question — because an answerer that could not answer has no use for its forecast; that is the answering route's own key, read once, not a second authority stated here.",
    ),
    (
        "returns_report_with_rates",
        "A read that takes a body: the exchange rates are an input to the answer and are not kept.",
    ),
    (
        "correct_import",
        "Decided against. What an agent may retract depends on what the journal says it declared (conventions 4.5), and that bound is settled in iaam_app::scenarios::correction against the same read the reversal is computed from. A key states a floor and nothing else, so one here would publish an authority that is right for the owner and wrong for the agent on every import that is not its own.",
    ),
    (
        "sync_market",
        "Not asked for, and the register is where the argument has to start: the caveats for an unpriced position and an unvalued holding close on nothing on purpose, because this API records prices from sources and refuses to accept a value for a holding. Whether fetching a series closes one of them is that decision, not this one.",
    ),
    (
        "sync_portfolio_market",
        "Not asked for, and for the reason sync_market beside it carries: it is that route repeated over the portfolio, and the same open question — whether fetching a series closes the caveats for an unpriced position or an unvalued holding — decides whether either becomes a target. It publishes no authority of its own: every source it reads is published through the same run, lease and transaction as the single-source route.",
    ),
    (
        "state_import_control_figures",
        "Not asked for. provide_control_assertion offers record_owner_balance, which is the owner stating what an account held; this states what a document printed, and no computed state is about a control section nobody has transcribed. It becomes a key when a session's assessment publishes an item for the figures it was never given.",
    ),
    (
        "ingest_journal_events",
        "Not asked for. It takes facts already shaped as journal events, where ingest_operations — which is a key, and the one every item points at — takes them as operations; offering both from one item would be two spellings of one act in one list.",
    ),
    (
        "ingest_csv",
        "Not asked for. It takes iaam's own CSV and not an institution's export, and the queue's answer for a document is read_import_document, which reads one through a reviewed profile. A key here would offer a caller the channel that rejects the file it is holding.",
    ),
    (
        "upload_document",
        "Not asked for. The report channel records as it reads, and no computed state is about a broker report nobody sent: start_account_import offers sync_broker for the accounts that have a channel.",
    ),
    (
        "reparse_document",
        "Not asked for. It reads a kept document again after a parser is fixed, which is a repair the operator reaches for; nothing in the journal says a document should be read a second time.",
    ),
    (
        "confirm_transfer_pairing",
        "Not asked for as a target. The pairing is proposed on the read that finds it, and what it writes is two corrections, gated where every correction is.",
    ),
    (
        "create_instrument",
        "Reference data the owner curates. Nothing outstanding is about a missing instrument: the caveats for an unpriced position and an unvalued holding close on nothing, and minting one would not price it.",
    ),
    (
        "delete_classification_rule",
        "It uses the CreateClassificationRule floor: retiring a rule is the undo for the reversible rule decision.",
    ),
    (
        "create_category_rule_batch",
        "A bulk write of standing decisions is a caller convenience, not a computed remedy: no queue item can know the particular set of rules to write. It therefore stays outside the operation-key vocabulary, while each row uses the reversible create_category_rule floor.",
    ),
    (
        "create_classification_rule_batch",
        "The batch spelling of create_classification_rule, for the same reason create_category_rule_batch beside it is one: a bulk write of standing decisions is a caller convenience and no queue item can know the particular set of rules to write, so each row uses the reversible create_classification_rule floor instead.",
    ),
    (
        "answer_import_questions_batch",
        "Not a key. This batch performs answer_import_question repeatedly, and each element is applied under that route's own floor, which the handler already requires, so it grants no authority beyond that route. A key would exist so an item or caveat could offer this call, but whether the owner's queue should offer a batch beside the per-row action is a live question that turns on how the question put to the owner is pointed at a field; this route does not settle it. Until that question is decided, a key here would publish a second spelling of one act.",
    ),
    (
        "preview_category_rules_batch_route",
        "A read over several proposed rules: it evaluates one shared journal and active-rule snapshot and writes neither a rule nor a verdict. Its batch shape saves request round trips, but no computed state offers it as a remedy.",
    ),
    (
        "delete_category",
        "Owner-only administration: the shape of his own vocabulary.",
    ),
    (
        "put_event_category_split_route",
        "Reversible analytical classification: splits a single event for /v1/reports/flow without modifying the journal event, so require_submit admits agents and refuses read-only tokens (ALX-5815, ALX-5824).",
    ),
    (
        "delete_event_category_split_route",
        "Reversible analytical classification: removes an event's analytical category split so rule assignment applies again without touching the journal event, so require_submit admits agents and refuses read-only tokens (ALX-5815, ALX-5824).",
    ),
    (
        "replace_account_aliases",
        "Owner-only administration: how a source's word for an account is read, which is a property of the instance and not of his money.",
    ),
    (
        "replace_account_declarations",
        "Owner-only administration: the identity a source prints for an account.",
    ),
    (
        "record_account_transfer_partners_batch",
        "The batch spelling of record_account_transfer_partners, which is the key, and it uses that key's reversible floor.",
    ),
    (
        "clear_account_transfer_partners",
        "It withdraws the statement record_account_transfer_partners makes, so it uses that key's reversible floor.",
    ),
    (
        "declare_report_default_contour",
        "Decided not to be a key, and the register is where that argument is made. The queue speaks in work the owner owes, and this is not work: it is guidance a caller reads — which contour the reports are about — and an item that stood until he declared one would be this system asking him to settle a question none of his figures leaves open, which is the failure iaam_app::actions is written against. An optional guide is not unfinished work. The act is reversible all the same — it is withdrawn by the route beside it — so it is not owner-only either, and require_submit reads the same scope predicate an agent-floor key publishes.",
    ),
    (
        "withdraw_report_default_contour",
        "It withdraws the declaration declare_report_default_contour makes, so it uses that route's floor, by the same predicate rather than a second one: the two routes are two halves of one reversible act and cannot differ about who may perform it.",
    ),
    (
        "close_period",
        "Records month-end period close after checking three hard gates. Uses the agent-floor submit predicate consistent with reversible workflow decisions rather than introducing a new OperationKey before the owner queue references it (ALX-5813).",
    ),
    (
        "record_no_activity_confirmation",
        "Records an explicit confirmation that no operations occurred for the remainder of the month on one contour account. Reversible via revoke_no_activity_confirmation and guarded by the same submit predicate (ALX-5813).",
    ),
    (
        "revoke_no_activity_confirmation",
        "Revokes the confirmation recorded by record_no_activity_confirmation under the same submit predicate (ALX-5813).",
    ),
    (
        "revoke_broker_access",
        "Owner-only administration: who this instance may fetch from.",
    ),
    (
        "create_token",
        "Owner-only administration: who may call at all.",
    ),
    (
        "revoke_token",
        "Owner-only administration: who may call at all.",
    ),
    (
        "create_accounts_batch",
        "A batch spelling of create_account: each row is independently created under that single-account operation's floor, so no item or caveat needs a second authority for the transport convenience.",
    ),
    (
        "replace_account_aliases_batch",
        "A batch spelling of replace_account_aliases: each row is independently validated and written under the single-account administration floor, so the batch adds no new authority.",
    ),
    (
        "rename_accounts_batch",
        "A batch spelling of rename_account: each row is independently validated and written under the owner's submit floor, so the batch adds no new authority.",
    ),
    (
        "replace_account_declarations_batch",
        "A batch spelling of replace_account_declarations: each row is independently validated and written under the owner's administration floor, so the batch adds no new authority.",
    ),
];

/// Name lookup for document parsing.
///
/// A place of custody is resolved by the owner's title for it, and nothing else
/// names one. An **account** is not: its column goes through the same tiering
/// `POST /v1/ingest/operations` resolves a row's account with — iaam's
/// identifier, the identifier the source prints, then the title — because the
/// two routes ask one question and used to answer it in two vocabularies
/// (iaam-w49n). The table is taken from [`AccountDirectory`] rather than built
/// here from the account list, so that the translation from a stored account to
/// a vocabulary exists once.
///
/// Instruments are preloaded with all validity intervals for external
/// codes, so each document row can be resolved as at its own date.
async fn build_directory(
    services: &Arc<AppServices>,
    principal: &Principal,
) -> Result<Directory, ApiFailure> {
    let accounts = AccountDirectory::load(services, principal.owner).await?;
    let places = iaam_app::ports::InstrumentDirectory::list_custody_places(
        &*services.directory,
        principal.owner,
    )
    .await?;
    let aliases = iaam_app::ports::InstrumentDirectory::list_aliases(&*services.directory).await?;

    let mut directory = Directory {
        accounts: accounts.names(),
        ..Directory::default()
    };
    for place in places {
        directory
            .custodies
            .entry(place.title)
            .or_default()
            .push(place.id);
    }
    // All aliases are inserted: otherwise document parsing would query the database
    // for each row, and there are thousands of rows in the report.
    for alias in aliases {
        directory.instruments.entry(alias.value).or_default().push((
            alias.namespace,
            iaam_core::instrument::AliasInterval {
                valid_from: alias.valid_from,
                valid_to: alias.valid_to,
            },
            alias.instrument,
        ));
    }
    Ok(directory)
}

/// List only the accounts this connected access sees. Spends broker allowance,
/// but records no binding, history or sync run.
#[utoipa::path(
    get,
    path = "/v1/brokers/{broker}/accounts",
    operation_id = "list_broker_accounts",
    params(("broker" = String, Path, description = "Broker code")),
    responses(
        (status = 200, description = "Accounts visible to the connected access", body = BrokerAccountsDto),
        (status = 403, description = "Insufficient permissions", body = ApiError),
        (status = 422, description = "Invalid broker or request allowance exhausted", body = ApiError),
        (status = 502, description = "Source refused or unreadable", body = ApiError),
        (status = 503, description = "Source unavailable or not connected", body = ApiError)
    ),
    security(("bearer" = []))
)]
pub async fn list_broker_accounts(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    ApiPath(broker): ApiPath<String>,
) -> Result<Json<BrokerAccountsDto>, ApiFailure> {
    if !principal.scope.may_submit() {
        return Err(ApiFailure::forbidden(principal.scope.code()));
    }
    let code = broker_code(&broker)?;
    let accounts = iaam_app::sync::list_broker_accounts(&state.services, &principal, &code).await?;
    Ok(Json(BrokerAccountsDto {
        broker,
        accounts: accounts
            .into_iter()
            .map(|account| {
                let description = account.description;
                BrokerAccountDto {
                    broker_account: description.broker_account,
                    name: description.name,
                    account_type: description.account_type,
                    status: description.status,
                    opened: description.opened,
                    closed: description.closed,
                    bound_account: account.bound_account.map(|id| id.inner()),
                }
            })
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// This module's own source, read so that a guard can check what the
    /// handlers do rather than what a comment says they do.
    ///
    /// A source scan and not a request sweep, and the reason is the order the
    /// extractors run in: on most of these routes the body is parsed before the
    /// handler is entered, so an agent token sent with an empty body is refused
    /// for the body and not for the scope. A behavioural sweep would therefore
    /// have to construct a valid request for every one of those routes to
    /// observe one bit each, and every one of those bodies would be a second
    /// fixture to keep current. What has to be guarded is narrower than that:
    /// that no route the queue offers states its own authority instead of
    /// reading the one it publishes.
    const SOURCE: &str = include_str!("routes.rs");

    struct Handler<'a> {
        operation_id: String,
        name: &'a str,
        /// The HTTP method the route declares, upper-cased.
        ///
        /// Read because it is the only thing a source scan can see about
        /// whether a route writes. It over-approximates — three POSTs in this
        /// file change nothing — and that is why
        /// [`WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY`] carries a reason for each
        /// of them rather than the sweep quietly skipping them.
        method: String,
        body: Vec<&'a str>,
    }

    /// The methods that may change something, as this file declares them.
    const WRITE_METHODS: [&str; 4] = ["POST", "PUT", "DELETE", "PATCH"];

    /// The methods that may not. Listed beside the writes rather than derived
    /// from their absence: the parser recognises a method by seeing one, and a
    /// method it recognises as neither is a route it would silently skip.
    const READ_METHODS: [&str; 4] = ["GET", "HEAD", "OPTIONS", "TRACE"];

    /// The `pub const … : &str = "…";` declarations this file uses for its
    /// operation identifiers, so that `operation_id = SOME_CONST` resolves.
    ///
    /// The value may sit on the next line: one of these names is long enough
    /// that rustfmt wraps the declaration, and a parser that read only the
    /// first line would silently fail to resolve exactly the constants most
    /// likely to be introduced later.
    fn operation_id_constants() -> BTreeMap<&'static str, &'static str> {
        let lines: Vec<&str> = SOURCE.lines().collect();
        let mut constants = BTreeMap::new();
        for (index, line) in lines.iter().enumerate() {
            let Some(rest) = line.trim().strip_prefix("pub const ") else {
                continue;
            };
            let Some((name, tail)) = rest.split_once(": &str =") else {
                continue;
            };
            let tail = tail.trim();
            let value = if tail.is_empty() {
                lines[index + 1].trim()
            } else {
                tail
            };
            constants.insert(name, value.trim_end_matches(';').trim_matches('"'));
        }
        constants
    }

    /// Every documented handler in this file, with the operation id it declares
    /// and the lines of its body.
    fn documented_handlers() -> Vec<Handler<'static>> {
        let constants = operation_id_constants();
        let lines: Vec<&str> = SOURCE.lines().collect();
        let mut handlers = Vec::new();
        let mut index = 0;
        while index < lines.len() {
            if lines[index].trim_start() != "#[utoipa::path(" {
                index += 1;
                continue;
            }
            let mut declared: Option<String> = None;
            let mut method: Option<String> = None;
            index += 1;
            while index < lines.len() && lines[index].trim() != ")]" {
                let bare = lines[index].trim().trim_end_matches(',');
                if method.is_none()
                    && WRITE_METHODS
                        .iter()
                        .chain(READ_METHODS.iter())
                        .any(|candidate| candidate.eq_ignore_ascii_case(bare))
                {
                    method = Some(bare.to_ascii_uppercase());
                }
                if let Some(value) = lines[index].trim().strip_prefix("operation_id = ") {
                    let token = value.trim_end_matches(',');
                    declared = Some(if token.starts_with('"') {
                        token.trim_matches('"').to_owned()
                    } else {
                        (*constants
                            .get(token)
                            .unwrap_or_else(|| panic!("{token} is not a declared constant")))
                        .to_owned()
                    });
                }
                index += 1;
            }
            // Past the closing `)]` to the signature it documents.
            index += 1;
            while index < lines.len()
                && !lines[index].starts_with("pub async fn ")
                && !lines[index].starts_with("pub fn ")
            {
                index += 1;
            }
            if index >= lines.len() {
                break;
            }
            let name = lines[index]
                .trim_start_matches("pub async fn ")
                .trim_start_matches("pub fn ")
                .split('(')
                .next()
                .expect("a signature names a function");
            index += 1;
            let mut body = Vec::new();
            while index < lines.len() && lines[index] != "}" {
                body.push(lines[index]);
                index += 1;
            }
            handlers.push(Handler {
                operation_id: declared.unwrap_or_else(|| name.to_owned()),
                name,
                method: method.unwrap_or_else(|| panic!("{name} declares no HTTP method")),
                body,
            });
        }
        handlers
    }

    /// Whitespace removed, so that the guard survives rustfmt wrapping a call.
    fn squashed(lines: &[&str]) -> String {
        lines
            .iter()
            .flat_map(|line| line.chars())
            .filter(|character| !character.is_whitespace())
            .collect()
    }

    /// Every route the queue and the caveat register can offer is gated by the
    /// floor it publishes, and by nothing else (`iaam-woeh`).
    ///
    /// The defect this refuses is a second statement of one fact. Before the
    /// floor existed, a handler said `require_admin` and the item that offered
    /// it said `Scope::Owner`, in another crate, by hand — and
    /// `retired_account_not_empty` proved the two could disagree without
    /// anything noticing. A handler that goes back to stating its own authority
    /// puts the disagreement back, so the guard refuses both halves: the call
    /// must be there, and the restatements must not.
    #[test]
    fn every_offered_route_is_gated_by_the_floor_it_publishes() {
        let handlers = documented_handlers();
        for operation in OperationKey::ALL {
            let handler = handlers
                .iter()
                .find(|handler| handler.operation_id == operation.as_str())
                .unwrap_or_else(|| {
                    panic!("no handler in this file declares {}", operation.as_str())
                });
            let body = squashed(&handler.body);
            let expected = format!("require(&principal,OperationKey::{operation:?})");
            assert!(
                body.contains(&expected),
                "{} must be gated by {expected}",
                handler.name
            );
            assert!(
                !body.contains("require_admin"),
                "{} restates an authority it already publishes",
                handler.name
            );
            assert!(
                !body.contains("may_submit"),
                "{} restates an authority it already publishes",
                handler.name
            );
        }
    }

    /// The guard above can only fail loudly if it finds the handlers at all.
    ///
    /// A parse that silently matched nothing would pass the sweep by having
    /// nothing to sweep, which is the failure mode of every source-reading
    /// check. This pins the two ways an operation id is declared here — a
    /// literal, and a constant that has to be resolved — against a handler
    /// known to use each.
    #[test]
    fn the_source_scan_finds_the_handlers_it_claims_to_check() {
        let handlers = documented_handlers();
        assert!(
            handlers.len() > OperationKey::ALL.len(),
            "this file documents more routes than the queue offers"
        );
        // Declared by a constant, and named differently from its handler.
        let by_constant = handlers
            .iter()
            .find(|handler| handler.operation_id == "record_owner_balance")
            .expect("record_owner_balance was not found by the scan");
        assert_eq!(by_constant.name, "reconciliation_balance");
        // Declared by nothing at all: the identifier is the function name.
        let by_default = handlers
            .iter()
            .find(|handler| handler.operation_id == "submit_corrections")
            .expect("submit_corrections was not found by the scan");
        assert_eq!(by_default.name, "submit_corrections");
    }

    /// Every write route is an [`OperationKey`] or says why it is not
    /// (`iaam-ripl`).
    ///
    /// The other half of `iaam_app::actions`'s coverage guard, and the two are
    /// only worth something together. That one refuses a key nothing offers, so
    /// a name cannot be added and forgotten; this one refuses a write nothing
    /// names, so a channel cannot stay unofferable by staying unmentioned.
    /// `iaam-1tij` slipped between them: `read_import_document` was a write with
    /// no key, which nothing checked, and so no resolution could point at it,
    /// which nothing checked either.
    ///
    /// Method rather than consequence, because method is what a source scan can
    /// see. The over-approximation is answered in the table, not here: a POST
    /// that changes nothing is declared with that as its reason, which puts the
    /// judgement somewhere a reader can disagree with it.
    ///
    /// Both directions are swept. A route named in the table **and** carrying a
    /// key is the drift this guard exists to catch — it would mean the reason
    /// stopped being true when the key was added — and a table entry naming no
    /// route at all is a reason kept for a handler that has been deleted or
    /// renamed.
    #[test]
    fn every_write_route_is_a_key_or_says_why_it_is_not() {
        let handlers = documented_handlers();
        let declared: BTreeMap<&str, &str> = WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY
            .iter()
            .copied()
            .collect();
        assert_eq!(
            declared.len(),
            WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY.len(),
            "a route is declared out of the vocabulary once, with one reason"
        );

        let mut writes = 0_usize;
        for handler in &handlers {
            if !WRITE_METHODS.contains(&handler.method.as_str()) {
                assert!(
                    !declared.contains_key(handler.operation_id.as_str()),
                    "{} is a read and needs no entry: a target is a call that \
                     changes something, which `list_source_profiles` states once",
                    handler.operation_id
                );
                continue;
            }
            writes += 1;
            let is_key = OperationKey::ALL
                .iter()
                .any(|key| key.as_str() == handler.operation_id);
            let is_declared = declared.contains_key(handler.operation_id.as_str());
            assert!(
                is_key || is_declared,
                "{} writes and is neither an OperationKey nor declared not to \
                 be one. Say which: a key, so an item or a caveat can offer it, \
                 or an entry in WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY saying \
                 whether that was decided or merely never asked",
                handler.operation_id
            );
            assert!(
                !(is_key && is_declared),
                "{} is a key and is also declared not to be one",
                handler.operation_id
            );
        }

        // Every reason belongs to a route that exists.
        for (operation_id, _) in WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY {
            assert!(
                handlers
                    .iter()
                    .any(|handler| handler.operation_id == operation_id),
                "{operation_id} is declared out of the vocabulary and this file \
                 declares no such route"
            );
        }

        // The two sets are the whole of it, so a write that stopped being
        // either cannot hide in the arithmetic.
        assert_eq!(
            writes,
            OperationKey::ALL.len() + WRITE_ROUTES_WITHOUT_AN_OPERATION_KEY.len(),
            "every write is a key or is declared, and every key is a write"
        );
    }

    /// The sweep above reads the methods it claims to read.
    ///
    /// The same argument `the_source_scan_finds_the_handlers_it_claims_to_check`
    /// makes about operation identifiers, made about the field the write sweep
    /// turns on: a parse that read every method as `GET` would sweep nothing and
    /// pass. So both halves are pinned against routes known to be each, and the
    /// count is checked against a file that plainly holds both.
    #[test]
    fn the_source_scan_reads_the_method_each_route_declares() {
        let handlers = documented_handlers();
        let method_of = |operation_id: &str| {
            handlers
                .iter()
                .find(|handler| handler.operation_id == operation_id)
                .unwrap_or_else(|| panic!("{operation_id} was not found by the scan"))
                .method
                .clone()
        };
        assert_eq!(method_of("add_import_rows"), "POST");
        assert_eq!(method_of("record_account_transfer_partners"), "PUT");
        assert_eq!(method_of("revoke_token"), "DELETE");
        assert_eq!(method_of("list_source_profiles"), "GET");

        let writes = handlers
            .iter()
            .filter(|handler| WRITE_METHODS.contains(&handler.method.as_str()))
            .count();
        assert!(
            writes > 0 && writes < handlers.len(),
            "this file declares both reads and writes, and the scan must \
             separate them: {writes} of {}",
            handlers.len()
        );
    }

    /// Feeding a session row by row is a call an item can offer (`iaam-ripl`).
    ///
    /// It is pinned here rather than left to the sweep because it is the defect
    /// the sweep was built around: `POST /v1/import-sessions/{session}/rows` is
    /// the other way rows enter a session, it is the call
    /// `start_account_import` has told callers to make since the item existed,
    /// and no resolution could name it. The identifier is the handler's own
    /// name — utoipa defaults `operation_id` to the function it documents — so
    /// the key's wire code and the route's identifier are pinned together.
    #[test]
    fn the_row_channel_is_an_operation_key_named_by_the_route_that_answers_it() {
        assert_eq!(OperationKey::AddImportRows.as_str(), "add_import_rows");
        let handlers = documented_handlers();
        let handler = handlers
            .iter()
            .find(|handler| handler.operation_id == "add_import_rows")
            .expect("add_import_rows was not found by the scan");
        assert_eq!(handler.name, "add_import_rows");
        assert_eq!(handler.method, "POST");
        assert_eq!(
            required_scope(OperationKey::AddImportRows),
            required_scope(OperationKey::ReadImportDocument),
            "the two ways into a session cannot differ in authority: which \
             shape the rows arrived in must not decide what a caller may say"
        );
    }

    /// `require` is the refusal the two removed tests made, and it must make it
    /// for the same tokens.
    #[test]
    fn the_floor_admits_the_scopes_the_removed_checks_admitted() {
        for operation in OperationKey::ALL {
            let floor = required_scope(operation);
            assert!(Scope::Owner.admits(floor), "{}", operation.as_str());
            assert!(
                !Scope::ReadOnly.admits(floor),
                "{} is a write",
                operation.as_str()
            );
            assert_eq!(
                Scope::Agent.admits(floor),
                floor == Scope::Agent,
                "{}",
                operation.as_str()
            );
        }
    }
}
